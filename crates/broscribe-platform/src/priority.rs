//! Scheduling priority (plan M4 §13.4): capture and journal threads high,
//! the live-preview process and `broscribe-worker` at utility/background.

use crate::Result;
#[cfg(any(test, feature = "test-support"))]
pub use crate::fakes::{FakeProcessPriority, PriorityCall};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PriorityClass {
    /// Capture and journal threads: must keep up with the audio clock.
    Capture,
    /// Work the user is waiting for right now.
    Interactive,
    /// Long-running work with visible progress (live preview, final jobs).
    Utility,
    /// Work nobody is waiting for (batch imports, re-embedding).
    Background,
}

pub trait ProcessPriority: Send + Sync {
    /// Sets the calling thread's class.
    fn set_current_thread(&self, class: PriorityClass) -> Result<()>;
    /// Sets the whole process's class (call early, before starting threads,
    /// so new threads inherit it).
    fn set_current_process(&self, class: PriorityClass) -> Result<()>;
}

/// Best-effort thread priority raise for audio capture workers: logs failures
/// via `tracing` without failing capture startup.
pub fn raise_capture_thread(priority: &dyn ProcessPriority, thread: &str) {
    if let Err(error) = priority.set_current_thread(PriorityClass::Capture) {
        tracing::warn!(thread, %error, "capture worker priority unavailable");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    #[test]
    fn raise_capture_thread_requests_capture_class_and_tolerates_failure() {
        let fake = FakeProcessPriority::default();
        raise_capture_thread(&fake, "capture-worker");
        assert_eq!(
            fake.calls(),
            vec![PriorityCall::Thread(PriorityClass::Capture)]
        );

        struct FailingPriority;
        impl ProcessPriority for FailingPriority {
            fn set_current_thread(&self, class: PriorityClass) -> Result<()> {
                assert_eq!(class, PriorityClass::Capture);
                Err(Error::Unsupported("no privilege".into()))
            }

            fn set_current_process(&self, _: PriorityClass) -> Result<()> {
                Ok(())
            }
        }
        raise_capture_thread(&FailingPriority, "capture-worker");
    }
}
