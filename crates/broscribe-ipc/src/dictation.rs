//! Connection-local dictation events and daemon/worker pipe messages.

use std::path::PathBuf;
use std::time::Duration;

use broscribe_core::dictation::{DictationEntry, DictationId, RewriteReview};
use serde::{Deserialize, Serialize};

pub const WORKER_TIMEOUT: Duration = Duration::from_secs(120);
pub const RECOGNITION_TIMEOUT: Duration = Duration::from_secs(180);
pub const TRANSFORM_STAGE_TIMEOUT: Duration = Duration::from_secs(90);
// One stage each for translation and rewrite, plus provider setup and IPC.
pub const TRANSFORMS_TIMEOUT: Duration =
    Duration::from_secs(2 * TRANSFORM_STAGE_TIMEOUT.as_secs() + 20);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationMode {
    Hold,
    #[default]
    Toggle,
    Ai,
    /// A distinct mode so older agents reject it instead of applying
    /// configured translations or cleanup.
    Literal,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationStart {
    pub mode: DictationMode,
    /// The owner pinned a non-protected editor and can recheck it. This
    /// alone never authorizes a send. Absent on legacy starts (deny).
    pub verify_target: bool,
    pub target_app: Option<String>,
    pub emit_partials: bool,
    pub ai_rewrite: bool,
    pub translate_to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationStarted {
    pub dictation_id: DictationId,
}

/// Private capture evidence. The meter can be flat both before the first
/// callback and while a working microphone is quiet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationInput {
    /// Time since the first valid block containing a non-zero sample.
    pub first_signal_age_ms: Option<u64>,
    /// The pinned input was unavailable, so the system default was opened.
    pub mic_fallback: bool,
    /// The saved input channel was missing on the opened microphone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub channel_fallback: bool,
}

impl DictationInput {
    /// Estimate from the client's trigger, including any chime. Subtract the
    /// agent's wait for the next meter tick without comparing process clocks.
    pub fn first_signal_ms(self, elapsed: Duration) -> Option<u64> {
        self.first_signal_age_ms
            .map(|age| (elapsed.as_millis() as u64).saturating_sub(age))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DictationEvent {
    Level {
        dictation_id: DictationId,
        level: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<DictationInput>,
    },
    Partial {
        dictation_id: DictationId,
        text: String,
    },
    Processing {
        dictation_id: DictationId,
    },
    /// Private challenge. No editor identity or content crosses IPC.
    CheckTarget {
        dictation_id: DictationId,
        attempt: u64,
    },
    Preempted {
        dictation_id: DictationId,
        reason: String,
    },
    Completed {
        dictation_id: DictationId,
        entry: Box<DictationEntry>,
        /// Private to this connection. Every window contributing text had
        /// detected speech. This cannot establish that a given word was said.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        speech_detected: bool,
    },
    /// Only on the connection that requested temporary capture or replay. Recovered
    /// results are for manual use and must never trigger automatic paste.
    TemporaryResult {
        dictation_id: DictationId,
        result: Box<DictationText>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rewrite_review: Option<RewriteReview>,
        incomplete_reason: Option<String>,
    },
    Failed {
        dictation_id: DictationId,
        code: String,
        message: String,
    },
    Cancelled {
        dictation_id: DictationId,
    },
}

impl DictationEvent {
    pub fn to_line(&self) -> serde_json::Result<String> {
        #[derive(Serialize)]
        struct WireDictationEvent<'a> {
            v: u32,
            dictation_event: &'a DictationEvent,
        }
        serde_json::to_string(&WireDictationEvent {
            v: crate::PROTOCOL_VERSION,
            dictation_event: self,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationState {
    Idle,
    Recording,
    Processing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationWorkerState {
    Unloaded,
    Loading,
    Ready,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationMetrics {
    pub started: u64,
    pub completed: u64,
    pub cancelled: u64,
    pub failed: u64,
    pub preempted: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationStatus {
    pub state: DictationState,
    pub dictation_id: Option<DictationId>,
    pub worker: DictationWorkerState,
    pub last_issue: Option<String>,
    pub metrics: DictationMetrics,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationRecentsPage {
    pub entries: Vec<DictationEntry>,
    pub next_before: Option<DictationId>,
}

/// Identifies one audio request and every reply to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerFence {
    pub dictation_id: DictationId,
    pub seq: u64,
}

/// Worker inputs on stdin. WAV paths refer to private, daemon-owned files.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerRequest {
    Warmup,
    TranscribeChunk {
        wav: PathBuf,
        #[serde(flatten)]
        fence: WorkerFence,
    },
    /// Old workers must reject this request instead of ignoring the guard.
    #[serde(rename = "finish_guarded", alias = "finish")]
    Finish {
        #[serde(default)]
        verify_target: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        check_speech: bool,
        #[serde(flatten)]
        fence: WorkerFence,
        wav: PathBuf,
        ai_rewrite: bool,
        translate_to: Option<String>,
        /// A worker paired with an older agent sends only Recognized.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_transform_inputs: bool,
    },
    /// Older workers must not mistake a literal request for a normal finish.
    FinishLiteral {
        #[serde(flatten)]
        fence: WorkerFence,
        wav: PathBuf,
    },
    TargetDecision {
        #[serde(flatten)]
        fence: WorkerFence,
        attempt: u64,
        allowed: bool,
    },
    Cancel,
    Shutdown,
}

impl WorkerRequest {
    pub fn fence(&self) -> Option<&WorkerFence> {
        match self {
            Self::TranscribeChunk { fence, .. }
            | Self::Finish { fence, .. }
            | Self::FinishLiteral { fence, .. } => Some(fence),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerReply {
    Ready,
    WarmupFailed {
        code: String,
    },
    Partial {
        #[serde(flatten)]
        fence: WorkerFence,
        text: String,
    },
    Recognized {
        #[serde(flatten)]
        fence: WorkerFence,
        text: String,
        source_language: Option<String>,
    },
    /// Private input to the next transform. A translated input precedes
    /// rewriting only when the agent requested this progress format.
    TransformInput {
        #[serde(flatten)]
        fence: WorkerFence,
        result: DictationText,
    },
    CheckTarget {
        #[serde(flatten)]
        fence: WorkerFence,
        attempt: u64,
    },
    /// Only a suggestion. The agent holds the exact rewrite input from
    /// TransformInput. Older agents must never treat this as Finished.
    ReviewRewrite {
        #[serde(flatten)]
        fence: WorkerFence,
        review: RewriteReview,
    },
    Finished {
        #[serde(flatten)]
        fence: WorkerFence,
        result: DictationText,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        speech_detected: bool,
    },
    Failed {
        #[serde(flatten)]
        fence: WorkerFence,
        code: String,
    },
}

impl WorkerReply {
    pub fn fence(&self) -> Option<&WorkerFence> {
        match self {
            Self::Partial { fence, .. }
            | Self::Recognized { fence, .. }
            | Self::TransformInput { fence, .. }
            | Self::CheckTarget { fence, .. }
            | Self::ReviewRewrite { fence, .. }
            | Self::Finished { fence, .. }
            | Self::Failed { fence, .. } => Some(fence),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationText {
    /// Model loaded at warmup for literal recognition. Older workers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr_model: Option<String>,
    pub text: String,
    pub original_text: Option<String>,
    pub source_language: Option<String>,
    pub target_language: Option<String>,
    pub ai_rewritten: bool,
}

/// Shared framing bound for the dedicated worker pipe.
pub use broscribe_core::dictation::MAX_CAPTURE_SECONDS;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Call, Event, Request, ServerMessage};

    #[test]
    fn ordinary_finish_keeps_the_legacy_request() {
        let request = Request::new(Call::DictationFinish {
            dictation_id: DictationId::generate(),
            check_speech: false,
        });
        let line = request.to_line().unwrap();
        assert!(!line.contains("check_speech"));
        assert_eq!(Request::parse(&line).unwrap(), request);
    }

    #[test]
    fn dictation_start_and_history_cursor_round_trip() {
        let id = DictationId::generate();
        for call in [
            Call::DictationStartTemporary(DictationStart::default()),
            Call::DictationStartGuarded {
                params: DictationStart {
                    verify_target: true,
                    ..Default::default()
                },
                temporary: true,
            },
            Call::DictationTargetDecision {
                dictation_id: id.clone(),
                attempt: 1,
                allowed: false,
            },
            Call::DictationStart(DictationStart {
                mode: DictationMode::Literal,
                ..Default::default()
            }),
            Call::DictationStart(DictationStart {
                mode: DictationMode::Hold,
                verify_target: true,
                target_app: Some("org.example.editor".into()),
                emit_partials: true,
                ai_rewrite: false,
                translate_to: Some("fr".into()),
            }),
            Call::DictationRecentsList {
                before: Some(id.clone()),
            },
            Call::DictationFinish {
                dictation_id: id,
                check_speech: true,
            },
        ] {
            let request = Request::new(call);
            assert_eq!(
                Request::parse(&request.to_line().unwrap()).unwrap(),
                request
            );
        }
    }

    #[test]
    fn dictation_text_has_a_separate_frame_from_global_events() {
        let event = DictationEvent::Partial {
            dictation_id: DictationId::generate(),
            text: "A private preview.".into(),
        };
        let line = event.to_line().unwrap();
        assert!(serde_json::from_str::<Event>(&line).is_err());
        assert_eq!(
            ServerMessage::parse(&line).unwrap(),
            ServerMessage::Dictation(event)
        );
    }
}
