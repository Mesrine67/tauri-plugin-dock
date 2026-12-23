// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental folder-item authorization. Paths are derived only from the
//! owner's bounded model; no IPC name/path/argument is accepted here.
use super::folder::FolderModel;
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    volume: u64,
    file: [u8; 16],
    directory: bool,
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "unsupported or replaced Dock item",
    )
}
fn unambiguous_leaf(value: &OsStr) -> bool {
    let wide: Vec<u16> = value.encode_wide().collect();
    !wide.is_empty()
        && !wide.iter().any(|&v| v < 32 || v == u16::from(b':'))
        && !wide
            .last()
            .is_some_and(|&v| v == u16::from(b'.') || v == u16::from(b' '))
}

/// Accept ordinary drive-absolute filesystem paths, not a URI, device path,
/// UNC or verbatim path. Walk the ancestor chain (no reparse components) and
/// retain no-delete-share handles at the final dispatch.
fn open_folder_chain(folder: &Path) -> io::Result<(Vec<File>, Identity, PathBuf)> {
    let mut parts = folder.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(invalid());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || parts.next() != Some(Component::RootDir) {
        return Err(invalid());
    }
    let mut full = PathBuf::from(prefix.as_os_str());
    full.push(r"\");
    let (drive, mut identity) = open_item(&full, true, false)?;
    let mut handles = vec![drive];
    for component in parts {
        if handles.len() >= 128 {
            return Err(invalid());
        }
        let Component::Normal(leaf) = component else {
            return Err(invalid());
        };
        if !unambiguous_leaf(leaf) {
            return Err(invalid());
        }
        full.push(leaf);
        let (handle, next) = open_item(&full, true, false)?;
        handles.push(handle);
        identity = next;
    }
    Ok((handles, identity, full))
}

fn valid_attributes(attributes: u32, directory: bool, leaf: bool) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
        && (attributes & FILE_ATTRIBUTE_DIRECTORY != 0) == directory
        && (!leaf || attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) == 0)
}

fn open_item(path: &Path, directory: bool, leaf: bool) -> io::Result<(File, Identity)> {
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_READ_DATA)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut details = BY_HANDLE_FILE_INFORMATION::default();
    let mut id = FILE_ID_INFO::default();
    // SAFETY: both fixed-size structs are valid writable buffers and the
    // owned live file handle remains open until after the final dispatch.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut details) } == 0
        || unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let attributes = details.dwFileAttributes;
    if !valid_attributes(attributes, directory, leaf) || id.FileId.Identifier == [0; 16] {
        return Err(invalid());
    }
    Ok((
        handle,
        Identity {
            volume: id.VolumeSerialNumber,
            file: id.FileId.Identifier,
            directory,
        },
    ))
}

pub(super) struct ActionSnapshot {
    folder: PathBuf,
    root_id: Identity,
    entries: Vec<Option<(PathBuf, Identity)>>,
}
impl ActionSnapshot {
    /// Capture filesystem identities for at most MAX_ITEMS ordered model
    /// entries. Unidentifiable items remain displayable, not actionable.
    pub(super) fn capture(model: &FolderModel, cancelled: impl Fn() -> bool) -> io::Result<Self> {
        let check = || {
            if cancelled() {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "action snapshot cancelled",
                ))
            } else {
                Ok(())
            }
        };
        check()?;
        let (guards, root_id, folder) = open_folder_chain(model.folder().ok_or_else(invalid)?)?;
        let mut entries = Vec::with_capacity(model.entries().len());
        for entry in model.entries() {
            check()?;
            let candidate = (|| {
                let name = Path::new(entry.name());
                if !matches!(name.components().next(), Some(Component::Normal(_)))
                    || name.components().count() != 1
                    || !unambiguous_leaf(entry.name())
                    || entry.path() != model.folder()?.join(entry.name())
                {
                    return None;
                }
                let path = folder.join(name);
                let (_, identity) = open_item(&path, entry.is_folder(), true).ok()?;
                Some((path, identity))
            })();
            entries.push(candidate);
        }
        check()?;
        drop(guards);
        Ok(Self {
            folder,
            root_id,
            entries,
        })
    }

    /// One index from the already-consumed native click. Re-open each root
    /// ancestor and the leaf without following reparses. The returned guard
    /// owns all handles into the Shell call, with delete sharing denied.
    pub(super) fn authorize(&self, index: usize) -> io::Result<Option<ActionTarget>> {
        let Some((path, expected)) = self.entries.get(index).and_then(Option::as_ref) else {
            return Ok(None);
        };
        let (mut guards, root, folder) = open_folder_chain(&self.folder)?;
        if root != self.root_id || path.parent() != Some(folder.as_path()) {
            return Ok(None);
        }
        let (handle, identity) = open_item(path, expected.directory, true)?;
        if identity != *expected {
            return Ok(None);
        }
        guards.push(handle);
        Ok(Some(ActionTarget {
            path: path.clone(),
            _guards: guards,
        }))
    }
}

/// Private proof of a model-derived, presently guarded filesystem item.
/// A caller cannot synthesize a target by passing a path.
pub(super) struct ActionTarget {
    path: PathBuf,
    _guards: Vec<File>,
}
impl ActionTarget {
    /// The caller also owns a current visible native frame. Use Shell's
    /// existing default "open" operation, not a command line or custom verb.
    pub(super) fn shell_open(self) -> io::Result<()> {
        self.dispatch_with(|path| {
            use windows::{
                core::{w, PCWSTR},
                Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            };
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                return Err(invalid());
            }
            wide.push(0);
            // SAFETY: fixed verb, valid NUL-terminated absolute path and no
            // parameters/directory. Executed only by the owning COM STA.
            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    PCWSTR(wide.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            let code = result.0 as isize;
            if code <= 32 {
                return Err(io::Error::other(format!("Shell open failed ({code})")));
            }
            Ok(())
        })
    }

    pub(super) fn dispatch_with(
        self,
        dispatcher: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        // Keep the entire guard alive until the dispatcher returns.
        dispatcher(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let folder = std::env::temp_dir().join(format!(
                    "dock-action-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&folder) {
                    Ok(()) => return Self(folder),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("fixture: {error}"),
                }
            }
        }
        fn snapshot(&self) -> ActionSnapshot {
            let mut model = FolderModel::default();
            model.refresh(&self.0).unwrap();
            ActionSnapshot::capture(&model, || false).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reparse_and_ambiguous_names_are_denied() {
        assert!(!valid_attributes(FILE_ATTRIBUTE_REPARSE_POINT, false, true));
        assert!(!valid_attributes(
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
            true,
            false
        ));
        assert!(!valid_attributes(FILE_ATTRIBUTE_HIDDEN, false, true));
        assert!(!valid_attributes(FILE_ATTRIBUTE_SYSTEM, false, true));
        assert!(valid_attributes(
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN,
            true,
            false
        ));
        for name in ["file:ads", "file.", "file ", "file\0"] {
            assert!(!unambiguous_leaf(OsStr::new(name)));
        }
        assert!(unambiguous_leaf(OsStr::new("normal name.txt")));
    }

    #[test]
    fn only_direct_snapshot_identity_can_be_dispatched() {
        let folder = Fixture::new();
        let selected = folder.0.join("file name.txt");
        fs::write(&selected, b"fixture only").unwrap();
        let mut model = FolderModel::default();
        model.refresh(&folder.0).unwrap();
        assert!(matches!(ActionSnapshot::capture(&model, || true),
            Err(error) if error.kind() == io::ErrorKind::Interrupted));
        let captured = folder.snapshot();
        assert!(captured.authorize(1).unwrap().is_none());
        let target = captured.authorize(0).unwrap().unwrap();
        // No real Shell activity: the dispatcher sees exactly the selected leaf,
        // and replacement/rename fails while the no-delete guard is held.
        target
            .dispatch_with(|path| {
                assert_eq!(path, selected);
                assert!(fs::rename(path, folder.0.join("moved.txt")).is_err());
                Ok(())
            })
            .unwrap();
        // Rename the old entry instead of deleting it so its ID cannot be reused.
        fs::rename(&selected, folder.0.join("old.txt")).unwrap();
        fs::write(&selected, b"replacement").unwrap();
        assert!(captured.authorize(0).unwrap().is_none());
    }

    #[test]
    fn directory_target_and_replaced_root_are_revalidated() {
        let fixture = Fixture::new();
        let folder = fixture.0.join("root");
        fs::create_dir(&folder).unwrap();
        let child = folder.join("child");
        fs::create_dir(&child).unwrap();
        let mut model = FolderModel::default();
        model.refresh(&folder).unwrap();
        let captured = ActionSnapshot::capture(&model, || false).unwrap();
        captured
            .authorize(0)
            .unwrap()
            .unwrap()
            .dispatch_with(|path| {
                assert_eq!(path, child);
                assert!(fs::rename(&folder, fixture.0.join("moved")).is_err());
                Ok(())
            })
            .unwrap();
        fs::rename(&folder, fixture.0.join("old")).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&child).unwrap();
        assert!(captured.authorize(0).unwrap().is_none());
        assert!(open_folder_chain(Path::new(r"relative\folder")).is_err());
        assert!(open_folder_chain(Path::new(r"\\server\share")).is_err());
    }
}
