// SPDX-License-Identifier: GPL-3.0-or-later
// Based on Dock by Dolu (https://github.com/DoluTattoo).
//! Bounded folder snapshots and owned icon hand-off, not a Shell/COM provider.
//!
//! Raw filesystem leaf names remain separate from optional Shell display names.
//! Native host supplies Explorer names and compares by StrCmpLogicalW; the portable
//! path uses a natural-order approximation. No links are opened recursively.
//! The caller owns scheduling and any notification/watcher or icon provider.

use super::layout::MAX_ITEMS;
use std::{
    cmp::Ordering,
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_ICON_EDGE: u32 = 512;

#[derive(Clone, Debug)]
pub struct IconPixels {
    width: u32,
    height: u32,
    bgra: Arc<[u8]>,
}

impl IconPixels {
    /// Accept only tightly packed, owned 32bpp premultiplied BGRA.
    /// The provider is responsible for conversion to premultiplied BGRA.
    /// Validate dimensions before computing stride and expected bytes.
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Result<Self, &'static str> {
        if width == 0 || height == 0 || width > MAX_ICON_EDGE || height > MAX_ICON_EDGE {
            return Err("invalid icon dimensions");
        }
        let bytes = (width as usize)
            .checked_mul(4)
            .and_then(|stride| stride.checked_mul(height as usize))
            .ok_or("icon byte count overflow")?;
        if bgra.len() != bytes {
            return Err("incorrect icon byte count");
        }
        // Do not retain potentially huge excess capacity from a provider.
        Ok(Self {
            width,
            height,
            bgra: bgra.into_boxed_slice().into(),
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bgra
    }

    /// Share the immutable, already owned pixel allocation with the renderer.
    #[cfg(all(windows, feature = "rust-native-d2d"))]
    pub(super) fn shared_bytes(&self) -> Arc<[u8]> {
        Arc::clone(&self.bgra)
    }
}

#[derive(Debug)]
pub struct FolderEntry {
    path: PathBuf,
    name: OsString,
    is_folder: bool,
    sort_key: String,
    #[cfg(all(windows, feature = "rust-native-d2d"))]
    display_name: Option<OsString>,
    #[cfg(all(windows, feature = "rust-native-d2d"))]
    shell_sort_key: Option<Vec<u16>>,
    icon: Option<IconPixels>,
}

impl FolderEntry {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn name(&self) -> &OsStr {
        &self.name
    }

    #[cfg(all(windows, feature = "rust-native-d2d"))]
    pub(super) fn display_name(&self) -> Option<&OsStr> {
        self.display_name.as_deref()
    }

    pub fn is_folder(&self) -> bool {
        self.is_folder
    }

    pub fn icon(&self) -> Option<&IconPixels> {
        self.icon.as_ref()
    }
}

/// A worker receives the generation and exact ordered paths, not references
/// to the model. Folder entries request icon-only rather than thumbnails.
#[derive(Debug)]
pub struct IconRequest {
    owner: Arc<()>,
    generation: u64,
    entries: Vec<(PathBuf, bool)>,
}

impl IconRequest {
    pub fn entries(&self) -> &[(PathBuf, bool)] {
        &self.entries
    }

    /// Consume the request to associate results with this exact generation.
    /// Failed individual icon lookups are represented by None.
    pub fn finish(self, icons: Vec<Option<IconPixels>>) -> Result<IconBatch, &'static str> {
        if icons.len() != self.entries.len() || icons.len() > MAX_ITEMS {
            return Err("icon batch length does not match request");
        }
        Ok(IconBatch {
            owner: self.owner,
            generation: self.generation,
            icons,
        })
    }
}

/// One bounded, owned batch, with no COM objects or raw pointer payloads.
/// At most 96 * 512 * 512 * 4 = 96 MiB of retained pixel memory per batch.
#[derive(Debug)]
pub struct IconBatch {
    owner: Arc<()>,
    generation: u64,
    icons: Vec<Option<IconPixels>>,
}

#[derive(Debug, Default)]
pub struct FolderModel {
    owner: Arc<()>,
    generation: u64,
    folder: Option<PathBuf>,
    entries: Vec<FolderEntry>,
}

impl FolderModel {
    pub fn entries(&self) -> &[FolderEntry] {
        &self.entries
    }

    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// Refresh the explicitly selected folder, invalidating prior icon work
    /// even if enumeration fails. A failed refresh never presents a partial
    /// snapshot or silently treats an unreadable folder as an empty one.
    pub fn refresh(&mut self, folder: &Path) -> io::Result<()> {
        self.refresh_with_cancel(folder, || false)
    }

    /// Check cooperative stop between filesystem operations. A blocking
    /// filesystem system call (for example a remote share) is not preempted.
    /// Cancellation invalidates the old generation and exposes no partial data.
    pub fn refresh_with_cancel(
        &mut self,
        folder: &Path,
        cancelled: impl FnMut() -> bool,
    ) -> io::Result<()> {
        self.refresh_sorting(folder, cancelled, |_| None, false)
    }

    #[cfg(all(windows, feature = "rust-native-d2d"))]
    pub(super) fn refresh_with_display_names(
        &mut self,
        folder: &Path,
        cancelled: impl FnMut() -> bool,
        names: impl FnMut(&Path) -> Option<OsString>,
    ) -> io::Result<()> {
        self.refresh_sorting(folder, cancelled, names, true)
    }

    fn refresh_sorting(
        &mut self,
        folder: &Path,
        mut cancelled: impl FnMut() -> bool,
        mut names: impl FnMut(&Path) -> Option<OsString>,
        native_sort: bool,
    ) -> io::Result<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("folder generation exhausted"))?;
        self.folder = Some(folder.to_owned());
        let next = match scan_with_cancel(folder, &mut cancelled, &mut names, native_sort) {
            Ok(next) => next,
            Err(error) => {
                self.entries.clear();
                return Err(error);
            }
        };
        // Preserve icons by exact path rather than by index on reorder.
        let mut previous: HashMap<_, _> = self
            .entries
            .drain(..)
            .filter_map(|entry| entry.icon.map(|icon| (entry.path, icon)))
            .collect();
        self.entries = next
            .into_iter()
            .map(|mut entry| {
                entry.icon = previous.remove(&entry.path);
                entry
            })
            .collect();
        Ok(())
    }

    pub fn icon_request(&self) -> IconRequest {
        IconRequest {
            owner: Arc::clone(&self.owner),
            generation: self.generation,
            entries: self
                .entries
                .iter()
                .map(|entry| (entry.path.clone(), entry.is_folder))
                .collect(),
        }
    }

    /// Stale batches are discarded by ownership; they never overwrite a new
    /// snapshot. Keep an existing icon if a particular new lookup failed.
    pub fn apply_icons(&mut self, batch: IconBatch) -> bool {
        self.apply_batch(batch, true)
    }

    /// The live Shell snapshot must never fall back to a possibly replaced
    /// path's prior image if its newly validated lookup fails.
    #[cfg(all(windows, feature = "rust-native-d2d"))]
    pub(super) fn apply_visual_icons(&mut self, batch: IconBatch) -> bool {
        self.apply_batch(batch, false)
    }

    fn apply_batch(&mut self, batch: IconBatch, retain_missing: bool) -> bool {
        if !Arc::ptr_eq(&self.owner, &batch.owner)
            || batch.generation != self.generation
            || batch.icons.len() != self.entries.len()
        {
            return false;
        }
        for (entry, icon) in self.entries.iter_mut().zip(batch.icons) {
            if icon.is_some() || !retain_missing {
                entry.icon = icon;
            }
        }
        true
    }
}

#[cfg(windows)]
fn excluded_attributes(attributes: u32) -> bool {
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
}

#[cfg(windows)]
fn excluded(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    excluded_attributes(metadata.file_attributes())
}

#[cfg(not(windows))]
fn excluded(_: &fs::Metadata) -> bool {
    false
}

fn root_is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

/// Retain only the first 96 entries under the ordering, even if a directory
/// contains millions of entries. The scan does not recurse into child paths.
/// This is not a filesystem sandbox: concurrent renames and reparse points
/// in ancestors of the explicit root remain possible.
#[cfg(test)]
fn scan(folder: &Path) -> io::Result<Vec<FolderEntry>> {
    scan_with_cancel(folder, &mut || false, &mut |_| None, false)
}

fn scan_with_cancel(
    folder: &Path,
    cancelled: &mut impl FnMut() -> bool,
    names: &mut impl FnMut(&Path) -> Option<OsString>,
    native_sort: bool,
) -> io::Result<Vec<FolderEntry>> {
    let check = |cancelled: &mut dyn FnMut() -> bool| {
        if cancelled() {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "folder scan cancelled",
            ))
        } else {
            Ok(())
        }
    };
    check(cancelled)?;
    if folder.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty folder path",
        ));
    }
    let root = fs::symlink_metadata(folder)?;
    if root_is_link(&root) || !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "folder must be a non-link directory",
        ));
    }
    let mut entries = Vec::with_capacity(MAX_ITEMS);
    for entry in fs::read_dir(folder)? {
        check(cancelled)?;
        let entry = entry?;
        // DirEntry::metadata does not follow symlinks.
        let metadata = entry.metadata()?;
        if excluded(&metadata) {
            continue;
        }
        let name = entry.file_name();
        let path = entry.path();
        #[cfg(all(windows, feature = "rust-native-d2d"))]
        let (display_name, shell_sort_key) = {
            use std::os::windows::ffi::OsStrExt;
            let display_name = if native_sort { names(&path) } else { None };
            check(cancelled)?;
            let shell_sort_key = native_sort.then(|| {
                display_name
                    .as_deref()
                    .unwrap_or(&name)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect()
            });
            (display_name, shell_sort_key)
        };
        #[cfg(not(all(windows, feature = "rust-native-d2d")))]
        let _ = (&names, native_sort);
        let candidate = FolderEntry {
            path,
            sort_key: name.to_string_lossy().to_lowercase(),
            #[cfg(all(windows, feature = "rust-native-d2d"))]
            display_name,
            #[cfg(all(windows, feature = "rust-native-d2d"))]
            shell_sort_key,
            name,
            is_folder: metadata.is_dir(),
            icon: None,
        };
        let index = entries
            .binary_search_by(|previous| compare_entries(previous, &candidate))
            .unwrap_or_else(|index| index);
        if index < MAX_ITEMS {
            if entries.len() == MAX_ITEMS {
                entries.pop();
            }
            entries.insert(index, candidate);
        }
    }
    check(cancelled)?;
    Ok(entries)
}

fn compare_entries(a: &FolderEntry, b: &FolderEntry) -> Ordering {
    b.is_folder
        .cmp(&a.is_folder)
        .then_with(|| {
            #[cfg(all(windows, feature = "rust-native-d2d"))]
            if let (Some(a), Some(b)) = (&a.shell_sort_key, &b.shell_sort_key) {
                use windows::{core::PCWSTR, Win32::UI::Shell::StrCmpLogicalW};
                return unsafe { StrCmpLogicalW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr())) }.cmp(&0);
            }
            logical_cmp(a.sort_key.as_bytes(), b.sort_key.as_bytes())
        })
        // Raw names provide deterministic ties, including non-Unicode names.
        .then_with(|| a.name.cmp(&b.name))
}

fn logical_cmp(mut a: &[u8], mut b: &[u8]) -> Ordering {
    while let (Some(&x), Some(&y)) = (a.first(), b.first()) {
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let a_end = a
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(a.len());
            let b_end = b
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(b.len());
            let a_number = trim_zeroes(&a[..a_end]);
            let b_number = trim_zeroes(&b[..b_end]);
            // Compare lengths rather than parsing: handles arbitrarily long
            // numeric filenames without overflow.
            let cmp = a_number
                .len()
                .cmp(&b_number.len())
                .then_with(|| a_number.cmp(b_number));
            if cmp != Ordering::Equal {
                return cmp;
            }
            a = &a[a_end..];
            b = &b[b_end..];
        } else {
            let cmp = x.cmp(&y);
            if cmp != Ordering::Equal {
                return cmp;
            }
            a = &a[1..];
            b = &b[1..];
        }
    }
    a.len().cmp(&b.len())
}

fn trim_zeroes(value: &[u8]) -> &[u8] {
    &value[value.iter().position(|&x| x != b'0').unwrap_or(value.len())..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir();
            loop {
                let serial = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
                let path = dir.join(format!("dock-folder-test-{}-{serial}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create fixture: {error}"),
                }
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, []).unwrap();
            path
        }

        fn dir(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir(&path).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Only our newly created synthetic fixture belongs to this guard.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn pixel(value: u8) -> IconPixels {
        IconPixels::new(1, 1, vec![value, value, value, 255]).unwrap()
    }

    #[cfg(all(windows, feature = "rust-native-d2d"))]
    #[test]
    fn native_display_order_preserves_raw_leaf_identity() {
        let fixture = Fixture::new();
        fixture.file("a.txt");
        fixture.file("z.txt");
        fixture.dir("folder");
        let mut model = FolderModel::default();
        model
            .refresh_with_display_names(
                &fixture.0,
                || false,
                |path| match path.file_name().unwrap().to_str().unwrap() {
                    "a.txt" => Some("Item 10".into()),
                    "z.txt" => Some("Item 2".into()),
                    _ => None,
                },
            )
            .unwrap();
        let names = model.entries().iter().map(|e| e.name()).collect::<Vec<_>>();
        assert_eq!(names, ["folder", "z.txt", "a.txt"]);
        assert_eq!(
            model.entries()[1].display_name(),
            Some(OsStr::new("Item 2"))
        );
        assert_eq!(model.entries()[1].path(), fixture.0.join("z.txt"));
    }

    #[test]
    fn cancelled_refresh_discards_partial_snapshot_and_old_icon_work() {
        let fixture = Fixture::new();
        for n in 0..8 {
            fixture.file(&format!("item{n}.txt"));
        }
        let mut model = FolderModel::default();
        model.refresh(&fixture.0).unwrap();
        let stale = model.icon_request();
        let count = stale.entries().len();
        let mut calls = 0;
        let err = model
            .refresh_with_cancel(&fixture.0, || {
                calls += 1;
                calls > 3
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(model.entries().is_empty());
        assert!(!model.apply_icons(stale.finish((0..count).map(|_| None).collect()).unwrap()));
        model.refresh(&fixture.0).unwrap();
        assert_eq!(model.entries().len(), 8);
    }
    #[test]
    fn folders_first_natural_order_and_no_recursion() {
        let fixture = Fixture::new();
        let child = fixture.dir("Folder10");
        fs::write(child.join("nested.txt"), []).unwrap();
        fixture.dir("folder2");
        fixture.file("File10.txt");
        fixture.file("file2.txt");
        fixture.file("file1.txt");
        let mut model = FolderModel::default();
        model.refresh(&fixture.0).unwrap();
        let names: Vec<_> = model
            .entries()
            .iter()
            .map(|e| e.name().to_string_lossy())
            .collect();
        assert_eq!(
            names,
            [
                "folder2",
                "Folder10",
                "file1.txt",
                "file2.txt",
                "File10.txt"
            ]
        );
        assert!(model.entries()[0].is_folder());
        assert_eq!(model.entries()[0].path(), fixture.0.join("folder2"));
        assert!(!model.entries()[2].is_folder());
        assert_eq!(model.folder(), Some(fixture.0.as_path()));
    }

    #[test]
    fn selection_is_capped_after_sorting() {
        let fixture = Fixture::new();
        for n in (1..=120).rev() {
            fixture.file(&format!("file{n}.txt"));
        }
        fixture.dir("late-folder");
        let entries = scan(&fixture.0).unwrap();
        assert_eq!(entries.len(), MAX_ITEMS);
        assert!(entries[0].is_folder());
        assert_eq!(entries[1].name(), "file1.txt");
        assert_eq!(entries[95].name(), "file95.txt");
    }

    #[test]
    fn large_numeric_names_do_not_overflow() {
        assert_eq!(
            logical_cmp(
                b"file999999999999999999999999",
                b"file1000000000000000000000000"
            ),
            Ordering::Less
        );
        assert_eq!(logical_cmp(b"file0002a", b"file2b"), Ordering::Less);
    }

    #[test]
    fn stale_results_are_discarded_and_icons_follow_paths() {
        let fixture = Fixture::new();
        fixture.file("file2");
        let mut model = FolderModel::default();
        model.refresh(&fixture.0).unwrap();
        let request = model.icon_request();
        assert_eq!(request.entries().len(), 1);
        assert!(model.apply_icons(request.finish(vec![Some(pixel(7))]).unwrap()));
        let stale = model.icon_request().finish(vec![Some(pixel(8))]).unwrap();
        fixture.file("file1");
        model.refresh(&fixture.0).unwrap();
        assert!(!model.apply_icons(stale));
        assert!(model.entries()[0].icon().is_none());
        assert_eq!(model.entries()[1].icon().unwrap().bytes()[0], 7);
        let batch = model
            .icon_request()
            .finish(vec![Some(pixel(9)), None])
            .unwrap();
        assert!(model.apply_icons(batch));
        assert_eq!(model.entries()[0].icon().unwrap().bytes()[0], 9);
        assert_eq!(model.entries()[1].icon().unwrap().bytes()[0], 7);
    }

    #[cfg(all(windows, feature = "rust-native-d2d"))]
    #[test]
    fn failed_new_visual_lookup_never_keeps_old_path_image() {
        let fixture = Fixture::new();
        fixture.file("file");
        let mut model = FolderModel::default();
        model.refresh(&fixture.0).unwrap();
        let first = model.icon_request().finish(vec![Some(pixel(7))]).unwrap();
        assert!(model.apply_visual_icons(first));
        let next = model.icon_request().finish(vec![None]).unwrap();
        assert!(model.apply_visual_icons(next));
        assert!(model.entries()[0].icon().is_none());
    }

    #[test]
    fn explicit_error_invalidates_snapshot_and_generation() {
        let fixture = Fixture::new();
        let file = fixture.file("file");
        let mut model = FolderModel::default();
        model.refresh(&fixture.0).unwrap();
        let stale = model.icon_request().finish(vec![Some(pixel(1))]).unwrap();
        assert!(model.refresh(&file).is_err());
        assert!(model.entries().is_empty());
        assert!(!model.apply_icons(stale));
        assert_eq!(
            model
                .refresh(&fixture.0.join("missing"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            model.refresh(Path::new("")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn same_generation_from_different_models_is_discarded() {
        let fixture = Fixture::new();
        fixture.file("file");
        let mut a = FolderModel::default();
        let mut b = FolderModel::default();
        a.refresh(&fixture.0).unwrap();
        b.refresh(&fixture.0).unwrap();
        let foreign = a.icon_request().finish(vec![Some(pixel(1))]).unwrap();
        assert!(!b.apply_icons(foreign));
        assert!(b.entries()[0].icon().is_none());
    }

    #[test]
    fn invalid_pixels_and_mismatched_results_are_rejected() {
        assert!(IconPixels::new(0, 1, vec![]).is_err());
        assert!(IconPixels::new(u32::MAX, u32::MAX, vec![]).is_err());
        assert!(IconPixels::new(MAX_ICON_EDGE + 1, 1, vec![]).is_err());
        assert!(IconPixels::new(1, 1, vec![0; 5]).is_err());
        assert!(IconPixels::new(1, 1, vec![0; 3]).is_err());
        let icon = pixel(1);
        assert_eq!(icon.dimensions(), (1, 1));
        assert_eq!(icon.stride(), 4);
        assert!(FolderModel::default()
            .icon_request()
            .finish(vec![Some(icon)])
            .is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_hidden_and_system_flags() {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
        }

        fn set_attributes(path: &Path, attributes: u32) {
            let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            // The owned, NUL-terminated path remains valid for this call.
            assert_ne!(unsafe { SetFileAttributesW(path.as_ptr(), attributes) }, 0);
        }

        let fixture = Fixture::new();
        let hidden = fixture.file("hidden");
        let system = fixture.file("system");
        fixture.file("visible");
        set_attributes(&hidden, 0x2);
        set_attributes(&system, 0x4);
        let result = scan(&fixture.0);
        set_attributes(&hidden, 0x80);
        set_attributes(&system, 0x80);
        let entries = result.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name(), "visible");
    }

    #[cfg(unix)]
    #[test]
    fn directory_link_is_never_followed() {
        let fixture = Fixture::new();
        let child = fixture.dir("child");
        std::os::unix::fs::symlink(&child, fixture.0.join("link")).unwrap();
        assert!(scan(&fixture.0.join("link")).is_err());
        let entries = scan(&fixture.0).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(!entries
            .iter()
            .find(|e| e.name() == "link")
            .unwrap()
            .is_folder());
    }
}
