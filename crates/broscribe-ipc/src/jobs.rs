//! Queue jobs the daemon creates for recordings, and the progress lines
//! `broscribe-worker run-one` prints (the format of `queue work
//! --json-progress`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::capture::ChunkCutoff;

/// The IDs of the voice jobs a worker runs after the one in its arguments,
/// separated by spaces. A variable, because an older worker (during a
/// rollback) would refuse further arguments; it ignores this and leaves them.
pub const BATCH_JOBS_ENV: &str = "BROSCRIBE_BATCH_JOBS";

/// Confirmed partial-rescue payload carried by a final recording job when the
/// user explicitly chose to save remaining audio without one or more missing
/// created open chunks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartialRescueInput {
    pub preview_token: String,
    pub missing_chunks: Vec<broscribe_core::schema::MissingAudioGap>,
}

/// Input of [`broscribe_core::queue::RECORD_FINAL_KIND`] and
/// [`broscribe_core::queue::RECORD_PROVISIONAL_KIND`] jobs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordJobInput {
    pub session_id: String,
    pub journal_dir: PathBuf,
    /// Provisional jobs only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutoff: Option<ChunkCutoff>,
    /// Confirmed partial rescue (final jobs only): saves remaining audio
    /// without mutating or deleting original journal files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_rescue: Option<PartialRescueInput>,
}

impl RecordJobInput {
    /// `<session>@<mic chunk>.<system chunk>`: one provisional job per cutoff.
    pub fn provisional_key(session_id: &str, cutoff: &ChunkCutoff) -> String {
        let parts: Vec<String> = cutoff
            .chunks
            .iter()
            .map(|(track, i)| format!("{track}{i}"))
            .collect();
        format!("{session_id}@{}", parts.join("."))
    }
}

/// Display reason why a post-completion retention pass stopped early.
/// Omits raw failure diagnostics so progress streams never leak paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionStop {
    TargetChanged,
    PolicyChanged,
    PendingWriteFailed,
    ProgressWriteFailed,
    Failed { code: String },
}

impl From<&broscribe_core::retention::StopReason> for RetentionStop {
    fn from(reason: &broscribe_core::retention::StopReason) -> Self {
        use broscribe_core::retention::StopReason;
        match reason {
            StopReason::TargetChanged => Self::TargetChanged,
            StopReason::PolicyChanged => Self::PolicyChanged,
            StopReason::PendingWriteFailed => Self::PendingWriteFailed,
            StopReason::ProgressWriteFailed => Self::ProgressWriteFailed,
            StopReason::Failed { code, .. } => Self::Failed { code: code.clone() },
        }
    }
}

/// A newer or unrecognized retention stop reason must not invalidate the
/// surrounding worker line, progress event, or daemon state snapshot.
pub fn deserialize_retention_stop<'de, D>(
    deserializer: D,
) -> Result<Option<RetentionStop>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?
        .and_then(|value| serde_json::from_value(value).ok()))
}

/// One progress line of a worker:
/// `{"event","job_id","kind","fraction","message"}`, `event` one of
/// `job_started`, `progress`, `job_done`, `job_failed`, `idle`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerLine {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_attempt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_retention_stop"
    )]
    pub retention_stop: Option<RetentionStop>,
}

impl WorkerLine {
    /// One stdout line of a worker; `None` for anything that is not a
    /// worker line (the worker's other output is never progress).
    pub fn parse(line: &str) -> Option<Self> {
        serde_json::from_str(line.trim_end()).ok()
    }

    /// The [`crate::protocol::JobProgress::phase`] this line reports; `None` for `idle` and
    /// unknown events.
    pub fn phase(&self) -> Option<&'static str> {
        Some(match self.event.as_str() {
            "job_started" => "started",
            "progress" => "progress",
            "job_done" => "done",
            "job_failed" => "failed",
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::live::Track;

    #[test]
    fn provisional_keys_differ_per_cutoff() {
        let cut = |m, s| ChunkCutoff {
            chunks: BTreeMap::from([(Track::Mic, m), (Track::System, s)]),
            recording_s: 0.0,
        };
        assert_eq!(
            RecordJobInput::provisional_key("s-1", &cut(3, 4)),
            "s-1@mic3.system4"
        );
        assert_ne!(
            RecordJobInput::provisional_key("s-1", &cut(3, 4)),
            RecordJobInput::provisional_key("s-1", &cut(3, 5))
        );
    }

    #[test]
    fn worker_line_tolerates_unknown_and_strips_failed_diagnostic() {
        let cases = [
            (
                r#"{"event":"progress","job_id":"j-1","kind":"import","message":"Working"}"#,
                false,
            ),
            (
                r#"{"event":"progress","job_id":"j-1","kind":"import","message":"Working","retention_stop":null}"#,
                false,
            ),
            (
                r#"{"event":"progress","job_id":"j-1","kind":"import","message":"Working","retention_stop":"policy_changed"}"#,
                true,
            ),
            (
                r#"{"event":"progress","job_id":"j-1","kind":"import","message":"Working","retention_stop":{"failed":{"code":"io","message":"read /synthetic/private failed"}}}"#,
                true,
            ),
            (
                r#"{"event":"progress","job_id":"j-1","kind":"import","message":"Working","retention_stop":"future_reason"}"#,
                false,
            ),
            (
                r#"{"event":"progress","job_id":"j-1","kind":"import","message":"Working","retention_stop":{"future_variant":{"detail":1}}}"#,
                false,
            ),
        ];
        for (raw, expect_some) in cases {
            let line =
                WorkerLine::parse(raw).unwrap_or_else(|| panic!("worker line dropped for {raw}"));
            assert_eq!(line.message.as_deref(), Some("Working"), "{raw}");
            assert_eq!(line.retention_stop.is_some(), expect_some, "{raw}");
            let encoded = serde_json::to_string(&line).unwrap();
            assert!(
                !encoded.contains("/synthetic/private"),
                "raw diagnostic leaked in WorkerLine: {encoded}"
            );
        }
    }
}
