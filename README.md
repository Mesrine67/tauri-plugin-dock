# tauri-plugin-dock

Windows-native Dock component for Tauri 2, implemented in Rust with a single in-process Win32/Direct2D renderer and TypeScript bindings.

**Qualification status:** the Rust engine replaces the former C++ build in this development branch. Visible host integration, performance/soak and signed installer validation remain release gates.

## Install

Add the Rust plugin as a Git dependency:

```toml
tauri-plugin-dock = { git = "https://github.com/Mesrine67/tauri-plugin-dock" }
```

Register with `.plugin(tauri_plugin_dock::init())` inside your Tauri 2 builder. Give the host window only required `dock:allow-*` permissions. The default features enable the native Windows Rust renderer; other platforms report the Dock unsupported. The JavaScript bindings are in `guest-js/index.ts`; no npm package has been published.

## Architecture

- Rust Tauri commands, unchanged generated permissions and the existing registry schema.
- Win32 owner HWND, Direct2D/DirectWrite/WIC software raster and bounded Shell folder/thumbnail workers in-process. No separate Dock executable or C++ FFI.
- Host application owns global shortcut/hold-vs-toggle ordering, tray, autostart, updates and settings UI; the plugin offers a managed Rust settings preview.
- Windows 10/11 x64. No global input hook installed by this plugin.

### Calling from host Rust

Use the managed state instead of the former process-global native bridge. Native operations wait for acknowledgement; call them on the host's blocking task or ordered shortcut worker, not the UI thread.

```rust
let dock = tauri_plugin_dock::api::managed(&app)?;
dock.set_monitor(&app, "primary".into())?;
dock.show(&app)?;
```

`hide()` closes the active owner; `toggle(&app)` respects its current state. The host settings page may call `preview(&app, settings)` / `end_preview()`; no extra IPC permission is needed. The old native settings dialog is not available; route users to the host settings page. The earlier `init_experimental()`/ `api::experimental` names alias the same Rust engine for source migration, not a second backend.

## Validation

```powershell
cargo test --lib --test managed_host -- --test-threads=1
cargo check --no-default-features --all-targets
```

See [FXMP-MIGRATION.md](docs/FXMP-MIGRATION.md) and [RUST-BACKEND.md](docs/RUST-BACKEND.md) for the host integration recipe and real-Windows acceptance gates.

## Attribution and license

Based on [Dock by Dolu](https://github.com/DoluTattoo), with integration changes in FXMP OS. The original C++ source and attribution are preserved in Git history, and its GPL license is retained as [LICENSE](LICENSE). Rust ports retain their upstream attribution. This plugin is GPL-3.0-or-later.
