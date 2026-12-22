// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental hidden-window worker probe. No show/activate or rendering.
use super::window::{OwnedHiddenWindow, StaApartment, WindowMetrics};
use super::worker::{Worker, WorkerError};
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::Duration;

#[derive(Debug)]
pub enum ProbeError {
    Worker(WorkerError),
    Metrics(io::Error),
    ReplyDisconnected,
}
impl From<WorkerError> for ProbeError {
    fn from(error: WorkerError) -> Self {
        Self::Worker(error)
    }
}
struct MetricsRequest {
    reply: SyncSender<io::Result<WindowMetrics>>,
}

/// The window and its apartment live on the worker thread, never the host.
/// A future visible renderer needs a real Win32 message loop before activation.
pub struct HiddenWindowProbe {
    worker: Worker<MetricsRequest>,
}
impl HiddenWindowProbe {
    pub fn new(capacity: usize) -> Result<Self, WorkerError> {
        Ok(Self {
            worker: Worker::new(capacity)?,
        })
    }
    pub fn start(&mut self) -> Result<u64, WorkerError> {
        self.worker.start(
            |_stop| {
                let sta = StaApartment::initialize()
                    .map_err(|error| format!("COM STA HRESULT {error:#x}"))?;
                OwnedHiddenWindow::create(sta).map_err(|error| error.to_string())
            },
            |window, request, stop| {
                if !stop.is_requested() {
                    // One result fits; a timed-out caller drops its receiver,
                    // and a late response never blocks this worker.
                    let _ = request.reply.try_send(window.metrics());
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
        self.worker.try_send(generation, MetricsRequest { reply })?;
        match receiver.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(ProbeError::Metrics(error)),
            Err(RecvTimeoutError::Timeout) => Err(WorkerError::Timeout.into()),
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
}
