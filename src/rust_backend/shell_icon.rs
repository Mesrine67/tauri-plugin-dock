// SPDX-License-Identifier: GPL-3.0-or-later
// Based on Dock by Dolu (https://github.com/DoluTattoo).
//! Windows Shell display names, icons and thumbnails for a caller-owned
//! background thread. No file launches, HWNDs, or worker creation.
//! The Shell may run installed icon/display-name handlers and may block, so
//! never invoke these functions from the window thread or a shutdown callback.

use super::folder::{FolderEntry, IconPixels};
use std::{
    cell::RefCell,
    ffi::OsString,
    fs::{self, OpenOptions},
    io,
    marker::PhantomData,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};
use windows::{
    core::{Result as WindowsResult, PCWSTR},
    Win32::{
        Foundation::SIZE,
        Graphics::{
            Gdi::{DeleteObject, HBITMAP, HGDIOBJ, HPALETTE},
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
                WICBitmapDitherTypeNone, WICBitmapPaletteTypeMedianCut, WICBitmapUseAlpha,
            },
        },
        Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::Shell::{
            IShellItemImageFactory, SHCreateItemFromParsingName, SHGetFileInfoW, SHFILEINFOW,
            SHGFI_DISPLAYNAME, SIIGBF, SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY,
        },
    },
};

// Mirror the bounded folder::IconPixels contract before allocating/copying.
const MAX_ICON_EDGE: u32 = 512;
const MAX_CACHE_BYTES: usize = 24 * 1024 * 1024;
const MAX_CACHE_ITEMS: usize = super::layout::MAX_ITEMS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageKind {
    Thumbnail,
    Icon,
}
#[derive(Clone)]
struct ItemImage {
    pixels: IconPixels,
    kind: ImageKind,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImageRevision {
    volume: u64,
    id: [u8; 16],
    write: (u32, u32),
    size: (u32, u32),
    attributes: u32,
}

fn image_revision(path: &Path) -> io::Result<ImageRevision> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut details = BY_HANDLE_FILE_INFORMATION::default();
    let mut id = FILE_ID_INFO::default();
    // Metadata-only query; the ownership of the file stays in this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut details) } == 0
        || unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if details.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || id.FileId.Identifier == [0; 16]
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported image identity",
        ));
    }
    Ok(ImageRevision {
        volume: id.VolumeSerialNumber,
        id: id.FileId.Identifier,
        write: (
            details.ftLastWriteTime.dwHighDateTime,
            details.ftLastWriteTime.dwLowDateTime,
        ),
        size: (details.nFileSizeHigh, details.nFileSizeLow),
        attributes: details.dwFileAttributes,
    })
}

#[derive(Default)]
struct ImageCache {
    entries: Vec<CacheEntry>,
    bytes: usize,
}
struct CacheEntry {
    path: PathBuf,
    edge: u32,
    folder: bool,
    revision: ImageRevision,
    image: ItemImage,
    loaded: Instant,
}
impl ImageCache {
    fn get(
        &mut self,
        path: &Path,
        edge: u32,
        folder: bool,
        revision: ImageRevision,
    ) -> Option<ItemImage> {
        let index = self.entries.iter().position(|e| e.path == path)?;
        let entry = self.entries.remove(index);
        if entry.edge != edge
            || entry.folder != folder
            || entry.revision != revision
            || (!folder
                && entry.image.kind == ImageKind::Icon
                && entry.loaded.elapsed() > Duration::from_secs(30))
        {
            self.bytes -= entry.image.pixels.bytes().len();
            return None;
        }
        let image = entry.image.clone();
        self.entries.push(entry); // recent at the end
        Some(image)
    }
    fn put(&mut self, entry: CacheEntry) {
        if let Some(index) = self.entries.iter().position(|e| e.path == entry.path) {
            self.bytes -= self.entries.remove(index).image.pixels.bytes().len();
        }
        let size = entry.image.pixels.bytes().len();
        if size > MAX_CACHE_BYTES {
            return;
        }
        while self.entries.len() >= MAX_CACHE_ITEMS || self.bytes + size > MAX_CACHE_BYTES {
            self.bytes -= self.entries.remove(0).image.pixels.bytes().len();
        }
        self.bytes += size;
        self.entries.push(entry);
    }
    fn retain_current(&mut self, current: &[FolderEntry]) {
        self.entries
            .retain(|entry| current.iter().any(|item| item.path() == entry.path));
        self.bytes = self
            .entries
            .iter()
            .map(|entry| entry.image.pixels.bytes().len())
            .sum();
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

fn win<T>(result: WindowsResult<T>) -> io::Result<T> {
    result.map_err(io::Error::other)
}

struct ComApartment(PhantomData<Rc<()>>);

impl ComApartment {
    fn new() -> io::Result<Self> {
        // A successful CoInitializeEx (including S_FALSE) requires precisely
        // one matching CoUninitialize on this same thread.
        win(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok())?;
        Ok(Self(PhantomData))
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // The !Send guard never leaves its originating COM apartment.
        unsafe { CoUninitialize() };
    }
}

struct ShellBitmap(HBITMAP);

impl Drop for ShellBitmap {
    fn drop(&mut self) {
        // GetImage transfers ownership of its HBITMAP to the caller.
        let _ = unsafe { DeleteObject(HGDIOBJ(self.0 .0)) };
    }
}

/// Thread-affine provider; construct on a dedicated background thread.
/// The WIC factory is released before COM is uninitialized (field drop order).
pub struct ShellIconProvider {
    wic: IWICImagingFactory,
    cache: RefCell<ImageCache>,
    _apartment: ComApartment,
}

impl ShellIconProvider {
    pub fn new() -> io::Result<Self> {
        let apartment = ComApartment::new()?;
        // In-process Microsoft WIC factory, no aggregation.
        let wic =
            win(unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) })?;
        Ok(Self {
            wic,
            cache: RefCell::new(ImageCache::default()),
            _apartment: apartment,
        })
    }

    /// The display name as reported by Explorer's Shell API. The caller can
    /// retain the raw leaf name when this fails. File extensions may be hidden
    /// according to current Windows settings; the actual path is unchanged.
    pub fn display_name(&self, path: &Path) -> io::Result<OsString> {
        let wide = filesystem_path(path)?;
        let mut info = SHFILEINFOW::default();
        // SHGFI_DISPLAYNAME only: no icon handle is requested or returned.
        // The path is NUL-terminated and the output structure is fully owned.
        let result = unsafe {
            SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(0),
                Some(&mut info),
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_DISPLAYNAME,
            )
        };
        if result == 0 {
            return Err(io::Error::other(
                "SHGetFileInfoW display name lookup failed",
            ));
        }
        let name = info.szDisplayName;
        let end = name
            .iter()
            .position(|&value| value == 0)
            .unwrap_or(name.len());
        if end == 0 {
            return Err(io::Error::other("Shell returned an empty display name"));
        }
        Ok(OsString::from_wide(&name[..end]))
    }

    /// Retrieve the plain icon for a diagnostic caller.
    pub fn load_icon(&self, path: &Path, edge: u32) -> io::Result<IconPixels> {
        self.extract(path, edge, SIIGBF_ICONONLY)
    }

    /// Real file thumbnails, plain folder icons, and icon fallback. Cache
    /// pixels only for an exact current identity/revision and requested edge.
    /// No handler receives a caller-supplied verb/command or a virtual URI.
    pub fn load_item_image(
        &self,
        path: &Path,
        folder: bool,
        edge: u32,
    ) -> io::Result<(IconPixels, ImageKind, bool)> {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_dir() != folder || (!metadata.is_file() && !folder) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "image entry changed type",
            ));
        }
        filesystem_path(path)?;
        if edge == 0 || edge > MAX_ICON_EDGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid image size",
            ));
        }
        let before = image_revision(path).ok();
        if let Some(revision) = before {
            const DIRECTORY: u32 = 0x10;
            const HIDDEN_SYSTEM: u32 = 0x2 | 0x4;
            if (revision.attributes & DIRECTORY != 0) != folder
                || revision.attributes & HIDDEN_SYSTEM != 0
            {
                return Err(io::Error::other("image entry changed type or visibility"));
            }
            if let Some(image) = self.cache.borrow_mut().get(path, edge, folder, revision) {
                return Ok((image.pixels, image.kind, true));
            }
        }
        let (pixels, kind) = if folder {
            (self.extract(path, edge, SIIGBF_ICONONLY)?, ImageKind::Icon)
        } else {
            match self.extract(path, edge, SIIGBF_THUMBNAILONLY) {
                Ok(pixels) => (pixels, ImageKind::Thumbnail),
                Err(_) => (self.extract(path, edge, SIIGBF_ICONONLY)?, ImageKind::Icon),
            }
        };
        // A file changed during extraction is never installed or cached.
        let after = fs::symlink_metadata(path)?;
        if after.is_dir() != folder
            || (!after.is_file() && !folder)
            || after.file_attributes() & (0x400 | 0x2 | 0x4) != 0
        {
            return Err(io::Error::other("image entry changed during extraction"));
        }
        if let Some(revision) = before {
            if image_revision(path).ok() != Some(revision) {
                return Err(io::Error::other("image entry changed during extraction"));
            }
            self.cache.borrow_mut().put(CacheEntry {
                path: path.to_owned(),
                edge,
                folder,
                revision,
                image: ItemImage {
                    pixels: pixels.clone(),
                    kind,
                },
                loaded: Instant::now(),
            });
        }
        Ok((pixels, kind, false))
    }

    pub(super) fn retain_current(&self, entries: &[FolderEntry]) {
        self.cache.borrow_mut().retain_current(entries);
    }

    pub(super) fn clear_cache(&self) {
        self.cache.borrow_mut().clear();
    }

    /// Copy the native bitmap into bounded premultiplied owned pixels. Folder
    /// and file modes use the same validated WIC conversion and RAII release.
    fn extract(&self, path: &Path, edge: u32, flags: SIIGBF) -> io::Result<IconPixels> {
        if edge == 0 || edge > MAX_ICON_EDGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid requested shell icon size",
            ));
        }
        let wide = filesystem_path(path)?;
        // Shell parsing is limited to an existing absolute non-reparse
        // filesystem path. The path buffer remains valid for the call.
        let item: IShellItemImageFactory =
            win(unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) })?;
        // Never request a larger-than-requested image from the Shell.
        let bitmap = ShellBitmap(win(unsafe {
            item.GetImage(
                SIZE {
                    cx: edge as i32,
                    cy: edge as i32,
                },
                flags,
            )
        })?);
        if bitmap.0 .0.is_null() {
            return Err(io::Error::other("Shell returned an empty image handle"));
        }
        // Keep the HBITMAP alive through the WIC conversion and copy.
        // Shell bitmaps may contain RGB greater than alpha (including
        // transparent color). Ask WIC to use source alpha rather than
        // claiming it is already premultiplied, then convert to PBGRA.
        let source = win(unsafe {
            self.wic
                .CreateBitmapFromHBITMAP(bitmap.0, HPALETTE::default(), WICBitmapUseAlpha)
        })?;
        let converter = win(unsafe { self.wic.CreateFormatConverter() })?;
        // WIC guarantees we copy tight 32bpp premultiplied BGRA, not a GDI
        // device-dependent surface. The source outlives the conversion.
        win(unsafe {
            converter.Initialize(
                &source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeMedianCut,
            )
        })?;
        let (mut width, mut height) = (0, 0);
        win(unsafe { converter.GetSize(&mut width, &mut height) })?;
        if width == 0 || height == 0 || width > MAX_ICON_EDGE || height > MAX_ICON_EDGE {
            return Err(io::Error::other("Shell returned invalid icon dimensions"));
        }
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| io::Error::other("icon stride overflow"))?;
        let bytes = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| io::Error::other("icon buffer overflow"))?;
        let mut bgra = vec![0; bytes];
        // Null rectangle requests the entire image. stride and buffer were
        // checked against the dimensions and bounded before allocation.
        win(unsafe { converter.CopyPixels(ptr::null(), stride, &mut bgra) })?;
        IconPixels::new(width, height, bgra).map_err(io::Error::other)
    }
}

/// Reject paths that can address a virtual Shell namespace, embedded NULs,
/// and explicit reparse points. Like the folder scan this is not a security
/// boundary against concurrent rename/reparse changes in parent directories.
fn filesystem_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if !path.is_absolute() || wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected absolute filesystem path",
        ));
    }
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!metadata.is_file() && !metadata.is_dir())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported reparse or non-filesystem item",
        ));
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir();
            loop {
                let serial = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = dir.join(format!("dock-shell-test-{}-{serial}", std::process::id()));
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

    fn assert_icon(icon: IconPixels) {
        let (w, h) = icon.dimensions();
        assert!(w > 0 && h > 0 && w <= MAX_ICON_EDGE && h <= MAX_ICON_EDGE);
        assert_eq!(icon.stride(), w as usize * 4);
        assert_eq!(icon.bytes().len(), icon.stride() * h as usize);
        assert!(
            icon.bytes().chunks_exact(4).any(|p| p[3] != 0),
            "fully transparent icon"
        );
        assert!(
            icon.bytes()
                .chunks_exact(4)
                .all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]),
            "icon must have premultiplied channels"
        );
    }

    #[test]
    fn windows_shell_names_and_owned_icons() {
        let fixture = Fixture::new();
        let file = fixture.0.join("SyntheticDocument.txt");
        fs::write(&file, []).unwrap();
        let child = fixture.0.join("SyntheticFolder");
        fs::create_dir(&child).unwrap();
        let provider = ShellIconProvider::new().unwrap();
        let file_name = provider.display_name(&file).unwrap();
        // Explorer's extension visibility is user-configurable.
        assert!(file_name == "SyntheticDocument" || file_name == "SyntheticDocument.txt");
        assert_eq!(provider.display_name(&child).unwrap(), "SyntheticFolder");
        let file_icon = provider.load_icon(&file, 48).unwrap();
        let folder_icon = provider.load_icon(&child, 64).unwrap();
        drop(provider);
        // Pixels remain independently owned after COM and WIC teardown.
        assert_icon(file_icon);
        assert_icon(folder_icon);
    }

    fn bmp(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        // A real, compact 24-bit BMP, no codec dependency or external file.
        let stride = ((width * 3 + 3) & !3) as usize;
        let length = stride * height as usize;
        let mut bytes = vec![0; 54 + length];
        bytes[..2].copy_from_slice(b"BM");
        bytes[2..6].copy_from_slice(&((54 + length) as u32).to_le_bytes());
        bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&width.to_le_bytes());
        bytes[22..26].copy_from_slice(&height.to_le_bytes());
        bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&24u16.to_le_bytes());
        bytes[34..38].copy_from_slice(&(length as u32).to_le_bytes());
        for row in bytes[54..].chunks_exact_mut(stride) {
            for pixel in row[..(width * 3) as usize].chunks_exact_mut(3) {
                pixel.copy_from_slice(&color);
            }
        }
        bytes
    }

    #[test]
    fn real_file_thumbnails_folder_icon_fallback_and_cache_revision() {
        let fixture = Fixture::new();
        let image = fixture.0.join("SyntheticPicture.bmp");
        fs::write(&image, bmp(96, 48, [0, 0, 255])).unwrap();
        let child = fixture.0.join("Folder");
        fs::create_dir(&child).unwrap();
        let plain = fixture.0.join("no-preview.unknown-extension-dock-fixture");
        fs::write(&plain, b"not an image").unwrap();
        let provider = ShellIconProvider::new().unwrap();
        let (first, kind, cached) = provider.load_item_image(&image, false, 128).unwrap();
        assert_eq!(kind, ImageKind::Thumbnail);
        assert!(!cached);
        assert!(first.dimensions().0 > first.dimensions().1);
        assert!(first
            .bytes()
            .chunks_exact(4)
            .any(|p| p[2] > 200 && p[0] < 30 && p[3] > 200));
        let (_, kind, cached) = provider.load_item_image(&image, false, 128).unwrap();
        assert_eq!(kind, ImageKind::Thumbnail);
        assert!(cached);
        let (folder_icon, kind, _) = provider.load_item_image(&child, true, 128).unwrap();
        assert_eq!(kind, ImageKind::Icon);
        assert_icon(folder_icon);
        let (fallback, kind, _) = provider.load_item_image(&plain, false, 128).unwrap();
        assert_eq!(kind, ImageKind::Icon);
        assert_icon(fallback);
        // Same path with new content and size: the identity revision must
        // invalidate the local cache rather than display its previous bitmap.
        fs::write(&image, bmp(104, 48, [255, 0, 0])).unwrap();
        let (changed, kind, cached) = provider.load_item_image(&image, false, 128).unwrap();
        assert_eq!(kind, ImageKind::Thumbnail);
        assert!(!cached);
        assert!(changed
            .bytes()
            .chunks_exact(4)
            .any(|p| p[0] > 200 && p[2] < 30 && p[3] > 200));
        assert!(!provider.load_item_image(&image, false, 256).unwrap().2);
        // Replacement at the same path has a different file identity.
        fs::rename(&image, fixture.0.join("old.bmp")).unwrap();
        fs::write(&image, bmp(96, 48, [0, 255, 0])).unwrap();
        assert!(!provider.load_item_image(&image, false, 256).unwrap().2);
        provider.clear_cache();
        assert!(provider.cache.borrow().entries.is_empty());
    }

    #[test]
    fn cache_bounds_and_revision_mismatch_evict_without_pixel_copy() {
        let pixels = IconPixels::new(512, 512, vec![0; 512 * 512 * 4]).unwrap();
        let revision = ImageRevision {
            volume: 1,
            id: [1; 16],
            write: (0, 0),
            size: (0, 0),
            attributes: 0,
        };
        let mut cache = ImageCache::default();
        for index in 0..MAX_CACHE_ITEMS + 1 {
            cache.put(CacheEntry {
                path: PathBuf::from(format!("fixture-{index}")),
                edge: 512,
                folder: false,
                revision,
                image: ItemImage {
                    pixels: pixels.clone(),
                    kind: ImageKind::Icon,
                },
                loaded: Instant::now(),
            });
        }
        assert!(cache.bytes <= MAX_CACHE_BYTES);
        assert!(cache.entries.len() <= MAX_CACHE_ITEMS);
        assert!(cache
            .get(Path::new("fixture-0"), 512, false, revision)
            .is_none());
        let last = PathBuf::from(format!("fixture-{}", MAX_CACHE_ITEMS));
        let hit = cache.get(&last, 512, false, revision).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &hit.pixels.shared_bytes(),
            &pixels.shared_bytes()
        ));
        assert!(cache.get(&last, 128, false, revision).is_none());
        cache.clear();
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn rejects_invalid_size_and_nonfilesystem_paths() {
        let fixture = Fixture::new();
        let provider = ShellIconProvider::new().unwrap();
        assert!(provider.load_icon(&fixture.0, 0).is_err());
        assert!(provider.load_icon(&fixture.0, u32::MAX).is_err());
        assert!(provider.display_name(Path::new("shell:Downloads")).is_err());
        assert!(provider.load_icon(&fixture.0.join("missing"), 32).is_err());
    }
}
