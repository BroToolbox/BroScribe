//! Library write operations used by the CLI and MCP (design §6.4, plan §13):
//! naming a speaker (which requests identity reevaluation of the other
//! speakers, [`crate::learning`]), rejecting suggestions, the review queue,
//! forget-voice / forget-person, tags and re-resolving every unconfirmed
//! speaker.
//!
//! Every write op takes the [`WriteTx`] of one [`Library::write`] and a
//! writable [`Index`] ([`with_index`] opens both). It re-reads the files it
//! changes under the lock, saves meetings through [`WriteTx::save_meeting`]
//! (which re-renders `meeting.md`) and updates the index. Nothing here runs
//! inference: callers compute embeddings before taking the lock.
//!
//! Automatic resolution never changes a `confirmed` speaker and always
//! honours `rejected_person_ids`; only the user naming a speaker again or
//! forgetting the person changes a confirmation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, Thresholds};
use crate::identity::{self, MAX_CONFIRMED, MAX_WEAK, PersonSamples, Resolution};
use crate::index::{Index, ReviewItem};
use crate::learning::{self, LearningRequest};
use crate::publication::{RetentionTarget, TranscriptRevision};
use crate::queue::{self, CONFIRM_KIND, JobId, Queue};
use crate::schema::{
    self, Assignment, Meeting, Person, ProcessingStatus, RecordingState, Segment, Speaker,
    Strength, Suggestion, Voiceprint, VoiceprintKind, VoiceprintSource, Voiceprints,
};
use crate::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx, fsutil, names, paths,
};

mod attribution;
mod grouping;
mod identity_checks;
mod identity_conflict;
mod identity_review;
mod live_speaker;
mod meeting_edits;
mod person_edit;
mod person_merge;
mod person_view;
mod recording;
mod review;
mod review_history;
mod review_voice_files;
mod saved_voices;
mod short_review;
mod transcript_edits;

pub(crate) use identity_checks::{CheckEvidence, KEPT_FILE as IDENTITY_CHECKS_FILE};
#[cfg(test)]
pub(crate) use identity_review::CLUSTER_RUNS;
pub(crate) use identity_review::GroupEvidence;

pub use identity_checks::{
    CloserPerson, IdentityAlert, IdentityCheckDecision, IdentityCheckGroup, IdentityChecks,
    RemoveSampleOutcome, RemoveSamplePreview, SAMPLE_CHANGED, SampleOutlier, SampleOutlierDecision,
    check_sample_open, identity_checks, identity_checks_for_person_indexed,
    identity_checks_indexed, identity_checks_indexed_with_clips, is_live_auto_sample,
    is_live_auto_sample_in_meeting, keep_identification, keep_sample, keep_sample_outlier,
    remove_voice_sample, remove_voice_sample_preview, reopen_identification, reopen_sample_outlier,
};

pub use saved_voices::{
    SavedVoice, SavedVoiceDoubt, SavedVoices, check_saved_voices, check_saved_voices_while,
};

pub(crate) use attribution::generated_is_stale;
pub use attribution::{
    LineConfirmationInput, LineLabelRewrite, LiveDismissOutcome, MIN_CLEAN_S, STALE_REVIEW,
    SegmentAttribution, SegmentFingerprint, Staleness, attribution_revision, carry_line_labels,
    continues_turn, dismiss_live_review, effective_attribution, enrichment_is_stale,
    forget_line_people, line_sample_supported, mark_generated_stale, meeting_references_person,
    reapply_utterance_people, relabel_actions, relabel_generated, segment_fingerprint,
    set_utterance_people, template_is_stale, withdraw_line_samples,
};
pub use grouping::{
    AutoGroupBatchItem, AutoGroupBatchTurn, AutoGroupOutcome, DuplicateSuggestion, GroupOutcome,
    GroupingChange, NotSameOutcome, SpeakerFence, UngroupOutcome, apply_auto_groups,
    auto_group_meetings_batch, caption_proven, caption_proven_with, check_overlay,
    check_speaker_fence, check_speaker_fence_at, check_speaker_revision, drop_member_auto_samples,
    duplicate_suggestions, effective_rejections, effective_speaker, effective_speakers,
    effective_talk_s, group_of, group_speakers, is_grouped_member, mark_not_same,
    reconcile_auto_groups, sanitize_overlay, speaker_revision, ungroup_speakers,
};
pub use identity_conflict::{
    ConflictHint, ConflictName, IdentityConflict, UserSpeakerEvidence, conflict_names,
    identity_conflict_labels, visible_identity_conflict, visible_review_notes,
};
pub use identity_review::{
    IdentifyBatch, IdentifyOutcome, IdentityGroup, IdentityOccurrence, any_review_group,
    identify_batch,
};
pub use live_speaker::{
    UndoLivePromotionOutcome, carry_live_speaker_overrides, reconcile_live_speakers,
    reconcile_live_speakers_with, retract_live_samples, sync_live_promotions, undo_live_promotion,
};
pub use meeting_edits::{
    ActionEdit, ActionOwnerExpectation, MeetingStart, NOTES_BODY_MAX_BYTES, NOTES_CHANGED,
    StartOutcome, append_note_draft, bookmark, dismiss_review_note, edit_action, edit_bookmark,
    normalize_notes_body, notes_body_revision, review_note_revision, set_meeting_notes,
    set_meeting_start,
};
pub use person_edit::{
    NewPersonSpec, PERSON_NOTES_MAX_BYTES, PERSON_UNDO_FILE, PERSON_UNDO_MAX, PERSON_UNDO_WINDOW_S,
    PersonEditOutcome, PersonEditSpec, PersonField, PersonRevision, PersonState, add_person,
    edit_person, meetings_to_refresh, person_state, rerender_meetings, undo_person_edit,
};
pub use person_merge::{
    MergePeople, MergePeopleOutcome, PersonDuplicate, PersonMergePreview, PersonPair,
    dismiss_person_duplicate, merge_people, pending_person_merge, person_duplicates,
    preview_person_merge, resolve_merged_person, resolve_merged_person_id,
    review_person_duplicates,
};
pub(crate) use person_merge::{
    check_meeting_write, check_meeting_write_against, check_profile_write, check_profile_writes,
    merge_redirect_path, pending_meeting_write_source,
};
pub use person_view::{PersonMeeting, PersonView, VoiceSampleCount, person_view};
use recording::reference_sample;
pub use recording::{
    Clip, ClipFiles, ClipSource, ClipUnavailableReason, ENROLLMENT_DIR, PlaybackCache,
    RECORDING_CHANGED, RecordingKeepCheck, RecordingKeepEdit, RecordingKeepOutcome,
    ReferenceClipResolver, StopKeepingEffect, clip_of, clip_of_sample, clip_of_sample_in_meeting,
    confirmations_hold_recording, enqueue_playback_cache, is_readable_playback_cache_name,
    is_recording_changed, legacy_playback_cache_sha, listed_jobs, locate_clip,
    locate_meeting_clip_at, open_ready_playback_cache, playback_cache_candidate,
    playback_cache_job_id, playback_cache_key, playback_cache_path, ready_playback_cache,
    recording_available_for_keep, recording_changed, recording_in_use, recording_job_in_use,
    recording_retention, reference_clip, sample_reads_meeting, set_recording_keep,
    set_recording_keep_checked,
};
pub use review::{
    DismissOutcome, DismissedRow, MAX_SAMPLE_S, MAX_SAMPLES, MeetingSampleClips, SampleClip,
    dismiss_review, dismissed_speakers, dismissed_speakers_count_using, dismissed_speakers_using,
    first_speaker_segment, restore_review, restore_review_dismissals, review_dismissed,
    review_dismissed_at, review_dismissed_count, sample_clips,
};
pub(crate) use review_history::ReviewCapture;
pub use review_history::{ReviewEdit, record_review_edit};
pub use review_voice_files::voiceprint_summary;
pub use short_review::{
    BulkDismiss, ShortReviewOutcome, ShortReviewPreview, ShortReviewTarget, dismiss_short_reviews,
    preview_short_reviews,
};
pub(crate) use transcript_edits::text_position;
pub use transcript_edits::{
    EditTextOutcome, LineWordSlot, MAX_SEGMENT_TEXT_BYTES, MergeKeep, MergeLinesOutcome,
    MergeLinesSpec, SegmentSplitPoint, SegmentTextEdit, SpeakerCentroidsInput, SplitOutcome,
    SplitSegmentSpec, SplitSpeakerTarget, TextReplacement, apply_transcript_text_edits,
    edit_transcript_text, line_word_slots, line_word_slots_at, max_referenced_speaker_number,
    merge_transcript_lines, plan_line_merge, plan_line_restore_fingerprints, plan_line_split,
    plan_line_text_edits, plan_meeting_replacement, plan_text_replacement, realign_words,
    reconfirm_job_key, replace_transcript_text, replacement_matches, restore_transcript_text,
    speaker_voice_is_forgotten, split_transcript_line, unique_line_fingerprints,
    validate_replacement, validate_transcript_text,
};

/// File a manifest-import job keeps hint embeddings in, inside its queue folder.
pub const HINTS_JSON: &str = crate::cleanup::JobArtifact::HINTS_FILE;
pub const HINTS_SCHEMA_VERSION: u32 = 1;

/// Segments of sample text shown per review item.
const REVIEW_SAMPLE_SEGMENTS: usize = 2;

/// Runs `f` inside one library write transaction with a writable index.
pub fn with_index<T>(
    lib: &Library,
    f: impl FnOnce(&mut WriteTx<'_>, &mut Index) -> Result<T>,
) -> Result<T> {
    with_index_checked(lib, || Ok(()), f)
}

/// [`with_index`] with a request-owned admission check under the writer lock,
/// before opening or changing the index or canonical files.
pub fn with_index_checked<T>(
    lib: &Library,
    check: impl FnOnce() -> Result<()>,
    f: impl FnOnce(&mut WriteTx<'_>, &mut Index) -> Result<T>,
) -> Result<T> {
    lib.write_checked(check, |tx| {
        let mut index = Index::open(tx.root())?;
        f(tx, &mut index)
    })
}

/// One embedding of a confirmed speaker with the range (seconds) it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfirmationSample {
    pub vector: Vec<f32>,
    pub start: f32,
    pub end: f32,
    /// The meeting's speaker namespace when the sample was taken from a
    /// meeting speaker; `None` for audio that is not a meeting speaker's
    /// (enrollment files, passages).
    pub namespace: Option<String>,
}

/// Result of [`name_speaker`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NameOutcome {
    #[serde(skip)]
    pub retention: Option<RetentionTarget>,
    pub person_id: PersonId,
    /// The saved name as seen under the library write lock.
    #[serde(skip)]
    pub person_name: String,
    /// The speaker named: the group's kept speaker when the request named a
    /// grouped member.
    pub speaker_id: SpeakerId,
    /// The grouped member the request named, when the kept speaker was
    /// named instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected_from: Option<SpeakerId>,
    /// A new person was created for the given name.
    pub created: bool,
    /// The person the speaker was named as before (`confirmed` or `auto`),
    /// when different; their samples from this meeting were removed.
    pub previous_person_id: Option<PersonId>,
    /// `false` without samples or a centroid that holds only their speech.
    pub voiceprint_added: bool,
    /// The recording's clean turns are still to be learned, by the
    /// `confirm-samples` job [`name_and_queue`] requested.
    pub samples_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm_job_id: Option<JobId>,
    /// The search-vector refresh for the separated members.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_vectors_job_id: Option<JobId>,
    /// Weak samples attributable to this speaker promoted to confirmed.
    pub promoted: usize,
    /// Confirmed members of the speaker's group named the same person with
    /// it (they stay grouped).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members_renamed: Vec<SpeakerId>,
    /// Members taken out of the group because their own evidence contradicts
    /// the new name; their identity is unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub separated: Vec<Separation>,
    /// The reevaluation of the other speakers this naming requested: the
    /// queue's worker runs it, this meeting first ([`crate::learning`]).
    /// Nothing else changed yet.
    pub learning: LearningRequest,
    /// The name is saved, but this work after it did not finish.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
}

/// Why a grouped member was taken out of its group by an identity write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeparationReason {
    /// The member was marked not to be the person its group was named as.
    Rejected,
    /// The meeting's captions named the member as another person.
    Captions,
}

/// A member an identity write separated from its group; it is remembered in
/// `not_same` with the kept speaker and every remaining member, so it is
/// not grouped back with any of them automatically.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Separation {
    pub speaker_id: SpeakerId,
    /// The group's kept speaker.
    pub kept: SpeakerId,
    pub reason: SeparationReason,
    /// The person the member was marked not to be (`rejected`) or the
    /// captions named it as (`captions`).
    pub person_id: PersonId,
    pub message: String,
}

/// A speaker's naming state: the person is the assigned one for `confirmed`
/// / `auto` and the suggested one for `suggested`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakerState {
    pub assignment: Assignment,
    pub person_id: Option<PersonId>,
    pub score: Option<f32>,
}

impl SpeakerState {
    pub fn of(speaker: &Speaker) -> Self {
        match speaker.assignment {
            Assignment::Confirmed | Assignment::Auto => Self {
                assignment: speaker.assignment,
                person_id: speaker.person_id.clone(),
                score: speaker.voice_score(speaker.score),
            },
            Assignment::Suggested => Self {
                assignment: Assignment::Suggested,
                person_id: speaker.suggestion.as_ref().map(|s| s.person_id.clone()),
                score: speaker.voice_score(speaker.suggestion.as_ref().map(|s| s.score)),
            },
            Assignment::None => Self {
                assignment: Assignment::None,
                person_id: None,
                score: speaker.voice_score(speaker.score),
            },
        }
    }

    fn auto_person(&self) -> Option<&PersonId> {
        match self.assignment {
            Assignment::Auto => self.person_id.as_ref(),
            _ => None,
        }
    }
}

/// A change of assignment or person on one speaker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakerChange {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    pub before: SpeakerState,
    pub after: SpeakerState,
}

/// Result of [`reject_suggestion`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RejectOutcome {
    #[serde(skip)]
    pub retention: Option<RetentionTarget>,
    pub rejected: PersonId,
    /// The speaker the rejection applied to: the group's kept speaker when
    /// the request named a grouped member.
    pub speaker_id: SpeakerId,
    /// The grouped member the request named, when the kept speaker took the
    /// rejection instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected_from: Option<SpeakerId>,
    /// The speaker's state after the rejection (re-resolved when it pointed
    /// at the rejected person).
    pub after: SpeakerState,
    /// Members the captions named as the rejected person, taken out of the
    /// group (identity unchanged).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub separated: Vec<Separation>,
    /// The rejection is saved, but this work after it did not finish.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
}

/// Preflight summary of [`check_unconfirm_request`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnconfirmPreview {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected_from: Option<SpeakerId>,
    pub previous_person_id: PersonId,
    /// True when the meeting already published this unconfirm and retrying
    /// will finish interrupted meeting-output, index, or profile cleanup.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resuming_pending: bool,
}

/// Result of [`unconfirm_speaker`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UnconfirmOutcome {
    #[serde(skip)]
    pub retention: Option<RetentionTarget>,
    pub previous_person_id: PersonId,
    /// The speaker unconfirmed: the group's kept speaker when the request
    /// named a grouped member.
    pub speaker_id: SpeakerId,
    /// The grouped member the request named, when the kept speaker took the
    /// change instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected_from: Option<SpeakerId>,
    /// The speaker's state after removing the confirmation and re-resolving
    /// against the remaining people.
    pub after: SpeakerState,
    /// Members the captions named as the previous person, taken out of the
    /// group (identity unchanged).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub separated: Vec<Separation>,
    /// Number of stored voice samples removed from `previous_person_id`.
    pub samples_removed: usize,
    /// The background speaker recheck requested in the same write.
    pub learning: LearningRequest,
}

/// A review item with the speaker's first utterances.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReviewEntry {
    #[serde(flatten)]
    pub item: ReviewItem,
    pub sample_text: Vec<String>,
    /// Why `sample_text` is empty when the meeting could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_text_error: Option<String>,
    /// Unresolved quality work, not recognized speech or a completed identity.
    /// Requires a completed canonical meeting and a still-pending speaker
    /// with no transcript segment, playable diarized sample or visible conflict.
    pub without_transcript: bool,
    pub too_short: bool,
    /// Canonical speaker namespace and grouping as classified for bulk dismissal.
    #[serde(skip)]
    short_target: Option<ShortReviewTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_suggestion_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_conflict: Option<String>,
    /// Disambiguated, localizable names from the same read as the conflict.
    #[serde(skip)]
    pub conflict_names: BTreeMap<PersonId, ConflictName>,
}

impl ReviewEntry {
    /// This occurrence has an identity decision available in Review.
    pub fn is_actionable(&self) -> bool {
        !self.without_transcript && !self.too_short
    }

    /// The decision would name a voice that is still unnamed.
    pub fn needs_name(&self) -> bool {
        self.is_actionable()
            && (matches!(
                self.item.assignment,
                Assignment::None | Assignment::Suggested
            ) || self.item.person_id.is_none())
    }
}

/// Result of [`forget_voice`] and [`forget_person`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ForgetOutcome {
    pub person_id: PersonId,
    pub voiceprints_deleted: bool,
    pub person_deleted: bool,
    pub meetings_changed: Vec<MeetingId>,
    pub speakers_changed: usize,
    /// Entries removed from `.queue/*/hints.json`.
    pub hints_removed: usize,
    /// Hint files that could not be read or rewritten, so they may still
    /// name the person. The forget stays pending while its tombstones
    /// prevent future batches from using those hints.
    pub hints_unscrubbed: Vec<String>,
    /// The reevaluations this forget requested (one per affected model):
    /// automatic names and suggestions that relied on the forgotten voice
    /// are reassessed without it.
    pub learning: Vec<LearningRequest>,
    /// Copies of meeting folders that may still hold the person's data: only
    /// the meeting itself is rewritten, and a copy is never deleted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_in_place: Vec<crate::cleanup::LeftItem>,
}

impl ForgetOutcome {
    /// The removal still has queued hints to scrub.
    pub fn is_pending(&self) -> bool {
        !self.hints_unscrubbed.is_empty()
    }
}

// ---- lookups ----

/// The person `reference` names: a person ID (must exist), an e-mail
/// (case-insensitive) or a name or alias (case-folded). `None` when no
/// e-mail or name matches; a name matching several people is
/// `invalid_input` listing their IDs.
pub fn find_person(lib: &Library, reference: &str) -> Result<Option<Person>> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(Error::InvalidInput("empty person reference".into()));
    }
    if let Ok(id) = PersonId::parse(reference) {
        return lib.load_person(&id).map(Some);
    }
    if reference.contains('@') {
        return lib.find_person_by_email(reference);
    }
    let name = fold(reference);
    let mut matches: Vec<Person> = lib
        .list_people()?
        .into_iter()
        .filter(|p| fold(&p.name) == name || p.aliases.iter().any(|a| fold(a) == name))
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => Err(Error::InvalidInput(format!(
            "{reference:?} matches several people: {}",
            matches
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// The person an explicit user action names (speaker naming, attendance
/// confirmation, line correction): [`find_person`]'s match, or, for a plain
/// typed name nobody has, a new name-only person (`created`) the caller
/// must save. A person ID never falls back to a name (a missing one is
/// `not_found`), an unknown e-mail is `not_found` rather than a name, an
/// ambiguous name is `invalid_input`, and a new name must pass
/// [`names::validate_name`] (no control or bidirectional-control
/// characters, bounded length). A merge source awaiting cleanup is refused.
/// Creates nothing itself.
pub fn resolve_or_new_person(lib: &Library, person_ref: &str) -> Result<(Person, bool)> {
    match find_person(lib, person_ref)? {
        Some(p) => {
            check_profile_write(lib, &p.id)?;
            Ok((p, false))
        }
        None if person_ref.contains('@') => Err(Error::NotFound(format!(
            "person with e-mail {}",
            person_ref.trim()
        ))),
        None => Ok((
            Person::new(lib.new_person_id(), names::validate_name(person_ref)?),
            true,
        )),
    }
}

fn review_person_name(person: &Person) -> String {
    if !person.name.trim().is_empty() {
        person.name.clone()
    } else if person.is_self {
        "Me".into()
    } else {
        person.id.to_string()
    }
}

/// Current display name of every existing person, by ID: what derived
/// notes may name ([`crate::live_identity::refresh_review_notes`]).
pub(crate) fn person_names(lib: &Library) -> Result<BTreeMap<PersonId, String>> {
    Ok(lib
        .list_people()?
        .into_iter()
        .map(|p| (p.id, p.name))
        .collect())
}

/// Which queued or running jobs make a meeting busy for a user edit
/// ([`editable_meeting`]). The job-to-meeting rule itself is the queue's
/// ([`crate::queue::job_refers_to`]); only the set of jobs differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditBusy {
    /// Any job working on the meeting ([`crate::queue::Queue::check_meeting_idle`]):
    /// grouping changes what every consumer of the meeting shows.
    AnyMeetingJob,
    /// Search vectors are keyed by the current windows and may refresh concurrently.
    ExceptVectors,
    /// Confirmation-sample / centroid jobs, search vectors and playback caches
    /// revalidate against the saved meeting and may run concurrently.
    ExceptConfirmAndVectors,
    /// Only its enrichment: a line correction lets template jobs run
    /// (their result is stored stale).
    Enrichment,
}

/// The jobs [`EditBusy::ExceptConfirmAndVectors`] lets run.
const BESIDE_CONFIRM: &[&str] = &[
    crate::queue::CONFIRM_KIND,
    crate::queue::VECTORS_KIND,
    crate::queue::PLAYBACK_KIND,
];

/// The meeting, if a user edit (`what`, e.g. "correcting lines") may change
/// it now: processing done (`invalid_input` after a failure, else
/// `library_busy`) and no job of the `busy` set working on it. An edit that
/// waits for voice jobs first queues the requests the meeting still keeps.
pub(crate) fn editable_meeting(
    tx: &mut WriteTx<'_>,
    meeting_id: &MeetingId,
    what: &str,
    busy: EditBusy,
) -> Result<Meeting> {
    let mut meeting = processed_meeting(tx, meeting_id, what)?;
    if matches!(busy, EditBusy::AnyMeetingJob | EditBusy::ExceptVectors) {
        queue_saved_requests(tx, &mut meeting)?;
    }
    let queue = crate::queue::Queue::open(tx.root())?;
    match busy {
        EditBusy::AnyMeetingJob => queue.check_meeting_idle(&meeting)?,
        EditBusy::ExceptVectors => {
            queue.check_meeting_idle_except(&meeting, &[crate::queue::VECTORS_KIND])?
        }
        EditBusy::ExceptConfirmAndVectors => {
            queue.check_meeting_idle_except(&meeting, BESIDE_CONFIRM)?
        }
        EditBusy::Enrichment => {
            queue.check_idle(crate::queue::ENRICH_KIND, meeting_id.as_str())?;
        }
    }
    Ok(meeting)
}

/// Queues the voice requests the meeting still keeps. One that stays, which
/// only its own profile can queue, makes the meeting as busy as its job would.
fn queue_saved_requests(tx: &mut WriteTx<'_>, meeting: &mut Meeting) -> Result<()> {
    queue::dispatch_confirmations(tx, meeting)?;
    if meeting.pending_confirmations.is_empty() {
        return Ok(());
    }
    Err(Error::LibraryBusy(format!(
        "{} (voice samples requested by another profile are waiting; try again when it has \
         learned them)",
        meeting.id
    )))
}

/// The meeting, if its processing is done.
fn processed_meeting(tx: &WriteTx<'_>, meeting_id: &MeetingId, what: &str) -> Result<Meeting> {
    let meeting = tx.library().load_meeting(meeting_id)?;
    match meeting.processing.status {
        ProcessingStatus::Done => Ok(meeting),
        ProcessingStatus::Failed => Err(Error::InvalidInput(format!(
            "{meeting_id} failed processing; reprocess it before {what}"
        ))),
        _ => Err(Error::LibraryBusy(format!(
            "{meeting_id} (it is still being processed; try again when it is done)"
        ))),
    }
}

/// Longest meeting title accepted, in characters.
const TITLE_MAX_CHARS: usize = 200;

/// A title as the user typed it, trimmed: non-empty, one line, at most
/// `TITLE_MAX_CHARS` characters.
pub fn validate_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(Error::InvalidInput("empty title".into()));
    }
    if title.chars().any(char::is_control) {
        return Err(Error::InvalidInput("a title is one line of text".into()));
    }
    if title.chars().count() > TITLE_MAX_CHARS {
        return Err(Error::InvalidInput(format!(
            "a title has at most {TITLE_MAX_CHARS} characters"
        )));
    }
    Ok(title.to_owned())
}

/// Renames a meeting as the user's explicit choice (`title_source = user`,
/// `title_set_at` now), which calendar matching and later analysis passes
/// keep. The folder keeps its name: meeting IDs and paths are stable.
/// Returns the meeting afterwards. A recording's live or stopped session
/// is updated by `lifecycle::set_meeting_title`, which callers use.
pub fn set_title(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    title: &str,
) -> Result<Meeting> {
    let title = validate_title(title)?;
    let mut meeting = tx.library().load_meeting(meeting_id)?;
    meeting.set_user_title(Some(title));
    save_and_index(tx, index, &mut meeting)?;
    Ok(meeting)
}

#[derive(Clone, Debug)]
struct ConfirmedOrigin {
    meeting: Option<MeetingId>,
    exclude_from_own_meeting: bool,
}

impl ConfirmedOrigin {
    fn excluded_from(&self, meeting: &MeetingId) -> bool {
        self.exclude_from_own_meeting && self.meeting.as_ref() == Some(meeting)
    }
}

/// Merge-invariant origin key for a weak `Auto` voiceprint. Unlike
/// `(PersonId, vp.id)`, every field survives `merge_people` unchanged.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WeakAutoKey {
    pub meeting_id: MeetingId,
    pub speaker_id: Option<SpeakerId>,
    pub speaker_namespace: String,
    pub model: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

impl WeakAutoKey {
    /// Extracts the merge-invariant key of a weak `Auto` voiceprint.
    pub fn of_voiceprint(vp: &Voiceprint) -> Option<Self> {
        if vp.strength != Strength::Weak
            || vp.source.kind != VoiceprintKind::Auto
            || vp.source.line.is_some()
        {
            return None;
        }
        Some(Self {
            meeting_id: vp.source.meeting_id.clone()?,
            speaker_id: vp.source.speaker_id,
            speaker_namespace: vp.source.speaker_namespace.clone(),
            model: vp.model.clone(),
            start_ms: (vp.source.start * 1000.0).round() as i64,
            end_ms: (vp.source.end * 1000.0).round() as i64,
        })
    }
}

/// Every person's samples for one embedding model and their source meetings.
#[derive(Clone, Debug, Default)]
pub struct PeopleSamples {
    people: Vec<PersonSamples>,
    /// Precomputed `f64` L2 norms parallel to each person's confirmed samples.
    confirmed_norms: Vec<Vec<f64>>,
    /// Precomputed `f64` L2 norms parallel to each person's weak samples.
    weak_norms: Vec<Vec<f64>>,
    /// Per person, parallel to weak samples: source meeting for Auto/Captions.
    weak_auto_meeting: Vec<Vec<Option<MeetingId>>>,
    confirmed_origin: Vec<Vec<ConfirmedOrigin>>,
    weak_meeting: Vec<Vec<Option<MeetingId>>>,
    /// Per person, parallel to weak samples: merge-invariant key for weak `Auto` prints.
    weak_auto_keys: Vec<Vec<Option<WeakAutoKey>>>,
    /// True when any profile or sample was skipped during loading due to a
    /// read/parse/owner-mismatch/decode error; suppresses new automatic
    /// promotions while still allowing saving and suggestions.
    degraded: bool,
    /// An unreadable profile cannot disprove its previous voice match.
    unreadable: BTreeSet<PersonId>,
}

impl PeopleSamples {
    /// All stored samples, for ephemeral audio that belongs to no meeting.
    pub fn all(&self) -> &[PersonSamples] {
        &self.people
    }

    /// Whether one or more profiles or samples were skipped during loading.
    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// Keep a previous voice challenge if this pool cannot reassess it.
    pub fn retained_caption_voice<'a>(
        &self,
        speaker: &'a Speaker,
        check_captions: bool,
    ) -> Option<&'a PersonId> {
        if !self.degraded {
            return None;
        }
        speaker.caption_voice().filter(|p| {
            speaker.has_caption_hold() || (check_captions && self.unreadable.contains(*p))
        })
    }

    /// Whether this loaded pool currently includes a weak `Auto` sample with
    /// `key` under `person`.
    pub fn has_weak_auto(&self, person: &PersonId, key: &WeakAutoKey) -> bool {
        self.people
            .iter()
            .position(|p| p.person_id == *person)
            .is_some_and(|i| {
                self.weak_auto_keys[i]
                    .iter()
                    .any(|existing| existing.as_ref() == Some(key))
            })
    }

    /// Removes weak `Auto` samples matching any merge-invariant key in
    /// `excluded` across all loaded people (confirmed samples and unrelated
    /// weak samples stay intact), dropping any person left with no samples.
    /// Used by re-resolution sweeps so their own weak `Auto` writes never
    /// teach later targets after a reload, including across profile merges.
    pub fn exclude_weak_auto_samples(&mut self, excluded: &BTreeSet<WeakAutoKey>) {
        if excluded.is_empty() {
            return;
        }
        let mut i = 0;
        while i < self.people.len() {
            let mut w = 0;
            while w < self.people[i].weak.len() {
                if self.weak_auto_keys[i][w]
                    .as_ref()
                    .is_some_and(|key| excluded.contains(key))
                {
                    self.people[i].weak.remove(w);
                    self.weak_norms[i].remove(w);
                    self.weak_auto_meeting[i].remove(w);
                    self.weak_meeting[i].remove(w);
                    self.weak_auto_keys[i].remove(w);
                } else {
                    w += 1;
                }
            }
            if self.people[i].confirmed.is_empty() && self.people[i].weak.is_empty() {
                self.people.remove(i);
                self.confirmed_norms.remove(i);
                self.weak_norms.remove(i);
                self.weak_auto_meeting.remove(i);
                self.confirmed_origin.remove(i);
                self.weak_meeting.remove(i);
                self.weak_auto_keys.remove(i);
            } else {
                i += 1;
            }
        }
    }

    /// People with at least one usable sample under the benchmark resolver's
    /// exact meeting filter. The caller has already excluded audio hashes.
    pub fn benchmark_people_count(&self, excluded: &[MeetingId], dim: usize) -> usize {
        use identity::SamplePoolEntry;
        // Check coverage only. Mixed pools still score exactly as in production.
        self.filtered_entries(SampleFilter::ForBenchmark(excluded))
            .filter(|p| {
                p.confirmed()
                    .chain(p.weak())
                    .any(|(v, norm)| v.len() == dim && norm.is_finite() && norm > 0.0)
            })
            .count()
    }

    /// Evaluation pool excluding all evidence from the held-out meeting,
    /// including confirmed hints and enrollment derived from that meeting.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_benchmark(&self, meeting: &MeetingId) -> Self {
        let mut out = Self {
            degraded: self.degraded,
            ..Self::default()
        };
        for (i, person) in self.people.iter().enumerate() {
            let mut samples = PersonSamples {
                person_id: person.person_id.clone(),
                confirmed: Vec::new(),
                weak: Vec::new(),
            };
            let mut confirmed_norms = Vec::new();
            let mut weak_norms = Vec::new();
            let mut confirmed_origin = Vec::new();
            let mut weak_meeting = Vec::new();
            let mut weak_auto_meeting = Vec::new();
            let mut weak_auto_keys = Vec::new();
            for ((sample, &norm), source) in person
                .confirmed
                .iter()
                .zip(&self.confirmed_norms[i])
                .zip(&self.confirmed_origin[i])
            {
                if source.meeting.as_ref() != Some(meeting) {
                    samples.confirmed.push(sample.clone());
                    confirmed_norms.push(norm);
                    confirmed_origin.push(source.clone());
                }
            }
            for ((((sample, &norm), source), automatic), key) in person
                .weak
                .iter()
                .zip(&self.weak_norms[i])
                .zip(&self.weak_meeting[i])
                .zip(&self.weak_auto_meeting[i])
                .zip(&self.weak_auto_keys[i])
            {
                if source.as_ref() != Some(meeting) {
                    samples.weak.push(sample.clone());
                    weak_norms.push(norm);
                    weak_meeting.push(source.clone());
                    weak_auto_meeting.push(automatic.clone());
                    weak_auto_keys.push(key.clone());
                }
            }
            if !samples.confirmed.is_empty() || !samples.weak.is_empty() {
                out.people.push(samples);
                out.confirmed_norms.push(confirmed_norms);
                out.weak_norms.push(weak_norms);
                out.confirmed_origin.push(confirmed_origin);
                out.weak_meeting.push(weak_meeting);
                out.weak_auto_meeting.push(weak_auto_meeting);
                out.weak_auto_keys.push(weak_auto_keys);
            }
        }
        out
    }

    /// Samples to resolve speakers of `meeting` against. Exclude its own
    /// automatic evidence and line confirmations. Even a reader sample
    /// promoted by agreement elsewhere is not an independent voice match.
    pub fn for_meeting(&self, meeting: &MeetingId) -> std::borrow::Cow<'_, [PersonSamples]> {
        let exclude_weak = |source: &Option<MeetingId>| source.as_ref() == Some(meeting);
        let exclude_confirmed = |source: &ConfirmedOrigin| source.excluded_from(meeting);
        if !self.weak_auto_meeting.iter().flatten().any(exclude_weak)
            && !self
                .confirmed_origin
                .iter()
                .flatten()
                .any(exclude_confirmed)
        {
            return std::borrow::Cow::Borrowed(&self.people);
        }
        let out = self
            .people
            .iter()
            .zip(&self.confirmed_origin)
            .zip(&self.weak_auto_meeting)
            .map(|((p, confirmed), weak)| PersonSamples {
                person_id: p.person_id.clone(),
                confirmed: p
                    .confirmed
                    .iter()
                    .zip(confirmed)
                    .filter(|(_, source)| !exclude_confirmed(source))
                    .map(|(vector, _)| vector.clone())
                    .collect(),
                weak: p
                    .weak
                    .iter()
                    .zip(weak)
                    .filter(|(_, source)| !exclude_weak(source))
                    .map(|(vector, _)| vector.clone())
                    .collect(),
            })
            .filter(|p| !p.confirmed.is_empty() || !p.weak.is_empty())
            .collect();
        std::borrow::Cow::Owned(out)
    }

    /// Borrowed zero-clone sample pool excluding `meeting`'s own automatic
    /// evidence and line confirmations, matching [`Self::for_meeting`].
    pub(crate) fn for_meeting_entries<'a>(
        &'a self,
        meeting: &'a MeetingId,
    ) -> impl Iterator<Item = FilteredPersonSamples<'a>> + Clone {
        self.filtered_entries(SampleFilter::ForMeeting(meeting))
    }

    fn filtered_entries<'a>(
        &'a self,
        filter: SampleFilter<'a>,
    ) -> impl Iterator<Item = FilteredPersonSamples<'a>> + Clone {
        self.people
            .iter()
            .enumerate()
            .map(move |(i, person)| FilteredPersonSamples {
                person,
                confirmed_norms: &self.confirmed_norms[i],
                weak_norms: &self.weak_norms[i],
                confirmed_origin: &self.confirmed_origin[i],
                weak_meeting: &self.weak_meeting[i],
                weak_auto_meeting: &self.weak_auto_meeting[i],
                filter,
            })
    }
}

#[derive(Clone, Copy)]
enum SampleFilter<'a> {
    ForMeeting(&'a MeetingId),
    ForBenchmark(&'a [MeetingId]),
}

#[derive(Clone, Copy)]
pub(crate) struct FilteredPersonSamples<'a> {
    person: &'a PersonSamples,
    confirmed_norms: &'a [f64],
    weak_norms: &'a [f64],
    confirmed_origin: &'a [ConfirmedOrigin],
    weak_meeting: &'a [Option<MeetingId>],
    weak_auto_meeting: &'a [Option<MeetingId>],
    filter: SampleFilter<'a>,
}

impl identity::SamplePoolEntry for FilteredPersonSamples<'_> {
    fn person_id(&self) -> &PersonId {
        &self.person.person_id
    }

    fn confirmed(&self) -> impl Iterator<Item = (&[f32], f64)> {
        let filter = self.filter;
        self.person
            .confirmed
            .iter()
            .zip(self.confirmed_norms)
            .zip(self.confirmed_origin)
            .filter(move |(_, source)| match filter {
                SampleFilter::ForMeeting(meeting) => !source.excluded_from(meeting),
                SampleFilter::ForBenchmark(excluded) => source
                    .meeting
                    .as_ref()
                    .is_none_or(|id| !excluded.contains(id)),
            })
            .map(|((vector, &norm), _)| (vector.as_slice(), norm))
    }

    fn weak(&self) -> impl Iterator<Item = (&[f32], f64)> {
        let filter = self.filter;
        let origins = match filter {
            SampleFilter::ForMeeting(_) => self.weak_auto_meeting,
            SampleFilter::ForBenchmark(_) => self.weak_meeting,
        };
        self.person
            .weak
            .iter()
            .zip(self.weak_norms)
            .zip(origins)
            .filter(move |(_, source)| match filter {
                SampleFilter::ForMeeting(meeting) => source.as_ref() != Some(meeting),
                SampleFilter::ForBenchmark(excluded) => {
                    source.as_ref().is_none_or(|id| !excluded.contains(id))
                }
            })
            .map(|((vector, &norm), _)| (vector.as_slice(), norm))
    }
}

pub fn validate_voiceprints_owner(person: &PersonId, prints: &Voiceprints) -> Result<()> {
    if prints.person_id != *person {
        return Err(Error::InvalidInput(format!(
            "Voice samples for {person} belong to a different profile ({}).",
            prints.person_id
        )));
    }
    Ok(())
}

/// For scans that can go on without this profile: `false`, logged, when its
/// voiceprints name another person.
pub fn voiceprints_match(person: &PersonId, prints: &Voiceprints) -> bool {
    let owned = prints.person_id == *person;
    if !owned {
        tracing::warn!(
            person = %person,
            owner = %prints.person_id,
            "skipping voiceprints whose embedded person_id belongs to a different profile"
        );
    }
    owned
}

/// Checks every profile that can lose line, live or automatic samples when `meeting`
/// changes ([`Library::load_own_voiceprints`]). An edit calls it before its
/// first write, so a refusal never leaves only some profiles changed.
pub fn check_sample_owners(lib: &Library, meeting: &Meeting) -> Result<()> {
    check_voiceprint_owners(lib, sample_owners(meeting))
}

fn sample_owners(meeting: &Meeting) -> impl Iterator<Item = &PersonId> {
    let lines = meeting
        .utterance_people
        .iter()
        .filter(|line| line.live_decision.is_none())
        .map(|line| &line.person_id);
    let live = meeting
        .speakers
        .iter()
        .filter_map(|s| s.live_promotion.as_ref().map(|p| &p.person_id));
    let auto = meeting.speakers.iter().filter_map(auto_person);
    lines.chain(live).chain(auto)
}

/// Full analysis replaces the old speakers, including their voice evidence.
/// Check the profiles needed to rebuild a caption challenge before that
/// checkpoint, including the samples the tolerant loader would skip.
pub fn check_reprocess_owners(lib: &Library, meeting: &Meeting, model: &str) -> Result<()> {
    let candidates: BTreeSet<_> = meeting
        .speakers
        .iter()
        .filter_map(Speaker::caption_voice)
        .collect();
    let owners: BTreeSet<_> = sample_owners(meeting)
        .chain(candidates.iter().copied())
        .collect();
    for person in owners {
        let prints = lib.load_own_voiceprints(person)?;
        if !candidates.contains(person) {
            continue;
        }
        match lib.load_person(person) {
            Ok(_) => {}
            Err(Error::NotFound(_)) => continue,
            Err(error) => return Err(error),
        }
        for sample in prints.embeddings.iter().filter(|v| v.model == model) {
            required_voice_sample(sample)?;
        }
    }
    Ok(())
}

fn required_voice_sample(sample: &Voiceprint) -> Result<Vec<f32>> {
    identity::usable_vector(&sample.vector_b64, sample.dim)?
        .ok_or_else(|| Error::Schema("unusable voice sample".into()))
}

/// Checks the voice files that naming `speaker` takes samples out of
/// ([`name_speaker`]), for a caller that saves something else first.
pub fn check_replaced_owners(lib: &Library, meeting: &Meeting, speaker: SpeakerId) -> Result<()> {
    let group = review::shown_group(meeting, effective_speaker(meeting, speaker));
    let speakers = group.iter().filter_map(|id| meeting.speaker(*id));
    check_voiceprint_owners(lib, speakers.filter_map(Speaker::named_person))
}

fn check_voiceprint_owners<'a>(
    lib: &Library,
    people: impl IntoIterator<Item = &'a PersonId>,
) -> Result<()> {
    for person in people.into_iter().collect::<BTreeSet<_>>() {
        lib.load_own_voiceprints(person)?;
    }
    Ok(())
}

/// Observed on-disk candidate snapshot of a source meeting consulted while
/// validating `Captions` / `UiActivity` voiceprints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaderSourceSnapshot {
    /// Every candidate folder matching the meeting ID and the `meeting.json`
    /// file version observed there (`None` only when `meeting.json` is absent).
    candidates: Vec<(PathBuf, Option<crate::cleanup::FileVersion>)>,
}

/// Returns `Some(None)` only when `path` is strictly `NotFound`,
/// `Some(Some(version))` for a regular file whose `FileVersion` could be read,
/// and `None` for symlinks (including dangling symlinks), directories, or
/// inspection/open errors — ensuring ambiguous candidates never cache.
fn regular_file_version(path: &Path) -> Option<Option<crate::cleanup::FileVersion>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let file = std::fs::File::open(path).ok()?;
            let version = crate::cleanup::FileVersion::from_file(&file).ok()?;
            Some(Some(version))
        }
        Ok(_) => None,
        Err(e) if e.kind() == ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

fn snapshot_candidate_dirs<'a>(
    dirs: impl IntoIterator<Item = &'a Path>,
) -> Option<ReaderSourceSnapshot> {
    let mut candidates = Vec::new();
    for dir in dirs {
        let ver = regular_file_version(&dir.join(paths::MEETING_JSON))?;
        candidates.push((dir.to_path_buf(), ver));
    }
    Some(ReaderSourceSnapshot { candidates })
}

/// [`PeopleSamples`] paired with bracketed source-meeting stamps for any
/// reader-derived (`Captions`/`UiActivity`) voiceprints so cross-batch caches
/// invalidate whenever a referenced source meeting is edited, restored,
/// duplicated, or removed even if `people/*/voiceprints.json` is unchanged.
pub struct TrackedPeopleSamples {
    pub samples: PeopleSamples,
    pub reader_sources: Vec<(MeetingId, ReaderSourceSnapshot)>,
    pub cacheable: bool,
    pub degraded: bool,
}

impl TrackedPeopleSamples {
    /// Checks whether every recorded reader-evidence source meeting still has
    /// the exact same candidate folders and `meeting.json` file versions,
    /// using at most one directory scan total and zero `meeting.json` parses.
    pub fn reader_sources_current(&self, lib: &Library) -> bool {
        if !self.cacheable || self.degraded {
            return false;
        }
        if self.reader_sources.is_empty() {
            return true;
        }
        let Ok(lookup) = lib.meeting_lookup_tolerant() else {
            return false;
        };
        if lookup.has_skipped_error() {
            return false;
        }
        for (meeting_id, expected) in &self.reader_sources {
            let Some(current) = snapshot_candidate_dirs(lookup.candidate_dirs(meeting_id)) else {
                return false;
            };
            if current != *expected {
                return false;
            }
        }
        true
    }

    /// Updates the stored snapshot for `meeting_id` after the caller itself
    /// published that meeting under the write lock, so a sweep's own writes do
    /// not trigger a reload that would feed new weak samples into later targets.
    pub fn refresh_reader_source(&mut self, lib: &Library, meeting_id: &MeetingId) {
        let Some(slot) = self
            .reader_sources
            .iter_mut()
            .find(|(id, _)| id == meeting_id)
        else {
            return;
        };
        let Ok(lookup) = lib.meeting_lookup_tolerant() else {
            self.cacheable = false;
            return;
        };
        if lookup.has_skipped_error() {
            self.cacheable = false;
            return;
        }
        match snapshot_candidate_dirs(lookup.candidate_dirs(meeting_id)) {
            Some(snapshot) => slot.1 = snapshot,
            None => self.cacheable = false,
        }
    }

    /// Marks this loaded snapshot degraded and non-cacheable (for example when
    /// a fingerprint pre-check hit an unreadable `person.md` or `voiceprints.json`).
    pub fn mark_degraded(&mut self) {
        self.degraded = true;
        self.cacheable = false;
        self.samples.degraded = true;
    }
}

/// Every person's stored samples for embedding `model` (confirmed and weak);
/// people without samples for that model are left out. A stored sample
/// that is not a finite vector or cannot be decoded is skipped: it never ranks
/// or names anyone ([`identity_check`] reports it, [`repair_identity_with_search`]
/// removes it). A profile whose `voiceprints.json` cannot be read or whose
/// embedded owner does not match its folder is logged and skipped so one
/// damaged file cannot block identification for the rest of the library.
pub fn load_person_samples(lib: &Library, model: &str) -> Result<PeopleSamples> {
    load_person_samples_inner(lib, model, None, false, false).map(|tracked| tracked.samples)
}

/// Benchmark pool without samples of the evaluated audio, including
/// standalone enrollments with no meeting ID. Filter before decoding so
/// normal identity resolution needs no additional per-sample metadata.
pub fn load_person_samples_excluding_audio(
    lib: &Library,
    model: &str,
    hashes: &[String],
) -> Result<PeopleSamples> {
    let mut load = |id: &PersonId| {
        let mut prints = lib.load_voiceprints(id)?;
        prints.embeddings.retain(|vp| {
            vp.source
                .sha256
                .as_ref()
                .is_none_or(|hash| !hashes.contains(hash))
        });
        Ok(prints)
    };
    load_person_samples_from(lib, model, None, false, false, None, &mut load)
        .map(|tracked| tracked.samples)
}

/// Strict variant of [`load_person_samples`] for background re-resolution
/// sweeps that could withdraw existing automatic names: fails on an unreadable
/// `voiceprints.json`, an owner mismatch, or an undecodable sample rather than
/// scoring against an incomplete pool.
pub fn load_person_samples_strict(lib: &Library, model: &str) -> Result<PeopleSamples> {
    load_person_samples_inner(lib, model, None, false, true).map(|tracked| tracked.samples)
}

/// Like [`load_person_samples_strict`], also recording bracketed source-meeting
/// stamps for any `Captions`/`UiActivity` voiceprints so multi-turn re-resolve
/// sweeps invalidate if a source meeting is edited without touching voice files.
pub fn load_person_samples_strict_tracked(
    lib: &Library,
    model: &str,
) -> Result<TrackedPeopleSamples> {
    load_person_samples_inner(lib, model, None, true, true)
}

/// Like [`load_person_samples`], validating `Captions`/`UiActivity`
/// voiceprints for `current` against that in-memory [`Meeting`] instead of
/// reading `meeting.json` from disk.
pub fn load_person_samples_with_meeting(
    lib: &Library,
    model: &str,
    current: Option<&Meeting>,
) -> Result<PeopleSamples> {
    load_person_samples_inner(lib, model, current, false, false).map(|tracked| tracked.samples)
}

/// Like [`load_person_samples`], also returning bracketed source-meeting stamps
/// for any `Captions`/`UiActivity` voiceprints checked during the load using
/// the same single directory scan and at most one `meeting.json` parse per
/// distinct source meeting.
pub fn load_person_samples_tracked(lib: &Library, model: &str) -> Result<TrackedPeopleSamples> {
    load_person_samples_inner(lib, model, None, true, false)
}

fn load_person_samples_inner(
    lib: &Library,
    model: &str,
    current: Option<&Meeting>,
    track_sources: bool,
    strict: bool,
) -> Result<TrackedPeopleSamples> {
    load_person_samples_from(
        lib,
        model,
        current,
        track_sources,
        strict,
        None,
        &mut |id| lib.load_voiceprints(id),
    )
}

fn load_person_samples_from(
    lib: &Library,
    model: &str,
    current: Option<&Meeting>,
    track_sources: bool,
    strict: bool,
    mut preview: Option<&mut SamplePreview>,
    load: &mut dyn FnMut(&PersonId) -> Result<Voiceprints>,
) -> Result<TrackedPeopleSamples> {
    struct LoadedProfile {
        person_id: PersonId,
        vps: Voiceprints,
    }

    let (people, skipped_people) = lib.list_people_with_skipped()?;
    let mut out = PeopleSamples::default();
    for s in &skipped_people {
        let person = s
            .path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        tracing::warn!(person, "skipping unreadable person file");
        if let Ok(id) = PersonId::parse(person) {
            out.unreadable.insert(id);
        }
    }
    let mut profiles: Vec<LoadedProfile> = Vec::new();
    let mut reader_checks: BTreeMap<MeetingId, Vec<(usize, usize)>> = BTreeMap::new();
    let mut allowed_reader = HashSet::new();
    let mut degraded = !skipped_people.is_empty();
    for person in people {
        let mut vps = match load(&person.id) {
            Ok(vps) => vps,
            Err(error) if !strict => {
                tracing::warn!(
                    person = %person.id,
                    code = error.code(),
                    "skipping unreadable voiceprints profile"
                );
                out.unreadable.insert(person.id);
                degraded = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        if strict {
            validate_voiceprints_owner(&person.id, &vps)?;
        } else if !voiceprints_match(&person.id, &vps) {
            out.unreadable.insert(person.id);
            degraded = true;
            continue;
        }
        vps.embeddings.retain(|vp| vp.model == model);
        if vps.embeddings.is_empty() {
            continue;
        }
        let profile_idx = profiles.len();
        for (vp_idx, vp) in vps.embeddings.iter().enumerate() {
            if matches!(
                vp.source.kind,
                VoiceprintKind::Captions | VoiceprintKind::UiActivity
            ) && let Some(id) = &vp.source.meeting_id
            {
                if let Some(preview) = preview.as_deref_mut() {
                    if let Some(valid) = preview.checked.get(id) {
                        if valid
                            .get(&person.id)
                            .is_some_and(|sources| sources.contains(&vp.source))
                        {
                            allowed_reader.insert((profile_idx, vp_idx));
                        }
                        continue;
                    }
                    preview
                        .owners
                        .entry(id.clone())
                        .or_default()
                        .insert(person.id.clone());
                }
                reader_checks
                    .entry(id.clone())
                    .or_default()
                    .push((profile_idx, vp_idx));
            }
        }
        profiles.push(LoadedProfile {
            person_id: person.id,
            vps,
        });
    }

    // Validate reader-derived voiceprints grouped by source meeting so each
    // referenced canonical meeting is parsed at most once (without words) and
    // dropped immediately before loading the next meeting, keeping RAM bounded.
    let mut reader_sources: Vec<(MeetingId, ReaderSourceSnapshot)> = if track_sources {
        Vec::with_capacity(reader_checks.len())
    } else {
        Vec::new()
    };
    let mut cacheable = track_sources && !degraded;
    let mut validate_reader_samples = |meeting: &Meeting, refs: Vec<(usize, usize)>| {
        let evidence = UserSpeakerEvidence::of(meeting);
        for (profile_idx, vp_idx) in refs {
            let profile = &profiles[profile_idx];
            let vp = &profile.vps.embeddings[vp_idx];
            if evidence.allows_voiceprint(meeting, vp, &profile.person_id) {
                allowed_reader.insert((profile_idx, vp_idx));
            }
        }
    };
    if let Some(meeting) = current
        && let Some(refs) = reader_checks.remove(&meeting.id)
    {
        validate_reader_samples(meeting, refs);
    }
    if !reader_checks.is_empty() {
        let lookup = lib.meeting_lookup_tolerant().ok();
        if lookup.as_ref().is_none_or(|l| l.has_skipped_error()) {
            cacheable = false;
        }
        for (meeting_id, refs) in reader_checks {
            let before = track_sources
                .then(|| {
                    lookup
                        .as_ref()
                        .and_then(|l| snapshot_candidate_dirs(l.candidate_dirs(&meeting_id)))
                })
                .flatten();
            let found = lookup.as_ref().map(|l| l.find_without_words(&meeting_id));
            if track_sources {
                let after = lookup
                    .as_ref()
                    .and_then(|l| snapshot_candidate_dirs(l.candidate_dirs(&meeting_id)));
                match (before, after, &found) {
                    (Some(b), Some(a), Some(Ok((dir, _))))
                        if b == a
                            && b.candidates
                                .iter()
                                .any(|(cand, ver)| cand == dir && ver.is_some()) =>
                    {
                        reader_sources.push((meeting_id.clone(), b));
                    }
                    (Some(b), Some(a), Some(Err(Error::NotFound(_))))
                        if b == a && b.candidates.iter().all(|(_, ver)| ver.is_none()) =>
                    {
                        reader_sources.push((meeting_id.clone(), b));
                    }
                    _ => {
                        cacheable = false;
                    }
                }
            }
            let Some(Ok((_, meeting))) = found else {
                continue;
            };
            validate_reader_samples(&meeting, refs);
        }
    }

    for (profile_idx, profile) in profiles.into_iter().enumerate() {
        let mut samples = PersonSamples {
            person_id: profile.person_id,
            confirmed: Vec::new(),
            weak: Vec::new(),
        };
        let mut confirmed_norms = Vec::new();
        let mut weak_norms = Vec::new();
        let mut auto_meeting = Vec::new();
        let mut confirmed_origin = Vec::new();
        let mut weak_meeting = Vec::new();
        let mut weak_auto_keys = Vec::new();
        for (vp_idx, vp) in profile.vps.embeddings.iter().enumerate() {
            // A profile may have been unreadable when a split, merge or
            // replay moved the audio. Check its reader evidence against
            // the published meeting even when the automatic name is gone.
            if matches!(
                vp.source.kind,
                VoiceprintKind::Captions | VoiceprintKind::UiActivity
            ) && vp.source.meeting_id.is_some()
                && !allowed_reader.contains(&(profile_idx, vp_idx))
            {
                continue;
            }
            let v = match required_voice_sample(vp) {
                Ok(v) => v,
                Err(error) if !strict => {
                    tracing::warn!(
                        person = %samples.person_id,
                        code = error.code(),
                        "skipping unreadable voice sample"
                    );
                    out.unreadable.insert(samples.person_id.clone());
                    degraded = true;
                    cacheable = false;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let norm = identity::norm_sq_f64(&v).sqrt();
            match vp.strength {
                Strength::Confirmed => {
                    samples.confirmed.push(v);
                    confirmed_norms.push(norm);
                    confirmed_origin.push(ConfirmedOrigin {
                        meeting: vp.source.meeting_id.clone(),
                        exclude_from_own_meeting: vp.source.exclude_from_own_meeting(),
                    });
                }
                Strength::Weak => {
                    samples.weak.push(v);
                    weak_norms.push(norm);
                    weak_meeting.push(vp.source.meeting_id.clone());
                    weak_auto_keys.push(WeakAutoKey::of_voiceprint(vp));
                    auto_meeting.push(
                        matches!(
                            vp.source.kind,
                            VoiceprintKind::Auto
                                | VoiceprintKind::Captions
                                | VoiceprintKind::UiActivity
                        )
                        .then(|| vp.source.meeting_id.clone())
                        .flatten(),
                    );
                }
            }
        }
        if !samples.confirmed.is_empty() || !samples.weak.is_empty() {
            out.people.push(samples);
            out.confirmed_norms.push(confirmed_norms);
            out.weak_norms.push(weak_norms);
            out.weak_auto_meeting.push(auto_meeting);
            out.confirmed_origin.push(confirmed_origin);
            out.weak_meeting.push(weak_meeting);
            out.weak_auto_keys.push(weak_auto_keys);
        }
    }
    out.degraded = degraded;
    Ok(TrackedPeopleSamples {
        samples: out,
        reader_sources,
        cacheable: cacheable && !degraded,
        degraded,
    })
}

// ---- resolution helpers (shared with the pipeline) ----

/// Writes `res` onto a speaker that is not `confirmed` (confirmed speakers
/// are left alone). Returns whether the speaker changed.
pub fn apply_resolution(speaker: &mut Speaker, res: &Resolution) -> bool {
    if speaker.assignment == Assignment::Confirmed {
        return false;
    }
    let before = speaker.clone();
    speaker.live_suggestion_lines = None;
    // Rejecting one candidate can select another before caption replay.
    // Keep automatic replacements pending until the caption agrees. A
    // lower score for the original voice does not settle the dispute,
    // but an unrelated weak suggestion cannot veto a caption.
    // A previous disagreement between two readers did not dispute a
    // voice. Check a fresh voice match against the current caption.
    let disputed = before.has_caption_dispute()
        && before.assignment == Assignment::Suggested
        && (res.assignment == Assignment::Auto
            || (res.assignment == Assignment::Suggested
                && before.suggestion.as_ref().map(|s| &s.person_id) == res.person_id.as_ref()));
    speaker.caption_review = disputed.then_some(schema::CaptionReview::Disputed);
    let assignment = if disputed {
        Assignment::Suggested
    } else {
        res.assignment
    };
    match (assignment, &res.person_id) {
        (Assignment::Auto, Some(p)) => {
            speaker.person_id = Some(p.clone());
            speaker.assignment = Assignment::Auto;
            speaker.auto_source = Some(crate::schema::AutoNameSource::Voice);
            speaker.suggestion = None;
        }
        (Assignment::Suggested, Some(p)) => {
            speaker.person_id = None;
            speaker.assignment = Assignment::Suggested;
            speaker.auto_source = Some(crate::schema::AutoNameSource::Voice);
            speaker.suggestion = Some(Suggestion {
                person_id: p.clone(),
                score: res.score.unwrap_or(0.0),
            });
        }
        _ => {
            speaker.person_id = None;
            speaker.assignment = Assignment::None;
            speaker.auto_source = None;
            speaker.suggestion = None;
        }
    }
    speaker.score = res.score;
    *speaker != before
}

/// Returns whether a new automatic match must wait for caption replay.
fn apply_guarded_resolution(
    meeting: &mut Meeting,
    id: SpeakerId,
    evidence: &UserSpeakerEvidence,
    mut res: Resolution,
    degraded: bool,
    pending_captions: bool,
) -> bool {
    // Both gates withhold a new automatic name. When captions will be
    // checked, retain the automatic threshold result as Pending instead
    // of losing the distinction from a genuinely weak suggestion.
    if degraded && !pending_captions {
        res = apply_degraded_policy(res, true, meeting.speaker(id).and_then(auto_person));
    }
    let candidate = if res.assignment == Assignment::Auto {
        res.person_id.as_ref()
    } else {
        meeting.speaker(id).and_then(|speaker| {
            auto_person(speaker).or_else(|| {
                speaker
                    .identity_conflict
                    .as_ref()
                    .and_then(|conflict| conflict.candidate.as_ref())
            })
        })
    };
    let conflict = evidence.conflict(meeting, id, candidate);
    let has_live = evidence.has_live_line(id);
    let speaker = meeting
        .speaker_mut(id)
        .expect("resolving an existing speaker");
    let blocked = conflict.is_some() || (has_live && res.assignment == Assignment::Auto);
    let deferred = !blocked && pending_captions && res.assignment == Assignment::Auto;
    if blocked {
        apply_resolution(speaker, &Resolution::none());
    } else {
        // A rejection (including a group member's) can pick a new voice
        // outside normal caption replay. Defer teaching until rechecked.
        // An existing dispute must carry over to an automatic replacement.
        if deferred && !speaker.has_caption_dispute() {
            res.assignment = Assignment::Suggested;
            apply_resolution(speaker, &res);
            speaker.caption_review = Some(schema::CaptionReview::Pending);
        } else {
            apply_resolution(speaker, &res);
        }
    }
    speaker.identity_conflict = conflict;
    deferred
}

fn speaker_centroid(meeting: &Meeting, id: SpeakerId, model: &str) -> Result<Option<Vec<f32>>> {
    match meeting
        .speaker(id)
        .and_then(|s| s.centroid.as_ref())
        .filter(|c| c.model == model)
    {
        Some(c) => identity::usable_vector(&c.vector_b64, c.dim),
        None => Ok(None),
    }
}

/// Suppresses new or replacement automatic promotions when the voice pool is
/// degraded (downgrading to `Suggested` so a missing competitor cannot turn an
/// uncertain match into a saved auto-name or weak sample).
fn apply_degraded_policy(
    mut res: Resolution,
    degraded: bool,
    current_auto: Option<&PersonId>,
) -> Resolution {
    if degraded && res.assignment == Assignment::Auto && res.person_id.as_ref() != current_auto {
        res.assignment = Assignment::Suggested;
    }
    res
}

/// Resolves `centroid` against `pool` with the same degraded-pool promotion
/// gate used when publishing meetings (downgrading new automatic matches to
/// `Suggested` when any profile or sample was skipped during loading).
pub fn resolve_voice_in_pool(
    centroid: &[f32],
    pool: &PeopleSamples,
    thresholds: Option<&Thresholds>,
) -> Resolution {
    apply_degraded_policy(
        identity::resolve_voice(centroid, pool.all(), &[], thresholds, None, None),
        pool.is_degraded(),
        None,
    )
}

/// Decodes `speaker_id`'s `model` centroid, resolves it against `load` (or
/// [`Resolution::none`] when it has no usable centroid), and applies the
/// guarded resolution to `meeting`.
fn resolve_voice_of(
    lib: &Library,
    meeting: &mut Meeting,
    speaker_id: SpeakerId,
    model: &str,
    rejected: &[PersonId],
    thresholds: Option<&Thresholds>,
    load: impl FnOnce(&Meeting) -> Result<(PeopleSamples, BTreeSet<PersonId>)>,
) -> Result<()> {
    let (res, degraded) = match speaker_centroid(meeting, speaker_id, model)? {
        Some(c) => {
            let (people, roster) = load(meeting)?;
            (
                identity::resolve_voice_entries(
                    &c,
                    people.for_meeting_entries(&meeting.id),
                    rejected,
                    thresholds,
                    Some(&roster),
                    None,
                ),
                people.is_degraded(),
            )
        }
        None => (Resolution::none(), false),
    };
    let evidence = UserSpeakerEvidence::of(meeting);
    let pending = res.assignment == Assignment::Auto && has_saved_captions(lib, &meeting.id)?;
    apply_guarded_resolution(meeting, speaker_id, &evidence, res, degraded, pending);
    Ok(())
}

/// A saved or unreadable caption sidecar may require a replay before naming.
pub fn has_saved_captions(lib: &Library, meeting_id: &MeetingId) -> Result<bool> {
    let dir = lib.meeting_dir(meeting_id)?;
    Ok(crate::cleanup::present_or_unknown(
        &dir.join("captions.jsonl"),
    ))
}

fn caption_separation(speaker_id: SpeakerId, kept: SpeakerId, person_id: &PersonId) -> Separation {
    Separation {
        speaker_id,
        kept,
        reason: SeparationReason::Captions,
        person_id: person_id.clone(),
        message: format!(
            "{speaker_id} was named {person_id} by the meeting captions; it was separated — name \
             it separately if the captions are wrong"
        ),
    }
}

/// Clear an automatic assignment the user's lines contradict, including a
/// mic assignment made by segment-level verification without a centroid.
pub fn guard_automatic_names(meeting: &mut Meeting) -> Vec<SpeakerChange> {
    guard_automatic_names_after(meeting, None)
}

/// During replay, limit the check to speakers whose line evidence changed.
fn guard_automatic_names_after(
    meeting: &mut Meeting,
    previous: Option<&UserSpeakerEvidence>,
) -> Vec<SpeakerChange> {
    let evidence = UserSpeakerEvidence::of(meeting);
    let decisions: Vec<_> = effective_speakers(meeting)
        .filter(|speaker| speaker.assignment != Assignment::Confirmed)
        .filter(|sp| previous.is_none_or(|old| old.lines(sp.id) != evidence.lines(sp.id)))
        .map(|speaker| {
            let candidate = auto_person(speaker).or_else(|| {
                speaker
                    .identity_conflict
                    .as_ref()
                    .and_then(|c| c.candidate.as_ref())
            });
            let lines = evidence.lines(speaker.id);
            let caption = speaker
                .identity_conflict
                .as_ref()
                .and_then(|c| c.unlinked_caption.as_ref());
            let conflict = if let Some(caption) =
                caption.filter(|_| candidate.is_none() && !lines.is_empty())
            {
                Some(IdentityConflict {
                    candidate: None,
                    lines: lines.to_vec(),
                    rejected: false,
                    unlinked_caption: Some(caption.clone()),
                })
            } else {
                evidence.conflict(meeting, speaker.id, candidate)
            };
            (speaker.id, conflict)
        })
        .collect();
    let mut changes = Vec::new();
    for (id, conflict) in decisions {
        let speaker = meeting.speaker_mut(id).expect("existing speaker");
        let before = SpeakerState::of(speaker);
        if conflict.is_some()
            || (before.assignment == Assignment::Auto && evidence.has_live_line(id))
        {
            apply_resolution(speaker, &Resolution::none());
        }
        speaker.identity_conflict = conflict;
        let after = SpeakerState::of(speaker);
        if before != after {
            changes.push(SpeakerChange {
                meeting_id: meeting.id.clone(),
                speaker_id: id,
                before,
                after,
            });
        }
    }
    changes
}

/// The person `speaker` is auto-named as, if it is: the name
/// [`identity::resolve_voice`] keeps while the ordinary resolution agrees.
pub fn auto_person(speaker: &Speaker) -> Option<&PersonId> {
    match speaker.assignment {
        Assignment::Auto => speaker.person_id.as_ref(),
        _ => None,
    }
}

/// Re-resolves every speaker of `meeting` that is not `confirmed`, not a
/// grouped member (frozen while grouped) and has a centroid of `model`,
/// against `people` (samples of `model`, minus this meeting's `auto`
/// samples), honouring each speaker's rejections, with the publication
/// policy of [`identity::resolve_voice`] (a new or replacement automatic
/// name needs the confirmed samples to agree). Pure: the caller saves the
/// meeting and passes the changes to [`sync_weak_samples`].
pub fn resolve_meeting(
    meeting: &mut Meeting,
    model: &str,
    people: &PeopleSamples,
    thresholds: Option<&Thresholds>,
    roster: Option<&BTreeSet<PersonId>>,
) -> Result<Vec<SpeakerChange>> {
    resolve_meeting_for_publication(meeting, model, people, thresholds, roster, false)
}

/// Like [`resolve_meeting`], retaining strong but degraded matches for
/// comparison when the caller will also check caption evidence.
pub fn resolve_meeting_for_publication(
    meeting: &mut Meeting,
    model: &str,
    people: &PeopleSamples,
    thresholds: Option<&Thresholds>,
    roster: Option<&BTreeSet<PersonId>>,
    check_captions: bool,
) -> Result<Vec<SpeakerChange>> {
    let meeting_id = meeting.id.clone();
    resolve_meeting_with_filter(
        meeting,
        model,
        people,
        SampleFilter::ForMeeting(&meeting_id),
        thresholds,
        roster,
        check_captions,
    )
}

/// [`resolve_meeting`] excluding all samples (confirmed and weak) sourced from
/// any meeting in `exclude_meetings`, without cloning the sample corpus.
pub fn resolve_meeting_excluding(
    meeting: &mut Meeting,
    model: &str,
    people: &PeopleSamples,
    exclude_meetings: &[MeetingId],
    thresholds: Option<&Thresholds>,
    roster: Option<&BTreeSet<PersonId>>,
) -> Result<Vec<SpeakerChange>> {
    resolve_meeting_with_filter(
        meeting,
        model,
        people,
        SampleFilter::ForBenchmark(exclude_meetings),
        thresholds,
        roster,
        false,
    )
}

fn resolve_meeting_with_filter(
    meeting: &mut Meeting,
    model: &str,
    people: &PeopleSamples,
    filter: SampleFilter<'_>,
    thresholds: Option<&Thresholds>,
    roster: Option<&BTreeSet<PersonId>>,
    check_captions: bool,
) -> Result<Vec<SpeakerChange>> {
    let pool = people.filtered_entries(filter);
    let frozen: BTreeSet<SpeakerId> = meeting
        .speaker_groups
        .iter()
        .flat_map(|g| g.members.iter().copied())
        .collect();
    // A kept speaker is never named as someone a member rejected.
    let group_rejections: BTreeMap<SpeakerId, Vec<PersonId>> = meeting
        .speaker_groups
        .iter()
        .map(|g| (g.kept, effective_rejections(meeting, g.kept)))
        .collect();
    let mut changes = Vec::new();
    let evidence = UserSpeakerEvidence::of(meeting);
    let ids: Vec<_> = meeting.speakers.iter().map(|s| s.id).collect();
    for id in ids {
        let s = meeting.speaker(id).expect("existing speaker");
        if s.assignment == Assignment::Confirmed || frozen.contains(&s.id) {
            continue;
        }
        // An incomplete voice pool cannot settle an earlier automatic
        // match. Preserve the candidate for caption replay, just as when
        // the model has no matching vector. Explicit edits still win.
        if let Some(candidate) = people.retained_caption_voice(s, check_captions)
            && !evidence.has_live_line(id)
            && evidence.conflict(meeting, id, Some(candidate)).is_none()
        {
            continue;
        }
        let Some(c) = s.centroid.as_ref().filter(|c| c.model == model) else {
            continue;
        };
        // An unusable (non-finite) centroid is no centroid: left as is.
        let Some(centroid) = identity::usable_vector(&c.vector_b64, c.dim)? else {
            continue;
        };
        let res = identity::resolve_voice_entries(
            &centroid,
            pool.clone(),
            group_rejections
                .get(&s.id)
                .unwrap_or(&s.rejected_person_ids),
            thresholds,
            roster,
            auto_person(s),
        );
        let pending =
            check_captions && people.is_degraded() && res.person_id.as_ref() != auto_person(s);
        let before = SpeakerState::of(s);
        apply_guarded_resolution(meeting, id, &evidence, res, people.is_degraded(), pending);
        let after = SpeakerState::of(meeting.speaker(id).expect("existing speaker"));
        if before.assignment != after.assignment || before.person_id != after.person_id {
            changes.push(SpeakerChange {
                meeting_id: meeting.id.clone(),
                speaker_id: id,
                before,
                after,
            });
        }
    }
    Ok(changes)
}

/// Re-resolves, honouring [`effective_rejections`], every unconfirmed kept
/// speaker of `meeting`'s groups that is named or suggested as a person one
/// of its members rejected: publishing paths group after resolution, so a
/// fresh group's kept speaker never stays named against a member's
/// rejection. Other speakers are left as they are. Pure, like
/// [`resolve_meeting`]. The caller syncs the changes and queues a recheck
/// of the published revision if a replacement is waiting on captions.
pub fn resolve_rejected_kept(
    meeting: &mut Meeting,
    model: &str,
    people: &PeopleSamples,
    thresholds: Option<&Thresholds>,
    roster: Option<&BTreeSet<PersonId>>,
    pending_captions: bool,
) -> Result<(Vec<SpeakerChange>, bool)> {
    let meeting_id = meeting.id.clone();
    let pool = people.for_meeting_entries(&meeting_id);
    let kept: Vec<(SpeakerId, Vec<PersonId>)> = meeting
        .speaker_groups
        .iter()
        .map(|g| (g.kept, effective_rejections(meeting, g.kept)))
        .collect();
    let mut changes = Vec::new();
    let mut recheck = false;
    let evidence = UserSpeakerEvidence::of(meeting);
    for (id, rejected) in kept {
        let Some(s) = meeting.speaker(id) else {
            continue;
        };
        let before = SpeakerState::of(s);
        if s.assignment == Assignment::Confirmed
            || !before
                .person_id
                .as_ref()
                .is_some_and(|p| rejected.contains(p))
        {
            continue;
        }
        let res = match speaker_centroid(meeting, id, model)? {
            // Its current person is rejected: any name it gets is new.
            Some(c) => identity::resolve_voice_entries(
                &c,
                pool.clone(),
                &rejected,
                thresholds,
                roster,
                None,
            ),
            None => Resolution::none(),
        };
        recheck |= apply_guarded_resolution(
            meeting,
            id,
            &evidence,
            res,
            people.is_degraded(),
            pending_captions,
        );
        let after = SpeakerState::of(meeting.speaker(id).expect("existing speaker"));
        changes.push(SpeakerChange {
            meeting_id: meeting.id.clone(),
            speaker_id: id,
            before,
            after,
        });
    }
    Ok((changes, recheck))
}

/// Folds `later` changes into `changes`: a speaker changed twice keeps its
/// first `before` and its last `after`, so [`sync_weak_samples`] sees one
/// change per speaker.
pub fn merge_changes(changes: &mut Vec<SpeakerChange>, later: Vec<SpeakerChange>) {
    for c in later {
        match changes
            .iter_mut()
            .find(|e| e.meeting_id == c.meeting_id && e.speaker_id == c.speaker_id)
        {
            Some(e) => e.after = c.after,
            None => changes.push(c),
        }
    }
}

/// One person whose stored voice is close to a speaker's ([`voice_matches`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct VoiceMatch {
    pub person_id: PersonId,
    /// Raw similarity (design §6.4 [`identity::score`]), not a probability.
    pub score: f32,
    /// Only on the first match: what [`identity::resolve_voice`] would
    /// auto-name, the publication policy (a new automatic name needs the
    /// confirmed samples to agree), judged on every candidate (not only the
    /// returned ones). Always `false` without thresholds.
    pub likely: bool,
    /// The speaker is currently auto-named or suggested as this person.
    pub current_suggestion: bool,
}

/// The people closest to the voice of speaker `speaker_id` as shown in
/// `meeting` (a grouped member is shown as, and matched for, its group's
/// kept speaker), best first, at most `limit`, in [`identity::rank`] order
/// (the order [`identity::resolve_voice`] picks from). An unconfirmed
/// speaker is matched against the pool [`resolve_meeting`] uses; a
/// confirmed one against everyone's samples except those from this
/// meeting, so it never matches its own samples. People in its
/// [`effective_rejections`] (its own and, for a group, every member's) are
/// left out, exactly as resolution leaves them out; no centroid of `model`
/// → empty. Scores are raw similarities, never probabilities.
pub fn voice_matches(
    people: &PeopleSamples,
    meeting: &Meeting,
    speaker_id: SpeakerId,
    roster: Option<&BTreeSet<PersonId>>,
    thresholds: Option<&Thresholds>,
    model: &str,
    limit: usize,
) -> Result<Vec<VoiceMatch>> {
    if meeting.speaker(speaker_id).is_none() {
        return Err(speaker_not_found(&meeting.id, speaker_id));
    }
    let shown = effective_speaker(meeting, speaker_id);
    let speaker = meeting
        .speaker(shown)
        .ok_or_else(|| speaker_not_found(&meeting.id, shown))?;
    let Some(c) = speaker.centroid.as_ref().filter(|c| c.model == model) else {
        return Ok(Vec::new());
    };
    let Some(centroid) = identity::usable_vector(&c.vector_b64, c.dim)? else {
        return Ok(Vec::new());
    };
    let confirmed = speaker.assignment == Assignment::Confirmed;
    let rejected = effective_rejections(meeting, shown);
    let filter = if confirmed {
        SampleFilter::ForBenchmark(std::slice::from_ref(&meeting.id))
    } else {
        SampleFilter::ForMeeting(&meeting.id)
    };
    let pool = people.filtered_entries(filter);
    let ranked = identity::rank_entries(&centroid, pool.clone(), &rejected, roster, thresholds);
    let likely = apply_degraded_policy(
        identity::resolve_voice_with_ranked(
            &centroid,
            &ranked,
            pool,
            &rejected,
            thresholds,
            roster,
            auto_person(speaker),
        ),
        people.is_degraded(),
        auto_person(speaker),
    )
    .assignment
        == Assignment::Auto;
    let current = SpeakerState::of(speaker);
    let current = (!confirmed).then_some(current.person_id).flatten();
    Ok(ranked
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(i, r)| VoiceMatch {
            current_suggestion: current.as_ref() == Some(&r.person_id),
            person_id: r.person_id,
            score: r.score,
            likely: i == 0 && likely,
        })
        .collect())
}

fn centroid_span(meeting: &Meeting, speaker: SpeakerId, c: &schema::Centroid) -> (f64, f64) {
    c.ranges
        .iter()
        .fold(None::<(f64, f64)>, |span, &[a, b]| {
            Some(match span {
                None => (f64::from(a), f64::from(b)),
                Some((start, end)) => (start.min(f64::from(a)), end.max(f64::from(b))),
            })
        })
        .unwrap_or_else(|| speaker_span(meeting, speaker))
}

/// Candidate deterministic weak `Auto` sample ID computed strictly from model
/// and timing metadata, without decoding the centroid vector.
pub(super) fn weak_sample_id(
    meeting: &Meeting,
    speaker: SpeakerId,
    person: &PersonId,
) -> Option<String> {
    let c = meeting.speaker(speaker).and_then(|s| s.centroid.as_ref())?;
    let (start, end) = centroid_span(meeting, speaker, c);
    Some(schema::voiceprint_id(
        person,
        &c.model,
        schema::VoiceprintOrigin::of_meeting(meeting),
        start,
        end,
        VoiceprintKind::Auto,
    ))
}

// Activity may teach only the ranges that agreed with the indicator.
// Keep weak_sample itself available for manual confirmation and removal
// of older samples made from the full centroid.
fn learns_auto_centroid(speaker: &Speaker) -> bool {
    speaker.auto_source != Some(schema::AutoNameSource::UiActivity)
}

/// Merge-invariant key for the weak `Auto` sample of `speaker` on `meeting`,
/// computed strictly from model and timing metadata without decoding the
/// centroid vector.
pub fn weak_auto_key(meeting: &Meeting, speaker: SpeakerId) -> Option<WeakAutoKey> {
    let c = meeting
        .speaker(speaker)
        .filter(|s| learns_auto_centroid(s))?
        .centroid
        .as_ref()?;
    let (start, end) = centroid_span(meeting, speaker, c);
    Some(WeakAutoKey {
        meeting_id: meeting.id.clone(),
        speaker_id: Some(speaker),
        speaker_namespace: meeting.speaker_namespace.clone(),
        model: c.model.clone(),
        start_ms: (start * 1000.0).round() as i64,
        end_ms: (end * 1000.0).round() as i64,
    })
}

/// The weak sample an auto-name adds: the centroid and its exact contributing
/// clean-turn ranges, or the speaker's own segments for an older centroid
/// without ranges (deterministic ID). `None` without a centroid or
/// speaker, or when the centroid is not a finite vector (it never enrolls).
pub fn weak_sample(
    meeting: &Meeting,
    speaker: SpeakerId,
    person: &PersonId,
) -> Result<Option<Voiceprint>> {
    let Some(c) = meeting.speaker(speaker).and_then(|s| s.centroid.as_ref()) else {
        return Ok(None);
    };
    let Some(vector) = identity::usable_vector(&c.vector_b64, c.dim)? else {
        return Ok(None);
    };
    let (start, end) = centroid_span(meeting, speaker, c);
    let mut sample = new_voiceprint(
        person,
        &c.model,
        meeting,
        &vector,
        start,
        end,
        VoiceprintKind::Auto,
        Strength::Weak,
    );
    sample.source.ranges = if c.ranges.is_empty() {
        // An older centroid has no ranges: keep the speaker's own turns, never
        // the span across them, which holds other voices.
        speaker_segments(meeting, speaker)
            .map(|(a, b)| [a as f32, b as f32])
            .collect()
    } else {
        c.ranges.clone()
    };
    sample.source.set_speaker(meeting, speaker);
    Ok(Some(sample))
}

/// The temporary sample used when a manual name precedes turn extraction.
/// The worker and Undo use the same source and ID to identify it.
pub fn confirmation_centroid(
    meeting: &Meeting,
    speaker: SpeakerId,
    person: &PersonId,
) -> Result<Option<Voiceprint>> {
    let Some(mut sample) = weak_sample(meeting, speaker, person)? else {
        return Ok(None);
    };
    sample.source.kind = VoiceprintKind::Confirmation;
    sample.strength = Strength::Confirmed;
    sample.id = sample.source.id_for(
        person,
        &sample.model,
        schema::VoiceprintOrigin::of_meeting(meeting),
    );
    Ok(Some(sample))
}

/// Applies the weak-sample side of `changes` on `meeting`: a speaker that
/// became `auto` (except via UI activity) adds its [`weak_sample`]. One
/// that stopped being `auto` for a person removes it (weak only). Keeps at
/// most [`MAX_WEAK`] weak samples per person and model (newest). Grouped
/// members are frozen: their samples are neither added nor removed.
pub fn sync_weak_samples(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    changes: &[SpeakerChange],
) -> Result<()> {
    stage_weak_samples_with_base(tx.library(), meeting, changes, false, |_| None)?
        .commit(tx, meeting)
}

/// Rechecks can publish replacements after an edit's Undo receipt closed.
/// A deferred promotion or repair can fill free slots but must not evict
/// evidence the receipt cannot restore.
pub fn sync_rechecked_samples(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    changes: &[SpeakerChange],
) -> Result<()> {
    stage_weak_samples_with_base(tx.library(), meeting, changes, true, |_| None)?
        .commit(tx, meeting)
}

/// A disputed voice may have taught both a reader sample and a weak
/// automatic centroid. Withdraw both before any other reader promotion.
/// Preserve explicit confirmations even on the same speech.
pub fn withdraw_disputed_samples(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    people: &[schema::Person],
) -> Result<()> {
    let ids = disputed_speakers(meeting);
    if ids.is_empty() {
        return Ok(());
    }
    stage_disputed_samples(people, disputed_sample(meeting, &ids), |id| {
        transcript_edits::samples_for_edit(tx.library(), meeting, &ids, id)
    })?
    .commit(tx, meeting)
}

/// A library recheck requires a complete pool, including when a dispute
/// withdraws samples from another model.
pub fn withdraw_disputed_samples_strict(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    people: &[schema::Person],
) -> Result<()> {
    let ids = disputed_speakers(meeting);
    if ids.is_empty() {
        return Ok(());
    }
    stage_disputed_samples(people, disputed_sample(meeting, &ids), |id| {
        tx.library().load_voiceprints(id).map(Some)
    })?
    .commit(tx, meeting)
}

fn stage_disputed_samples(
    people: &[schema::Person],
    disputed: impl Fn(&Voiceprint) -> bool,
    load: impl Fn(&PersonId) -> Result<Option<Voiceprints>>,
) -> Result<StagedWeakEdits> {
    let mut staged = StagedWeakEdits::default();
    for person in people {
        let Some(mut vps) = load(&person.id)? else {
            continue;
        };
        if !voiceprints_match(&person.id, &vps) {
            continue;
        }
        let before = vps.embeddings.len();
        vps.embeddings.retain(|print| {
            if disputed(print) {
                staged.conflict_models.insert(print.model.clone());
                return false;
            }
            true
        });
        if vps.embeddings.len() != before {
            staged.updates.insert(person.id.clone(), vps);
        }
    }
    Ok(staged)
}

/// Remember which profiles need a reader check as each meeting is planned.
/// Store the eligible sources instead of keeping transcripts in memory.
#[derive(Default)]
pub struct SamplePreview {
    cacheable: bool,
    owners: HashMap<MeetingId, HashSet<PersonId>>,
    checked: HashMap<MeetingId, HashMap<PersonId, Vec<VoiceprintSource>>>,
}

impl SamplePreview {
    pub fn load(lib: &Library, model: &str) -> Result<(Self, PeopleSamples)> {
        let mut preview = Self::default();
        let pool = load_person_samples_from(
            lib,
            model,
            None,
            true,
            true,
            Some(&mut preview),
            &mut |id| lib.load_voiceprints(id),
        )?;
        preview.cacheable = pool.cacheable;
        Ok((preview, pool.samples))
    }

    fn profile<'a>(
        lib: &Library,
        cache: &'a mut HashMap<PersonId, Voiceprints>,
        id: &PersonId,
    ) -> Result<&'a mut Voiceprints> {
        use std::collections::hash_map::Entry;
        Ok(match cache.entry(id.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(lib.load_own_voiceprints(id)?),
        })
    }

    /// Simulate each publication in the preview cache. A dispute forces an
    /// evidence reload which sees earlier removals and evictions too. As in
    /// execution, the caller excludes this run's own additions after a reload.
    pub fn apply(
        &mut self,
        lib: &Library,
        model: &str,
        before: &Meeting,
        meeting: &Meeting,
        changes: &[SpeakerChange],
        cache: &mut HashMap<PersonId, Voiceprints>,
    ) -> Result<Option<PeopleSamples>> {
        let disputed = disputed_speakers(meeting);
        if !disputed.is_empty() {
            let staged = stage_disputed_samples(
                &lib.list_people()?,
                disputed_sample(meeting, &disputed),
                |id| {
                    cache
                        .get(id)
                        .cloned()
                        .map_or_else(|| lib.load_voiceprints(id), Ok)
                        .map(Some)
                },
            )?;
            cache.extend(staged.updates);
        }
        for old in live_speaker::retracted_promotions(before, meeting) {
            let profile = Self::profile(lib, cache, &old.promotion.person_id)?;
            live_speaker::withdraw_promotion_samples(profile, before, old.speaker_id);
        }
        let staged = stage_weak_samples_with_base(lib, meeting, changes, true, |id| cache.get(id))?;
        cache.extend(staged.updates);
        // A changed group leader or a retracted live decision can change the
        // eligibility of a surviving reader sample on a frozen member.
        if let Some(owners) = self.owners.remove(&meeting.id) {
            let evidence = UserSpeakerEvidence::of(meeting);
            let valid = self.checked.entry(meeting.id.clone()).or_default();
            for owner in owners {
                for print in &Self::profile(lib, cache, &owner)?.embeddings {
                    if print.model == model
                        && print.source.meeting_id.as_ref() == Some(&meeting.id)
                        && matches!(
                            print.source.kind,
                            VoiceprintKind::Captions | VoiceprintKind::UiActivity
                        )
                        && evidence.allows_voiceprint(meeting, print, &owner)
                    {
                        valid
                            .entry(owner.clone())
                            .or_default()
                            .push(print.source.clone());
                    }
                }
            }
        }
        // Execution reloads when a profile is incomplete or a reader
        // source cannot be tracked. Include routine withdrawals then too.
        if disputed.is_empty() && self.cacheable {
            return Ok(None);
        }
        let mut load = |id: &PersonId| {
            cache
                .get(id)
                .cloned()
                .map_or_else(|| lib.load_voiceprints(id), Ok)
        };
        let pool =
            load_person_samples_from(lib, model, Some(meeting), true, true, Some(self), &mut load)?;
        self.cacheable = pool.cacheable;
        Ok(Some(pool.samples))
    }
}

fn disputed_speakers(meeting: &Meeting) -> BTreeSet<SpeakerId> {
    effective_speakers(meeting)
        .filter(|s| s.has_caption_dispute())
        .flat_map(|s| sample_speakers(meeting, s.id, VoiceprintKind::Captions))
        .collect()
}

fn disputed_sample(
    meeting: &Meeting,
    disputed: &BTreeSet<SpeakerId>,
) -> impl Fn(&Voiceprint) -> bool {
    // A previous group may have stored several voices under the kept ID.
    // A split can also leave no ID at all. Compare the actual intervals on
    // each track, without bridging the gaps between contributing turns.
    let mut speech: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
    for speaker in &meeting.speakers {
        if disputed.contains(&speaker.id) {
            let spans = speech.entry(&speaker.track).or_default();
            spans.extend(speaker.clean_speech.iter().map(|&[a, b]| (a, b)));
            if let Some(c) = &speaker.centroid {
                spans.extend(c.ranges.iter().map(|&[a, b]| (f64::from(a), f64::from(b))));
            }
        }
    }
    for line in &meeting.segments {
        if line.speaker.is_some_and(|id| disputed.contains(&id)) {
            speech
                .entry(&line.track)
                .or_default()
                .push((line.start, line.end));
        }
    }
    move |print: &Voiceprint| {
        let source = &print.source;
        let learned = match source.kind {
            VoiceprintKind::Captions | VoiceprintKind::UiActivity => true,
            VoiceprintKind::Auto => print.strength == Strength::Weak,
            _ => false,
        };
        if !learned || source.meeting_id.as_ref() != Some(&meeting.id) || source.line.is_some() {
            return false;
        }
        let overlaps = saved_voices::track_of(Some(meeting), source)
            .and_then(|track| speech.get(track))
            .is_some_and(|spans| {
                transcript_edits::ranges_overlap_any(source.audio_ranges(), spans)
            });
        overlaps
            || disputed
                .iter()
                .any(|&id| sample_of_speaker(print, meeting, id, None))
    }
}

#[derive(Default)]
struct StagedWeakEdits {
    conflict_models: BTreeSet<String>,
    updates: BTreeMap<PersonId, Voiceprints>,
}

impl StagedWeakEdits {
    fn commit(self, tx: &mut WriteTx<'_>, meeting: &Meeting) -> Result<()> {
        if !self.conflict_models.is_empty() {
            let revision = TranscriptRevision::capture(meeting)?;
            for model in &self.conflict_models {
                learning::request_for_publication(tx, model, &revision)?;
            }
        }
        for vps in self.updates.values() {
            tx.save_voiceprints(vps)?;
        }
        Ok(())
    }
}

fn stage_weak_samples_with_base<'a>(
    lib: &Library,
    meeting: &Meeting,
    changes: &[SpeakerChange],
    recheck: bool,
    base: impl Fn(&PersonId) -> Option<&'a Voiceprints>,
) -> Result<StagedWeakEdits> {
    let mut edits = WeakEdits::default();
    let mut changed = BTreeSet::new();
    let mut fill_only = BTreeSet::new();
    let mut conflict_drops: BTreeMap<PersonId, Vec<SpeakerId>> = BTreeMap::new();
    let mut weak_speaker_drops: BTreeMap<PersonId, Vec<SpeakerId>> = BTreeMap::new();
    let user = UserSpeakerEvidence::of(meeting);
    for ch in changes
        .iter()
        .filter(|c| c.meeting_id == meeting.id && !is_grouped_member(meeting, c.speaker_id))
    {
        edits.track(meeting, ch.speaker_id, &ch.before, &ch.after)?;
        if ch.before.auto_person() != ch.after.auto_person() {
            changed.insert(ch.speaker_id);
            // Recovery records the previous suggestion without its hold
            // marker. Use the same rule for normal and recovered writes.
            if recheck
                && ch.after.auto_person().is_some()
                && (ch.before.assignment == Assignment::Suggested
                    || !effective_rejections(meeting, ch.speaker_id).is_empty())
            {
                fill_only.insert(ch.speaker_id);
            }
            if let Some(person) = ch.before.auto_person() {
                if user.has_line_conflict(meeting, ch.speaker_id, person) {
                    conflict_drops
                        .entry(person.clone())
                        .or_default()
                        .push(ch.speaker_id);
                }
                weak_speaker_drops
                    .entry(person.clone())
                    .or_default()
                    .push(ch.speaker_id);
            }
        }
    }
    // Reconciliation also repairs an interrupted older finish that saved
    // the assignment before its weak sample. Deterministic IDs make retries
    // harmless even when there is no new assignment change. Such a re-add is
    // dated by the meeting, never now: a sample the cap already evicted as
    // the oldest must not come back as the newest.
    for speaker in effective_speakers(meeting) {
        if speaker.assignment == Assignment::Auto
            && learns_auto_centroid(speaker)
            && !changed.contains(&speaker.id)
            && let Some(person) = &speaker.person_id
            && let Some(mut sample) = weak_sample(meeting, speaker.id, person)?
        {
            sample.created_at = meeting.started_at;
            if recheck {
                fill_only.insert(speaker.id);
            }
            edits.add.entry(person.clone()).or_default().push(sample);
        }
    }

    let people: BTreeSet<&PersonId> = edits
        .add
        .keys()
        .chain(edits.remove.keys())
        .chain(weak_speaker_drops.keys())
        .collect();
    let mut staged = StagedWeakEdits::default();
    for p in people {
        let is_active = lib.person_dir(p).join(paths::PERSON_MD).is_file();
        let has_drops = weak_speaker_drops.contains_key(p);
        // A forgotten person gets no samples back.
        if !is_active && !has_drops {
            continue;
        }
        let mut vps = if let Some(override_vps) = base(p) {
            override_vps.clone()
        } else {
            lib.load_own_voiceprints(p)?
        };
        let before = vps.clone();
        if let Some(speakers) = conflict_drops.get(p) {
            for &speaker in speakers {
                let auto_id = weak_sample(meeting, speaker, p)?.map(|print| print.id);
                vps.embeddings.retain(|print| {
                    let conflicts =
                        matches!(
                            print.source.kind,
                            VoiceprintKind::Auto
                                | VoiceprintKind::Captions
                                | VoiceprintKind::UiActivity
                        ) && sample_of_speaker(print, meeting, speaker, auto_id.as_ref());
                    if conflicts {
                        staged.conflict_models.insert(print.model.clone());
                    }
                    !conflicts
                });
            }
        }
        if let Some(speakers) = weak_speaker_drops.get(p) {
            for &speaker in speakers {
                let auto_id = weak_sample(meeting, speaker, p)?.map(|print| print.id);
                vps.embeddings.retain(|e| {
                    e.strength != Strength::Weak
                        || !sample_of_speaker(e, meeting, speaker, auto_id.as_ref())
                });
            }
        }
        if is_active {
            if let Some(ids) = edits.remove.get(p) {
                vps.embeddings
                    .retain(|e| !(e.strength == Strength::Weak && ids.contains(&e.id)));
            }
            if let Some(adds) = edits.add.get(p) {
                let known: BTreeSet<_> = vps.embeddings.iter().map(|v| &v.id).collect();
                let (mut deferred, regular): (Vec<_>, Vec<_>) = adds
                    .iter()
                    .filter(|v| !known.contains(&v.id))
                    .cloned()
                    .partition(|v| {
                        v.source
                            .speaker_id
                            .is_some_and(|id| fill_only.contains(&id))
                    });
                let models: BTreeSet<_> = regular.iter().map(|v| v.model.clone()).collect();
                vps.upsert(regular);
                for model in models {
                    cap_voiceprints(&mut vps, &model)?;
                }
                // Even an already overfull profile must survive a deferred
                // promotion unchanged. Admit only what fits, newest first.
                deferred.sort_by_key(|v| std::cmp::Reverse(v.created_at));
                for sample in deferred {
                    if vps
                        .embeddings
                        .iter()
                        .filter(|v| v.model == sample.model && v.strength == Strength::Weak)
                        .count()
                        < MAX_WEAK
                    {
                        vps.upsert(vec![sample]);
                    }
                }
            }
        }
        if vps != before {
            staged.updates.insert(p.clone(), vps);
        }
    }
    Ok(staged)
}

#[derive(Default)]
struct WeakEdits {
    add: BTreeMap<PersonId, Vec<Voiceprint>>,
    remove: BTreeMap<PersonId, BTreeSet<String>>,
}

impl WeakEdits {
    fn track(
        &mut self,
        meeting: &Meeting,
        speaker: SpeakerId,
        before: &SpeakerState,
        after: &SpeakerState,
    ) -> Result<()> {
        let (b, a) = (before.auto_person(), after.auto_person());
        if b == a {
            return Ok(());
        }
        if let Some(p) = b
            && let Some(vp) = weak_sample(meeting, speaker, p)?
        {
            self.remove.entry(p.clone()).or_default().insert(vp.id);
        }
        if let Some(p) = a
            && meeting.speaker(speaker).is_some_and(learns_auto_centroid)
            && let Some(vp) = weak_sample(meeting, speaker, p)?
        {
            self.add.entry(p.clone()).or_default().push(vp);
        }
        Ok(())
    }
}

// ---- operations ----

/// Names a speaker (assignment `confirmed`) as the person `person_ref` names
/// (ID, e-mail or name; a new name creates the person).
///
/// Adds confirmed voiceprints (kind `confirmation`) from `samples` computed
/// with `embedder_model`. A centroid serves as a temporary fallback until
/// this speaker has confirmed turn samples. Clears the person from the
/// speaker's rejections and promotes only weak samples attributable to this
/// speaker.
///
/// Before changing any evidence it records, in this write, a reevaluation
/// request for `embedder_model` with this meeting first
/// ([`learning::request`]): the queue's worker then reassesses the other
/// unconfirmed speakers, here and in every other `done` meeting, against
/// all people. Naming itself never scans the library.
///
/// Speaker groups (design §6.4): a grouped member names its group's kept
/// speaker instead (reported in `redirected_from`; `samples` must come from
/// the kept speaker's audio, as `confirmation_samples` cuts them). In the
/// same write, every confirmed member is named the same person (its own
/// samples of its previous person are dropped; it learns nothing new), and
/// a member that rejected the person, or that the meeting's captions named
/// as someone else, is separated and remembered in `not_same` with every
/// speaker of the group. Shown speakers are checked against current lines.
pub fn name_speaker(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: &str,
    samples: Vec<ConfirmationSample>,
    embedder_model: &str,
) -> Result<NameOutcome> {
    name_speaker_saved(
        tx,
        index,
        meeting_id,
        speaker_id,
        person_ref,
        Some(samples),
        embedder_model,
    )
}

/// [`name_speaker`] from the stored centroid, with the rest of the voice
/// work queued: the recording's clean turns (`confirm-samples`), requested
/// in the same meeting write as the name, and search vectors for separated
/// members. Without a running agent both wait in the queue.
///
/// An error means the name was not saved. Work that cannot be queued after
/// it is saved is reported in `followup_warnings`.
pub fn name_and_queue(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: &str,
    model: &str,
) -> Result<NameOutcome> {
    let mut outcome =
        name_speaker_saved(tx, index, meeting_id, speaker_id, person_ref, None, model)?;
    if !outcome.separated.is_empty() {
        match queue::request_vectors(tx, meeting_id, None) {
            Ok(job) => outcome.refresh_vectors_job_id = Some(job),
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "name saved; search refresh could not be queued"
                );
                outcome.followup_warnings.push("search_refresh_failed");
            }
        }
    }
    Ok(outcome)
}

/// `samples`: those the caller took, or `None` to have the queue take them.
/// The profiles change before the meeting, so a name that is not saved takes
/// its voice samples, and a profile created for it, back.
fn name_speaker_saved(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: &str,
    samples: Option<Vec<ConfirmationSample>>,
    embedder_model: &str,
) -> Result<NameOutcome> {
    finish_pending_unconfirms_for_meeting(tx, index, meeting_id)?;
    tx.begin_transcript_merge(meeting_id)?;
    let result = name_speaker_locked(
        tx,
        index,
        meeting_id,
        speaker_id,
        person_ref,
        samples,
        embedder_model,
    );
    tx.finish_transcript_merge(result)
}

fn name_speaker_locked(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: &str,
    samples: Option<Vec<ConfirmationSample>>,
    embedder_model: &str,
) -> Result<NameOutcome> {
    let queue_samples = samples.is_none();
    let samples = samples.unwrap_or_default();
    let lib = tx.library().clone();
    let mut meeting = tx.load_meeting(meeting_id)?;
    if meeting.speaker(speaker_id).is_none() {
        return Err(speaker_not_found(meeting_id, speaker_id));
    }
    let requested = speaker_id;
    let speaker_id = effective_speaker(&meeting, requested);
    let redirected_from = (speaker_id != requested).then_some(requested);
    let Some(speaker) = meeting.speaker(speaker_id) else {
        return Err(speaker_not_found(meeting_id, speaker_id));
    };
    check_confirmation_samples(&meeting, speaker_id, &samples)?;

    let (mut person, created) = resolve_or_new_person(&lib, person_ref)?;
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, &person.id)?;
    }
    let pid = person.id.clone();
    let evidence = UserSpeakerEvidence::of(&meeting);
    let conflicting_lines = evidence
        .raw_lines(speaker_id)
        .iter()
        .any(|line| line.person_id != pid);
    let samples: Vec<_> = samples
        .into_iter()
        .filter(|sample| {
            evidence.allows_sample(
                speaker_id,
                &pid,
                f64::from(sample.start),
                f64::from(sample.end),
            )
        })
        .collect();
    let review_cleared = person.needs_review;
    person.needs_review = false;
    let previous = speaker.named_person().filter(|q| **q != pid).cloned();
    let regroup = name_group(&lib, &meeting, speaker_id, &pid)?;
    let before_speakers = meeting.speakers.clone();

    // Voiceprints from the samples, else from the centroid.
    let mut prints = Vec::new();
    if !samples.is_empty() {
        for s in &samples {
            let mut print = new_voiceprint(
                &pid,
                embedder_model,
                &meeting,
                &s.vector,
                f64::from(s.start),
                f64::from(s.end),
                VoiceprintKind::Confirmation,
                Strength::Confirmed,
            );
            if s.start.is_finite() && s.end.is_finite() && s.start >= 0.0 && s.end > s.start {
                print.source.ranges = vec![[s.start, s.end]];
            }
            print.source.set_speaker(&meeting, speaker_id);
            print.id = print.source.id_for(
                &pid,
                embedder_model,
                schema::VoiceprintOrigin::of_meeting(&meeting),
            );
            prints.push(print);
        }
    } else if !conflicting_lines
        && let Some(sample) = confirmation_centroid(&meeting, speaker_id, &pid)?
        && holds_own_speech(
            &meeting,
            speaker_id,
            speaker
                .centroid
                .iter()
                .flat_map(|c| c.ranges.iter().copied()),
        )
    {
        prints.push(sample);
    }

    // A session can renew a removed turn even if the name and centroid
    // stay the same. Undo must invalidate that particular learning request.
    let recorded = meeting
        .recording
        .as_ref()
        .is_some_and(|r| r.state == RecordingState::Available);
    let can_sample = recorded && transcript_edits::has_eligible_turn(&meeting, speaker_id);
    // A later transcript edit can build a centroid under this permission
    // even though naming itself leaves the speaker's centroid untouched.
    if speaker.centroid.is_none()
        && let Some(edit) = &mut tx.review_edit
        && speaker_voice_is_forgotten(&lib, &meeting, speaker, embedder_model)?
    {
        edit.forgotten_before_naming
            .insert((meeting.id.clone(), speaker_id));
    }
    let renewed = speaker.assignment == Assignment::Confirmed
        && speaker.named_person() == Some(&pid)
        && ((tx.review_edit.is_some() && can_sample && speaker.live_promotion.is_none())
            || ((!prints.is_empty() || can_sample)
                && speaker_voice_is_forgotten(&lib, &meeting, speaker, embedder_model)?));
    if renewed {
        meeting
            .speaker_forget_revisions
            .insert(speaker_id, format!("{:032x}", rand::random::<u128>()));
    }

    let s = meeting
        .speaker_mut(speaker_id)
        .ok_or_else(|| speaker_not_found(meeting_id, speaker_id))?;
    s.person_id = Some(pid.clone());
    s.assignment = Assignment::Confirmed;
    s.caption_review = None;
    s.auto_source = None;
    s.score = None;
    s.suggestion = None;
    s.live_suggestion_lines = None;
    let replaces_promotion = s.live_promotion.take().is_some_and(|p| p.person_id == pid);
    s.live_speaker_override = true;
    s.identity_conflict = None;
    s.rejected_person_ids.retain(|r| *r != pid);
    for (m, _) in &regroup.renamed {
        let s = meeting
            .speaker_mut(*m)
            .ok_or_else(|| speaker_not_found(meeting_id, *m))?;
        s.person_id = Some(pid.clone());
        s.live_promotion = None;
        s.live_speaker_override = true;
        s.rejected_person_ids.retain(|r| *r != pid);
    }
    for sep in &regroup.separated {
        grouping::separate_member(&mut meeting, sep.speaker_id);
    }
    live_speaker::mark_group_override(&mut meeting, speaker_id);
    // Naming is the decision "Can't tell" postponed.
    review::clear_dismissal(&mut meeting, speaker_id);
    // Preflight voiceprint ownership for the destination and every previous
    // owner before recording learning requests or writing any files.
    let mut vps = lib.load_own_voiceprints(&pid)?;
    for q in previous
        .iter()
        .chain(regroup.renamed.iter().map(|(_, q)| q))
    {
        lib.load_own_voiceprints(q)?;
    }

    if !regroup.separated.is_empty() {
        meeting.set_generated_stale();
        let _ = live_speaker::line_evidence_changed(tx, &mut meeting)?;
        vps = lib.load_own_voiceprints(&pid)?;
    }

    // Record the recheck from the completed overlay before saving the
    // speaker confirmation and its samples.
    let revision = TranscriptRevision::capture(&meeting)?;
    let learning = learning::request_for_publication(tx, embedder_model, &revision)?;
    if created || review_cleared {
        tx.save_person(&person)?;
    }

    // Promote only samples attributable to the speaker being confirmed.
    let before = vps.clone();
    if conflicting_lines {
        // The worker skips an entire clean turn when any of its lines
        // belongs to someone else. Keep that boundary after the job ends.
        let excluded = learnable_speech(&meeting, speaker_id)
            .into_iter()
            .filter(|&(a, b)| !evidence.allows_sample(speaker_id, &pid, a, b));
        let speaker = meeting
            .speaker(speaker_id)
            .ok_or_else(|| speaker_not_found(meeting_id, speaker_id))?;
        vps.exclude_speaker_turns(&meeting, &speaker.track, excluded);
    }
    // Like Redo, replace the recording-time evidence even when the name
    // stays the same. Undo can then restore exactly those original samples.
    if replaces_promotion {
        for model in live_speaker::withdraw_promotion_samples(&mut vps, &meeting, speaker_id) {
            if model != embedder_model {
                learning::request_for_publication(tx, &model, &revision)?;
            }
        }
    }
    let mut promoted = 0;
    let auto_id = unique_weak_sample_id(&meeting, speaker_id, &pid)?;
    for e in &mut vps.embeddings {
        if e.strength == Strength::Weak
            && sample_of_speaker(e, &meeting, speaker_id, auto_id.as_ref())
            && (e.source.kind != VoiceprintKind::Auto
                || holds_own_speech(&meeting, speaker_id, e.source.audio_ranges()))
            && e.source
                .audio_ranges()
                .all(|[a, b]| evidence.allows_sample(speaker_id, &pid, f64::from(a), f64::from(b)))
        {
            e.strength = Strength::Confirmed;
            promoted += 1;
        }
    }
    // A repeat keeps the speaker's existing confirmations. Adding a
    // combined fallback alongside them would let Redo restore audio
    // removed in People under the individual turns' different keys.
    let existing = samples.is_empty()
        && prints.first().is_some_and(|fallback| {
            before.embeddings.iter().any(|p| {
                p.model == fallback.model
                    && p.source.kind == VoiceprintKind::Confirmation
                    && p.strength == Strength::Confirmed
                    && sample_of_speaker(p, &meeting, speaker_id, None)
            })
        });
    // Direct naming supplies the actual turns. A temporary centroid may
    // renew its own removal only. Let extraction check the other turns.
    prints.retain(|p| {
        existing
            || vps.renew_confirmation(p, |key, _| {
                !samples.is_empty() || p.confirmation_key().as_deref() == Some(key)
            })
    });
    // A model switch can replace the centroid before Undo. Remember the
    // exact fallback provided to this edit, including an unchanged repeat.
    if samples.is_empty()
        && let Some(fallback) = prints.first()
        && let Some(edit) = &mut tx.review_edit
        && before
            .embeddings
            .iter()
            .find(|p| p.id == fallback.id)
            .is_none_or(|p| p.source == fallback.source && p.vector_b64 == fallback.vector_b64)
    {
        edit.fallbacks
            .insert((meeting.id.clone(), speaker_id), fallback.id.clone());
    }
    let voiceprint_added = !prints.is_empty();
    if existing {
        prints.clear();
    }
    let models: BTreeSet<String> = vps
        .embeddings
        .iter()
        .chain(&prints)
        .map(|v| v.model.clone())
        .collect();
    for print in &mut prints {
        if let Some(existing) = before.embeddings.iter().find(|e| e.id == print.id) {
            print.created_at = existing.created_at;
        }
    }
    vps.upsert(prints);
    for m in &models {
        cap_voiceprints(&mut vps, m)?;
    }
    let voiceprints_changed = vps != before;
    if voiceprints_changed {
        tx.save_voiceprints(&vps)?;
    }

    // Correcting this speaker never leaves its voice on the previous person,
    // even when another speaker in this meeting still names that person.
    if let Some(q) = &previous {
        let (_, _, removed_ids) =
            drop_meeting_samples_detailed(tx, q, &meeting, speaker_id, false)?;
        identity_checks::clear_speaker_kept_checks(tx, q, &meeting.id, speaker_id)?;
        identity_checks::clear_sample_kept_checks(tx, q, &removed_ids)?;
    }
    for (m, q) in &regroup.renamed {
        let (_, _, removed_ids) = drop_meeting_samples_detailed(tx, q, &meeting, *m, false)?;
        identity_checks::clear_speaker_kept_checks(tx, q, &meeting.id, *m)?;
        identity_checks::clear_sample_kept_checks(tx, q, &removed_ids)?;
    }

    let mut requests = Vec::new();
    // The turns the worker samples: without one, a job could learn nothing.
    let evidence = UserSpeakerEvidence::of(&meeting);
    if queue_samples
        && recorded
        && learnable_speech(&meeting, speaker_id)
            .iter()
            .any(|&(a, b)| b - a >= MIN_CLEAN_S && evidence.allows_sample(speaker_id, &pid, a, b))
    {
        requests.push(Queue::authorize_confirmation(
            tx,
            Some(&meeting),
            &format!("{meeting_id}/{speaker_id}/{pid}/{embedder_model}"),
            serde_json::json!({
                "meeting_id": meeting_id,
                "speaker_id": speaker_id,
                "person_id": pid,
                "model": embedder_model,
            }),
            &revision,
        )?);
    }
    let confirm_job_id = requests
        .first()
        .map(|request| JobId::for_key(CONFIRM_KIND, &request.key));
    let (queued, mut followup_warnings) =
        transcript_edits::publish_with_confirmations(tx, index, &mut meeting, requests)?;
    // A name that was not saved never reaches the index.
    if (created || review_cleared)
        && let Err(error) = index.upsert_person(tx, &person)
    {
        tracing::warn!(code = error.code(), "name saved; index refresh failed");
        if !followup_warnings.contains(&"index_refresh_failed") {
            followup_warnings.push("index_refresh_failed");
        }
    }
    let changed = created
        || review_cleared
        || renewed
        || voiceprints_changed
        || meeting.speakers != before_speakers
        || !regroup.separated.is_empty();

    Ok(NameOutcome {
        retention: changed.then(|| revision.retention_target()).flatten(),
        person_id: pid,
        person_name: person.name,
        speaker_id,
        redirected_from,
        created,
        previous_person_id: previous,
        voiceprint_added,
        samples_pending: confirm_job_id.is_some(),
        confirm_job_id: confirm_job_id.filter(|_| queued),
        refresh_vectors_job_id: None,
        promoted,
        members_renamed: regroup.renamed.into_iter().map(|(m, _)| m).collect(),
        separated: regroup.separated,
        learning,
        followup_warnings,
    })
}

/// What naming a group's kept speaker does to its members
/// ([`name_speaker`]).
struct NamedGroup {
    /// Confirmed members named as someone else, with that person.
    renamed: Vec<(SpeakerId, PersonId)>,
    separated: Vec<Separation>,
}

/// How naming `kept` as `person` reconciles its group: confirmed members
/// follow the name; a member that rejected `person`, or an unconfirmed one
/// the meeting's captions named as someone else, is separated.
fn name_group(
    lib: &Library,
    meeting: &Meeting,
    kept: SpeakerId,
    person: &PersonId,
) -> Result<NamedGroup> {
    let mut out = NamedGroup {
        renamed: Vec::new(),
        separated: Vec::new(),
    };
    let Some(group) = meeting.speaker_groups.iter().find(|g| g.kept == kept) else {
        return Ok(out);
    };
    let proven = caption_proven(lib, meeting)?;
    for &m in &group.members {
        let Some(s) = meeting.speaker(m) else {
            continue;
        };
        if s.rejected_person_ids.contains(person) {
            out.separated.push(Separation {
                speaker_id: m,
                kept,
                reason: SeparationReason::Rejected,
                person_id: person.clone(),
                message: format!("{m} was marked not to be {person}; it was separated"),
            });
        } else if s.assignment == Assignment::Confirmed {
            if let Some(q) = s.person_id.as_ref().filter(|q| *q != person) {
                out.renamed.push((m, q.clone()));
            }
        } else if let Some(p) = proven.get(&m).filter(|p| *p != person) {
            out.separated.push(caption_separation(m, kept, p));
        }
    }
    Ok(out)
}

/// Rejects a person for a speaker: adds them to `rejected_person_ids` and,
/// when the speaker was suggested or auto-named as them, re-resolves it
/// (centroid of `model`) without them. `person_ref` defaults to the current
/// suggestion or auto-name. Rejecting the person a speaker is confirmed as
/// is `invalid_input` (name the speaker instead).
///
/// Speaker groups (design §6.4): a grouped member's rejection applies to
/// its group's kept speaker (reported in `redirected_from`). Rejecting, on
/// a group, the person one of its members is confirmed as is refused
/// (unmerge first). A member the meeting's captions named as that person is
/// separated, and shown speakers are checked against current lines.
#[allow(clippy::too_many_arguments)]
pub fn reject_suggestion(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: Option<&str>,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<RejectOutcome> {
    let lib = tx.library().clone();
    finish_pending_unconfirms_for_meeting(tx, index, meeting_id)?;
    let mut meeting = lib.load_meeting(meeting_id)?;
    if meeting.speaker(speaker_id).is_none() {
        return Err(speaker_not_found(meeting_id, speaker_id));
    }
    let requested = speaker_id;
    let speaker_id = effective_speaker(&meeting, requested);
    let redirected_from = (speaker_id != requested).then_some(requested);
    let speaker = meeting
        .speaker(speaker_id)
        .ok_or_else(|| speaker_not_found(meeting_id, speaker_id))?;
    let current = SpeakerState::of(speaker);
    let rejected = match person_ref {
        Some(r) => match find_person(&lib, r)? {
            Some(p) => p.id,
            None => return Err(Error::NotFound(format!("person {}", r.trim()))),
        },
        None => match (&current.assignment, &current.person_id) {
            (Assignment::Auto | Assignment::Suggested, Some(p)) => p.clone(),
            _ => {
                return Err(Error::InvalidInput(format!(
                    "{meeting_id} {speaker_id} has no suggestion to reject"
                )));
            }
        },
    };
    if current.assignment == Assignment::Confirmed && current.person_id.as_ref() == Some(&rejected)
    {
        return Err(Error::InvalidInput(format!(
            "{meeting_id} {speaker_id} is confirmed as {rejected}; use speakers unconfirm or name it as someone else instead"
        )));
    }
    let mut separated = Vec::new();
    if let Some(group) = meeting.speaker_groups.iter().find(|g| g.kept == speaker_id) {
        let proven = caption_proven(&lib, &meeting)?;
        for &m in &group.members {
            let Some(s) = meeting.speaker(m) else {
                continue;
            };
            if s.assignment == Assignment::Confirmed && s.person_id.as_ref() == Some(&rejected) {
                return Err(Error::InvalidInput(format!(
                    "{m} is confirmed as {rejected} and merged into {speaker_id}; unmerge it first"
                )));
            }
            if proven.get(&m) == Some(&rejected) {
                separated.push(caption_separation(m, speaker_id, &rejected));
            }
        }
    }
    for sep in &separated {
        grouping::separate_member(&mut meeting, sep.speaker_id);
    }
    if !separated.is_empty() {
        meeting.set_generated_stale();
    }

    let mut changed = !separated.is_empty();
    let mut rejections = effective_rejections(&meeting, speaker_id);
    if !rejections.contains(&rejected) {
        rejections.push(rejected.clone());
    }
    let s = meeting
        .speaker_mut(speaker_id)
        .ok_or_else(|| speaker_not_found(meeting_id, speaker_id))?;
    if !s.rejected_person_ids.contains(&rejected) {
        s.rejected_person_ids.push(rejected.clone());
        changed = true;
    }
    let mut changes = Vec::new();
    let points_at_rejected = current.assignment != Assignment::Confirmed
        && current.person_id.as_ref() == Some(&rejected);
    if points_at_rejected {
        // It pointed at the rejected person: any name it gets is new.
        resolve_voice_of(
            &lib,
            &mut meeting,
            speaker_id,
            model,
            &rejections,
            thresholds,
            |m| {
                Ok((
                    load_person_samples(&lib, model)?,
                    m.roster_person_ids(lib.invitees_for_suggestions()),
                ))
            },
        )?;
        let s = meeting.speaker(speaker_id).expect("existing speaker");
        changed = true;
        changes.push(SpeakerChange {
            meeting_id: meeting_id.clone(),
            speaker_id,
            before: current,
            after: SpeakerState::of(s),
        });
    }
    if changed {
        lib.load_own_voiceprints(&rejected)?;
        check_sample_owners(&lib, &meeting)?;
        tx.begin_transcript_merge(meeting_id)?;
        let result = (|| -> Result<RejectOutcome> {
            if !separated.is_empty() {
                let _ = live_speaker::line_evidence_changed(tx, &mut meeting)?;
                for ch in &mut changes {
                    if let Some(sp) = meeting.speaker(ch.speaker_id) {
                        ch.after = SpeakerState::of(sp);
                    }
                }
            }
            let revision = TranscriptRevision::capture(&meeting)?;
            learning::request_for_publication(tx, model, &revision)?;
            let (_, dropped_models, _) =
                drop_meeting_samples_detailed(tx, &rejected, &meeting, speaker_id, true)?;
            for m in dropped_models {
                if m != model {
                    learning::request_for_publication(tx, &m, &revision)?;
                }
            }
            sync_weak_samples(tx, &meeting, &changes)?;
            let followup_warnings = publish_and_index(tx, index, &mut meeting)?;
            let after = SpeakerState::of(meeting.speaker(speaker_id).expect("existing speaker"));
            Ok(RejectOutcome {
                retention: revision.retention_target(),
                rejected,
                speaker_id,
                redirected_from,
                after,
                separated,
                followup_warnings,
            })
        })();
        return tx.finish_transcript_merge(result);
    }

    // Explicitly repeating an already-recorded rejection idempotently cleans up
    // any weak sample an earlier interrupted save left behind on `rejected`.
    let mut vps = lib.load_own_voiceprints(&rejected)?;
    let (removed, dropped_models, _) =
        filter_meeting_samples(&mut vps, &meeting, speaker_id, true)?;
    if removed > 0 {
        let revision = TranscriptRevision::capture(&meeting)?;
        for m in dropped_models {
            learning::request_for_publication(tx, &m, &revision)?;
        }
        tx.save_voiceprints(&vps)?;
    }
    let after = SpeakerState::of(meeting.speaker(speaker_id).expect("existing speaker"));
    Ok(RejectOutcome {
        retention: None,
        rejected,
        speaker_id,
        redirected_from,
        after,
        separated,
        followup_warnings: Vec::new(),
    })
}

const PENDING_UNCONFIRM_FILE: &str = ".unconfirm-pending.json";

#[cfg(test)]
type UnconfirmSaveHook = Box<dyn FnOnce() -> Result<()>>;

#[cfg(test)]
thread_local! {
    pub(in crate::ops) static AFTER_UNCONFIRM_MEETING_SAVE: std::cell::RefCell<Option<UnconfirmSaveHook>> =
        const { std::cell::RefCell::new(None) };
    pub(in crate::ops) static AFTER_UNCONFIRM_VOICEPRINTS_SAVE: std::cell::RefCell<Option<UnconfirmSaveHook>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PendingUnconfirm {
    meeting_id: MeetingId,
    speaker_id: SpeakerId,
    speaker_namespace: String,
    previous_person_id: PersonId,
    affected_speakers: Vec<SpeakerId>,
    removed_sample_ids: BTreeSet<String>,
    model: String,
    dropped_models: BTreeSet<String>,
    before_state: SpeakerState,
    original_fence: SpeakerFence,
    original_revisions: BTreeMap<SpeakerId, String>,
    separated: Vec<Separation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication: Option<TranscriptRevision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    search_confirmation: Option<String>,
}

/// Meetings and retention-approved publications repaired by
/// [`finish_pending_unconfirms`].
#[derive(Clone, Debug, Default)]
pub struct DrainedUnconfirms {
    pub meetings: Vec<MeetingId>,
    pub publications: Vec<TranscriptRevision>,
}

fn pending_unconfirm_path(lib: &Library) -> PathBuf {
    lib.root()
        .join(paths::PEOPLE_DIR)
        .join(PENDING_UNCONFIRM_FILE)
}

/// Whether `people/.unconfirm-pending.json` exists on disk.
pub fn has_pending_unconfirms(lib: &Library) -> bool {
    pending_unconfirm_path(lib).is_file()
}

fn pending_unconfirm_key(
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    previous: &PersonId,
) -> String {
    format!("{meeting_id}/{speaker_id}/{previous}")
}

fn read_pending_unconfirms_strict(lib: &Library) -> Result<BTreeMap<String, PendingUnconfirm>> {
    let path = pending_unconfirm_path(lib);
    match fsutil::read_json(&path) {
        Ok(map) => Ok(map),
        Err(Error::NotFound(_)) => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

/// Reads `people/.unconfirm-pending.json`, degrading malformed JSON
/// (`Error::Schema`) to an empty map with a warning while propagating I/O and
/// permission errors so a valid journal is never discarded or overwritten on a
/// transient read failure.
fn read_pending_unconfirms_or_warn(lib: &Library) -> Result<BTreeMap<String, PendingUnconfirm>> {
    let path = pending_unconfirm_path(lib);
    match read_pending_unconfirms_strict(lib) {
        Ok(map) => Ok(map),
        Err(Error::Schema(message)) => {
            tracing::warn!(
                path = %path.display(),
                error = %message,
                "ignoring malformed pending unconfirm journal"
            );
            Ok(BTreeMap::new())
        }
        Err(error) => Err(error),
    }
}

fn write_pending_unconfirms(
    tx: &WriteTx<'_>,
    map: &BTreeMap<String, PendingUnconfirm>,
) -> Result<()> {
    let people_dir = tx.library().root().join(paths::PEOPLE_DIR);
    let path = people_dir.join(PENDING_UNCONFIRM_FILE);
    if map.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => fsutil::sync_dir(&people_dir),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io_at(&path, e)),
        }
    } else {
        fsutil::create_dir_durable(&people_dir)?;
        fsutil::write_json_atomic(&path, map)
    }
}

fn clear_pending_unconfirm_best_effort(
    tx: &WriteTx<'_>,
    pending_map: &mut BTreeMap<String, PendingUnconfirm>,
    pending_key: &str,
    meeting_id: &MeetingId,
    previous: &PersonId,
) {
    pending_map.remove(pending_key);
    if let Err(error) = write_pending_unconfirms(tx, pending_map) {
        tracing::warn!(
            meeting = %meeting_id,
            person = %previous,
            error = %error,
            "failed to clear pending unconfirm marker after completing cleanup"
        );
    }
}

fn resolve_expected_person(lib: &Library, expected: Option<&str>) -> Result<Option<PersonId>> {
    expected
        .map(|reference| {
            find_person(lib, reference)?
                .map(|person| person.id)
                .ok_or_else(|| Error::NotFound(format!("person {}", reference.trim())))
        })
        .transpose()
}

fn check_expected_person(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    previous: &PersonId,
    expected_person: Option<&str>,
) -> Result<()> {
    if let Some(expected) = resolve_expected_person(lib, expected_person)?
        && expected != *previous
    {
        return Err(Error::InvalidInput(format!(
            "{meeting_id} {speaker_id} is no longer confirmed as {expected}"
        )));
    }
    Ok(())
}

fn check_pending_fence(
    meeting_id: &MeetingId,
    expected: &SpeakerFence,
    provided: &SpeakerFence,
) -> Result<()> {
    if expected.speaker_namespace != provided.speaker_namespace {
        return Err(Error::Service {
            code: "speakers_reanalysed",
            message: format!("the speakers of {meeting_id} were reanalysed; review again"),
        });
    }
    if expected.grouping_revision != provided.grouping_revision {
        return Err(Error::Service {
            code: "speakers_regrouped",
            message: format!("the speakers of {meeting_id} were regrouped; review again"),
        });
    }
    Ok(())
}

fn pending_matches_published_unconfirm(meeting: &Meeting, pending: &PendingUnconfirm) -> bool {
    if meeting.id != pending.meeting_id || meeting.speaker_namespace != pending.speaker_namespace {
        return false;
    }
    meeting.speaker(pending.speaker_id).is_some_and(|speaker| {
        !(speaker.assignment == Assignment::Confirmed
            && speaker.person_id.as_ref() == Some(&pending.previous_person_id))
            && speaker
                .rejected_person_ids
                .contains(&pending.previous_person_id)
    })
}

fn find_resumable_pending(
    pending_map: &BTreeMap<String, PendingUnconfirm>,
    meeting: &Meeting,
    requested: SpeakerId,
    expected_person: Option<&PersonId>,
    fence: Option<&SpeakerFence>,
    revision: Option<&str>,
) -> Option<(String, PendingUnconfirm)> {
    let effective = effective_speaker(meeting, requested);
    let candidates: Vec<(&String, &PendingUnconfirm)> = pending_map
        .iter()
        .filter(|(_, pending)| {
            pending.meeting_id == meeting.id
                && (pending.speaker_id == effective
                    || pending.original_revisions.contains_key(&requested))
                && pending_matches_published_unconfirm(meeting, pending)
        })
        .collect();
    let best = candidates
        .iter()
        .copied()
        .find(|(_, pending)| {
            expected_person.is_none_or(|exp| pending.previous_person_id == *exp)
                && fence.is_none_or(|f| pending.original_fence == *f)
                && revision.is_none_or(|rev| {
                    pending
                        .original_revisions
                        .get(&requested)
                        .map(String::as_str)
                        == Some(rev)
                })
        })
        .or_else(|| {
            expected_person.and_then(|exp| {
                candidates
                    .iter()
                    .copied()
                    .find(|(_, pending)| pending.previous_person_id == *exp)
            })
        })
        .or_else(|| candidates.first().copied())?;
    Some((best.0.clone(), best.1.clone()))
}

struct StagedUnconfirmProfile {
    voiceprints: Voiceprints,
    samples_removed: usize,
    dropped_models: BTreeSet<String>,
    removed_sample_ids: BTreeSet<String>,
    kept: Option<(identity_checks::Kept, bool)>,
}

fn stage_unconfirm_profile_cleanup(
    lib: &Library,
    previous: &PersonId,
    meeting: &Meeting,
    affected_speakers: &[SpeakerId],
    extra_removed_sample_ids: &BTreeSet<String>,
) -> Result<StagedUnconfirmProfile> {
    let mut prev_vps = lib.load_own_voiceprints(previous)?;
    let mut auto_ids = Vec::with_capacity(affected_speakers.len());
    for &sp in affected_speakers {
        auto_ids.push((sp, unique_weak_sample_id(meeting, sp, previous)?));
    }
    let before_vp_len = prev_vps.embeddings.len();
    let mut dropped_models = BTreeSet::new();
    let mut removed_sample_ids = extra_removed_sample_ids.clone();
    prev_vps.embeddings.retain(|e| {
        let matched = auto_ids
            .iter()
            .any(|(sp, auto_id)| sample_of_speaker(e, meeting, *sp, auto_id.as_ref()));
        if matched {
            dropped_models.insert(e.model.clone());
            removed_sample_ids.insert(e.id.clone());
        }
        !matched
    });
    let samples_removed = before_vp_len.saturating_sub(prev_vps.embeddings.len());

    let speaker_prefixes: Vec<String> = affected_speakers
        .iter()
        .map(|sp| format!("{}/{sp}/", meeting.id))
        .collect();
    let prev_kept = identity_checks::read_kept_or_warn(lib, previous).map(|mut kept| {
        let before = kept.len();
        kept.retain(|k, _| {
            !speaker_prefixes.iter().any(|p| k.starts_with(p))
                && !identity_checks::sample_key_matches(k, &removed_sample_ids)
        });
        let changed = kept.len() != before;
        (kept, changed)
    });
    Ok(StagedUnconfirmProfile {
        voiceprints: prev_vps,
        samples_removed,
        dropped_models,
        removed_sample_ids,
        kept: prev_kept,
    })
}

fn finish_unconfirm_cleanup(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting: &Meeting,
    previous: &PersonId,
    staged_profile: Option<StagedUnconfirmProfile>,
    mut staged_weak: StagedWeakEdits,
) -> Result<usize> {
    let lib = tx.library().clone();
    index.upsert_meeting(tx, meeting)?;
    let samples_removed = if let Some(staged_profile) = staged_profile {
        if let Some(merged) = staged_weak.updates.remove(previous) {
            tx.save_voiceprints(&merged)?;
        } else if staged_profile.samples_removed > 0 {
            tx.save_voiceprints(&staged_profile.voiceprints)?;
        }
        #[cfg(test)]
        if let Some(hook) = AFTER_UNCONFIRM_VOICEPRINTS_SAVE.with(|cell| cell.borrow_mut().take()) {
            hook()?;
        }
        if let Some((prev_kept, true)) = staged_profile.kept {
            if let Some(edit) = &mut tx.review_edit {
                edit.person(&lib, previous)?;
            }
            identity_checks::write_kept(tx, previous, &prev_kept)?;
        }
        staged_profile.samples_removed
    } else {
        0
    };
    staged_weak.commit(tx, meeting)?;
    Ok(samples_removed)
}

fn resume_pending_unconfirm(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting: &Meeting,
    pending: &PendingUnconfirm,
    pending_map: &mut BTreeMap<String, PendingUnconfirm>,
    pending_key: &str,
    resave_meeting: bool,
) -> Result<(usize, Option<TranscriptRevision>, LearningRequest)> {
    let lib = tx.library().clone();
    let previous = &pending.previous_person_id;
    let previous_active = lib.person_dir(previous).join(paths::PERSON_MD).is_file();
    if previous_active {
        check_profile_write(&lib, previous)?;
    }
    let staged_profile = if previous_active {
        Some(stage_unconfirm_profile_cleanup(
            &lib,
            previous,
            meeting,
            &pending.affected_speakers,
            &pending.removed_sample_ids,
        )?)
    } else {
        None
    };
    let mut dropped_models = pending.dropped_models.clone();
    if let Some(profile) = &staged_profile {
        dropped_models.extend(profile.dropped_models.iter().cloned());
    }
    let current = SpeakerState::of(
        meeting
            .speaker(pending.speaker_id)
            .ok_or_else(|| speaker_not_found(&meeting.id, pending.speaker_id))?,
    );
    let changes = vec![SpeakerChange {
        meeting_id: meeting.id.clone(),
        speaker_id: pending.speaker_id,
        before: pending.before_state.clone(),
        after: current,
    }];
    let staged_weak = stage_weak_samples_with_base(&lib, meeting, &changes, false, |id| {
        staged_profile
            .as_ref()
            .filter(|_| id == previous)
            .map(|p| &p.voiceprints)
    })?;
    let revision = TranscriptRevision::capture(meeting)?;
    // Authorize retention and carry Search approval only when the canonical
    // meeting still matches the original unconfirm publication (matching
    // `reresolve::repair_publication`). Otherwise force local-only Search
    // recovery (`""`) and withhold retention so recovery never approves a later
    // edit or sends windows to a newly enabled remote Search provider.
    let target = pending
        .publication
        .as_ref()
        .and_then(TranscriptRevision::retention_target);
    let matches_original = match (&pending.publication, &target) {
        (_, Some(target)) => target.matches(meeting)?,
        (Some(published), None) => published.matches(meeting)?,
        (None, None) => false,
    };
    let retained_publication = target
        .filter(|_| matches_original)
        .map(|target| target.revision().clone());
    let approval = pending
        .search_confirmation
        .as_deref()
        .filter(|_| matches_original)
        .unwrap_or_default();

    // Perform all fallible meeting/index/profile writes BEFORE refreshing
    // learning requests so a persistently failing write cannot repeatedly bump
    // the background `reidentify` generation.
    if resave_meeting {
        tx.save_meeting(meeting)?;
    }
    if !pending.separated.is_empty() {
        crate::queue::request_vectors_for_publication(tx, &revision, Some(approval))?;
    }
    let samples_removed =
        finish_unconfirm_cleanup(tx, index, meeting, previous, staged_profile, staged_weak)?;

    let saved_search = tx.learning_search_confirmation.clone();
    tx.learning_search_confirmation = Some(approval.to_owned());
    let recheck_model = pending.model.as_str();
    let learning_res = (|| -> Result<LearningRequest> {
        let learning = learning::request_for_publication(tx, recheck_model, &revision)?;
        dropped_models.remove(recheck_model);
        if !dropped_models.is_empty() {
            learning::request_all(tx, dropped_models)?;
        }
        Ok(learning)
    })();
    tx.learning_search_confirmation = saved_search;
    let learning = learning_res?;
    clear_pending_unconfirm_best_effort(tx, pending_map, pending_key, &meeting.id, previous);
    Ok((samples_removed, retained_publication, learning))
}

/// Applies profile-only cleanup for a published unconfirm whose meeting was
/// later deleted or reanalysed into a new speaker namespace before drain ran.
/// Checks each sample's source `(meeting_id, speaker_namespace)` so a newer
/// confirmation that reused a deterministic voiceprint ID is never deleted.
fn cleanup_orphaned_pending_samples(
    tx: &mut WriteTx<'_>,
    pending: &PendingUnconfirm,
    clear_speaker_prefixes: bool,
) -> Result<()> {
    let lib = tx.library().clone();
    let previous = &pending.previous_person_id;
    if !lib.person_dir(previous).join(paths::PERSON_MD).is_file() {
        return Ok(());
    }
    check_profile_write(&lib, previous)?;
    let mut vps = lib.load_own_voiceprints(previous)?;
    let before_len = vps.embeddings.len();
    let mut dropped_models = BTreeSet::new();
    vps.embeddings.retain(|e| {
        let is_original_orphan = pending.removed_sample_ids.contains(&e.id)
            && e.source.meeting_id.as_ref() == Some(&pending.meeting_id)
            && e.source.speaker_namespace == pending.speaker_namespace;
        if is_original_orphan {
            dropped_models.insert(e.model.clone());
        }
        !is_original_orphan
    });
    let samples_changed = vps.embeddings.len() != before_len;
    // Preserve kept-sample entries for any sample ID still present in `vps`
    // (for example a replacement sample upserted under a new namespace).
    let surviving_ids: BTreeSet<&str> = vps.embeddings.iter().map(|e| e.id.as_str()).collect();
    let stale_kept_ids: BTreeSet<String> = pending
        .removed_sample_ids
        .iter()
        .filter(|id| !surviving_ids.contains(id.as_str()))
        .cloned()
        .collect();
    let speaker_prefixes: Vec<String> = if clear_speaker_prefixes {
        pending
            .affected_speakers
            .iter()
            .map(|sp| format!("{}/{sp}/", pending.meeting_id))
            .collect()
    } else {
        Vec::new()
    };
    let updated_kept = identity_checks::read_kept_or_warn(&lib, previous).and_then(|mut kept| {
        let before = kept.len();
        kept.retain(|k, _| {
            !speaker_prefixes.iter().any(|p| k.starts_with(p))
                && !identity_checks::sample_key_matches(k, &stale_kept_ids)
        });
        (kept.len() != before).then_some(kept)
    });
    if let Some(kept) = updated_kept {
        identity_checks::write_kept(tx, previous, &kept)?;
    }
    if samples_changed {
        tx.save_voiceprints(&vps)?;
        if !dropped_models.is_empty() {
            learning::request_all(tx, dropped_models)?;
        }
    }
    Ok(())
}

enum PendingDrainFilter<'a> {
    All,
    Meeting(&'a MeetingId),
    People(&'a [&'a PersonId]),
}

impl PendingDrainFilter<'_> {
    fn matches(&self, pending: &PendingUnconfirm) -> bool {
        match self {
            Self::All => true,
            Self::Meeting(mid) => pending.meeting_id == **mid,
            Self::People(people) => people.iter().any(|p| pending.previous_person_id == **p),
        }
    }
}

/// Drains pending interrupted unconfirm cleanups matching `filter`.
///
/// - Malformed JSON (`Error::Schema`) is logged and cleared; I/O or permission
///   errors preserve the journal intact and propagate (when `strict`) or warn
///   without touching the file (when `!strict`).
/// - When `strict` is `false` (global `reidentify` sweep or opportunistic drain
///   before an unrelated speaker write), an error on one marker is logged and
///   skipped while keeping its marker so one broken meeting or profile never
///   blocks the rest of the library.
/// - Suspends any active `tx.review_edit` while draining prior cleanup so
///   undoing a subsequent edit cannot resurrect already-unconfirmed samples.
fn drain_pending_unconfirms(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    filter: PendingDrainFilter<'_>,
    strict: bool,
) -> Result<DrainedUnconfirms> {
    let lib = tx.library().clone();
    let mut pending_map = match read_pending_unconfirms_strict(&lib) {
        Ok(map) => map,
        Err(Error::Schema(message)) => {
            tracing::warn!(
                path = %pending_unconfirm_path(&lib).display(),
                error = %message,
                "clearing malformed pending unconfirm journal"
            );
            let _ = write_pending_unconfirms(tx, &BTreeMap::new());
            return Ok(DrainedUnconfirms::default());
        }
        Err(error) => {
            if strict {
                return Err(error);
            }
            tracing::warn!(
                path = %pending_unconfirm_path(&lib).display(),
                error = %error,
                "preserving pending unconfirm journal after read error"
            );
            return Ok(DrainedUnconfirms::default());
        }
    };
    let keys: Vec<String> = pending_map
        .iter()
        .filter(|(_, pending)| filter.matches(pending))
        .map(|(k, _)| k.clone())
        .collect();
    if keys.is_empty() {
        return Ok(DrainedUnconfirms::default());
    }
    let saved_edit = tx.review_edit.take();
    let result = (|| -> Result<DrainedUnconfirms> {
        let mut drained = DrainedUnconfirms::default();
        for key in keys {
            let Some(pending) = pending_map.get(&key).cloned() else {
                continue;
            };
            let entry_result: Result<Option<(MeetingId, Option<TranscriptRevision>)>> = (|| {
                let meeting = match lib.load_meeting(&pending.meeting_id) {
                    Ok(meeting) => meeting,
                    Err(Error::NotFound(_)) => {
                        cleanup_orphaned_pending_samples(tx, &pending, true)?;
                        clear_pending_unconfirm_best_effort(
                            tx,
                            &mut pending_map,
                            &key,
                            &pending.meeting_id,
                            &pending.previous_person_id,
                        );
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                };
                if !pending_matches_published_unconfirm(&meeting, &pending) {
                    let namespace_changed = meeting.speaker_namespace != pending.speaker_namespace;
                    let still_confirmed_as_previous =
                        meeting.speaker(pending.speaker_id).is_some_and(|speaker| {
                            speaker.assignment == Assignment::Confirmed
                                && speaker.person_id.as_ref() == Some(&pending.previous_person_id)
                        });
                    if namespace_changed {
                        cleanup_orphaned_pending_samples(tx, &pending, false)?;
                    } else if !still_confirmed_as_previous {
                        tracing::warn!(
                            meeting = %pending.meeting_id,
                            speaker = %pending.speaker_id,
                            person = %pending.previous_person_id,
                            "expiring pending unconfirm marker whose canonical rejection is no longer present"
                        );
                    }
                    clear_pending_unconfirm_best_effort(
                        tx,
                        &mut pending_map,
                        &key,
                        &pending.meeting_id,
                        &pending.previous_person_id,
                    );
                    return Ok(None);
                }
                check_meeting_write(&lib, &meeting)?;
                let speaker_confirmed_elsewhere = meeting
                    .speaker(pending.speaker_id)
                    .is_some_and(|speaker| speaker.assignment == Assignment::Confirmed);
                let (_, retained, _) = resume_pending_unconfirm(
                    tx,
                    index,
                    &meeting,
                    &pending,
                    &mut pending_map,
                    &key,
                    !speaker_confirmed_elsewhere,
                )?;
                Ok(Some((meeting.id.clone(), retained)))
            })(
            );
            match entry_result {
                Ok(Some((meeting_id, retained))) => {
                    drained.meetings.push(meeting_id);
                    if let Some(revision) = retained {
                        drained.publications.push(revision);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    if strict {
                        return Err(error);
                    }
                    tracing::warn!(
                        meeting = %pending.meeting_id,
                        speaker = %pending.speaker_id,
                        person = %pending.previous_person_id,
                        error = %error,
                        "skipping pending unconfirm cleanup after error; keeping marker for later retry"
                    );
                }
            }
        }
        Ok(drained)
    })();
    tx.review_edit = saved_edit;
    result
}

/// Finishes any interrupted unconfirm cleanups recorded in
/// `people/.unconfirm-pending.json` (best-effort per marker so one damaged
/// meeting or profile never stalls background `reidentify` for the rest of the
/// library). Returns repaired meeting IDs and retention-approved publications.
pub fn finish_pending_unconfirms(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
) -> Result<DrainedUnconfirms> {
    drain_pending_unconfirms(tx, index, PendingDrainFilter::All, false)
}

fn finish_pending_unconfirms_for_meeting(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
) -> Result<DrainedUnconfirms> {
    drain_pending_unconfirms(tx, index, PendingDrainFilter::Meeting(meeting_id), false)
}

pub(super) fn finish_pending_unconfirms_for_people(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    people: &[&PersonId],
) -> Result<DrainedUnconfirms> {
    drain_pending_unconfirms(tx, index, PendingDrainFilter::People(people), true)
}

/// Validates a fenced/revision-checked unconfirm request (for previews and
/// before calling [`unconfirm_speaker`]).
///
/// When the speaker is still confirmed, validates `fence`, `revision` and
/// `expected_person` against the canonical meeting. When the meeting already
/// published an unconfirm that stopped before finishing profile/index cleanup,
/// allows an exact retry matching the persisted original fence, revision and
/// previous person while still refusing stale or mismatched requests.
pub fn check_unconfirm_request(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    expected_person: Option<&str>,
    fence: Option<&SpeakerFence>,
    revision: Option<&str>,
) -> Result<UnconfirmPreview> {
    let meeting = lib.load_meeting(meeting_id)?;
    if meeting.speaker(speaker_id).is_none() {
        return Err(speaker_not_found(meeting_id, speaker_id));
    }
    let requested = speaker_id;
    let effective = effective_speaker(&meeting, requested);
    let speaker = meeting
        .speaker(effective)
        .ok_or_else(|| speaker_not_found(meeting_id, effective))?;
    if speaker.assignment == Assignment::Confirmed
        && let Some(previous) = speaker.person_id.as_ref()
    {
        if let Some(fence) = fence {
            check_speaker_fence(&meeting, fence)?;
        }
        if let Some(expected_rev) = revision {
            check_speaker_revision(&meeting, requested, expected_rev)?;
        }
        check_expected_person(lib, meeting_id, effective, previous, expected_person)?;
        return Ok(UnconfirmPreview {
            meeting_id: meeting_id.clone(),
            speaker_id: effective,
            redirected_from: (effective != requested).then_some(requested),
            previous_person_id: previous.clone(),
            resuming_pending: false,
        });
    }

    let pending_map = read_pending_unconfirms_or_warn(lib)?;
    let expected_pid = resolve_expected_person(lib, expected_person)?;
    if let Some((_, pending)) = find_resumable_pending(
        &pending_map,
        &meeting,
        requested,
        expected_pid.as_ref(),
        fence,
        revision,
    ) {
        if let Some(fence) = fence {
            check_pending_fence(meeting_id, &pending.original_fence, fence)?;
        }
        if let Some(expected_rev) = revision
            && pending
                .original_revisions
                .get(&requested)
                .map(String::as_str)
                != Some(expected_rev)
        {
            return Err(Error::Service {
                code: "speaker_changed",
                message: "The speaker changed. Read the meeting again before trying again.".into(),
            });
        }
        check_expected_person(
            lib,
            meeting_id,
            pending.speaker_id,
            &pending.previous_person_id,
            expected_person,
        )?;
        return Ok(UnconfirmPreview {
            meeting_id: meeting_id.clone(),
            speaker_id: pending.speaker_id,
            redirected_from: (pending.speaker_id != requested).then_some(requested),
            previous_person_id: pending.previous_person_id,
            resuming_pending: true,
        });
    }

    if let Some(fence) = fence {
        check_speaker_fence(&meeting, fence)?;
    }
    if let Some(expected_rev) = revision {
        check_speaker_revision(&meeting, requested, expected_rev)?;
    }
    Err(Error::InvalidInput(format!(
        "{meeting_id} {effective} is not confirmed"
    )))
}

/// Validates `fence`, `revision` and `expected_person` under the writer lock
/// and then runs [`unconfirm_speaker`], ensuring a fenced retry resumes the
/// exact pending marker that passed validation even when multiple markers
/// coexist for the same speaker and `expected_person` is omitted.
#[allow(clippy::too_many_arguments)]
pub fn unconfirm_speaker_checked(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    expected_person: Option<&str>,
    fence: Option<&SpeakerFence>,
    revision: Option<&str>,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<UnconfirmOutcome> {
    check_unconfirm_request(
        tx.library(),
        meeting_id,
        speaker_id,
        expected_person,
        fence,
        revision,
    )?;
    unconfirm_speaker_inner(
        tx,
        index,
        meeting_id,
        speaker_id,
        expected_person,
        fence,
        revision,
        model,
        thresholds,
    )
}

/// Removes a confirmed speaker assignment ("not this person"), remembers the
/// previous person as rejected for that speaker, drops that speaker's learned
/// samples (confirmed and weak, every model) and any kept-check record from
/// the previous person, re-resolves the speaker against the remaining people,
/// and requests background reevaluation.
///
/// When `expected_person` is given (ID, e-mail or name), refuses if the speaker
/// is no longer confirmed as that person. If an earlier unconfirm was
/// interrupted after publishing the canonical meeting, retrying resumes and
/// finishes the pending meeting-output/index/profile cleanup under the writer
/// lock.
#[allow(clippy::too_many_arguments)]
pub fn unconfirm_speaker(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    expected_person: Option<&str>,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<UnconfirmOutcome> {
    unconfirm_speaker_inner(
        tx,
        index,
        meeting_id,
        speaker_id,
        expected_person,
        None,
        None,
        model,
        thresholds,
    )
}

#[allow(clippy::too_many_arguments)]
fn unconfirm_speaker_inner(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    expected_person: Option<&str>,
    fence: Option<&SpeakerFence>,
    revision: Option<&str>,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<UnconfirmOutcome> {
    let lib = tx.library().clone();
    let mut meeting = lib.load_meeting(meeting_id)?;
    check_meeting_write(&lib, &meeting)?;
    if meeting.speaker(speaker_id).is_none() {
        return Err(speaker_not_found(meeting_id, speaker_id));
    }
    let requested = speaker_id;
    let speaker_id = effective_speaker(&meeting, requested);
    let redirected_from = (speaker_id != requested).then_some(requested);
    let speaker = meeting
        .speaker(speaker_id)
        .ok_or_else(|| speaker_not_found(meeting_id, speaker_id))?;
    let current = SpeakerState::of(speaker);
    let mut pending_map = read_pending_unconfirms_or_warn(&lib)?;

    let previous = match (&current.assignment, &current.person_id) {
        (Assignment::Confirmed, Some(p)) => {
            // Opportunistically finish any outstanding pending unconfirms for
            // this meeting before starting a new unconfirm (keys include
            // `previous_person_id`, so an unrecoverable marker for another
            // person is never overwritten).
            if pending_map.values().any(|pending| {
                pending.meeting_id == *meeting_id && pending.previous_person_id != *p
            }) {
                finish_pending_unconfirms_for_meeting(tx, index, meeting_id)?;
                pending_map = read_pending_unconfirms_or_warn(&lib)?;
            }
            p.clone()
        }
        _ => {
            // If an earlier unconfirm published the meeting but failed before
            // completing meeting outputs, SQLite indexing or profile cleanup,
            // finish it on retry.
            let expected_pid = resolve_expected_person(&lib, expected_person)?;
            let Some((matched_key, pending)) = find_resumable_pending(
                &pending_map,
                &meeting,
                requested,
                expected_pid.as_ref(),
                fence,
                revision,
            ) else {
                return Err(Error::InvalidInput(format!(
                    "{meeting_id} {speaker_id} is not confirmed"
                )));
            };
            check_expected_person(
                &lib,
                meeting_id,
                pending.speaker_id,
                &pending.previous_person_id,
                expected_person,
            )?;
            // A resumed unconfirm already published the meeting before retry, so
            // Undo cannot safely capture the pre-unconfirm baseline.
            if let Some(edit) = &mut tx.review_edit {
                edit.incomplete_baseline = true;
            }
            let (samples_removed, retained, learning) = resume_pending_unconfirm(
                tx,
                index,
                &meeting,
                &pending,
                &mut pending_map,
                &matched_key,
                true,
            )?;
            let after = SpeakerState::of(
                meeting
                    .speaker(pending.speaker_id)
                    .ok_or_else(|| speaker_not_found(meeting_id, pending.speaker_id))?,
            );
            return Ok(UnconfirmOutcome {
                retention: retained
                    .as_ref()
                    .and_then(TranscriptRevision::retention_target),
                previous_person_id: pending.previous_person_id,
                speaker_id: pending.speaker_id,
                redirected_from: (pending.speaker_id != requested).then_some(requested),
                after,
                separated: pending.separated,
                samples_removed: samples_removed.max(pending.removed_sample_ids.len()),
                learning,
            });
        }
    };
    let pending_key = pending_unconfirm_key(meeting_id, speaker_id, &previous);
    check_expected_person(&lib, meeting_id, speaker_id, &previous, expected_person)?;
    check_profile_write(&lib, &previous)?;

    let original_fence = SpeakerFence::of(&meeting);
    let mut original_revisions = BTreeMap::new();
    original_revisions.insert(speaker_id, speaker_revision(&meeting, speaker));

    let mut separated = Vec::new();
    let mut unconfirmed_members = Vec::new();
    if let Some(group) = meeting.speaker_groups.iter().find(|g| g.kept == speaker_id) {
        let proven = caption_proven(&lib, &meeting)?;
        for &m in &group.members {
            let Some(s) = meeting.speaker(m) else {
                continue;
            };
            original_revisions.insert(m, speaker_revision(&meeting, s));
            if s.assignment == Assignment::Confirmed && s.person_id.as_ref() == Some(&previous) {
                unconfirmed_members.push(m);
            } else if proven.get(&m) == Some(&previous) {
                separated.push(caption_separation(m, speaker_id, &previous));
            }
        }
    }
    // Preflight all profile reads and stage removals in memory before writing
    // anything so a read/validation error never drops voice evidence partway.
    let affected_speakers: Vec<SpeakerId> = std::iter::once(speaker_id)
        .chain(unconfirmed_members.iter().copied())
        .collect();
    let staged_profile = stage_unconfirm_profile_cleanup(
        &lib,
        &previous,
        &meeting,
        &affected_speakers,
        &BTreeSet::new(),
    )?;

    // Clear the group's confirmations and remember the rejection in memory
    // before re-resolving against the remaining non-rejected people.
    for sep in &separated {
        grouping::separate_member(&mut meeting, sep.speaker_id);
    }
    for &id in &affected_speakers {
        if let Some(s) = meeting.speaker_mut(id) {
            live_speaker::clear_name(s);
            s.live_promotion = None;
            s.live_speaker_override = true;
            s.review_dismissed_at = None;
            if !s.rejected_person_ids.contains(&previous) {
                s.rejected_person_ids.push(previous.clone());
            }
        }
    }

    // Re-resolve against the remaining non-rejected people (`previous` is
    // already in `rejections`, so it cannot be re-selected).
    let people = load_person_samples(&lib, model)?;
    let roster = meeting.roster_person_ids(lib.invitees_for_suggestions());
    let rejections = effective_rejections(&meeting, speaker_id);
    resolve_voice_of(
        &lib,
        &mut meeting,
        speaker_id,
        model,
        &rejections,
        thresholds,
        |_| Ok((people, roster)),
    )?;
    let after = SpeakerState::of(meeting.speaker(speaker_id).expect("existing speaker"));
    let changes = vec![SpeakerChange {
        meeting_id: meeting_id.clone(),
        speaker_id,
        before: current.clone(),
        after: after.clone(),
    }];
    // Stage and validate every weak-sample reconciliation target before
    // publishing any file so a mismatched target profile aborts cleanly.
    let staged_weak = stage_weak_samples_with_base(&lib, &meeting, &changes, false, |id| {
        (id == &previous).then_some(&staged_profile.voiceprints)
    })?;

    meeting.set_generated_stale();
    let revision = TranscriptRevision::capture(&meeting)?;
    // Record recheck requests before publishing any file changes.
    let learning = learning::request_for_publication(tx, model, &revision)?;
    let extra_models: BTreeSet<String> = staged_profile
        .dropped_models
        .iter()
        .filter(|m| m.as_str() != model)
        .cloned()
        .collect();
    if !extra_models.is_empty() {
        learning::request_all(tx, extra_models)?;
    }

    // Persist pending cleanup state before saving the canonical meeting so any
    // failure during or after meeting publication can be resumed safely.
    pending_map.insert(
        pending_key.clone(),
        PendingUnconfirm {
            meeting_id: meeting_id.clone(),
            speaker_id,
            speaker_namespace: meeting.speaker_namespace.clone(),
            previous_person_id: previous.clone(),
            affected_speakers,
            removed_sample_ids: staged_profile.removed_sample_ids.clone(),
            model: model.to_owned(),
            dropped_models: staged_profile.dropped_models.clone(),
            before_state: current,
            original_fence,
            original_revisions,
            separated: separated.clone(),
            publication: Some(revision.clone()),
            search_confirmation: tx.learning_search_confirmation.clone(),
        },
    );
    write_pending_unconfirms(tx, &pending_map)?;

    meeting.updated_at = schema::now();
    if let Err(error) = tx.save_meeting(&meeting) {
        // `save_meeting` writes canonical `meeting.json` before `meeting.md`,
        // templates, and the ledger. Only discard the pending marker if the
        // canonical meeting still confirms `previous`; if `meeting.json` was
        // already updated, keep the marker so retry or auto-recovery finishes
        // the remaining outputs, index, and profile cleanup.
        let still_confirmed = lib.load_meeting(meeting_id).is_ok_and(|saved| {
            saved.speaker_namespace == meeting.speaker_namespace
                && saved.speaker(speaker_id).is_some_and(|s| {
                    s.assignment == Assignment::Confirmed && s.person_id.as_ref() == Some(&previous)
                })
        });
        if still_confirmed {
            pending_map.remove(&pending_key);
            let _ = write_pending_unconfirms(tx, &pending_map);
        }
        return Err(error);
    }
    #[cfg(test)]
    if let Some(hook) = AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| cell.borrow_mut().take()) {
        hook()?;
    }
    let samples_removed = finish_unconfirm_cleanup(
        tx,
        index,
        &meeting,
        &previous,
        Some(staged_profile),
        staged_weak,
    )?;
    clear_pending_unconfirm_best_effort(tx, &mut pending_map, &pending_key, meeting_id, &previous);

    Ok(UnconfirmOutcome {
        retention: revision.retention_target(),
        previous_person_id: previous,
        speaker_id,
        redirected_from,
        after,
        separated,
        samples_removed,
        learning,
    })
}

/// Pending occurrences, with the same classification used by Review.
pub fn review_queue(lib: &Library, limit: Option<usize>) -> Result<Vec<ReviewEntry>> {
    let mut queue = configured_review_queue(lib, &Config::default())?;
    if let Some(limit) = limit {
        let mut primary = 0;
        queue.entries.retain(|entry| {
            if entry.without_transcript || entry.too_short {
                return true;
            }
            primary += 1;
            primary <= limit
        });
    }
    Ok(queue.entries)
}

/// Canonical meeting reads shared by one detailed Review snapshot. Reads and
/// failures are scoped to the snapshot so a later reload sees current files.
pub struct ReviewFiles<'a> {
    lib: &'a Library,
    lookup: Option<Result<crate::library::MeetingLookup<'a>>>,
    meetings: HashMap<MeetingId, Result<(PathBuf, Arc<Meeting>)>>,
}

impl<'a> ReviewFiles<'a> {
    pub fn new(lib: &'a Library) -> Self {
        Self {
            lib,
            lookup: None,
            meetings: HashMap::new(),
        }
    }

    pub fn find(&mut self, id: &MeetingId) -> Result<&(PathBuf, Arc<Meeting>), &Error> {
        if self.meetings.contains_key(id) {
            return self.meetings[id].as_ref();
        }
        let lookup = self
            .lookup
            .get_or_insert_with(|| self.lib.meeting_lookup())
            .as_ref()?;
        self.meetings
            .entry(id.clone())
            .or_insert_with(|| {
                lookup
                    .find_without_words(id)
                    .map(|(dir, meeting)| (dir, Arc::new(meeting)))
            })
            .as_ref()
    }

    /// [`clip_of_sample`], reading a legacy sample's meeting through this
    /// snapshot (once per meeting).
    pub(crate) fn sample_clip(
        &mut self,
        person: &PersonId,
        src: &VoiceprintSource,
    ) -> Option<Clip> {
        let meeting = match src
            .meeting_id
            .as_ref()
            .filter(|_| sample_reads_meeting(src))
        {
            Some(id) => self.find(id).ok().map(|(_, meeting)| meeting.as_ref()),
            None => None,
        };
        clip_of_sample_in_meeting(meeting, person, src)
    }
}

pub struct ReviewQueue {
    pub entries: Vec<ReviewEntry>,
    pub groups: Result<Vec<IdentityGroup>>,
}

pub fn configured_review_queue(lib: &Library, config: &Config) -> Result<ReviewQueue> {
    configured_review_queue_using(lib, config, &mut ReviewFiles::new(lib))
}

/// Entry-only review queue for callers that never inspect identity groups
/// (e.g. `speakers review`). Grouping affects entry classification exclusively
/// through short-voice promotion, so when no entry is initially `too_short`,
/// skip complete-link vector clustering entirely.
/// Shares `files` with sibling review queries.
pub fn configured_review_entries_using(
    lib: &Library,
    config: &Config,
    files: &mut ReviewFiles<'_>,
) -> Result<Vec<ReviewEntry>> {
    let min = config.review_min_speech_s();
    let entries = read_review_entries(lib, min, files)?;
    if !entries.iter().any(|entry| entry.too_short) {
        return Ok(entries);
    }
    let model = &config.profile.speaker_embedding;
    let groups = identity_review::identity_groups_using(
        lib,
        &entries,
        model,
        config.thresholds(model).as_ref(),
        files,
    );
    Ok(finish_review_queue(entries, groups, min).entries)
}

pub fn configured_review_queue_using(
    lib: &Library,
    config: &Config,
    files: &mut ReviewFiles<'_>,
) -> Result<ReviewQueue> {
    let min = config.review_min_speech_s();
    let entries = read_review_entries(lib, min, files)?;
    let model = &config.profile.speaker_embedding;
    let groups = identity_review::identity_groups_using(
        lib,
        &entries,
        model,
        config.thresholds(model).as_ref(),
        files,
    );
    Ok(finish_review_queue(entries, groups, min))
}

fn finish_review_queue(
    mut entries: Vec<ReviewEntry>,
    groups: Result<Vec<IdentityGroup>>,
    min: f64,
) -> ReviewQueue {
    if let Ok(groups) = &groups {
        let candidates: HashSet<_> = entries
            .iter()
            .filter(|entry| entry.too_short)
            .map(|entry| (&entry.item.meeting_id, entry.item.speaker_id))
            .collect();
        // One protected occurrence keeps the whole voice actionable. Even
        // if each occurrence is short, their combined speech may suffice.
        let promoted: HashSet<_> = groups
            .iter()
            .filter(|group| {
                group.talk_s >= min
                    || group
                        .occurrences
                        .iter()
                        .any(|occ| !candidates.contains(&occ.key()))
            })
            .flat_map(|group| group.occurrences.iter().map(IdentityOccurrence::key))
            .collect();
        for entry in &mut entries {
            if promoted.contains(&(&entry.item.meeting_id, entry.item.speaker_id)) {
                entry.too_short = false;
                entry.short_target = None;
            }
        }
    } else {
        // If the evidence could not be compared, keep those rows actionable.
        for entry in &mut entries {
            entry.too_short = false;
            entry.short_target = None;
        }
    }
    entries.sort_by_key(|entry| entry.too_short);
    ReviewQueue { entries, groups }
}

fn add_review_items(
    meeting: &Meeting,
    people: &crate::render::PeopleLookup,
    items: &mut Vec<ReviewItem>,
) {
    for speaker in effective_speakers(meeting) {
        let person = speaker.person_id.as_ref().and_then(|id| people.get(id));
        let is_candidate = !matches!(speaker.assignment, Assignment::Confirmed | Assignment::Auto)
            || person.is_some_and(|p| p.needs_review)
            || (speaker.assignment == Assignment::Auto && person.is_none());
        if !is_candidate {
            continue;
        }
        let suggested_person_id = speaker.suggestion.as_ref().map(|s| s.person_id.clone());
        items.push(ReviewItem {
            meeting_id: meeting.id.clone(),
            meeting_title: meeting.title.clone(),
            started_at: meeting.started_at,
            speaker_id: speaker.id,
            talk_s: effective_talk_s(meeting, speaker.id),
            assignment: speaker.assignment,
            person_id: speaker.person_id.clone(),
            person_name: person.and_then(display_name_for),
            score: speaker.score,
            suggested_name: suggested_person_id
                .as_ref()
                .and_then(|id| people.get(id))
                .and_then(display_name_for),
            suggested_person_id,
            suggested_score: speaker.suggestion.as_ref().map(|s| s.score),
        });
    }
}

fn review_item_order(a: &ReviewItem, b: &ReviewItem) -> std::cmp::Ordering {
    b.talk_s
        .total_cmp(&a.talk_s)
        .then_with(|| b.started_at.cmp(&a.started_at))
        .then_with(|| a.meeting_id.cmp(&b.meeting_id))
        .then_with(|| a.speaker_id.to_string().cmp(&b.speaker_id.to_string()))
}

// A pending write can add a candidate as well as remove one. Replace the
// whole meeting before ordering and grouping. Preserve the error row for
// unreadable files, but remove a meeting known to be gone.
fn pending_review_items(
    lib: &Library,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
) -> Result<(HashSet<MeetingId>, Vec<ReviewItem>)> {
    let mut replaced = HashSet::new();
    let mut items = Vec::new();
    for id in pending {
        match files.find(id) {
            Ok((_, meeting)) => {
                let people =
                    lib.people_lookup_for_ids(effective_speakers(meeting).flat_map(|s| {
                        s.person_id
                            .iter()
                            .chain(s.suggestion.iter().map(|suggestion| &suggestion.person_id))
                    }))?;
                add_review_items(meeting, &people, &mut items);
            }
            Err(Error::NotFound(_)) => {}
            Err(_) => continue,
        }
        replaced.insert(id.clone());
    }
    Ok((replaced, items))
}

fn canonical_review_items(lib: &Library, files: &mut ReviewFiles<'_>) -> Result<Vec<ReviewItem>> {
    let people = lib.people_lookup()?;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for dir in lib.list_meeting_dirs()? {
        // Ignore non-canonical copies (e.g. a restored `backup/` folder that
        // sorts before the authoritative `<date>-<slug>-<id>` folder) before
        // reading `meeting.json`.
        let Some(folder_id) = crate::lifecycle::meeting_id_of_folder(&dir) else {
            continue;
        };
        let meeting = match lib.load_meeting_without_words_at(&dir) {
            Ok(meeting) => meeting,
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "skipping an unreadable meeting in speaker review"
                );
                continue;
            }
        };
        if meeting.id != folder_id {
            continue;
        }
        if !seen.insert(meeting.id.clone()) {
            continue;
        }
        add_review_items(&meeting, &people, &mut items);
        files
            .meetings
            .insert(meeting.id.clone(), Ok((dir, Arc::new(meeting))));
    }
    items.sort_by(review_item_order);
    Ok(items)
}

fn read_review_entries(
    lib: &Library,
    min_speech_s: f64,
    files: &mut ReviewFiles<'_>,
) -> Result<Vec<ReviewEntry>> {
    let pending = Index::pending_review_state(lib.root())?;
    let items = if pending.rebuild {
        canonical_review_items(lib, files)?
    } else {
        match Index::open_unmigrated(lib.root()) {
            Ok(index) => {
                let mut items = index.review_queue(None)?;
                if !pending.meetings.is_empty() {
                    let (replaced, current) = pending_review_items(lib, &pending.meetings, files)?;
                    items.retain(|item| !replaced.contains(&item.meeting_id));
                    items.extend(current);
                    items.sort_by(review_item_order);
                }
                items
            }
            Err(Error::NotFound(_)) => canonical_review_items(lib, files)?,
            Err(error) => return Err(error),
        }
    };
    review_entries(lib, items, min_speech_s, files)
}

fn review_entries(
    lib: &Library,
    items: Vec<crate::index::ReviewItem>,
    min_speech_s: f64,
    files: &mut ReviewFiles<'_>,
) -> Result<Vec<ReviewEntry>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(items.len());
    let mut people = None;
    let mut evidence_by_meeting: HashMap<MeetingId, UserSpeakerEvidence> = HashMap::new();
    for mut item in items {
        let meeting = files.find(&item.meeting_id);
        let placement = review_placement_with_evidence(
            meeting
                .as_ref()
                .ok()
                .map(|(dir, m)| (dir.as_path(), m.as_ref())),
            item.speaker_id,
            min_speech_s,
            &mut evidence_by_meeting,
        );
        if placement == ReviewPlacement::Hidden {
            continue;
        }
        let without_transcript = placement == ReviewPlacement::WithoutTranscript;
        let too_short = placement == ReviewPlacement::TooShort;
        let mut short_target = None;
        if without_transcript || too_short {
            // These groups describe current canonical clusters, including
            // when the index still holds older identity or duration evidence.
            let (_, m) = meeting.as_ref().expect("classification requires a meeting");
            let speaker = m
                .speaker(item.speaker_id)
                .expect("classification requires a speaker");
            item.meeting_title.clone_from(&m.title);
            item.started_at = m.started_at;
            item.talk_s = effective_talk_s(m, item.speaker_id);
            item.assignment = speaker.assignment;
            item.person_id.clone_from(&speaker.person_id);
            item.person_name = None;
            item.suggested_person_id = speaker.suggestion.as_ref().map(|s| s.person_id.clone());
            item.suggested_name = None;
            if too_short {
                let evidence = evidence_by_meeting
                    .entry(m.id.clone())
                    .or_insert_with(|| UserSpeakerEvidence::of(m));
                short_target = Some(ShortReviewTarget {
                    meeting_id: m.id.clone(),
                    speaker_id: speaker.id,
                    revision: short_review::revision_with_evidence(m, speaker.id, evidence)?,
                });
            }
        }
        let (sample_text, sample_text_error) = match meeting {
            Ok((_, m)) => (
                m.segments
                    .iter()
                    .filter(|s| {
                        s.speaker.map(|id| effective_speaker(m, id)) == Some(item.speaker_id)
                    })
                    .take(REVIEW_SAMPLE_SEGMENTS)
                    .map(|s| s.text.clone())
                    .collect(),
                None,
            ),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };
        let speaker = meeting
            .as_ref()
            .ok()
            .and_then(|(_, meeting)| meeting.speaker(item.speaker_id));
        // The index has no score provenance. Only display a score from
        // a readable speaker still pointing to the displayed person.
        item.suggested_score = speaker.and_then(|s| {
            let suggestion = s.suggestion.as_ref()?;
            s.voice_score(
                (Some(&suggestion.person_id) == item.suggested_person_id.as_ref())
                    .then_some(suggestion.score),
            )
        });
        item.score = speaker
            .filter(|s| s.person_id == item.person_id)
            .and_then(|s| s.voice_score(s.score));
        let live_suggestion_lines = speaker.and_then(|speaker| speaker.live_suggestion_lines);
        let mut conflict_names = BTreeMap::new();
        let identity_conflict = if let Some(conflict) =
            speaker.and_then(|speaker| speaker.identity_conflict.as_ref())
        {
            if people.is_none() {
                people = Some(lib.people_lookup()?);
            }
            conflict_names = identity_conflict::conflict_names(
                conflict.people(),
                people.as_ref().expect("loaded above"),
            );
            Some(conflict.message(item.speaker_id, &identity_conflict::labels(&conflict_names)))
        } else {
            None
        };
        out.push(ReviewEntry {
            item,
            sample_text,
            sample_text_error,
            without_transcript,
            too_short,
            short_target,
            live_suggestion_lines,
            identity_conflict,
            conflict_names,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewPlacement {
    Hidden,
    Primary,
    WithoutTranscript,
    TooShort,
}

fn review_placement(
    meeting: Option<(&Path, &Meeting)>,
    id: SpeakerId,
    min_speech_s: f64,
) -> ReviewPlacement {
    let Some((dir, meeting)) = meeting else {
        return ReviewPlacement::Primary;
    };
    let evidence = ReviewEvidence::of(meeting, id);
    evidence.placement(effective_talk_s(meeting, id), min_speech_s, || {
        ReviewAudio::of(meeting).map_or(Some(false), |audio| audio.presence(dir))
    })
}

fn review_placement_with_evidence(
    meeting: Option<(&Path, &Meeting)>,
    id: SpeakerId,
    min_speech_s: f64,
    evidence_by_meeting: &mut HashMap<MeetingId, UserSpeakerEvidence>,
) -> ReviewPlacement {
    let Some((dir, meeting)) = meeting else {
        return ReviewPlacement::Primary;
    };
    let user_evidence = (!meeting.utterance_people.is_empty()).then(|| {
        evidence_by_meeting
            .entry(meeting.id.clone())
            .or_insert_with(|| UserSpeakerEvidence::of(meeting)) as &UserSpeakerEvidence
    });
    let has_segment = first_speaker_segment(meeting, id).is_some();
    let evidence = match user_evidence {
        Some(user_evidence) => {
            ReviewEvidence::of_with_evidence(meeting, id, has_segment, user_evidence)
        }
        None => ReviewEvidence::of_with_segment(meeting, id, has_segment),
    };
    evidence.placement(effective_talk_s(meeting, id), min_speech_s, || {
        ReviewAudio::of(meeting).map_or(Some(false), |audio| audio.presence(dir))
    })
}

/// Meeting-side inputs to the same placement rule used by the full queue
/// and the index-only count. The threshold and audio presence are live.
#[derive(Serialize, Deserialize)]
pub(crate) struct ReviewEvidence {
    pub dismissed: bool,
    has_segment: bool,
    clean_sample: bool,
    without_transcript: bool,
    short_eligible: bool,
}

impl ReviewEvidence {
    pub(crate) fn of(meeting: &Meeting, id: SpeakerId) -> Self {
        let has_segment = first_speaker_segment(meeting, id).is_some();
        Self::of_with_segment(meeting, id, has_segment)
    }

    pub(crate) fn of_with_segment(meeting: &Meeting, id: SpeakerId, has_segment: bool) -> Self {
        Self::build(meeting, id, has_segment, None)
    }

    pub(crate) fn of_with_evidence(
        meeting: &Meeting,
        id: SpeakerId,
        has_segment: bool,
        user_evidence: &UserSpeakerEvidence,
    ) -> Self {
        Self::build(meeting, id, has_segment, Some(user_evidence))
    }

    fn build(
        meeting: &Meeting,
        id: SpeakerId,
        has_segment: bool,
        user_evidence: Option<&UserSpeakerEvidence>,
    ) -> Self {
        Self {
            dismissed: is_grouped_member(meeting, id) || review_dismissed(meeting, id),
            has_segment,
            clean_sample: !has_segment
                && review::diarized_sample_ranges(meeting, id).next().is_some(),
            without_transcript: meeting.processing.status == ProcessingStatus::Done
                && meeting.speaker(id).is_some_and(|speaker| {
                    matches!(speaker.assignment, Assignment::None | Assignment::Suggested)
                        && visible_identity_conflict(meeting, speaker).is_none()
                })
                && !has_segment,
            short_eligible: review_short_eligible_with_evidence(meeting, id, user_evidence),
        }
    }

    pub(crate) fn needs_audio_presence(&self) -> bool {
        self.without_transcript && self.clean_sample
    }

    fn placement(
        &self,
        talk_s: f64,
        min: f64,
        audio_presence: impl FnOnce() -> Option<bool>,
    ) -> ReviewPlacement {
        if self.dismissed {
            return ReviewPlacement::Hidden;
        }
        let audio = if self.needs_audio_presence() {
            audio_presence()
        } else {
            Some(false)
        };
        if self.without_transcript && (!self.clean_sample || audio == Some(false)) {
            ReviewPlacement::WithoutTranscript
        } else if self.short_eligible
            && (0.0..min).contains(&talk_s)
            && (self.has_segment || audio == Some(true))
        {
            ReviewPlacement::TooShort
        } else {
            ReviewPlacement::Primary
        }
    }
}

/// Only completed, unnamed canonical voices with no suggestion or conflict
/// qualify. The shown speaker's effective talk time is evaluated separately.
fn review_short_eligible_with_evidence(
    meeting: &Meeting,
    id: SpeakerId,
    user_evidence: Option<&UserSpeakerEvidence>,
) -> bool {
    let unnamed = |speaker: &Speaker| {
        speaker.assignment == Assignment::None
            && speaker.person_id.is_none()
            && speaker.suggestion.is_none()
            && speaker.live_suggestion_lines.is_none()
    };
    meeting.processing.status == ProcessingStatus::Done
        && meeting
            .speaker(id)
            .is_some_and(|speaker| unnamed(speaker) && speaker.identity_conflict.is_none())
        && group_of(meeting, id).is_none_or(|group| {
            group
                .members
                .iter()
                .all(|member| meeting.speaker(*member).is_some_and(unnamed))
        })
        && (meeting.utterance_people.is_empty()
            || match user_evidence {
                Some(ev) => ev.conflict(meeting, id, None).is_none(),
                None => UserSpeakerEvidence::of(meeting)
                    .conflict(meeting, id, None)
                    .is_none(),
            })
}

#[derive(Serialize, Deserialize)]
pub(crate) enum ReviewAudio {
    Recording(PathBuf),
    Sources(Vec<PathBuf>),
}

impl ReviewAudio {
    pub(crate) fn of(meeting: &Meeting) -> Option<Self> {
        let recording = meeting.recording.as_ref()?;
        if recording.state != RecordingState::Available {
            return None;
        }
        Some(if recording.sources.is_empty() {
            Self::Recording(recording.path.clone())
        } else {
            Self::Sources(recording.sources.iter().map(|s| s.path.clone()).collect())
        })
    }

    fn presence(&self, dir: &Path) -> Option<bool> {
        match self {
            Self::Recording(path) => dir.join(path).try_exists().ok(),
            Self::Sources(paths) => {
                let mut unknown = false;
                for path in paths {
                    match path.try_exists() {
                        Ok(false) => return Some(false),
                        Err(_) => unknown = true,
                        Ok(true) => {}
                    }
                }
                (!unknown).then_some(true)
            }
        }
    }
}

fn indexed_review_queue(
    lib: &Library,
    index: &Index,
    config: &Config,
    naming_only: bool,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
) -> Result<ReviewQueue> {
    let mut used_disk_probe = false;
    indexed_review_queue_tracked(
        lib,
        index,
        config,
        naming_only,
        pending,
        files,
        &mut used_disk_probe,
    )
}

fn indexed_review_queue_tracked(
    lib: &Library,
    index: &Index,
    config: &Config,
    naming_only: bool,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
    used_disk_probe: &mut bool,
) -> Result<ReviewQueue> {
    let min = config.review_min_speech_s();
    let (entries, grouping) =
        indexed_review_entries(lib, index, min, pending, files, used_disk_probe)?;
    let model = &config.profile.speaker_embedding;
    let groups = if naming_only && !entries.iter().any(|entry| entry.too_short) {
        Ok(Vec::new())
    } else {
        identity_review::indexed_groups(grouping, model, config.thresholds(model).as_ref())
    };
    Ok(finish_review_queue(entries, groups, min))
}

/// Group evidence with the seconds each voice spoke.
type Grouping = Vec<(GroupEvidence, f64)>;

/// The queue's entries and what groups them, from the index. The `pending`
/// meetings are read from their files.
fn indexed_review_entries(
    lib: &Library,
    index: &Index,
    min: f64,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
    used_disk_probe: &mut bool,
) -> Result<(Vec<ReviewEntry>, Grouping)> {
    let mut entries = Vec::new();
    let mut grouping = Vec::new();
    let mut audio_presence = HashMap::new();
    let mut rows = index
        .indexed_review_candidates()?
        .into_iter()
        .map(|row| {
            let indexed = (!pending.contains(&row.item.meeting_id)).then_some((
                row.evidence,
                row.group,
                row.audio,
                row.dir,
            ));
            (row.item, indexed)
        })
        .collect::<Vec<_>>();
    if !pending.is_empty() {
        *used_disk_probe = true;
        let (replaced, current) = pending_review_items(lib, pending, files)?;
        rows.retain(|(item, _)| !replaced.contains(&item.meeting_id));
        rows.extend(current.into_iter().map(|item| (item, None)));
        rows.sort_by(|a, b| review_item_order(&a.0, &b.0));
    }
    for (item, indexed) in rows {
        let (placement, evidence) = if let Some((evidence, group, audio, dir)) = indexed {
            let placement = evidence.placement(item.talk_s, min, || {
                *used_disk_probe = true;
                *audio_presence
                    .entry(item.meeting_id.clone())
                    .or_insert_with(|| {
                        audio.map_or(Some(false), |audio| audio.presence(&lib.root().join(dir)))
                    })
            });
            (placement, group)
        } else {
            let current = files.find(&item.meeting_id).ok();
            let placement = review_placement(
                current.map(|(dir, meeting)| (dir.as_path(), meeting.as_ref())),
                item.speaker_id,
                min,
            );
            let evidence = if let Some((_, meeting)) = current
                && matches!(
                    placement,
                    ReviewPlacement::Primary | ReviewPlacement::TooShort
                )
                && !identity_review::settled_auto_name(lib, meeting, item.speaker_id)
            {
                GroupEvidence::for_index(meeting, item.speaker_id)?
            } else {
                None
            };
            (placement, evidence)
        };
        if placement == ReviewPlacement::Hidden {
            continue;
        }
        let without_transcript = placement == ReviewPlacement::WithoutTranscript;
        if !without_transcript && let Some(evidence) = evidence {
            grouping.push((evidence, item.talk_s));
        }
        entries.push(ReviewEntry {
            item,
            sample_text: Vec::new(),
            sample_text_error: None,
            without_transcript,
            too_short: placement == ReviewPlacement::TooShort,
            short_target: None,
            live_suggestion_lines: None,
            identity_conflict: None,
            conflict_names: BTreeMap::new(),
        });
    }
    Ok((entries, grouping))
}

/// Counts the cards that have a decision waiting. A recurring voice counts
/// once, and a pending merge replaces the disabled duplicate decisions.
fn review_decision_count(
    queue: &ReviewQueue,
    identity_check_groups: usize,
    duplicates: usize,
    merge_pending: bool,
    live_review_meetings: usize,
) -> usize {
    naming_count(queue, false)
        + identity_check_groups
        + if merge_pending { 1 } else { duplicates }
        + live_review_meetings
}

/// Actionable voices in `queue`, a recurring voice counted once. When
/// `only_unnamed` is true, counts only entries whose voice still needs a name.
fn naming_count(queue: &ReviewQueue, only_unnamed: bool) -> usize {
    let folded: HashSet<_> = queue
        .groups
        .as_deref()
        .unwrap_or_default()
        .iter()
        .flat_map(|group| {
            group
                .occurrences
                .iter()
                .skip(1)
                .map(IdentityOccurrence::key)
        })
        .collect();
    queue
        .entries
        .iter()
        .filter(|entry| {
            let matches = if only_unnamed {
                entry.needs_name()
            } else {
                entry.is_actionable()
            };
            matches && !folded.contains(&(&entry.item.meeting_id, entry.item.speaker_id))
        })
        .count()
}

/// The Review surfaces and their shared count use the same snapshot. A
/// failed auxiliary comparison stays visible as a section-specific error.
pub struct ReviewWork {
    pub queue: ReviewQueue,
    pub identity_checks: Result<IdentityChecks>,
    pub duplicates: Result<Vec<PersonDuplicate>>,
    pub pending_merge: Option<MergePeople>,
    pub live: Vec<crate::live_identity::LiveReviewMeeting>,
    pub latest_live_naming: Option<crate::live_identity::RecordedSpeakerNaming>,
}

impl ReviewWork {
    pub fn decision_count(&self) -> usize {
        review_decision_count(
            &self.queue,
            self.identity_checks
                .as_ref()
                .map_or(0, |checks| checks.groups.len()),
            self.duplicates.as_ref().map_or(0, Vec::len),
            self.pending_merge.is_some(),
            self.live.len(),
        )
    }
}

fn review_index(lib: &Library) -> Result<(BTreeSet<MeetingId>, Option<Index>)> {
    let pending = Index::pending_review_state(lib.root())?;
    let index = if pending.rebuild {
        None
    } else {
        match Index::open_readonly(lib.root()) {
            Ok(index) if index.review_evidence_ready()? => Some(index),
            _ => None,
        }
    };
    Ok((pending.meetings, index))
}

pub fn review_work(lib: &Library, config: &Config) -> Result<ReviewWork> {
    review_work_using(lib, config, &mut ReviewFiles::new(lib))
}

pub fn review_work_using(
    lib: &Library,
    config: &Config,
    files: &mut ReviewFiles<'_>,
) -> Result<ReviewWork> {
    let queue = configured_review_queue_using(lib, config, files)?;
    let model = &config.profile.speaker_embedding;
    let thresholds = config.thresholds(model);
    let (pending, index) = review_index(lib)?;
    let identity_checks = match &index {
        Some(index) => identity_checks::indexed_checks(lib, index, config, &pending, files, true),
        None => identity_checks(lib, None, config),
    };
    let (pending_merge, duplicates) = match pending_person_merge(lib) {
        Ok(pending) => (
            pending,
            person_merge::review_person_duplicates(lib, model, thresholds.as_ref(), files),
        ),
        Err(error) => (None, Err(error)),
    };
    let (live, namings) = match &index {
        Some(index) => live_reviews_and_namings_from_index(index, &pending, files)?,
        None => crate::live_identity::live_reviews_and_namings(lib)?,
    };
    Ok(ReviewWork {
        queue,
        identity_checks,
        duplicates,
        pending_merge,
        live,
        latest_live_naming: namings.into_iter().next(),
    })
}

fn live_reviews_and_namings_from_index(
    index: &Index,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
) -> Result<(
    Vec<crate::live_identity::LiveReviewMeeting>,
    Vec<crate::live_identity::RecordedSpeakerNaming>,
)> {
    let mut snapshot = crate::live_identity::LiveReviewSnapshot::default();
    let mut candidates = pending.clone();
    candidates.extend(index.live_review_or_naming_ids()?);
    for id in candidates {
        if let Ok((_, meeting)) = files.find(&id) {
            snapshot.add(meeting);
        }
    }
    Ok(snapshot.finish())
}

/// Fast indexed live-review & live-naming reader shared by CLI, MCP, and app:
/// uses the SQLite index (`has_live_review`/`has_live_naming`) plus pending
/// repair IDs when ready, falling back to the full canonical scan otherwise.
pub fn live_reviews_and_namings_indexed(
    lib: &Library,
) -> Result<(
    Vec<crate::live_identity::LiveReviewMeeting>,
    Vec<crate::live_identity::RecordedSpeakerNaming>,
)> {
    let (pending, index) = review_index(lib)?;
    if let Some(index) = index {
        let mut files = ReviewFiles::new(lib);
        live_reviews_and_namings_from_index(&index, &pending, &mut files)
    } else {
        crate::live_identity::live_reviews_and_namings(lib)
    }
}

pub fn review_count(lib: &Library, config: &Config) -> Result<usize> {
    let index = match Index::open_readonly(lib.root()) {
        Ok(index) => index,
        Err(Error::NotFound(_)) => {
            return Ok(review_work(lib, config)?.decision_count());
        }
        Err(error) => return Err(error),
    };
    index.read_snapshot_without_vectors(|| {
        let pending_state = Index::pending_review_state(lib.root())?;
        if pending_state.rebuild || !index.review_evidence_ready()? {
            return Ok(review_work(lib, config)?.decision_count());
        }
        let pending = pending_state.meetings;
        let mut files = ReviewFiles::new(lib);
        let queue = indexed_review_queue(lib, &index, config, false, &pending, &mut files)?;
        let checks =
            identity_checks::indexed_checks(lib, &index, config, &pending, &mut files, false)
                .map_or(0, |checks| checks.groups.len());
        let model = &config.profile.speaker_embedding;
        let (merge_pending, duplicates) = match pending_person_merge(lib) {
            Ok(Some(_)) => (true, 0),
            Ok(None) => (
                false,
                person_merge::review_person_duplicate_count(
                    lib,
                    model,
                    config.thresholds(model).as_ref(),
                )
                .unwrap_or(0),
            ),
            Err(_) => (false, 0),
        };
        Ok(review_decision_count(
            &queue,
            checks,
            duplicates,
            merge_pending,
            index.live_review_meeting_count(&pending)?
                + pending
                    .iter()
                    .filter(|id| {
                        files.find(id).is_ok_and(|(_, meeting)| {
                            crate::live_identity::has_live_review(meeting)
                        })
                    })
                    .count(),
        ))
    })
}

/// Voices waiting for a name in Review: actionable unnamed speakers, a
/// recurring voice once. Identity checks, duplicate people, a pending merge
/// and live reviews are not voices to name and are left out.
pub fn voices_needing_names(lib: &Library, config: &Config) -> Result<usize> {
    let unindexed = || Ok(naming_count(&configured_review_queue(lib, config)?, true));
    let index = match Index::open_readonly(lib.root()) {
        Ok(index) => index,
        Err(Error::NotFound(_)) => return unindexed(),
        Err(error) => return Err(error),
    };
    index.read_snapshot_without_vectors(|| {
        let pending_state = Index::pending_review_state(lib.root())?;
        if pending_state.rebuild || !index.review_evidence_ready()? {
            return unindexed();
        }
        let pending = pending_state.meetings;
        let mut files = ReviewFiles::new(lib);
        let queue = indexed_review_queue(lib, &index, config, false, &pending, &mut files)?;
        Ok(naming_count(&queue, true))
    })
}

/// Placement for meeting surfaces, using the same evidence and recurring
/// voice promotion as the Review queue, while also reporting whether any
/// on-disk probe (pending meeting or audio-file presence check) ran so callers
/// can safely cache index-pure snapshots by [`crate::index::IndexRevision`].
pub(crate) fn indexed_meeting_naming_queue_tracked(
    lib: &Library,
    index: &Index,
    config: &Config,
    pending: &BTreeSet<MeetingId>,
) -> Result<(ReviewQueue, bool)> {
    let mut used_disk_probe = !pending.is_empty();
    let queue = indexed_review_queue_tracked(
        lib,
        index,
        config,
        true,
        pending,
        &mut ReviewFiles::new(lib),
        &mut used_disk_probe,
    )?;
    Ok((queue, used_disk_probe))
}

/// Placement of a meeting's unnamed voices in Review.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MeetingVoiceReview {
    pub needs_names: Vec<SpeakerId>,
    pub too_short: Vec<SpeakerId>,
}

#[derive(PartialEq, Eq)]
struct MeetingVoiceReviewsCacheKey {
    lib_root: std::path::PathBuf,
    revision: crate::index::IndexRevision,
    min_speech_bits: u64,
    speaker_model: String,
    auto_name_bits: Option<u32>,
}

struct CachedMeetingVoiceReviews {
    key: MeetingVoiceReviewsCacheKey,
    reviews: std::sync::Arc<BTreeMap<MeetingId, MeetingVoiceReview>>,
}

static MEETING_VOICE_REVIEWS_CACHE: std::sync::Mutex<
    std::collections::VecDeque<CachedMeetingVoiceReviews>,
> = std::sync::Mutex::new(std::collections::VecDeque::new());

fn voice_reviews_from_entries(
    entries: Vec<ReviewEntry>,
) -> BTreeMap<MeetingId, MeetingVoiceReview> {
    let mut map = BTreeMap::<MeetingId, MeetingVoiceReview>::new();
    for entry in entries {
        if entry.too_short {
            map.entry(entry.item.meeting_id)
                .or_default()
                .too_short
                .push(entry.item.speaker_id);
        } else if entry.needs_name() {
            map.entry(entry.item.meeting_id)
                .or_default()
                .needs_names
                .push(entry.item.speaker_id);
        }
    }
    map
}

fn configured_voice_reviews(
    lib: &Library,
    config: &Config,
) -> Result<std::sync::Arc<BTreeMap<MeetingId, MeetingVoiceReview>>> {
    Ok(std::sync::Arc::new(voice_reviews_from_entries(
        configured_review_entries_using(lib, config, &mut ReviewFiles::new(lib))?,
    )))
}

/// Per-meeting Review placements from an already-open index snapshot, reusing
/// an 8-entry LRU cache keyed on `(lib_root, IndexRevision, review config)`
/// whenever no full rebuild is pending, `pending` is empty and no disk probe
/// ran. Shared across library search (`MeetingVoices`), meeting views
/// (`meeting_voice_review`) and library-wide badge counts.
pub(crate) fn indexed_meeting_voice_reviews(
    lib: &Library,
    index: &Index,
    config: &Config,
    pending_state: &crate::index::PendingReviewState,
) -> Result<std::sync::Arc<BTreeMap<MeetingId, MeetingVoiceReview>>> {
    if pending_state.rebuild {
        return configured_voice_reviews(lib, config);
    }
    let pending = &pending_state.meetings;
    let cache_key = if pending.is_empty() {
        let model = &config.profile.speaker_embedding;
        Some(MeetingVoiceReviewsCacheKey {
            lib_root: lib.root().to_path_buf(),
            revision: index.read_revision()?,
            min_speech_bits: config.review_min_speech_s().to_bits(),
            speaker_model: model.clone(),
            auto_name_bits: config
                .thresholds(model)
                .and_then(|t| t.auto_name)
                .map(f32::to_bits),
        })
    } else {
        None
    };
    if let Some(key) = &cache_key {
        let mut cache = MEETING_VOICE_REVIEWS_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|entry| entry.key == *key) {
            let entry = cache.remove(pos).expect("position came from cache");
            let hit = std::sync::Arc::clone(&entry.reviews);
            cache.push_back(entry);
            return Ok(hit);
        }
    }
    let (queue, used_disk_probe) =
        indexed_meeting_naming_queue_tracked(lib, index, config, pending)?;
    let reviews = std::sync::Arc::new(voice_reviews_from_entries(queue.entries));
    if let Some(key) = cache_key
        && !used_disk_probe
    {
        let mut cache = MEETING_VOICE_REVIEWS_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|entry| entry.key == key) {
            cache.remove(pos);
        }
        if cache.len() == 8 {
            cache.pop_front();
        }
        cache.push_back(CachedMeetingVoiceReviews {
            key,
            reviews: std::sync::Arc::clone(&reviews),
        });
    }
    Ok(reviews)
}

/// The naming-queue placements the index counts per meeting
/// (`unnamed_voice_count`): recurring-voice promotion included.
fn meeting_voice_reviews(
    lib: &Library,
    config: &Config,
) -> Result<std::sync::Arc<BTreeMap<MeetingId, MeetingVoiceReview>>> {
    let index = match Index::open_unmigrated(lib.root()) {
        Ok(index) => index,
        Err(Error::NotFound(_)) => return configured_voice_reviews(lib, config),
        Err(error) => return Err(error),
    };
    index.read_snapshot_without_vectors(|| {
        let pending_state = Index::pending_review_state(lib.root())?;
        if !pending_state.rebuild && index.review_evidence_ready()? {
            indexed_meeting_voice_reviews(lib, &index, config, &pending_state)
        } else {
            configured_voice_reviews(lib, config)
        }
    })
}

fn display_name_for(person: &Person) -> Option<String> {
    if !person.name.trim().is_empty() {
        Some(person.name.clone())
    } else if person.is_self {
        Some("Me".into())
    } else {
        None
    }
}

/// Actionable unnamed voices and voices set aside as too short, read together.
/// Both indexed and unindexed libraries include promotion of recurring voices
/// across meetings.
pub fn meeting_voice_review(
    lib: &Library,
    config: &Config,
    meeting: &Meeting,
) -> Result<MeetingVoiceReview> {
    let reviews = meeting_voice_reviews(lib, config)?;
    Ok(reviews.get(&meeting.id).cloned().unwrap_or_default())
}

/// Independent SQLite-oracle cross-check used in tests to verify that
/// `Index::search_meetings`'s `unnamed_voice_count` matches [`meeting_voice_review`].
#[cfg(test)]
pub(crate) fn review_naming_counts(
    lib: &Library,
    config: &Config,
) -> Result<BTreeMap<MeetingId, usize>> {
    let index = Index::open_unmigrated(lib.root())?.with_review_config(config);
    let mut counts = BTreeMap::new();
    for hit in index.search_meetings(&crate::index::SearchQuery::default())? {
        if let Some(count) = hit.row.unnamed_voice_count.filter(|count| *count > 0) {
            counts.insert(hit.meeting_id, count as usize);
        }
    }
    Ok(counts)
}

#[cfg(test)]
fn review_naming_count(lib: &Library) -> Result<usize> {
    Ok(review_naming_counts(lib, &Config::default())?
        .values()
        .sum())
}

/// Forgets a person's voice: deletes `voiceprints.json` and `enrollment/`,
/// clears the centroid of every speaker named as them (names stay), clears
/// suggestions of them, and removes their entries from `.queue/*/hints.json`.
pub fn forget_voice(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    person_ref: &str,
) -> Result<ForgetOutcome> {
    let (id, person) = forget_subject(tx.library(), person_ref, false)?;
    forget(tx, index, &id, person.as_ref(), false, |_, _| {})
}

/// Forgets a person: [`forget_voice`], then their speakers become anonymous
/// (no person, assignment `none`, no suggestion), they leave every
/// `rejected_person_ids` and participant link, their line corrections and
/// enrichment line references are removed (those references then render
/// anonymously), and `people/<id>/` is deleted — with it the edit Undo
/// history ([`PERSON_UNDO_FILE`]), so nothing can bring the person back.
/// Neither forget has an Undo (design §4 People).
/// A person ID works even when `person.md` is already gone.
pub fn forget_person(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    person_ref: &str,
) -> Result<ForgetOutcome> {
    forget_person_with(tx, index, person_ref, |_, _| {})
}

/// Includes the caller's directory photo inventory in the same removal.
pub fn forget_person_with(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    person_ref: &str,
    photos: impl FnOnce(&PersonId, &mut crate::cleanup::Removal),
) -> Result<ForgetOutcome> {
    let (id, person) = forget_subject(tx.library(), person_ref, true)?;
    forget(tx, index, &id, person.as_ref(), true, photos)
}

/// Retry an admitted forget by its pending ID, even after its profile moved.
pub fn retry_forget(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &PersonId,
    anonymise: bool,
    photos: impl FnOnce(&PersonId, &mut crate::cleanup::Removal),
) -> Result<ForgetOutcome> {
    // The plan inspects a profile that could not be loaded.
    let person = tx.library().load_person(id).ok();
    forget(tx, index, id, person.as_ref(), anonymise, photos)
}

fn forget_subject(
    lib: &Library,
    person_ref: &str,
    anonymise: bool,
) -> Result<(PersonId, Option<Person>)> {
    // Full forget can finish cleanup after the profile is gone. A profile
    // that is there but cannot be read holds the names a hint may know the
    // person by only: its plan doubts it ([`plan_forget`]), so the forget is
    // pending until it reads again or is moved out.
    // inspected: a parse result (a reference that is no person ID is a name)
    if anonymise && let Ok(id) = PersonId::parse(person_ref.trim()) {
        // inspected: an unreadable profile is a doubt of the plan
        return Ok((id.clone(), lib.load_person(&id).ok()));
    }
    let person = find_person(lib, person_ref)?
        .ok_or_else(|| Error::NotFound(format!("person {}", person_ref.trim())))?;
    Ok((person.id.clone(), Some(person)))
}

/// Folder (under the library root) of forget tombstones: one file per folded
/// person key, named by a hash of the key, holding the RFC 3339 time it was
/// forgotten followed by a random nonce of that forget (so every forget
/// changes the bytes, even at an equal or earlier clock reading; tombstones
/// written before the nonce hold the time only). Names and aliases also
/// leave their [`names::folded_name`] and [`names::run_key`] keys. Not a
/// person ID, so [`Library::list_people`] skips it.
pub const FORGOTTEN_DIR: &str = "people/.forgotten";

/// Ends every mark but the ID's when only a voice was forgotten, which says
/// nothing about an address.
const VOICE_ONLY: &str = "voice";
/// After [`VOICE_ONLY`]: when a person known by that key was forgotten, from
/// the mark this one replaced.
const PERSON_BEFORE: &str = "person:";

pub(crate) fn tombstone_path(root: &Path, key: &str) -> std::path::PathBuf {
    root.join(FORGOTTEN_DIR).join(key_digest(key))
}

/// The hex digest of a folded person key: its tombstone's file name, and
/// how a forget whose hint scrub is unfinished remembers the key without
/// its text ([`SCRUB_PENDING`]).
pub(crate) fn key_digest(key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(fold(key).as_bytes());
    schema::hex(&digest[..8])
}

/// Marks the list a forget leaves in the person ID's tombstone while hint
/// files it could not scrub may still name the person:
/// `<time> <nonce> scrub:<digest>,…[,self]`, the [`key_digest`]s of their
/// e-mails, names and aliases (the file names of their own tombstones, so
/// no text). A later forget by person ID, once the profile is gone, matches
/// hints by those digests and so removes them; a forget that leaves nothing
/// unscrubbed writes the tombstone without the list.
const SCRUB_PENDING: &str = "scrub:";

/// The digests and `self` flag an earlier forget of `id` left for its
/// unfinished hint scrub ([`SCRUB_PENDING`]); none when its tombstone has
/// no list. A tombstone that cannot be read is an error: the retry would
/// otherwise scrub less than it promised.
fn pending_scrub(root: &Path, id: &PersonId) -> Result<(BTreeSet<String>, bool)> {
    let path = tombstone_path(root, id.as_str());
    let bytes = crate::cleanup::read_if_present(&path).map_err(|error| match error {
        Error::Io { source, .. } if source.kind() == ErrorKind::NotADirectory => {
            Error::io_at(&root.join(FORGOTTEN_DIR), source)
        }
        error => error,
    })?;
    let Some(bytes) = bytes else {
        return Ok((BTreeSet::new(), false));
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut digests = BTreeSet::new();
    let mut is_self = false;
    for list in text
        .split_whitespace()
        .filter_map(|token| token.strip_prefix(SCRUB_PENDING))
    {
        for item in list.split(',').filter(|item| !item.is_empty()) {
            if item == "self" {
                is_self = true;
            } else if item.len() == 16
                && item
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            {
                digests.insert(item.to_owned());
            } else {
                return Err(Error::Schema("invalid forget tombstone digest".into()));
            }
        }
    }
    Ok((digests, is_self))
}

/// When a person known by `key` (ID, e-mail, name, alias or `self`; folded)
/// was last forgotten; `None` when never (or the tombstone is unreadable).
pub fn forgotten_since(lib: &Library, key: &str) -> Result<Option<DateTime<FixedOffset>>> {
    let mark = read_mark(&tombstone_path(lib.root(), key))?;
    Ok(mark.as_deref().and_then(mark_time))
}

fn read_mark(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(mark) => Ok(Some(mark)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

fn mark_time(mark: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(mark.split_whitespace().next()?).ok()
}

/// When the mark at `path` says a person was forgotten, not only a voice. An
/// old mark from before `since` is not told apart.
fn person_forgotten_at(
    lib: &Library,
    path: &Path,
    since: Option<DateTime<FixedOffset>>,
) -> Result<Option<DateTime<FixedOffset>>> {
    let Some(mark) = read_mark(path)? else {
        return Ok(None);
    };
    let mut tokens = mark.split_whitespace();
    if let Some(at) = tokens.find_map(|token| token.strip_prefix(PERSON_BEFORE)) {
        return Ok(mark_time(at));
    }
    let at = mark_time(&mark);
    let mut tokens = mark.split_whitespace();
    let voice =
        tokens.any(|token| token == VOICE_ONLY) || at >= since && is_old_voice_mark(lib, &mark)?;
    Ok(at.filter(|_| !voice))
}

/// When a person whose name or alias reads as `name` under caption
/// normalisation (guest/external suffixes, name order, spacing, case,
/// accents) was last forgotten.
pub fn name_forgotten_since(lib: &Library, name: &str) -> Result<Option<DateTime<FixedOffset>>> {
    let mut latest = None;
    for key in name_keys(name) {
        latest = latest.max(forgotten_since(lib, &key)?);
    }
    Ok(latest)
}

/// The keys a forgotten person's name may have been recorded under. The
/// literal and normalised ones match tombstones that predate the folded one.
fn name_keys(name: &str) -> [String; 3] {
    [
        fold(name),
        fold(&names::normalize_name(name)),
        names::folded_name(name),
    ]
}

/// The people an unfinished Forget person is removing, each with the marks it
/// may not have written yet. An error when nothing says who that person is.
pub fn people_leaving(lib: &Library) -> Result<BTreeMap<PersonId, BTreeSet<String>>> {
    let mut leaving = BTreeMap::new();
    for entry in crate::cleanup::pending_entries(lib.root())? {
        if let crate::cleanup::Target::Person(id) = entry.target {
            let digests = pending_scrub(lib.root(), &id)?.0;
            let person = match lib.load_person(&id) {
                Ok(person) => Some(person),
                Err(_) if !digests.is_empty() => None,
                // A started removal writes every mark before the profile goes.
                Err(Error::NotFound(_)) if !entry.untouched => None,
                Err(error) => return Err(error),
            };
            let mut keys = HintKeys::new(&id, person.as_ref());
            keys.digests = digests;
            leaving.insert(id, keys.tombstone_digests());
        }
    }
    Ok(leaving)
}

/// Whether the person with this `address`, or this `name`, was forgotten after
/// `since` or is one of the [`people_leaving`]. Forgetting only a voice does
/// not count.
pub fn person_forgotten_since(
    lib: &Library,
    leaving: &BTreeMap<PersonId, BTreeSet<String>>,
    since: DateTime<FixedOffset>,
    address: Option<&str>,
    name: Option<&str>,
) -> Result<bool> {
    let names = name.map(name_keys).into_iter().flatten();
    let keys: BTreeSet<_> = address.map(fold).into_iter().chain(names).collect();
    for key in keys {
        let (path, since) = (tombstone_path(lib.root(), &key), Some(since));
        if leaving
            .values()
            .any(|marks| marks.contains(&key_digest(&key)))
            || person_forgotten_at(lib, &path, since)? >= since
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `mark`, from a version that did not write [`VOICE_ONLY`], is from
/// forgetting only a voice: the profile it was for is still here.
fn is_old_voice_mark(lib: &Library, mark: &str) -> Result<bool> {
    // All marks of one forget have its time and nonce.
    fn forget(mark: &str) -> impl Iterator<Item = &str> {
        let tokens = mark.split_whitespace();
        tokens.take_while(|token| !token.starts_with(SCRUB_PENDING))
    }
    for id in identity_checks::active_person_ids(lib)? {
        let own = read_mark(&tombstone_path(lib.root(), id.as_str()))?;
        if own.is_some_and(|own| forget(&own).eq(forget(mark))) && lib.load_person(&id).is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The keys that find a name whatever stands between its words, as written
/// and with "Last, First" turned round.
fn run_keys(name: &str) -> [String; 2] {
    [name, &names::normalize_name(name)].map(names::run_key)
}

/// Words and signs of a text that is compared with the forgotten names.
const MAX_COMPARED_PARTS: usize = 100;

/// The names and aliases of everyone who was forgotten in a library, as the
/// digests that name their tombstones.
pub struct ForgottenNames(HashSet<std::ffi::OsString>);

impl ForgottenNames {
    pub fn read(lib: &Library) -> Result<Self> {
        let entries = crate::cleanup::entries(&lib.root().join(FORGOTTEN_DIR))?;
        Ok(Self(entries.iter().map(fs::DirEntry::file_name).collect()))
    }

    /// Whether `text` holds one of them as whole words, whatever stands
    /// between and around the words. One with more than
    /// [`MAX_COMPARED_PARTS`] counts as holding one: nobody compares it.
    pub fn held_in(&self, text: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let forgotten = |name: &str| {
            (name_keys(name).into_iter().chain(run_keys(name)))
                .any(|key| self.0.contains(std::ffi::OsStr::new(&key_digest(&key))))
        };
        // Older tombstones know "Bea Invented Jr." and "@bea" only by their
        // signs. A name has so many letters at most; what stands between
        // them has no limit.
        let parts = names::name_parts(text);
        let letters = |part: &str| part.chars().filter(|c| c.is_alphanumeric()).count();
        parts.len() > MAX_COMPARED_PARTS
            || parts.iter().enumerate().any(|(i, first)| {
                let mut size = 0;
                (parts[i..].iter())
                    .take_while(|part| {
                        size += letters(&text[(*part).clone()]);
                        size <= names::NAME_MAX_CHARS
                    })
                    .any(|last| forgotten(&text[first.start..last.end]))
            })
    }
}

/// Writes the person ID's tombstone before removing the profile and
/// returns the time and nonce for every tombstone of this forget. The ID carries the
/// [`SCRUB_PENDING`] list until [`settle_scrub`] finds every record and
/// hint scrubbed, so a crash in between keeps what a retry needs.
fn prepare_tombstone(root: &Path, keys: &HintKeys) -> Result<String> {
    let dir = root.join(FORGOTTEN_DIR);
    fsutil::create_dir_durable(&dir)?;
    // One nonce per forget, the same for all its keys.
    let at = format!(
        "{} {:032x}",
        schema::now().to_rfc3339(),
        rand::random::<u128>()
    );
    let pending = keys.scrub_list();
    let id_line = if pending.is_empty() {
        format!("{at}\n")
    } else {
        format!("{at} {SCRUB_PENDING}{pending}\n")
    };
    fsutil::write_atomic(&tombstone_path(root, &keys.id), id_line.as_bytes())?;
    Ok(at)
}

/// Finish the other tombstones using the saved digests even when the profile
/// was removed by an earlier attempt. `notes` ends the mark of a digest.
fn write_tombstones(
    root: &Path,
    keys: &HintKeys,
    at: &str,
    notes: &BTreeMap<String, String>,
) -> Result<()> {
    let dir = root.join(FORGOTTEN_DIR);
    for digest in keys.other_marks() {
        let note = notes.get(&digest).map_or("", String::as_str);
        fsutil::write_atomic(&dir.join(digest), format!("{at}{note}\n").as_bytes())?;
    }
    Ok(())
}

/// Ends the forget's hint scrub: with nothing left unscrubbed the person
/// ID's tombstone loses its [`SCRUB_PENDING`] list (same time and nonce);
/// otherwise it keeps it for the retry.
fn settle_scrub(root: &Path, keys: &HintKeys, at: &str, unscrubbed: &[String]) -> Result<()> {
    if unscrubbed.is_empty() && !keys.scrub_list().is_empty() {
        fsutil::write_atomic(
            &tombstone_path(root, &keys.id),
            format!("{at}\n").as_bytes(),
        )?;
    }
    Ok(())
}

/// The facts shown before forgetting a person or their voice.
#[derive(Debug, Serialize)]
pub struct ForgetPreview {
    pub person_id: PersonId,
    pub is_self: bool,
    pub voice_samples: usize,
    pub kept_readings: usize,
    pub named_meetings: usize,
    pub manual_actions: usize,
    /// As [`ForgetOutcome::left_in_place`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_in_place: Vec<crate::cleanup::LeftItem>,
}

/// Uses the same subject resolution and plan as the write: a forget whose
/// removal would be pending is refused with its reasons and the one
/// instruction.
pub fn preview_forget(
    lib: &Library,
    reference: &str,
    anonymise: bool,
    photos: impl FnOnce(&PersonId, &mut crate::cleanup::Removal),
) -> Result<ForgetPreview> {
    let (id, person) = forget_subject(lib, reference, anonymise)?;
    let plan = plan_forget(lib, &id, person.as_ref(), anonymise, false, photos)?;
    if let Some(entry) = plan.removal.pending() {
        return Err(entry.error());
    }
    let voice_samples = lib.load_voiceprints(&id)?.embeddings.len();
    let enrollment = lib.person_dir(&id).join("enrollment");
    let kept_readings = crate::cleanup::entries(&enrollment)?
        .iter()
        .filter(|entry| is_enrollment_wav(&entry.path()))
        .count();
    let named_meetings = plan
        .meetings
        .iter()
        .filter(|meeting| {
            effective_speakers(meeting).any(|speaker| speaker.named_person() == Some(&id))
        })
        .count();
    Ok(ForgetPreview {
        person_id: id,
        is_self: person.is_some_and(|person| person.is_self),
        voice_samples,
        kept_readings,
        named_meetings,
        manual_actions: plan.removal.forget_action_ids.len(),
        left_in_place: plan.copies,
    })
}

/// What forgetting person `id` removes and rewrites, decided before
/// anything changes: their voice files (and, `anonymise`, their folder)
/// as one removal, every meeting it rewrites, and the models whose
/// automatic names it invalidates. A meeting that cannot be read is a doubt
/// (it may name the person); a copy of a meeting folder stays as it is.
struct ForgetPlan {
    removal: crate::cleanup::Removal,
    meetings: Vec<Meeting>,
    /// Meetings an earlier attempt was changing, for this one to finish.
    earlier: BTreeSet<MeetingId>,
    copies: Vec<crate::cleanup::LeftItem>,
    models: BTreeSet<String>,
    voiceprints: bool,
    folder: bool,
    /// What still identifies the person, from the profile and an earlier
    /// attempt's tombstone, for the plan and every record rewrite.
    keys: HintKeys,
}

fn plan_forget(
    lib: &Library,
    id: &PersonId,
    person: Option<&Person>,
    anonymise: bool,
    load_full: bool,
    photos: impl FnOnce(&PersonId, &mut crate::cleanup::Removal),
) -> Result<ForgetPlan> {
    use crate::cleanup::{Doubt, Removal, Target};
    person_merge::check_forget(lib, id)?;
    let dir = lib.person_dir(id);
    let (target, other) = (Target::Person(id.clone()), Target::Voice(id.clone()));
    let (target, other) = if anonymise {
        (target, other)
    } else {
        (other, target)
    };
    let previous = crate::cleanup::pending_entry(lib.root(), &target)?;
    if let Some(entry) = &previous {
        entry.check_profile(lib)?;
    }
    let other = crate::cleanup::pending_entry(lib.root(), &other)?;
    if anonymise && let Some(voice) = &other {
        // Closed together with this one, so it has to be ours too.
        voice.check_profile(lib)?;
    }
    let mut removal = Removal::new(target, person.map(|p| p.name.clone()), &dir);
    // What a started attempt was changing, also one to forget only the voice,
    // or the whole person, instead. An entry that does not say is from an older
    // version, and any meeting listed for repair may be one of them.
    let mut earlier = BTreeSet::new();
    for entry in previous.iter().chain(&other).filter(|e| !e.untouched) {
        match &entry.identity.forget_meetings {
            Some(ids) => earlier.extend(ids.iter().cloned()),
            None => earlier.extend(Index::pending_review_meetings(lib.root())?),
        }
    }
    for id in &earlier {
        removal.prepare_meeting_index(id.clone());
    }
    if anonymise {
        let saved = previous.as_ref().map(|p| &p.identity.forget_action_ids);
        for action in crate::manual_actions::load(lib)? {
            let Some(owner) = &action.owner_person_id else {
                continue;
            };
            let (terminal, present) = person_merge::owner_redirects(lib, owner)?;
            if &terminal == id || (!present && saved.is_some_and(|ids| ids.contains(&action.id))) {
                removal.forget_action_ids.push(action.id);
            }
        }
    }
    let profile = dir.join(paths::PERSON_MD);
    if person.is_none()
        && (crate::cleanup::present_or_unknown(&profile)
            || previous
                .as_ref()
                .is_some_and(|entry| entry.items.iter().any(|item| item.path == profile)))
    {
        removal.doubt(&profile, Doubt::RestoreProfile);
    }
    let mut keys = HintKeys::new(id, person);
    match pending_scrub(lib.root(), id) {
        Ok((digests, was_self)) => {
            keys.digests = digests;
            keys.is_self |= was_self;
        }
        Err(error) => removal.failed(&error, &lib.root().join(FORGOTTEN_DIR)),
    }
    let meeting_dirs = lib.list_meeting_dirs()?;
    let scan_one = |meeting_dir: &Path| -> std::result::Result<Option<Meeting>, Error> {
        // Validate every segment and word in full while discarding segment heap
        // allocations on the initial reference scan; matching meetings reload
        // in full when `load_full` is true.
        let m = lib.load_meeting_without_segments_at(meeting_dir)?;
        let has_anonymise_reference = anonymise
            && (m.participants.iter().any(|p| keys.address_in(p))
                || m.live_attributions
                    .iter()
                    .any(|a| a.person_id.as_ref() == Some(id))
                || m.review_notes
                    .iter()
                    .any(|note| note.source == schema::ReviewSource::SpeakerIdentity)
                || m.speakers.iter().any(|s| {
                    s.identity_conflict
                        .as_ref()
                        .is_some_and(|c| c.unlinked_caption.is_some())
                }));
        // A voice is only with a speaker, never with a guest or a line.
        let has_voice = |s: &Speaker| {
            let named = s.person_id.as_ref();
            let suggested = s.suggestion.as_ref().map(|x| &x.person_id);
            let promoted = s.live_promotion.as_ref().map(|p| &p.person_id);
            [named, suggested, promoted].contains(&Some(id))
        };
        let changes = m.pending_confirmations.iter().any(|r| r.names(id))
            || if anonymise {
                meeting_references_person(&m, id) || has_anonymise_reference
            } else {
                m.speakers.iter().any(has_voice)
            };
        if changes {
            if load_full {
                Ok(Some(lib.load_meeting_at(meeting_dir)?))
            } else {
                Ok(Some(m))
            }
        } else {
            Ok(None)
        }
    };
    let scanned = crate::library::read_each(&meeting_dirs, scan_one);
    let mut preflight: Option<crate::library::MeetingUpdatePreflight> = None;
    let mut meetings = Vec::new();
    let mut copies = Vec::new();
    for (meeting_dir, outcome) in meeting_dirs.iter().zip(scanned) {
        match outcome {
            Ok(Some(copy)) if !crate::library::is_meeting_home(meeting_dir, &copy.id) => {
                copies.push(crate::cleanup::LeftItem {
                    // JSON cannot carry a name that is not UTF-8.
                    path: meeting_dir.to_string_lossy().into_owned().into(),
                    reason: crate::cleanup::Left::MeetingCopy,
                });
            }
            Ok(Some(full)) => {
                let pf = preflight.get_or_insert_with(|| lib.prepare_meeting_update_preflight());
                lib.preflight_meeting_record_update_with(meeting_dir, &full, &mut removal, pf);
                meetings.push(full);
            }
            Ok(None) => {}
            Err(e) => removal.failed(&e, &meeting_dir.join(paths::MEETING_JSON)),
        }
    }
    for dir in lib.conflicting_homes(meetings.iter().map(|m| &m.id).chain(&earlier))? {
        removal.doubt(dir, Doubt::DuplicateMeeting);
    }
    // Every model the forgotten evidence could have taught: automatic
    // names and suggestions that relied on it are reassessed without it,
    // and a pass already running starts over ([`learning`]).
    let voiceprints = dir.join(paths::VOICEPRINTS_JSON);
    let had_voiceprints = crate::cleanup::present_or_unknown(&voiceprints);
    let needs_voiceprints = previous.as_ref().is_some_and(|entry| {
        entry
            .items
            .iter()
            .any(|item| item.path == voiceprints && item.reason == Doubt::RestoreVoiceprints)
    });
    let mut models = BTreeSet::new();
    match lib.load_voiceprints(id) {
        Ok(vps) if !needs_voiceprints || had_voiceprints => {
            models.extend(vps.embeddings.into_iter().map(|v| v.model));
        }
        _ => removal.doubt(&voiceprints, Doubt::RestoreVoiceprints),
    }
    for s in meetings.iter().flat_map(|m| &m.speakers) {
        let names_them = s.person_id.as_ref() == Some(id)
            || s.suggestion.as_ref().is_some_and(|x| x.person_id == *id);
        if let Some(c) = s.centroid.as_ref().filter(|_| names_them) {
            models.insert(c.model.clone());
        }
    }
    let had_folder = crate::cleanup::present_or_unknown(&dir);
    removal.file(&voiceprints);
    removal.folder(&dir.join(crate::ops::recording::ENROLLMENT_DIR));
    if anonymise {
        photos(id, &mut removal);
        removal.folder(&dir);
    }
    removal.keep_record_inputs(
        |path| {
            if path == dir {
                2
            } else {
                u8::from(path == voiceprints)
            }
        },
        |_, name| name == paths::PERSON_MD || name == paths::VOICEPRINTS_JSON,
    );
    Ok(ForgetPlan {
        removal,
        meetings,
        earlier,
        copies,
        models,
        voiceprints: had_voiceprints,
        folder: had_folder,
        keys,
    })
}

fn forget(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &PersonId,
    person: Option<&Person>,
    anonymise: bool,
    photos: impl FnOnce(&PersonId, &mut crate::cleanup::Removal),
) -> Result<ForgetOutcome> {
    let lib = tx.library().clone();
    let root = tx.root().to_owned();
    crate::cleanup::fenced(&root, || {
        let planned =
            crate::cleanup::decide(|| plan_forget(&lib, id, person, anonymise, true, photos))?;
        let (removal, rest) = planned.unzip(|plan| {
            let ForgetPlan {
                removal,
                meetings,
                earlier,
                copies,
                models,
                voiceprints,
                folder,
                keys,
            } = plan;
            let actions = removal.forget_action_ids.clone();
            (
                removal,
                (
                    meetings,
                    earlier,
                    copies,
                    models,
                    voiceprints,
                    folder,
                    actions,
                    keys,
                ),
            )
        });
        let (meetings, earlier, copies, models, voiceprints, folder, actions, keys) =
            rest.into_plan();
        let mut out = None;
        let prepare = |tx: &mut WriteTx<'_>| {
            if anonymise {
                tx.person_dir_leaving(id)?;
            }
            let mut notes = BTreeMap::new();
            if !anonymise {
                // Before the ID's mark changes: it tells an old mark of this
                // voice from the mark of a person.
                for digest in keys.other_marks() {
                    let path = root.join(FORGOTTEN_DIR).join(&digest);
                    let person = person_forgotten_at(&lib, &path, None)?
                        .map_or_else(String::new, |at| {
                            format!(" {PERSON_BEFORE}{}", at.to_rfc3339())
                        });
                    notes.insert(digest, format!(" {VOICE_ONLY}{person}"));
                }
            }
            Ok((prepare_tombstone(&root, &keys)?, notes))
        };
        let record = |tx: &mut WriteTx<'_>, (at, notes): (String, BTreeMap<_, _>)| {
            write_tombstones(&root, &keys, &at, &notes)?;
            if !actions.is_empty() {
                let mut items = crate::manual_actions::load(&lib)?;
                for item in &mut items {
                    if item.owner_person_id.is_some() && actions.contains(&item.id) {
                        item.owner_person_id = None;
                        item.touch();
                    }
                }
                crate::manual_actions::save(tx, &items)?;
                crate::manual_actions::after_owner_change(tx, index);
            }
            let mut outcome = forget_records(tx, index, id, &keys, anonymise, meetings, models)?;
            // An earlier attempt can have stopped between a meeting's record
            // and its Markdown or index rows. This removal listed it for
            // repair again; one that cannot be repaired keeps it pending.
            for id in &earlier {
                if outcome.meetings_changed.contains(id) {
                    continue;
                }
                match tx.meeting_dir(id) {
                    Ok(dir) => {
                        let meeting = lib.load_meeting_without_words_at(&dir)?;
                        Index::repair_meeting(tx, &meeting, &dir)?;
                    }
                    Err(Error::NotFound(_)) => drop(index.remove_meeting(tx, id)?),
                    Err(error) => return Err(error),
                }
            }
            settle_scrub(&root, &keys, &at, &outcome.hints_unscrubbed)?;
            outcome.left_in_place = copies;
            outcome.voiceprints_deleted = voiceprints;
            outcome.person_deleted = anonymise && folder;
            let partial = outcome.is_pending();
            if anonymise {
                match (partial, person) {
                    (true, Some(person)) => index.upsert_person(tx, person)?,
                    (true, None) => {}
                    (false, _) => {
                        tx.person_dir_gone();
                        index.remove_person(tx, id)?;
                    }
                }
            }
            if partial {
                outcome.voiceprints_deleted = false;
                outcome.person_deleted = false;
            }
            out = Some(outcome);
            if partial {
                return Err(Error::io_at(
                    &root.join(paths::QUEUE_DIR),
                    std::io::Error::other("hints still need scrubbing"),
                ));
            }
            Ok(())
        };
        let removed = crate::cleanup::remove_prepared(tx, removal, prepare, record)?;
        match (removed, out) {
            (crate::cleanup::Removed::Deleted { .. }, Some(out)) => Ok(out),
            (crate::cleanup::Removed::Pending { .. }, Some(out)) if out.is_pending() => Ok(out),
            (crate::cleanup::Removed::Pending { entry, .. }, _) => Err(entry.error()),
            (crate::cleanup::Removed::Deleted { .. }, None) => Err(Error::Internal(
                "a forget finished without its record".into(),
            )),
        }
    })
}

/// Meetings a forget indexes in one commit.
const INDEX_GROUP: usize = 20;

/// The record change of a forget, after its files are gone: the identity
/// recheck and hint scrub, every meeting rewritten without the
/// person, and (`anonymise`) the person's sidecars and exclusions.
fn forget_records(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &PersonId,
    keys: &HintKeys,
    anonymise: bool,
    meetings: Vec<Meeting>,
    models: BTreeSet<String>,
) -> Result<ForgetOutcome> {
    let lib = tx.library().clone();
    let learning = learning::request_all(tx, models)?;

    // Who derived notes may still name: everyone but the forgotten person.
    let remaining_names = if anonymise {
        let mut names = person_names(&lib)?;
        names.remove(id);
        names
    } else {
        BTreeMap::new()
    };
    identity_checks::forget_identity_checks(tx, id)?;
    let mut hints_unscrubbed = Vec::new();
    let hints_removed = scrub_hints(tx.root(), keys, &mut hints_unscrubbed);
    let mut out = ForgetOutcome {
        person_id: id.clone(),
        voiceprints_deleted: false,
        person_deleted: false,
        meetings_changed: Vec::new(),
        speakers_changed: 0,
        hints_removed,
        hints_unscrubbed,
        learning,
        left_in_place: Vec::new(),
    };
    let mut kept_templates = Vec::new();
    // Saved but not indexed yet. The removal listed every meeting for repair,
    // and each stays listed until the commit that indexes it.
    let mut saved: Vec<Meeting> = Vec::new();
    for mut meeting in meetings {
        let before = meeting.clone();
        // A refresh or Undo can predate the name itself. Invalidate those
        // snapshots before stripping either a live or an ordinary assignment.
        for speaker in &meeting.speakers {
            if speaker.person_id.as_ref() == Some(id)
                || speaker
                    .live_promotion
                    .as_ref()
                    .is_some_and(|p| p.person_id == *id)
            {
                meeting
                    .speaker_forget_revisions
                    .insert(speaker.id, format!("{:032x}", rand::random::<u128>()));
            }
        }
        live_speaker::forget_live_promotion(&mut meeting, id);
        meeting.pending_confirmations.retain_mut(|r| r.forget(id));
        for s in &mut meeting.speakers {
            if s.person_id.as_ref() == Some(id) {
                s.centroid = None;
                if anonymise {
                    s.person_id = None;
                    s.assignment = Assignment::None;
                    s.auto_source = None;
                    s.score = None;
                    s.suggestion = None;
                }
            }
            if s.suggestion.as_ref().is_some_and(|x| x.person_id == *id) {
                s.suggestion = None;
                s.caption_review = None;
                if s.assignment == Assignment::Suggested {
                    s.assignment = Assignment::None;
                    s.auto_source = None;
                    s.score = None;
                }
            }
            if anonymise {
                s.rejected_person_ids.retain(|r| r != id);
                if s.identity_conflict.as_ref().is_some_and(|conflict| {
                    conflict.candidate.as_ref() == Some(id)
                        || conflict.lines.iter().any(|line| line.person_id == *id)
                        || conflict
                            .unlinked_caption
                            .as_deref()
                            .is_some_and(|caption| keys.key_matches(caption))
                }) {
                    s.identity_conflict = None;
                }
            }
        }
        if anonymise {
            // The name stays as the calendar or meeting app gave it.
            for p in &mut meeting.participants {
                let linked = p.person_id.as_ref() == Some(id);
                if linked {
                    p.person_id = None;
                }
                if linked || keys.address_in(p) {
                    p.email = None;
                }
            }
            // Their line corrections and line labels go; generated content
            // (enrichment, template results) that named them that way no
            // longer matches the transcript.
            let lines = meeting.utterance_people.len();
            meeting.utterance_people.retain(|u| u.person_id != *id);
            let lines_changed = meeting.utterance_people.len() != lines;
            for g in meeting.generated_mut() {
                let dropped = forget_line_people(g, |p| p == id);
                if lines_changed || dropped {
                    g.set_stale(true);
                }
            }
            // Its live records read as forgotten; the LivePreview notes are
            // derived again, so none keeps the forgotten name.
            if crate::live_identity::forget_person_in_meeting(&mut meeting, id) {
                crate::live_identity::refresh_review_notes(&mut meeting, &remaining_names);
            }
            guard_automatic_names(&mut meeting);
            // Drop all legacy pre-0.4 conflict notes so even a stale note whose
            // conflict was resolved earlier cannot keep a forgotten name on disk.
            meeting
                .review_notes
                .retain(|note| note.source != schema::ReviewSource::SpeakerIdentity);
        }
        out.speakers_changed += before
            .speakers
            .iter()
            .zip(&meeting.speakers)
            .filter(|(before, after)| before != after)
            .count();
        if meeting != before {
            meeting.updated_at = schema::now();
            tx.save_meeting_keeping_templates(&meeting, Some(&mut kept_templates))?;
            out.meetings_changed.push(meeting.id.clone());
            saved.push(meeting);
            if saved.len() == INDEX_GROUP {
                index.upsert_meetings_batch(tx, &saved)?;
                saved.clear();
            }
        }
    }
    index.upsert_meetings_batch(tx, &saved)?;
    crate::library::publish_kept_templates(&lib, &kept_templates);

    if anonymise {
        crate::live_identity::forget_person_in_sidecars(tx, id)?;
        person_merge::forget_exclusions(&lib, id)?;
    }
    Ok(out)
}

// ---- identity integrity (doctor / library check) ----

/// One person's stored samples that cannot take part in identity
/// ([`identity_check`]): counts only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnusableSamples {
    pub person_id: PersonId,
    /// Vectors whose data does not hold `dim` values.
    pub undecodable: usize,
    /// Vectors that decode but are empty or hold a NaN or infinity.
    pub non_finite: usize,
}

/// One affected profile and the voiceprint contents whose removals were shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IdentityRepairTarget {
    person: PersonId,
    revision: String,
}

/// What [`identity_check`] found. Privacy-safe: person and session IDs and
/// counts only, never names, vectors, text or paths.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct IdentityCheck {
    /// People whose voiceprints were read.
    pub people: usize,
    /// Stored samples read, usable or not.
    pub samples: usize,
    /// People with samples that never rank, merge or enroll; removable with
    /// [`repair_identity_with_search`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unusable: Vec<UnusableSamples>,
    /// People whose `voiceprints.json` cannot be read at all (left alone by
    /// the repair: their content is unknown).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable_voiceprints: Vec<PersonId>,
    /// Recording sessions whose live-decision sidecar cannot be read (left
    /// alone by the repair).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable_live_sidecars: Vec<String>,
    /// Opaque repair scope. The diagnostic output shows only IDs and counts.
    #[serde(skip)]
    pub repair_targets: Vec<IdentityRepairTarget>,
}

impl IdentityCheck {
    /// Nothing to report.
    pub fn is_clean(&self) -> bool {
        self.unusable.is_empty()
            && self.unreadable_voiceprints.is_empty()
            && self.unreadable_live_sidecars.is_empty()
    }
}

/// Whether a stored sample is undecodable (`Some(false)`), well-formed but
/// not a usable finite vector (`Some(true)`) or usable (`None`).
fn unusable_sample(vp: &Voiceprint) -> Option<bool> {
    match identity::usable_vector(&vp.vector_b64, vp.dim) {
        Err(_) => Some(false),
        Ok(None) => Some(true),
        Ok(Some(_)) => None,
    }
}

/// Read-only integrity check of the identity evidence: every person's
/// stored samples (decodable, finite) and every live-decision sidecar
/// (readable). Changes nothing and creates nothing.
pub fn identity_check(lib: &Library) -> Result<IdentityCheck> {
    let mut out = IdentityCheck::default();
    for person in lib.list_people()? {
        let vps = match lib.load_voiceprints(&person.id) {
            Ok(vps) if vps.person_id == person.id => vps,
            _ => {
                out.unreadable_voiceprints.push(person.id);
                continue;
            }
        };
        out.people += 1;
        out.samples += vps.embeddings.len();
        let mut bad = UnusableSamples {
            person_id: person.id,
            undecodable: 0,
            non_finite: 0,
        };
        for vp in &vps.embeddings {
            match unusable_sample(vp) {
                Some(false) => bad.undecodable += 1,
                Some(true) => bad.non_finite += 1,
                None => {}
            }
        }
        if bad.undecodable + bad.non_finite > 0 {
            out.repair_targets.push(IdentityRepairTarget {
                person: bad.person_id.clone(),
                revision: crate::confirmation::digest(&vps)?,
            });
            out.unusable.push(bad);
        }
    }
    for session in crate::live_identity::list_sidecars(lib.root())? {
        if crate::live_identity::read_sidecar(lib.root(), &session).is_err() {
            out.unreadable_live_sidecars.push(session);
        }
    }
    Ok(out)
}

/// Result of [`repair_identity_with_search`].
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct IdentityRepair {
    /// Unusable samples removed.
    pub samples_removed: usize,
    /// People whose voiceprints changed.
    pub people: Vec<PersonId>,
    /// Reevaluation requested for the models those samples used.
    pub learning: Vec<LearningRequest>,
}

/// The explicit repair of [`identity_check`]'s `unusable` samples, in one
/// write: removes every stored sample that does not decode or is not a
/// finite vector (they never ranked, merged or enrolled), after requesting
/// reevaluation of their models as every sample-changing write does.
/// Unreadable files and sidecars are never touched. Idempotent.
pub fn repair_identity_with_search(
    tx: &mut WriteTx<'_>,
    search_confirmation: Option<&str>,
    approved: Option<&[IdentityRepairTarget]>,
) -> Result<IdentityRepair> {
    let lib = tx.library().clone();
    let mut edits: Vec<Voiceprints> = Vec::new();
    let mut models = BTreeSet::new();
    let mut out = IdentityRepair::default();
    let candidates: Vec<_> = if let Some(targets) = approved {
        targets
            .iter()
            .map(|target| (target.person.clone(), Some(target.revision.as_str())))
            .collect()
    } else {
        lib.list_people()?
            .into_iter()
            .map(|person| (person.id, None))
            .collect()
    };
    for (person, expected) in candidates {
        let profile = expected.and_then(|_| lib.load_person(&person).ok());
        let changed = || Error::IdentityRepairPreviewChanged {
            person_id: person.clone(),
            person_name: profile.as_ref().and_then(|profile| {
                let name = profile.name.trim();
                if name.is_empty() {
                    profile.is_self.then(|| "Me".to_owned())
                } else {
                    Some(name.to_owned())
                }
            }),
        };
        if expected.is_some() && profile.is_none() {
            return Err(changed());
        }
        let mut vps = match lib.load_voiceprints(&person) {
            Ok(vps) if vps.person_id == person => vps,
            _ if expected.is_some() => return Err(changed()),
            _ => continue,
        };
        if let Some(expected) = expected
            && crate::confirmation::digest(&vps)? != expected
        {
            return Err(changed());
        }
        let before = vps.embeddings.len();
        vps.embeddings.retain(|vp| {
            let bad = unusable_sample(vp).is_some();
            if bad {
                models.insert(vp.model.clone());
            }
            !bad
        });
        if vps.embeddings.len() != before {
            out.samples_removed += before - vps.embeddings.len();
            out.people.push(person);
            edits.push(vps);
        }
    }
    if edits.is_empty() {
        return Ok(out);
    }
    out.learning = learning::request_all_with_search(tx, models, search_confirmation)?;
    for vps in &edits {
        tx.save_voiceprints(vps)?;
    }
    Ok(out)
}

/// Adds and removes tags (case-insensitive; surrounding spaces trimmed,
/// empty tags ignored). Returns the meeting's tags afterwards.
pub fn tag(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    add: &[String],
    remove: &[String],
) -> Result<Vec<String>> {
    let mut meeting = tx.library().load_meeting(meeting_id)?;
    // Adds first (each clears a recorded removal), then removals (recorded in
    // `tags_removed`), so a tag both added and removed ends up removed.
    let mut changed = false;
    for t in add {
        changed |= meeting.add_tag(t);
    }
    for t in remove {
        changed |= meeting.remove_tag(t);
    }
    if changed {
        save_and_index(tx, index, &mut meeting)?;
    }
    Ok(meeting.effective_tags())
}

/// Sets an action item's status as the user's choice (`status_source =
/// user`, `status_updated_at = now`), which re-enrichment preserves. The
/// action is named by its ID (case-insensitive). Returns the action
/// afterwards; nothing is written when it already had this user-set status.
pub fn set_action_status(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    action_id: &str,
    status: schema::ActionStatus,
) -> Result<schema::Action> {
    write_action_status(tx, index, meeting_id, action_id, status, None)
}

/// Restores a previously saved status and its provenance. The caller is
/// responsible for checking that the action still matches the edit to undo
/// under the same writer lock.
pub fn restore_action_status(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    action_id: &str,
    status: schema::ActionStatus,
    source: schema::StatusSource,
    updated_at: Option<DateTime<FixedOffset>>,
) -> Result<schema::Action> {
    write_action_status(
        tx,
        index,
        meeting_id,
        action_id,
        status,
        Some((source, updated_at)),
    )
}

fn write_action_status(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    action_id: &str,
    status: schema::ActionStatus,
    restore: Option<(schema::StatusSource, Option<DateTime<FixedOffset>>)>,
) -> Result<schema::Action> {
    let mut meeting = tx.library().load_meeting(meeting_id)?;
    let (enrichment, i) = find_action(&mut meeting, action_id)?;
    let action = &mut enrichment.actions[i];
    if restore.is_none()
        && action.status == status
        && action.status_source == schema::StatusSource::User
    {
        return Ok(action.clone());
    }
    let (source, updated_at) =
        restore.unwrap_or_else(|| (schema::StatusSource::User, Some(schema::now())));
    action.status = status;
    action.status_source = source;
    action.status_updated_at = updated_at;
    let updated = action.clone();
    save_action_and_index(tx, index, &mut meeting)?;
    Ok(updated)
}

// A busy index after publication must not be reported as a refused
// write. The pending marker survives until the meeting is reindexed.
fn save_action_and_index(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting: &mut Meeting,
) -> Result<()> {
    meeting.updated_at = schema::now();
    if let Some(error) = tx.publish_meeting_edit(meeting)? {
        tracing::warn!(
            code = error.code(),
            "action published with an incomplete meeting save"
        );
        return Err(action_sync_uncertain());
    }
    index
        .upsert_meeting(tx, meeting)
        .map_err(action_saved_index_pending)
}

pub(crate) fn action_saved_index_pending(error: Error) -> Error {
    tracing::warn!(
        code = error.code(),
        "action saved with index repair pending"
    );
    Error::Service {
        code: "action_saved_index_pending",
        message: "The action change was saved. Repair the library index before continuing.".into(),
    }
}

pub(crate) fn action_sync_uncertain() -> Error {
    Error::Service {
        code: "action_sync_uncertain",
        message: "The action change is visible. Saving did not finish. Check the action list before retrying.".into(),
    }
}

fn find_action<'a>(
    meeting: &'a mut Meeting,
    action_id: &str,
) -> Result<(&'a mut schema::Enrichment, usize)> {
    let wanted = action_id.trim();
    if let Some(enrichment) = &mut meeting.enrichment
        && let Some(i) = enrichment
            .actions
            .iter()
            .position(|a| a.id.eq_ignore_ascii_case(wanted))
    {
        return Ok((enrichment, i));
    }
    Err(Error::NotFound(format!(
        "{} has no action item {wanted}",
        meeting.id
    )))
}

/// Restores a missing recording after the caller verifies its audio. The full
/// snapshot must still match, including when a caller verifies outside the lock.
pub fn restore_recording_available(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    expected_recording: &schema::Recording,
) -> Result<bool> {
    let mut meeting = tx.library().load_meeting(meeting_id)?;
    if expected_recording.state != schema::RecordingState::Missing
        || meeting.recording.as_ref() != Some(expected_recording)
    {
        return Ok(false);
    }
    if let Some(recording) = &mut meeting.recording {
        recording.state = schema::RecordingState::Available;
    }
    save_and_index(tx, index, &mut meeting)?;
    Ok(true)
}

/// Refresh the saved availability without overwriting concurrent recording changes.
pub fn reconcile_recording(lib: &Library, id: &MeetingId) -> Result<Meeting> {
    let mut meeting = lib.load_meeting(id)?;
    if let Some(recording) = meeting.recording.as_ref()
        && recording.state == RecordingState::Missing
    {
        let matches = if recording.sources.is_empty() {
            // Owned recordings are stored relative to the meeting folder.
            let path = if recording.path.is_absolute() {
                recording.path.clone()
            } else {
                lib.meeting_dir(id)?.join(&recording.path)
            };
            file_matches(&path, &recording.sha256)?
        } else {
            let mut matches = true;
            for source in &recording.sources {
                matches &= file_matches(&source.path, &source.sha256)?;
            }
            matches
        };
        if matches {
            with_index(lib, |tx, index| {
                restore_recording_available(tx, index, id, recording)
            })?;
            meeting = lib.load_meeting(id)?;
        }
    }
    if meeting
        .recording
        .as_ref()
        .is_some_and(|r| r.state == RecordingState::Available)
        && (recording_path(lib, &meeting)?.is_some_and(|p| file_is_missing(&p))
            || meeting
                .recording
                .as_ref()
                .is_some_and(|r| r.sources.iter().any(|s| file_is_missing(&s.path))))
        && let Some(updated) = mark_recording_missing(lib, id)?
    {
        meeting = updated;
    }
    Ok(meeting)
}

fn file_is_missing(path: &Path) -> bool {
    matches!(std::fs::metadata(path), Err(e) if e.kind() == ErrorKind::NotFound)
}

pub fn expected_recording_path(lib: &Library, meeting: &Meeting) -> Result<Option<PathBuf>> {
    let Some(recording) = &meeting.recording else {
        return Ok(None);
    };
    if !recording.sources.is_empty() {
        let source = recording
            .sources
            .iter()
            .find(|source| file_is_missing(&source.path))
            .or_else(|| recording.sources.first());
        return Ok(source.map(|source| source.path.clone()));
    }
    if recording.path.is_absolute() {
        Ok(Some(recording.path.clone()))
    } else {
        Ok(Some(lib.meeting_dir(&meeting.id)?.join(&recording.path)))
    }
}

/// Checks that all files needed to retry transcription are still available.
/// This probe leaves the saved meeting unchanged.
pub fn recording_available(lib: &Library, meeting: &Meeting) -> bool {
    meeting.recording.as_ref().is_some_and(|recording| {
        recording.state == RecordingState::Available
            && if recording.sources.is_empty() {
                lib.meeting_audio_path(meeting)
                    .ok()
                    .flatten()
                    .is_some_and(|path| path.is_file())
            } else {
                recording.sources.iter().all(|source| source.path.is_file())
            }
    })
}

/// [`recording_available`] using a pre-scanned [`crate::library::TolerantMeetingLookup`]
/// so relative recording paths do not re-scan meeting folders per row.
pub fn recording_available_in(
    meetings: &crate::library::TolerantMeetingLookup<'_>,
    meeting: &Meeting,
) -> bool {
    meeting.recording.as_ref().is_some_and(|recording| {
        recording.state == RecordingState::Available
            && if recording.sources.is_empty() {
                let path = if recording.path.is_absolute() {
                    Some(recording.path.clone())
                } else {
                    meetings
                        .dir(&meeting.id)
                        .ok()
                        .map(|dir| dir.join(&recording.path))
                };
                path.is_some_and(|path| path.is_file())
            } else {
                recording.sources.iter().all(|source| source.path.is_file())
            }
    })
}

pub fn recording_path(lib: &Library, meeting: &Meeting) -> Result<Option<PathBuf>> {
    match meeting
        .recording
        .as_ref()
        .and_then(|recording| recording.sources.first())
    {
        Some(source) => Ok(Some(source.path.clone())),
        None => lib.meeting_audio_path(meeting),
    }
}

fn file_matches(path: &Path, expected: &str) -> Result<bool> {
    let Some(digest) = learning::hash_file(path)? else {
        return Ok(false);
    };
    const HEX: &[u8; 16] = b"0123456789abcdef";
    Ok(expected.len() == 64
        && digest
            .iter()
            .zip(expected.as_bytes().as_chunks::<2>().0)
            .all(|(byte, pair)| *pair == [HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]]))
}

/// Sets `recording.state = missing` when the file is still gone under the
/// lock; returns the saved meeting, or `None` when nothing changed.
pub fn mark_recording_missing(lib: &Library, id: &MeetingId) -> Result<Option<Meeting>> {
    with_index(lib, |tx, index| {
        let current = tx.library().load_meeting(id)?;
        let gone = match current.recording.as_ref() {
            Some(r) if r.state == RecordingState::Available => {
                if r.sources.is_empty() {
                    recording_path(tx.library(), &current)?.is_some_and(|p| file_is_missing(&p))
                } else {
                    r.sources.iter().any(|s| file_is_missing(&s.path))
                }
            }
            _ => false,
        };
        if !gone {
            return Ok(None);
        }
        let meeting = tx.update_meeting(id, |m| {
            if let Some(r) = m.recording.as_mut() {
                r.state = RecordingState::Missing;
            }
            Ok(())
        })?;
        index.upsert_meeting(tx, &meeting)?;
        Ok(Some(meeting))
    })
}

// ---- internals ----

use crate::fold;

fn speaker_not_found(meeting: &MeetingId, speaker: SpeakerId) -> Error {
    Error::NotFound(format!("speaker {speaker} in meeting {meeting}"))
}

fn save_and_index(tx: &mut WriteTx<'_>, index: &mut Index, meeting: &mut Meeting) -> Result<()> {
    meeting.updated_at = schema::now();
    tx.save_meeting(meeting)?;
    index.upsert_meeting(tx, meeting)
}

/// [`save_and_index`] for an edit with Undo. Once `meeting.json` holds the
/// edit it counts, and what fails after that is returned as a warning.
fn publish_and_index(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting: &mut Meeting,
) -> Result<Vec<&'static str>> {
    meeting.updated_at = schema::now();
    let mut followup_warnings = Vec::new();
    if let Some(error) = tx.publish_meeting_edit(meeting)? {
        tracing::warn!(
            code = error.code(),
            "edit published; meeting save incomplete"
        );
        followup_warnings.push("meeting_save_incomplete");
    }
    if let Err(error) = index.upsert_meeting(tx, meeting) {
        tracing::warn!(code = error.code(), "edit saved; index refresh failed");
        followup_warnings.push("index_refresh_failed");
    }
    Ok(followup_warnings)
}

/// Refuses `samples` that no longer come from `speaker` (a kept speaker) of
/// `meeting` as stored now. [`name_speaker`] runs it before changing
/// anything; a caller that changes something first runs it itself.
pub fn check_confirmation_samples(
    meeting: &Meeting,
    speaker: SpeakerId,
    samples: &[ConfirmationSample],
) -> Result<()> {
    validate_samples(samples)?;
    // Samples taken before a reanalysis may come from another voice now
    // carrying this speaker ID.
    if samples.iter().any(|s| {
        s.namespace
            .as_deref()
            .is_some_and(|ns| ns != meeting.speaker_namespace)
    }) {
        return Err(Error::InvalidInput(format!(
            "meeting {} was reanalysed while speaker {speaker} was being sampled; retry",
            meeting.id
        )));
    }
    // A split or merge can move audio during extraction without changing
    // the speaker namespace or group.
    if samples.iter().any(|s| s.namespace.is_some()) {
        let runs = learnable_speech(meeting, speaker);
        if samples
            .iter()
            .any(|s| s.namespace.is_some() && !sample_in_runs(&runs, s.start, s.end))
        {
            return Err(Error::InvalidInput(format!(
                "speaker {speaker}'s turns changed during sampling in meeting {}. Retry naming the speaker.",
                meeting.id
            )));
        }
    }
    Ok(())
}

fn validate_samples(samples: &[ConfirmationSample]) -> Result<()> {
    let Some(first) = samples.first() else {
        return Ok(());
    };
    for s in samples {
        if s.vector.is_empty() || s.vector.len() != first.vector.len() {
            return Err(Error::InvalidInput(
                "confirmation samples must be non-empty vectors of one length".into(),
            ));
        }
        if s.vector.iter().any(|x| !x.is_finite()) || !s.start.is_finite() || !s.end.is_finite() {
            return Err(Error::InvalidInput(
                "confirmation sample is not finite".into(),
            ));
        }
        if s.start < 0.0 || s.end < s.start {
            return Err(Error::InvalidInput(format!(
                "confirmation sample range {}-{} is invalid",
                s.start, s.end
            )));
        }
    }
    Ok(())
}

/// First segment start to last segment end of the speaker; `(0, 0)` without segments.
fn speaker_span(meeting: &Meeting, speaker: SpeakerId) -> (f64, f64) {
    let mut span: Option<(f64, f64)> = None;
    for seg in meeting
        .segments
        .iter()
        .filter(|s| s.speaker == Some(speaker))
    {
        span = Some(match span {
            None => (seg.start, seg.end),
            Some((a, b)) => (a.min(seg.start), b.max(seg.end)),
        });
    }
    span.unwrap_or((0.0, 0.0))
}

/// The valid ranges of `speaker`'s own transcript segments.
fn speaker_segments(
    meeting: &Meeting,
    speaker: SpeakerId,
) -> impl Iterator<Item = (f64, f64)> + '_ {
    meeting
        .segments
        .iter()
        .filter(move |s| {
            s.speaker == Some(speaker)
                && s.start.is_finite()
                && s.end.is_finite()
                && s.start >= 0.0
                && s.end > s.start
        })
        .map(|s| (s.start, s.end))
}

#[allow(clippy::too_many_arguments)]
fn new_voiceprint(
    person: &PersonId,
    model: &str,
    meeting: &Meeting,
    vector: &[f32],
    start: f64,
    end: f64,
    kind: VoiceprintKind,
    strength: Strength,
) -> Voiceprint {
    let sha = meeting.recording.as_ref().map(|r| r.sha256.clone());
    let mut v = vector.to_vec();
    identity::l2_normalize(&mut v);
    Voiceprint {
        id: schema::voiceprint_id(
            person,
            model,
            schema::VoiceprintOrigin::of_meeting(meeting),
            start,
            end,
            kind,
        ),
        model: model.to_owned(),
        dim: v.len(),
        vector_b64: schema::encode_vector(&v),
        source: VoiceprintSource {
            kind,
            meeting_id: Some(meeting.id.clone()),
            sha256: sha,
            start,
            end,
            ranges: Vec::new(),
            speaker_id: None,
            speaker_track: None,
            speaker_namespace: String::new(),
            line: None,
        },
        device: None,
        strength,
        created_at: schema::now(),
    }
}

fn remove_samples_at(vps: &mut Voiceprints, drop: &BTreeSet<usize>) {
    if !drop.is_empty() {
        let mut i = 0;
        vps.embeddings.retain(|_| {
            let keep = !drop.contains(&i);
            i += 1;
            keep
        });
    }
}

/// Keeps at most [`MAX_CONFIRMED`] diverse confirmed samples of `model`.
pub fn cap_confirmed_voiceprints(vps: &mut Voiceprints, model: &str) -> Result<()> {
    let mut drop: BTreeSet<usize> = BTreeSet::new();
    let confirmed: Vec<usize> = (0..vps.embeddings.len())
        .filter(|&i| {
            let e = &vps.embeddings[i];
            e.model == model && e.strength == Strength::Confirmed
        })
        .collect();
    if confirmed.len() > MAX_CONFIRMED {
        // A non-finite sample reads as empty: capping never keeps it.
        let vectors = confirmed
            .iter()
            .map(|&i| {
                let e = &vps.embeddings[i];
                Ok(identity::usable_vector(&e.vector_b64, e.dim)?.unwrap_or_default())
            })
            .collect::<Result<Vec<_>>>()?;
        let keep: BTreeSet<usize> = identity::cap_samples(&vectors, MAX_CONFIRMED)
            .into_iter()
            .collect();
        drop.extend(
            confirmed
                .iter()
                .enumerate()
                .filter(|(k, _)| !keep.contains(k))
                .map(|(_, &i)| i),
        );
    }
    remove_samples_at(vps, &drop);
    Ok(())
}

/// Limits both the confirmed and weak samples of this model.
fn cap_voiceprints(vps: &mut Voiceprints, model: &str) -> Result<()> {
    cap_confirmed_voiceprints(vps, model)?;
    let mut weak: Vec<usize> = (0..vps.embeddings.len())
        .filter(|&i| {
            let e = &vps.embeddings[i];
            e.model == model && e.strength == Strength::Weak
        })
        .collect();
    weak.sort_by_key(|&i| vps.embeddings[i].created_at);
    let kept = identity::cap_weak(weak.len(), MAX_WEAK);
    let drop: BTreeSet<_> = weak[..kept.start].iter().copied().collect();
    remove_samples_at(vps, &drop);
    Ok(())
}

/// Deterministic weak-sample ID for `speaker` only when no other speaker in
/// `meeting` produces the exact same `weak_sample` ID (two speakers on
/// different tracks can share centroid ranges or millisecond-rounded spans,
/// making an ID-less legacy auto sample ambiguous).
fn unique_weak_sample_id(
    meeting: &Meeting,
    speaker: SpeakerId,
    person: &PersonId,
) -> Result<Option<String>> {
    let Some(target) = weak_sample(meeting, speaker, person)? else {
        return Ok(None);
    };
    for other in &meeting.speakers {
        if other.id == speaker {
            continue;
        }
        if weak_sample(meeting, other.id, person)?
            .is_some_and(|other_sample| other_sample.id == target.id)
        {
            return Ok(None);
        }
    }
    Ok(Some(target.id))
}

fn filter_meeting_samples(
    vps: &mut Voiceprints,
    meeting: &Meeting,
    speaker: SpeakerId,
    weak_only: bool,
) -> Result<(usize, BTreeSet<String>, BTreeSet<String>)> {
    let auto_id = unique_weak_sample_id(meeting, speaker, &vps.person_id)?;
    let n = vps.embeddings.len();
    let mut models = BTreeSet::new();
    let mut removed_ids = BTreeSet::new();
    vps.embeddings.retain(|e| {
        let keep = (weak_only && e.strength != Strength::Weak)
            || !sample_of_speaker(e, meeting, speaker, auto_id.as_ref());
        if !keep {
            models.insert(e.model.clone());
            removed_ids.insert(e.id.clone());
        }
        keep
    });
    Ok((n.saturating_sub(vps.embeddings.len()), models, removed_ids))
}

fn drop_meeting_samples_detailed(
    tx: &mut WriteTx<'_>,
    person: &PersonId,
    meeting: &Meeting,
    speaker: SpeakerId,
    weak_only: bool,
) -> Result<(usize, BTreeSet<String>, BTreeSet<String>)> {
    let mut vps = tx.library().load_own_voiceprints(person)?;
    let (removed, models, removed_ids) =
        filter_meeting_samples(&mut vps, meeting, speaker, weak_only)?;
    if removed > 0 {
        tx.save_voiceprints(&vps)?;
    }
    Ok((removed, models, removed_ids))
}

/// Moves `meeting`'s learned samples (every person, kind and model) to the
/// speaker IDs of a new analysis, e.g. after reprocessing renumbered them:
/// `new_speaker` gives the current speaker of each `published` one. A sample
/// whose previous speaker has no single successor (ambiguous or vanished)
/// loses its recorded speaker, so attribution falls back to its audio ranges.
///
/// An auto sample stands for its speaker's auto naming, which the new
/// analysis resolves afresh: its earlier auto person is that speaker's
/// `before` state. Unless its new speaker is already auto-named as the same
/// person in `meeting`, it is removed here; [`sync_weak_samples`] adds the
/// speaker's sample again when resolution names that person once more, and
/// a different resolution leaves the earlier person without it.
///
/// On entry `meeting.speaker_namespace` is the published analysis'. Only
/// samples recorded under it move; they take the new analysis' namespace,
/// which this sets on `meeting`. Save the meeting in the same write: until
/// then the moved samples disagree with the published meeting and are
/// attributed by range. The new namespace derives from the published one
/// and the mapping, so retrying a publication that failed after this ran
/// picks the same one and skips the samples it already moved, instead of
/// applying the mapping twice (which would undo a swap). A mapping that
/// keeps every published speaker keeps the namespace too. Only voiceprint
/// files with a sample that changed (speaker or namespace) or was removed
/// are saved. Returns the number of samples whose speaker changed.
pub fn migrate_sample_speakers(
    tx: &mut WriteTx<'_>,
    meeting: &mut Meeting,
    published: &[SpeakerId],
    new_speaker: impl Fn(SpeakerId) -> Option<SpeakerId>,
) -> Result<usize> {
    let old = std::mem::take(&mut meeting.speaker_namespace);
    meeting.speaker_namespace = if published.iter().all(|&s| new_speaker(s) == Some(s)) {
        old.clone()
    } else {
        // A forget belongs to the old voice, not to the next occupant of
        // its number. The new namespace invalidates all older job snapshots.
        let revisions = std::mem::take(&mut meeting.speaker_forget_revisions);
        for (id, revision) in revisions {
            if published.contains(&id)
                && let Some(next) = new_speaker(id)
            {
                meeting.speaker_forget_revisions.insert(next, revision);
            }
        }
        successor_namespace(&old, published, &new_speaker)
    };
    let meeting = &*meeting;
    let previous = std::cell::OnceCell::new();
    let mut changed = 0;
    for person in tx.library().list_people()? {
        let mut vps = tx.library().load_voiceprints(&person.id)?;
        if !voiceprints_match(&person.id, &vps) {
            continue;
        }
        let mut dirty = false;
        let mut relearn = BTreeSet::new();
        vps.embeddings.retain_mut(|e| {
            if e.source.meeting_id.as_ref() != Some(&meeting.id)
                || e.source.speaker_id.is_none()
                || e.source.speaker_namespace != old
            {
                return true;
            }
            let speaker = e.source.speaker_id.and_then(&new_speaker);
            // Legacy reader samples did not store their track. Recover it
            // from the published analysis before a split clears the last
            // reference to it. Never guess from a reused speaker number.
            if speaker.is_none()
                && e.source.speaker_track.is_none()
                && matches!(
                    e.source.kind,
                    VoiceprintKind::Captions | VoiceprintKind::UiActivity
                )
                && let Some(prior) =
                    previous.get_or_init(|| tx.load_meeting_without_words(&meeting.id).ok())
                && prior.speaker_namespace == old
                && let Some(original) = e.source.speaker_id.and_then(|id| prior.speaker(id))
            {
                e.source.speaker_track = Some(original.track.clone());
            }
            if e.source.kind == VoiceprintKind::LiveConfirmation
                && !speaker.and_then(|id| meeting.speaker(id)).is_some_and(|s| {
                    s.assignment == Assignment::Confirmed && s.named_person() == Some(&person.id)
                })
            {
                relearn.insert(e.model.clone());
                dirty = true;
                return false;
            }
            if speaker != e.source.speaker_id {
                changed += 1;
            }
            let auto_named = |s: &schema::Speaker| {
                s.assignment == Assignment::Auto && s.person_id.as_ref() == Some(&person.id)
            };
            if e.source.kind == VoiceprintKind::Auto
                && e.strength == Strength::Weak
                && !speaker
                    .and_then(|s| meeting.speaker(s))
                    .is_some_and(auto_named)
            {
                dirty = true;
                return false;
            }
            if speaker != e.source.speaker_id {
                e.source.speaker_id = speaker;
                dirty = true;
            }
            if e.source.speaker_namespace != meeting.speaker_namespace {
                e.source
                    .speaker_namespace
                    .clone_from(&meeting.speaker_namespace);
                dirty = true;
            }
            true
        });
        if dirty {
            for model in relearn {
                // Resolution and grouping can still change this analysis.
                // Sweep after the sample change without prioritizing it.
                learning::request(tx, &model, None)?;
            }
            tx.save_voiceprints(&vps)?;
        }
    }
    Ok(changed)
}

/// Namespace of the analysis that renumbers the speakers `published` under
/// `old` through `new_speaker`.
fn successor_namespace(
    old: &str,
    published: &[SpeakerId],
    new_speaker: impl Fn(SpeakerId) -> Option<SpeakerId>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut ids = published.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut h = Sha256::new();
    h.update(old.as_bytes());
    for id in ids {
        h.update(id.number().to_le_bytes());
        h.update(new_speaker(id).map_or(0, SpeakerId::number).to_le_bytes());
    }
    schema::hex(&h.finalize()[..16])
}

/// Boundary tolerance for samples without a recorded speaker: their times
/// went through `f32` and runs merge segments across silences.
const LEGACY_RANGE_EPS_S: f64 = 1e-3;

/// Whether `e` was learned from `speaker` of `meeting`: by its recorded
/// speaker while it belongs to the meeting's current speaker namespace;
/// otherwise by its ranges, which must overlap this speaker's segment runs
/// and no other speaker's segments (both within [`LEGACY_RANGE_EPS_S`]).
/// Within the current namespace, ID-less auto samples can also match `auto_id`.
fn sample_of_speaker(
    e: &Voiceprint,
    meeting: &Meeting,
    speaker: SpeakerId,
    auto_id: Option<&String>,
) -> bool {
    if e.source.line.is_some()
        || e.source.meeting_id.as_ref() != Some(&meeting.id)
        || e.source
            .speaker_track
            .as_ref()
            .is_some_and(|track| meeting.speaker(speaker).is_some_and(|s| &s.track != track))
    {
        return false;
    }
    if let Some(recorded) = e.source.speaker_id
        && e.source.speaker_namespace == meeting.speaker_namespace
    {
        return recorded == speaker;
    }
    match e.source.kind {
        VoiceprintKind::Auto
            if e.source.speaker_namespace == meeting.speaker_namespace
                && auto_id == Some(&e.id) =>
        {
            true
        }
        VoiceprintKind::Auto
        | VoiceprintKind::Confirmation
        | VoiceprintKind::LiveConfirmation
        | VoiceprintKind::Captions
        | VoiceprintKind::UiActivity => legacy_ranges_of_speaker(&e.source, meeting, speaker),
        VoiceprintKind::Hint | VoiceprintKind::Enrollment => false,
    }
}

fn legacy_ranges_of_speaker(
    source: &VoiceprintSource,
    meeting: &Meeting,
    speaker: SpeakerId,
) -> bool {
    let runs = speaker_runs(meeting, speaker, false);
    let overlap = |a: f64, b: f64, start: f64, end: f64| b.min(end) - a.max(start);
    let mut ranges = source
        .audio_ranges()
        .map(|[a, b]| (f64::from(a), f64::from(b)))
        .peekable();
    ranges.peek().is_some()
        && ranges.all(|(start, end)| {
            runs.iter().any(|&(a, b)| {
                overlap(a - LEGACY_RANGE_EPS_S, b + LEGACY_RANGE_EPS_S, start, end) > 0.0
            }) && !meeting.segments.iter().any(|s| {
                s.speaker.is_some_and(|other| other != speaker)
                    && source.speaker_track.as_ref().is_none_or(|t| t == &s.track)
                    && overlap(s.start, s.end, start, end) > LEGACY_RANGE_EPS_S
            })
        })
}

/// Caption and activity samples aligned on a folded group can include
/// members' turns. Only its kept speaker can claim those ranges.
fn sample_speakers(
    meeting: &Meeting,
    speaker: SpeakerId,
    kind: VoiceprintKind,
) -> impl Iterator<Item = SpeakerId> {
    let group = group_of(meeting, speaker).filter(|g| {
        g.kept == speaker && matches!(kind, VoiceprintKind::Captions | VoiceprintKind::UiActivity)
    });
    std::iter::once(speaker).chain(group.into_iter().flat_map(|g| g.members.iter().copied()))
}

/// A reader sample can cover a folded group. A speaker must still own
/// every contributing range, including the parts outside recognized words.
fn sample_matches_speech(meeting: &Meeting, sp: &Speaker, print: &Voiceprint) -> bool {
    // A legacy centroid can have neither segments nor time bounds.
    // Require the original centroid itself when we cannot verify ranges.
    if print.source.ranges.is_empty() && print.source.start >= print.source.end {
        return sp
            .centroid
            .as_ref()
            .is_some_and(|c| c.model == print.model && c.vector_b64 == print.vector_b64);
    }
    // A confirmed centroid can include clean diarization intervals that
    // extend beyond the words in the transcript.
    let mut runs = Vec::new();
    for id in sample_speakers(meeting, sp.id, print.source.kind) {
        let Some(member) = meeting.speaker(id) else {
            continue;
        };
        runs.extend(speaker_runs(meeting, id, false));
        runs.extend(member.clean_speech.iter().map(|&[a, b]| (a, b)));
    }
    print
        .source
        .audio_ranges()
        .all(|[start, end]| sample_in_runs(&runs, start, end))
}

fn sample_in_runs(runs: &[(f64, f64)], start: f32, end: f32) -> bool {
    let rounding = crate::live_identity::ROUNDING_S;
    runs.iter().any(|&(from, to)| {
        f64::from(start.next_up()) >= from - rounding && f64::from(end.next_down()) <= to + rounding
    })
}

/// The speech of `speaker` a voice may learn from, in time order. Naming, the
/// worker, centroids and re-embedding all cut their samples from it.
///
/// Where the analysis saved who spoke when, this is the speaker's clean speech
/// outside every other line, where it touches a line of their own. It leaves
/// out voices the recogniser wrote no words for, music and noise, and a gap
/// between words does not cut it. Tracks without it (older analyses, tracks
/// taken as one voice) use the runs of segments.
pub fn learnable_speech(meeting: &Meeting, speaker: SpeakerId) -> Vec<(f64, f64)> {
    let Some(own) = meeting.speaker(speaker) else {
        return Vec::new();
    };
    if !has_saved_speech(meeting, &own.track) {
        return speaker_runs(meeting, speaker, true);
    }
    let (lines, others): (Vec<_>, Vec<_>) = meeting
        .segments
        .iter()
        .filter(|s| s.track == own.track)
        .partition(|s| s.speaker == Some(speaker) && s.speech_overlap.is_empty());
    let others: Vec<_> = others.iter().map(|s| (s.start, s.end)).collect();
    transcript_edits::subtract_ranges(&own.clean_speech, &others)
        .into_iter()
        .map(|[a, b]| (a, b))
        .filter(|&(a, b)| lines.iter().any(|line| line.start < b && line.end > a))
        .collect()
}

fn has_saved_speech(meeting: &Meeting, track: &str) -> bool {
    let mut speakers = meeting.speakers.iter();
    speakers.any(|s| s.track == track && !s.clean_speech.is_empty())
}

/// Whether audio in `ranges` may become a confirmed voice of `speaker`: the
/// first analysis also averages stretches without a word, such as music on
/// hold. Each range must lie in [`learnable_speech`], apart from half a second
/// in all, since the next speaker's first word often starts before the turn
/// ends. Without saved clean speech there is nothing to check.
fn holds_own_speech(
    meeting: &Meeting,
    speaker: SpeakerId,
    mut ranges: impl Iterator<Item = [f32; 2]>,
) -> bool {
    let analysed = meeting
        .speaker(speaker)
        .is_some_and(|own| has_saved_speech(meeting, &own.track));
    let own = learnable_speech(meeting, speaker);
    !analysed || ranges.all(|range| is_own_speech(&own, range))
}

/// One range of [`holds_own_speech`], with the speaker's learnable speech.
fn is_own_speech(own: &[(f64, f64)], range: [f32; 2]) -> bool {
    let [start, end] = range.map(f64::from);
    let inside = own
        .iter()
        .map(|&(a, b)| (b.min(end) - a.max(start)).max(0.0));
    attribution::continues_turn(inside.sum(), end - start)
}

/// `speaker`'s runs of consecutive segments on each track (time-ordered;
/// another speaker's or an unassigned segment ends a run). With `clean_only`,
/// overlapping speech or a silence that [`continues_turn`] refuses ends a run
/// too. Without it, silences are bridged so samples learned across one are
/// still found.
fn speaker_runs(meeting: &Meeting, speaker: SpeakerId, clean_only: bool) -> Vec<(f64, f64)> {
    let mut segs: Vec<&Segment> = meeting.segments.iter().collect();
    segs.sort_by(|a, b| {
        a.track
            .cmp(&b.track)
            .then(a.start.total_cmp(&b.start))
            .then(a.id.cmp(&b.id))
    });
    let mut runs: Vec<(f64, f64)> = Vec::new();
    let mut open = false;
    let mut track: Option<&str> = None;
    for s in segs {
        let mine = s.speaker == Some(speaker) && (!clean_only || s.speech_overlap.is_empty());
        let same_track = track == Some(s.track.as_str());
        match runs.last_mut() {
            Some(last)
                if mine
                    && open
                    && same_track
                    && (!clean_only || continues_turn(last.1, s.start)) =>
            {
                last.1 = last.1.max(s.end)
            }
            _ if mine => runs.push((s.start, s.end)),
            _ => {}
        }
        open = mine;
        track = Some(s.track.as_str());
    }
    runs
}

/// What identifies a person inside `hints.json` entries.
struct HintKeys {
    id: String,
    is_self: bool,
    emails: BTreeSet<String>,
    names: BTreeSet<String>,
    /// [`key_digest`]s of e-mails and names an earlier forget kept for its
    /// unfinished scrub ([`SCRUB_PENDING`]): matched like `emails` and
    /// `names` once the profile that held their text is gone.
    digests: BTreeSet<String>,
}

impl HintKeys {
    fn new(id: &PersonId, person: Option<&Person>) -> Self {
        let mut keys = Self {
            id: id.to_string(),
            is_self: false,
            emails: BTreeSet::new(),
            names: BTreeSet::new(),
            digests: BTreeSet::new(),
        };
        if let Some(p) = person {
            keys.is_self = p.is_self;
            keys.emails = p.emails.iter().map(|e| fold(e)).collect();
            keys.names = std::iter::once(&p.name)
                .chain(&p.aliases)
                .map(|n| fold(n))
                .filter(|n| !n.is_empty())
                .collect();
        }
        keys
    }

    fn tombstone_digests(&self) -> BTreeSet<String> {
        self.emails
            .iter()
            .chain(&self.names)
            .map(|k| key_digest(k))
            .chain(
                self.names
                    .iter()
                    .flat_map(|name| {
                        std::iter::once(names::folded_name(name)).chain(run_keys(name))
                    })
                    .filter(|name| !name.is_empty())
                    .map(|name| key_digest(&name)),
            )
            .chain(self.digests.iter().cloned())
            .collect()
    }

    /// Every tombstone of a forget but the ID's.
    fn other_marks(&self) -> BTreeSet<String> {
        let mut marks = self.tombstone_digests();
        marks.extend(self.is_self.then(|| key_digest("self")));
        marks.remove(&key_digest(&self.id));
        marks
    }

    /// The [`SCRUB_PENDING`] list of these keys, with no identity text.
    fn scrub_list(&self) -> String {
        let mut items: Vec<String> = self.tombstone_digests().into_iter().collect();
        if self.is_self {
            items.push("self".to_owned());
        }
        items.join(",")
    }

    /// Whether `text` (an e-mail or name, folded) is one of the person's,
    /// by its text or by the digest an earlier forget kept.
    fn known(&self, text: &str, set: &BTreeSet<String>) -> bool {
        let text = fold(text);
        set.contains(&text)
            || (!self.digests.is_empty() && self.digests.contains(&key_digest(&text)))
    }

    /// A person key (`person_key` / `key`): plain or prefixed `email:` /
    /// `name:`, or `self`.
    fn key_matches(&self, key: &str) -> bool {
        let key = fold(key);
        if key == self.id || (key == "self" && self.is_self) {
            return true;
        }
        if let Some(e) = key.strip_prefix("email:") {
            return self.known(e, &self.emails);
        }
        if let Some(n) = key.strip_prefix("name:") {
            return self.known(n, &self.names);
        }
        self.known(&key, &self.emails) || self.known(&key, &self.names)
    }

    /// Whether `row` has one of the person's addresses, whoever it is linked to.
    fn address_in(&self, row: &schema::Participant) -> bool {
        let address = row.email.as_deref();
        address.is_some_and(|address| self.known(address, &self.emails))
    }

    fn entry_matches(&self, entry: &serde_json::Map<String, Value>) -> bool {
        if str_field(entry, "person_id") == Some(self.id.as_str()) {
            return true;
        }
        if ["person_key", "key"]
            .into_iter()
            .filter_map(|k| str_field(entry, k))
            .any(|k| self.key_matches(k))
        {
            return true;
        }
        if self.is_self && entry.get("is_self").and_then(Value::as_bool) == Some(true) {
            return true;
        }
        match str_field(entry, "email") {
            Some(e) => self.known(e, &self.emails),
            None => str_field(entry, "name").is_some_and(|n| self.known(n, &self.names)),
        }
    }
}

fn str_field<'a>(entry: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    entry.get(key).and_then(Value::as_str)
}

/// Removes the person's entries from every `.queue/<job>/hints.json`:
/// array elements that are objects identifying them (person ID, person
/// key, e-mail, name or `is_self`), then elements whose `majority_key`
/// names a removed key. Unknown fields are kept. Returns the number of
/// elements removed. A hint file (or the queue folder) that cannot be read
/// or rewritten is never skipped as if it held nothing: it is added to
/// `unscrubbed` (identifiers and error codes only) and the others are still
/// scrubbed.
fn scrub_hints(root: &Path, keys: &HintKeys, unscrubbed: &mut Vec<String>) -> usize {
    let (queue, entries) = match crate::queue::Queue::open_existing(root).and_then(|queue| {
        queue
            .map(|queue| {
                Ok((
                    queue,
                    crate::cleanup::entries(&root.join(paths::QUEUE_DIR))?,
                ))
            })
            .transpose()
    }) {
        Ok(Some(queue_and_entries)) => queue_and_entries,
        Ok(None) => return 0,
        Err(e) => {
            unscrubbed.push(format!("job queue: {}", e.code()));
            return 0;
        }
    };
    let mut total = 0;
    for entry in entries {
        let name = entry.file_name();
        // Only job folders hold hints.
        let Some(Ok(id)) = name.to_str().map(crate::queue::JobId::parse) else {
            continue;
        };
        let path = entry.path().join(HINTS_JSON);
        let scrubbed = (|| -> Result<usize> {
            let file_type = entry
                .file_type()
                .map_err(|e| Error::io_at(&entry.path(), e))?;
            // inspected: the entry's own type
            if !file_type.is_dir() {
                return Ok(0);
            }
            let Some((bytes, before)) = queue.read_metadata(&id, HINTS_JSON)? else {
                return Ok(0);
            };
            if queue.get(&id)?.kind != crate::queue::MANIFEST_KIND {
                return Err(crate::ledger::write_conflict(&path));
            }
            let mut value: Value = serde_json::from_slice(&bytes)
                .map_err(|e| Error::Schema(format!("{}: {e}", path.display())))?;
            if value["schema_version"].as_u64() != Some(u64::from(HINTS_SCHEMA_VERSION))
                || !value["meeting_id"]
                    .as_str()
                    .is_some_and(|id| MeetingId::parse(id).is_ok())
                || ["people", "speakers"]
                    .iter()
                    .any(|field| value.get(field).is_some_and(|rows| !rows.is_array()))
            {
                return Err(Error::Schema(format!(
                    "{} is not a hints checkpoint",
                    path.display()
                )));
            }
            let mut dropped_keys = BTreeSet::new();
            let mut n = 0;
            for field in ["people", "speakers"] {
                if let Some(rows) = value.get_mut(field) {
                    n += scrub_value(rows, keys, &mut dropped_keys);
                }
            }
            if let Some(rows) = value.get_mut("speakers") {
                n += drop_majority(rows, &dropped_keys);
            }
            if n > 0 {
                let rewritten = fsutil::json_bytes(&path, &value)?;
                queue.rewrite_metadata(&id, HINTS_JSON, &before, &rewritten)?;
            }
            Ok(n)
        })();
        match scrubbed {
            Ok(n) => total += n,
            Err(e) => {
                tracing::warn!(job = %id, code = e.code(), "hints not scrubbed of a forgotten person");
                unscrubbed.push(format!("hints of job {id}: {}", e.code()));
            }
        }
    }
    total
}

fn scrub_value(v: &mut Value, keys: &HintKeys, dropped: &mut BTreeSet<String>) -> usize {
    retain_hint_entries(v, &mut |item| {
        let Some(obj) = item.as_object() else {
            return true;
        };
        if !keys.entry_matches(obj) {
            return true;
        }
        for k in ["person_key", "key"] {
            if let Some(s) = obj.get(k).and_then(Value::as_str) {
                dropped.insert(s.to_owned());
            }
        }
        false
    })
}

fn drop_majority(v: &mut Value, dropped: &BTreeSet<String>) -> usize {
    retain_hint_entries(v, &mut |item| {
        item.get("majority_key")
            .and_then(Value::as_str)
            .is_none_or(|k| !dropped.contains(k))
    })
}

fn retain_hint_entries(v: &mut Value, keep: &mut impl FnMut(&Value) -> bool) -> usize {
    match v {
        Value::Array(items) => {
            let before = items.len();
            items.retain(&mut *keep);
            let mut n = before - items.len();
            for item in items {
                n += retain_hint_entries(item, keep);
            }
            n
        }
        Value::Object(map) => map.values_mut().map(|x| retain_hint_entries(x, keep)).sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests;

fn is_enrollment_wav(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
}

/// The kept enrollment passages of the Me person, `me`
/// (`<lib>/people/<me>/enrollment/*.wav`): count and bytes.
pub fn enrollment_files(library: &Library, me: &PersonId) -> Result<Vec<(PathBuf, u64)>> {
    let dir = library.person_dir(me).join("enrollment");
    let mut files = Vec::new();
    for entry in crate::cleanup::entries(&dir)? {
        let path = entry.path();
        if is_enrollment_wav(&path) {
            let len = entry.metadata().map_err(|e| Error::io_at(&path, e))?.len();
            files.push((path, len));
        }
    }
    files.sort();
    Ok(files)
}
