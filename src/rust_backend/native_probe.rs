// SPDX-License-Identifier: GPL-3.0-or-later
//! Hidden-window worker probe with dedicated Win32 message pumping.
use super::window::{OwnedHiddenWindow, StaApartment, WindowMetrics};
use super::worker::{Worker, WorkerError};
#[cfg(feature = "rust-native-d2d")]
use super::{
    layout::LayoutInput,
    paint::Appearance,
    render_probe::{render_prepared, PreparedSnapshot, SnapshotError},
};
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
#[cfg(feature = "rust-native-d2d")]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

#[derive(Debug)]
pub enum ProbeError {
    Worker(WorkerError),
    Metrics(io::Error),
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
    #[cfg(feature = "rust-native-d2d")]
    Render(Box<RenderRequest>),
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
struct RenderRequest {
    snapshot: Arc<PreparedSnapshot>,
    input: LayoutInput,
    appearance: Appearance,
    hover: Option<usize>,
    cancelled: Arc<AtomicBool>,
    reply: SyncSender<Result<RenderReceipt, ProbeError>>,
    // The slot belongs to the command until it is processed or discarded,
    // even if the caller times out. Large snapshots cannot accumulate.
    _permit: RenderPermit,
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
                OwnedHiddenWindow::create(sta).map_err(|error| error.to_string())
            },
            |window, request, stop| {
                match request {
                    Request::Metrics(reply) => {
                        if !stop.is_requested() {
                            let _ = reply.try_send(window.metrics());
                        }
                    }
                    #[cfg(feature = "rust-native-d2d")]
                    Request::Render(request) => {
                        let cancelled =
                            || stop.is_requested() || request.cancelled.load(Ordering::Acquire);
                        let result = (|| {
                            if cancelled() {
                                return Err(WorkerError::Cancelled.into());
                            }
                            let raster = render_prepared(
                                window.apartment(),
                                &request.snapshot,
                                request.input,
                                request.appearance,
                                request.hover,
                            )
                            .map_err(ProbeError::Render)?;
                            if cancelled() {
                                return Err(WorkerError::Cancelled.into());
                            }
                            window
                                .present_hidden_bgra(raster.width, raster.height, &raster.pixels)
                                .map_err(ProbeError::Present)?;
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
        let permit = RenderPermit::try_acquire(&self.render_slot)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(
            generation,
            Request::Render(Box::new(RenderRequest {
                snapshot,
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
        let input = LayoutInput {
            items: 1,
            columns: 0,
            rows: 0,
            padding: 20,
            header: false,
            scroll_row: 0,
            dpi: 96,
            work_width: 1920,
            work_height: 1080,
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
        let t = Duration::from_secs(3);
        let mut probe = HiddenWindowProbe::new(4).unwrap();
        let first = probe.start().unwrap();
        probe.wait_ready(first, t).unwrap();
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
