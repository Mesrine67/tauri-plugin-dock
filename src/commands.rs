//! Fallback commands preserve the deployed ACL names on unsupported targets.
#[cfg(not(all(windows, feature = "rust-native-d2d")))]
use crate::settings::DockSettings;
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockStatus {
    pub visible: bool,
    pub supported: bool,
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
fn unavailable<T>() -> Result<T, String> {
    Err("Dock requires the Windows Rust native renderer".into())
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub fn show() -> Result<(), String> {
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub fn hide() -> Result<(), String> {
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub fn toggle() -> Result<(), String> {
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub fn close() -> Result<(), String> {
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub fn open_settings() -> Result<(), String> {
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub async fn set_monitor(monitor_id: String) -> Result<(), String> {
    let _ = monitor_id;
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub fn get_settings() -> Result<DockSettings, String> {
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub async fn set_settings(settings: DockSettings) -> Result<(), String> {
    let _ = settings;
    unavailable()
}

#[cfg(not(all(windows, feature = "rust-native-d2d")))]
#[tauri::command]
pub fn get_status() -> DockStatus {
    DockStatus {
        visible: false,
        supported: false,
    }
}
