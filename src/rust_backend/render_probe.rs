// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental Shell/WIC-to-Direct2D pipeline for a folder snapshot.
//! No presentation or activation; run on an owned worker, never the UI thread.
use super::d2d::{render_commands, BgraBitmap, Color, Command, Raster, RasterError, Shape};
use super::folder::FolderModel;
use super::layout::LayoutInput;
use super::paint::{frame, Appearance, Frame, Item};
use super::shell_icon::{ImageKind, ShellIconProvider};
use super::window::StaApartment;

pub fn render_frame(
    sta: &StaApartment,
    frame: &Frame<'_>,
    icons: &[Option<BgraBitmap>],
) -> Result<Raster, RasterError> {
    let rgba = |r, g, b, a| Color { r, g, b, a };
    let mut commands = Vec::with_capacity(2 + frame.cells.len() * 3 + 2);
    commands.push(Command::Shape(Shape {
        rect: frame.body,
        radius: frame.body_corner,
        color: rgba(0.11, 0.11, 0.12, frame.body_opacity),
    }));
    commands.push(Command::Stroke {
        shape: Shape {
            rect: frame.border,
            radius: frame.body_corner,
            color: rgba(1.0, 1.0, 1.0, 0.10),
        },
        width: 1.0,
    });
    if let Some((title, rect)) = &frame.title {
        commands.push(Command::Text {
            rect: *rect,
            text: title,
            size: 15.0,
            color: rgba(1.0, 1.0, 1.0, 0.95),
            centered: false,
        });
    }
    if let Some(rect) = frame.empty {
        commands.push(Command::Text {
            rect,
            text: "Empty folder",
            size: 12.5,
            color: rgba(0.92, 0.92, 0.94, 1.0),
            centered: true,
        });
    }
    for cell in &frame.cells {
        if let Some(rect) = cell.highlight {
            commands.push(Command::Shape(Shape {
                rect,
                radius: cell.highlight_corner,
                color: rgba(1.0, 1.0, 1.0, 0.14),
            }));
        }
        if let (Some(rect), Some(Some(image))) = (cell.icon_rect, icons.get(cell.index)) {
            commands.push(Command::Bitmap {
                rect,
                clip: Some(rect),
                image,
                opacity: 1.0,
            });
        }
        if let Some(label) = &cell.label {
            commands.push(Command::Text {
                rect: label.rect,
                text: label.value,
                size: 12.5,
                color: rgba(0.92, 0.92, 0.94, 1.0),
                centered: true,
            });
        }
    }
    render_commands(
        sta,
        frame
            .layout
            .width
            .try_into()
            .map_err(|_| RasterError::Invalid("invalid width"))?,
        frame
            .layout
            .height
            .try_into()
            .map_err(|_| RasterError::Invalid("invalid height"))?,
        frame.dpi,
        &commands,
    )
}

pub struct PreparedSnapshot {
    folder_name: String,
    names: Vec<String>,
    icons: Vec<Option<BgraBitmap>>,
    dimensions: Vec<Option<(u32, u32)>>,
    dpi: u32,
    pub name_failures: usize,
    pub icon_failures: usize,
    pub thumbnail_count: usize,
    pub image_cache_hits: usize,
}
#[derive(Debug)]
pub enum SnapshotError {
    Cancelled,
    NoFolder,
    Layout(&'static str),
    Icon(&'static str),
    StaleFolder,
    Raster(RasterError),
}

/// Build an owned, apartment-independent presentation snapshot on a Shell
/// MTA worker. Do not initialize a Shell provider on the renderer's STA.
/// Individual failures fall back to raw names or a missing image. No stale
/// path-only image or partial
/// batch is installed on cancellation, and no COM object crosses the queue.
pub fn prepare_snapshot(
    provider: &ShellIconProvider,
    model: &mut FolderModel,
    input: LayoutInput,
    mut cancelled: impl FnMut() -> bool,
) -> Result<PreparedSnapshot, SnapshotError> {
    if input.items != model.entries().len() || !(48..=768).contains(&input.dpi) {
        return Err(SnapshotError::Layout("invalid snapshot size or DPI"));
    }
    let folder = model.folder().ok_or(SnapshotError::NoFolder)?.to_owned();
    if cancelled() {
        return Err(SnapshotError::Cancelled);
    }
    let mut name_failures = 0;
    let mut icon_failures = 0;
    let mut thumbnail_count = 0;
    let mut image_cache_hits = 0;
    let folder_name = provider
        .display_name(&folder)
        .unwrap_or_else(|_| {
            name_failures += 1;
            folder.file_name().unwrap_or(folder.as_os_str()).to_owned()
        })
        .to_string_lossy()
        .into_owned();
    provider.retain_current(model.entries());
    let request = model.icon_request();
    let mut names = Vec::with_capacity(input.items);
    let mut icons = Vec::with_capacity(input.items);
    // The legacy model requests 128px sources for its 48 DIP cell. Keep
    // that quality floor and scale upward for high DPI, bounded by 512.
    let edge = (48 * input.dpi).div_ceil(96).clamp(128, 512);
    for ((path, folder), entry) in request.entries().iter().zip(model.entries()) {
        if cancelled() {
            return Err(SnapshotError::Cancelled);
        }
        names.push(
            entry
                .display_name()
                .map(std::ffi::OsStr::to_owned)
                .map(Ok)
                .unwrap_or_else(|| provider.display_name(path))
                .unwrap_or_else(|_| {
                    name_failures += 1;
                    entry.name().to_owned()
                })
                .to_string_lossy()
                .into_owned(),
        );
        if cancelled() {
            return Err(SnapshotError::Cancelled);
        }
        icons.push(
            provider
                .load_item_image(path, *folder, edge)
                .map(|(image, kind, cached)| {
                    thumbnail_count += usize::from(kind == ImageKind::Thumbnail);
                    image_cache_hits += usize::from(cached);
                    Some(image)
                })
                .unwrap_or_else(|_| {
                    icon_failures += 1;
                    None
                }),
        );
    }
    if cancelled() {
        return Err(SnapshotError::Cancelled);
    }
    let batch = request.finish(icons).map_err(SnapshotError::Icon)?;
    if !model.apply_visual_icons(batch) {
        return Err(SnapshotError::StaleFolder);
    }
    let bitmaps: Vec<_> = model
        .entries()
        .iter()
        .map(|e| e.icon().map(BgraBitmap::from_icon).transpose())
        .collect::<Result<_, _>>()
        .map_err(SnapshotError::Raster)?;
    let dimensions = model
        .entries()
        .iter()
        .map(|entry| entry.icon().map(|i| i.dimensions()))
        .collect();
    Ok(PreparedSnapshot {
        folder_name,
        names,
        icons: bitmaps,
        dimensions,
        dpi: input.dpi,
        name_failures,
        icon_failures,
        thumbnail_count,
        image_cache_hits,
    })
}

pub fn render_prepared(
    sta: &StaApartment,
    snapshot: &PreparedSnapshot,
    input: LayoutInput,
    appearance: Appearance,
    hover: Option<usize>,
) -> Result<Raster, SnapshotError> {
    if input.items != snapshot.names.len() || input.dpi != snapshot.dpi {
        return Err(SnapshotError::Layout("snapshot and layout disagree"));
    }
    let items: Vec<_> = snapshot
        .names
        .iter()
        .zip(&snapshot.dimensions)
        .map(|(name, &icon_size)| Item { name, icon_size })
        .collect();
    let framed = frame(input, appearance, &snapshot.folder_name, &items, hover)
        .map_err(SnapshotError::Layout)?;
    render_frame(sta, &framed, &snapshot.icons).map_err(SnapshotError::Raster)
}

#[cfg(test)]
mod tests {
    use super::super::paint::Backdrop;
    use super::*;
    use std::{fs, path::PathBuf};
    fn appearance() -> Appearance {
        Appearance {
            show_folder_name: false,
            show_item_count: false,
            rounded: true,
            backdrop: Backdrop::Solid,
            opacity_percent: 45,
        }
    }
    fn input(n: usize) -> LayoutInput {
        LayoutInput {
            items: n,
            columns: 0,
            rows: 0,
            padding: 20,
            header: false,
            scroll_row: 0,
            dpi: 96,
            work_width: 1920,
            work_height: 1080,
        }
    }
    #[test]
    fn actual_frame_draws_icon_over_semitransparent_panel() {
        let sta = StaApartment::initialize().unwrap();
        let items = [Item {
            name: "synthetic",
            icon_size: Some((1, 1)),
        }];
        let f = frame(input(1), appearance(), "", &items, Some(0)).unwrap();
        let icon = BgraBitmap::new(1, 1, 4, vec![0, 0, 255, 255]).unwrap();
        let r = render_frame(&sta, &f, &[Some(icon)]).unwrap();
        let rect = f.cells[0].icon_rect.unwrap();
        let x = ((rect.left + rect.right) / 2.0) as usize;
        let y = ((rect.top + rect.bottom) / 2.0) as usize;
        let offset = (y * r.width as usize + x) * 4;
        assert_eq!(&r.pixels[offset..offset + 4], &[0, 0, 255, 255]);
        let bg = (20 * r.width as usize + 20) * 4;
        assert!(r.pixels[bg + 3] > 0 && r.pixels[bg + 3] < 255);
    }
    #[test]
    fn separate_mta_shell_snapshot_and_sta_renderer() {
        let folder =
            std::env::temp_dir().join(format!("dock-offscreen-fixture-{}", std::process::id()));
        fs::create_dir(&folder).expect("new isolated fixture");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        fs::write(folder.join("Synthetic.txt"), []).unwrap();
        fs::create_dir(folder.join("Subfolder")).unwrap();
        let prepared = std::thread::spawn(move || {
            let provider = ShellIconProvider::new().unwrap();
            let mut model = FolderModel::default();
            model.refresh(&folder).unwrap();
            assert_eq!(model.entries().len(), 2);
            let snapshot = prepare_snapshot(&provider, &mut model, input(2), || false).unwrap();
            assert_eq!(snapshot.name_failures, 0);
            assert!(model.entries().iter().any(|entry| entry.icon().is_some()));
            let shared = model.entries()[0].icon().unwrap().shared_bytes();
            let reused = prepare_snapshot(&provider, &mut model, input(2), || false).unwrap();
            assert_eq!(reused.image_cache_hits, 2);
            assert!(std::sync::Arc::ptr_eq(
                &shared,
                &model.entries()[0].icon().unwrap().shared_bytes()
            ));
            assert!(matches!(
                prepare_snapshot(&provider, &mut model, input(2), || true),
                Err(SnapshotError::Cancelled)
            ));
            snapshot
        })
        .join()
        .unwrap();
        let sta = StaApartment::initialize().unwrap();
        let window = super::super::window::OwnedHiddenWindow::create(sta).unwrap();
        let raster =
            render_prepared(window.apartment(), &prepared, input(2), appearance(), None).unwrap();
        window
            .present_hidden_bgra(raster.width, raster.height, &raster.pixels)
            .unwrap();
        assert!(raster.pixels.chunks_exact(4).any(|p| p[3] == 255));
    }
}
