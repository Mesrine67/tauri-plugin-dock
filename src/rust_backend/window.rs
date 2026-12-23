//! Experimental owner-thread Win32/COM primitives for a private window.
//! No process DPI changes, host/foreign HWND control or input hooks.
use super::input::{InputEvent, InputQueue, Viewport, ViewportReceipt};
use super::layout::{place_extent, Layout, Rect};
#[cfg(feature = "rust-native-d2d")]
use super::paint::{Backdrop, Fade};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "rust-native-d2d")]
use std::{thread, time::Duration};
#[cfg(feature = "rust-native-d2d")]
use windows_sys::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
};
#[cfg(feature = "rust-native-d2d")]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SetCursorPos, SetForegroundWindow, HWND_TOPMOST,
};

use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
    Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetMonitorInfoW,
        MonitorFromPoint, MonitorFromWindow, ScreenToClient, SelectObject, AC_SRC_ALPHA,
        AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP,
        HDC, HGDIOBJ, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    },
    System::{
        Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
        LibraryLoader::GetModuleHandleW,
        Threading::{GetCurrentProcessId, GetCurrentThreadId},
    },
    UI::{
        HiDpi::{
            GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
        Input::KeyboardAndMouse::{TrackMouseEvent, TME_CANCEL, TME_LEAVE, TRACKMOUSEEVENT},
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassNameW, GetCursorPos,
            GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId,
            IsWindowVisible, LoadCursorW, RegisterClassW, SetCursor, SetWindowLongPtrW,
            SetWindowPos, UnregisterClassW, UpdateLayeredWindow, GWLP_USERDATA, HTCLIENT,
            IDC_ARROW, IDC_HAND, MA_NOACTIVATE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, ULW_ALPHA, WM_CANCELMODE,
            WM_CAPTURECHANGED, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_LBUTTONDOWN,
            WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONUP,
            WM_SETCURSOR, WM_SETTINGCHANGE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_POPUP,
        },
    },
};

/// One balanced COM STA initialization, affine to the caller's thread.
/// Construct only on the dedicated native worker, never on the Tauri host.
pub struct StaApartment {
    owner_thread: u32,
    _thread_local: PhantomData<Rc<()>>,
}

impl StaApartment {
    /// Returns the Windows HRESULT on failure (including changed apartment mode).
    pub fn initialize() -> Result<Self, i32> {
        // SAFETY: null is the required reserved argument. Every successful
        // initialization, including S_FALSE, is balanced by this guard.
        let result = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
        if result < 0 {
            return Err(result);
        }
        Ok(Self {
            owner_thread: unsafe { GetCurrentThreadId() },
            _thread_local: PhantomData,
        })
    }
}

impl Drop for StaApartment {
    fn drop(&mut self) {
        // The !Send/!Sync guard cannot leave its owner thread in safe Rust.
        debug_assert_eq!(self.owner_thread, unsafe { GetCurrentThreadId() });
        unsafe { CoUninitialize() };
    }
}

/// Scoped exclusively to the dedicated native worker, never the Tauri host.
struct PerMonitorDpi(DPI_AWARENESS_CONTEXT);
impl PerMonitorDpi {
    fn enter() -> io::Result<Self> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(previous))
    }
}
impl Drop for PerMonitorDpi {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

/// Monitor coordinates as returned by Win32, in the caller's DPI context.
/// Negative origins are valid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    fn from_win32(rect: RECT) -> io::Result<Self> {
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty monitor rectangle",
            ));
        }
        Ok(Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        })
    }

    pub fn extent(self) -> (u32, u32) {
        (
            (i64::from(self.right) - i64::from(self.left)) as u32,
            (i64::from(self.bottom) - i64::from(self.top)) as u32,
        )
    }
}

/// Snapshot of the effective window DPI and current nearest monitor work area.
/// The DPI is the value for this window's existing DPI-awareness context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowMetrics {
    pub dpi: NonZeroU32,
    pub work_area: ScreenRect,
}

/// A monitor/layout lease scoped to this window and its display revision.
/// It cannot be constructed by a host or applied to a replacement HWND.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MonitorTicket {
    pub metrics: WindowMetrics,
    window_id: u64,
    revision: isize,
}

/// The OS may accept a documented DWM request without actually composing an
/// acrylic material behind a layered HWND; visible parity still needs a recipe.
#[cfg(feature = "rust-native-d2d")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackdropStatus {
    Solid,
    AcrylicDwmRequested,
    SolidFallback,
}
#[cfg(feature = "rust-native-d2d")]
impl BackdropStatus {
    pub(super) fn effective(self) -> Backdrop {
        match self {
            Self::AcrylicDwmRequested => Backdrop::Acrylic,
            Self::Solid | Self::SolidFallback => Backdrop::Solid,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowState {
    pub monitor: MonitorTicket,
    pub bounds: ScreenRect,
    pub surface_ready: bool,
    pub visible: bool,
    pub foreground: bool,
    #[cfg(feature = "rust-native-d2d")]
    pub backdrop: BackdropStatus,
}

static NEXT_CLASS: AtomicU64 = AtomicU64::new(1);
// WM_MOUSELEAVE (winuser.h): windows-sys places this single constant in UI_Controls.
const WM_MOUSELEAVE: u32 = 0x02A3;
const QUIET_POSITION: u32 = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER;
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn monitor_work_area(monitor: HMONITOR) -> io::Result<ScreenRect> {
    if monitor.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no nearest monitor",
        ));
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    ScreenRect::from_win32(info.rcWork)
}

#[derive(Default)]
struct InputSink {
    pending: RefCell<InputQueue>,
    tracking: Cell<bool>,
    layout: RefCell<Option<Layout>>,
}
impl InputSink {
    fn push(&self, event: InputEvent) {
        if let Ok(mut queue) = self.pending.try_borrow_mut() {
            queue.push(event);
        }
    }
    fn invalidate_layout(&self) {
        self.layout.borrow_mut().take();
    }
    fn hand_at(&self, x: i32, y: i32) -> bool {
        self.layout.try_borrow().ok().is_some_and(|layout| {
            layout
                .as_ref()
                .is_some_and(|layout| layout.hit_test(x, y).is_some())
        })
    }
    fn clear(&self) {
        if let Ok(mut queue) = self.pending.try_borrow_mut() {
            queue.clear();
        }
    }
}
thread_local! {
    // Owner-thread map contains only HWNDs created by this private class.
    // No raw Rust pointers or user payload in Win32 messages.
    static INPUT_SINKS: RefCell<HashMap<usize,Rc<InputSink>>> = RefCell::new(HashMap::new());
}
fn input_sink(hwnd: HWND) -> Option<Rc<InputSink>> {
    INPUT_SINKS
        .try_with(|map| map.try_borrow().ok()?.get(&(hwnd as usize)).cloned())
        .ok()
        .flatten()
}
fn signed_pair(value: LPARAM) -> (i32, i32) {
    let v = value as u32;
    (
        i32::from(v as u16 as i16),
        i32::from((v >> 16) as u16 as i16),
    )
}
fn track_leave(hwnd: HWND, sink: &InputSink) {
    if sink.tracking.get() {
        return;
    }
    let mut track = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    sink.tracking
        .set(unsafe { TrackMouseEvent(&mut track) } != 0);
}

fn stop_tracking(hwnd: HWND, sink: &InputSink) {
    if !sink.tracking.replace(false) {
        return;
    }
    let mut track = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_CANCEL | TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe { TrackMouseEvent(&mut track) };
}

/// Initially hidden, non-activating top-level window and its private registered class.
/// Its HWND is never exposed. The owned STA guard outlives window teardown;
/// the thread-local marker prevents moving/sharing ownership across threads.
pub struct OwnedHiddenWindow {
    hwnd: HWND,
    instance: HINSTANCE,
    class_name: Vec<u16>,
    owner_thread: u32,
    window_id: u64,
    surface: Cell<Option<MonitorTicket>>,
    retained_dib: RefCell<Option<OwnedDib>>,
    alpha: Cell<u8>,
    #[cfg(feature = "rust-native-d2d")]
    foreground_lease: Cell<Option<(HWND, u32, u32)>>,
    #[cfg(feature = "rust-native-d2d")]
    backdrop: Cell<BackdropStatus>,
    #[cfg(feature = "rust-native-d2d")]
    backdrop_request: Cell<Option<(Backdrop, bool)>>,
    input: Rc<InputSink>,
    viewport: RefCell<Viewport>,
    _apartment: StaApartment,
    _dpi: Option<PerMonitorDpi>,
    _thread_local: PhantomData<Rc<()>>,
}

impl OwnedHiddenWindow {
    pub fn create(apartment: StaApartment) -> io::Result<Self> {
        Self::create_inner(apartment, None)
    }
    /// One window per dedicated worker; scoped DPI context never touches the host.
    pub fn create_per_monitor(apartment: StaApartment) -> io::Result<Self> {
        Self::create_inner(apartment, Some(PerMonitorDpi::enter()?))
    }
    fn create_inner(apartment: StaApartment, dpi: Option<PerMonitorDpi>) -> io::Result<Self> {
        let owner_thread = unsafe { GetCurrentThreadId() };
        debug_assert_eq!(apartment.owner_thread, owner_thread);

        // A unique private class distinguishes our HWND from stale/reused or
        // foreign handles. It permits independent create/drop cycles.
        let id = NEXT_CLASS.fetch_add(1, Ordering::Relaxed);
        let class_name: Vec<u16> = format!("FxmpDockRustHidden_{}_{id}", unsafe {
            GetCurrentProcessId()
        })
        .encode_utf16()
        .chain([0])
        .collect();

        // SAFETY: null asks for the process module. No module reference is owned.
        let instance = unsafe { GetModuleHandleW(null()) };
        if instance.is_null() {
            return Err(io::Error::last_os_error());
        }
        let class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            lpfnWndProc: Some(hidden_window_proc),
            ..Default::default()
        };
        // SAFETY: the UTF-16 class name is terminated and stays alive through
        // creation and teardown; the callback is static and has a Win32 ABI.
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut window = Self {
            hwnd: null_mut(),
            instance,
            class_name,
            owner_thread,
            window_id: id,
            surface: Cell::new(None),
            retained_dib: RefCell::new(None),
            alpha: Cell::new(255),
            #[cfg(feature = "rust-native-d2d")]
            foreground_lease: Cell::new(None),
            #[cfg(feature = "rust-native-d2d")]
            backdrop: Cell::new(BackdropStatus::Solid),
            #[cfg(feature = "rust-native-d2d")]
            backdrop_request: Cell::new(None),
            input: Rc::new(InputSink::default()),
            viewport: RefCell::new(Viewport::default()),
            _apartment: apartment,
            _dpi: dpi,
            _thread_local: PhantomData,
        };
        // SAFETY: only our registered class is instantiated, without parent,
        // external handles/payload, WS_VISIBLE or activation. The callback
        // stores only a revision integer in this private class, no Rust pointer.
        window.hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                window.class_name.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if window.hwnd.is_null() {
            // Capture the error before Drop unregisters the class.
            return Err(io::Error::last_os_error());
        }
        INPUT_SINKS.with(|map| {
            map.borrow_mut()
                .insert(window.hwnd as usize, Rc::clone(&window.input))
        });
        Ok(window)
    }

    /// The class name and owning thread/process still identify our window.
    /// This also protects teardown against an invalid or recycled HWND.
    fn owns_window(&self) -> bool {
        if self.hwnd.is_null() || unsafe { GetCurrentThreadId() } != self.owner_thread {
            return false;
        }
        let mut process_id = 0;
        // SAFETY: all pointers are either Win32 handles or valid local output
        // storage. No message is sent to, and no state is changed on other HWNDs.
        let owner = unsafe { GetWindowThreadProcessId(self.hwnd, &mut process_id) };
        if owner != self.owner_thread || process_id != unsafe { GetCurrentProcessId() } {
            return false;
        }
        // Our private name is short (<64 UTF-16 units). A larger buffer avoids
        // accepting a longer class name truncated to our prefix.
        let mut name = [0u16; 128];
        let length = unsafe { GetClassNameW(self.hwnd, name.as_mut_ptr(), name.len() as i32) };
        length > 0 && name[..length as usize] == self.class_name[..self.class_name.len() - 1]
    }

    /// Borrow the thread-affine COM apartment for rendering on this owner.
    pub fn apartment(&self) -> &StaApartment {
        &self._apartment
    }

    /// Update the private hidden layered window's pixel surface and size.
    /// The caller supplies contiguous top-down premultiplied BGRA, not a GDI
    /// handle. This never shows, repositions or activates the window.
    pub fn present_hidden_bgra(&self, width: u32, height: u32, pixels: &[u8]) -> io::Result<()> {
        if !self.owns_window() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "owned window no longer exists",
            ));
        }
        // This experimental bridge is explicitly hidden-only.
        if unsafe { IsWindowVisible(self.hwnd) } != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "experimental window is not hidden",
            ));
        }
        // An arbitrary hidden test raster must never be shown.
        self.surface.set(None);
        self.input.clear();
        self.input.invalidate_layout();
        self.viewport.borrow_mut().invalidate();
        self.present_bgra(width, height, pixels, None)
    }

    fn present_bgra(
        &self,
        width: u32,
        height: u32,
        pixels: &[u8],
        destination: Option<POINT>,
    ) -> io::Result<()> {
        let size = checked_bgra_size(width, height, pixels)?;
        let dib = OwnedDib::create(size, pixels)?;
        self.present_dib(&dib, destination, self.alpha.get())?;
        *self.retained_dib.borrow_mut() = Some(dib);
        Ok(())
    }

    fn present_dib(&self, dib: &OwnedDib, destination: Option<POINT>, alpha: u8) -> io::Result<()> {
        // Reconfirm identity immediately before presentation.
        if !self.owns_window() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "window ownership changed",
            ));
        }
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: hwnd belongs to this creator thread and private class.
        // Our DIB has exactly the checked source extent and stays selected in
        // the memory DC for this call. NULL destination DC selects default
        // palette; NULL destination position preserves the current position.
        // ULW_ALPHA updates alpha/size only; no visibility or activation API.
        if unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                destination.as_ref().map_or(null(), |p| p as *const POINT),
                &dib.size,
                dib.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    /// Queries metrics only on the owned window, with no side effects.
    pub fn metrics(&self) -> io::Result<WindowMetrics> {
        if !self.owns_window() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "owned window no longer exists",
            ));
        }
        let dpi = NonZeroU32::new(unsafe { GetDpiForWindow(self.hwnd) })
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "window DPI unavailable"))?;
        let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        Ok(WindowMetrics {
            dpi,
            work_area: monitor_work_area(monitor)?,
        })
    }

    fn ticket(&self) -> io::Result<MonitorTicket> {
        let metrics = self.metrics()?;
        // No pointer payload; the dedicated WndProc owns this revision integer.
        let revision = unsafe { GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) };
        if revision == isize::MAX {
            return Err(io::Error::other("display revision exhausted"));
        }
        Ok(MonitorTicket {
            metrics,
            window_id: self.window_id,
            revision,
        })
    }

    pub fn validate_ticket(&self, ticket: MonitorTicket) -> io::Result<()> {
        let current = match self.ticket() {
            Ok(current) => current,
            Err(error) => {
                self.surface.set(None);
                let _ = self.set_visible(false);
                return Err(error);
            }
        };
        // Reject stale input without hiding a newer valid surface, but revoke
        // a previously visible frame if the actual monitor has drifted.
        if self.surface.get().is_some_and(|shown| shown != current) {
            self.surface.set(None);
            self.set_visible(false)?;
        }
        if current != ticket {
            return Err(invalid("stale monitor ticket; prepare a new snapshot"));
        }
        Ok(())
    }

    /// Hide and clear the old raster before choosing a monitor by physical
    /// coordinates. A tiny hidden anchor avoids selecting based on old size.
    pub fn prepare_monitor(&self, point: Option<(i32, i32)>) -> io::Result<MonitorTicket> {
        if !self.owns_window() {
            return Err(invalid("window ownership changed"));
        }
        self.set_visible(false)?;
        self.surface.set(None);
        self.retained_dib.borrow_mut().take();
        #[cfg(feature = "rust-native-d2d")]
        self.backdrop_request.set(None);
        self.input.invalidate_layout();
        self.viewport.borrow_mut().invalidate();
        unsafe { bump_revision(self.hwnd) };
        let monitor = match point {
            Some((x, y)) => unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) },
            None => unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) },
        };
        let area = monitor_work_area(monitor)?;
        if unsafe {
            SetWindowPos(
                self.hwnd,
                null_mut(),
                area.left,
                area.top,
                1,
                1,
                QUIET_POSITION,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let ticket = self.ticket()?;
        if ticket.metrics.work_area != area {
            return Err(invalid("monitor changed during selection"));
        }
        Ok(ticket)
    }

    /// Present only on the chosen monitor, using actual current DPI and a
    /// clamped physical placement. Resizing/moving cannot activate the HWND.
    /// No implicit show. A failed or invalidated frame cannot be shown.
    pub fn present_monitor_bgra(
        &self,
        ticket: MonitorTicket,
        offset: (i32, i32),
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> io::Result<()> {
        self.validate_ticket(ticket)?;
        checked_bgra_size(width, height, pixels)?;
        let a = ticket.metrics.work_area;
        let (x, y) = place_extent(
            Rect {
                left: a.left,
                top: a.top,
                right: a.right,
                bottom: a.bottom,
            },
            width as i32,
            height as i32,
            offset.0,
            offset.1,
        )
        .map_err(invalid)?;
        self.surface.set(None);
        self.input.clear();
        self.input.invalidate_layout();
        self.viewport.borrow_mut().invalidate();
        if let Err(error) = self
            .present_bgra(width, height, pixels, Some(POINT { x, y }))
            .and_then(|_| self.validate_ticket(ticket))
        {
            let _ = self.set_visible(false);
            return Err(error);
        }
        self.surface.set(Some(ticket));
        Ok(())
    }

    /// Install hit regions only after a successful monitor-aware presentation.
    /// Input accumulated during a replacement frame cannot click through.
    pub fn bind_input_layout(
        &self,
        ticket: MonitorTicket,
        layout: Layout,
        rendered_hover: Option<usize>,
    ) -> io::Result<()> {
        self.validate_ticket(ticket)?;
        let state = self.state()?;
        if !state.surface_ready
            || state.bounds.extent() != (layout.width as u32, layout.height as u32)
        {
            return Err(invalid("input layout does not match presented frame"));
        }
        self.input.clear();
        self.viewport
            .borrow_mut()
            .install(layout.clone(), rendered_hover)
            .map_err(invalid)?;
        *self.input.layout.borrow_mut() = Some(layout);
        Ok(())
    }

    /// Returns only bounded index/viewport receipts for the currently visible
    /// valid frame. No Shell operation or input hook; no activation side effect.
    pub fn poll_input(&self) -> io::Result<Option<ViewportReceipt>> {
        let state = self.state()?;
        if !state.surface_ready || !state.visible {
            self.input.clear();
            self.viewport.borrow_mut().reset();
            return Ok(None);
        }
        let result = self
            .viewport
            .borrow_mut()
            .drain(&mut self.input.pending.borrow_mut());
        Ok(result)
    }

    /// Reject pending input, hidden/stale surfaces or a replaced viewport.
    pub fn matches_input_frame(&self, frame: u64, index: usize) -> io::Result<bool> {
        let state = self.state()?;
        Ok(state.visible
            && state.surface_ready
            && self.input.pending.borrow().is_empty()
            && self.viewport.borrow().matches_frame(frame, index))
    }

    /// A snapshot reports actual HWND visibility, not merely a requested flag.
    /// Changes in work area/DPI or the private revision revoke the old frame.
    pub fn state(&self) -> io::Result<WindowState> {
        let monitor = match self.ticket() {
            Ok(monitor) => monitor,
            Err(error) => {
                self.surface.set(None);
                let _ = self.set_visible(false);
                return Err(error);
            }
        };
        let surface_ready = self.surface.get() == Some(monitor);
        if !surface_ready {
            self.surface.set(None);
            if unsafe { IsWindowVisible(self.hwnd) } != 0 {
                self.set_visible(false)?;
            }
        }
        let mut bounds = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut bounds) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(WindowState {
            monitor,
            bounds: ScreenRect::from_win32(bounds)?,
            surface_ready,
            visible: unsafe { IsWindowVisible(self.hwnd) } != 0,
            foreground: unsafe { GetForegroundWindow() } == self.hwnd,
            #[cfg(feature = "rust-native-d2d")]
            backdrop: self.backdrop.get(),
        })
    }

    /// Ask DWM for the documented transient-window material. If either the
    /// material or requested corner policy is unsupported, use software solid
    /// rendering and report the fallback instead of claiming native acrylic.
    #[cfg(feature = "rust-native-d2d")]
    pub(super) fn configure_backdrop(
        &self,
        desired: Backdrop,
        rounded: bool,
    ) -> io::Result<BackdropStatus> {
        if !self.owns_window() {
            return Err(invalid("window ownership changed"));
        }
        if self.backdrop_request.get() == Some((desired, rounded)) {
            return Ok(self.backdrop.get());
        }
        let set = |attribute: u32, value: i32| unsafe {
            DwmSetWindowAttribute(
                self.hwnd,
                attribute,
                (&value as *const i32).cast(),
                size_of::<i32>() as u32,
            ) >= 0
        };
        let prior_material = self.backdrop.get() == BackdropStatus::AcrylicDwmRequested;
        let material_applied = desired == Backdrop::Acrylic
            && set(DWMWA_SYSTEMBACKDROP_TYPE as u32, DWMSBT_TRANSIENTWINDOW);
        let status = if material_applied
            && set(
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                if rounded {
                    DWMWCP_ROUND
                } else {
                    DWMWCP_DONOTROUND
                },
            ) {
            BackdropStatus::AcrylicDwmRequested
        } else {
            // Software raster owns the solid corners; disable DWM material
            // and rounding whenever supported (older Windows can reject both).
            let disabled = set(DWMWA_SYSTEMBACKDROP_TYPE as u32, DWMSBT_NONE);
            let _ = set(DWMWA_WINDOW_CORNER_PREFERENCE as u32, DWMWCP_DONOTROUND);
            if !disabled && (prior_material || material_applied) {
                return Err(io::Error::other(
                    "DWM refused to disable the previous material",
                ));
            }
            if desired == Backdrop::Acrylic {
                BackdropStatus::SolidFallback
            } else {
                BackdropStatus::Solid
            }
        };
        self.backdrop.set(status);
        self.backdrop_request.set(Some((desired, rounded)));
        Ok(status)
    }

    /// A show needs a valid monitor-aware surface. Hide is always available.
    pub fn set_visible(&self, visible: bool) -> io::Result<()> {
        if visible {
            // Existing probes retain immediate full-opacity, nonactivating semantics.
            self.apply_alpha(255)?;
        }
        let result = self.set_visible_raw(visible);
        if !visible {
            self.alpha.set(255);
        }
        result
    }

    fn apply_alpha(&self, alpha: u8) -> io::Result<()> {
        let ticket = self
            .surface
            .get()
            .ok_or_else(|| invalid("no monitor-aware surface"))?;
        self.validate_ticket(ticket)?;
        let retained = self.retained_dib.borrow();
        let dib = retained
            .as_ref()
            .ok_or_else(|| invalid("no retained raster"))?;
        self.present_dib(dib, None, alpha)?;
        self.alpha.set(alpha);
        Ok(())
    }

    /// The experimental host may request a normal, OS-arbitrated foreground
    /// change only on its explicit show command. Never attach input queues,
    /// release a foreign cursor clip, or override Windows foreground policy.
    #[cfg(feature = "rust-native-d2d")]
    fn request_foreground(&self, center: bool) -> io::Result<bool> {
        if !self.owns_window() || !self.state()?.visible {
            return Ok(false);
        }
        let previous = unsafe { GetForegroundWindow() };
        if previous != self.hwnd {
            let mut process = 0;
            let thread = unsafe { GetWindowThreadProcessId(previous, &mut process) };
            if unsafe { SetForegroundWindow(self.hwnd) } == 0
                || unsafe { GetForegroundWindow() } != self.hwnd
            {
                return Ok(false);
            }
            if !previous.is_null() && thread != 0 && process != 0 {
                self.foreground_lease.set(Some((previous, thread, process)));
            }
        }
        // Only center after the OS actually granted our window foreground.
        // SetCursorPos may be constrained by the OS or existing game clip;
        // never call ClipCursor to change another application's confinement.
        if center {
            let bounds = self.state()?.bounds;
            let x = i64::from(bounds.left) + (i64::from(bounds.right) - i64::from(bounds.left)) / 2;
            let y = i64::from(bounds.top) + (i64::from(bounds.bottom) - i64::from(bounds.top)) / 2;
            if let (Ok(x), Ok(y)) = (i32::try_from(x), i32::try_from(y)) {
                if unsafe { GetForegroundWindow() } == self.hwnd {
                    let _ = unsafe { SetCursorPos(x, y) };
                }
            }
        }
        Ok(true)
    }

    #[cfg(feature = "rust-native-d2d")]
    fn restore_foreground(&self) {
        let Some((previous, thread, process)) = self.foreground_lease.take() else {
            return;
        };
        // If the user/another app has already changed focus, respect it.
        if unsafe { GetForegroundWindow() } != self.hwnd {
            return;
        }
        let mut current_process = 0;
        if unsafe { GetWindowThreadProcessId(previous, &mut current_process) } == thread
            && current_process == process
        {
            let _ = unsafe { SetForegroundWindow(previous) };
        }
    }

    /// A finite owner-only alpha transition on a retained DIB, no rerender,
    /// no external HWND manipulation during normal nonactivating refresh.
    /// The caller checks cancellation between at most seven 8ms steps.
    #[cfg(feature = "rust-native-d2d")]
    pub(super) fn set_host_visibility(
        &self,
        visible: bool,
        animated: bool,
        request_focus: bool,
        center_cursor: bool,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<()> {
        let operation = || -> io::Result<()> {
            let check = || {
                if cancelled() {
                    Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Dock visibility cancelled",
                    ))
                } else {
                    Ok(())
                }
            };
            check()?;
            if !visible && unsafe { IsWindowVisible(self.hwnd) } == 0 {
                return self.set_visible(false);
            }
            if visible && unsafe { IsWindowVisible(self.hwnd) } != 0 {
                let ticket = self
                    .surface
                    .get()
                    .ok_or_else(|| invalid("no monitor-aware surface"))?;
                self.validate_ticket(ticket)?;
                return Ok(());
            }
            let mut fade = Fade::default();
            // The currently shown surface has fully settled. Interruptions
            // below hide immediately, so no partial alpha survives a command.
            fade.set_visible(!visible, false);
            fade.set_visible(visible, animated);
            if visible {
                // Topmost without automatic activation; only this HWND.
                if unsafe {
                    SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                self.apply_alpha(fade.alpha_byte())?;
                self.set_visible_raw(true)?;
            } else {
                // Do not admit any new click through a departing frame.
                self.input.clear();
                self.viewport.borrow_mut().reset();
            }
            while fade.is_animating() {
                check()?;
                thread::sleep(Duration::from_millis(8));
                check()?;
                fade.tick();
                self.apply_alpha(fade.alpha_byte())?;
            }
            check()?;
            if visible {
                self.input.clear();
                self.viewport.borrow_mut().reset();
                check()?;
                if request_focus {
                    let _ = self.request_foreground(center_cursor)?;
                }
                check()?;
            } else {
                self.set_visible(false)?;
            }
            Ok(())
        };
        let result = operation();
        if result.is_err() {
            let _ = self.set_visible(false);
        }
        result
    }

    fn set_visible_raw(&self, visible: bool) -> io::Result<()> {
        if !self.owns_window() {
            return Err(invalid("window ownership changed"));
        }
        if visible {
            if let Some(ticket) = self.surface.get() {
                self.validate_ticket(ticket)?;
            } else {
                if unsafe { IsWindowVisible(self.hwnd) } != 0 {
                    self.set_visible(false)?;
                }
                return Err(invalid("no valid surface for this monitor"));
            }
        }
        if !visible {
            #[cfg(feature = "rust-native-d2d")]
            self.restore_foreground();
            stop_tracking(self.hwnd, &self.input);
            self.input.clear();
            self.viewport.borrow_mut().reset();
        }
        let flags = QUIET_POSITION
            | SWP_NOMOVE
            | SWP_NOSIZE
            | if visible {
                SWP_SHOWWINDOW
            } else {
                SWP_HIDEWINDOW
            };
        if unsafe { SetWindowPos(self.hwnd, null_mut(), 0, 0, 0, 0, flags) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if visible {
            let ticket = self
                .surface
                .get()
                .ok_or_else(|| invalid("display invalidated during show"))?;
            self.validate_ticket(ticket)?;
            if unsafe { IsWindowVisible(self.hwnd) } == 0 {
                self.surface.set(None);
                return Err(invalid("display invalidated during show"));
            }
        }
        Ok(())
    }
}

const MAX_SURFACE_EDGE: u32 = 4096;

fn checked_bgra_size(width: u32, height: u32, pixels: &[u8]) -> io::Result<SIZE> {
    if width == 0 || height == 0 || width > MAX_SURFACE_EDGE || height > MAX_SURFACE_EDGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid layered surface size",
        ));
    }
    // Limits ensure row size and total size fit u32 and the widest bitmap is
    // naturally DWORD-aligned at 32 bits per pixel.
    let bytes = (width * height * 4) as usize;
    if pixels.len() != bytes
        || pixels
            .chunks_exact(4)
            .any(|p| p[0..3].iter().any(|c| *c > p[3]))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid premultiplied BGRA surface",
        ));
    }
    Ok(SIZE {
        cx: width as i32,
        cy: height as i32,
    })
}

/// Private memory DC, DIB and the previous selected object. Every failed
/// initialization stage and normal return releases exactly the owned resources.
struct OwnedDib {
    size: SIZE,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl OwnedDib {
    fn create(size: SIZE, pixels: &[u8]) -> io::Result<Self> {
        // Only called with bounded positive dimensions and an exact buffer.
        debug_assert_eq!(pixels.len(), (size.cx as usize) * (size.cy as usize) * 4);
        // SAFETY: null creates a compatible memory DC with no external HWND
        // or readback. The guard owns this DC, even when later setup fails.
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        if dc.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut dib = Self {
            size,
            dc,
            bitmap: null_mut(),
            previous: null_mut(),
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy, // top-down; no vertical flip
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: pixels.len() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        // SAFETY: valid initialized 32-bit BI_RGB info, exact bounded size,
        // driver-allocated memory (no section), and writable bits output.
        dib.bitmap =
            unsafe { CreateDIBSection(dib.dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if dib.bitmap.is_null() || bits.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: bits points to the exact DIB storage and cannot overlap
        // caller-owned Rust bytes. The entire image is initialized once here.
        unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len()) };
        let previous = unsafe { SelectObject(dib.dc, dib.bitmap) };
        if previous.is_null() || previous == (-1isize as HGDIOBJ) {
            return Err(io::Error::last_os_error());
        }
        dib.previous = previous;
        Ok(dib)
    }
}

impl Drop for OwnedDib {
    fn drop(&mut self) {
        // SAFETY: restore the DC's previous (non-owned) object first; release
        // the DC before the DIB so even a failed restore cannot leave the
        // private DIB selected in a live DC. Never delete the previous object.
        unsafe {
            if !self.previous.is_null() {
                SelectObject(self.dc, self.previous);
            }
            DeleteDC(self.dc);
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
        }
    }
}
impl Drop for OwnedHiddenWindow {
    fn drop(&mut self) {
        // In safe Rust destruction runs only on the creating thread; if the
        // HWND no longer identifies our private class we never act on it.
        debug_assert_eq!(self.owner_thread, unsafe { GetCurrentThreadId() });
        let _ = INPUT_SINKS.try_with(|map| map.borrow_mut().remove(&(self.hwnd as usize)));
        if self.owns_window() {
            #[cfg(feature = "rust-native-d2d")]
            self.restore_foreground();
            unsafe { DestroyWindow(self.hwnd) };
        }
        // Best effort on Drop, including failed CreateWindowExW. Windows
        // refuses unregistration while any instance of the class still exists.
        unsafe { UnregisterClassW(self.class_name.as_ptr(), self.instance) };
    }
}

/// GWLP_USERDATA holds only a monotonic revision, never a Rust pointer.
unsafe fn bump_revision(hwnd: HWND) {
    let next = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }.saturating_add(1);
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, next) };
}

unsafe extern "system" fn hidden_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // The Rust owner, not arbitrary WM_CLOSE requests, controls destruction.
    if message == WM_CLOSE {
        return 0;
    }
    if message == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    if let Some(sink) = input_sink(hwnd) {
        match message {
            WM_SETCURSOR
                if (lparam as u16) as u32 == HTCLIENT && unsafe { IsWindowVisible(hwnd) } != 0 =>
            {
                let mut point = POINT { x: 0, y: 0 };
                let is_hand = unsafe {
                    GetCursorPos(&mut point) != 0 && ScreenToClient(hwnd, &mut point) != 0
                } && sink.hand_at(point.x, point.y);
                let cursor =
                    unsafe { LoadCursorW(null_mut(), if is_hand { IDC_HAND } else { IDC_ARROW }) };
                if !cursor.is_null() {
                    unsafe { SetCursor(cursor) };
                    return 1;
                }
            }
            WM_MOUSEMOVE => {
                let (x, y) = signed_pair(lparam);
                sink.push(InputEvent::Move(x, y));
                track_leave(hwnd, &sink);
                return 0;
            }
            WM_RBUTTONUP => {
                sink.push(InputEvent::Dismiss);
                return 0;
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP => {
                let (x, y) = signed_pair(lparam);
                sink.push(if message == WM_LBUTTONDOWN {
                    InputEvent::Down(x, y)
                } else {
                    InputEvent::Up(x, y)
                });
                track_leave(hwnd, &sink);
                return 0;
            }
            WM_MOUSELEAVE | WM_CANCELMODE | WM_CAPTURECHANGED => {
                if message == WM_MOUSELEAVE {
                    sink.tracking.set(false);
                }
                sink.push(InputEvent::Leave);
                return 0;
            }
            WM_MOUSEWHEEL => {
                let (x, y) = signed_pair(lparam);
                let mut point = POINT { x, y };
                if unsafe { ScreenToClient(hwnd, &mut point) } != 0 {
                    sink.push(InputEvent::Wheel {
                        x: point.x,
                        y: point.y,
                        delta: (wparam >> 16) as u16 as i16,
                    });
                }
                return 0;
            }
            _ => {}
        }
    }
    if matches!(message, WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE) {
        if let Some(sink) = input_sink(hwnd) {
            stop_tracking(hwnd, &sink);
            sink.clear();
            sink.invalidate_layout();
        }

        // This is our private window. Do not retain or dereference the suggested
        // RECT; hide now and let a fresh monitor-aware raster choose its size.
        unsafe {
            bump_revision(hwnd);
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                0,
                0,
                QUIET_POSITION | SWP_NOMOVE | SWP_NOSIZE | SWP_HIDEWINDOW,
            );
        }
        return 0;
    }
    // SAFETY: these are exactly the arguments from Win32; no pointer payload
    // is dereferenced here and no Rust callback is invoked.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassInfoW, GetForegroundWindow, IsWindow, IsWindowVisible, SendMessageW,
    };

    #[test]
    fn negative_monitor_origins_are_preserved() {
        let rect = ScreenRect::from_win32(RECT {
            left: -1920,
            top: -50,
            right: 0,
            bottom: 990,
        })
        .unwrap();
        assert_eq!(rect.left, -1920);
        assert!(ScreenRect::from_win32(RECT::default()).is_err());
    }

    #[test]
    fn nested_sta_guards_balance_and_mta_conflict_fails() {
        let sta = StaApartment::initialize().unwrap();
        let nested = StaApartment::initialize().unwrap();
        drop(nested);
        drop(sta);

        // MTA must now initialize on the same thread if the prior counts were
        // balanced. While MTA is live a new STA must fail without uninitializing it.
        use windows_sys::Win32::System::Com::COINIT_MULTITHREADED;
        assert!(unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) } >= 0);
        let conflict = StaApartment::initialize();
        unsafe { CoUninitialize() };
        assert_eq!(conflict.err(), Some(0x80010106u32 as i32)); // RPC_E_CHANGED_MODE
    }

    #[test]
    fn hidden_windows_query_metrics_and_release_own_class() {
        let before = unsafe { GetForegroundWindow() };
        let first = OwnedHiddenWindow::create(StaApartment::initialize().unwrap()).unwrap();
        let second = OwnedHiddenWindow::create(StaApartment::initialize().unwrap()).unwrap();
        // Windows exist with distinct private classes and are never visible.
        assert_ne!(first.class_name, second.class_name);
        assert_eq!(unsafe { IsWindowVisible(first.hwnd) }, 0);
        assert_eq!(unsafe { IsWindowVisible(second.hwnd) }, 0);
        assert_ne!(unsafe { GetForegroundWindow() }, first.hwnd);
        assert_ne!(unsafe { GetForegroundWindow() }, second.hwnd);
        // No assertion that the foreground remains unchanged: an unrelated
        // user operation can change it concurrently. Never try to restore it.
        assert_ne!(before, first.hwnd);
        let metrics = first.metrics().unwrap();
        assert!(metrics.work_area.left < metrics.work_area.right);
        assert!(metrics.work_area.top < metrics.work_area.bottom);

        // Sending close only to our synthetic fixture must not invalidate it.
        unsafe { SendMessageW(first.hwnd, WM_CLOSE, 0, 0) };
        assert!(first.owns_window());
        let hwnd = first.hwnd;
        let instance = first.instance;
        let class_name = first.class_name.clone();
        drop(first);
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
        let mut class = WNDCLASSW::default();
        assert_eq!(
            unsafe { GetClassInfoW(instance, class_name.as_ptr(), &mut class) },
            0
        );
        assert!(second.owns_window());
        assert!(second.metrics().is_ok());
    }

    #[test]
    fn native_worker_pumps_idle_window_and_stops() {
        use super::super::worker::Worker;
        use std::{sync::mpsc, time::Duration};
        use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, SMTO_ABORTIFHUNG};
        let duration = Duration::from_secs(3);
        let mut worker = Worker::<mpsc::SyncSender<bool>>::new(4).unwrap();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let generation = worker
            .start_native(
                move |_| {
                    let sta = StaApartment::initialize().map_err(|error| error.to_string())?;
                    let window =
                        OwnedHiddenWindow::create(sta).map_err(|error| error.to_string())?;
                    // Expose the private fixture handle *only* to this test.
                    ready_tx
                        .try_send(window.hwnd as usize)
                        .map_err(|error| error.to_string())?;
                    Ok(window)
                },
                |window, reply, _| {
                    let _ = reply.try_send(window.owns_window() && window.metrics().is_ok());
                    Ok(())
                },
            )
            .unwrap();
        worker.wait_ready(generation, duration).unwrap();
        let hwnd = ready_rx.recv_timeout(duration).unwrap() as HWND;

        // A synchronous window message sent from this test thread completes
        // while the command FIFO is empty. The old Condvar-only worker times
        // out here because the owner never dispatches that message.
        let mut result = usize::MAX;
        assert_ne!(
            unsafe {
                SendMessageTimeoutW(hwnd, WM_CLOSE, 0, 0, SMTO_ABORTIFHUNG, 1500, &mut result)
            },
            0
        );
        assert_eq!(result, 0);
        assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
        assert_ne!(unsafe { GetForegroundWindow() }, hwnd);

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        worker.try_send(generation, reply_tx).unwrap();
        assert!(reply_rx.recv_timeout(duration).unwrap());
        worker.shutdown(true, duration).unwrap();
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
    }

    #[test]
    fn native_worker_reports_unexpected_quit() {
        use super::super::worker::{Acknowledgement, Worker, WorkerError};
        use std::{
            sync::mpsc,
            thread,
            time::{Duration, Instant},
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
        let duration = Duration::from_secs(3);
        let mut worker = Worker::<()>::new(1).unwrap();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let generation = worker
            .start_native(
                move |_| {
                    let sta = StaApartment::initialize().map_err(|error| error.to_string())?;
                    let window =
                        OwnedHiddenWindow::create(sta).map_err(|error| error.to_string())?;
                    ready_tx
                        .try_send(unsafe { GetCurrentThreadId() })
                        .map_err(|error| error.to_string())?;
                    Ok(window)
                },
                |_, _, _| Ok(()),
            )
            .unwrap();
        worker.wait_ready(generation, duration).unwrap();
        let owner = ready_rx.recv_timeout(duration).unwrap();
        // This ID was obtained from our private fixture's startup.
        assert_ne!(unsafe { PostThreadMessageW(owner, WM_QUIT, 0, 0) }, 0);
        let start = Instant::now();
        loop {
            let events = worker.poll();
            if let Some(result) = events.into_iter().find_map(|event| match event {
                Acknowledgement::Exited(g, result) if g == generation => Some(result),
                _ => None,
            }) {
                assert!(matches!(result, Err(WorkerError::Handler(e)) if e.contains("WM_QUIT")));
                break;
            }
            assert!(
                start.elapsed() < duration,
                "native worker did not report quit"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn actual_hidden_layered_alpha_update_and_resize() {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
        let window = OwnedHiddenWindow::create(StaApartment::initialize().unwrap()).unwrap();
        let other = OwnedHiddenWindow::create(StaApartment::initialize().unwrap()).unwrap();
        let mut before = RECT::default();
        assert_ne!(unsafe { GetWindowRect(other.hwnd, &mut before) }, 0);
        let mut pixels = vec![0u8; 31 * 17 * 4];
        for p in pixels.chunks_exact_mut(4) {
            p.copy_from_slice(&[0, 64, 100, 128]);
        }
        // Real UpdateLayeredWindow on our hidden fixture, with nonzero alpha.
        window.present_hidden_bgra(31, 17, &pixels).unwrap();
        assert!(window.owns_window());
        assert_eq!(unsafe { IsWindowVisible(window.hwnd) }, 0);
        assert_ne!(unsafe { GetForegroundWindow() }, window.hwnd);
        let mut rect = RECT::default();
        assert_ne!(unsafe { GetWindowRect(window.hwnd, &mut rect) }, 0);
        assert_eq!((rect.right - rect.left, rect.bottom - rect.top), (31, 17));
        // Repeated resize exercises restoration/destruction of the previous
        // private DIB/DC while the window continues to own the copied surface.
        for _ in 0..8 {
            window.present_hidden_bgra(9, 7, &[0u8; 9 * 7 * 4]).unwrap();
        }
        assert_ne!(unsafe { GetWindowRect(window.hwnd, &mut rect) }, 0);
        assert_eq!((rect.right - rect.left, rect.bottom - rect.top), (9, 7));
        assert_eq!(unsafe { IsWindowVisible(window.hwnd) }, 0);
        let mut after = RECT::default();
        assert_ne!(unsafe { GetWindowRect(other.hwnd, &mut after) }, 0);
        assert_eq!(
            (before.left, before.top, before.right, before.bottom),
            (after.left, after.top, after.right, after.bottom)
        );
        assert!(other.owns_window());
    }

    #[test]
    fn actual_display_messages_revoke_surface_and_thread_dpi_is_restored() {
        use windows_sys::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
            GetWindowDpiAwarenessContext,
        };
        let previous = unsafe { GetThreadDpiAwarenessContext() };
        let window =
            OwnedHiddenWindow::create_per_monitor(StaApartment::initialize().unwrap()).unwrap();
        assert_ne!(
            unsafe {
                AreDpiAwarenessContextsEqual(
                    GetWindowDpiAwarenessContext(window.hwnd),
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                )
            },
            0
        );
        let area = window.metrics().unwrap().work_area;
        let mut ticket = window
            .prepare_monitor(Some((area.right - 1, area.bottom - 1)))
            .unwrap();
        for message in [WM_DPICHANGED, WM_DISPLAYCHANGE, WM_SETTINGCHANGE] {
            // Completely transparent 4x4 HWND, no interaction with other windows.
            window
                .present_monitor_bgra(ticket, (i32::MAX, i32::MAX), 4, 4, &[0; 64])
                .unwrap();
            let position = window.state().unwrap().bounds;
            let work = ticket.metrics.work_area;
            assert_eq!((position.right, position.bottom), (work.right, work.bottom));
            window.set_visible(true).unwrap();
            assert!(window.state().unwrap().visible);
            assert_eq!(
                unsafe { SendMessageW(window.hwnd, WM_MOUSEACTIVATE, 0, 0) },
                MA_NOACTIVATE as LRESULT
            );
            // Dispatch only to this fixture; do not alter real Windows settings.
            unsafe { SendMessageW(window.hwnd, message, 0, 0) };
            let state = window.state().unwrap();
            assert!(!state.visible && !state.surface_ready && !state.foreground);
            assert_ne!(state.monitor, ticket);
            assert!(window.set_visible(true).is_err());
            assert!(window
                .present_monitor_bgra(ticket, (0, 0), 4, 4, &[0; 64])
                .is_err());
            ticket = window.prepare_monitor(None).unwrap();
        }
        drop(window);
        assert_ne!(
            unsafe { AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), previous) },
            0
        );
    }

    #[test]
    fn actual_private_hwnd_input_produces_viewport_receipts_only() {
        use super::super::layout::{compute, LayoutInput};
        use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
        let window =
            OwnedHiddenWindow::create_per_monitor(StaApartment::initialize().unwrap()).unwrap();
        let ticket = window.prepare_monitor(None).unwrap();
        let (work_width, work_height) = ticket.metrics.work_area.extent();
        let input = LayoutInput {
            items: 10,
            columns: 2,
            rows: 1,
            padding: 20,
            header: false,
            scroll_row: 0,
            dpi: ticket.metrics.dpi.get(),
            work_width,
            work_height,
        };
        let layout = compute(input).unwrap();
        let cell = layout.cells[0];
        let (x, y) = (cell.left + 1, cell.top + 1);
        let pack = |x: i32, y: i32| (u32::from(x as u16) | (u32::from(y as u16) << 16)) as LPARAM;
        let (width, height) = (layout.width as u32, layout.height as u32);
        window
            .present_monitor_bgra(
                ticket,
                (0, 0),
                width,
                height,
                &vec![0; (width * height * 4) as usize],
            )
            .unwrap();
        window.bind_input_layout(ticket, layout, None).unwrap();
        assert!(window.input.hand_at(x, y));
        assert!(!window.input.hand_at(-1, -1));
        assert!(window.poll_input().unwrap().is_none());
        window.set_visible(true).unwrap();
        unsafe {
            SendMessageW(window.hwnd, WM_MOUSEMOVE, 0, pack(x, y));
            SendMessageW(window.hwnd, WM_LBUTTONDOWN, 0, pack(x, y));
            SendMessageW(window.hwnd, WM_LBUTTONUP, 0, pack(x, y));
        }
        let a = window.poll_input().unwrap().unwrap();
        assert_eq!((a.hover, a.clicked), (Some(0), Some(0)));
        assert!(window.matches_input_frame(a.frame, 0).unwrap());
        assert!(!window.matches_input_frame(a.frame, 10).unwrap());
        assert!(!window.state().unwrap().foreground);
        #[cfg(feature = "rust-native-d2d")]
        {
            use super::super::{
                action::ActionSnapshot, folder::FolderModel, native_probe::GuardedSelection,
            };
            use std::{
                fs,
                path::PathBuf,
                time::{Duration, Instant},
            };
            // This is a fully transparent private fixture: the real input
            // message pair authorizes an inert dispatcher only, never Shell.
            let folder =
                std::env::temp_dir().join(format!("dock-guarded-click-{}", std::process::id()));
            fs::create_dir(&folder).expect("isolated fixture");
            struct Cleanup(PathBuf);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let _ = fs::remove_dir_all(&self.0);
                }
            }
            let _cleanup = Cleanup(folder.clone());
            let expected = folder.join("example.txt");
            fs::write(&expected, b"synthetic only").unwrap();
            let mut model = FolderModel::default();
            model.refresh(&folder).unwrap();
            let snapshot = ActionSnapshot::capture(&model, || false).unwrap();
            let guarded = |frame, expires| GuardedSelection {
                target: snapshot.authorize(a.clicked.unwrap()).unwrap().unwrap(),
                monitor: ticket,
                frame,
                index: a.clicked.unwrap(),
                expires,
            };
            let now = Instant::now();
            let live = now + Duration::from_secs(30);
            assert!(!guarded(a.frame, now - Duration::from_secs(1))
                .dispatch_if_current(&window, || false, |_| panic!("expired dispatch"))
                .unwrap());
            assert!(!guarded(a.frame.wrapping_add(1), live)
                .dispatch_if_current(&window, || false, |_| panic!("stale frame dispatch"))
                .unwrap());
            assert!(!guarded(a.frame, live)
                .dispatch_if_current(&window, || true, |_| panic!("cancelled dispatch"))
                .unwrap());
            assert!(guarded(a.frame, live)
                .dispatch_if_current(
                    &window,
                    || false,
                    |target| target.dispatch_with(|path| {
                        assert_eq!(path, expected);
                        Ok(())
                    })
                )
                .unwrap());
        }
        let mut screen = POINT { x, y };
        assert_ne!(unsafe { ClientToScreen(window.hwnd, &mut screen) }, 0);
        unsafe {
            SendMessageW(
                window.hwnd,
                WM_MOUSEWHEEL,
                (u32::from((-120i16) as u16) << 16) as WPARAM,
                pack(screen.x, screen.y),
            );
            SendMessageW(window.hwnd, WM_LBUTTONDOWN, 0, pack(x, y));
            SendMessageW(window.hwnd, WM_LBUTTONUP, 0, pack(x, y));
        }
        assert!(!window.matches_input_frame(a.frame, 0).unwrap());
        let b = window.poll_input().unwrap().unwrap();
        assert_eq!((b.scroll_row, b.hover, b.clicked), (1, None, None));
        let next = compute(LayoutInput {
            scroll_row: 1,
            ..input
        })
        .unwrap();
        window
            .present_monitor_bgra(
                ticket,
                (0, 0),
                width,
                height,
                &vec![0; (width * height * 4) as usize],
            )
            .unwrap();
        assert!(!window.input.hand_at(x, y));
        window.bind_input_layout(ticket, next, None).unwrap();
        assert!(window.input.hand_at(x, y));
        unsafe {
            SendMessageW(window.hwnd, WM_LBUTTONDOWN, 0, pack(x, y));
            SendMessageW(window.hwnd, WM_LBUTTONUP, 0, pack(x, y));
        }
        let c = window.poll_input().unwrap().unwrap();
        assert_ne!(c.frame, a.frame);
        assert!(!window.matches_input_frame(a.frame, 0).unwrap());
        assert!(window.matches_input_frame(c.frame, 2).unwrap());
        assert_eq!(c.clicked, Some(2));
        unsafe {
            SendMessageW(window.hwnd, WM_LBUTTONDOWN, 0, pack(x, y));
            SendMessageW(window.hwnd, WM_RBUTTONUP, 0, pack(x, y));
            SendMessageW(window.hwnd, WM_LBUTTONUP, 0, pack(x, y));
        }
        let dismissed = window.poll_input().unwrap().unwrap();
        assert!(dismissed.dismissed);
        assert_eq!(dismissed.clicked, None);
        unsafe { SendMessageW(window.hwnd, WM_MOUSELEAVE, 0, 0) };
        assert_eq!(window.poll_input().unwrap().unwrap().hover, None);
        window.set_visible(false).unwrap();
        assert!(window.poll_input().unwrap().is_none());
    }

    #[cfg(feature = "rust-native-d2d")]
    #[test]
    fn owner_layered_fade_reuses_dib_and_dwm_request_never_activates_fixture() {
        use std::{
            cell::Cell,
            time::{Duration, Instant},
        };
        let window =
            OwnedHiddenWindow::create_per_monitor(StaApartment::initialize().unwrap()).unwrap();
        let ticket = window.prepare_monitor(None).unwrap();
        let requested = window.configure_backdrop(Backdrop::Acrylic, true).unwrap();
        assert!(matches!(
            requested,
            BackdropStatus::AcrylicDwmRequested | BackdropStatus::SolidFallback
        ));
        assert_eq!(window.state().unwrap().backdrop, requested);
        assert_eq!(
            window.configure_backdrop(Backdrop::Solid, true).unwrap(),
            BackdropStatus::Solid
        );
        // All actual show/hide calls use a completely transparent DIB and
        // explicitly disable focus/cursor movement.
        window
            .present_monitor_bgra(ticket, (0, 0), 4, 4, &[0; 64])
            .unwrap();
        let original = window.retained_dib.borrow().as_ref().unwrap().bitmap;
        let start = Instant::now();
        window
            .set_host_visibility(true, true, false, false, || false)
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(40));
        let state = window.state().unwrap();
        assert!(state.visible && !state.foreground);
        assert_eq!(window.alpha.get(), 255);
        assert_eq!(
            window.retained_dib.borrow().as_ref().unwrap().bitmap,
            original
        );
        window
            .set_host_visibility(false, true, false, false, || false)
            .unwrap();
        assert!(!window.state().unwrap().visible);
        assert_eq!(
            window.retained_dib.borrow().as_ref().unwrap().bitmap,
            original
        );
        let checks = Cell::new(0);
        let result = window.set_host_visibility(true, true, false, false, || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        });
        assert!(result.is_err());
        assert!(!window.state().unwrap().visible);
        assert_eq!(window.alpha.get(), 255);
        window.set_visible(true).unwrap();
        assert!(window.state().unwrap().visible && !window.state().unwrap().foreground);
        window.set_visible(false).unwrap();
    }

    #[test]
    fn rejects_invalid_layered_surface_before_resize() {
        let window = OwnedHiddenWindow::create(StaApartment::initialize().unwrap()).unwrap();
        assert_eq!(
            window.present_hidden_bgra(0, 1, &[]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            window
                .present_hidden_bgra(u32::MAX, 1, &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            window
                .present_hidden_bgra(2, 2, &[0; 15])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            window
                .present_hidden_bgra(1, 1, &[255, 0, 0, 1])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(window.owns_window());
        assert_eq!(unsafe { IsWindowVisible(window.hwnd) }, 0);
    }
}
