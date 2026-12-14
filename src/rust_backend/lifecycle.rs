// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure lifecycle state machine. A future Win32 worker must acknowledge actual
//! start/exit with its generation; timeout never proves that a worker exited.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Starting(u64),
    Running(u64),
    Stopping(u64),
    Terminated,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Spawn(u64),
    RequestStop(u64),
}

#[derive(Debug)]
pub struct Lifecycle {
    phase: Phase,
    next_generation: u64,
    terminal: bool,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            next_generation: 0,
            terminal: false,
        }
    }
}

impl Lifecycle {
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn start(&mut self) -> Result<Action, &'static str> {
        if self.terminal {
            return Err("Dock is shutting down");
        }
        match self.phase {
            Phase::Idle => {
                self.next_generation = self
                    .next_generation
                    .checked_add(1)
                    .ok_or("generation exhausted")?;
                self.phase = Phase::Starting(self.next_generation);
                Ok(Action::Spawn(self.next_generation))
            }
            Phase::Starting(_) | Phase::Running(_) => Ok(Action::None),
            Phase::Stopping(_) => Err("previous worker has not exited"),
            Phase::Terminated => Err("Dock terminated"),
        }
    }
    /// Ignore stale readiness and never resurrect a stopping worker.
    pub fn ready(&mut self, generation: u64) -> bool {
        if self.phase != Phase::Starting(generation) {
            return false;
        }
        self.phase = Phase::Running(generation);
        true
    }
    pub fn stop(&mut self, terminal: bool) -> Action {
        self.terminal |= terminal;
        match self.phase {
            Phase::Starting(g) | Phase::Running(g) => {
                self.phase = Phase::Stopping(g);
                Action::RequestStop(g)
            }
            Phase::Stopping(_) | Phase::Terminated => Action::None,
            Phase::Idle => {
                if self.terminal {
                    self.phase = Phase::Terminated;
                }
                Action::None
            }
        }
    }
    /// Only call after confirmed worker exit (or failed spawn with no worker).
    /// A timeout must leave the generation in Stopping.
    pub fn exited(&mut self, generation: u64) -> bool {
        match self.phase {
            Phase::Starting(g) | Phase::Running(g) | Phase::Stopping(g) if g == generation => {
                self.phase = if self.terminal {
                    Phase::Terminated
                } else {
                    Phase::Idle
                };
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn start_is_idempotent_and_normal_close_restarts() {
        let mut l = Lifecycle::default();
        assert_eq!(l.start(), Ok(Action::Spawn(1)));
        assert_eq!(l.start(), Ok(Action::None));
        assert!(l.ready(1));
        assert_eq!(l.stop(false), Action::RequestStop(1));
        assert!(l.exited(1));
        assert_eq!(l.start(), Ok(Action::Spawn(2)));
    }
    #[test]
    fn stop_during_startup_rejects_late_ready_and_restart() {
        let mut l = Lifecycle::default();
        l.start().unwrap();
        assert_eq!(l.stop(false), Action::RequestStop(1));
        assert!(!l.ready(1));
        assert!(l.start().is_err());
        assert_eq!(l.phase(), Phase::Stopping(1));
        assert!(l.exited(1));
    }
    #[test]
    fn stale_exit_does_not_clear_new_generation() {
        let mut l = Lifecycle::default();
        l.start().unwrap();
        assert!(l.exited(1));
        l.start().unwrap();
        assert!(!l.exited(1));
        assert!(!l.ready(1));
        assert!(l.ready(2));
        assert_eq!(l.phase(), Phase::Running(2));
    }
    #[test]
    fn terminal_stop_is_irreversible_even_after_timeout() {
        let mut l = Lifecycle::default();
        l.start().unwrap();
        l.stop(false);
        l.stop(true);
        assert!(l.start().is_err());
        assert_eq!(l.phase(), Phase::Stopping(1));
        assert!(l.exited(1));
        assert_eq!(l.phase(), Phase::Terminated);
        assert!(l.start().is_err());
    }
    #[test]
    fn idle_terminal_stop_does_not_spawn() {
        let mut l = Lifecycle::default();
        assert_eq!(l.stop(true), Action::None);
        assert_eq!(l.phase(), Phase::Terminated);
        assert!(l.start().is_err());
    }
}
