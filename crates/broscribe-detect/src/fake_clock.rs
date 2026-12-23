//! The clock of the detector's tests.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::Clock;

/// A clock that only moves when told to. [`advance`](Self::advance) moves
/// both readings together; [`shift_wall`](Self::shift_wall) adjusts only the
/// wall clock, as a user or NTP changing the system time does.
pub struct FakeClock {
    now: Mutex<(Instant, SystemTime)>,
}

impl FakeClock {
    pub fn new() -> Self {
        Self {
            now: Mutex::new((Instant::now(), SystemTime::now())),
        }
    }

    pub fn advance(&self, by: Duration) {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.0 += by;
        now.1 += by;
    }

    /// Moves the wall clock alone, forward or (`forward = false`) back.
    pub fn shift_wall(&self, by: Duration, forward: bool) {
        let mut now = self.now.lock().unwrap_or_else(|e| e.into_inner());
        now.1 = if forward { now.1 + by } else { now.1 - by };
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.now.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    fn wall(&self) -> SystemTime {
        self.now.lock().unwrap_or_else(|e| e.into_inner()).1
    }
}
