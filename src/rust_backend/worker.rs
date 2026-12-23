// SPDX-License-Identifier: GPL-3.0-or-later
//! Portable worker ownership. Not connected to a native window.
use super::lifecycle::{Action, Lifecycle, Phase};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_COMMANDS: usize = 256;

#[cfg(all(windows, feature = "rust-native-window"))]
mod native_wake {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{CreateEventW, SetEvent},
        UI::WindowsAndMessaging::{
            DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
            MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
        },
    };

    // An unnamed non-inheritable auto-reset event. Commands remain in the
    // owned mailbox; this event carries no pointers, tokens or user payload.
    pub(super) struct Wake(OwnedHandle);
    impl Wake {
        pub(super) fn new() -> io::Result<Self> {
            let raw = unsafe { CreateEventW(null(), 0, 0, null()) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreateEventW returned a new CloseHandle-compatible handle.
            Ok(Self(unsafe { OwnedHandle::from_raw_handle(raw) }))
        }

        pub(super) fn signal(&self) -> io::Result<()> {
            if unsafe { SetEvent(self.0.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn wait(&self) -> io::Result<()> {
            let handle = self.0.as_raw_handle();
            // The one-second fail-safe also allows stop to be observed if
            // signaling ever fails. Normally the event/message queue wakes us.
            let r = unsafe {
                MsgWaitForMultipleObjectsEx(1, &handle, 1000, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
            };
            match r {
                WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
                x if x == WAIT_OBJECT_0 + 1 => Ok(()),
                WAIT_FAILED => Err(io::Error::last_os_error()),
                _ => Err(io::Error::other("unexpected native worker wait result")),
            }
        }

        pub(super) fn pump_batch(&self) -> io::Result<()> {
            // Dedicated owner thread only. Bound the number of dispatched
            // messages before returning to cancellation and the command FIFO.
            // COM may also have hidden windows on this STA thread.
            for _ in 0..32 {
                let mut message = MSG::default();
                if unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } == 0 {
                    break;
                }
                if message.message == WM_QUIT {
                    return Err(io::Error::other("native worker received WM_QUIT"));
                }
                if !message.hwnd.is_null() {
                    // SAFETY: MSG was retrieved from this dedicated thread's
                    // queue and holds no Rust-owned raw message payload.
                    unsafe {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
            Ok(())
        }
    }
}

enum WaitMode {
    Portable,
    #[cfg(all(windows, feature = "rust-native-window"))]
    Native(native_wake::Wake),
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkerError {
    Lifecycle(&'static str),
    InvalidCapacity,
    Spawn(String),
    NotRunning,
    StaleGeneration,
    QueueFull,
    Startup(String),
    Cancelled,
    Handler(String),
    Panicked,
    Timeout,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Acknowledgement {
    Ready(u64),
    Exited(u64, Result<(), WorkerError>),
}

struct SharedState<C> {
    commands: VecDeque<C>,
    stop: bool,
    ready: bool,
    exit: Option<Result<(), WorkerError>>,
}

struct Mailbox<C> {
    state: Mutex<SharedState<C>>,
    changed: Condvar,
    capacity: usize,
    wait_mode: WaitMode,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<C> Mailbox<C> {
    fn request_stop(&self) {
        let mut state = lock(&self.state);
        state.stop = true;
        self.changed.notify_all();
        #[cfg(all(windows, feature = "rust-native-window"))]
        if let WaitMode::Native(wake) = &self.wait_mode {
            // If signaling fails, the wait's fail-safe still observes stop.
            let _ = wake.signal();
        }
    }

    fn next(&self, periodic: Option<(Duration, fn() -> C)>) -> Result<Option<C>, WorkerError> {
        #[cfg(all(windows, feature = "rust-native-window"))]
        if let WaitMode::Native(wake) = &self.wait_mode {
            loop {
                if lock(&self.state).stop {
                    return Ok(None);
                }
                // Do not hold the mailbox mutex while running Win32 callbacks.
                wake.pump_batch()
                    .map_err(|error| WorkerError::Handler(error.to_string()))?;
                {
                    let mut state = lock(&self.state);
                    if state.stop {
                        return Ok(None);
                    }
                    if let Some(command) = state.commands.pop_front() {
                        return Ok(Some(command));
                    }
                }
                // An auto-reset event preserves a producer's wake even if
                // enqueue occurs between the empty check and entering Wait.
                wake.wait()
                    .map_err(|error| WorkerError::Handler(error.to_string()))?;
            }
        }
        let _ = &self.wait_mode;
        let mut state = lock(&self.state);
        loop {
            if state.stop {
                return Ok(None);
            }
            if let Some(command) = state.commands.pop_front() {
                return Ok(Some(command));
            }
            if let Some((interval, tick)) = periodic {
                let (next, elapsed) = self
                    .changed
                    .wait_timeout(state, interval)
                    .unwrap_or_else(|p| p.into_inner());
                state = next;
                if elapsed.timed_out() && !state.stop && state.commands.is_empty() {
                    drop(state);
                    return Ok(Some(tick()));
                }
            } else {
                state = self.changed.wait(state).unwrap_or_else(|p| p.into_inner());
            }
        }
    }
}

/// A cooperative stop signal independent of the command queue. A handler
/// performing long work must check this token at safe interruption points.
pub struct StopToken<C> {
    mailbox: Arc<Mailbox<C>>,
}

impl<C> StopToken<C> {
    pub fn is_requested(&self) -> bool {
        lock(&self.mailbox.state).stop
    }

    /// Keep a cancellable cross-worker request tied to the original owner.
    #[cfg(all(windows, feature = "rust-native-d2d"))]
    pub(super) fn owned_cancel_check(&self) -> impl Fn() -> bool + Clone + Send + Sync + 'static
    where
        C: Send + 'static,
    {
        let mailbox = Arc::clone(&self.mailbox);
        move || lock(&mailbox.state).stop
    }
}

struct Owned<C> {
    generation: u64,
    mailbox: Arc<Mailbox<C>>,
    join: JoinHandle<()>,
}

/// Dropped owners cannot block on arbitrary worker callbacks. Keep their join
/// handles owned by this process-wide retirement list rather than detaching
/// them. The host can periodically reap them via `reap_retired_workers`; a
/// permanently blocked callback will remain recorded, not falsely joined.
static RETIRED: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Joins only threads which have already finished. Returns the number that
/// remain owned by the retirement list. No dedicated reaper thread is spawned.
pub fn reap_retired_workers() -> usize {
    let mut retired = lock(&RETIRED);
    let mut i = 0;
    while i < retired.len() {
        if retired[i].is_finished() {
            let _ = retired.swap_remove(i).join();
        } else {
            i += 1;
        }
    }
    retired.len()
}

/// An owner must keep this controller until shutdown is acknowledged. Timeouts
/// leave the same generation in Stopping with its handle retained.
pub struct Worker<C> {
    lifecycle: Lifecycle,
    owned: Option<Owned<C>>,
    capacity: usize,
}

impl<C: Send + 'static> Worker<C> {
    pub fn new(capacity: usize) -> Result<Self, WorkerError> {
        if !(1..=MAX_COMMANDS).contains(&capacity) {
            return Err(WorkerError::InvalidCapacity);
        }
        Ok(Self {
            lifecycle: Lifecycle::default(),
            owned: None,
            capacity,
        })
    }

    pub fn phase(&self) -> Phase {
        self.lifecycle.phase()
    }

    /// Starts a thread with worker-owned state. An existing generation is not
    /// duplicated. The returned generation is not a readiness acknowledgement.
    pub fn start<S, I, H>(&mut self, init: I, handler: H) -> Result<u64, WorkerError>
    where
        S: 'static,
        I: FnOnce(&StopToken<C>) -> Result<S, String> + Send + 'static,
        H: FnMut(&mut S, C, &StopToken<C>) -> Result<(), String> + Send + 'static,
    {
        self.start_inner(init, handler, WaitMode::Portable, None)
    }

    /// An owner-controlled idle timer, with no accumulated ticks and command/stop priority.
    pub fn start_periodic<S, I, H>(
        &mut self,
        interval: Duration,
        tick: fn() -> C,
        init: I,
        handler: H,
    ) -> Result<u64, WorkerError>
    where
        S: 'static,
        I: FnOnce(&StopToken<C>) -> Result<S, String> + Send + 'static,
        H: FnMut(&mut S, C, &StopToken<C>) -> Result<(), String> + Send + 'static,
    {
        if interval < Duration::from_millis(10) || interval > Duration::from_secs(60) {
            return Err(WorkerError::Lifecycle("invalid idle interval"));
        }
        self.start_inner(init, handler, WaitMode::Portable, Some((interval, tick)))
    }

    /// Start a dedicated Win32 window/COM owner with an integrated message
    /// queue wait. Never call this for the Tauri host thread.
    #[cfg(all(windows, feature = "rust-native-window"))]
    pub fn start_native<S, I, H>(&mut self, init: I, handler: H) -> Result<u64, WorkerError>
    where
        S: 'static,
        I: FnOnce(&StopToken<C>) -> Result<S, String> + Send + 'static,
        H: FnMut(&mut S, C, &StopToken<C>) -> Result<(), String> + Send + 'static,
    {
        // Keep idempotent starts cheap and avoid allocating an event for a
        // generation that is already running or starting.
        if let Phase::Starting(g) | Phase::Running(g) = self.phase() {
            return Ok(g);
        }
        let wake =
            native_wake::Wake::new().map_err(|error| WorkerError::Startup(error.to_string()))?;
        self.start_inner(init, handler, WaitMode::Native(wake), None)
    }

    fn start_inner<S, I, H>(
        &mut self,
        init: I,
        mut handler: H,
        wait_mode: WaitMode,
        periodic: Option<(Duration, fn() -> C)>,
    ) -> Result<u64, WorkerError>
    where
        S: 'static,
        I: FnOnce(&StopToken<C>) -> Result<S, String> + Send + 'static,
        H: FnMut(&mut S, C, &StopToken<C>) -> Result<(), String> + Send + 'static,
    {
        let generation = match self.lifecycle.start().map_err(WorkerError::Lifecycle)? {
            Action::Spawn(g) => g,
            Action::None => match self.phase() {
                Phase::Starting(g) | Phase::Running(g) => return Ok(g),
                _ => return Err(WorkerError::NotRunning),
            },
            Action::RequestStop(_) => unreachable!(),
        };
        let mailbox = Arc::new(Mailbox {
            state: Mutex::new(SharedState {
                commands: VecDeque::new(),
                stop: false,
                ready: false,
                exit: None,
            }),
            changed: Condvar::new(),
            capacity: self.capacity,
            wait_mode,
        });
        let shared = Arc::clone(&mailbox);
        let join = match thread::Builder::new()
            .name(format!("dock-worker-{generation}"))
            .spawn(move || {
                let token = StopToken {
                    mailbox: Arc::clone(&shared),
                };
                let result = catch_unwind(AssertUnwindSafe(|| {
                    if token.is_requested() {
                        return Err(WorkerError::Cancelled);
                    }
                    let mut worker_state = init(&token).map_err(WorkerError::Startup)?;
                    {
                        let mut state = lock(&shared.state);
                        if state.stop {
                            return Err(WorkerError::Cancelled);
                        }
                        state.ready = true;
                        shared.changed.notify_all();
                    }
                    while let Some(command) = shared.next(periodic)? {
                        handler(&mut worker_state, command, &token)
                            .map_err(WorkerError::Handler)?;
                    }
                    Ok(())
                }))
                .unwrap_or(Err(WorkerError::Panicked));
                // Release queued payloads on the worker, outside the mailbox
                // lock, so their destructors never block the owner or hide exit.
                let pending = {
                    let mut state = lock(&shared.state);
                    state.stop = true;
                    std::mem::take(&mut state.commands)
                };
                let result = if catch_unwind(AssertUnwindSafe(|| drop(pending))).is_ok() {
                    result
                } else {
                    Err(WorkerError::Panicked)
                };
                // No callback or worker-owned state runs after this point.
                let mut state = lock(&shared.state);
                state.exit = Some(result);
                shared.changed.notify_all();
            }) {
            Ok(join) => join,
            Err(error) => {
                self.lifecycle.exited(generation);
                return Err(WorkerError::Spawn(error.to_string()));
            }
        };
        self.owned = Some(Owned {
            generation,
            mailbox,
            join,
        });
        Ok(generation)
    }

    /// A command is accepted only for the current Ready generation, without
    /// waiting for capacity. Accepted commands execute in FIFO order until
    /// stop is requested; pending commands are discarded at shutdown.
    pub fn try_send(&self, generation: u64, command: C) -> Result<(), WorkerError> {
        let worker = self.owned.as_ref().ok_or(WorkerError::NotRunning)?;
        if worker.generation != generation {
            return Err(WorkerError::StaleGeneration);
        }
        if self.phase() != Phase::Running(generation) {
            return Err(WorkerError::NotRunning);
        }
        let mut state = lock(&worker.mailbox.state);
        if state.stop || state.exit.is_some() {
            return Err(WorkerError::NotRunning);
        }
        if state.commands.len() == worker.mailbox.capacity {
            return Err(WorkerError::QueueFull);
        }
        #[cfg(all(windows, feature = "rust-native-window"))]
        if let WaitMode::Native(wake) = &worker.mailbox.wait_mode {
            // Signal under the same lock as insertion. Failure leaves the
            // command unaccepted, and a woken consumer cannot observe a gap.
            wake.signal()
                .map_err(|error| WorkerError::Handler(error.to_string()))?;
        }
        state.commands.push_back(command);
        worker.mailbox.changed.notify_one();
        Ok(())
    }

    /// Polls readiness and actual thread termination. A late Ready cannot
    /// resurrect a Stopping generation; Exit is published only after join.
    pub fn poll(&mut self) -> Vec<Acknowledgement> {
        let mut events = Vec::new();
        if let Some(worker) = self.owned.as_ref() {
            let mut state = lock(&worker.mailbox.state);
            if std::mem::take(&mut state.ready) && self.lifecycle.ready(worker.generation) {
                events.push(Acknowledgement::Ready(worker.generation));
            }
        }
        if self
            .owned
            .as_ref()
            .is_some_and(|worker| worker.join.is_finished())
        {
            let worker = self.owned.take().expect("checked owned handle");
            let joined = worker.join.join();
            let result = lock(&worker.mailbox.state)
                .exit
                .take()
                .unwrap_or(Err(WorkerError::Panicked));
            let result = if joined.is_ok() {
                result
            } else {
                Err(WorkerError::Panicked)
            };
            if self.lifecycle.exited(worker.generation) {
                events.push(Acknowledgement::Exited(worker.generation, result));
            }
        }
        events
    }

    /// Bounded readiness wait. Timeout cancels startup, but retains ownership
    /// until a later exit acknowledgement. It does not imply thread exit.
    pub fn wait_ready(&mut self, generation: u64, timeout: Duration) -> Result<(), WorkerError> {
        let started = Instant::now();
        if self.owned.as_ref().map(|w| w.generation) != Some(generation) {
            return Err(WorkerError::StaleGeneration);
        }
        loop {
            for event in self.poll() {
                if let Acknowledgement::Exited(_, result) = event {
                    return result.and(Err(WorkerError::Cancelled));
                }
            }
            match self.phase() {
                Phase::Running(g) if g == generation => return Ok(()),
                Phase::Starting(g) if g == generation => {}
                _ => return Err(WorkerError::Cancelled),
            }
            if started.elapsed() >= timeout {
                self.request_stop(false);
                return Err(WorkerError::Timeout);
            }
            thread::sleep(Duration::from_millis(1).min(timeout.saturating_sub(started.elapsed())));
        }
    }

    /// Idempotent, non-blocking cancellation; terminal shutdown is irreversible.
    pub fn request_stop(&mut self, terminal: bool) {
        self.lifecycle.stop(terminal);
        if let Some(worker) = &self.owned {
            worker.mailbox.request_stop();
        }
    }

    /// Requests stop and waits at most the specified time for actual exit. The
    /// same generation and owned handle remain available for retry on timeout.
    pub fn shutdown(&mut self, terminal: bool, timeout: Duration) -> Result<(), WorkerError> {
        self.request_stop(terminal);
        let started = Instant::now();
        loop {
            for event in self.poll() {
                if let Acknowledgement::Exited(_, result) = event {
                    return match result {
                        Err(WorkerError::Cancelled) => Ok(()),
                        result => result,
                    };
                }
            }
            if self.owned.is_none() {
                return Ok(());
            }
            if started.elapsed() >= timeout {
                return Err(WorkerError::Timeout);
            }
            thread::sleep(Duration::from_millis(1).min(timeout.saturating_sub(started.elapsed())));
        }
    }
}

impl<C> Drop for Worker<C> {
    fn drop(&mut self) {
        if let Some(worker) = self.owned.take() {
            worker.mailbox.request_stop();
            if worker.join.is_finished() {
                let _ = worker.join.join();
            } else {
                lock(&RETIRED).push(worker.join);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const LONG: Duration = Duration::from_secs(3);
    const SHORT: Duration = Duration::from_millis(10);

    #[test]
    fn idle_timer_is_bounded_and_stops_without_backlog() {
        let mut worker = Worker::<u8>::new(1).unwrap();
        let (send, receive) = mpsc::channel();
        let generation = worker
            .start_periodic(
                Duration::from_millis(20),
                || 0,
                |_| Ok(()),
                move |_, command, _| send.send(command).map_err(|error| error.to_string()),
            )
            .unwrap();
        worker.wait_ready(generation, LONG).unwrap();
        assert_eq!(receive.recv_timeout(LONG).unwrap(), 0);
        worker.try_send(generation, 1).unwrap();
        let start = Instant::now();
        loop {
            let item = receive.recv_timeout(LONG).unwrap();
            if item == 1 {
                break;
            }
            assert!(start.elapsed() < LONG);
        }
        worker.shutdown(true, LONG).unwrap();
        assert!(receive.try_iter().all(|value| value == 0));
        assert!(receive.recv_timeout(SHORT).is_err());
    }
    #[test]
    fn rejects_unbounded_capacity() {
        assert!(matches!(
            Worker::<u8>::new(0),
            Err(WorkerError::InvalidCapacity)
        ));
        assert!(matches!(
            Worker::<u8>::new(usize::MAX),
            Err(WorkerError::InvalidCapacity)
        ));
        assert!(Worker::<u8>::new(MAX_COMMANDS).is_ok());
    }

    fn simple() -> Worker<u8> {
        Worker::new(1).unwrap()
    }

    #[test]
    fn fifo_and_stale_generation() {
        let mut worker = Worker::new(3).unwrap();
        let (send, receive) = mpsc::channel();
        let g = worker
            .start(
                |_| Ok(()),
                move |_, c, _| {
                    send.send(c).unwrap();
                    Ok(())
                },
            )
            .unwrap();
        worker.wait_ready(g, LONG).unwrap();
        for c in 1..=3 {
            worker.try_send(g, c).unwrap();
        }
        assert_eq!(
            (
                receive.recv_timeout(LONG).unwrap(),
                receive.recv_timeout(LONG).unwrap(),
                receive.recv_timeout(LONG).unwrap()
            ),
            (1, 2, 3)
        );
        worker.shutdown(false, LONG).unwrap();
        let g2 = worker.start(|_| Ok(()), |_, _, _| Ok(())).unwrap();
        assert_ne!(g, g2);
        worker.wait_ready(g2, LONG).unwrap();
        assert_eq!(worker.try_send(g, 9), Err(WorkerError::StaleGeneration));
        worker.shutdown(true, LONG).unwrap();
        assert_eq!(worker.phase(), Phase::Terminated);
    }

    #[test]
    fn blocked_start_timeout_cancels_and_prevents_restart() {
        let mut worker = simple();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let g = worker
            .start(
                move |_| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(LONG).unwrap();
                    Ok(())
                },
                |_, _, _| Ok(()),
            )
            .unwrap();
        entered_rx.recv_timeout(LONG).unwrap();
        assert_eq!(worker.wait_ready(g, SHORT), Err(WorkerError::Timeout));
        assert_eq!(worker.phase(), Phase::Stopping(g));
        assert!(worker.owned.as_ref().is_some());
        assert_eq!(worker.try_send(g, 1), Err(WorkerError::NotRunning));
        assert!(matches!(
            worker.start(|_| Ok(()), |_, _, _| Ok(())),
            Err(WorkerError::Lifecycle(_))
        ));
        release_tx.send(()).unwrap();
        assert_eq!(worker.shutdown(false, LONG), Ok(()));
        assert_eq!(worker.phase(), Phase::Idle);
    }

    #[test]
    fn full_queue_does_not_block_terminal_stop() {
        let mut worker = simple();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (handled_tx, handled_rx) = mpsc::channel();
        let g = worker
            .start(
                |_| Ok(()),
                move |_, c, token| {
                    entered_tx.send(c).unwrap();
                    release_rx.recv_timeout(LONG).unwrap();
                    handled_tx.send((c, token.is_requested())).unwrap();
                    Ok(())
                },
            )
            .unwrap();
        worker.wait_ready(g, LONG).unwrap();
        worker.try_send(g, 1).unwrap();
        assert_eq!(entered_rx.recv_timeout(LONG).unwrap(), 1);
        worker.try_send(g, 2).unwrap();
        assert_eq!(worker.try_send(g, 3), Err(WorkerError::QueueFull));
        assert_eq!(worker.shutdown(true, SHORT), Err(WorkerError::Timeout));
        assert_eq!(worker.phase(), Phase::Stopping(g));
        assert!(worker.owned.as_ref().is_some());
        release_tx.send(()).unwrap();
        assert_eq!(handled_rx.recv_timeout(LONG).unwrap(), (1, true));
        worker.shutdown(true, LONG).unwrap();
        assert!(entered_rx.try_recv().is_err());
        assert_eq!(worker.phase(), Phase::Terminated);
        assert!(matches!(
            worker.start(|_| Ok(()), |_, _, _| Ok(())),
            Err(WorkerError::Lifecycle(_))
        ));
    }

    #[test]
    fn errors_and_exit_acknowledgements_are_explicit() {
        let mut worker = simple();
        let g = worker
            .start(|_| Err::<(), _>("init failed".into()), |_, _, _| Ok(()))
            .unwrap();
        assert_eq!(
            worker.wait_ready(g, LONG),
            Err(WorkerError::Startup("init failed".into()))
        );
        assert_eq!(worker.phase(), Phase::Idle);
        let g2 = worker
            .start(|_| Ok(()), |_, _, _| Err("command failed".into()))
            .unwrap();
        worker.wait_ready(g2, LONG).unwrap();
        worker.try_send(g2, 1).unwrap();
        let started = Instant::now();
        loop {
            let events = worker.poll();
            if !events.is_empty() {
                assert_eq!(
                    events,
                    vec![Acknowledgement::Exited(
                        g2,
                        Err(WorkerError::Handler("command failed".into()))
                    )]
                );
                break;
            }
            assert!(started.elapsed() < LONG);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(worker.phase(), Phase::Idle);
    }

    #[test]
    fn late_ready_after_stop_is_ignored() {
        let mut worker = simple();
        let g = worker.start(|_| Ok(()), |_, _, _| Ok(())).unwrap();
        let started = Instant::now();
        while !lock(&worker.owned.as_ref().unwrap().mailbox.state).ready {
            assert!(started.elapsed() < LONG);
            thread::sleep(Duration::from_millis(1));
        }
        worker.request_stop(false);
        assert_eq!(worker.phase(), Phase::Stopping(g));
        assert!(!worker.poll().contains(&Acknowledgement::Ready(g)));
        worker.shutdown(false, LONG).unwrap();
    }

    #[test]
    fn drop_retains_unfinished_handle_for_reaping() {
        let mut worker = simple();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let g = worker
            .start(
                |_| Ok(()),
                move |_, _, _| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(LONG).unwrap();
                    Ok(())
                },
            )
            .unwrap();
        worker.wait_ready(g, LONG).unwrap();
        worker.try_send(g, 1).unwrap();
        entered_rx.recv_timeout(LONG).unwrap();
        let started = Instant::now();
        drop(worker);
        assert!(started.elapsed() < LONG / 2);
        assert_eq!(reap_retired_workers(), 1);
        release_tx.send(()).unwrap();
        let started = Instant::now();
        while reap_retired_workers() != 0 {
            assert!(started.elapsed() < LONG);
            thread::sleep(Duration::from_millis(1));
        }
    }
}
