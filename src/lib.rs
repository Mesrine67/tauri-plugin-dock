//! Native Windows Dock plugin for Tauri 2.
mod commands;
#[cfg(windows)]
mod native;
mod settings;

/// Experimental geometry and lifecycle core; not a runtime backend selector.
#[cfg(any(test, feature = "rust-backend-core"))]
pub mod rust_backend;

use tauri::{
    plugin::{Builder, TauriPlugin},
    Runtime,
};

/// Rust-side API for a host app's tray menu or global shortcut callbacks.
pub mod api {
    #[cfg(windows)]
    pub use crate::native::{close, hide, open_settings, set_monitor, show, toggle};
    #[cfg(windows)]
    pub fn is_hold_mode() -> bool {
        crate::settings::load()
            .map(|v| !v.toggle_mode)
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    pub fn toggle() -> Result<(), String> {
        Err("Dock requires Windows".into())
    }
    #[cfg(not(windows))]
    pub fn close() -> Result<(), String> {
        Ok(())
    }
    #[cfg(not(windows))]
    pub fn open_settings() -> Result<(), String> {
        Err("Dock requires Windows".into())
    }
    #[cfg(not(windows))]
    pub fn set_monitor(_monitor: &str) -> Result<(), String> {
        Err("Dock requires Windows".into())
    }
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("dock")
        .invoke_handler(tauri::generate_handler![
            commands::show,
            commands::hide,
            commands::toggle,
            commands::close,
            commands::open_settings,
            commands::set_monitor,
            commands::get_status,
            commands::get_settings,
            commands::set_settings,
        ])
        .on_event(|_, event| {
            #[cfg(windows)]
            if matches!(event, tauri::RunEvent::Exit) {
                if let Err(error) = crate::native::shutdown() {
                    eprintln!("{error}");
                }
            }
            #[cfg(not(windows))]
            let _ = event;
        })
        .build()
}
