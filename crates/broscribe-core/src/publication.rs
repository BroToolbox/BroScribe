//! Revisions of the canonical transcript carried by post-publication work.

use serde::{Deserialize, Serialize};

use crate::config::ProviderConsent;
use crate::index::meeting_window_revision;
use crate::ops::attribution_revision;
use crate::schema::Meeting;
use crate::{Error, MeetingId, Result, WriteTx};

pub const PROVIDER_APPROVAL_CHANGED: &str =
    "Provider approval changed. Review the provider before running again.";
pub const TEMPLATE_PROVIDER_CHANGED: &str =
    "template provider consent or destination changed; start a new request";
pub const SEARCH_APPROVAL_CHANGED: &str =
    "Search approval changed. Review Search settings and try again.";

pub const STALE_TRANSCRIPT: &str = "stale_transcript";
pub const TRANSCRIPT_CHANGED: &str = "The transcript changed. Summarise again.";
pub const TRANSLATION_TRANSCRIPT_CHANGED: &str = "The transcript changed. Translate again.";

pub fn stale_transcript() -> Error {
    Error::Service {
        code: STALE_TRANSCRIPT,
        message: TRANSCRIPT_CHANGED.into(),
    }
}

pub fn stale_translation() -> Error {
    Error::Service {
        code: STALE_TRANSCRIPT,
        message: TRANSLATION_TRANSCRIPT_CHANGED.into(),
    }
}

/// Identifies the transcript and its Search windows at publication or at
/// the selection of an explicit generation request.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TranscriptRevision {
    meeting: MeetingId,
    transcript: String,
    windows: String,
    /// Older queued work can still use the transcript and window fences,
    /// but has no proof of the assignments it would delete audio for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speaker_assignments: Option<String>,
}

impl TranscriptRevision {
    /// Capture the exact meeting being published under the writer lock,
    /// or the snapshot the user is selecting for a new request.
    pub fn capture(meeting: &Meeting) -> Result<Self> {
        Ok(Self {
            meeting: meeting.id.clone(),
            transcript: transcript_revision(meeting)?,
            windows: meeting_window_revision(meeting),
            speaker_assignments: Some(speaker_assignment_revision(meeting)?),
        })
    }

    pub fn meeting(&self) -> &MeetingId {
        &self.meeting
    }

    pub fn transcript(&self) -> &str {
        &self.transcript
    }

    pub fn windows(&self) -> &str {
        &self.windows
    }

    pub fn matches(&self, meeting: &Meeting) -> Result<bool> {
        Ok(self.meeting == meeting.id
            && self.transcript == transcript_revision(meeting)?
            && self.windows == meeting_window_revision(meeting))
    }

    /// Whether generation work queued with `input` reads this transcript, by
    /// what [`Self::matches`] compares; older work names the transcript alone.
    pub(crate) fn is_read_by(&self, input: &serde_json::Value) -> bool {
        match input.get("publication_revision") {
            Some(queued) => Self::deserialize(queued).is_ok_and(|queued| {
                self.meeting == queued.meeting
                    && self.transcript == queued.transcript
                    && self.windows == queued.windows
            }),
            None => input["transcript_revision"].as_str() == Some(&self.transcript),
        }
    }

    pub fn require_current(&self, tx: &WriteTx<'_>) -> Result<Meeting> {
        let meeting = tx.load_meeting(&self.meeting)?;
        if !self.matches(&meeting)? {
            return Err(Error::ConsentRequired(
                "the transcript changed after publication or selection".into(),
            ));
        }
        Ok(meeting)
    }

    /// Bind retention to the assignments captured with this publication.
    /// Call this only for work that actually committed.
    pub fn retention_target(&self) -> Option<RetentionTarget> {
        self.speaker_assignments.as_ref()?;
        Some(RetentionTarget(self.clone()))
    }

    /// Keep a revision read for Search-only repair of an existing meeting.
    pub fn search_only(mut self) -> Self {
        self.speaker_assignments = None;
        self
    }
}

/// An assignment-bound publication eligible for a retention follow-up.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct RetentionTarget(TranscriptRevision);

impl RetentionTarget {
    pub fn revision(&self) -> &TranscriptRevision {
        &self.0
    }

    pub fn matches(&self, meeting: &Meeting) -> Result<bool> {
        Ok(self.0.matches(meeting)?
            && self.0.speaker_assignments.as_deref()
                == Some(speaker_assignment_revision(meeting)?.as_str()))
    }
}

fn speaker_assignment_revision(meeting: &Meeting) -> Result<String> {
    let mut assignments: Vec<_> = meeting
        .speakers
        .iter()
        .map(|speaker| (speaker.id, speaker.assignment, &speaker.person_id))
        .collect();
    assignments.sort_unstable_by_key(|(id, _, _)| *id);
    ProviderConsent::fingerprint(&(&meeting.speaker_namespace, assignments))
}

/// All inputs that can affect the transcript text and labels in a prompt.
/// Keep the fingerprint encoding compatible with already queued jobs.
/// Refuses meetings loaded with stripped words/segments so callers can never
/// compute a corrupted transcript revision.
pub fn transcript_revision(meeting: &Meeting) -> Result<String> {
    if meeting.words_stripped {
        return Err(Error::Internal(
            "cannot compute transcript revision from a meeting loaded without words".into(),
        ));
    }
    ProviderConsent::fingerprint(&transcript_inputs(meeting))
}

/// Compare the revision inputs on reload without serializing every word on
/// the UI thread. Writes still verify the fingerprint under the library lock.
pub fn same_transcript_inputs(a: &Meeting, b: &Meeting) -> bool {
    !a.words_stripped && !b.words_stripped && transcript_inputs(a) == transcript_inputs(b)
}

fn transcript_inputs(meeting: &Meeting) -> impl Serialize + PartialEq + '_ {
    (
        &meeting.segments,
        attribution_revision(meeting),
        &meeting.notes,
        // Once the bookmarks, which no longer count.
        [(); 0],
        meeting.grouping_revision(),
        &meeting.languages,
    )
}
