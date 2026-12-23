//! Experimental pure-Rust Dock core; default renderer remains C++.
#[cfg(all(windows, feature = "rust-native-d2d"))]
mod action;
#[cfg(all(windows, feature = "rust-native-d2d"))]
pub mod d2d;
pub mod folder;
#[cfg(all(windows, feature = "rust-native-window"))]
pub mod folder_worker;
#[cfg(all(windows, feature = "rust-native-d2d"))]
pub mod host;
pub mod input;
pub mod layout;
pub mod lifecycle;
#[cfg(all(windows, feature = "rust-native-window"))]
pub mod native_probe;
pub mod paint;
#[cfg(all(windows, feature = "rust-native-d2d"))]
pub mod refresh;
#[cfg(all(windows, feature = "rust-native-d2d"))]
pub mod render_probe;
#[cfg(all(windows, feature = "rust-native-d2d"))]
pub mod shell_icon;
#[cfg(all(windows, feature = "rust-native-window"))]
pub mod watcher;
#[cfg(all(windows, feature = "rust-native-window"))]
pub mod window;
pub mod worker;
