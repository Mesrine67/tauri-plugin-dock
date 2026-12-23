// SPDX-License-Identifier: GPL-3.0-or-later
// Based on Dock by Dolu (https://github.com/DoluTattoo).
// Pure drawing plan derived from native/dock/src/OverlayWindow.cpp.
//
// Positions are DIPs (the same unit consumed by Direct2D), while Layout
// retains physical-pixel hit-testing. This does not create or present a window.
use super::layout::{compute, Layout, LayoutInput};

const TITLE_HEIGHT: f32 = 26.0;
const CORNER: f32 = 16.0;
const HOVER_CORNER: f32 = 10.0;
const ICON: f32 = 48.0;
const ICON_TOP: f32 = 12.0;
const TEXT_GAP: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DipRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl DipRect {
    fn clipped(self, width: f32, height: f32) -> Option<Self> {
        let r = Self {
            left: self.left.clamp(0.0, width),
            top: self.top.clamp(0.0, height),
            right: self.right.clamp(0.0, width),
            bottom: self.bottom.clamp(0.0, height),
        };
        (r.left < r.right && r.top < r.bottom).then_some(r)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backdrop {
    Solid,
    Acrylic,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Appearance {
    pub show_folder_name: bool,
    pub show_item_count: bool,
    pub rounded: bool,
    pub backdrop: Backdrop,
    /// Opacity of the panel body only; text and icons remain opaque.
    pub opacity_percent: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct Item<'a> {
    pub name: &'a str,
    /// Dimensions only; pixel ownership and validation are separate from paint.
    pub icon_size: Option<(u32, u32)>,
}

#[derive(Debug, PartialEq)]
pub struct Text<'a> {
    pub value: &'a str,
    pub rect: DipRect,
}

#[derive(Debug, PartialEq)]
pub struct Cell<'a> {
    pub index: usize,
    pub highlight: Option<DipRect>,
    pub highlight_corner: f32,
    pub icon_rect: Option<DipRect>,
    pub label: Option<Text<'a>>,
}

#[derive(Debug)]
pub struct Frame<'a> {
    pub layout: Layout,
    pub dpi: u32,
    pub body: DipRect,
    pub border: DipRect,
    pub body_corner: f32,
    /// Acrylic's rounded clipping belongs to the window compositor, not D2D.
    pub compositor_rounds: bool,
    pub body_opacity: f32,
    pub title: Option<(String, DipRect)>,
    pub empty: Option<DipRect>,
    pub cells: Vec<Cell<'a>>,
}

pub fn frame<'a>(
    input: LayoutInput,
    appearance: Appearance,
    folder_name: &str,
    items: &'a [Item<'a>],
    hover: Option<usize>,
) -> Result<Frame<'a>, &'static str> {
    if input.items != items.len()
        || input.header != (appearance.show_folder_name || appearance.show_item_count)
        || !(10..=100).contains(&appearance.opacity_percent)
    {
        return Err("inconsistent paint input");
    }
    let layout = compute(input)?;
    let scale = input.dpi as f32 / 96.0;
    let width = layout.width as f32 / scale;
    let height = layout.height as f32 / scale;
    let p = input.padding as f32;
    let grid_top = p + if input.header { 34.0 } else { 0.0 };
    let clip = |r: DipRect| r.clipped(width, height);
    let border = clip(DipRect {
        left: 0.5,
        top: 0.5,
        right: width - 0.5,
        bottom: height - 0.5,
    })
    .ok_or("panel too small for border")?;
    let body = if appearance.backdrop == Backdrop::Acrylic {
        DipRect {
            left: 0.0,
            top: 0.0,
            right: width,
            bottom: height,
        }
    } else {
        border
    };
    let body_corner = if appearance.backdrop == Backdrop::Solid && appearance.rounded {
        CORNER.min((width - 1.0) / 2.0).min((height - 1.0) / 2.0)
    } else {
        0.0
    };
    let title = if input.header {
        let mut title = if appearance.show_folder_name {
            folder_name.to_string()
        } else {
            String::new()
        };
        if appearance.show_item_count {
            if !title.is_empty() {
                title.push_str("   \u{00b7}   ");
            }
            title.push_str(&format!(
                "{} {}",
                items.len(),
                if items.len() == 1 { "item" } else { "items" }
            ));
        }
        clip(DipRect {
            left: p,
            top: p - 2.0,
            right: width - p,
            bottom: p + TITLE_HEIGHT,
        })
        .map(|r| (title, r))
    } else {
        None
    };
    let empty = if items.is_empty() {
        clip(DipRect {
            left: p,
            top: grid_top,
            right: width - p,
            bottom: height - p,
        })
    } else {
        None
    };
    let cells = layout
        .cells
        .iter()
        .enumerate()
        .map(|(visible, r)| {
            let index = layout.first_item + visible;
            let item = &items[index];
            // Layout already rounded to physical pixels. Convert those exact cell
            // edges back to logical coordinates so drawing cannot drift from hit testing.
            let left = r.left as f32 / scale;
            let top = r.top as f32 / scale;
            let right = r.right as f32 / scale;
            let bottom = r.bottom as f32 / scale;
            let highlight = (hover == Some(index))
                .then(|| {
                    clip(DipRect {
                        left: left + 4.0,
                        top: top + 4.0,
                        right: right - 4.0,
                        bottom: bottom - 4.0,
                    })
                })
                .flatten();
            let icon_rect = item.icon_size.and_then(|(w, h)| {
                if w == 0 || h == 0 {
                    return None;
                }
                let w = w as f32;
                let h = h as f32;
                let fit = (ICON / w).min(ICON / h);
                let dw = w * fit;
                let dh = h * fit;
                let x = left + (right - left - dw) / 2.0;
                let y = top + ICON_TOP + (ICON - dh) / 2.0;
                clip(DipRect {
                    left: x,
                    top: y,
                    right: x + dw,
                    bottom: y + dh,
                })
            });
            let label = clip(DipRect {
                left: left + 2.0,
                top: top + ICON_TOP + ICON + TEXT_GAP,
                right: right - 2.0,
                bottom: bottom - 2.0,
            })
            .map(|rect| Text {
                value: item.name,
                rect,
            });
            Cell {
                index,
                highlight,
                highlight_corner: if appearance.rounded {
                    HOVER_CORNER
                } else {
                    0.0
                },
                icon_rect,
                label,
            }
        })
        .collect();
    Ok(Frame {
        layout,
        dpi: input.dpi,
        body,
        border,
        body_corner,
        compositor_rounds: appearance.backdrop == Backdrop::Acrylic && appearance.rounded,
        body_opacity: appearance.opacity_percent as f32 / 100.0,
        title,
        empty,
        cells,
    })
}

/// Independent layered-window fade. Legacy uses a 0.16 step per animation
/// tick; represent it exactly in thousandths to avoid stalled float equality.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fade {
    alpha: u16,
    target: u16,
}
impl Fade {
    pub fn set_visible(&mut self, showing: bool, animated: bool) {
        self.target = if showing { 1000 } else { 0 };
        if !animated {
            self.alpha = self.target;
        }
    }
    /// True if the next frame changes. A settled animation needs no timer.
    pub fn tick(&mut self) -> bool {
        let old = self.alpha;
        if self.alpha < self.target {
            self.alpha = self.alpha.saturating_add(160).min(self.target);
        } else if self.alpha > self.target {
            self.alpha = self.alpha.saturating_sub(160).max(self.target);
        }
        old != self.alpha
    }
    pub fn alpha_byte(self) -> u8 {
        ((u32::from(self.alpha) * 255 + 500) / 1000) as u8
    }
    pub fn is_animating(self) -> bool {
        self.alpha != self.target
    }
    pub fn is_visible(self) -> bool {
        self.target > 0 || self.alpha > 0
    }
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
    fn appearance() -> Appearance {
        Appearance {
            show_folder_name: false,
            show_item_count: false,
            rounded: true,
            backdrop: Backdrop::Solid,
            opacity_percent: 45,
        }
    }
    #[test]
    fn icon_letterbox_and_label_match_legacy() {
        let items = [Item {
            name: "sample",
            icon_size: Some((96, 48)),
        }; 9];
        let f = frame(input(9), appearance(), "folder", &items, Some(0)).unwrap();
        let c = &f.cells[0];
        assert_eq!(
            c.icon_rect,
            Some(DipRect {
                left: 44.0,
                top: 44.0,
                right: 92.0,
                bottom: 68.0
            })
        );
        assert_eq!(
            c.label.as_ref().unwrap().rect,
            DipRect {
                left: 22.0,
                top: 88.0,
                right: 114.0,
                bottom: 116.0
            }
        );
        assert_eq!(
            c.highlight,
            Some(DipRect {
                left: 24.0,
                top: 24.0,
                right: 112.0,
                bottom: 114.0
            })
        );
        assert_eq!(c.highlight_corner, 10.0);
        assert!(f.cells[1].highlight.is_none());
        assert_eq!(f.body_opacity, 0.45);
    }
    #[test]
    fn header_empty_and_backdrop() {
        let a = Appearance {
            show_folder_name: true,
            show_item_count: true,
            backdrop: Backdrop::Acrylic,
            ..appearance()
        };
        let f = frame(
            LayoutInput {
                header: true,
                ..input(0)
            },
            a,
            "Folder",
            &[],
            None,
        )
        .unwrap();
        assert_eq!(f.title.as_ref().unwrap().0, "Folder   \u{00b7}   0 items");
        assert_eq!(f.body_corner, 0.0);
        assert!(f.compositor_rounds && f.empty.is_some() && f.cells.is_empty());
    }
    #[test]
    fn absolute_hover_after_scroll_and_no_invalid_icon() {
        let items = [Item {
            name: "sample",
            icon_size: Some((0, 48)),
        }; 10];
        let f = frame(
            LayoutInput {
                columns: 3,
                rows: 2,
                scroll_row: usize::MAX,
                dpi: 144,
                ..input(10)
            },
            appearance(),
            "folder",
            &items,
            Some(6),
        )
        .unwrap();
        assert_eq!(f.cells[0].index, 6);
        assert!(f.cells[0].highlight.is_some() && f.cells[0].icon_rect.is_none());
        assert_eq!(f.cells.len(), 4);
        for c in &f.cells {
            let r = c.label.as_ref().unwrap().rect;
            assert!(
                r.left >= 0.0
                    && r.top >= 0.0
                    && r.right <= f.layout.width as f32 / 1.5
                    && r.bottom <= f.layout.height as f32 / 1.5
            );
        }
    }
    #[test]
    fn inconsistent_inputs_fail_closed() {
        assert!(frame(input(1), appearance(), "folder", &[], None).is_err());
        assert!(frame(
            input(0),
            Appearance {
                opacity_percent: 0,
                ..appearance()
            },
            "folder",
            &[],
            None
        )
        .is_err());
        assert!(frame(
            input(0),
            Appearance {
                show_item_count: true,
                ..appearance()
            },
            "folder",
            &[],
            None
        )
        .is_err());
    }
    #[test]
    fn fade_finishes_and_reverses_without_reset() {
        let mut f = Fade::default();
        assert!(!f.is_visible() && !f.tick());
        f.set_visible(true, true);
        assert!(f.is_visible() && f.is_animating());
        for _ in 0..3 {
            assert!(f.tick())
        }
        let a = f.alpha_byte();
        assert!(a > 0 && a < 255);
        f.set_visible(false, true);
        assert!(f.tick() && f.alpha_byte() < a);
        f.set_visible(true, true);
        for _ in 0..7 {
            f.tick();
        }
        assert_eq!(f.alpha_byte(), 255);
        assert!(!f.is_animating() && !f.tick());
        f.set_visible(false, false);
        assert_eq!(f.alpha_byte(), 0);
        assert!(!f.is_visible());
    }
}
