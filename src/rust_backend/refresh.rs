// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental host-driven refresh coordinator. The host submits one bounded
//! tick off the UI thread; Shell work stays on the MTA, raster work on the STA.
use super::{
    action::ActionSnapshot,
    folder::FolderModel,
    layout::{compute, LayoutInput},
    native_probe::{
        GuardedSelection, HiddenWindowProbe, HostVisibility, ProbeError, RenderPlan, RenderTarget,
    },
    paint::Appearance,
    render_probe::{prepare_snapshot, PreparedSnapshot, SnapshotError},
    shell_icon::ShellIconProvider,
    watcher::{FolderWatcher, StopSignal, WatchEvent},
    window::{MonitorTicket, WindowState},
    worker::{Worker, WorkerError},
};
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const NATIVE_TIMEOUT: Duration = Duration::from_secs(3);
static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Only settings supported by the experimental raster path. Host shortcut,
/// toggle semantics stay with the host. Presentation settings are explicit;
/// ordinary diagnostics do not request foreground or cursor movement.
#[derive(Clone, Debug, PartialEq)]
pub struct RefreshConfig {
    pub folder: PathBuf,
    pub columns: usize,
    pub rows: usize,
    pub padding: u32,
    pub appearance: Appearance,
    pub monitor_point: Option<(i32, i32)>,
    pub offset: (i32, i32),
    pub visible: bool,
    pub animations: bool,
    pub center_cursor: bool,
    pub request_focus: bool,
    /// Visible host settings preview: never focus, launch or dismiss via input.
    pub preview: bool,
}

#[derive(Debug)]
pub enum RefreshError {
    Worker(WorkerError),
    Native(ProbeError),
    Io(io::Error),
    Snapshot(SnapshotError),
    InvalidLayout(&'static str),
    Disconnected,
}
impl From<WorkerError> for RefreshError {
    fn from(value: WorkerError) -> Self {
        Self::Worker(value)
    }
}
impl From<ProbeError> for RefreshError {
    fn from(value: ProbeError) -> Self {
        Self::Native(value)
    }
}
impl From<io::Error> for RefreshError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<SnapshotError> for RefreshError {
    fn from(value: SnapshotError) -> Self {
        Self::Snapshot(value)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RefreshReceipt {
    pub state: WindowState,
    pub items: usize,
    pub scroll_row: usize,
    pub rendered: bool,
    pub dismissed: bool,
    /// An opaque, short-lived one-use item selection. The diagnostic
    /// coordinator only reports it; an isolated host may dispatch it internally.
    pub click: Option<ClickIntent>,
}

/// Opaque evidence from a paired input event, scoped to native frame and monitor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClickIntent {
    ticket: MonitorTicket,
    frame: u64,
    index: usize,
    sequence: u64,
}
#[derive(Debug, Eq, PartialEq)]
pub struct ValidatedSelection {
    pub name: std::ffi::OsString,
    pub is_folder: bool,
}
#[derive(Default)]
struct SelectionGate {
    sequence: u64,
    pending: Option<(ClickIntent, Instant)>,
}
impl SelectionGate {
    fn issue(&mut self, ticket: MonitorTicket, frame: u64, index: usize) -> Option<ClickIntent> {
        self.sequence = self.sequence.checked_add(1)?;
        let intent = ClickIntent {
            ticket,
            frame,
            index,
            sequence: self.sequence,
        };
        self.pending = Some((intent, Instant::now()));
        Some(intent)
    }
    fn clear(&mut self) {
        self.pending = None;
    }
    fn consume_until(&mut self, intent: ClickIntent) -> Option<Instant> {
        self.pending.take().and_then(|(issued, instant)| {
            let expires = instant + Duration::from_secs(1);
            (issued == intent && Instant::now() <= expires).then_some(expires)
        })
    }
    #[cfg(test)]
    fn consume(&mut self, intent: ClickIntent) -> bool {
        self.consume_until(intent).is_some()
    }
}
struct SessionLease;
impl SessionLease {
    fn acquire() -> Result<Self, WorkerError> {
        SESSION_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| WorkerError::Lifecycle("experimental coordinator already active"))?;
        Ok(Self)
    }
}
impl Drop for SessionLease {
    fn drop(&mut self) {
        SESSION_ACTIVE.store(false, Ordering::Release);
    }
}

struct Session {
    probe: HiddenWindowProbe,
    generation: u64,
    provider: ShellIconProvider,
    model: FolderModel,
    watcher: Option<FolderWatcher>,
    config: Option<RefreshConfig>,
    target: Option<MonitorTicket>,
    snapshot: Option<Arc<PreparedSnapshot>>,
    scroll: usize,
    hover: Option<usize>,
    selection: SelectionGate,
    actions: Option<ActionSnapshot>,
    dispatch_enabled: bool,
    _lease: SessionLease,
}
impl Session {
    fn new(dispatch_enabled: bool) -> Result<Self, RefreshError> {
        let lease = SessionLease::acquire()?;
        let provider = ShellIconProvider::new()?;
        let mut probe = HiddenWindowProbe::new(4)?;
        let generation = probe.start()?;
        if let Err(error) = probe.wait_ready(generation, NATIVE_TIMEOUT) {
            stop_native(&mut probe);
            return Err(error.into());
        }
        Ok(Self {
            probe,
            generation,
            provider,
            model: FolderModel::default(),
            watcher: None,
            config: None,
            target: None,
            snapshot: None,
            scroll: 0,
            hover: None,
            selection: SelectionGate::default(),
            actions: None,
            dispatch_enabled,
            _lease: lease,
        })
    }

    fn fail_closed(&mut self) {
        self.selection.clear();
        self.actions = None;
        self.provider.clear_cache();
        let _ = self
            .probe
            .set_visible(self.generation, false, NATIVE_TIMEOUT);
        self.config = None;
        self.target = None;
        self.snapshot = None;
        self.watcher = None;
        self.model = FolderModel::default();
        self.scroll = 0;
        self.hover = None;
    }

    fn refresh(
        &mut self,
        config: RefreshConfig,
        cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
        explicit: bool,
    ) -> Result<RefreshReceipt, RefreshError> {
        let check = || -> Result<(), RefreshError> {
            if cancelled() {
                Err(WorkerError::Cancelled.into())
            } else {
                Ok(())
            }
        };
        check()?;
        let g = self.generation;
        let mut state = self.probe.state(g, NATIVE_TIMEOUT)?;
        let was_visible = state.visible;
        if !config.visible {
            self.selection.clear();
        }
        if !config.visible && state.visible {
            state = if self.dispatch_enabled {
                self.probe.set_host_visibility(
                    g,
                    HostVisibility {
                        visible: false,
                        animated: config.animations,
                        request_focus: false,
                        center_cursor: false,
                    },
                    cancelled.clone(),
                    NATIVE_TIMEOUT,
                )?
            } else {
                self.probe.set_visible(g, false, NATIVE_TIMEOUT)?
            };
        }
        let folder_changed = self.watcher.is_none()
            || self
                .config
                .as_ref()
                .is_none_or(|old| old.folder != config.folder);
        let point_changed = self
            .config
            .as_ref()
            .is_none_or(|old| old.monitor_point != config.monitor_point);
        let styling_changed = self.config.as_ref().is_none_or(|old| {
            old.columns != config.columns
                || old.rows != config.rows
                || old.padding != config.padding
                || old.appearance != config.appearance
                || old.offset != config.offset
                || old.preview != config.preview
        });
        let mut changed = folder_changed;
        if folder_changed {
            self.provider.clear_cache();
            self.watcher = None;
            self.model = FolderModel::default();
            self.watcher = Some(FolderWatcher::open_visual(
                &config.folder,
                StopSignal::new()?,
            )?);
        } else if let Some(watcher) = self.watcher.as_mut() {
            changed = match watcher.wait(Duration::ZERO)? {
                WatchEvent::Timeout => false,
                WatchEvent::Dirty => true,
                WatchEvent::Stopped => return Err(WorkerError::Cancelled.into()),
            };
        }
        let previous_dpi = self.target.map(|ticket| ticket.metrics.dpi);
        let display_changed =
            point_changed || self.target != Some(state.monitor) || !state.surface_ready;
        if display_changed || changed || styling_changed {
            self.selection.clear();
            self.scroll = 0;
            self.hover = None;
        }
        if display_changed {
            // Only a physical display change invalidates/reanchors the HWND.
            // Folder/settings redraws invalidate the frame when presenting
            // but must not hide and surrender foreground on every refresh.
            let prepared = self
                .probe
                .prepare_monitor(g, config.monitor_point, NATIVE_TIMEOUT)?;
            state = self.probe.state(g, NATIVE_TIMEOUT)?;
            if state.monitor != prepared {
                return Err(RefreshError::InvalidLayout(
                    "monitor changed during preparation",
                ));
            }
            self.target = Some(prepared);
        }
        if changed {
            self.model
                .refresh_with_display_names(&config.folder, &cancelled, |path| {
                    self.provider.display_name(path).ok()
                })?;
            if self.dispatch_enabled {
                // Unsupported/unidentifiable folders may remain displayable,
                // but no file action is possible without a fresh snapshot.
                self.actions = ActionSnapshot::capture(&self.model, &cancelled).ok();
            }
        }
        check()?;
        let monitor = state.monitor;
        let (work_width, work_height) = monitor.metrics.work_area.extent();
        let mut input = LayoutInput {
            items: self.model.entries().len(),
            columns: config.columns,
            rows: config.rows,
            padding: config.padding,
            header: config.appearance.show_folder_name || config.appearance.show_item_count,
            scroll_row: self.scroll,
            dpi: monitor.metrics.dpi.get(),
            work_width,
            work_height,
        };
        let reprepare = changed
            || display_changed
            || previous_dpi != Some(monitor.metrics.dpi)
            || self.snapshot.is_none();
        if reprepare {
            self.snapshot = Some(Arc::new(prepare_snapshot(
                &self.provider,
                &mut self.model,
                input,
                &cancelled,
            )?));
        }
        check()?;
        let mut redraw = reprepare || styling_changed;
        if !config.visible && self.hover.take().is_some() {
            redraw = true;
        }
        let mut click = None;
        if state.visible {
            if let Some(receipt) = self.probe.poll_input(g, NATIVE_TIMEOUT)? {
                if receipt.interacted {
                    self.selection.clear();
                }
                if receipt.dismissed && !config.preview {
                    self.hide_host(cancelled.clone())?;
                    return Ok(RefreshReceipt {
                        state: self.probe.state(g, NATIVE_TIMEOUT)?,
                        items: 0,
                        scroll_row: 0,
                        rendered: true,
                        dismissed: true,
                        click: None,
                    });
                }
                if !redraw && receipt.redraw {
                    self.scroll = receipt.scroll_row;
                    self.hover = receipt.hover;
                    redraw = true;
                } else if !redraw && !receipt.overflowed && !config.preview {
                    click = receipt
                        .clicked
                        .and_then(|index| self.selection.issue(monitor, receipt.frame, index));
                }
            }
        }
        if redraw {
            self.selection.clear();
            input.scroll_row = self.scroll;
            let layout = compute(input).map_err(RefreshError::InvalidLayout)?;
            self.scroll = layout.scroll_row;
            // Legacy Dock is left-aligned and vertically centered within the work area.
            let centered_y = ((i64::from(work_height) - i64::from(layout.height)) / 2)
                .saturating_add(i64::from(config.offset.1))
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                as i32;
            check()?;
            self.probe.render_monitor(
                g,
                Arc::clone(self.snapshot.as_ref().unwrap()),
                RenderPlan {
                    input,
                    appearance: config.appearance,
                    hover: self.hover,
                },
                RenderTarget {
                    monitor,
                    offset: (config.offset.0, centered_y),
                },
                NATIVE_TIMEOUT,
            )?;
        }
        check()?;
        state = self.probe.state(g, NATIVE_TIMEOUT)?;
        if state.monitor != monitor || !state.surface_ready {
            return Err(RefreshError::InvalidLayout(
                "surface invalidated during refresh",
            ));
        }
        if config.visible && !state.visible {
            state = if self.dispatch_enabled {
                // A monitor/appearance recovery tick never reclaims focus or
                // moves the pointer. Only an explicit first show may do so.
                self.probe.set_host_visibility(
                    g,
                    HostVisibility {
                        visible: true,
                        animated: config.animations
                            && explicit
                            && !config.preview
                            && config.request_focus
                            && !was_visible,
                        request_focus: explicit
                            && !config.preview
                            && config.request_focus
                            && !was_visible,
                        center_cursor: config.center_cursor
                            && !config.preview
                            && explicit
                            && config.request_focus
                            && !was_visible,
                    },
                    cancelled.clone(),
                    NATIVE_TIMEOUT,
                )?
            } else {
                self.probe.set_visible(g, true, NATIVE_TIMEOUT)?
            };
        }
        check()?;
        self.config = Some(config);
        Ok(RefreshReceipt {
            state,
            items: input.items,
            scroll_row: self.scroll,
            rendered: redraw,
            dismissed: false,
            click,
        })
    }

    fn validate_click(&mut self, intent: ClickIntent) -> Result<Option<Instant>, RefreshError> {
        let Some(expires) = self.selection.consume_until(intent) else {
            return Ok(None);
        };
        if !self
            .config
            .as_ref()
            .is_some_and(|config| config.visible && !config.preview)
            || self.target != Some(intent.ticket)
        {
            return Ok(None);
        }
        let Some(watcher) = self.watcher.as_mut() else {
            return Ok(None);
        };
        if watcher.wait(Duration::ZERO)? != WatchEvent::Timeout {
            // Revoke the current display but retain desired config for the next timer tick.
            let desired = self.config.clone();
            self.fail_closed();
            self.config = desired;
            return Ok(None);
        }
        if !self.probe.matches_input_frame(
            self.generation,
            intent.frame,
            intent.index,
            NATIVE_TIMEOUT,
        )? {
            return Ok(None);
        }
        Ok((Instant::now() <= expires).then_some(expires))
    }

    fn validate_selection(
        &mut self,
        intent: ClickIntent,
    ) -> Result<Option<ValidatedSelection>, RefreshError> {
        let Some(expires) = self.validate_click(intent)? else {
            return Ok(None);
        };
        let Some(entry) = self.model.entries().get(intent.index) else {
            return Ok(None);
        };
        // A caller never supplies a path. Even the validated selection exposes
        // only a display-side basename/type; executing it needs a separate design.
        let metadata = std::fs::symlink_metadata(entry.path())?;
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || metadata.is_dir() != entry.is_folder()
        {
            return Ok(None);
        }
        if !self.probe.matches_input_frame(
            self.generation,
            intent.frame,
            intent.index,
            NATIVE_TIMEOUT,
        )? {
            return Ok(None);
        }
        let selection = ValidatedSelection {
            name: entry.name().to_owned(),
            is_folder: entry.is_folder(),
        };
        if self.watcher.as_mut().unwrap().wait(Duration::ZERO)? != WatchEvent::Timeout {
            let desired = self.config.clone();
            self.fail_closed();
            self.config = desired;
            return Ok(None);
        }
        Ok((Instant::now() <= expires).then_some(selection))
    }

    fn hide_host(
        &mut self,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), RefreshError> {
        let animated = self.dispatch_enabled && self.config.as_ref().is_some_and(|c| c.animations);
        self.selection.clear();
        let hidden = self.probe.set_host_visibility(
            self.generation,
            HostVisibility {
                visible: false,
                animated,
                request_focus: false,
                center_cursor: false,
            },
            cancelled,
            NATIVE_TIMEOUT,
        );
        self.fail_closed();
        hidden.map(|_| ()).map_err(Into::into)
    }

    fn dispatch_selection(
        &mut self,
        intent: ClickIntent,
        owner_busy: Arc<AtomicBool>,
        stopped: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<bool, RefreshError> {
        let Some(expires) = self.validate_click(intent)? else {
            return Ok(false);
        };
        // A separately submitted configuration wins over an idle click.
        if stopped() || owner_busy.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(snapshot) = self.actions.as_ref() else {
            return Ok(false);
        };
        let target = match snapshot.authorize(intent.index) {
            Ok(Some(target)) => target,
            // A missing, moved, unsupported, or replaced item is rejected.
            _ => return Ok(false),
        };
        if self.watcher.as_mut().unwrap().wait(Duration::ZERO)? != WatchEvent::Timeout {
            let desired = self.config.clone();
            self.fail_closed();
            self.config = desired;
            return Ok(false);
        }
        if stopped() || owner_busy.load(Ordering::Acquire) || Instant::now() > expires {
            return Ok(false);
        }
        // Transfer owned no-delete-share handles, not a caller path. The STA
        // rechecks the rendered frame/ticket and deadline at actual dispatch.
        self.probe
            .open_selection(
                self.generation,
                GuardedSelection {
                    target,
                    monitor: intent.ticket,
                    frame: intent.frame,
                    index: intent.index,
                    expires,
                },
                move || stopped() || owner_busy.load(Ordering::Acquire),
                NATIVE_TIMEOUT,
            )
            .map_err(RefreshError::Native)
    }
}

// This runs only on the background owner, not the host. A timed-out inner
// shutdown must not acknowledge outer exit or allow a replacement HWND.
fn stop_native(probe: &mut HiddenWindowProbe) {
    while matches!(
        probe.shutdown(true, NATIVE_TIMEOUT),
        Err(WorkerError::Timeout)
    ) {}
}
impl Drop for Session {
    fn drop(&mut self) {
        stop_native(&mut self.probe);
    }
}

/// One explicit in-flight command; dropping the receipt requests cooperative cancellation.
/// Manual or automatic idle ticks never queue snapshots or call the UI.
pub type PendingRefresh = Pending<RefreshReceipt>;
pub type PendingSelection = Pending<Option<ValidatedSelection>>;
pub(super) type PendingHide = Pending<()>;
pub struct Pending<T> {
    reply: Receiver<Result<T, RefreshError>>,
    cancelled: Arc<AtomicBool>,
    finished: bool,
}
impl<T> Pending<T> {
    pub fn try_result(&mut self) -> Option<Result<T, RefreshError>> {
        if self.finished {
            return None;
        }
        let result = match self.reply.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(RefreshError::Disconnected),
        };
        self.finished = true;
        Some(result)
    }
}
impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        if !self.finished {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

enum Request {
    Refresh {
        config: RefreshConfig,
        reply: mpsc::SyncSender<Result<RefreshReceipt, RefreshError>>,
        cancelled: Arc<AtomicBool>,
        _permit: Permit,
    },
    Validate {
        intent: ClickIntent,
        reply: mpsc::SyncSender<Result<Option<ValidatedSelection>, RefreshError>>,
        cancelled: Arc<AtomicBool>,
        _permit: Permit,
    },
    Hide {
        reply: mpsc::SyncSender<Result<(), RefreshError>>,
        cancelled: Arc<AtomicBool>,
        _permit: Permit,
    },
    Tick,
}
struct Permit(Arc<AtomicBool>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
type SharedLatest = Arc<Mutex<Option<Result<RefreshReceipt, RefreshError>>>>;
pub struct RefreshCoordinator {
    worker: Worker<Request>,
    busy: Arc<AtomicBool>,
    latest: SharedLatest,
}
impl RefreshCoordinator {
    pub fn new() -> Result<Self, WorkerError> {
        Ok(Self {
            worker: Worker::new(1)?,
            busy: Arc::new(AtomicBool::new(false)),
            latest: Arc::new(Mutex::new(None)),
        })
    }
    pub fn start(&mut self) -> Result<u64, WorkerError> {
        self.start_impl(None, false)
    }
    /// Explicit experiment: execute periodic ticks only after a successful
    /// configuration command. No host UI or registry change is implied.
    pub fn start_automatic(&mut self, interval: Duration) -> Result<u64, WorkerError> {
        self.start_impl(Some(interval), false)
    }
    /// Only the opted-in host controller enables real native item actions;
    /// generic/public probe coordinators remain inert.
    pub(super) fn start_host_actions(&mut self, interval: Duration) -> Result<u64, WorkerError> {
        self.start_impl(Some(interval), true)
    }
    fn start_impl(
        &mut self,
        interval: Option<Duration>,
        dispatch: bool,
    ) -> Result<u64, WorkerError> {
        use super::lifecycle::Phase;
        if let Phase::Running(g) | Phase::Starting(g) = self.worker.phase() {
            return Ok(g);
        }
        *self.latest.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let latest = Arc::clone(&self.latest);
        let owner_busy = Arc::clone(&self.busy);
        let init = move |_: &super::worker::StopToken<Request>| {
            Session::new(dispatch).map_err(|error| format!("{error:?}"))
        };
        let handler = move |session: &mut Session,
                            request: Request,
                            stop: &super::worker::StopToken<Request>| {
            match request {
                Request::Refresh {
                    config,
                    reply,
                    cancelled,
                    _permit,
                } => {
                    let stop_check = stop.owned_cancel_check();
                    let cancelled = move || cancelled.load(Ordering::Acquire) || stop_check();
                    // A host configuration supersedes previous automatic receipts.
                    *latest.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    let result = session.refresh(config, cancelled.clone(), true);
                    if result.is_err() || cancelled() {
                        session.fail_closed();
                    }
                    if reply.try_send(result).is_err() || cancelled() {
                        session.fail_closed();
                    }
                }
                Request::Validate {
                    intent,
                    reply,
                    cancelled,
                    _permit,
                } => {
                    if !cancelled.load(Ordering::Acquire) && !stop.is_requested() {
                        let result = session.validate_selection(intent);
                        if result.is_err() {
                            session.fail_closed();
                        }
                        if !cancelled.load(Ordering::Acquire) && !stop.is_requested() {
                            let _ = reply.try_send(result);
                        }
                    }
                }
                Request::Hide {
                    reply,
                    cancelled,
                    _permit,
                } => {
                    let stop_check = stop.owned_cancel_check();
                    let cancelled = move || cancelled.load(Ordering::Acquire) || stop_check();
                    *latest.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    let result = session.hide_host(cancelled);
                    let _ = reply.try_send(result);
                }
                Request::Tick => {
                    if let Some(config) = session.config.clone() {
                        let result = (|| {
                            let mut receipt =
                                session.refresh(config, stop.owned_cancel_check(), false)?;
                            if dispatch {
                                // Only an idle native tick may open an item.
                                // Explicit config/status operations never launch.
                                if let Some(intent) = receipt.click.take() {
                                    session.dispatch_selection(
                                        intent,
                                        Arc::clone(&owner_busy),
                                        stop.owned_cancel_check(),
                                    )?;
                                }
                            }
                            Ok(receipt)
                        })();
                        if result.is_err() {
                            session.fail_closed();
                        }
                        let mut slot = latest.lock().unwrap_or_else(|p| p.into_inner());
                        // Retain a diagnostic click until the next substantive
                        // change; no unbounded event queue is maintained.
                        let substantive = result
                            .as_ref()
                            .map_or(true, |r| r.rendered || r.click.is_some());
                        if slot.is_none() || substantive {
                            *slot = Some(result);
                        }
                    }
                }
            }
            Ok(())
        };
        match interval {
            Some(interval) => self
                .worker
                .start_periodic(interval, || Request::Tick, init, handler),
            None => self.worker.start(init, handler),
        }
    }

    /// The latest timer result, never an unbounded queue. Old generations are rejected.
    pub fn take_latest(
        &self,
        generation: u64,
    ) -> Result<Option<Result<RefreshReceipt, RefreshError>>, WorkerError> {
        if self.worker.phase() != super::lifecycle::Phase::Running(generation) {
            return Err(WorkerError::StaleGeneration);
        }
        Ok(self.latest.lock().unwrap_or_else(|p| p.into_inner()).take())
    }
    /// Validate a single opaque click against the current owner frame and
    /// folder. Returns only an inert name/type receipt; never launches an item.
    pub fn validate_selection(
        &self,
        generation: u64,
        intent: ClickIntent,
    ) -> Result<PendingSelection, WorkerError> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| WorkerError::QueueFull)?;
        let permit = Permit(Arc::clone(&self.busy));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::Validate {
                intent,
                reply,
                cancelled: Arc::clone(&cancelled),
                _permit: permit,
            },
        )?;
        Ok(Pending {
            reply: receiver,
            cancelled,
            finished: false,
        })
    }
    pub fn wait_ready(&mut self, generation: u64, timeout: Duration) -> Result<(), WorkerError> {
        self.worker.wait_ready(generation, timeout)
    }
    pub fn submit(
        &self,
        generation: u64,
        config: RefreshConfig,
    ) -> Result<PendingRefresh, WorkerError> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| WorkerError::QueueFull)?;
        let permit = Permit(Arc::clone(&self.busy));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::Refresh {
                config,
                reply,
                cancelled: Arc::clone(&cancelled),
                _permit: permit,
            },
        )?;
        Ok(Pending {
            reply: receiver,
            cancelled,
            finished: false,
        })
    }
    pub(super) fn hide_host(&self, generation: u64) -> Result<PendingHide, WorkerError> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| WorkerError::QueueFull)?;
        let permit = Permit(Arc::clone(&self.busy));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::Hide {
                reply,
                cancelled: Arc::clone(&cancelled),
                _permit: permit,
            },
        )?;
        Ok(Pending {
            reply: receiver,
            cancelled,
            finished: false,
        })
    }

    pub fn shutdown(&mut self, terminal: bool, timeout: Duration) -> Result<(), WorkerError> {
        self.worker.shutdown(terminal, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_backend::paint::Backdrop;
    use std::{fs, thread, time::Instant};

    fn tick(
        coordinator: &RefreshCoordinator,
        generation: u64,
        config: RefreshConfig,
    ) -> Result<RefreshReceipt, RefreshError> {
        let start = Instant::now();
        let mut pending = loop {
            match coordinator.submit(generation, config.clone()) {
                Ok(pending) => break pending,
                Err(WorkerError::QueueFull) if start.elapsed() < Duration::from_secs(8) => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(error) => return Err(error.into()),
            }
        };
        loop {
            if let Some(result) = pending.try_result() {
                return result;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "refresh timed out"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn host_ticks_refresh_actual_hidden_shell_raster_without_activation() {
        let folder =
            std::env::temp_dir().join(format!("dock-refresh-fixture-{}", std::process::id()));
        fs::create_dir(&folder).expect("isolated fixture");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        fs::write(folder.join("one.txt"), []).unwrap();
        let mut config = RefreshConfig {
            folder: folder.clone(),
            columns: 1,
            rows: 1,
            padding: 20,
            appearance: Appearance {
                show_folder_name: true,
                show_item_count: true,
                rounded: true,
                backdrop: Backdrop::Solid,
                opacity_percent: 45,
            },
            monitor_point: None,
            offset: (0, 0),
            visible: false,
            animations: false,
            center_cursor: false,
            request_focus: false,
            preview: false,
        };
        let mut coordinator = RefreshCoordinator::new().unwrap();
        let g = coordinator.start().unwrap();
        coordinator.wait_ready(g, NATIVE_TIMEOUT).unwrap();
        let mut duplicate = RefreshCoordinator::new().unwrap();
        let duplicate_generation = duplicate.start().unwrap();
        assert!(matches!(
            duplicate.wait_ready(duplicate_generation, NATIVE_TIMEOUT),
            Err(WorkerError::Startup(_))
        ));
        duplicate.shutdown(true, NATIVE_TIMEOUT).unwrap();
        let first = tick(&coordinator, g, config.clone()).unwrap();
        assert!(
            first.rendered
                && first.state.surface_ready
                && !first.state.visible
                && !first.state.foreground
        );
        assert_eq!(first.items, 1);
        assert!(!tick(&coordinator, g, config.clone()).unwrap().rendered);
        fs::write(folder.join("two.txt"), []).unwrap();
        let start = Instant::now();
        let changed = loop {
            let r = tick(&coordinator, g, config.clone()).unwrap();
            if r.items == 2 {
                break r;
            }
            assert!(
                start.elapsed() < NATIVE_TIMEOUT,
                "directory changes not seen"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(changed.rendered);
        assert_eq!(first.state.monitor, changed.state.monitor); // model changes replace a frame, not the monitor
                                                                // Same name and item count, but changed contents must invalidate the
                                                                // image snapshot rather than wait for a create/rename/delete.
        fs::write(folder.join("one.txt"), b"new in-place content").unwrap();
        let start = Instant::now();
        loop {
            let r = tick(&coordinator, g, config.clone()).unwrap();
            assert_eq!(r.items, 2);
            if r.rendered {
                break;
            }
            assert!(
                start.elapsed() < NATIVE_TIMEOUT,
                "content update not rendered"
            );
            thread::sleep(Duration::from_millis(10));
        }
        config.appearance.opacity_percent = 80;
        assert!(tick(&coordinator, g, config.clone()).unwrap().rendered);
        config.monitor_point = Some((first.state.bounds.left, first.state.bounds.top));
        assert!(tick(&coordinator, g, config.clone()).unwrap().rendered);
        config.folder = folder.join("missing");
        assert!(tick(&coordinator, g, config.clone()).is_err());
        config.folder = folder;
        let recovered = tick(&coordinator, g, config.clone()).unwrap();
        assert!(recovered.rendered && recovered.state.surface_ready && !recovered.state.visible);
        assert_eq!(recovered.items, 2);
        coordinator.shutdown(false, NATIVE_TIMEOUT).unwrap();
        let next = coordinator
            .start_automatic(Duration::from_millis(50))
            .unwrap();
        coordinator.wait_ready(next, NATIVE_TIMEOUT).unwrap();
        assert!(matches!(
            coordinator.submit(g, config.clone()),
            Err(WorkerError::StaleGeneration)
        ));
        let automatic = tick(&coordinator, next, config.clone()).unwrap();
        assert!(automatic.rendered);
        let mut gate = SelectionGate::default();
        let token = gate.issue(automatic.state.monitor, 1, 0).unwrap();
        assert!(gate.consume(token));
        assert!(!gate.consume(token));
        let expired = gate.issue(automatic.state.monitor, 1, 0).unwrap();
        gate.pending.as_mut().unwrap().1 = Instant::now() - Duration::from_secs(2);
        assert!(!gate.consume(expired));
        let token = gate.issue(automatic.state.monitor, 1, 0).unwrap();
        let other = gate.issue(automatic.state.monitor, 1, 0).unwrap();
        assert_ne!(token, other);
        assert!(!gate.consume(token));
        assert!(matches!(
            coordinator.validate_selection(g, other),
            Err(WorkerError::StaleGeneration)
        ));
        let mut rejected = coordinator.validate_selection(next, other).unwrap();
        let selection_deadline = Instant::now();
        loop {
            assert!(
                selection_deadline.elapsed() < NATIVE_TIMEOUT,
                "selection validation timed out"
            );
            if let Some(result) = rejected.try_result() {
                assert!(result.unwrap().is_none());
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        fs::write(config.folder.join("three.txt"), []).unwrap();
        let start = Instant::now();
        loop {
            if let Some(result) = coordinator.take_latest(next).unwrap() {
                let result = result.unwrap();
                if result.items == 3 {
                    assert!(result.rendered);
                    assert!(!result.state.visible);
                    break;
                }
            }
            assert!(
                start.elapsed() < NATIVE_TIMEOUT,
                "automatic refresh did not observe folder change"
            );
            thread::sleep(Duration::from_millis(5));
        }
        coordinator.shutdown(true, NATIVE_TIMEOUT).unwrap();
    }
}
