//! Best-effort meeting-app readers. Rules are unverified structural hypotheses;
//! no rule's presence implies live-call verification. AX access stays in platform
//! crates; the app owns observations on GPUI's loop. Event times are recording
//! timeline seconds supplied by the capture owner; the only wall-clock value is
//! a call observation's snapshot start, which the daemon checks for age only.

pub mod activity;
pub mod alignment;
pub mod captions;
pub mod dump;
pub mod host;
pub mod probe;
pub mod rules;
pub mod selector;

use serde::{Deserialize, Serialize};

pub use activity::{
    ActivityAligner, ActivityAlignment, ActivityNaming, ActivitySource, IntervalBuilder,
    SampleParticipant, SpeakerTurn,
};
pub use captions::{CaptionTracker, folded_name, normalize_name};
pub use host::{
    HEARTBEAT_S, MAX_BACKOFF_S, MIN_INTERVAL_S, Polled, ReaderHost, ReaderSession, SessionPolicy,
    SnapshotJob, WallClock,
};
pub use rules::{
    CallContext, CallReading, CallRule, Extracted, ReaderRule, RuleEngine, builtin_rules,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RosterMember {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_self: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RosterEvent {
    pub observed_s: f64,
    pub members: Vec<RosterMember>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptionEvent {
    pub caption_id: String,
    pub revision: u64,
    pub speaker_name: String,
    pub is_self: bool,
    pub text: String,
    /// When AX was observed, mapped through the session's pause-aware timeline.
    pub observed_s: f64,
    /// Estimated speech interval, distinct from observation time.
    pub start_s: f64,
    pub end_s: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveSpeakerEvent {
    pub observed_s: f64,
    pub speaker_name: String,
}

/// Kind of participant activity interval observed in a meeting app's UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySignal {
    /// Explicit speaking indicator (animated badge, mic wave, "Talking:" banner).
    Speaking,
    /// Active-speaker tile highlight or dominant stage focus.
    Active,
    /// Participant tile or roster entry visible on screen.
    Present,
}

/// One hysteresis-smoothed UI interval on the recording timeline. Open
/// intervals may be emitted repeatedly with growing `end_s`; consumers
/// deduplicate by `(signal, participant_key, start_s)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakerActivityEvent {
    pub participant_key: String,
    pub display_name: String,
    pub is_self: bool,
    pub signal: ActivitySignal,
    pub start_s: f64,
    pub end_s: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ReaderEvent {
    Roster(RosterEvent),
    Caption(CaptionEvent),
    ActiveSpeaker(ActiveSpeakerEvent),
    SpeakerActivity(SpeakerActivityEvent),
}

/// What one snapshot showed about the call (design §9, plan H).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallState {
    /// A recognised in-call control surface (e.g. the leave/hang-up control).
    Active,
    /// After this reader incarnation saw that very call `Active`, in a
    /// complete snapshot with nothing in call: a recognised post-call
    /// surface of the same document and call code, or (rules opting in)
    /// every top-level window that showed the call verified destroyed.
    Ended,
    /// Nothing recognised, or the snapshot could not be trusted: never an end.
    Unknown,
}

/// The call evidence of one snapshot. `sequence` and
/// `snapshot_started_at_ms` (host wall clock, milliseconds since the Unix
/// epoch) are taken before the snapshot starts; `complete` is true only for
/// a successful, untruncated snapshot read with call selectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallObservation {
    pub sequence: u64,
    pub snapshot_started_at_ms: u64,
    pub state: CallState,
    pub complete: bool,
}

/// IPC-ready payload; the daemon must reject a stale session id or reader
/// generation, persist only during recording, and remove the journal when the
/// recording is discarded. Every completed snapshot sends one, even when its
/// events were all deduplicated away (`events` empty): the call observation
/// is the heartbeat.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReaderBatch {
    pub session_id: String,
    pub app: String,
    pub pid: u32,
    /// The daemon-issued generation of this reader incarnation (StartReader).
    pub reader_generation: u64,
    pub call_observation: CallObservation,
    pub events: Vec<ReaderEvent>,
    /// Diagnostics of the reader that took this snapshot. Never call
    /// evidence: only `call_observation` is.
    #[serde(default, skip_serializing_if = "ReaderHealth::is_default")]
    pub health: ReaderHealth,
}

/// Why a reader's latest observation is incomplete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncompleteReason {
    /// The snapshot reached its node cap.
    NodeCap,
    /// The snapshot reached its depth cap.
    DepthCap,
    /// The snapshot ran out of time.
    TimeBudget,
    /// An element, its children or an attribute could not be read.
    ReadFailed,
    /// A text attribute was longer than the platform reader keeps.
    Clipped,
    /// The app did not answer this time; the reader retries with backoff.
    Transient,
    /// The snapshot failed and the reader stopped.
    Failed,
    /// The incarnation's bounded window/document identity registry is
    /// full: windows and documents it has not seen yet stay unidentified,
    /// so they can never bind or end a call.
    IdentityCap,
    /// The rule has no call selectors: it never reports call state.
    NoCallRule,
}

/// What a reader did about `AXManualAccessibility` for its app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualAccessibility {
    /// The rule does not use it.
    #[default]
    NotApplicable,
    /// The app already had it on; BroScribe leaves it as it is.
    AlreadyOn,
    /// BroScribe turned it on and turns it off when the last reader stops.
    EnabledByBroscribe,
    /// The app does not offer it.
    Unsupported,
    /// Reading or setting it failed; the reader runs without it.
    Failed,
}

impl ManualAccessibility {
    fn is_default(&self) -> bool {
        *self == Self::NotApplicable
    }
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Why a reader host could not start the reader incarnation the daemon
/// announced (NA35). Content-free: the stage that failed, never an error
/// message, and never inferred from one. Diagnostics only, never call
/// evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderStartRefusal {
    /// The platform reported this host's accessibility access as not
    /// trusted (`AppUiReader::is_trusted`).
    Untrusted,
    /// This host has no reader rule for the app.
    NoRule,
    /// The start could not be prepared before asking for an incarnation:
    /// the built-in rule set could not be loaded.
    Prepare,
    /// `reader.attach` issued no incarnation as far as the host knows: it
    /// was not sent, the daemon answered another error than a stale one,
    /// or its outcome stayed unknown. Reported for the generation the host
    /// was told, never a guessed issued one.
    Attach,
    /// The issued incarnation could not begin observing the app: the reader
    /// host refused to start it for another reason than permission or rule.
    Observe,
}

/// Reader diagnostics for status displays (RT23), never call evidence.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReaderHealth {
    /// Why the latest observation is incomplete; `None` when it is whole.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<IncompleteReason>,
    /// Failed snapshots in a row, the latest included.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub consecutive_failures: u32,
    /// Recording timeline second before which no snapshot is retried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<f64>,
    #[serde(skip_serializing_if = "ManualAccessibility::is_default")]
    pub manual_accessibility: ManualAccessibility,
    /// What the reader did about `AXEnhancedUserInterface` for its app.
    #[serde(skip_serializing_if = "ManualAccessibility::is_default")]
    pub enhanced_user_interface: ManualAccessibility,
    /// Web documents read in the latest snapshot.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub scoped_documents: u32,
    /// Web documents of other origins whose contents were not read.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub skipped_documents: u32,
    /// True when remote participants have been seen on the roster for several
    /// minutes without any speaking/active cue (possible UI selector drift).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub silent_selector_warning: bool,
    /// True when the non-prompting visual/OCR tile fallback ran on this reader.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub visual_fallback_active: bool,
}

impl ReaderHealth {
    /// True when every diagnostic field is at its healthy default.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_health_default_serializes_as_empty_object_and_round_trips() {
        let default = ReaderHealth::default();
        let json = serde_json::to_string(&default).unwrap();
        assert_eq!(json, "{}", "default ReaderHealth should be 2 bytes");
        assert_eq!(
            serde_json::from_str::<ReaderHealth>(&json).unwrap(),
            default
        );

        let populated = ReaderHealth {
            incomplete: Some(IncompleteReason::NodeCap),
            consecutive_failures: 2,
            retry_after_s: Some(12.5),
            manual_accessibility: ManualAccessibility::EnabledByBroscribe,
            enhanced_user_interface: ManualAccessibility::AlreadyOn,
            scoped_documents: 1,
            skipped_documents: 3,
            silent_selector_warning: true,
            visual_fallback_active: true,
        };
        let populated_json = serde_json::to_string(&populated).unwrap();
        assert_eq!(
            serde_json::from_str::<ReaderHealth>(&populated_json).unwrap(),
            populated
        );

        // ReaderBatch omits default `health` altogether and round-trips cleanly.
        let batch = ReaderBatch {
            session_id: "s-1".into(),
            app: "meet-chrome".into(),
            pid: 42,
            reader_generation: 1,
            call_observation: CallObservation {
                sequence: 1,
                snapshot_started_at_ms: 1_000,
                state: CallState::Active,
                complete: true,
            },
            events: Vec::new(),
            health: ReaderHealth::default(),
        };
        let batch_json = serde_json::to_string(&batch).unwrap();
        assert!(
            !batch_json.contains("\"health\""),
            "default ReaderHealth should be omitted from ReaderBatch: {batch_json}"
        );
        assert_eq!(
            serde_json::from_str::<ReaderBatch>(&batch_json).unwrap(),
            batch
        );
    }

    #[test]
    fn roster_member_omits_default_email_and_is_self() {
        let member = RosterMember {
            name: "Ana Silva".into(),
            email: None,
            is_self: false,
        };
        let json = serde_json::to_string(&member).unwrap();
        assert_eq!(json, r#"{"name":"Ana Silva"}"#);
        assert_eq!(serde_json::from_str::<RosterMember>(&json).unwrap(), member);
    }
}
