// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in Tauri instance using the same existing permission/command names.
//! The default plugin factory and native commands are untouched.
use crate::{
    api::experimental::refresh_config,
    commands::DockStatus,
    rust_backend::{host::HostController, refresh::ValidatedSelection},
    settings::{self, DockSettings},
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, Runtime};

pub struct HostDock {
    state: Mutex<HostState>,
    exiting: AtomicBool,
}
struct HostState {
    controller: HostController,
    monitor_id: String,
}
impl HostDock {
    pub(crate) fn new() -> Result<Self, String> {
        Ok(Self {
            state: Mutex::new(HostState {
                controller: HostController::new_with_actions().map_err(|e| format!("{e:?}"))?,
                monitor_id: "primary".into(),
            }),
            exiting: AtomicBool::new(false),
        })
    }
    fn with<T>(
        &self,
        action: impl FnOnce(&mut HostState) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.exiting.load(Ordering::Acquire) {
            return Err("Experimental Dock is shutting down".into());
        }
        let mut state = self
            .state
            .try_lock()
            .map_err(|_| "Experimental Dock is busy".to_string())?;
        if self.exiting.load(Ordering::Acquire) {
            return Err("Experimental Dock is shutting down".into());
        }
        let result = action(&mut state);
        if self.exiting.load(Ordering::Acquire) {
            let _ = state.controller.close(true);
            return Err("Experimental Dock is shutting down".into());
        }
        result
    }
    /// Rust-only diagnostic selection API for the host. Call off the UI thread;
    /// does not accept or launch any path. Real idle native clicks are
    /// consumed by the private owner before diagnostics see them.
    pub fn take_selection(&self) -> Result<Option<ValidatedSelection>, String> {
        self.with(|state| state.controller.take_selection())
    }
    pub fn show<R: Runtime>(&self, app: &AppHandle<R>) -> Result<(), String> {
        self.with(|state| state.show(app))
    }
    pub fn hide(&self) -> Result<(), String> {
        self.with(|state| state.controller.close(false))
    }
    pub fn toggle<R: Runtime>(&self, app: &AppHandle<R>) -> Result<(), String> {
        self.with(|state| {
            if state.controller.visible()? {
                state.controller.close(false)
            } else {
                state.show(app)
            }
        })
    }
    pub fn visible(&self) -> Result<bool, String> {
        self.with(|state| state.controller.visible())
    }
    pub fn set_monitor<R: Runtime>(&self, app: &AppHandle<R>, id: String) -> Result<(), String> {
        self.with(|state| {
            let point = monitor_point(app, &id)?;
            if state.controller.visible()? {
                state
                    .controller
                    .apply(refresh_config(&settings::load()?, Some(point), true)?)?;
            }
            state.monitor_id = id;
            Ok(())
        })
    }
    pub fn set_settings<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        config: DockSettings,
    ) -> Result<(), String> {
        self.with(|state| {
            let visible = match state.controller.visible() {
                Ok(value) => value,
                Err(_) => {
                    state.controller.close(false)?;
                    false
                }
            };
            // Existing schema/registry path, but never notify or launch C++.
            settings::save_registry(config.clone())?;
            if visible {
                let refresh = (|| {
                    let point = monitor_point(app, &state.monitor_id)?;
                    state
                        .controller
                        .apply(refresh_config(&config, Some(point), true)?)
                })();
                if refresh.is_err() {
                    let _ = state.controller.close(false);
                }
                refresh?;
            }
            Ok(())
        })
    }
    pub(crate) fn shutdown(&self) -> Result<(), String> {
        self.exiting.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(mut state) = self.state.try_lock() {
                return state.controller.close(true);
            }
            if Instant::now() >= deadline {
                return Err(
                    "Experimental Dock terminal shutdown awaiting in-flight command".into(),
                );
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}
impl HostState {
    fn show<R: Runtime>(&mut self, app: &AppHandle<R>) -> Result<(), String> {
        let result = (|| {
            let point = monitor_point(app, &self.monitor_id)?;
            let mut config = refresh_config(&settings::load()?, Some(point), true)?;
            // Only a deliberate host show/toggle requests normal foreground
            // activation. Settings changes and automatic refresh cannot.
            config.request_focus = true;
            self.controller.apply(config)
        })();
        if result.is_err() {
            let _ = self.controller.close(false);
        }
        result
    }
}

/// Preserve the deployed monitor ID format (primary or x:y:width:height).
/// Match actual enumerated monitors, never interpret caller coordinates as a target.
fn monitor_point<R: Runtime>(app: &AppHandle<R>, id: &str) -> Result<(i32, i32), String> {
    if id.len() > 256 || id.contains('\0') {
        return Err("Invalid monitor identifier".into());
    }
    let primary = || {
        app.primary_monitor()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Primary monitor unavailable".to_string())
    };
    let monitor = if id.is_empty() || id == "primary" {
        primary()?
    } else {
        app.available_monitors()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|monitor| {
                let size = monitor.size();
                let position = monitor.position();
                format!(
                    "{}:{}:{}:{}",
                    position.x, position.y, size.width, size.height
                ) == id
            })
            .ok_or_else(|| "Selected monitor is unavailable".to_string())?
    };
    let position = monitor.position();
    let size = monitor.size();
    let x = i64::from(position.x) + i64::from(size.width) / 2;
    let y = i64::from(position.y) + i64::from(size.height) / 2;
    Ok((
        i32::try_from(x).map_err(|_| "Invalid monitor bounds")?,
        i32::try_from(y).map_err(|_| "Invalid monitor bounds")?,
    ))
}

async fn operation<R: Runtime, T: Send + 'static>(
    app: AppHandle<R>,
    action: impl FnOnce(&HostDock, &AppHandle<R>) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app
            .try_state::<HostDock>()
            .ok_or_else(|| "Experimental Dock is not initialized".to_string())?;
        action(&state, &app)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Explicit plugin setup; the old engine's terminal gate prevents both renderers
/// from being selected in the same process, even by a legacy Rust tray caller.
pub(crate) fn setup<R: Runtime>(app: &AppHandle<R>) -> Result<(), Box<dyn std::error::Error>> {
    if app.try_state::<HostDock>().is_some() {
        return Err(io::Error::other("Experimental Dock already installed").into());
    }
    crate::native::shutdown().map_err(io::Error::other)?;
    if !app.manage(HostDock::new().map_err(io::Error::other)?) {
        return Err(io::Error::other("Experimental Dock already managed").into());
    }
    Ok(())
}

// Keep the wrappers private and expand their handler inside this module.
// Public #[tauri::command] wrappers are exported as crate-root macros; names
// such as __cmd__show otherwise collide with the legacy command module.
// Preserve original Rust identifiers as well as IPC names: Tauri's optional
// unused-command pruning matches identifiers against existing capability names.
pub(crate) fn invoke_handler<R: Runtime>(
) -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        show,
        hide,
        toggle,
        close,
        open_settings,
        set_monitor,
        get_status,
        get_settings,
        set_settings,
    ]
}
// The frontend invokes the same dock:* command names and generated ACLs.
#[tauri::command]
async fn show<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    operation(app, |state, app| state.show(app)).await
}
#[tauri::command]
async fn hide<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    operation(app, |state, _| state.hide()).await
}
#[tauri::command]
async fn toggle<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    operation(app, |state, app| state.toggle(app)).await
}
#[tauri::command]
async fn close<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    operation(app, |state, _| state.hide()).await
}
#[tauri::command]
fn open_settings() -> Result<(), String> {
    Err("Experimental Dock does not open the legacy native settings dialog; use the existing host settings page".into())
}
#[tauri::command]
async fn set_monitor<R: Runtime>(app: AppHandle<R>, monitor_id: String) -> Result<(), String> {
    operation(app, move |state, app| state.set_monitor(app, monitor_id)).await
}
#[tauri::command]
async fn get_status<R: Runtime>(app: AppHandle<R>) -> Result<DockStatus, String> {
    operation(app, |state, _| {
        Ok(DockStatus {
            visible: state.visible()?,
            supported: true,
        })
    })
    .await
}
#[tauri::command]
fn get_settings() -> Result<DockSettings, String> {
    settings::load()
}
#[tauri::command]
async fn set_settings<R: Runtime>(app: AppHandle<R>, settings: DockSettings) -> Result<(), String> {
    operation(app, move |state, app| state.set_settings(app, settings)).await
}
