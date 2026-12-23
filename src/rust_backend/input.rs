// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure bounded viewport input. Receipts are item indices, never file paths or actions.
use super::layout::Layout;
use std::collections::VecDeque;

const MAX_PENDING: usize = 64;
const WHEEL_DELTA: i32 = 120;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputEvent {
    Move(i32, i32),
    Leave,
    Dismiss,
    Down(i32, i32),
    Up(i32, i32),
    Wheel { x: i32, y: i32, delta: i16 },
}

#[derive(Default)]
pub struct InputQueue {
    events: VecDeque<InputEvent>,
    overflow: bool,
}
impl InputQueue {
    pub fn push(&mut self, event: InputEvent) {
        if self.overflow {
            return;
        }
        // Coalesce only contiguous mouse moves, never across button/wheel boundaries.
        if matches!(event, InputEvent::Move(..))
            && matches!(self.events.back(), Some(InputEvent::Move(..)))
        {
            *self.events.back_mut().unwrap() = event;
            return;
        }
        if self.events.len() == MAX_PENDING {
            // A missing down/up boundary can cause false activation. Fail closed.
            self.events.clear();
            self.overflow = true;
            return;
        }
        self.events.push_back(event);
    }
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && !self.overflow
    }
    pub fn clear(&mut self) {
        self.events.clear();
        self.overflow = false;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewportReceipt {
    /// Unique within the owning HWND, for revalidating an eventual action.
    pub frame: u64,
    pub scroll_row: usize,
    pub hover: Option<usize>,
    pub clicked: Option<usize>,
    pub dismissed: bool,
    pub redraw: bool,
    pub overflowed: bool,
    pub interacted: bool,
}

#[derive(Default)]
pub struct Viewport {
    layout: Option<Layout>,
    frame: u64,
    row: usize,
    rendered_hover: Option<usize>,
    pointer: Option<(i32, i32)>,
    pressed: Option<usize>,
    wheel_remainder: i32,
}
impl Viewport {
    pub fn install(
        &mut self,
        layout: Layout,
        rendered_hover: Option<usize>,
    ) -> Result<(), &'static str> {
        self.frame = self
            .frame
            .checked_add(1)
            .ok_or("viewport generation exhausted")?;
        self.row = layout.scroll_row;
        self.rendered_hover = rendered_hover;
        self.pressed = None;
        self.layout = Some(layout);
        Ok(())
    }
    pub fn invalidate(&mut self) {
        self.layout = None;
        self.pressed = None;
    }
    pub fn reset(&mut self) {
        self.pointer = None;
        self.pressed = None;
        self.wheel_remainder = 0;
        if let Some(layout) = &self.layout {
            self.row = layout.scroll_row;
        }
    }
    /// An action may refer only to a currently rendered, unscrolled cell.
    pub fn matches_frame(&self, frame: u64, index: usize) -> bool {
        self.frame == frame
            && self.layout.as_ref().is_some_and(|layout| {
                self.row == layout.scroll_row
                    && index
                        .checked_sub(layout.first_item)
                        .is_some_and(|cell| cell < layout.cells.len())
            })
    }
    fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        // Never translate a click through a desired but not yet rasterized row.
        if self.row != layout.scroll_row {
            return None;
        }
        layout.hit_test(x, y)
    }
    pub fn drain(&mut self, queue: &mut InputQueue) -> Option<ViewportReceipt> {
        if self.layout.is_none() {
            queue.clear();
            return None;
        }
        let interacted = !queue.is_empty();
        let overflowed = queue.overflow;
        if overflowed {
            self.reset();
        }
        let mut clicked = None;
        let mut dismissed = false;
        while let Some(event) = queue.events.pop_front() {
            match event {
                InputEvent::Move(x, y) => {
                    self.pointer = Some((x, y));
                }
                InputEvent::Dismiss => {
                    dismissed = true;
                    clicked = None;
                    self.reset();
                }
                InputEvent::Leave => {
                    self.pointer = None;
                    self.pressed = None;
                    self.wheel_remainder = 0;
                    clicked = None;
                }
                InputEvent::Down(x, y) => {
                    self.pointer = Some((x, y));
                    self.pressed = self.hit(x, y);
                }
                InputEvent::Up(x, y) => {
                    self.pointer = Some((x, y));
                    let hit = self.hit(x, y);
                    if self.pressed.take().is_some_and(|p| Some(p) == hit) {
                        clicked = hit;
                    }
                }
                InputEvent::Wheel { x, y, delta } => {
                    self.pressed = None;
                    clicked = None;
                    let layout = self.layout.as_ref().unwrap();
                    if x >= 0 && y >= 0 && x < layout.width && y < layout.height {
                        self.pointer = Some((x, y));
                        let total = self.wheel_remainder + i32::from(delta);
                        let steps = total / WHEEL_DELTA;
                        self.wheel_remainder = total % WHEEL_DELTA;
                        let max = layout.total_rows - layout.rows;
                        self.row = if steps >= 0 {
                            self.row.saturating_sub(steps as usize)
                        } else {
                            self.row.saturating_add((-steps) as usize).min(max)
                        };
                    } else {
                        self.pointer = None;
                        self.wheel_remainder = 0;
                    }
                }
            }
        }
        queue.clear();
        if dismissed {
            self.reset();
        }
        let layout = self.layout.as_ref().unwrap();
        let hover = self.pointer.and_then(|(x, y)| self.hit(x, y));
        Some(ViewportReceipt {
            frame: self.frame,
            scroll_row: self.row,
            hover,
            clicked: if dismissed { None } else { clicked },
            dismissed,
            redraw: self.row != layout.scroll_row || hover != self.rendered_hover,
            overflowed,
            interacted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::layout::{compute, LayoutInput};
    use super::*;
    fn layout(row: usize) -> Layout {
        compute(LayoutInput {
            items: 10,
            columns: 2,
            rows: 1,
            padding: 20,
            header: false,
            scroll_row: row,
            dpi: 96,
            work_width: 800,
            work_height: 600,
        })
        .unwrap()
    }
    fn position(l: &Layout, index: usize) -> (i32, i32) {
        (l.cells[index].left + 1, l.cells[index].top + 1)
    }
    #[test]
    fn hover_click_scroll_and_refresh_use_absolute_indices() {
        let mut v = Viewport::default();
        let mut q = InputQueue::default();
        let l = layout(0);
        let (x, y) = position(&l, 0);
        v.install(l, None).unwrap();
        q.push(InputEvent::Move(x, y));
        q.push(InputEvent::Down(x, y));
        q.push(InputEvent::Up(x, y));
        let a = v.drain(&mut q).unwrap();
        assert_eq!((a.hover, a.clicked), (Some(0), Some(0)));
        q.push(InputEvent::Wheel { x, y, delta: -60 });
        assert_eq!(v.drain(&mut q).unwrap().scroll_row, 0);
        q.push(InputEvent::Wheel { x, y, delta: -60 });
        q.push(InputEvent::Down(x, y));
        q.push(InputEvent::Up(x, y));
        let b = v.drain(&mut q).unwrap();
        assert_eq!((b.scroll_row, b.hover, b.clicked), (1, None, None));
        assert!(b.redraw);
        v.install(layout(1), None).unwrap();
        q.push(InputEvent::Down(x, y));
        q.push(InputEvent::Up(x, y));
        let c = v.drain(&mut q).unwrap();
        assert_ne!(c.frame, a.frame);
        assert_eq!((c.hover, c.clicked), (Some(2), Some(2)));
        q.push(InputEvent::Wheel {
            x,
            y,
            delta: i16::MIN,
        });
        assert_eq!(v.drain(&mut q).unwrap().scroll_row, 4);
        q.push(InputEvent::Wheel {
            x,
            y,
            delta: i16::MAX,
        });
        assert_eq!(v.drain(&mut q).unwrap().scroll_row, 0);
    }
    #[test]
    fn dismissal_revokes_clicks_before_and_after_the_event() {
        let mut v = Viewport::default();
        let mut q = InputQueue::default();
        let l = layout(0);
        let (x, y) = position(&l, 0);
        v.install(l, None).unwrap();
        q.push(InputEvent::Down(x, y));
        q.push(InputEvent::Up(x, y));
        q.push(InputEvent::Dismiss);
        q.push(InputEvent::Down(x, y));
        q.push(InputEvent::Up(x, y));
        q.push(InputEvent::Down(x, y));
        let result = v.drain(&mut q).unwrap();
        assert!(result.dismissed && result.interacted);
        assert_eq!(result.clicked, None);
        q.push(InputEvent::Up(x, y));
        assert_eq!(v.drain(&mut q).unwrap().clicked, None);
    }
    #[test]
    fn coalescing_overflow_leave_and_frame_changes_never_invent_clicks() {
        let mut v = Viewport::default();
        let mut q = InputQueue::default();
        let l = layout(0);
        let (x, y) = position(&l, 0);
        v.install(l, None).unwrap();
        for _ in 0..1000 {
            q.push(InputEvent::Move(x, y));
        }
        assert_eq!(q.events.len(), 1);
        q.push(InputEvent::Down(x, y));
        q.push(InputEvent::Leave);
        q.push(InputEvent::Up(x, y));
        assert_eq!(v.drain(&mut q).unwrap().clicked, None);
        q.push(InputEvent::Down(x, y));
        v.drain(&mut q);
        v.install(layout(0), None).unwrap();
        q.push(InputEvent::Up(x, y));
        assert_eq!(v.drain(&mut q).unwrap().clicked, None);
        for _ in 0..1000 {
            q.push(InputEvent::Down(x, y));
            q.push(InputEvent::Up(x, y));
        }
        let result = v.drain(&mut q).unwrap();
        assert!(result.overflowed);
        assert_eq!(result.clicked, None);
        v.invalidate();
        assert!(v.drain(&mut q).is_none());
    }
}
