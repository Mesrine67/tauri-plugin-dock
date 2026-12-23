// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental native worker on its own per-monitor-aware, non-activating STA.
use super::input::ViewportReceipt;
use super::window::{MonitorTicket, OwnedHiddenWindow, StaApartment, WindowMetrics, WindowState};
use super::worker::{Worker, WorkerError};
#[cfg(feature = "rust-native-d2d")]
use super::{
    action::ActionTarget,
    layout::{compute, LayoutInput},
    paint::Appearance,
    render_probe::{render_prepared, PreparedSnapshot, SnapshotError},
};
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

#[derive(Debug)]
pub enum ProbeError {
    Worker(WorkerError),
    Metrics(io::Error),
    Window(io::Error),
    #[cfg(feature = "rust-native-d2d")]
    Render(SnapshotError),
    #[cfg(feature = "rust-native-d2d")]
    Present(io::Error),
    ReplyDisconnected,
}
impl From<WorkerError> for ProbeError {
    fn from(error: WorkerError) -> Self {
        Self::Worker(error)
    }
}
enum Request {
    Metrics(SyncSender<io::Result<WindowMetrics>>),
    Window(WindowRequest),
    ValidateFrame {
        frame: u64,
        index: usize,
        reply: SyncSender<io::Result<bool>>,
    },
    PollInput {
        cancelled: Arc<AtomicBool>,
        reply: SyncSender<io::Result<Option<ViewportReceipt>>>,
    },
    #[cfg(feature = "rust-native-d2d")]
    Render(Box<RenderRequest>),
    #[cfg(feature = "rust-native-d2d")]
    OpenSelection(SelectionRequest),
}

#[cfg(feature = "rust-native-d2d")]
pub(super) struct GuardedSelection {
    pub(super) target: ActionTarget,
    pub(super) monitor: MonitorTicket,
    pub(super) frame: u64,
    pub(super) index: usize,
    pub(super) expires: std::time::Instant,
}

#[cfg(feature = "rust-native-d2d")]
impl GuardedSelection {
    pub(super) fn dispatch_if_current(
        self,
        window: &OwnedHiddenWindow,
        cancelled: impl Fn() -> bool,
        dispatcher: impl FnOnce(ActionTarget) -> io::Result<()>,
    ) -> Result<bool, ProbeError> {
        let allowed = || !cancelled() && std::time::Instant::now() <= self.expires;
        if !allowed()
            || window.validate_ticket(self.monitor).is_err()
            || !window
                .matches_input_frame(self.frame, self.index)
                .map_err(ProbeError::Window)?
            || !allowed()
        {
            return Ok(false);
        }
        // The current frame and guarded model item have been revalidated
        // on this COM STA immediately before the single dispatch.
        dispatcher(self.target).map_err(ProbeError::Window)?;
        Ok(true)
    }
}

#[cfg(feature = "rust-native-d2d")]
struct SelectionRequest {
    selection: GuardedSelection,
    cancelled: Arc<AtomicBool>,
    owner_cancelled: Box<dyn Fn() -> bool + Send + Sync>,
    reply: SyncSender<Result<bool, ProbeError>>,
}

enum WindowAction {
    Prepare(Option<(i32, i32)>),
    SetVisible(bool),
    #[cfg(feature = "rust-native-d2d")]
    HostVisibility {
        visible: bool,
        animated: bool,
        request_focus: bool,
        center_cursor: bool,
        owner_cancelled: Box<dyn Fn() -> bool + Send + Sync>,
    },
    State,
    #[cfg(test)]
    TransparentFixture(MonitorTicket),
}
#[cfg(feature = "rust-native-d2d")]
#[derive(Clone, Copy)]
pub(super) struct HostVisibility {
    pub(super) visible: bool,
    pub(super) animated: bool,
    pub(super) request_focus: bool,
    pub(super) center_cursor: bool,
}
struct WindowRequest {
    action: WindowAction,
    cancelled: Arc<AtomicBool>,
    reply: SyncSender<Result<WindowState, ProbeError>>,
}

/// A small receipt; raster bytes never travel back to the host.
#[cfg(feature = "rust-native-d2d")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderReceipt {
    pub width: u32,
    pub height: u32,
}

#[cfg(feature = "rust-native-d2d")]
struct RenderPermit(Arc<AtomicBool>);
#[cfg(feature = "rust-native-d2d")]
impl RenderPermit {
    fn try_acquire(slot: &Arc<AtomicBool>) -> Result<Self, WorkerError> {
        slot.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| WorkerError::QueueFull)?;
        Ok(Self(Arc::clone(slot)))
    }
}
#[cfg(feature = "rust-native-d2d")]
impl Drop for RenderPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
#[cfg(feature = "rust-native-d2d")]
/// Actual owner-window monitor and clamped positional offsets.
#[derive(Clone, Copy, Debug)]
pub struct RenderTarget {
    pub monitor: MonitorTicket,
    pub offset: (i32, i32),
}

#[cfg(feature = "rust-native-d2d")]
#[derive(Clone, Copy)]
pub struct RenderPlan {
    pub input: LayoutInput,
    pub appearance: Appearance,
    pub hover: Option<usize>,
}

#[cfg(feature = "rust-native-d2d")]
struct RenderRequest {
    snapshot: Arc<PreparedSnapshot>,
    target: Option<RenderTarget>,
    input: LayoutInput,
    appearance: Appearance,
    hover: Option<usize>,
    cancelled: Arc<AtomicBool>,
    reply: SyncSender<Result<RenderReceipt, ProbeError>>,
    // The slot belongs to the command until it is processed or discarded,
    // even if the caller times out. Large snapshots cannot accumulate.
    _permit: RenderPermit,
}

#[cfg(feature = "rust-native-d2d")]
fn validate_target(
    window: &OwnedHiddenWindow,
    target: RenderTarget,
    input: LayoutInput,
) -> Result<(), ProbeError> {
    window
        .validate_ticket(target.monitor)
        .map_err(ProbeError::Window)?;
    let metrics = target.monitor.metrics;
    let (width, height) = metrics.work_area.extent();
    if input.dpi != metrics.dpi.get() || input.work_width != width || input.work_height != height {
        return Err(ProbeError::Render(SnapshotError::Layout(
            "layout does not match monitor ticket",
        )));
    }
    Ok(())
}

/// The window and its apartment live on the worker thread, never the host.
/// The native queue is serviced even when no Rust command is queued.
pub struct HiddenWindowProbe {
    worker: Worker<Request>,
    #[cfg(feature = "rust-native-d2d")]
    render_slot: Arc<AtomicBool>,
}
impl HiddenWindowProbe {
    pub fn new(capacity: usize) -> Result<Self, WorkerError> {
        Ok(Self {
            worker: Worker::new(capacity)?,
            #[cfg(feature = "rust-native-d2d")]
            render_slot: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn start(&mut self) -> Result<u64, WorkerError> {
        self.worker.start_native(
            |_stop| {
                let sta = StaApartment::initialize()
                    .map_err(|error| format!("COM STA HRESULT {error:#x}"))?;
                OwnedHiddenWindow::create_per_monitor(sta).map_err(|error| error.to_string())
            },
            |window, request, stop| {
                match request {
                    Request::Metrics(reply) => {
                        if !stop.is_requested() {
                            let _ = reply.try_send(window.metrics());
                        }
                    }
                    Request::Window(request) => {
                        let cancelled =
                            || stop.is_requested() || request.cancelled.load(Ordering::Acquire);
                        let show = match &request.action {
                            WindowAction::SetVisible(true) => true,
                            #[cfg(feature = "rust-native-d2d")]
                            WindowAction::HostVisibility { visible: true, .. } => true,
                            _ => false,
                        };
                        let result = (|| {
                            if cancelled() {
                                return Err(WorkerError::Cancelled.into());
                            }
                            match request.action {
                                WindowAction::Prepare(point) => {
                                    window.prepare_monitor(point).map_err(ProbeError::Window)?;
                                }
                                WindowAction::SetVisible(value) => {
                                    window.set_visible(value).map_err(ProbeError::Window)?
                                }
                                #[cfg(feature = "rust-native-d2d")]
                                WindowAction::HostVisibility {
                                    visible,
                                    animated,
                                    request_focus,
                                    center_cursor,
                                    owner_cancelled,
                                } => {
                                    window
                                        .set_host_visibility(
                                            visible,
                                            animated,
                                            request_focus,
                                            center_cursor,
                                            || cancelled() || owner_cancelled(),
                                        )
                                        .map_err(ProbeError::Window)?;
                                }
                                WindowAction::State => {}
                                #[cfg(test)]
                                WindowAction::TransparentFixture(ticket) => window
                                    .present_monitor_bgra(ticket, (0, 0), 4, 4, &[0; 64])
                                    .map_err(ProbeError::Window)?,
                            };
                            if cancelled() {
                                return Err(WorkerError::Cancelled.into());
                            }
                            window.state().map_err(ProbeError::Window)
                        })();
                        let failed = result.is_err();
                        let disconnected = request.reply.try_send(result).is_err();
                        if show && (failed || disconnected || cancelled()) {
                            let _ = window.set_visible(false);
                        }
                    }
                    Request::ValidateFrame {
                        frame,
                        index,
                        reply,
                    } => {
                        if !stop.is_requested() {
                            let _ = reply.try_send(window.matches_input_frame(frame, index));
                        }
                    }
                    Request::PollInput { cancelled, reply } => {
                        if !stop.is_requested() && !cancelled.load(Ordering::Acquire) {
                            let result = window.poll_input();
                            if !cancelled.load(Ordering::Acquire) {
                                let _ = reply.try_send(result);
                            }
                        }
                    }
                    #[cfg(feature = "rust-native-d2d")]
                    Request::OpenSelection(request) => {
                        let outcome = request.selection.dispatch_if_current(
                            window,
                            || {
                                stop.is_requested()
                                    || request.cancelled.load(Ordering::Acquire)
                                    || (request.owner_cancelled)()
                            },
                            ActionTarget::shell_open,
                        );
                        let _ = request.reply.try_send(outcome);
                    }
                    #[cfg(feature = "rust-native-d2d")]
                    Request::Render(request) => {
                        let cancelled =
                            || stop.is_requested() || request.cancelled.load(Ordering::Acquire);
                        let result = (|| {
                            if cancelled() {
                                return Err(WorkerError::Cancelled.into());
                            }
                            if let Some(target) = request.target {
                                validate_target(window, target, request.input)?;
                            }
                            let mut appearance = request.appearance;
                            if request.target.is_some() {
                                appearance.backdrop = window
                                    .configure_backdrop(appearance.backdrop, appearance.rounded)
                                    .map_err(ProbeError::Window)?
                                    .effective();
                            }
                            let raster = render_prepared(
                                window.apartment(),
                                &request.snapshot,
                                request.input,
                                appearance,
                                request.hover,
                            )
                            .map_err(ProbeError::Render)?;
                            if cancelled() {
                                return Err(WorkerError::Cancelled.into());
                            }
                            if let Some(target) = request.target {
                                window
                                    .present_monitor_bgra(
                                        target.monitor,
                                        target.offset,
                                        raster.width,
                                        raster.height,
                                        &raster.pixels,
                                    )
                                    .map_err(ProbeError::Present)?;
                                let layout = compute(request.input).map_err(|why| {
                                    ProbeError::Render(SnapshotError::Layout(why))
                                })?;
                                if let Err(error) =
                                    window.bind_input_layout(target.monitor, layout, request.hover)
                                {
                                    let _ = window.set_visible(false);
                                    return Err(ProbeError::Window(error));
                                }
                            } else {
                                window
                                    .present_hidden_bgra(
                                        raster.width,
                                        raster.height,
                                        &raster.pixels,
                                    )
                                    .map_err(ProbeError::Present)?;
                            }
                            Ok(RenderReceipt {
                                width: raster.width,
                                height: raster.height,
                            })
                        })();
                        // Release the slot and the snapshot before acknowledging.
                        let RenderRequest {
                            reply,
                            _permit,
                            snapshot,
                            ..
                        } = *request;
                        drop(snapshot);
                        drop(_permit);
                        let _ = reply.try_send(result);
                    }
                }
                Ok(())
            },
        )
    }
    pub fn wait_ready(&mut self, generation: u64, timeout: Duration) -> Result<(), WorkerError> {
        self.worker.wait_ready(generation, timeout)
    }
    pub fn metrics(&self, generation: u64, timeout: Duration) -> Result<WindowMetrics, ProbeError> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(generation, Request::Metrics(reply))?;
        match receiver.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(ProbeError::Metrics(error)),
            Err(RecvTimeoutError::Timeout) => Err(WorkerError::Timeout.into()),
            Err(RecvTimeoutError::Disconnected) => Err(ProbeError::ReplyDisconnected),
        }
    }

    fn window_command(
        &self,
        generation: u64,
        action: WindowAction,
        timeout: Duration,
    ) -> Result<WindowState, ProbeError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::Window(WindowRequest {
                action,
                cancelled: Arc::clone(&cancelled),
                reply,
            }),
        )?;
        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                cancelled.store(true, Ordering::Release);
                Err(WorkerError::Timeout.into())
            }
            Err(RecvTimeoutError::Disconnected) => Err(ProbeError::ReplyDisconnected),
        }
    }

    /// Reanchor to a physical point on the desired monitor (or the current one).
    /// The previous frame is hidden and invalidated; query the returned DPI for
    /// preparation of fresh Shell icons/layout. No foreign HWND is accepted.
    pub fn prepare_monitor(
        &self,
        generation: u64,
        point: Option<(i32, i32)>,
        timeout: Duration,
    ) -> Result<MonitorTicket, ProbeError> {
        Ok(self
            .window_command(generation, WindowAction::Prepare(point), timeout)?
            .monitor)
    }

    /// Explicit host transition; generic/native probe show remains nonactivating.
    #[cfg(feature = "rust-native-d2d")]
    pub(super) fn set_host_visibility(
        &self,
        generation: u64,
        options: HostVisibility,
        owner_cancelled: impl Fn() -> bool + Send + Sync + 'static,
        timeout: Duration,
    ) -> Result<WindowState, ProbeError> {
        self.window_command(
            generation,
            WindowAction::HostVisibility {
                visible: options.visible,
                animated: options.animated,
                request_focus: options.request_focus,
                center_cursor: options.center_cursor,
                owner_cancelled: Box::new(owner_cancelled),
            },
            timeout,
        )
    }

    /// Show only a valid monitor-aware frame; hide never requires a frame.
    /// A timeout during native calls is uncertainty; reconcile through state().
    pub fn set_visible(
        &self,
        generation: u64,
        visible: bool,
        timeout: Duration,
    ) -> Result<WindowState, ProbeError> {
        self.window_command(generation, WindowAction::SetVisible(visible), timeout)
    }
    pub fn state(&self, generation: u64, timeout: Duration) -> Result<WindowState, ProbeError> {
        self.window_command(generation, WindowAction::State, timeout)
    }

    pub fn matches_input_frame(
        &self,
        generation: u64,
        frame: u64,
        index: usize,
        timeout: Duration,
    ) -> Result<bool, ProbeError> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::ValidateFrame {
                frame,
                index,
                reply,
            },
        )?;
        match receiver.recv_timeout(timeout) {
            Ok(value) => value.map_err(ProbeError::Window),
            Err(RecvTimeoutError::Timeout) => Err(WorkerError::Timeout.into()),
            Err(RecvTimeoutError::Disconnected) => Err(ProbeError::ReplyDisconnected),
        }
    }

    /// Consume owner-window input for the currently visible rendered viewport.
    /// Returned item indices are not commands and must be revalidated against
    /// the same worker generation/viewport frame before any future action.
    pub fn poll_input(
        &self,
        generation: u64,
        timeout: Duration,
    ) -> Result<Option<ViewportReceipt>, ProbeError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::PollInput {
                cancelled: Arc::clone(&cancelled),
                reply,
            },
        )?;
        match receiver.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(ProbeError::Window(error)),
            Err(RecvTimeoutError::Timeout) => {
                cancelled.store(true, Ordering::Release);
                Err(WorkerError::Timeout.into())
            }
            Err(RecvTimeoutError::Disconnected) => Err(ProbeError::ReplyDisconnected),
        }
    }

    /// Submit an owned Shell snapshot to the same STA that owns the hidden
    /// window. One render may be outstanding; a timed-out request retains the
    /// slot until dropped. Cancellation is cooperative around rendering and
    /// presentation, not an interruption of native calls already in flight.
    #[cfg(feature = "rust-native-d2d")]
    pub fn render(
        &self,
        generation: u64,
        snapshot: Arc<PreparedSnapshot>,
        input: LayoutInput,
        appearance: Appearance,
        hover: Option<usize>,
        timeout: Duration,
    ) -> Result<RenderReceipt, ProbeError> {
        self.render_impl(
            generation,
            snapshot,
            RenderPlan {
                input,
                appearance,
                hover,
            },
            None,
            timeout,
        )
    }

    /// Render onto an actual current monitor lease. The caller cannot supply a
    /// foreign window or stale DPI; the same path also supports visible refresh.
    /// Presentation does not implicitly show or activate.
    #[cfg(feature = "rust-native-d2d")]
    pub fn render_monitor(
        &self,
        generation: u64,
        snapshot: Arc<PreparedSnapshot>,
        plan: RenderPlan,
        target: RenderTarget,
        timeout: Duration,
    ) -> Result<RenderReceipt, ProbeError> {
        self.render_impl(generation, snapshot, plan, Some(target), timeout)
    }

    #[cfg(feature = "rust-native-d2d")]
    fn render_impl(
        &self,
        generation: u64,
        snapshot: Arc<PreparedSnapshot>,
        plan: RenderPlan,
        target: Option<RenderTarget>,
        timeout: Duration,
    ) -> Result<RenderReceipt, ProbeError> {
        let RenderPlan {
            input,
            appearance,
            hover,
        } = plan;
        let permit = RenderPermit::try_acquire(&self.render_slot)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::Render(Box::new(RenderRequest {
                snapshot,
                target,
                input,
                appearance,
                hover,
                cancelled: Arc::clone(&cancelled),
                reply,
                _permit: permit,
            })),
        )?;
        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                cancelled.store(true, Ordering::Release);
                Err(WorkerError::Timeout.into())
            }
            Err(RecvTimeoutError::Disconnected) => Err(ProbeError::ReplyDisconnected),
        }
    }
    /// Private native launch path. No public/user-supplied path or verb.
    /// The caller consumed a live click and owns a guarded folder item.
    #[cfg(feature = "rust-native-d2d")]
    pub(super) fn open_selection(
        &self,
        generation: u64,
        selection: GuardedSelection,
        owner_cancelled: impl Fn() -> bool + Send + Sync + 'static,
        timeout: Duration,
    ) -> Result<bool, ProbeError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::OpenSelection(SelectionRequest {
                selection,
                cancelled: Arc::clone(&cancelled),
                owner_cancelled: Box::new(owner_cancelled),
                reply,
            }),
        )?;
        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                cancelled.store(true, Ordering::Release);
                Err(WorkerError::Timeout.into())
            }
            Err(RecvTimeoutError::Disconnected) => Err(ProbeError::ReplyDisconnected),
        }
    }

    pub fn shutdown(&mut self, terminal: bool, timeout: Duration) -> Result<(), WorkerError> {
        self.worker.shutdown(terminal, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hidden_worker_starts_queries_and_restarts_then_terminal_stops() {
        let t = Duration::from_secs(2);
        let mut probe = HiddenWindowProbe::new(4).unwrap();
        let first = probe.start().unwrap();
        probe.wait_ready(first, t).unwrap();
        let metrics = probe.metrics(first, t).unwrap();
        assert!(metrics.work_area.left < metrics.work_area.right);
        assert!(matches!(
            probe.metrics(first.wrapping_add(1), t),
            Err(ProbeError::Worker(WorkerError::StaleGeneration))
        ));
        probe.shutdown(false, t).unwrap();
        let second = probe.start().unwrap();
        assert_ne!(first, second);
        probe.wait_ready(second, t).unwrap();
        assert!(probe.metrics(second, t).is_ok());
        probe.shutdown(true, t).unwrap();
        assert!(probe.start().is_err());
    }
    #[test]
    fn generation_scoped_monitor_visibility_lifecycle_is_nonactivating() {
        let t = Duration::from_secs(3);
        let mut probe = HiddenWindowProbe::new(4).unwrap();
        let g = probe.start().unwrap();
        probe.wait_ready(g, t).unwrap();
        let a = probe.prepare_monitor(g, None, t).unwrap();
        let initial = probe.state(g, t).unwrap();
        assert_eq!(initial.monitor, a);
        assert!(!initial.visible && !initial.surface_ready && !initial.foreground);
        assert!(probe.set_visible(g, true, t).is_err());
        assert!(matches!(
            probe.set_visible(g + 1, true, t),
            Err(ProbeError::Worker(WorkerError::StaleGeneration))
        ));
        // A 4x4 fully transparent raster never obstructs user activity.
        probe
            .window_command(g, WindowAction::TransparentFixture(a), t)
            .unwrap();
        let shown = probe.set_visible(g, true, t).unwrap();
        assert!(shown.visible && shown.surface_ready && !shown.foreground);
        assert_eq!(shown.bounds.extent(), (4, 4));
        let hidden = probe.set_visible(g, false, t).unwrap();
        assert!(!hidden.visible && hidden.surface_ready && !hidden.foreground);
        assert!(probe.set_visible(g, true, t).unwrap().visible);
        let b = probe.prepare_monitor(g, None, t).unwrap();
        assert_ne!(b, a);
        assert!(!probe.state(g, t).unwrap().visible);
        assert!(probe.set_visible(g, true, t).is_err());
        assert!(probe
            .window_command(g, WindowAction::TransparentFixture(a), t)
            .is_err());
        probe.shutdown(false, t).unwrap();
        let next = probe.start().unwrap();
        probe.wait_ready(next, t).unwrap();
        assert!(probe
            .window_command(next, WindowAction::TransparentFixture(b), t)
            .is_err());
        assert!(!probe.state(next, t).unwrap().visible);
        probe.shutdown(true, t).unwrap();
    }
    #[cfg(feature = "rust-native-d2d")]
    #[test]
    fn render_slot_rejects_second_payload_until_owner_drops_it() {
        let slot = Arc::new(AtomicBool::new(false));
        let permit = RenderPermit::try_acquire(&slot).unwrap();
        assert!(matches!(
            RenderPermit::try_acquire(&slot),
            Err(WorkerError::QueueFull)
        ));
        drop(permit);
        assert!(RenderPermit::try_acquire(&slot).is_ok());
    }
    #[cfg(feature = "rust-native-d2d")]
    #[test]
    fn owned_shell_snapshot_is_presented_on_native_worker() {
        use super::super::{
            folder::FolderModel, paint::Backdrop, render_probe::prepare_snapshot,
            shell_icon::ShellIconProvider,
        };
        use std::{fs, path::PathBuf};
        let folder =
            std::env::temp_dir().join(format!("dock-native-render-fixture-{}", std::process::id()));
        fs::create_dir(&folder).expect("new isolated fixture");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        fs::write(folder.join("Synthetic.txt"), []).unwrap();
        let t = Duration::from_secs(3);
        let mut probe = HiddenWindowProbe::new(4).unwrap();
        let first = probe.start().unwrap();
        probe.wait_ready(first, t).unwrap();
        let ticket = probe.prepare_monitor(first, None, t).unwrap();
        let (work_width, work_height) = ticket.metrics.work_area.extent();
        let input = LayoutInput {
            items: 1,
            columns: 0,
            rows: 0,
            padding: 20,
            header: false,
            scroll_row: 0,
            dpi: ticket.metrics.dpi.get(),
            work_width,
            work_height,
        };
        let appearance = Appearance {
            show_folder_name: false,
            show_item_count: false,
            rounded: true,
            backdrop: Backdrop::Solid,
            opacity_percent: 45,
        };
        let snapshot = Arc::new(
            std::thread::spawn(move || {
                let provider = ShellIconProvider::new().unwrap();
                let mut model = FolderModel::default();
                model.refresh(&folder).unwrap();
                prepare_snapshot(&provider, &mut model, input, || false).unwrap()
            })
            .join()
            .unwrap(),
        );
        assert!(matches!(
            probe.render(
                first.wrapping_add(1),
                Arc::clone(&snapshot),
                input,
                appearance,
                None,
                t
            ),
            Err(ProbeError::Worker(WorkerError::StaleGeneration))
        ));
        let mut invalid = input;
        invalid.items = 2;
        assert!(matches!(
            probe.render(first, Arc::clone(&snapshot), invalid, appearance, None, t),
            Err(ProbeError::Render(SnapshotError::Layout(_)))
        ));
        let receipt = probe
            .render(first, Arc::clone(&snapshot), input, appearance, Some(0), t)
            .unwrap();
        assert!(receipt.width > 1 && receipt.height > 1);
        assert_eq!(Arc::strong_count(&snapshot), 1);
        assert!(probe.metrics(first, t).is_ok());
        // The arbitrary hidden probe raster cannot be shown.
        assert!(probe.set_visible(first, true, t).is_err());
        let target = RenderTarget {
            monitor: ticket,
            offset: (i32::MAX, i32::MAX),
        };
        let plan = RenderPlan {
            input,
            appearance,
            hover: None,
        };
        let mut wrong = plan;
        wrong.input.work_width -= 1;
        assert!(matches!(
            probe.render_monitor(first, Arc::clone(&snapshot), wrong, target, t),
            Err(ProbeError::Render(SnapshotError::Layout(_)))
        ));
        let current = probe
            .render_monitor(first, Arc::clone(&snapshot), plan, target, t)
            .unwrap();
        assert_eq!(current, receipt);
        let state = probe.state(first, t).unwrap();
        assert!(!state.visible && !state.foreground && state.surface_ready);
        assert!(probe.poll_input(first, t).unwrap().is_none());
        assert!(matches!(
            probe.poll_input(first + 1, t),
            Err(ProbeError::Worker(WorkerError::StaleGeneration))
        ));
        assert_eq!(state.bounds.extent(), (receipt.width, receipt.height));
        assert_eq!(
            (state.bounds.right, state.bounds.bottom),
            (
                ticket.metrics.work_area.right,
                ticket.metrics.work_area.bottom
            )
        );
        // Re-preparing invalidates the lease even if the DPI/work area match.
        probe.prepare_monitor(first, None, t).unwrap();
        assert!(matches!(
            probe.render_monitor(first, Arc::clone(&snapshot), plan, target, t),
            Err(ProbeError::Window(_))
        ));
        probe.shutdown(false, t).unwrap();
        let second = probe.start().unwrap();
        probe.wait_ready(second, t).unwrap();
        assert_eq!(
            probe
                .render(second, snapshot, input, appearance, None, t)
                .unwrap(),
            receipt
        );
        probe.shutdown(true, t).unwrap();
    }
}
