// SPDX-License-Identifier: GPL-3.0-or-later
// Based on Dock by Dolu (https://github.com/DoluTattoo).
//! Windows Shell display names and icon-only extraction for a caller-owned
//! background thread. No file launches, thumbnails, HWNDs, or worker creation.
//! The Shell may run installed icon/display-name handlers and may block, so
//! never invoke these functions from the window thread or a shutdown callback.

use super::folder::IconPixels;
use std::{
    ffi::OsString,
    fs, io,
    marker::PhantomData,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::Path,
    ptr,
    rc::Rc,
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
            SHGFI_DISPLAYNAME, SIIGBF_ICONONLY,
        },
    },
};

// Mirror the bounded folder::IconPixels contract before allocating/copying.
const MAX_ICON_EDGE: u32 = 512;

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

    /// Extract only the shell icon, including for files. This deliberately does
    /// not request media/document thumbnails or invoke files. Shell pixels are
    /// copied into a bounded, owned premultiplied BGRA buffer; no native handles
    /// or COM objects leave this function.
    pub fn load_icon(&self, path: &Path, edge: u32) -> io::Result<IconPixels> {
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
        // Do not request thumbnail decoding or a larger-than-requested image.
        let bitmap = ShellBitmap(win(unsafe {
            item.GetImage(
                SIZE {
                    cx: edge as i32,
                    cy: edge as i32,
                },
                SIIGBF_ICONONLY,
            )
        })?);
        if bitmap.0 .0.is_null() {
            return Err(io::Error::other("Shell returned an empty icon handle"));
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
