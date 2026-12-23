//! How much of a job's speech recognition is done. Recognition is the
//! measured part of a job: naming speakers, encoding and publication follow
//! without a number.

use std::cell::RefCell;
use std::path::Path;

use broscribe_core::queue::LeaseHandle;

use crate::{Env, ProgressSink};

/// Recognition ends here; only a published job is complete.
const RECOGNITION_PERCENT: f64 = 90.0;

/// One track's part in a job's speech recognition.
#[derive(Clone, Copy, Default)]
pub struct Recognition<'a> {
    sink: Option<&'a dyn ProgressSink>,
    start: f64,
    len: f64,
}

impl<'a> Recognition<'a> {
    /// The whole job, reported to `env`'s transport.
    pub fn of(env: &Env<'a>) -> Self {
        Self {
            sink: env.progress,
            start: 0.0,
            len: 1.0,
        }
    }

    /// Part `index` of `count` equal parts.
    pub(crate) fn part(self, index: usize, count: usize) -> Self {
        let len = self.len / count as f64;
        Self {
            start: self.start + len * index as f64,
            len,
            ..self
        }
    }

    pub(crate) fn report(self, share: f64) {
        if let Some(sink) = self.sink {
            sink.recognized(self.start + self.len * share);
        }
    }
}

/// Gives `tell` one job's recognition as a fraction in whole percents: each
/// once, and never a lower one (a second pass over the audio starts again).
pub(crate) struct JobProgress<'a, F> {
    notices: Option<&'a dyn ProgressSink>,
    last: RefCell<(u8, F)>,
}

impl<'a, F: FnMut(f64)> JobProgress<'a, F> {
    pub(crate) fn new(env: &Env<'a>, tell: F) -> Self {
        Self {
            notices: env.progress,
            last: RefCell::new((0, tell)),
        }
    }

    /// `env` with its recognition reported here.
    pub(crate) fn env<'b>(&'b self, env: &Env<'b>) -> Env<'b> {
        Env {
            progress: Some(self),
            ..*env
        }
    }
}

impl<F: FnMut(f64)> ProgressSink for JobProgress<'_, F> {
    fn say(&self, line: std::fmt::Arguments<'_>) {
        if let Some(notices) = self.notices {
            notices.say(line);
        }
    }

    fn kept_audio(&self, path: &Path, reason: &str) {
        if let Some(notices) = self.notices {
            notices.kept_audio(path, reason);
        }
    }

    fn recognized(&self, share: f64) {
        let percent = (share.clamp(0.0, 1.0) * RECOGNITION_PERCENT) as u8;
        let (last, tell) = &mut *self.last.borrow_mut();
        if percent > *last {
            *last = percent;
            tell(f64::from(percent) / 100.0);
        }
    }
}

/// For a run without a worker: its own `lease` stores the progress where
/// Activity, the CLI and MCP read it.
pub(crate) fn stored<'a>(
    env: &Env<'a>,
    lease: &'a LeaseHandle,
) -> JobProgress<'a, impl FnMut(f64) + 'a> {
    let probe = env.probe;
    JobProgress::new(env, move |fraction| {
        if let Err(e) = lease.report_progress(probe, fraction) {
            tracing::debug!(code = e.code(), "could not store live job progress");
        }
    })
}
