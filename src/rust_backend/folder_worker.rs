// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental folder worker: notification registered before snapshot.
//! A host timer may poll nonblocking; no Win32 UI thread waits on a directory.
use super::folder::FolderModel;
use super::watcher::{FolderWatcher, StopSignal, WatchEvent};
use super::worker::{Worker, WorkerError};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    pub is_folder: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    Unchanged,
    Changed(Vec<Entry>),
}
#[derive(Debug)]
pub enum FolderWorkerError {
    Worker(WorkerError),
    Filesystem(io::Error),
    ReplyDisconnected,
}
impl From<WorkerError> for FolderWorkerError {
    fn from(error: WorkerError) -> Self {
        Self::Worker(error)
    }
}
struct Selected {
    path: PathBuf,
    model: FolderModel,
    watcher: FolderWatcher,
}
fn snapshot(model: &FolderModel) -> Vec<Entry> {
    model
        .entries()
        .iter()
        .map(|e| Entry {
            name: e.name().to_owned(),
            is_folder: e.is_folder(),
        })
        .collect()
}
enum Request {
    Open(PathBuf, SyncSender<io::Result<Vec<Entry>>>),
    Poll(SyncSender<io::Result<Poll>>),
}
pub struct FolderWorker {
    worker: Worker<Request>,
}
impl FolderWorker {
    pub fn new(capacity: usize) -> Result<Self, WorkerError> {
        Ok(Self {
            worker: Worker::new(capacity)?,
        })
    }
    pub fn start(&mut self) -> Result<u64, WorkerError> {
        self.worker.start(
            |_| Ok::<Option<Selected>, String>(None),
            |selected, request, stop| {
                match request {
                    Request::Open(path, reply) => {
                        // Drop the former watcher first and never return an old snapshot
                        // if the replacement directory is inaccessible.
                        *selected = None;
                        let result = (|| -> io::Result<Vec<Entry>> {
                            let watcher = FolderWatcher::open(&path, StopSignal::new()?)?;
                            let mut model = FolderModel::default();
                            model.refresh_with_cancel(&path, || stop.is_requested())?;
                            let entries = snapshot(&model);
                            *selected = Some(Selected {
                                path,
                                model,
                                watcher,
                            });
                            Ok(entries)
                        })();
                        let _ = reply.try_send(result);
                    }
                    Request::Poll(reply) => {
                        let result = match selected.as_mut() {
                            None => Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                "no folder selected",
                            )),
                            Some(s) => match s.watcher.wait(Duration::ZERO) {
                                Ok(WatchEvent::Timeout) => Ok(Poll::Unchanged),
                                Ok(WatchEvent::Dirty) => s
                                    .model
                                    .refresh_with_cancel(&s.path, || stop.is_requested())
                                    .map(|()| Poll::Changed(snapshot(&s.model))),
                                Ok(WatchEvent::Stopped) => Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "watcher stopped",
                                )),
                                Err(error) => Err(error),
                            },
                        };
                        if result.is_err() {
                            *selected = None;
                        }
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
    pub fn open(
        &self,
        generation: u64,
        path: PathBuf,
        timeout: Duration,
    ) -> Result<Vec<Entry>, FolderWorkerError> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker
            .try_send(generation, Request::Open(path, reply))?;
        receive(receiver, timeout)
    }
    pub fn poll(&self, generation: u64, timeout: Duration) -> Result<Poll, FolderWorkerError> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.worker.try_send(generation, Request::Poll(reply))?;
        receive(receiver, timeout)
    }
    pub fn shutdown(&mut self, terminal: bool, timeout: Duration) -> Result<(), WorkerError> {
        self.worker.shutdown(terminal, timeout)
    }
}
fn receive<T>(
    receiver: mpsc::Receiver<io::Result<T>>,
    timeout: Duration,
) -> Result<T, FolderWorkerError> {
    match receiver.recv_timeout(timeout) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(FolderWorkerError::Filesystem(error)),
        Err(RecvTimeoutError::Timeout) => Err(WorkerError::Timeout.into()),
        Err(RecvTimeoutError::Disconnected) => Err(FolderWorkerError::ReplyDisconnected),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, thread, time::Instant};
    #[test]
    fn actual_worker_observes_synthetic_change_and_stops() {
        let folder =
            std::env::temp_dir().join(format!("dock-folder-worker-fixture-{}", std::process::id()));
        fs::create_dir(&folder).expect("new isolated fixture");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        fs::write(folder.join("one.txt"), []).unwrap();
        let t = Duration::from_secs(2);
        let mut worker = FolderWorker::new(4).unwrap();
        let gen = worker.start().unwrap();
        worker.wait_ready(gen, t).unwrap();
        let first = worker.open(gen, folder.clone(), t).unwrap();
        assert_eq!(first.len(), 1);
        fs::rename(folder.join("one.txt"), folder.join("two.txt")).unwrap();
        let start = Instant::now();
        let changed = loop {
            assert!(start.elapsed() < t, "watch notification timed out");
            if let Poll::Changed(items) = worker.poll(gen, t).unwrap() {
                break items;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(changed[0].name, "two.txt");
        assert!(worker.open(gen, folder.join("missing"), t).is_err());
        assert!(worker.poll(gen, t).is_err());
        worker.shutdown(true, t).unwrap();
        assert!(worker.start().is_err());
    }
}
