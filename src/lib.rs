//! Native Windows Dock plugin for Tauri 2.
mod commands;
#[cfg(all(windows, feature = "rust-native-d2d"))]
mod experimental_host;
#[cfg(all(windows, not(feature = "rust-only")))]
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
    /// Explicit Rust-only experimental API. No Tauri command, tray callback,
    /// startup hook or production backend switch is installed by this module.
    #[cfg(all(windows, feature = "rust-native-d2d"))]
    pub mod experimental {
        pub use crate::experimental_host::HostDock;
        use crate::rust_backend::paint::{Appearance, Backdrop};
        pub use crate::rust_backend::refresh::{
            ClickIntent, PendingRefresh, PendingSelection, RefreshConfig, RefreshCoordinator,
            RefreshError, RefreshReceipt, ValidatedSelection,
        };
        pub use crate::settings::DockSettings;

        /// Read the existing registry configuration without persisting or
        /// reloading it. Call off the Tauri UI thread.
        pub fn load_settings() -> Result<DockSettings, String> {
            crate::settings::load()
        }

        /// Map the supported legacy settings. A monitor point must be resolved
        /// by the host; display identifiers and cursor movement are not emulated.
        /// Folder I/O remains on the coordinator's background worker.
        pub fn refresh_config(
            settings: &DockSettings,
            monitor_point: Option<(i32, i32)>,
            visible: bool,
        ) -> Result<RefreshConfig, String> {
            if settings.folder.is_empty()
                || settings.folder.contains('\0')
                || settings.folder.encode_utf16().count() > 1023
            {
                return Err("Invalid or missing folder path".into());
            }
            if !(10..=100).contains(&settings.opacity)
                || settings.grid_columns > 10
                || settings.grid_rows > 10
                || settings.padding > 60
                || !(-1000..=1000).contains(&settings.offset_x)
                || !(-1000..=1000).contains(&settings.offset_y)
            {
                return Err("Invalid Dock appearance or placement".into());
            }
            let backdrop = match settings.backdrop.as_str() {
                "acrylic" => Backdrop::Acrylic,
                "solid" => Backdrop::Solid,
                _ => return Err("Invalid backdrop style".into()),
            };
            Ok(RefreshConfig {
                folder: settings.folder.clone().into(),
                columns: settings.grid_columns as usize,
                rows: settings.grid_rows as usize,
                padding: settings.padding,
                appearance: Appearance {
                    show_folder_name: settings.show_folder_name,
                    show_item_count: settings.show_item_count,
                    rounded: settings.rounded_corners,
                    backdrop,
                    opacity_percent: settings.opacity as u8,
                },
                monitor_point,
                offset: (settings.offset_x, settings.offset_y),
                visible,
                animations: settings.animations,
                center_cursor: settings.center_cursor,
                request_focus: false,
                preview: false,
            })
        }

        #[cfg(test)]
        mod tests {
            use super::*;
            #[test]
            fn supported_settings_map_without_touching_registry_or_disk() {
                let mut settings = DockSettings {
                    folder: "C:\\synthetic-not-opened".into(),
                    grid_columns: 3,
                    grid_rows: 2,
                    opacity: 77,
                    offset_y: -25,
                    show_item_count: true,
                    ..DockSettings::default()
                };
                let config = refresh_config(&settings, Some((-10, 11)), false).unwrap();
                assert_eq!(
                    (config.columns, config.rows, config.offset),
                    (3, 2, (0, -25))
                );
                assert_eq!(config.appearance.opacity_percent, 77);
                assert!(config.appearance.show_item_count);
                assert_eq!(config.monitor_point, Some((-10, 11)));
                assert!(config.animations && config.center_cursor);
                assert!(!config.request_focus); // only explicit host show may opt in
                assert!(!config.visible);
                settings.opacity = 300;
                assert!(refresh_config(&settings, None, true).is_err());
            }
        }
    }

    #[cfg(all(windows, not(feature = "rust-only")))]
    pub use crate::native::{close, hide, open_settings, set_monitor, show, toggle};
    /// Rust-only host callers use the managed state instead of the legacy
    /// global C++ bridge. These methods may wait; use a host blocking task.
    #[cfg(all(windows, feature = "rust-only"))]
    pub use experimental::HostDock;

    #[cfg(all(windows, feature = "rust-only"))]
    pub fn managed<R: tauri::Runtime>(
        app: &tauri::AppHandle<R>,
    ) -> Result<tauri::State<'_, HostDock>, String> {
        use tauri::Manager;
        app.try_state::<HostDock>()
            .ok_or_else(|| "Dock is not initialized".to_string())
    }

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

#[cfg(not(all(windows, feature = "rust-only")))]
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

/// Candidate Rust-only package uses the ordinary plugin entrypoint.
#[cfg(all(windows, feature = "rust-only"))]
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    rust_plugin()
}

/// Explicit compile-time feature + per-plugin instance opt-in. The existing
/// init() remains C++; never install both variants in the same app.
#[cfg(all(windows, feature = "rust-native-d2d"))]
pub fn init_experimental<R: Runtime>() -> TauriPlugin<R> {
    rust_plugin()
}

#[cfg(all(windows, feature = "rust-native-d2d"))]
fn rust_plugin<R: Runtime>() -> TauriPlugin<R> {
    use tauri::Manager;
    Builder::new("dock")
        .setup(|app, _| experimental_host::setup(app))
        .invoke_handler(experimental_host::invoke_handler::<R>())
        .on_event(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                if let Some(state) = app.try_state::<experimental_host::HostDock>() {
                    if let Err(error) = state.shutdown() {
                        eprintln!("{error}");
                    }
                }
            }
        })
        .build()
}
