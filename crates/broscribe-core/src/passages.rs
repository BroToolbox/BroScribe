//! Ephemeral listening suggestions shared by the CLI and the meeting view.
//! Never serialize a transcript, identity, path or voice sample into this report.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::schema::{Meeting, ProcessingStatus, TrackRole, sha256_json};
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

/// Private, transient response to an explicit local request. Never include it
/// in a report: unlike the listening suggestions it contains transcript text.
#[derive(Debug, Serialize, Deserialize)]
pub struct PassageReading {
    pub revision: String,
    pub track: String,
    /// Actual audio window in meeting seconds, including context.
    pub start: f64,
    pub end: f64,
    pub model: String,
    /// Whole saved segments on this track that intersect the window.
    pub original: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<ReadingTiming>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReadingTiming {
    /// Wall time from loading the model to the end of recognition.
    pub elapsed_s: f64,
    /// Seconds per second of decoded audio, including the surrounding context.
    pub rtf: f64,
}

pub fn can_reread(meeting: &Meeting, passage: &Passage) -> bool {
    passage.reason != PassageReason::Unavailable
        && reading_window(meeting, &passage.track, passage.start, passage.end).is_some()
}

/// Keep each ASR call under 30 seconds, including two seconds of context on
/// either side. Trim context at device outages. A missing chunk has no known
/// end, so do not infer a safe time to resume from its minimum duration.
pub fn reading_window(m: &Meeting, track: &str, from: f64, to: f64) -> Option<(f64, f64)> {
    if !matches!(
        m.processing.status,
        ProcessingStatus::Done | ProcessingStatus::Analyzed
    ) || !(0.0 <= from && from < to && to <= m.duration_s && to <= (from + 25.0).next_up())
    {
        return None;
    }
    let role = if m.tracks.is_empty() && track == "t0" {
        TrackRole::Mixed
    } else {
        let mut tracks = m.tracks.iter().filter(|t| t.id == track);
        let role = tracks.next()?.role;
        if tracks.next().is_some()
            || (role == TrackRole::Mic && m.tracks.iter().any(|t| t.role == TrackRole::System))
        {
            return None;
        }
        role
    };
    let mut start = (from - 2.).max(0.);
    let mut end = (to + 2.).min(m.duration_s);
    for pause in m.track_pauses.iter().filter(|p| p.track == role) {
        if pause.from_s >= to {
            end = end.min(pause.from_s);
        } else {
            start = start.max(pause.to_s.unwrap_or(m.duration_s));
        }
    }
    for gap in m
        .processing
        .missing_audio_gaps
        .iter()
        .filter(|g| g.track == role)
    {
        end = end.min(gap.at_s);
    }
    (start <= from && to <= end).then_some((start, end))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassageReason {
    PossibleOmission,
    Overlap,
    ShortReply,
    Unavailable,
    PossibleSpeakerChange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassageSource {
    LocalVad,
    SavedOverlap,
    SpeakerChange,
    DevicePause,
    MissingChunk,
    ReplyCue,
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
