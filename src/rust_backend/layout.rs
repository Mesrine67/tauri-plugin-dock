// SPDX-License-Identifier: GPL-3.0-or-later
// Based on Dock by Dolu (https://github.com/DoluTattoo).
// Rust port of grid geometry from native/dock/src/OverlayWindow.cpp.

const CELL_W: f32 = 96.0;
const CELL_H: f32 = 98.0;
const MIN_WIDTH: f32 = 280.0;
pub const MAX_ITEMS: usize = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LayoutInput {
    pub items: usize,
    pub columns: usize,
    pub rows: usize,
    pub padding: u32,
    pub header: bool,
    pub scroll_row: usize,
    pub dpi: u32,
    pub work_width: u32,
    pub work_height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub columns: usize,
    pub rows: usize,
    pub total_rows: usize,
    pub scroll_row: usize,
    pub first_item: usize,
    pub width: i32,
    pub height: i32,
    pub cells: Vec<Rect>,
}

impl Layout {
    /// Return the absolute item index rather than the viewport index.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<usize> {
        self.cells
            .iter()
            .position(|r| r.contains(x, y))
            .map(|i| self.first_item + i)
    }
}

/// Geometry only, no Windows calls. Oversized panels are rejected instead of
/// producing invalid clamp bounds or inaccessible cells on tiny work areas.
pub fn compute(input: LayoutInput) -> Result<Layout, &'static str> {
    if input.dpi == 0
        || input.dpi > 960
        || input.work_width == 0
        || input.work_height == 0
        || input.work_width > 100_000
        || input.work_height > 100_000
        || input.columns > 10
        || input.rows > 10
        || input.padding > 60
        || input.items > MAX_ITEMS
    {
        return Err("invalid layout input");
    }
    let scale = input.dpi as f32 / 96.0;
    let work_w = input.work_width as f32 / scale;
    let work_h = input.work_height as f32 / scale;
    let p = input.padding as f32;
    let n = input.items;
    let requested = match (input.columns, input.rows) {
        (c, _) if c != 0 => c,
        (_, r) if r != 0 => n.div_ceil(r).max(1),
        _ => (n.max(1) as f32).sqrt().ceil() as usize,
    };
    let max_columns = if input.columns == 0 && input.rows == 0 {
        8
    } else {
        12
    };
    let available_columns = ((work_w - p * 2.0) / CELL_W).floor() as usize;
    let columns = requested
        .min(max_columns)
        .min(available_columns.max(1))
        .max(1);
    let total_rows = n.div_ceil(columns).max(1);
    let grid_top = p + if input.header { 34.0 } else { 0.0 };
    let available_rows = ((work_h - grid_top - p) / CELL_H).floor() as usize;
    let rows = total_rows
        .min(available_rows.max(1))
        .min(12)
        .min(if input.rows == 0 { 12 } else { input.rows });
    let scroll_row = input.scroll_row.min(total_rows - rows);
    let first_item = (scroll_row * columns).min(n);
    let visible = (n - first_item).min(columns * rows);
    let grid_w = columns as f32 * CELL_W;
    let width_dip = (grid_w + 2.0 * p).max(MIN_WIDTH).min(work_w);
    let height_dip = grid_top + if n == 0 { 60.0 } else { rows as f32 * CELL_H } + p;
    if (n > 0 && grid_w + 2.0 * p > work_w) || height_dip > work_h {
        return Err("work area too small for Dock");
    }
    let px = |dip: f32| (dip * scale).round() as i32;
    let left = (width_dip - grid_w) / 2.0;
    let cells = (0..visible)
        .map(|i| {
            let x = left + (i % columns) as f32 * CELL_W;
            let y = grid_top + (i / columns) as f32 * CELL_H;
            Rect {
                left: px(x),
                top: px(y),
                right: px(x + CELL_W),
                bottom: px(y + CELL_H),
            }
        })
        .collect();
    Ok(Layout {
        columns,
        rows,
        total_rows,
        scroll_row,
        first_item,
        width: px(width_dip).min(input.work_width as i32),
        height: px(height_dip).min(input.work_height as i32),
        cells,
    })
}

/// Position at the left of the work area, vertically centered, with physical
/// pixel offsets. i64 arithmetic handles negative coordinates and avoids overflow.
pub fn place(work: Rect, layout: &Layout, dx: i32, dy: i32) -> Result<(i32, i32), &'static str> {
    place_extent(work, layout.width, layout.height, dx, dy)
}
pub fn place_extent(
    work: Rect,
    width: i32,
    height: i32,
    dx: i32,
    dy: i32,
) -> Result<(i32, i32), &'static str> {
    let (left, top, right, bottom) = (
        i64::from(work.left),
        i64::from(work.top),
        i64::from(work.right),
        i64::from(work.bottom),
    );
    let (w, h) = (i64::from(width), i64::from(height));
    if w <= 0 || h <= 0 || right - left < w || bottom - top < h {
        return Err("panel does not fit work area");
    }
    let x = (left + i64::from(dx)).clamp(left, right - w);
    let y = (top + (bottom - top - h) / 2 + i64::from(dy)).clamp(top, bottom - h);
    Ok((x as i32, y as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn legacy_auto_grid() {
        let l = compute(input(9)).unwrap();
        assert_eq!((l.columns, l.rows, l.width, l.height), (3, 3, 328, 334));
        assert_eq!(
            l.cells[0],
            Rect {
                left: 20,
                top: 20,
                right: 116,
                bottom: 118
            }
        );
    }
    #[test]
    fn empty_panel() {
        let l = compute(input(0)).unwrap();
        assert_eq!((l.width, l.height, l.cells.len()), (280, 100, 0));
        assert_eq!(l.hit_test(20, 20), None);
    }
    #[test]
    fn dpi_and_header() {
        let l = compute(LayoutInput {
            dpi: 144,
            header: true,
            ..input(4)
        })
        .unwrap();
        assert_eq!((l.width, l.height), (420, 405));
        assert_eq!(l.cells[0].top, 81);
    }
    #[test]
    fn scroll_clamps_to_last_row_and_hit_test_is_absolute() {
        let l = compute(LayoutInput {
            columns: 3,
            rows: 2,
            scroll_row: usize::MAX,
            ..input(10)
        })
        .unwrap();
        assert_eq!(
            (l.total_rows, l.scroll_row, l.first_item, l.cells.len()),
            (4, 2, 6, 4)
        );
        let r = l.cells[0];
        assert_eq!(l.hit_test(r.left, r.top), Some(6));
        assert_eq!(l.hit_test(r.right, r.top), Some(7));
    }
    #[test]
    fn negative_monitor_and_offset_clamp() {
        let l = compute(input(1)).unwrap();
        let work = Rect {
            left: -1920,
            top: -100,
            right: 0,
            bottom: 980,
        };
        assert_eq!(place(work, &l, i32::MIN, i32::MAX), Ok((-1920, 842)));
    }
    #[test]
    fn rejects_tiny_work_area_and_invalid_settings() {
        assert!(compute(LayoutInput {
            work_width: 50,
            ..input(1)
        })
        .is_err());
        assert!(compute(LayoutInput {
            work_height: 50,
            ..input(1)
        })
        .is_err());
        assert!(compute(LayoutInput { dpi: 0, ..input(1) }).is_err());
        assert!(compute(input(97)).is_err());
    }
    #[test]
    fn maximum_grid_stays_bounded() {
        for dpi in [96, 120, 144, 192, 288] {
            for n in 0..=96 {
                let l = compute(LayoutInput { dpi, ..input(n) }).unwrap();
                assert!(l.width <= 1920 && l.height <= 1080);
                assert!(l.first_item + l.cells.len() <= n);
                assert!(l.cells.iter().all(|r| r.left >= 0
                    && r.top >= 0
                    && r.right <= l.width
                    && r.bottom <= l.height));
            }
        }
    }
}
