// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental host-driven refresh coordinator. The host submits one bounded
//! tick off the UI thread; Shell work stays on the MTA, raster work on the STA.
use super::{
    folder::FolderModel,
    layout::{compute, LayoutInput},
    native_probe::{HiddenWindowProbe, ProbeError, RenderPlan, RenderTarget},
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
        Arc,
    },
    time::Duration,
};

const NATIVE_TIMEOUT: Duration = Duration::from_secs(3);
static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Only settings supported by the experimental raster path. Host shortcut,
/// toggle semantics, cursor centering, animation and Shell execution stay out.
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
    /// Diagnostic only, never a path or execution authorization.
    pub click: Option<(u64, usize)>,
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
    _lease: SessionLease,
}
impl Session {
    fn new() -> Result<Self, RefreshError> {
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
            _lease: lease,
        })
    }

    fn fail_closed(&mut self) {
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
        cancelled: impl Fn() -> bool,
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
        if !config.visible && state.visible {
            state = self.probe.set_visible(g, false, NATIVE_TIMEOUT)?;
        }
        let folder_changed = self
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
        });
        let mut changed = folder_changed;
        if folder_changed {
            self.watcher = None;
            self.model = FolderModel::default();
            self.watcher = Some(FolderWatcher::open(&config.folder, StopSignal::new()?)?);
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
            // Invalidate pending input before changing the underlying item order or placement.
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
            self.scroll = 0;
            self.hover = None;
        }
        if changed {
            self.model.refresh_with_cancel(&config.folder, &cancelled)?;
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
        if !redraw && state.visible {
            if let Some(receipt) = self.probe.poll_input(g, NATIVE_TIMEOUT)? {
                if receipt.redraw {
                    self.scroll = receipt.scroll_row;
                    self.hover = receipt.hover;
                    redraw = true;
                } else if !receipt.overflowed {
                    click = receipt.clicked.map(|index| (receipt.frame, index));
                }
            }
        }
        if redraw {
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
            state = self.probe.set_visible(g, true, NATIVE_TIMEOUT)?;
        }
        check()?;
        self.config = Some(config);
        Ok(RefreshReceipt {
            state,
            items: input.items,
            scroll_row: self.scroll,
            rendered: redraw,
            click,
        })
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

/// One in-flight tick; dropping the receipt requests cooperative cancellation. Only a host-owned
/// timer should request further ticks, never queued snapshots or UI callbacks.
pub struct PendingRefresh {
    reply: Receiver<Result<RefreshReceipt, RefreshError>>,
    cancelled: Arc<AtomicBool>,
    finished: bool,
}
impl PendingRefresh {
    pub fn try_result(&mut self) -> Option<Result<RefreshReceipt, RefreshError>> {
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
impl Drop for PendingRefresh {
    fn drop(&mut self) {
        if !self.finished {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

struct Request {
    config: RefreshConfig,
    reply: mpsc::SyncSender<Result<RefreshReceipt, RefreshError>>,
    cancelled: Arc<AtomicBool>,
    _permit: Permit,
}
struct Permit(Arc<AtomicBool>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
pub struct RefreshCoordinator {
    worker: Worker<Request>,
    busy: Arc<AtomicBool>,
}
impl RefreshCoordinator {
    pub fn new() -> Result<Self, WorkerError> {
        Ok(Self {
            worker: Worker::new(1)?,
            busy: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn start(&mut self) -> Result<u64, WorkerError> {
        self.worker.start(
            |_| Session::new().map_err(|error| format!("{error:?}")),
            |session, request, stop| {
                let cancelled = || request.cancelled.load(Ordering::Acquire) || stop.is_requested();
                let result = session.refresh(request.config, cancelled);
                if result.is_err() || cancelled() {
                    session.fail_closed();
                }
                // The in-flight guard lives until the reply and cleanup complete.
                if request.reply.try_send(result).is_err() || cancelled() {
                    session.fail_closed();
                }
                Ok(())
            },
        )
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
            Request {
                config,
                reply,
                cancelled: Arc::clone(&cancelled),
                _permit: permit,
            },
        )?;
        Ok(PendingRefresh {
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
        assert_ne!(first.state.monitor, changed.state.monitor);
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
        let next = coordinator.start().unwrap();
        coordinator.wait_ready(next, NATIVE_TIMEOUT).unwrap();
        assert!(matches!(
            coordinator.submit(g, config.clone()),
            Err(WorkerError::StaleGeneration)
        ));
        assert!(tick(&coordinator, next, config).unwrap().rendered);
        coordinator.shutdown(true, NATIVE_TIMEOUT).unwrap();
    }
}
