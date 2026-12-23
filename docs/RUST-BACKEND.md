# Native Rust backend migration

PR #1 targets main after the bounded C++ lifecycle fixes (15147c4) were integrated by PR #2. The existing FXMP OS #79 dependency remains unchanged. This branch is experimental: no Rust backend selector or production activation until native parity and performance are demonstrated.

## Implemented

- `layout.rs`, `lifecycle.rs`: DPI-aware grid, scrolling, hit testing, monitor placement, generation-aware start/stop model; 96-item cap.
- `worker.rs`: bounded FIFO, dedicated cancellation, acknowledged startup/exit, owned join handles; timeouts retain ownership rather than terminate or duplicate threads. Deferred retirement requires reaping by the caller. The native worker waits on a private auto-reset command event and its own Win32 message queue, dispatches bounded batches between FIFO commands, and gives stop priority; the portable worker retains its condition-variable path.
- `folder.rs`, `folder_worker.rs`, `watcher.rs`: bounded nonrecursive enumeration, folders first, natural ordering, hidden/system exclusion on Windows, cancellable refresh between filesystem operations, native change notifications registered before the snapshot, generation-scoped icon buffers.
- `window.rs`, `native_probe.rs`: private initially-hidden Win32 layered window, dedicated COM STA with a scoped per-monitor-v2 DPI context, nonactivating explicit show/hide, actual visibility and bounds receipts, and owned resource cleanup. A physical monitor point (or current monitor) creates a window-instance/revision ticket; preparing another monitor, display/DPI/settings notifications, or metrics drift revoke the previous raster and hide the window. No process DPI change, host/foreign HWND control, foreground activation, or input hooks.
- `input.rs`: bounded ordinary mouse events for the owning HWND, coalesced motion, high-resolution wheel accumulation and clamped scroll rows. Hover and paired down/up clicks are hit-tested against the successfully rendered physical layout, not a pending scroll. A receipt contains a frame identifier and absolute item index only; overflow, hide, display invalidation and frame replacement cancel pending press state. The private WndProc records events via an owner-thread map (no raw Rust pointer, global hook, activation, or Shell execution).
- `shell_icon.rs`: Explorer display names and Shell icons converted by WIC to bounded owned premultiplied BGRA, on a separate MTA thread. No thumbnails or execution of folder entries.
- `paint.rs`, `d2d.rs`, `render_probe.rs`: deterministic drawing geometry, body/borders/highlight, clipping, transparency and fade, Direct2D software rasterization, DirectWrite text, WIC PBGRA readback and hidden layered-window presentation. Only owned snapshot data crosses COM apartment boundaries. The native worker consumes a generation-tagged owned snapshot, renders and presents on its own STA, and returns only a small size receipt. Monitor-aware rendering validates actual DPI and work area, places the raster within those bounds (including negative monitor origins) and allows explicit visibility or refresh; arbitrary hidden test rasters cannot be shown. A single render slot prevents large icon snapshots accumulating; timeout is cooperative and the slot stays held until the command is processed or discarded. No window is foreground-activated.

- `refresh.rs`: explicit experimental host-tick coordinator on a separate Shell MTA, with one owned native STA and at most one in-flight request. It registers directory notifications before enumeration, reuses the bounded presentation snapshot while idle, re-prepares after folder/monitor/DPI invalidation, redraws the actual hover/scroll viewport, and maps the legacy left-aligned/vertically centered placement before clamping. Invalid or cancelled work hides the private window and drops the stale model; an inner shutdown timeout retains the outer session lease until actual exit. Click receipts remain diagnostic indices and never launch a file. No timer or host integration starts in production.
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

The native tests explicitly show/hide a **fully transparent 4×4 synthetic window** with no activation, verify clamped placement, and send simulated display/DPI/settings messages only to that private window. They check actual visibility, invalidated display tickets, stale-generation and replacement-window rejection, thread DPI restoration, and hidden Shell-to-Direct2D rendering using the real selected monitor metrics. A separate fully transparent fixture posts ordinary mouse move/down/up/wheel/leave messages only to its own HWND and verifies absolute click indices across a rendered scroll, with no foreground activation. The pure input suite checks partial-wheel deltas, scroll clamping, coalescing, overflow, and stale-frame rejection. These are native mechanism tests, not a physical multi-monitor configuration change, real visible Dock usability, or performance test. Timed-out visibility commands use cooperative cancellation; an in-flight Windows call may already have executed, so the caller must reconcile actual state. The worker attempts to hide unacknowledged show operations.

New experimental entry path: `prepare_monitor(generation, point, timeout)` → read the returned monitor metrics and prepare an owned Shell snapshot at its DPI → `render_monitor(generation, snapshot, plan, target, timeout)` → `set_visible(generation, true, timeout)`. Use `state` to reconcile actual visibility/monitor changes; `set_visible(false)` is always permitted on the owned HWND. On an invalidated ticket, prepare and render anew. While visible, `poll_input` returns the bounded frame/scroll/hover/click receipt; to apply scroll or hover, the caller must render the requested viewport again. Clicks during an unrendered scroll or across frame changes are rejected. Only the same frame and worker generation can qualify any future action. Poll timeout can discard an unacknowledged receipt but cannot execute an action. There is intentionally no host/API route to these experimental commands yet.

The experimental Rust-only host entry now lives at `api::experimental`: read `load_settings()` off the UI thread, map an explicit `refresh_config(&settings, monitor_point, visible)`, start and wait for the coordinator off that thread, then let a host-owned timer call `submit(generation, config)` and inspect the returned `PendingRefresh::try_result()` without blocking. A busy coordinator returns QueueFull rather than queueing snapshots; retry on the next timer tick. Dropping a pending receipt requests cooperative cancellation (an in-flight native operation may already have completed); on shutdown use the bounded acknowledgement and do not duplicate workers after a timeout. No existing host calls this path yet. The host still owns its timer, toggle/hold semantics, cursor centering, animation, monitor identifier resolution and validated dispatch. No automatic production activation, no registry write, no new Tauri permission.

The new native integration test invokes this coordinator with a synthetic folder, checks actual hidden WIC/D2D surface creation, idle tick reuse, directory growth notification, appearance/monitor re-preparation, missing-folder failure and recovery, rejection of a second session, shutdown/restart and stale-generation rejection. It does not show a visible production Dock or test real user input/physical multi-monitor changes.
## Remaining production gates

1. Finish the native worker composition for real input/focus, validated click dispatch (bounded receipts and host-tick scroll/hover repaint implemented), actual host timer and physical monitor/DPI transition validation, shutdown/restart and resource lifecycle. The foundational nonactivating show/hide and display-ticket invalidation mechanisms are implemented and covered by native fixture tests. Complete Shell thumbnail/cache parity and rendering resource recreation/device loss as applicable; validate backdrop/animation on a visible surface.
2. Route the experimental coordinator from the existing host API without expanding permissions (read-only settings mapper now available); preserve host-owned tray, shortcuts, autostart, updater and preview. No silent fallback or duplicate native workers.
3. Execute real Windows A/B qualification against the C++ backend (FXMP OS #109), including focus, multi-monitor/DPI, idle and soak, memory, CPU, startup/shutdown and NSIS/MSI install/upgrade. No measured performance gain is claimed.
4. Only after parity and review, change the default and remove the legacy C++ build. Preserve the GPL license and upstream attribution.

Do not switch the FXMP OS pin or enable the Rust backend in production before these gates pass.

Win32 contracts used: [thread DPI context](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setthreaddpiawarenesscontext), [nonactivating positioning](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos), and [DPI change notification](https://learn.microsoft.com/en-us/windows/win32/hidpi/wm-dpichanged).
