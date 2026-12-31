//! Ephemeral listening suggestions shared by the CLI and the meeting view.
//! Never serialize a transcript, identity, path or voice sample into this report.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::schema::{Meeting, sha256_json};
use crate::{Error, MeetingId, Result, ledger, publication};

const VERSION: u8 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PassageReport {
    pub version: u8,
    pub library_key: String,
    pub meeting_id: MeetingId,
    pub revision: String,
    pub audio_available: bool,
    /// False for a plain read, even when the audio is available.
    pub speech_checked: bool,
    /// Only tracks with independent speech evidence from this invocation.
    pub checked_tracks: Vec<String>,
    /// Why an omission check could not cover a track, even if others succeeded.
    pub unchecked_tracks: BTreeMap<String, UncheckedReason>,
    /// Totals before limiting the listening list to five suggestions.
    pub counts: BTreeMap<String, BTreeMap<PassageReason, usize>>,
    pub passages: Vec<Passage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncheckedReason {
    NotRequested,
    AudioUnavailable,
    MeetingNotReady,
    UnknownDetector,
    PossibleEcho,
    IncompleteAudio,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Passage {
    pub track: String,
    /// Half-open meeting seconds. A missing chunk of unknown duration has
    /// only a position (end == start), never an invented duration.
    pub start: f64,
    pub end: f64,
    pub reason: PassageReason,
    pub source: PassageSource,
    pub segment_ids: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassageReason {
    PossibleOmission,
    Overlap,
    ShortReply,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassageSource {
    LocalVad,
    SavedOverlap,
    SpeakerChange,
    DevicePause,
    MissingChunk,
}

impl PassageReport {
    pub fn new(root: &Path, meeting: &Meeting, audio_available: bool) -> Result<Self> {
        let library_key = ledger::library_key(root);
        Ok(Self {
            version: VERSION,
            revision: revision(&library_key, meeting)?,
            library_key,
            meeting_id: meeting.id.clone(),
            audio_available,
            speech_checked: false,
            checked_tracks: Vec::new(),
            unchecked_tracks: BTreeMap::new(),
            counts: BTreeMap::new(),
            passages: Vec::new(),
        })
    }

    pub fn matches(&self, meeting: &Meeting) -> bool {
        self.version == VERSION
            && self.meeting_id == meeting.id
            && revision(&self.library_key, meeting).is_ok_and(|r| r == self.revision)
    }
}

fn revision(library_key: &str, m: &Meeting) -> Result<String> {
    sha256_json(&(
        VERSION,
        library_key,
        publication::TranscriptRevision::capture(m)?,
        recording_inputs(m),
    ))
    .map_err(|_| Error::Internal("cannot identify passage review inputs".into()))
}

/// Keep an open review across a background summary update without hashing
/// the entire transcript on the UI thread.
pub fn same_inputs(a: &Meeting, b: &Meeting) -> bool {
    recording_inputs(a) == recording_inputs(b)
        && a.speaker_namespace == b.speaker_namespace
        && a.speakers == b.speakers
        && publication::same_transcript_inputs(a, b)
}

fn recording_inputs(m: &Meeting) -> impl Serialize + PartialEq + '_ {
    (
        &m.id,
        m.created_at,
        &m.recording,
        m.duration_s,
        &m.tracks,
        &m.track_pauses,
        &m.processing.missing_audio_gaps,
        m.processing.status,
        &m.models.vad,
    )
}
