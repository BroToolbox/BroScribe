//! Speech recognition is the measured part of a job: naming speakers,
//! encoding and publication follow without a number.

use std::cell::Cell;
use std::path::Path;

use broscribe_core::queue::LeaseHandle;

use crate::{Env, ProgressSink};

/// Recognition ends here; only a published job is complete.
const RECOGNITION_PERCENT: usize = 90;

/// A step in recognising the speech of a job.
#[derive(Clone, Copy, Debug)]
pub enum Recognition {
    /// A pass over this many tracks starts.
    Tracks(usize),
    /// This many samples of speech were found on the next track.
    Speech(usize),
    /// This many more samples were recognised.
    Done(usize),
}

/// Measures the run that holds `lease` against all the speech of its job.
/// There is no number until the last track is measured. The lease keeps the
/// highest one, also over a second pass, for its next heartbeat.
pub(crate) struct JobProgress<'a> {
    outer: Option<&'a dyn ProgressSink>,
    lease: &'a LeaseHandle,
    unmeasured: Cell<usize>,
    speech: Cell<usize>,
    done: Cell<usize>,
}

impl<'a> JobProgress<'a> {
    pub(crate) fn new(env: &Env<'a>, lease: &'a LeaseHandle) -> Self {
        Self {
            outer: env.progress,
            lease,
            unmeasured: Cell::new(1),
            speech: Cell::new(0),
            done: Cell::new(0),
        }
    }

    /// `env` with its recognition measured here.
    pub(crate) fn env<'b>(&'b self, env: &Env<'b>) -> Env<'b> {
        Env {
            progress: Some(self),
            ..*env
        }
    }
}

impl ProgressSink for JobProgress<'_> {
    fn say(&self, line: std::fmt::Arguments<'_>) {
        if let Some(outer) = self.outer {
            outer.say(line);
        }
    }

    fn kept_audio(&self, path: &Path, reason: &str) {
        if let Some(outer) = self.outer {
            outer.kept_audio(path, reason);
        }
    }

    fn recognition(&self, step: Recognition) {
        match step {
            Recognition::Tracks(count) => {
                self.unmeasured.set(count);
                self.speech.set(0);
                self.done.set(0);
            }
            Recognition::Speech(samples) => {
                self.unmeasured.set(self.unmeasured.get().saturating_sub(1));
                self.speech.set(self.speech.get() + samples);
            }
            Recognition::Done(samples) => self.done.set(self.done.get() + samples),
        }
        if self.unmeasured.get() == 0
            && let Some(percent) =
                (self.done.get() * RECOGNITION_PERCENT).checked_div(self.speech.get())
            && self.lease.advance(percent as u8)
            && let Some(outer) = self.outer
        {
            outer.percent(percent as u8);
        }
    }
}
