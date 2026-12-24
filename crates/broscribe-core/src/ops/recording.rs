//! Shared playback file lookup and cache jobs.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local};

use crate::cleanup::{self, Target};
use crate::config::{Config, Retention};
use crate::process::ProcessProbe;
use crate::queue::{ENRICH_KIND, Job, JobId, JobState, PLAYBACK_KIND, Queue, RECORD_FINAL_KIND};
use crate::retention::{self, PLAYBACK_CACHE_DIR, PLAYBACK_WAV_SUFFIX, RetentionStatus};
use crate::schema::{
    self, Assignment, Meeting, Recording, RecordingState, RetentionOverride, VoiceprintKind,
    VoiceprintSource,
};
use crate::{Error, Library, MeetingId, PersonId, Result};

/// Why a recording outside the library is refused: another one was saved over
/// its file.
pub const RECORDING_CHANGED: &str =
    "this file was replaced; put the original back, or import the new one";

/// The [`RECORDING_CHANGED`] refusal of the file at `path`.
pub fn recording_changed(path: &Path) -> Error {
    Error::InvalidInput(format!("{}: {RECORDING_CHANGED}", path.display()))
}

pub fn is_recording_changed(error: &Error) -> bool {
    matches!(error, Error::InvalidInput(message) if message.ends_with(RECORDING_CHANGED))
}

pub struct RecordingKeepEdit {
    pub recording: Recording,
    pub due_date_changed: bool,
}

/// Current consequence of removing a meeting's Keep choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopKeepingEffect {
    pub policy: Retention,
    pub status: RetentionStatus,
}

impl StopKeepingEffect {
    /// Whether approving `self` authorizes `current`, the consequence decided
    /// again when the choice is saved: the same policy, and either the same
    /// consequence or, both ways, a deletion disclosed — "due" and "once
    /// background work finishes" both told the person the recording goes,
    /// so work that ends (or starts) in between changes only when (R20A-6).
    fn covers(&self, current: &Self) -> bool {
        let discloses_deletion = |effect: &Self| {
            effect.status.verdict.is_delete()
                || effect.status.verdict
                    == retention::Verdict::Keep(retention::KeepReason::LiveJobs)
        };
        self.policy == current.policy
            && (self == current || (discloses_deletion(self) && discloses_deletion(current)))
    }
}

pub struct RecordingKeepCheck<'a> {
    pub approved: Option<&'a StopKeepingEffect>,
    pub probe: &'a dyn ProcessProbe,
}

pub enum RecordingKeepOutcome {
    Changed(RecordingKeepEdit, Option<StopKeepingEffect>),
    Confirm(StopKeepingEffect),
}

/// Whether the recording is available for a Keep edit. Owned audio must open.
pub fn recording_available_for_keep(lib: &Library, meeting: &Meeting) -> Result<bool> {
    let Some(recording) = &meeting.recording else {
        return Ok(false);
    };
    if recording.state != RecordingState::Available {
        return Ok(false);
    }
    if recording.handling != schema::Handling::Reference
        && let Some(path) = lib.meeting_audio_path(meeting)?
    {
        return cleanup::openable_file(&path);
    }
    Ok(true)
}

/// Set or clear the meeting's Keep choice and refresh its due date. A normal
/// retention pass owns deletion. A desktop edit or replay supplies the
/// recording and override it saw, so it cannot change a different choice.
pub fn set_recording_keep(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    keep: bool,
    expected: Option<&Recording>,
) -> Result<RecordingKeepEdit> {
    match set_recording_keep_checked(lib, data_dir, id, keep, expected, None)? {
        RecordingKeepOutcome::Changed(edit, _) => Ok(edit),
        RecordingKeepOutcome::Confirm(_) => unreachable!("no confirmation requested"),
    }
}

/// For interactive callers, decide and save under the same library writer.
/// Approving a disclosure only authorizes the consequence actually shown.
pub fn set_recording_keep_checked(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    keep: bool,
    expected: Option<&Recording>,
    check: Option<RecordingKeepCheck<'_>>,
) -> Result<RecordingKeepOutcome> {
    super::with_index(lib, |tx, index| {
        let changed = || Error::Service {
            code: "meeting_edit_changed",
            message: "The recording or its retention choice changed.".into(),
        };
        let mut meeting = tx.library().load_meeting(id)?;
        let recording = meeting.recording.as_ref().ok_or_else(|| {
            expected.map_or_else(
                || Error::NotFound(format!("{id} has no recording")),
                |_| changed(),
            )
        })?;
        if expected.is_some_and(|expected| {
            let mut current = recording.clone();
            current.delete_after = expected.delete_after;
            current != *expected
        }) {
            return Err(changed());
        }
        if !recording_available_for_keep(tx.library(), &meeting)? {
            return Err(recording_unavailable(id, recording.state));
        }
        let previous = recording.retention_override;
        if !keep && previous == Some(RetentionOverride::DeleteNow) {
            return Err(Error::InvalidInput(
                "The recording is scheduled for deletion.".into(),
            ));
        }
        let pending = if keep {
            cleanup::pending_entry(tx.root(), &Target::Recording(id.clone()))?
        } else {
            None
        };
        if let Some(entry) = &pending {
            entry.check_profile(tx.library())?;
            if !entry.untouched {
                return Err(entry.error());
            }
        }
        let old_due = recording.delete_after;
        let (outcome, saved) = Config::with_current(data_dir, |config| {
            let now = schema::now();
            let effect = if let Some(check) = check.filter(|_| !keep) {
                let without_work =
                    retention::legacy_storage_status(tx.library(), &tx.meeting_dir(id)?, &meeting)
                        .unwrap_or_else(|| {
                            retention::explain_after_stop_keeping(&meeting, config, now, false)
                        });
                let due_without_work = without_work.verdict.is_delete();
                // Only what the text says: a queue that cannot be read now
                // says "due" (the deletion itself plans again).
                let in_use = due_without_work
                    && recording_in_use(lib, check.probe, &meeting, now).unwrap_or(false);
                let status = if in_use {
                    retention::explain_after_stop_keeping(&meeting, config, now, true)
                } else {
                    without_work
                };
                let effect = StopKeepingEffect {
                    policy: config.retention,
                    status,
                };
                if due_without_work && !check.approved.is_some_and(|a| a.covers(&effect)) {
                    return Ok((RecordingKeepOutcome::Confirm(effect), false));
                }
                Some(effect)
            } else {
                None
            };
            let choice = keep.then_some(RetentionOverride::Keep);
            meeting.recording.as_mut().unwrap().retention_override = choice;
            let due = retention::delete_after(&meeting, config);
            let recording = meeting.recording.as_mut().unwrap();
            recording.delete_after = due;
            let edit = RecordingKeepEdit {
                recording: recording.clone(),
                due_date_changed: old_due != due,
            };
            let saved = previous != choice || edit.due_date_changed;
            if saved {
                meeting.updated_at = now;
                tx.save_meeting(&meeting)?;
            }
            Ok((RecordingKeepOutcome::Changed(edit, effect), saved))
        })?;
        if saved {
            index.upsert_meeting(tx, &meeting)?;
        }
        if let Some(entry) = pending {
            cleanup::dismiss(tx, &entry)?;
        }
        Ok(outcome)
    })
}

/// A job may read the recording until it finishes and releases its lease.
/// Enrichment blocks retention only while its lease is held. Template, translation and
/// Search jobs use the transcript alone. A final recording job holds its recording and
/// capture journal until it reaches `Done` (including after exhausting
/// retries) so Storage never removes a capture held for recovery.
pub fn recording_job_in_use(
    queue: &Queue,
    job: &Job,
    probe: &dyn ProcessProbe,
    now: DateTime<FixedOffset>,
) -> bool {
    match job.kind.as_str() {
        _ if job.uses_transcript_only() => false,
        ENRICH_KIND => queue.holder(job, probe, now).running(),
        RECORD_FINAL_KIND => job.state != JobState::Done || queue.holder(job, probe, now).running(),
        _ => {
            matches!(
                job.state,
                JobState::Queued | JobState::Running | JobState::Analyzed
            ) || queue.holder(job, probe, now).running()
        }
    }
}

/// Only an explicit deletion may abandon undelivered requests from a
/// different profile. Queued or running jobs are always checked separately.
pub fn confirmations_hold_recording(
    lib: &Library,
    meeting: &Meeting,
    explicit_delete: bool,
) -> bool {
    meeting
        .pending_confirmations
        .iter()
        .any(|request| !explicit_delete || request.profile.as_deref() == lib.job_profile())
}

/// Pending confirmations need the recording even before they reach the ledger.
pub fn recording_in_use(
    lib: &Library,
    probe: &dyn ProcessProbe,
    meeting: &Meeting,
    now: DateTime<FixedOffset>,
) -> Result<bool> {
    if confirmations_hold_recording(lib, meeting, false) {
        return Ok(true);
    }
    let Some(queue) = Queue::open_existing(lib.root())? else {
        return Ok(false);
    };
    Ok(listed_jobs(lib, &queue, meeting)?
        .iter()
        .any(|job| recording_job_in_use(&queue, job, probe, now)))
}

/// The readable jobs `meeting`'s ledger lists.
pub fn listed_jobs(lib: &Library, queue: &Queue, meeting: &Meeting) -> Result<Vec<Job>> {
    let store = crate::ledger::Store::library(queue.root());
    let ledger = match store.read(&crate::ledger::Owner::Meeting(meeting.id.clone()))? {
        Some(ledger) => Some(ledger),
        None => crate::ledger::migrated_ledger(lib, &lib.meeting_dir(&meeting.id)?, meeting)?,
    };
    // The removal planner checks every listed folder, including those
    // with an unreadable job record. Continue looking for readable holders.
    let mut jobs: Vec<Job> = ledger
        .iter()
        .flat_map(crate::ledger::listed_jobs)
        .filter_map(|id| queue.get(&id).ok())
        .collect();
    if let Some(session) = crate::lifecycle::recording_session(meeting) {
        let final_job = JobId::for_key(RECORD_FINAL_KIND, session);
        if !jobs.iter().any(|job| job.id == final_job)
            && let Ok(job) = queue.get(&final_job)
        {
            jobs.push(job);
        }
    }
    Ok(jobs)
}

/// What the recording's retention plan says now, for the meeting's header
/// and Why?: whether a job may still read it, and — when it is due and no
/// job holds it — the pending removal its plan would leave
/// ([`crate::lifecycle::plan_recording_removal`], the plan retention
/// carries out), instead of a verdict.
pub fn recording_retention(
    lib: &Library,
    probe: &dyn ProcessProbe,
    config: &Config,
    meeting: &Meeting,
    cache_dir: Option<&Path>,
    journal_root: Option<&Path>,
) -> Result<(bool, Option<crate::cleanup::PendingEntry>)> {
    let now = schema::now();
    let dir = lib.meeting_dir(&meeting.id)?;
    let in_use = recording_in_use(lib, probe, meeting, now)?;
    if retention::legacy_storage_status(lib, &dir, meeting).is_some() {
        return Ok((in_use, None));
    }
    let status = retention::explain(meeting, config, now, in_use);
    if !status.verdict.is_delete() {
        return Ok((in_use, None));
    }
    let stores = crate::lifecycle::stores(lib, cache_dir, journal_root);
    let (removal, _) =
        crate::lifecycle::plan_recording_removal(probe, &stores, meeting, (lib, &dir));
    Ok((in_use, removal.pending()))
}

/// Keep and Stop keeping refuse a recording that is no longer available.
pub const RECORDING_UNAVAILABLE: &str = "recording_unavailable";

fn recording_unavailable(id: &MeetingId, state: RecordingState) -> Error {
    let what = match state {
        RecordingState::Deleted => "was already deleted",
        RecordingState::Missing | RecordingState::Available => "is missing",
    };
    Error::Service {
        code: RECORDING_UNAVAILABLE,
        message: format!(
            "The recording of {id} {what}; there is no audio to keep. Nothing was changed."
        ),
    }
}

/// Folder holding the retained source of enrollment voice samples.
pub const ENROLLMENT_DIR: &str = "enrollment";

/// Queue key of the `playback-cache` job for one recording.
pub fn playback_cache_key(meeting: &MeetingId, sha256: &str) -> String {
    format!("{meeting}/{sha256}")
}

fn profile_playback_key(lib: &Library, meeting: &MeetingId, sha256: &str) -> String {
    let mut key = playback_cache_key(meeting, sha256);
    if let Some(destination) = lib.playback_destination() {
        key.push('/');
        key.push_str(destination);
    }
    key
}

pub fn playback_cache_job_id(lib: &Library, meeting: &MeetingId, sha256: &str) -> JobId {
    JobId::for_key(PLAYBACK_KIND, &profile_playback_key(lib, meeting, sha256))
}

/// Queues the `playback-cache` job for the recording.
pub fn enqueue_playback_cache(
    lib: &Library,
    meeting_id: &MeetingId,
    sha256: &str,
) -> Result<JobId> {
    lib.write(|tx| {
        Queue::open(tx.root())?.enqueue(
            tx,
            PLAYBACK_KIND,
            &profile_playback_key(lib, meeting_id, sha256),
            serde_json::json!({ "meeting_id": meeting_id }),
        )
    })
}

/// The legacy `<cache_dir>/playback/<sha256>.wav` path. Used to find or
/// report copies from before recording revisions were stored in the ledger.
pub fn playback_cache_path(cache_dir: &Path, sha256: &str) -> PathBuf {
    cache_dir
        .join(PLAYBACK_CACHE_DIR)
        .join(format!("{sha256}{PLAYBACK_WAV_SUFFIX}"))
}

/// A candidate for a new playback copy. Slot 1 has no suffix. Callers must
/// publish exclusively, checking occupied names and ledger reservations.
pub fn playback_cache_candidate(
    cache_dir: &Path,
    started_at: DateTime<FixedOffset>,
    sha256: &str,
    slot: usize,
) -> Result<PathBuf> {
    if !cleanup::is_sha256(sha256) {
        return Err(Error::Schema("the recording has an invalid SHA-256".into()));
    }
    let started_at = started_at.with_timezone(&Local);
    let stamp = started_at.format("%Y-%m-%d-%H%M");
    let prefix = &sha256[..8];
    let name = if slot == 1 {
        format!("{stamp}-{prefix}{PLAYBACK_WAV_SUFFIX}")
    } else {
        format!("{stamp}-{prefix}-{slot}{PLAYBACK_WAV_SUFFIX}")
    };
    Ok(cache_dir.join(PLAYBACK_CACHE_DIR).join(name))
}

/// Whether `name` is a readable playback copy filename
/// (`YYYY-MM-DD-HHMM-<8 hex>[-n].wav`, `n >= 2`). Only readable-named copies
/// may be removed automatically; legacy 64-hex WAVs are never removed.
pub fn is_readable_playback_cache_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(PLAYBACK_WAV_SUFFIX) else {
        return false;
    };
    let Some((date, tail)) = stem.split_at_checked(15) else {
        return false;
    };
    let Some(rest) = tail.strip_prefix('-') else {
        return false;
    };
    let hash = match rest.split_once('-') {
        Some((hash, suffix))
            if suffix
                .parse::<usize>()
                .is_ok_and(|n| n >= 2 && n.to_string() == suffix) =>
        {
            hash
        }
        Some(_) => return false,
        None => rest,
    };
    chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%d-%H%M").is_ok()
        && hash.len() == 8
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The recording hash embedded in an old playback copy's name.
pub fn legacy_playback_cache_sha(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(PLAYBACK_WAV_SUFFIX)?;
    let hash = match stem.split_once('.') {
        Some((hash, token))
            if token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            hash
        }
        Some(_) => return None,
        None => stem,
    };
    cleanup::is_sha256(hash).then_some(hash)
}

/// Finds a playable copy in this meeting's profile ledger by full recording
/// hash. Older ledgered copies still carry that full hash in the name.
pub fn ready_playback_cache(
    lib: &Library,
    cache_dir: &Path,
    meeting: &MeetingId,
    sha256: &str,
) -> Result<Option<PathBuf>> {
    find_playback_cache(lib, cache_dir, meeting, sha256, |store, entry| {
        matches!(
            crate::ledger::check(store, entry),
            crate::ledger::Check::Matches
        )
        .then(|| store.resolve(entry))
    })
}

/// Opens and verifies the selected cache against this meeting's ledger.
pub fn open_ready_playback_cache(
    lib: &Library,
    cache_dir: &Path,
    meeting: &MeetingId,
    sha256: &str,
    path: &Path,
) -> Result<Option<cleanup::OpenPlaybackCache>> {
    find_playback_cache(lib, cache_dir, meeting, sha256, |store, entry| {
        if store.resolve(entry) != path {
            return None;
        }
        cleanup::StoreRoot::open(store.base())
            .ok()??
            .open_playback_file(path, &entry.mark)
    })
}

fn find_playback_cache<T>(
    lib: &Library,
    cache_dir: &Path,
    meeting: &MeetingId,
    sha256: &str,
    mut accept: impl FnMut(&crate::ledger::Store, &crate::ledger::Entry) -> Option<T>,
) -> Result<Option<T>> {
    use crate::ledger::{Kind, Mark, Owner, Store};

    let store = Store::cache(cache_dir, lib.root());
    let Some(ledger) = store.read(&Owner::Meeting(meeting.clone()))? else {
        return Ok(None);
    };
    if !std::fs::symlink_metadata(cache_dir.join(PLAYBACK_CACHE_DIR)).is_ok_and(|m| m.is_dir()) {
        return Ok(None);
    }
    if !cleanup::is_sha256(sha256) {
        return Ok(None);
    }
    Ok(ledger.entries.iter().find_map(|entry| {
        if entry.kind != Kind::PlaybackCache
            || !matches!(entry.mark, Mark::File { .. })
            || entry.path.parent() != Some(Path::new(PLAYBACK_CACHE_DIR))
        {
            return None;
        }
        let recording_sha = entry
            .recording_sha256
            .as_deref()
            .or_else(|| legacy_playback_cache_sha(entry.path.file_name()?.to_str()?));
        if recording_sha == Some(sha256) {
            accept(&store, entry)
        } else {
            None
        }
    }))
}

// ---- progress events ----

/// Where a voice sample's audio lives.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ClipSource {
    /// A meeting's recording; `sha256` pins the recording the sample came
    /// from, when known.
    Meeting {
        meeting_id: MeetingId,
        sha256: Option<String>,
    },
    /// The kept enrollment passage `people/<id>/enrollment/<sha256>.wav`.
    Enrollment { person_id: PersonId, sha256: String },
}

/// A bounded range of a recording, in seconds from its start.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub source: ClipSource,
    pub start_s: f64,
    pub end_s: f64,
}

/// The playable cache of a recording another format than the player's.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackCache {
    pub path: PathBuf,
    pub exists: bool,
    pub meeting_id: MeetingId,
    pub sha256: String,
}

/// Why a voice sample's audio clip cannot be played.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipUnavailableReason {
    VoiceReadingDeleted,
    MeetingDeleted,
    NoRecording,
    SampleRecordingReplaced,
    RecordingDeleted,
    RecordingMissing,
}

impl ClipUnavailableReason {
    pub const ALL: [Self; 6] = [
        Self::VoiceReadingDeleted,
        Self::MeetingDeleted,
        Self::NoRecording,
        Self::SampleRecordingReplaced,
        Self::RecordingDeleted,
        Self::RecordingMissing,
    ];

    pub fn text(self) -> &'static str {
        match self {
            Self::VoiceReadingDeleted => "The voice reading was deleted.",
            Self::MeetingDeleted => "The meeting was deleted.",
            Self::NoRecording => "This meeting has no recording.",
            Self::SampleRecordingReplaced => {
                "The recording this sample came from is no longer in the meeting."
            }
            Self::RecordingDeleted => "The recording was deleted.",
            Self::RecordingMissing => "The recording file is missing.",
        }
    }
}

impl std::fmt::Display for ClipUnavailableReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.text())
    }
}

/// A clip's files as found on disk.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipFiles {
    Found {
        audio: PathBuf,
        /// `None` for files that are always playable (enrollment WAVs).
        cache: Option<PlaybackCache>,
        mix_required: bool,
    },
    Unavailable(ClipUnavailableReason),
}

/// Finds the files of `source` (reads the disk: background executor only).
pub fn locate_clip(lib: &Library, cache_dir: &Path, source: &ClipSource) -> Result<ClipFiles> {
    match source {
        ClipSource::Enrollment { person_id, sha256 } => {
            let audio = lib
                .person_dir(person_id)
                .join(ENROLLMENT_DIR)
                .join(format!("{sha256}.wav"));
            Ok(if audio.is_file() {
                ClipFiles::Found {
                    audio,
                    cache: None,
                    mix_required: false,
                }
            } else {
                ClipFiles::Unavailable(ClipUnavailableReason::VoiceReadingDeleted)
            })
        }
        ClipSource::Meeting { meeting_id, sha256 } => {
            let (dir, meeting) = match lib.find_meeting_without_segments(meeting_id) {
                Ok(found) => found,
                Err(Error::NotFound(_)) => {
                    return Ok(ClipFiles::Unavailable(
                        ClipUnavailableReason::MeetingDeleted,
                    ));
                }
                Err(e) => return Err(e),
            };
            locate_meeting_clip_at(lib, cache_dir, &dir, &meeting, sha256.as_deref())
        }
    }
}

/// [`locate_clip`] for a meeting whose folder and record are already loaded:
/// locates its recording without re-scanning the library or deserializing segments.
pub fn locate_meeting_clip_at(
    lib: &Library,
    cache_dir: &Path,
    meeting_dir: &Path,
    meeting: &Meeting,
    sha256: Option<&str>,
) -> Result<ClipFiles> {
    let Some(rec) = meeting.recording.as_ref() else {
        return Ok(ClipFiles::Unavailable(ClipUnavailableReason::NoRecording));
    };
    if sha256.is_some_and(|s| s != rec.sha256) {
        return Ok(ClipFiles::Unavailable(
            ClipUnavailableReason::SampleRecordingReplaced,
        ));
    }
    match rec.state {
        RecordingState::Available => {}
        RecordingState::Deleted => {
            return Ok(ClipFiles::Unavailable(
                ClipUnavailableReason::RecordingDeleted,
            ));
        }
        RecordingState::Missing => {
            return Ok(ClipFiles::Unavailable(
                ClipUnavailableReason::RecordingMissing,
            ));
        }
    }
    let audio = match rec.sources.first() {
        Some(source) => source.path.clone(),
        None if rec.path.is_absolute() => rec.path.clone(),
        None => meeting_dir.join(&rec.path),
    };
    if (rec.sources.is_empty() && !audio.is_file())
        || rec.sources.iter().any(|source| !source.path.is_file())
    {
        return Ok(ClipFiles::Unavailable(
            ClipUnavailableReason::RecordingMissing,
        ));
    }
    let ready = ready_playback_cache(lib, cache_dir, &meeting.id, &rec.sha256)
        .ok()
        .flatten();
    let exists = ready.is_some();
    let path = match ready {
        Some(path) => path,
        None => playback_cache_candidate(cache_dir, meeting.started_at, &rec.sha256, 1)?,
    };
    Ok(ClipFiles::Found {
        audio,
        mix_required: !rec.sources.is_empty(),
        cache: Some(PlaybackCache {
            path,
            exists,
            meeting_id: meeting.id.clone(),
            sha256: rec.sha256.clone(),
        }),
    })
}

/// A stored sample with a valid clip for the merge preview, confirmed first.
/// This checks metadata only; [`locate_clip`] checks availability.
pub fn reference_sample(
    prints: &schema::Voiceprints,
    person: &PersonId,
    model: Option<&str>,
) -> Option<VoiceprintSource> {
    prints
        .embeddings
        .iter()
        .filter(|print| {
            model.is_none_or(|model| print.model == model)
                && clip_of(person, &print.source).is_some()
        })
        .max_by_key(|print| print.strength == schema::Strength::Confirmed)
        .map(|print| print.source.clone())
}

/// Meetings [`reference_clip`] reads at most per lookup, newest first.
const REFERENCE_MEETINGS: usize = 10;

/// A currently available clip of the person's known voice, skipping
/// `exclude_meetings`. In order:
///
/// 1. their newest enrollment recording on disk (one person speaking);
/// 2. else their best clean line in another meeting: of the 10 newest
///    meetings the index lists with an available recording and a shown
///    speaker confirmed as them, then (when none gives a clip, or the index
///    is missing or behind) of the 10 newest others their confirmed voice
///    samples come from (line corrections aside), the first with an
///    available recording where a shown speaker is still confirmed as them
///    yields the first of that speaker's
///    [`sample_clips`](super::sample_clips) from a transcript line with at
///    most 30 % overlap from other speech (any track, as playback mixes them);
/// 3. else `None`.
///
/// Capped to [`super::MAX_SAMPLE_S`]. Reads the library, the index and
/// audio paths on disk, so call on a background executor.
/// Operation-scoped resolver for [`reference_clip`] that shares one read-only
/// index connection, one directory lookup, and word-stripped meeting loads
/// across multiple people.
pub struct ReferenceClipResolver<'a> {
    lib: &'a Library,
    cache_dir: &'a Path,
    index: OnceCell<Option<crate::index::Index>>,
    lookup: OnceCell<Option<crate::library::TolerantMeetingLookup<'a>>>,
    meetings: HashMap<MeetingId, Option<CachedReferenceMeeting>>,
}

struct CachedReferenceMeeting {
    meeting_id: MeetingId,
    sha256: String,
    clips_by_person: HashMap<PersonId, super::review::SampleClip>,
}

impl<'a> ReferenceClipResolver<'a> {
    pub fn new(lib: &'a Library, cache_dir: &'a Path) -> Self {
        Self {
            lib,
            cache_dir,
            index: OnceCell::new(),
            lookup: OnceCell::new(),
            meetings: HashMap::new(),
        }
    }

    pub fn clip(&mut self, person: &PersonId, exclude_meetings: &[MeetingId]) -> Option<Clip> {
        // No retained sample still leaves the meetings the index knows. Ignore a
        // misplaced voiceprints file whose embedded owner belongs to another profile.
        let prints = self
            .lib
            .load_voiceprints(person)
            .ok()
            .filter(|vps| vps.person_id == *person)
            .unwrap_or_else(|| schema::Voiceprints::empty(person.clone()));
        // Newest first by when each sample was saved: a profile merge appends
        // the other profile's older samples after the newer ones.
        let mut newest: Vec<&schema::Voiceprint> = prints.embeddings.iter().collect();
        newest.sort_by_key(|print| std::cmp::Reverse(print.created_at));
        // Never a meeting under review: setup can enroll someone from a stretch
        // of a meeting, and that stretch must not be compared with itself.
        let outside = |print: &&&schema::Voiceprint| {
            print
                .source
                .meeting_id
                .as_ref()
                .is_none_or(|id| !exclude_meetings.contains(id))
        };
        let enrollment = newest
            .iter()
            .filter(|print| print.source.kind == VoiceprintKind::Enrollment)
            .filter(outside)
            .filter_map(|print| clip_of(person, &print.source))
            .find(|clip| {
                matches!(
                    locate_clip(self.lib, self.cache_dir, &clip.source),
                    Ok(ClipFiles::Found { .. })
                )
            });
        if let Some(clip) = enrollment {
            return Some(Clip {
                end_s: clip.end_s.min(clip.start_s + super::MAX_SAMPLE_S),
                ..clip
            });
        }
        // Meetings where someone confirmed this voice with the recording kept:
        // retained samples are chosen by voice spread, not date, so with
        // retention they can all point at deleted audio. Read-only and never
        // migrated; a missing or older index falls through to the samples.
        let indexed = self
            .index
            .get_or_init(|| crate::index::Index::open_unmigrated(self.lib.root()).ok())
            .as_ref()
            .and_then(|index| {
                index
                    .confirmed_audio_meetings(person, exclude_meetings, REFERENCE_MEETINGS)
                    .ok()
            })
            .unwrap_or_default();
        for id in &indexed {
            if let Some(clip) = self.meeting_reference(person, id) {
                return Some(clip);
            }
        }
        // Meetings where someone confirmed this voice, newest sample first: an
        // automatic name alone never makes a meeting a source, and a line
        // correction names one line, not a speaker.
        let mut meetings: Vec<&MeetingId> = Vec::new();
        for print in &newest {
            if let Some(id) = print.source.meeting_id.as_ref().filter(|id| {
                print.strength == schema::Strength::Confirmed
                    && print.source.line.is_none()
                    && !exclude_meetings.contains(id)
                    && !indexed.contains(id)
                    && !meetings.contains(id)
            }) {
                meetings.push(id);
            }
        }
        meetings
            .into_iter()
            .take(REFERENCE_MEETINGS)
            .find_map(|id| self.meeting_reference(person, id))
    }

    fn meeting_reference(&mut self, person: &PersonId, id: &MeetingId) -> Option<Clip> {
        let lib = self.lib;
        let cache_dir = self.cache_dir;
        let lookup = &self.lookup;
        let cached = self.meetings.entry(id.clone()).or_insert_with(|| {
            let (dir, meeting) = match lookup.get_or_init(|| lib.meeting_lookup_tolerant().ok()) {
                Some(lookup) => lookup.find_without_words(id).ok()?,
                None => lib.find_meeting_without_words(id).ok()?,
            };
            let sha256 = meeting.recording.as_ref()?.sha256.clone();
            if !matches!(
                locate_meeting_clip_at(lib, cache_dir, &dir, &meeting, Some(&sha256)),
                Ok(ClipFiles::Found { .. })
            ) {
                return None;
            }
            // Build one shared interval projection per referenced meeting,
            // precompute the first clean clip per confirmed person, and drop
            // the meeting immediately instead of retaining it across people.
            let clips = super::review::MeetingSampleClips::new(&meeting);
            let mut clips_by_person = HashMap::new();
            for s in super::effective_speakers(&meeting) {
                if s.assignment == Assignment::Confirmed
                    && let Some(person_id) = &s.person_id
                    && !clips_by_person.contains_key(person_id)
                    && let Some(line) = clips.clean_sample_clips(s.id).into_iter().next()
                {
                    clips_by_person.insert(person_id.clone(), line);
                }
            }
            Some(CachedReferenceMeeting {
                meeting_id: meeting.id,
                sha256,
                clips_by_person,
            })
        });
        let cached = cached.as_ref()?;
        let line = cached.clips_by_person.get(person)?;
        Some(Clip {
            source: ClipSource::Meeting {
                meeting_id: cached.meeting_id.clone(),
                sha256: Some(cached.sha256.clone()),
            },
            start_s: line.start,
            end_s: line.end,
        })
    }
}

pub fn reference_clip(
    lib: &Library,
    cache_dir: &Path,
    person: &PersonId,
    exclude_meetings: &[MeetingId],
) -> Option<Clip> {
    ReferenceClipResolver::new(lib, cache_dir).clip(person, exclude_meetings)
}

fn clip_source(person: &PersonId, src: &VoiceprintSource) -> Option<ClipSource> {
    match (src.kind, &src.meeting_id, &src.sha256) {
        (_, Some(meeting_id), sha256) => Some(ClipSource::Meeting {
            meeting_id: meeting_id.clone(),
            sha256: sha256.clone(),
        }),
        (VoiceprintKind::Enrollment, None, Some(sha256)) => Some(ClipSource::Enrollment {
            person_id: person.clone(),
            sha256: sha256.clone(),
        }),
        _ => None,
    }
}

/// Where a voiceprint's audio can be replayed from: its longest contributing
/// range ([`VoiceprintSource::audio_ranges`]), never the span across ranges,
/// which can hold other speakers.
pub fn clip_of(person: &PersonId, src: &VoiceprintSource) -> Option<Clip> {
    let source = clip_source(person, src)?;
    let (start_s, end_s) = longest(
        src.audio_ranges()
            .map(|[start, end]| (f64::from(start), f64::from(end))),
    )?;
    Some(Clip {
        source,
        start_s,
        end_s,
    })
}

/// Whether [`clip_of_sample_in_meeting`] reads the sample's meeting: a
/// meeting sample saved without ranges by an earlier version, whose stored
/// span can hold other voices between its speaker's turns.
pub fn sample_reads_meeting(src: &VoiceprintSource) -> bool {
    src.ranges.is_empty()
        && src.meeting_id.is_some()
        && src.kind != VoiceprintKind::Enrollment
        && src.line.is_none()
}

/// [`clip_of`], with a legacy range-less meeting sample narrowed to one
/// turn of its speaker. Reads the meeting only for such a sample
/// ([`sample_reads_meeting`]), so call on a background executor.
pub fn clip_of_sample(lib: &Library, person: &PersonId, src: &VoiceprintSource) -> Option<Clip> {
    let meeting = sample_reads_meeting(src)
        .then(|| lib.load_meeting(src.meeting_id.as_ref()?).ok())
        .flatten();
    clip_of_sample_in_meeting(meeting.as_ref(), person, src)
}

/// [`clip_of_sample`] with the sample's meeting already read (`None` when
/// unreadable). A range-less meeting sample plays the longest stretch of
/// its speaker inside the stored span: a transcript turn of that speaker
/// not corrected to someone else, else a saved clean turn. Its speaker is
/// the recorded one while the meeting keeps that analysis, or the only
/// speaker named as `person` for a sample that recorded none. Otherwise (a
/// different meeting or recording, a reanalysis, no single speaker, no
/// such turn) it plays the stored span, as [`clip_of`].
pub fn clip_of_sample_in_meeting(
    meeting: Option<&Meeting>,
    person: &PersonId,
    src: &VoiceprintSource,
) -> Option<Clip> {
    let stored = clip_of(person, src);
    if !sample_reads_meeting(src) {
        return stored;
    }
    let Some(meeting) = meeting.filter(|m| {
        src.meeting_id.as_ref() == Some(&m.id)
            && src
                .sha256
                .as_ref()
                .is_none_or(|sha| m.recording.as_ref().is_some_and(|rec| rec.sha256 == *sha))
    }) else {
        return stored;
    };
    let members = match src.speaker_id {
        Some(id) if meeting.speaker_namespace == src.speaker_namespace => vec![id],
        Some(_) => return stored,
        None => {
            let mut named =
                super::effective_speakers(meeting).filter(|s| s.named_person() == Some(person));
            match (named.next(), named.next()) {
                (Some(shown), None) => super::review::shown_group(meeting, shown.id),
                _ => return stored,
            }
        }
    };
    let (from, to) = (src.start, src.end);
    if !from.is_finite() || !to.is_finite() {
        return stored;
    }
    let within =
        |(a, b): (f64, f64)| (a.is_finite() && b.is_finite()).then(|| (a.max(from), b.min(to)));
    let attribution = super::effective_attribution(meeting);
    let turn = longest(
        meeting
            .segments
            .iter()
            .zip(&attribution)
            .filter(|(s, a)| {
                s.speaker.is_some_and(|id| members.contains(&id))
                    && a.line_person().is_none_or(|p| p == person)
            })
            .filter_map(|(s, _)| within((s.start, s.end))),
    )
    .or_else(|| {
        let evidence = super::UserSpeakerEvidence::of(meeting);
        longest(members.iter().flat_map(|&id| {
            let evidence = &evidence;
            meeting
                .speaker(id)
                .and_then(|s| s.centroid.as_ref())
                .into_iter()
                .flat_map(move |centroid| {
                    centroid
                        .ranges
                        .iter()
                        .filter_map(move |&[a, b]| within((f64::from(a), f64::from(b))))
                        .filter(move |&(a, b)| evidence.allows_sample(id, person, a, b))
                })
        }))
    });
    match (turn, stored) {
        (Some((start_s, end_s)), Some(clip)) => Some(Clip {
            start_s,
            end_s,
            ..clip
        }),
        (_, stored) => stored,
    }
}

/// The longest valid range (ties: the earlier one).
fn longest(ranges: impl Iterator<Item = (f64, f64)>) -> Option<(f64, f64)> {
    ranges
        .filter(|&(start, end)| start.is_finite() && end.is_finite() && start >= 0.0 && end > start)
        .min_by(|&(a, b), &(c, d)| (d - c).total_cmp(&(b - a)).then_with(|| a.total_cmp(&c)))
}
