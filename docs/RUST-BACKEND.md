# Native Rust backend migration

Base: `fix/bounded-native-lifecycle` at 15147c4. This draft is stacked on the corrected C++ bridge; it does not change the dependency pinned by FXMP OS #79. No runtime switch until native parity and performance are demonstrated.

## First implementation

- `src/rust_backend/layout.rs`: port of the grid geometry from Dolu's OverlayWindow.cpp, including physical pixel rectangles, DPI, scroll and hit testing, negative-monitor placement and offset clamping. Retains the 96 item cap and grid/padding bounds. Rejects invalid or too-small work areas rather than clipping cells or invoking an invalid clamp. Hit testing returns the absolute item index.
- `src/rust_backend/lifecycle.rs`: deterministic worker-generation state machine; no duplicate spawn, stale acknowledgements ignored, stop during startup, terminal shutdown and no restart before actual exit. This is a state model, not yet a running Win32 worker.
- `rust-backend-core`: opt-in feature for compiling the experimental module. It is not a backend selector and never creates a window or changes current commands. The C++ engine still builds and is the only active renderer.
- Existing settings schema, Tauri IPC and capabilities, upstream license and copyright are unchanged.

Run pure core tests without Tauri, C++ or user settings on Windows:

```powershell
rustc --edition 2021 --test src/rust_backend/mod.rs -o "$env:TEMP/fxmp-dock-core-tests.exe"
& "$env:TEMP/fxmp-dock-core-tests.exe"
```

Use a dedicated temporary directory when executing concurrent test jobs. CI also compiles the feature with the full plugin and runs the existing C++ bridge harness.

## Implementation stages

| Stage | Work | Acceptance |
|---|---|---|
| 1 | Pure geometry and lifecycle model | Unit tests and unchanged default plugin |
| 2 | Rust worker with bounded FIFO, dedicated stop signal and acknowledged startup/exit | Synthetic blocked worker, queue full, stale generation and timeout tests; no forced thread termination |
| 3 | Folder enumeration, notification and icon pipeline | 96 entry cap, folders first, Explorer names, hidden/system exclusion, bounded owned buffers and stale generation discard; no detached workers or raw payload pointers |
| 4 | Win32 window, monitor/DPI and COM RAII | Dedicated window thread, explicit ownership, no foreign window control, synthetic focus and DPI tests |
| 5 | Direct2D/DirectWrite/WIC renderer, alpha, backdrop and animation | Equivalent geometry, icons/text, scrolling, resource recreation after device loss; no extra WebView |
| 6 | Host integration, settings migration and preview | Existing API/permissions unchanged; host owns updater, tray, shortcuts and autostart |
| 7 | A/B acceptance, installation and removal of C++ build | Real Windows renderer, clean shutdown, idle/soak, NSIS/MSI and updater parity before changing default |

Prefer Microsoft's windows crate for Win32, Direct2D, DirectWrite, WIC, Shell and DWM, and evaluate notify for the folder watcher. Pin compatible dependency versions only when needed. No new dependency is required for stage 1. Keep unsafe platform calls narrowly scoped with documented invariants. Preserve original LICENSE and source attribution even after retiring the legacy build. Do not copy upstream update checks or native settings windows into the Rust backend; these responsibilities belong to the Tauri host. Do not enable a Rust backend that cannot render or silently fall back in production.

## Blocking gates

No native Rust window, graphics device, worker thread, folder scan or registry access has been implemented in this first stage. No performance gain has been measured. Follow FXMP OS #109's qualification protocol once both renderers exist. Do not merge this stacked PR or switch FXMP OS #79 to it until reviewed and independently qualified.
