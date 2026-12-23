//! The install admission of the updater's tests.

use std::sync::{Arc, Mutex};

use super::*;
use crate::{codes, fail};

#[derive(Default)]
struct FakeAdmissionState {
    capturing: bool,
    held: Option<u64>,
    last_fence: u64,
}

/// Deterministic install admission for tests, modelling the agent's
/// fence: captures cannot start while an admission is held, and revocation
/// invalidates the lease.
#[derive(Clone, Default)]
pub struct FakeInstallAdmission {
    state: Arc<Mutex<FakeAdmissionState>>,
}

impl FakeInstallAdmission {
    /// Starts a capture as the agent would: refused while an admission is held.
    pub fn start_capture(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.held.is_some() {
            return Err(fail(
                codes::INSTALLING,
                "an update is being installed; recording starts after it",
            ));
        }
        state.capturing = true;
        Ok(())
    }

    /// The capture stopped and was saved.
    pub fn stop_capture(&self) {
        self.state.lock().unwrap().capturing = false;
    }

    /// Ends the held admission as if the agent restarted.
    pub fn revoke(&self) {
        self.state.lock().unwrap().held = None;
    }

    pub fn held(&self) -> Option<u64> {
        self.state.lock().unwrap().held
    }

    /// Acquires exclusive admission; see the module contract.
    pub fn acquire(&self) -> Result<Box<dyn InstallLease>> {
        let mut state = self.state.lock().unwrap();
        if state.capturing {
            return Err(fail(
                codes::RECORDING_ACTIVE,
                "a recording is active; updates install after it is saved",
            ));
        }
        if state.held.is_some() {
            return Err(fail(codes::BUSY, "another install admission is held"));
        }
        state.last_fence += 1;
        state.held = Some(state.last_fence);
        Ok(Box::new(FakeLease {
            state: Arc::clone(&self.state),
            fence: state.last_fence,
        }))
    }
}

struct FakeLease {
    state: Arc<Mutex<FakeAdmissionState>>,
    fence: u64,
}

impl InstallLease for FakeLease {
    fn fence(&self) -> u64 {
        self.fence
    }

    fn confirm(&self) -> Result<()> {
        let state = self.state.lock().unwrap();
        if state.held != Some(self.fence) || state.capturing {
            return Err(fail(
                codes::ADMISSION_LOST,
                "the install admission is no longer held",
            ));
        }
        Ok(())
    }
}

impl Drop for FakeLease {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        if state.held == Some(self.fence) {
            state.held = None;
        }
    }
}
