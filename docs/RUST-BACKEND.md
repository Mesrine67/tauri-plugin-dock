# Native Rust backend migration

PR #1 targets main after the bounded C++ lifecycle fixes (15147c4) were integrated by PR #2. The existing FXMP OS #79 dependency remains unchanged. This branch is experimental: no Rust backend selector or production activation until native parity and performance are demonstrated.

## Implemented

- `layout.rs`, `lifecycle.rs`: DPI-aware grid, scrolling, hit testing, monitor placement, generation-aware start/stop model; 96-item cap.
- `worker.rs`: bounded FIFO, dedicated cancellation, acknowledged startup/exit, owned join handles; timeouts retain ownership rather than terminate or duplicate threads. Deferred retirement requires reaping by the caller. The native worker waits on a private auto-reset command event and its own Win32 message queue, dispatches bounded batches between FIFO commands, and gives stop priority; the portable worker retains its condition-variable path.
- `folder.rs`, `folder_worker.rs`, `watcher.rs`: bounded nonrecursive enumeration, folders first, natural ordering, hidden/system exclusion on Windows, cancellable refresh between filesystem operations, native change notifications registered before the snapshot, generation-scoped icon buffers.
- `window.rs`, `native_probe.rs`: private hidden Win32 layered window, thread-owned COM STA, monitor/DPI and owned resource cleanup. No foreign HWND control, show or activation.
- `shell_icon.rs`: Explorer display names and Shell icons converted by WIC to bounded owned premultiplied BGRA, on a separate MTA thread. No thumbnails or execution of folder entries.
- `paint.rs`, `d2d.rs`, `render_probe.rs`: deterministic drawing geometry, body/borders/highlight, clipping, transparency and fade, Direct2D software rasterization, DirectWrite text, WIC PBGRA readback and hidden layered-window presentation. Only owned snapshot data crosses COM apartment boundaries. The hidden native worker now consumes a generation-tagged owned snapshot, renders and presents on its own STA, and returns only a small size receipt. A single render slot prevents large icon snapshots accumulating; timeout is cooperative and the slot stays held until the command is processed or discarded. No visible window is activated.

The current Tauri commands, settings schema, capabilities, original license and source attribution remain unchanged. The C++ engine still builds and is the only active renderer. `rust-backend-core` exposes the pure layer, `rust-native-window` adds Win32 probes, and `rust-native-d2d` enables the integrated Windows probes. These are compile-time experimental features, not backend selectors.

## Verification

Run the pure unit tests from the plugin root without building Tauri or C++:

```powershell
rustc --edition 2021 --test src/rust_backend/mod.rs -o "$env:TEMP/fxmp-dock-core-tests.exe"
& "$env:TEMP/fxmp-dock-core-tests.exe"
```

For Windows native integration:

```powershell
cargo check --all-targets --features rust-native-d2d
cargo test --lib --features rust-native-d2d -- --test-threads=1
```

The CI also checks the unchanged default plugin, executes the legacy C++ bridge harness, and compiles TypeScript. Use isolated synthetic fixture directories; none of these probes activates a real dock or changes host settings.

## Remaining production gates

1. Compose the native workers for active visibility/input/focus, monitor and DPI transitions, scroll/hover/click behavior, shutdown/restart, and resource lifecycle. Complete Shell thumbnail/cache parity and rendering resource recreation/device loss as applicable; validate backdrop/animation on a visible surface.
2. Connect to the existing host API and settings without expanding permissions; preserve host-owned tray, shortcuts, autostart, updater and preview. No silent fallback or duplicate native workers.
3. Execute real Windows A/B qualification against the C++ backend (FXMP OS #109), including focus, multi-monitor/DPI, idle and soak, memory, CPU, startup/shutdown and NSIS/MSI install/upgrade. No measured performance gain is claimed.
4. Only after parity and review, change the default and remove the legacy C++ build. Preserve the GPL license and upstream attribution.

Do not switch the FXMP OS pin or enable the Rust backend in production before these gates pass.
