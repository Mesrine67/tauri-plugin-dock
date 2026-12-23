// SPDX-License-Identifier: GPL-3.0-or-later
// Based on Dock by Dolu (https://github.com/DoluTattoo).
//! Windows folder-dirty notification primitive.
//!
//! The owner thread opens, waits and drops the watcher. Another thread can
//! signal its owned stop event. The watcher creates no threads or message
//! payloads; a change simply means that the entire snapshot should be refreshed.
//! Create the watcher before the initial snapshot so changes are not lost
//! between enumeration and registration. The caller must handle errors and
//! refresh after reconnecting if the filesystem no longer supports notifications.

use std::{
    fs, io,
    os::windows::{
        ffi::OsStrExt,
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
    sync::Arc,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{
        FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
        FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    },
    System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects},
};

/// A one-shot, manual-reset, unnamed stop signal. Clones own the event until
/// the last user has finished; cancellation never closes handles under a wait.
#[derive(Clone, Debug)]
pub struct StopSignal(Arc<OwnedHandle>);

impl StopSignal {
    pub fn new() -> io::Result<Self> {
        // No inheritable handle, name or custom security descriptor. The event
        // is initially clear and remains signaled after a stop request.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // CreateEventW returned a new valid CloseHandle-compatible handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(Self(Arc::new(owned)))
    }

    pub fn request_stop(&self) -> io::Result<()> {
        // This reference owns a live event for the full system call.
        if unsafe { SetEvent(self.0.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The notification handle is deliberately not Send or Sync (raw HANDLE);
/// unlike an event, it must be closed with FindCloseChangeNotification.
struct ChangeHandle(HANDLE);

impl Drop for ChangeHandle {
    fn drop(&mut self) {
        // The owner has returned from wait before it can drop this handle.
        // Never use CloseHandle for this special notification handle.
        unsafe { FindCloseChangeNotification(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    Dirty,
    Stopped,
    Timeout,
}

pub struct FolderWatcher {
    change: ChangeHandle,
    stop: StopSignal,
    failed: bool,
}

impl FolderWatcher {
    /// Start a watcher on the current thread. The selected root must be a
    /// directory and not itself a symlink or reparse point. This does not
    /// promise protection from races or reparse points in root ancestors.
    pub fn open(folder: &Path, stop: StopSignal) -> io::Result<Self> {
        Self::open_impl(folder, stop, false)
    }

    /// The visual coordinator also invalidates thumbnails on content/size
    /// notifications. Metadata changes of a direct child folder can therefore
    /// produce conservative dirty signals; enumeration remains nonrecursive.
    #[cfg(all(windows, feature = "rust-native-d2d"))]
    pub(super) fn open_visual(folder: &Path, stop: StopSignal) -> io::Result<Self> {
        Self::open_impl(folder, stop, true)
    }

    fn open_impl(folder: &Path, stop: StopSignal, visual: bool) -> io::Result<Self> {
        let path = validated_path(folder)?;
        // The NUL-terminated path stays alive for the call. Watch only this
        // directory's entries, never recursively. Windows reports a
        // coalesced dirty signal, not paths or buffers.
        let mut filters = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES;
        if visual {
            filters |= FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;
        }
        let handle = unsafe { FindFirstChangeNotificationW(path.as_ptr(), 0, filters) };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            change: ChangeHandle(handle),
            stop,
            failed: false,
        })
    }

    /// Wait at most the specified time (capped at 60 seconds). A caller that
    /// also owns a Win32 message queue must use a separate watcher thread and
    /// forward the dirty signal, rather than blocking its window message pump.
    /// No detached worker or callback is created by this primitive.
    pub fn wait(&mut self, timeout: Duration) -> io::Result<WatchEvent> {
        if self.failed {
            return Err(io::Error::other("folder watcher failed; reopen required"));
        }
        let handles = [self.stop.0.as_raw_handle(), self.change.0];
        let millis = timeout.as_nanos().div_ceil(1_000_000).min(60_000) as u32;
        // Both handles stay owned for the duration of this synchronous call.
        // Stop is first so it wins when notifications and stop are both ready.
        let result = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, millis) };
        match result {
            WAIT_OBJECT_0 => Ok(WatchEvent::Stopped),
            WAIT_TIMEOUT => Ok(WatchEvent::Timeout),
            result if result == WAIT_OBJECT_0 + 1 => {
                // A delivered signal must be rearmed before waiting again.
                // Changes since the prior registration are retained by Windows.
                if unsafe { FindNextChangeNotification(self.change.0) } == 0 {
                    self.failed = true;
                    return Err(io::Error::last_os_error());
                }
                Ok(WatchEvent::Dirty)
            }
            WAIT_FAILED => {
                self.failed = true;
                Err(io::Error::last_os_error())
            }
            _ => {
                self.failed = true;
                Err(io::Error::other("unexpected folder watcher wait result"))
            }
        }
    }
}

fn validated_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid folder path",
        ));
    }
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "folder must be a non-link directory",
        ));
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf, sync::mpsc, thread, time::Instant};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir();
            loop {
                let serial = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = dir.join(format!("dock-watcher-test-{}-{serial}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create fixture: {error}"),
                }
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // This guard only owns its newly created synthetic fixture.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const WAIT: Duration = Duration::from_secs(3);

    #[test]
    fn watches_create_rename_and_delete() {
        let fixture = Fixture::new();
        let stop = StopSignal::new().unwrap();
        let mut watcher = FolderWatcher::open(&fixture.0, stop).unwrap();
        assert_eq!(watcher.wait(Duration::ZERO).unwrap(), WatchEvent::Timeout);
        let first = fixture.0.join("first");
        let second = fixture.0.join("second");
        fs::write(&first, []).unwrap();
        assert_eq!(watcher.wait(WAIT).unwrap(), WatchEvent::Dirty);
        fs::rename(&first, &second).unwrap();
        assert_eq!(watcher.wait(WAIT).unwrap(), WatchEvent::Dirty);
        fs::remove_file(second).unwrap();
        assert_eq!(watcher.wait(WAIT).unwrap(), WatchEvent::Dirty);
    }

    #[test]
    fn does_not_watch_subtree_names() {
        let fixture = Fixture::new();
        let child = fixture.0.join("child");
        fs::create_dir(&child).unwrap();
        let stop = StopSignal::new().unwrap();
        let mut watcher = FolderWatcher::open(&fixture.0, stop).unwrap();
        fs::write(child.join("nested"), []).unwrap();
        assert_eq!(
            watcher.wait(Duration::from_millis(100)).unwrap(),
            WatchEvent::Timeout
        );
        fs::write(fixture.0.join("direct"), []).unwrap();
        assert_eq!(watcher.wait(WAIT).unwrap(), WatchEvent::Dirty);
    }

    #[cfg(feature = "rust-native-d2d")]
    #[test]
    fn watches_in_place_file_content_change() {
        let fixture = Fixture::new();
        let file = fixture.0.join("direct");
        fs::write(&file, b"first").unwrap();
        let mut watcher =
            FolderWatcher::open_visual(&fixture.0, StopSignal::new().unwrap()).unwrap();
        fs::write(&file, b"larger replacement content").unwrap();
        assert_eq!(watcher.wait(WAIT).unwrap(), WatchEvent::Dirty);
    }

    #[test]
    fn stop_interrupts_wait_and_stays_set() {
        let fixture = Fixture::new();
        let stop = StopSignal::new().unwrap();
        let worker_stop = stop.clone();
        let folder = &fixture.0;
        thread::scope(|scope| {
            let (ready_tx, ready_rx) = mpsc::sync_channel(0);
            let worker = scope.spawn(move || {
                let mut watcher = FolderWatcher::open(folder, worker_stop).unwrap();
                ready_tx.send(()).unwrap();
                let start = Instant::now();
                assert_eq!(
                    watcher.wait(Duration::from_secs(10)).unwrap(),
                    WatchEvent::Stopped
                );
                assert!(start.elapsed() < WAIT);
                assert_eq!(watcher.wait(Duration::ZERO).unwrap(), WatchEvent::Stopped);
            });
            ready_rx.recv_timeout(WAIT).unwrap();
            stop.request_stop().unwrap();
            worker.join().unwrap();
        });
        // A stopped generation must not be used for a new watcher generation.
        let mut watcher = FolderWatcher::open(&fixture.0, stop).unwrap();
        fs::write(fixture.0.join("pending"), []).unwrap();
        assert_eq!(watcher.wait(WAIT).unwrap(), WatchEvent::Stopped);
    }

    #[test]
    fn invalid_paths_are_reported() {
        let fixture = Fixture::new();
        let file = fixture.0.join("not-directory");
        fs::write(&file, []).unwrap();
        let stop = StopSignal::new().unwrap();
        assert!(FolderWatcher::open(&file, stop.clone()).is_err());
        assert!(FolderWatcher::open(Path::new(""), stop.clone()).is_err());
        assert!(FolderWatcher::open(&fixture.0.join("missing"), stop).is_err());
    }
}
