#[cfg(not(all(windows, feature = "rust-only")))]
use crate::settings::DockSettings;
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockStatus {
    pub visible: bool,
    pub supported: bool,
}

#[cfg(not(windows))]
fn unavailable() -> Result<(), String> {
    Err("Dock currently supports Windows 10/11 only".to_string())
}

#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub fn show() -> Result<(), String> {
    #[cfg(windows)]
    {
        return crate::native::show();
    }
    #[cfg(not(windows))]
    {
        unavailable()
    }
}
#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub fn hide() -> Result<(), String> {
    #[cfg(windows)]
    {
        return crate::native::hide();
    }
    #[cfg(not(windows))]
    {
        unavailable()
    }
}
#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub fn toggle() -> Result<(), String> {
    #[cfg(windows)]
    {
        return crate::native::toggle();
    }
    #[cfg(not(windows))]
    {
        unavailable()
    }
}
#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub fn close() -> Result<(), String> {
    #[cfg(windows)]
    {
        return crate::native::close();
    }
    #[cfg(not(windows))]
    {
        unavailable()
    }
}
#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub fn open_settings() -> Result<(), String> {
    #[cfg(windows)]
    {
        return crate::native::open_settings();
    }
    #[cfg(not(windows))]
    {
        unavailable()
    }
}
#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub async fn set_monitor(monitor_id: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        return tauri::async_runtime::spawn_blocking(move || {
            crate::native::set_monitor(&monitor_id)
        })
        .await
        .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = monitor_id;
        unavailable()
    }
}
#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub fn get_settings() -> Result<DockSettings, String> {
    #[cfg(windows)]
    {
        return crate::settings::load();
    }
    #[cfg(not(windows))]
    {
        unavailable()?;
        unreachable!()
    }
}

#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub async fn set_settings(settings: DockSettings) -> Result<(), String> {
    #[cfg(windows)]
    {
        return tauri::async_runtime::spawn_blocking(move || crate::settings::save(settings))
            .await
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = settings;
        unavailable()
    }
}

#[cfg(not(all(windows, feature = "rust-only")))]
#[tauri::command]
pub fn get_status() -> DockStatus {
    DockStatus {
        visible: {
            #[cfg(windows)]
            {
                crate::native::is_visible()
            }
            #[cfg(not(windows))]
            {
                false
            }
        },
        supported: cfg!(windows),
    }
}
