// SPDX-License-Identifier: GPL-3.0-or-later
//! Host instance lifecycle for explicitly selected, experimental Rust backend.
//! Calls may wait for bounded worker acknowledgement and belong off the UI thread.
use super::{
    refresh::{RefreshConfig, RefreshCoordinator, RefreshReceipt, ValidatedSelection},
    worker::WorkerError,
};
use std::{
    thread,
    time::{Duration, Instant},
};

const ACK: Duration = Duration::from_secs(3);
const FRAME_ACK: Duration = Duration::from_secs(8);
const TICK: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(5);

pub struct HostController {
    coordinator: RefreshCoordinator,
    generation: Option<u64>,
    last: Option<RefreshReceipt>,
    terminal: bool,
    fault: Option<String>,
    actions_enabled: bool,
}
impl HostController {
    /// Backward-compatible inert diagnostic controller.
    pub fn new() -> Result<Self, WorkerError> {
        Self::new_impl(false)
    }

    /// Explicit Rust-host opt-in; the Tauri experimental factory uses this.
    /// No IPC launch command is exposed.
    pub fn new_with_actions() -> Result<Self, WorkerError> {
        Self::new_impl(true)
    }

    fn new_impl(actions_enabled: bool) -> Result<Self, WorkerError> {
        Ok(Self {
            coordinator: RefreshCoordinator::new()?,
            generation: None,
            last: None,
            terminal: false,
            fault: None,
            actions_enabled,
        })
    }
    fn generation(&mut self) -> Result<u64, String> {
        if self.terminal {
            return Err("Experimental Dock is shutting down".into());
        }
        if let Some(g) = self.generation {
            return Ok(g);
        }
        let g = if self.actions_enabled {
            self.coordinator.start_host_actions(TICK)
        } else {
            self.coordinator.start_automatic(TICK)
        }
        .map_err(|e| format!("{e:?}"))?;
        self.generation = Some(g);
        self.coordinator
            .wait_ready(g, ACK)
            .map_err(|e| format!("{e:?}"))?;
        Ok(g)
    }
    /// Configure and await the actual frame. No application launched, no fallback.
    pub fn apply(&mut self, config: RefreshConfig) -> Result<(), String> {
        let result = self.apply_inner(config);
        if result.is_err() {
            let _ = self.close(false);
        }
        result
    }
    fn apply_inner(&mut self, config: RefreshConfig) -> Result<(), String> {
        let g = self.generation()?;
        let deadline = Instant::now() + FRAME_ACK;
        let mut pending = loop {
            match self.coordinator.submit(g, config.clone()) {
                Ok(pending) => break pending,
                Err(WorkerError::QueueFull) if Instant::now() < deadline => thread::sleep(POLL),
                Err(e) => return Err(format!("{e:?}")),
            }
        };
        loop {
            if let Some(result) = pending.try_result() {
                let receipt = result.map_err(|e| format!("{e:?}"))?;
                if !receipt.state.surface_ready || receipt.state.visible != config.visible {
                    return Err(
                        "Experimental Dock did not acknowledge the requested visibility".into(),
                    );
                }
                self.last = Some(receipt);
                self.fault = None;
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("Experimental Dock frame acknowledgement timed out".into());
            }
            thread::sleep(POLL);
        }
    }
    fn update(&mut self) -> Result<(), String> {
        if let Some(g) = self.generation {
            if let Some(result) = self
                .coordinator
                .take_latest(g)
                .map_err(|e| format!("{e:?}"))?
            {
                match result {
                    Ok(receipt) => {
                        self.last = Some(receipt);
                        self.fault = None;
                    }
                    Err(error) => {
                        self.fault = Some(format!("{error:?}"));
                        self.last = None;
                    }
                }
            }
        }
        if let Some(error) = &self.fault {
            return Err(error.clone());
        }
        Ok(())
    }
    /// Last acknowledged owner-window status, at most one timer tick behind idle.
    /// On a failed request return an error rather than claiming the window hid.
    pub fn visible(&mut self) -> Result<bool, String> {
        if self.terminal {
            return Err("Experimental Dock is shutting down".into());
        }
        self.update()?;
        Ok(self.last.as_ref().is_some_and(|r| r.state.visible))
    }
    /// Rust-only diagnostic selection path. Automatic native actions consume
    /// their intents on the owner; no new IPC command is installed.
    pub fn take_selection(&mut self) -> Result<Option<ValidatedSelection>, String> {
        self.update()?;
        let Some(g) = self.generation else {
            return Ok(None);
        };
        let Some(intent) = self.last.as_mut().and_then(|r| r.click.take()) else {
            return Ok(None);
        };
        let mut pending = self
            .coordinator
            .validate_selection(g, intent)
            .map_err(|e| format!("{e:?}"))?;
        let deadline = Instant::now() + ACK;
        loop {
            if let Some(result) = pending.try_result() {
                return result.map_err(|e| format!("{e:?}"));
            }
            if Instant::now() >= deadline {
                return Err("Experimental Dock selection acknowledgement timed out".into());
            }
            thread::sleep(POLL);
        }
    }
    /// Hide closes the experimental owner; no invisible polling while idle.
    /// A timeout retains the previous generation and never starts a duplicate.
    pub fn close(&mut self, terminal: bool) -> Result<(), String> {
        self.terminal |= terminal;
        let mut hide_error = None;
        if !self.terminal && self.actions_enabled {
            if let Some(g) = self.generation {
                let deadline = Instant::now() + ACK;
                let pending = loop {
                    match self.coordinator.hide_host(g) {
                        Ok(pending) => break Some(pending),
                        Err(WorkerError::QueueFull) if Instant::now() < deadline => {
                            thread::sleep(POLL)
                        }
                        Err(error) => {
                            hide_error = Some(format!("{error:?}"));
                            break None;
                        }
                    }
                };
                if let Some(mut pending) = pending {
                    loop {
                        if let Some(result) = pending.try_result() {
                            if let Err(error) = result {
                                hide_error = Some(format!("{error:?}"));
                            }
                            break;
                        }
                        if Instant::now() >= deadline {
                            hide_error = Some("Dock fade acknowledgement timed out".into());
                            break;
                        }
                        thread::sleep(POLL);
                    }
                }
            }
        }
        if let Err(error) = self.coordinator.shutdown(self.terminal, ACK) {
            let error = format!("{error:?}");
            self.fault = Some(error.clone());
            return Err(error);
        }
        self.generation = None;
        self.last = None;
        self.fault = None;
        hide_error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_backend::paint::{Appearance, Backdrop};
    use std::{fs, path::PathBuf};
    #[test]
    fn host_controller_acknowledges_actual_hidden_frame_and_terminal_close() {
        let folder = std::env::temp_dir().join(format!("dock-host-fixture-{}", std::process::id()));
        fs::create_dir(&folder).expect("isolated fixture");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(folder.clone());
        fs::write(folder.join("one.txt"), []).unwrap();
        let config = RefreshConfig {
            folder,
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
            animations: true,
            center_cursor: false,
            request_focus: false,
            preview: false,
        };
        assert!(!HostController::new().unwrap().actions_enabled);
        let mut host = HostController::new_with_actions().unwrap();
        assert!(host.actions_enabled);
        assert!(!host.visible().unwrap());
        host.close(false).unwrap();
        assert!(host.generation.is_none());
        host.apply(config.clone()).unwrap();
        assert!(host.last.as_ref().unwrap().state.surface_ready);
        assert!(!host.visible().unwrap());
        assert!(host.take_selection().unwrap().is_none());
        let first = host.generation.unwrap();
        host.close(false).unwrap();
        host.apply(config.clone()).unwrap();
        assert_ne!(host.generation, Some(first));
        host.close(true).unwrap();
        assert!(host.apply(config).is_err());
    }
}
