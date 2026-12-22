//! Experimental owner-thread Win32/COM primitives. These never show a window,
//! change process DPI awareness, hook input, or touch a host/foreign HWND.
use std::io;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    System::{
        Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
        LibraryLoader::GetModuleHandleW,
        Threading::{GetCurrentProcessId, GetCurrentThreadId},
    },
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassNameW,
            GetWindowThreadProcessId, RegisterClassW, UnregisterClassW, WM_CLOSE, WNDCLASSW,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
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

/// Monitor coordinates as returned by Win32, in the caller's DPI context.
/// Negative origins are valid. No change to process/thread DPI awareness is made.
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
}

/// Snapshot of the effective window DPI and current nearest monitor work area.
/// The DPI is the value for this window's existing DPI-awareness context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowMetrics {
    pub dpi: NonZeroU32,
    pub work_area: ScreenRect,
}

static NEXT_CLASS: AtomicU64 = AtomicU64::new(1);

/// One unshown, non-activating top-level window and its private registered class.
/// Its HWND is never exposed. The lifetime ensures the STA outlives the window;
/// the thread-local marker prevents moving/sharing ownership across threads.
pub struct OwnedHiddenWindow<'sta> {
    hwnd: HWND,
    instance: HINSTANCE,
    class_name: Vec<u16>,
    owner_thread: u32,
    _apartment: PhantomData<&'sta StaApartment>,
    _thread_local: PhantomData<Rc<()>>,
}

impl<'sta> OwnedHiddenWindow<'sta> {
    pub fn create(apartment: &'sta StaApartment) -> io::Result<Self> {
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
            _apartment: PhantomData,
            _thread_local: PhantomData,
        };
        // SAFETY: only our registered class is instantiated, without parent,
        // external handles/payload, WS_VISIBLE or activation. The callback
        // performs no application calls and has no Rust state to dereference.
        window.hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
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

    /// Queries metrics only on the owned hidden window, with no side effects.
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
        // SAFETY: MONITORINFO is correctly sized and valid for output.
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(WindowMetrics {
            dpi,
            work_area: ScreenRect::from_win32(info.rcWork)?,
        })
    }
}

impl Drop for OwnedHiddenWindow<'_> {
    fn drop(&mut self) {
        // In safe Rust destruction runs only on the creating thread; if the
        // HWND no longer identifies our private class we never act on it.
        debug_assert_eq!(self.owner_thread, unsafe { GetCurrentThreadId() });
        if self.owns_window() {
            unsafe { DestroyWindow(self.hwnd) };
        }
        // Best effort on Drop, including failed CreateWindowExW. Windows
        // refuses unregistration while any instance of the class still exists.
        unsafe { UnregisterClassW(self.class_name.as_ptr(), self.instance) };
    }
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
        let sta = StaApartment::initialize().unwrap();
        let before = unsafe { GetForegroundWindow() };
        let first = OwnedHiddenWindow::create(&sta).unwrap();
        let second = OwnedHiddenWindow::create(&sta).unwrap();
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
}
