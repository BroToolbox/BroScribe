//! On-disk, resumable job queue with leases under `<library>/.queue/`
//! (design §3.1).
//!
//! Each job is a folder `<library>/.queue/<job-id>/` holding `job.json` plus
//! any files the job wants to keep between runs (for example `hints.json`).
//! The job ID is derived from `(kind, key)`, so enqueueing the same work twice
//! returns the existing job, or explicitly restarts it when it failed.
//!
//! A process claims a job by writing a lease (process ID, random token, time)
//! under the queue lock (`<library>/.queue/.lock`). The claim's
//! [`LeaseHandle`] keeps the record exactly as that claim wrote it
//! ([`LeaseHandle::claimed_job`]): the run processes that input, never one
//! read before the claim. While the handle lives, a heartbeat thread renews
//! the lease every interval (5 s by default). A lease that has not been
//! renewed for three intervals, or whose process is gone, can be reclaimed.
//! Only the lease holder commits results: [`LeaseHandle::commit`] re-reads
//! `job.json` and refuses with `lease_lost` if the token changed.
//!
//! Leases are stamped with the wall clock, which every process on the
//! machine shares. After a sleep, or when the clock jumps forward, a live
//! holder's lease may look stale until its next heartbeat and be taken over;
//! when the clock jumps back, a stamp lies in the future, and one more than
//! [`Queue::stale_after`] ahead counts as stale too (a live holder renews it
//! within one interval; a crashed one, maybe with its PID reused, never
//! would). Either way the token fence keeps the earlier holder from
//! committing: a takeover costs repeated work, never a double commit.
//!
//! Attempts count failures and takeovers of a crashed holder's lease, not
//! plain claims; see [`MAX_ATTEMPTS`]. A holder stopped on purpose (the
//! daemon shutting its own worker down) is no crash:
//! [`Queue::release_stopped_holder`] hands its job back without an attempt.
//!
//! A job whose `job.json` cannot be read is left out of listings and
//! scheduling ([`Queue::snapshot`] reports it), so it never blocks the other
//! jobs or the library writes that check them; it is neither claimed nor
//! removed by accident, and [`Queue::quarantine_invalid`] moves it aside.
//! [`Queue::prune`] removes finished jobs on explicit request only, never a
//! held job, an unreadable record or the user's only copy of a file.
//!
//! Locks: fresh claims, heartbeats and releases take only the queue lock.
//! Reclaims also take the library lock, excluding commits throughout their
//! writes. Commits, failures and the [`WriteTx`]-taking methods hold the
//! library lock and take the queue lock briefly inside it. The order is
//! always library → queue, never the reverse.
//!
//! Notes for callers:
//! - Manifest-import job folders (with their `hints.json`) must not be removed
//!   before the batch's resolve phase has finished; [`Queue::remove_finished`]
//!   only removes `done` jobs.
//! - Meeting dedupe is decided by the library files (`recording.sha256`,
//!   `source_id` in `meeting.json`), not only by queue keys: the queue may have
//!   been cleaned or deleted while the meetings remain.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, TimeDelta};
use serde::{Deserialize, Serialize};

use crate::ledger::{RecordingReferences, ReferenceProtection};
use crate::library::{Library, WriteTx};
use crate::lock::{LockGuard, QueueLock};
use crate::process::ProcessProbe;
use crate::schema::{now, sha256_hex};
use crate::{Error, MeetingId, Result, fsutil, paths};

/// File holding a job's record inside its folder.
pub const JOB_JSON: &str = "job.json";
/// Failures plus crashed runs (counted when their lease is taken over) a job
/// may use before it is left failed for explicit retry: a job runs at most
/// this many times. Plain claims do not count: manifest batches claim each
/// job once per phase.
pub const MAX_ATTEMPTS: u32 = 3;

/// Default first retry delay of a failed job, doubled per attempt spent.
pub const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_secs(10);
/// Longest retry delay of a failed job.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(3600);

/// Default delay before a job that spent `attempts` runs again: none for a
/// fresh job, then [`DEFAULT_RETRY_BACKOFF`] doubled per further attempt, at
/// most [`MAX_RETRY_DELAY`].
pub fn default_retry_delay(attempts: u32) -> Duration {
    if attempts == 0 {
        return Duration::ZERO;
    }
    let factor = 1u32 << attempts.saturating_sub(1).min(16);
    DEFAULT_RETRY_BACKOFF
        .saturating_mul(factor)
        .min(MAX_RETRY_DELAY)
}

/// How long a move whose files could not be checked waits before an
/// automatic run takes it again ([`LeaseHandle::defer_move_recovery`]): the
/// blocked check spends no attempt, so without a deadline a scheduler would
/// relaunch it at once. An explicit recovery
/// ([`Queue::claim_move_recovery`]) does not wait.
pub const MOVE_RECOVERY_RETRY: Duration = Duration::from_secs(15 * 60);

/// Queue kind of LLM enrichment jobs; the key is the meeting ID.
pub const ENRICH_KIND: &str = "enrich";
/// Queue kind of meeting-template jobs; the key is
/// [`template_job_key`]`(meeting, template)`.
pub const TEMPLATE_KIND: &str = "template";
/// Queue kind of read-only transcript translation jobs; the key is
/// [`translate_job_key`]`(meeting, lang)` with `lang` a normalized BCP-47 tag.
pub const TRANSLATE_KIND: &str = "translate";
/// Queue kind of the confirmation-samples job (the pipeline's worker runs
/// it): it publishes a person's voiceprints and index row, never
/// `meeting.json`.
pub const CONFIRM_KIND: &str = "confirm-samples";
/// Queue kind of the playback-cache job: the 16 kHz WAV cache a meeting's
/// recording plays from.
pub const PLAYBACK_KIND: &str = "playback-cache";
/// Queue kind of the search-vector refresh of one meeting.
pub const VECTORS_KIND: &str = "refresh-vectors";
/// Queue kind of a single-file import, keyed by the recording hash.
pub const IMPORT_KIND: &str = "import";
/// A separate kind keeps older workers from resuming a speech-only import
/// as a meeting. Both kinds use the same recording hash as their key.
pub const IMPORT_OTHER_AUDIO_KIND: &str = "import-other-audio";
pub const IMPORT_KINDS: [&str; 2] = [IMPORT_KIND, IMPORT_OTHER_AUDIO_KIND];

pub fn is_import_kind(kind: &str) -> bool {
    IMPORT_KINDS.contains(&kind)
}

/// Queue kind of one manifest meeting, keyed by its stable source ID.
pub const MANIFEST_KIND: &str = "manifest-meeting";
/// Queue kind of audio reprocessing, keyed by the meeting ID.
pub const REPROCESS_KIND: &str = "reprocess";
/// Finalize a stopped recording's whole journal, then remove the journal
/// only after the encoded audio is verified. Key: the session ID.
pub const RECORD_FINAL_KIND: &str = "record-final";
/// Process a recording through a durable chunk cutoff without deleting
/// journal data. Key: the session ID and both tracks' cutoff sequences.
pub const RECORD_PROVISIONAL_KIND: &str = "record-provisional";

/// File journaling an import `move` inside the job's folder (the pipeline's
/// import writes it); while it exists the folder may hold the user's only
/// copy of the original.
pub const MOVE_JOURNAL: &str = "move.json";
/// The journal of a move that could not be undone because another file took
/// the original path; kept beside the staged audio, never retried.
pub const MOVE_CONFLICT: &str = "move-conflict.json";

/// Error of a job [`Queue::revoke`] cancelled because the meeting or
/// recording it worked on was deleted or discarded.
pub const REVOKED: &str = "cancelled: its meeting or recording was deleted or discarded";
/// Terminal error recorded when the user cancels a generation.
pub const GENERATION_CANCELLED: &str = "generation cancelled by the user";

fn generation_run(kind: &str) -> Option<String> {
    matches!(kind, ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND)
        .then(|| format!("{:032x}", rand::random::<u128>()))
}

/// Whether the waiting generation `job` could only be refused where the
/// automatic `input` can run: it was queued for an earlier transcript, or
/// automatically under an approval withdrawn since. A request that can still
/// run is the user's, with its provider and instructions.
fn outdated_generation(job: &Job, input: &serde_json::Value) -> bool {
    use crate::publication::TranscriptRevision;
    let approval = |input: &serde_json::Value| input["provider_confirmation"].clone();
    matches!(job.kind.as_str(), ENRICH_KIND | TEMPLATE_KIND)
        && job.state == JobState::Queued
        && !job.is_interactive()
        && input["auto"] == true
        && TranscriptRevision::deserialize(&input["publication_revision"]).is_ok_and(|revision| {
            !revision.is_read_by(&job.input)
                || job.input["auto"] == true && approval(&job.input) != approval(input)
        })
}

/// Lease token a revoked job keeps: matches no holder.
pub(crate) const REVOKED_TOKEN: &str = "revoked";

/// The key of the template job of `(meeting, template_id)`: one
/// reservation per meeting and template.
pub fn template_job_key(meeting: &MeetingId, template_id: &str) -> String {
    format!("{meeting}/{template_id}")
}

/// The key of the translation job of `(meeting, lang)`: one reservation per
/// meeting and normalized BCP-47 target language
/// ([`crate::translation::normalize_lang`]).
pub fn translate_job_key(meeting: &MeetingId, lang: &str) -> String {
    format!("{meeting}/{lang}")
}

/// What a job does, for people: "Generating summary", "Running <template
/// name>", "Refreshing search"… An unknown kind shows as itself.
pub fn kind_label(kind: &str, input: &serde_json::Value) -> String {
    let text = |k: &str| {
        input
            .get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    match kind {
        ENRICH_KIND => "Generating summary".to_owned(),
        TEMPLATE_KIND => format!(
            "Running {}",
            text("template_name")
                .or_else(|| text("template_id"))
                .unwrap_or("template")
        ),
        TRANSLATE_KIND => format!(
            "Translating to {}",
            text("lang").unwrap_or("another language")
        ),
        kind if is_import_kind(kind) => "Importing and transcribing a recording".to_owned(),
        MANIFEST_KIND => "Importing meetings".to_owned(),
        REPROCESS_KIND => "Transcribing again".to_owned(),
        RECORD_FINAL_KIND => "Transcribing a recording".to_owned(),
        RECORD_PROVISIONAL_KIND => "Making a draft transcript".to_owned(),
        CONFIRM_KIND => "Learning a voice".to_owned(),
        crate::learning::REIDENTIFY_KIND => "Checking other speakers".to_owned(),
        PLAYBACK_KIND => "Preparing playback".to_owned(),
        VECTORS_KIND => "Refreshing search".to_owned(),
        _ => "Background job".to_owned(),
    }
}

/// Error recorded on an interactive job whose holder went away.
const INTERRUPTED: &str = "interrupted";

const JOB_ID_PREFIX: &str = "j-";
const JOB_ID_HEX: usize = 16;

/// A job ID: `j-` followed by 16 lowercase hex digits of
/// SHA-256(`kind` NUL `key`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct JobId(String);

impl JobId {
    /// The ID of the job for `(kind, key)`.
    pub fn for_key(kind: &str, key: &str) -> Self {
        let digest = sha256_hex(format!("{kind}\0{key}").as_bytes());
        Self(format!("{JOB_ID_PREFIX}{}", &digest[..JOB_ID_HEX]))
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.strip_prefix(JOB_ID_PREFIX) {
            Some(hex)
                if hex.len() == JOB_ID_HEX
                    && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                Ok(Self(s.to_owned()))
            }
            _ => Err(Error::InvalidInput(format!(
                "not a job ID (expected j- and 16 hex digits): {s:?}"
            ))),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for JobId {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl TryFrom<String> for JobId {
    type Error = Error;
    fn try_from(s: String) -> Result<Self> {
        Self::parse(&s)
    }
}

impl From<JobId> for String {
    fn from(id: JobId) -> String {
        id.0
    }
}

/// Progress of a job. Leases are separate: a job keeps its state while a
/// process holds it, except that claiming a `queued` or `failed` job makes it
/// `running`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Queued,
    Running,
    Analyzed,
    Done,
    Failed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Analyzed => "analyzed",
            JobState::Done => "done",
            JobState::Failed => "failed",
        }
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who holds a job and when they last renewed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub pid: u32,
    /// Random per claim; a holder whose token no longer matches has lost the job.
    pub token: String,
    pub renewed_at: DateTime<FixedOffset>,
}

impl Lease {
    /// Whether the lease was renewed within `stale_after` of `at`, on
    /// either side: a renewal stamped more than `stale_after` after `at` is
    /// stale too (the clock went back since; a live holder renews with the
    /// new clock within one interval, a crashed one never will). The one
    /// freshness rule of every lease reader; `stale_after` is
    /// [`Queue::stale_after`].
    pub fn is_fresh(&self, at: DateTime<FixedOffset>, stale_after: TimeDelta) -> bool {
        let age = at.signed_duration_since(self.renewed_at);
        age <= stale_after && age >= -stale_after
    }

    /// Whether its holder still holds it at `at`: fresh ([`Self::is_fresh`])
    /// and its process alive. A lease not held may be taken over.
    pub fn is_held(
        &self,
        at: DateTime<FixedOffset>,
        stale_after: TimeDelta,
        probe: &dyn ProcessProbe,
    ) -> bool {
        self.is_fresh(at, stale_after) && probe.is_alive(self.pid)
    }
}

/// What [`LeaseHandle::update_in`] does to the job's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// The job is complete (`done`).
    Done,
    /// Complete and release in the same write. The holder must have
    /// finished all access to the job folder.
    DoneAndRelease,
    /// Record a failure under the same writer lock that checked the job input.
    Fail { error: String, terminal: bool },
    /// More work remains: `queued` again at the end of the queue, not to be
    /// claimed before `not_before` when set.
    Requeue {
        not_before: Option<DateTime<FixedOffset>>,
    },
}

/// `job.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    pub kind: String,
    /// Dedupe key within `kind`, e.g. a SHA-256 or a manifest `source_id`.
    pub key: String,
    pub input: serde_json::Value,
    /// Profile that scheduled or adopted this work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<String>,
    pub state: JobState,
    #[serde(default)]
    pub lease: Option<Lease>,
    /// Latest measured fraction for this lease. It is useful only while held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    /// Failures plus crash takeovers so far (see [`MAX_ATTEMPTS`]); plain
    /// claims do not count.
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub error: Option<String>,
    pub created_at: DateTime<FixedOffset>,
    /// First claim of this request. Older records fall back to creation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<FixedOffset>>,
    pub updated_at: DateTime<FixedOffset>,
    /// Changes on each new generation, even when its reservation ID is reused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_run: Option<String>,
    /// A file in the job folder that is the user's only copy of something
    /// (the audio of a `move` that could not be put back). While it exists
    /// the job is never claimed, re-enqueued or removed. Stored relative to
    /// the job folder (so moving the library keeps it), absolute in memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeps: Option<PathBuf>,
    /// Not to be claimed before this time: a job that only waits for busy
    /// meetings to become free ([`LeaseHandle::update_in`] with
    /// [`Next::Requeue`]). Any new request clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<DateTime<FixedOffset>>,
    /// Written when this version creates or restarts a job; jobs created by
    /// older versions lack it and keep any staged audio frozen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owned_staging: bool,
    /// Direct child files created in this job folder by this version, with
    /// their content marks. Cleanup removes only listed, matching children.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owned_files: BTreeMap<String, crate::ledger::Mark>,
    /// Full-content marks of metadata files (`hints.json`, `meeting-id`)
    /// prepared in `job.json` before publishing the file and removed once
    /// promoted into [`Self::owned_files`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_metadata: BTreeMap<String, crate::ledger::Mark>,
    /// The identity of each stage file this version created exclusively,
    /// recorded right after creating it: a later attempt can prove a copy
    /// killed before it was marked is this version's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stage_ids: BTreeMap<String, crate::cleanup::FileIdentity>,
    /// Prior identity and content mark of the encoder output file published
    /// inside a reserved private output folder (`.broscribe-out-audio.<tok>.<ext>`),
    /// recorded at output publication time before `adopt()` runs. A later retry
    /// removes that child file ONLY when BOTH the private folder's identity AND
    /// this prior file identity and content mark match.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub private_outputs: BTreeMap<String, PrivateStageOutput>,
    /// Lease token of the attempt that last started a Move in this job
    /// folder ([`LeaseHandle::begin_move`]); its journal carries the same
    /// stamp, so recovery acts only on the job's own Move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_attempt: Option<String>,
    /// Files omitted or kept by the recording pass that saved the meeting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recording_recovery: Vec<crate::cleanup::LeftItem>,
    /// Positive proof that the saved recording pass verified full integrity
    /// and byte coverage of every non-empty source chunk (never set on partial
    /// rescue or unmarked/altered chunks). Checked before releasing prior
    /// intact stages on crash recovery (`existing == Done`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recording_source_verified: bool,
    /// Local confirmation token of the most recently saved partial rescue for
    /// this recording session (kept strictly in the local queue record, never
    /// written into exported documents or `meeting.md`). Cleared once full
    /// recovery saves the complete recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_rescue_saved_token: Option<String>,
    /// Failure attempt dismissed from Activity (matches [`Self::failure_attempt`]).
    /// Cleared whenever the job is restarted or claimed again, so a later failure
    /// on the same job ID surfaces again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_attempt: Option<String>,
}

impl Job {
    pub(crate) fn uses_transcript_only(&self) -> bool {
        matches!(
            self.kind.as_str(),
            TEMPLATE_KIND | TRANSLATE_KIND | VECTORS_KIND
        )
    }

    /// Whether this exact generation wrote its result to the canonical meeting.
    pub fn generation_published(&self, meeting: &crate::schema::Meeting) -> bool {
        self.generation_run
            .as_ref()
            .is_some_and(|run| meeting.published_generation_runs.get(self.id.as_str()) == Some(run))
    }

    /// Reject a replaced generation even when its queue ID was reused.
    pub fn require_generation_run(&self, expected: &str) -> Result<()> {
        if self.generation_run.as_deref() == Some(expected) {
            Ok(())
        } else {
            Err(Error::Service {
                code: "generation_changed",
                message: "This generation has changed. Reload and try again.".into(),
            })
        }
    }

    /// The journal named by a record job whose key and input agree.
    pub fn recording_journal(&self, session: &str) -> Option<&Path> {
        recording_journal(&self.kind, &self.key, &self.input, session)
    }

    pub fn matches_recording_journal(&self, session: &str, dir: &Path) -> bool {
        self.recording_journal(session)
            .is_some_and(|path| fsutil::stable_path(path) == fsutil::stable_path(dir))
    }

    /// Identifies a stored failure across lease renewals and release. New
    /// requests reset the start time and generation runs get a fresh token.
    pub fn failure_attempt(&self) -> Option<String> {
        (self.state == JobState::Failed).then(|| {
            format!(
                "queue:{}:{}:{}",
                self.generation_run.as_deref().unwrap_or_default(),
                self.started_at.unwrap_or(self.created_at).to_rfc3339(),
                self.attempts,
            )
        })
    }

    /// Whether this job's current failure attempt has been durably dismissed
    /// from Activity.
    pub fn failure_dismissed(&self) -> bool {
        self.failure_attempt()
            .is_some_and(|attempt| self.dismissed_attempt.as_deref() == Some(attempt.as_str()))
    }

    /// The failure this run left, if the stored request still matches the
    /// one the worker picked and has a new failure to report.
    pub fn failure_attempt_after(&self, picked: &Self) -> Option<String> {
        if self.generation_run != picked.generation_run {
            return None;
        }
        let failure = self.failure_attempt()?;
        (picked.failure_attempt().as_ref() != Some(&failure)).then_some(failure)
    }

    /// The saved meeting a job explicitly targets, when it has one.
    pub fn meeting_id(&self) -> Option<MeetingId> {
        MeetingId::parse(self.input.get("meeting_id")?.as_str()?).ok()
    }

    /// Whether the job still keeps its file ([`Self::keeps`]).
    pub fn keeps_file(&self) -> bool {
        // A kept file that cannot be looked at may still be the only copy.
        self.keeps
            .as_deref()
            .is_some_and(crate::cleanup::present_or_unknown)
    }

    /// A job a user is waiting on in a terminal (`"interactive": true` in its
    /// input, e.g. a synchronous `enrich`): a crashed or interrupted run is
    /// marked `failed` ("interrupted") and never run again by a worker; only
    /// an explicit new request restarts it.
    pub fn is_interactive(&self) -> bool {
        self.input
            .get("interactive")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    }

    /// Only the original foreground process has this import's prepared
    /// transcript. A worker can settle its Move journal, never redo the ASR.
    pub fn is_prepared_import(&self) -> bool {
        is_import_kind(&self.kind) && self.is_interactive() && self.input["prepared"] == true
    }

    fn can_recover_move(&self) -> bool {
        is_import_kind(&self.kind)
            && self.error.as_deref() != Some(REVOKED)
            && self.state != JobState::Done
            && !self.keeps_file()
    }

    /// Whether [`Queue::claim`] may take the job once its lease is free: not
    /// `done`, not keeping the user's file, not `failed` for good (its
    /// attempts used up, or an interactive run) and not waiting for its
    /// `not_before` time. Schedulers use this so they never pick a job the
    /// claim would refuse.
    pub fn is_claimable(&self) -> bool {
        self.is_claimable_at(now())
    }

    fn is_claimable_at(&self, at: DateTime<FixedOffset>) -> bool {
        !self.not_before.is_some_and(|t| at < t) && self.claimable_state()
    }

    /// [`Self::is_claimable`] whatever the time: not `done`, not failed for
    /// good and not keeping the user's file.
    pub fn claimable_state(&self) -> bool {
        match self.state {
            JobState::Done => false,
            JobState::Failed if self.attempts >= MAX_ATTEMPTS || self.is_interactive() => false,
            _ => !self.keeps_file(),
        }
    }

    /// When a scheduler applying `retry_delay` (by attempts spent) may take
    /// the job, seen at `at`: its `not_before`, and, once an attempt was
    /// spent, `retry_delay(attempts)` after its last update. A future stamp
    /// after a clock rollback skips the retry delay so each scan doesn't
    /// push the deadline back again. `None` when no
    /// claim will ever take it ([`Self::claimable_state`]) or the time lies
    /// past the calendar's range.
    fn due_at(
        &self,
        at: DateTime<FixedOffset>,
        retry_delay: &dyn Fn(u32) -> Duration,
    ) -> Option<DateTime<FixedOffset>> {
        if !self.claimable_state() {
            return None;
        }
        let retry = if self.attempts == 0 || self.updated_at > at {
            at
        } else {
            let delay = TimeDelta::from_std(retry_delay(self.attempts)).ok()?;
            self.updated_at.checked_add_signed(delay)?
        };
        Some(self.not_before.map_or(retry, |t| t.max(retry)))
    }

    /// `queued`, or `running`/`analyzed` under a fresh lease ([`Lease::is_fresh`]:
    /// a crashed holder's job is not active).
    fn is_active(&self, at: DateTime<FixedOffset>, stale_after: TimeDelta) -> bool {
        match self.state {
            JobState::Queued => true,
            JobState::Running | JobState::Analyzed => self
                .lease
                .as_ref()
                .is_some_and(|l| l.is_fresh(at, stale_after)),
            JobState::Done | JobState::Failed => false,
        }
    }
}

/// A job folder whose `job.json` could not be read or does not hold that
/// job: left out of listings and scheduling ([`Queue::snapshot`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InvalidJob {
    pub id: JobId,
    /// Its `job.json`.
    pub path: PathBuf,
    pub error: String,
}

/// Snapshot of currently active, edit-blocking jobs (`kind != TRANSLATE_KIND`)
/// captured once under the queue lock so multi-meeting checks avoid re-locking
/// and re-listing `.queue/` for every meeting.
#[derive(Clone, Debug, Default)]
pub struct ActiveJobSnapshot {
    jobs: Vec<Job>,
    checked: OnceLock<()>,
    index: OnceLock<ActiveJobIndex>,
}

/// Positions in the original scheduler order, including every job for a
/// repeated ID. The ignored kinds can change between checks.
#[derive(Clone, Debug, Default)]
struct ActiveJobIndex {
    by_meeting: HashMap<MeetingId, Vec<usize>>,
    other: Vec<usize>,
}

impl ActiveJobIndex {
    fn new(jobs: &[Job]) -> Self {
        let mut index = Self::default();
        for (i, job) in jobs.iter().enumerate() {
            if let Some(id) = crate::cleanup::sole_job_meeting(job) {
                index.by_meeting.entry(id).or_default().push(i);
            } else {
                index.other.push(i);
            }
        }
        index
    }
}

#[cfg(test)]
thread_local! {
    /// Test hook: runs after each reading of the active jobs on this thread.
    pub(crate) static AFTER_ACTIVE_JOBS: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

impl ActiveJobSnapshot {
    fn first_blocker(&self, meeting: &crate::schema::Meeting, ignored: &[&str]) -> Option<&Job> {
        let blocks =
            |job: &Job| !ignored.contains(&job.kind.as_str()) && job_refers_to(job, meeting);
        // Keep one-off edits on the original scan. Only a second check
        // on this same snapshot pays to build the index.
        if self.jobs.len() < 2 || self.checked.set(()).is_ok() {
            return self.jobs.iter().find(|job| blocks(job));
        }
        let index = self.index.get_or_init(|| ActiveJobIndex::new(&self.jobs));
        let blocks_at = |&i: &usize| blocks(&self.jobs[i]);
        let direct = index
            .by_meeting
            .get(&meeting.id)
            .and_then(|positions| positions.iter().copied().find(blocks_at));
        // Only a job earlier than the first ID match can take precedence.
        index
            .other
            .iter()
            .copied()
            .take_while(|&i| direct.is_none_or(|first| i < first))
            .find(blocks_at)
            .or(direct)
            .map(|i| &self.jobs[i])
    }

    /// Returns `Error::LibraryBusy` when any active job in this snapshot
    /// (excluding `ignored` kinds) refers to `meeting`.
    pub fn check_meeting_idle_except(
        &self,
        meeting: &crate::schema::Meeting,
        ignored: &[&str],
    ) -> Result<()> {
        match self.first_blocker(meeting, ignored) {
            Some(job) => Err(Error::LibraryBusy(format!(
                "{} (a {} job is working on this meeting; try again when it ends, or run \
                 `broscribe queue work` if no agent is running)",
                meeting.id, job.kind
            ))),
            None => Ok(()),
        }
    }
}

/// Every job record read in one pass of the queue folder, at one time:
/// listings, scheduling order and diagnostics computed from it agree.
#[derive(Clone, Debug)]
pub struct QueueSnapshot {
    /// Readable jobs in scheduler order: `(created_at, id)`.
    pub jobs: Vec<Job>,
    /// Job folders whose record could not be read, by ID.
    pub invalid: Vec<InvalidJob>,
    at: DateTime<FixedOffset>,
    stale_after: TimeDelta,
}

impl QueueSnapshot {
    /// When the records were read.
    pub fn at(&self) -> DateTime<FixedOffset> {
        self.at
    }

    /// Returns a copy of this snapshot evaluated at `at`.
    pub fn with_at(mut self, at: DateTime<FixedOffset>) -> Self {
        self.at = at;
        self
    }

    /// Whether a scheduler would still take `job`: claimable
    /// ([`Job::is_claimable`]) and not held by a fresh lease.
    pub fn is_waiting(&self, job: &Job) -> bool {
        !job.is_prepared_import()
            && job.is_claimable_at(self.at)
            && !job
                .lease
                .as_ref()
                .is_some_and(|l| l.is_fresh(self.at, self.stale_after))
    }

    /// How many waiting jobs ([`Self::is_waiting`]) of every kind run before
    /// job `id` in scheduler order; 0 when it is gone, held or not waiting.
    pub fn jobs_ahead(&self, id: &JobId) -> usize {
        let mut ahead = 0;
        for job in &self.jobs {
            if job.id == *id {
                return if self.is_waiting(job) { ahead } else { 0 };
            }
            if self.is_waiting(job) {
                ahead += 1;
            }
        }
        0
    }

    /// [`Self::jobs_ahead`] of every waiting job, in one pass.
    pub fn ranks(&self) -> HashMap<JobId, usize> {
        let mut out = HashMap::new();
        for job in self.jobs.iter().filter(|j| self.is_waiting(j)) {
            let rank = out.len();
            out.insert(job.id.clone(), rank);
        }
        out
    }

    /// What a scheduler that polls the queue (the app's fallback worker,
    /// without the daemon) has to do, from this one snapshot: the jobs a
    /// worker may take now, when the next waiting one becomes due, and the
    /// exhausted ones to mark failed ([`Queue::fail_exhausted`]). A job is
    /// taken now when a claim would accept it ([`Job::is_claimable`]: a
    /// `failed` job with attempts left included, a job failed for good or
    /// an interrupted interactive run never), no live process holds its
    /// lease ([`crate::cleanup::Holder::live`]), its `not_before` has come and, once an
    /// attempt was spent, `retry_delay(attempts)` has passed since its last
    /// update. The others give [`PendingWork::wake_at`].
    pub fn pending_work(
        &self,
        probe: &dyn ProcessProbe,
        retry_delay: &dyn Fn(u32) -> Duration,
    ) -> PendingWork {
        let mut out = PendingWork::default();
        for job in &self.jobs {
            let holder =
                crate::cleanup::Holder::of(job.lease.as_ref(), self.at, self.stale_after, probe);
            if exhausted(job, holder) {
                out.exhausted.push(job.id.clone());
                continue;
            }
            if holder.live() {
                if !holder.running()
                    && let Some(recheck) = self.at.checked_add_signed(TimeDelta::seconds(5))
                {
                    out.wake_at = Some(out.wake_at.map_or(recheck, |w| w.min(recheck)));
                }
                continue;
            }
            if job.is_prepared_import() {
                continue;
            }
            match job.due_at(self.at, retry_delay) {
                Some(due) if due <= self.at => out.runnable.push(job.id.clone()),
                Some(due) => {
                    out.wake_at = Some(out.wake_at.map_or(due, |w| w.min(due)));
                    out.next_due_at = Some(out.next_due_at.map_or(due, |d| d.min(due)));
                }
                None => {}
            }
        }
        out
    }
}

/// What [`QueueSnapshot::pending_work`] found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PendingWork {
    /// Jobs a worker may take now, in scheduler order.
    pub runnable: Vec<JobId>,
    /// When the earliest job waiting for its `not_before` or its retry
    /// delay becomes due (or a live lease needs a recheck); `None` when none waits.
    pub wake_at: Option<DateTime<FixedOffset>>,
    /// Earliest future `not_before` or retry-delay deadline among jobs without
    /// a live lease holder (excludes live-holder lease rechecks); `None` when
    /// no non-held job is waiting on a future deadline.
    pub next_due_at: Option<DateTime<FixedOffset>>,
    /// `running` or `analyzed` jobs whose crashed holder used their last
    /// attempt, or interactive ones whose holder went away
    /// ([`Queue::fail_exhausted`]); no claim runs them again.
    pub exhausted: Vec<JobId>,
}

/// What [`Queue::release_stopped_holder`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedRelease {
    /// The stopped holder's lease was cleared without counting an attempt:
    /// a `running` job is `queued` again in its place (its `created_at`,
    /// `not_before` and attempts unchanged); any other state is kept.
    Released,
    /// An interactive run ([`Job::is_interactive`]) was stopped: `failed`
    /// ("interrupted") for good, as when its holder crashes; only an
    /// explicit new request restarts it.
    Interrupted,
    /// Nothing changed: the job is gone, holds no lease, or its lease is
    /// another holder's (another PID or token) or was revoked.
    NotHeld,
    /// Nothing changed: no token was given and a process with the
    /// holder's PID is alive (it was not stopped, or its PID was reused);
    /// the lease goes stale and is taken over as a crash.
    HolderAlive,
}

/// Result of [`Queue::dismiss_failed`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DismissFailedOutcome {
    pub job_id: JobId,
    pub attempt: String,
    pub dismissed: bool,
    pub changed: bool,
}

/// What [`Queue::prune`] removes; everything else stays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruneCriteria {
    /// Remove `done` jobs.
    pub done: bool,
    /// Remove jobs failed for good: no attempts left, an interrupted
    /// interactive run, or revoked. A `failed` job with attempts left stays
    /// (a worker retries it) and is reported [`PruneKeep::Retryable`].
    pub failed: bool,
    /// Only jobs last updated at least this long ago.
    pub min_age: Duration,
    /// Only jobs of these kinds; empty: every kind. Unreadable records have
    /// no known kind and follow [`Self::quarantine_invalid`] only.
    pub kinds: Vec<String>,
    /// Move the folders of unreadable records whole into
    /// [`Queue::QUARANTINE_DIR`] ([`Queue::quarantine_invalid`]); they are
    /// never deleted.
    pub quarantine_invalid: bool,
    /// At most this many folders removed or quarantined in one run; the
    /// rest is counted in [`PruneReport::remaining`] for a later run.
    pub limit: usize,
}

impl PruneCriteria {
    /// [`Self::limit`] of [`Self::default`].
    pub const DEFAULT_LIMIT: usize = 500;
}

impl Default for PruneCriteria {
    /// `done` jobs only, of every kind and age, up to
    /// [`Self::DEFAULT_LIMIT`]; unreadable records stay where they are.
    fn default() -> Self {
        Self {
            done: true,
            failed: false,
            min_age: Duration::ZERO,
            kinds: Vec::new(),
            quarantine_invalid: false,
            limit: Self::DEFAULT_LIMIT,
        }
    }
}

/// Why [`Queue::prune`] kept a job folder it looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneKeep {
    /// The folder holds the user's only copy of a moved original (a kept
    /// file or a move journal): it stays whatever its state, until the
    /// user moves the file out of the library or the import settles it.
    OnlyCopy,
    /// A live holder has the lease: fresh, or its process still alive
    /// within [`Queue::REVOKED_HOLDER_GRACE`] of its last renewal.
    Held,
    /// Revoked, and its holder's process may still write into the folder
    /// ([`Queue::remove_revoked`] waits for it).
    RevokedHolder,
    /// Failed with attempts left: a worker retries it.
    Retryable,
    /// Failed for good, but its folder keeps files besides the record (a
    /// staged source, import hints, a recording's meeting ID): the import,
    /// deletion or discard that owns them removes them.
    HoldsFiles,
    /// A saved meeting still uses a file in the job folder.
    Shared,
    /// Created by an older version of BroScribe and holds files that stay frozen.
    LegacyAudio,
    /// Restore access to the unreadable meeting records before removing the folder.
    RestoreMeeting,
    /// Updated more recently than [`PruneCriteria::min_age`].
    TooRecent,
    /// The record cannot be read, so its owner and state are unknown;
    /// quarantine is not requested.
    Unreadable,
    /// A folder without a record that is not empty: unknown owner.
    NoRecord,
}

impl From<ReferenceProtection> for PruneKeep {
    fn from(protection: ReferenceProtection) -> Self {
        match protection {
            ReferenceProtection::Shared => Self::Shared,
            ReferenceProtection::RestoreMeeting => Self::RestoreMeeting,
        }
    }
}

/// One job folder [`Queue::prune`] removed (or would remove).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PrunedJob {
    pub id: JobId,
    pub kind: String,
    pub state: JobState,
}

/// One job folder [`Queue::prune`] kept, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeptJob {
    pub id: JobId,
    /// `None` for an unreadable record or a folder without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub reason: PruneKeep,
}

/// What [`Queue::prune`] did, or with `dry_run` would do: identifiers,
/// kinds, states and counts only (never inputs, errors or paths).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    pub dry_run: bool,
    /// Readable job records looked at.
    pub checked: usize,
    pub removed: Vec<PrunedJob>,
    /// Unreadable records moved whole into quarantine.
    pub quarantined: Vec<JobId>,
    /// Empty folders without a record (an interrupted enqueue) removed.
    pub empty_folders: usize,
    /// Folders the criteria select or that need attention, kept.
    pub kept: Vec<KeptJob>,
    /// Folders past [`PruneCriteria::limit`], left for a later run.
    pub remaining: usize,
}

/// What [`Queue::prune`] decided for one readable job.
enum PruneDecision {
    /// Not selected by the criteria and nothing to report.
    Skip,
    Keep(PruneKeep),
    Remove,
}

/// Prior identity and content mark of a real encoder output file published
/// inside a reserved private output folder, persisted before `encode()` returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateStageOutput {
    pub file_name: String,
    pub identity: crate::cleanup::FileIdentity,
    pub mark: crate::ledger::Mark,
}

/// Lightweight handle bound to one active lease attempt for recording the real
/// identity and content mark of an encoder output file right when it is
/// published inside its private folder.
#[derive(Clone)]
pub struct StageRecorder {
    queue: Queue,
    job_id: JobId,
    token: String,
}

impl StageRecorder {
    pub fn record_private_output(
        &self,
        lib: &Library,
        private_dir: &Path,
        out_path: &Path,
        identity: crate::cleanup::FileIdentity,
        mark: crate::ledger::Mark,
    ) -> Result<()> {
        if !mark.is_full_file() {
            return Err(Error::InvalidInput(format!(
                "private output proof must use a full-file mark for {}",
                out_path.display()
            )));
        }
        let dir_name = direct_child_name(&self.queue.job_dir(&self.job_id), private_dir)?;
        let file_name = direct_child_name(private_dir, out_path)?;
        lib.write(|_| {
            let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
            let mut job = self.queue.get(&self.job_id)?;
            if job.lease.as_ref().map(|l| l.token.as_str()) != Some(self.token.as_str()) {
                return Err(Error::LeaseLost(format!("job {}", self.job_id)));
            }
            if job.owned_files.get(&dir_name) != Some(&crate::ledger::Mark::UnfinishedStage)
                || !job.stage_ids.contains_key(&dir_name)
            {
                return Err(Error::InvalidInput(format!(
                    "no private output reservation for {}",
                    private_dir.display()
                )));
            }
            job.private_outputs.insert(
                dir_name,
                PrivateStageOutput {
                    file_name,
                    identity,
                    mark,
                },
            );
            self.queue.write_job(&job)
        })
    }
}

/// The queue folder of one library.
#[derive(Clone, Debug)]
pub struct Queue {
    root: PathBuf,
    dir: PathBuf,
    heartbeat: Duration,
    /// Freeze lease admission/renewal time in heartbeat tests, independently
    /// of host scheduling. Production has neither this field nor its lock.
    #[cfg(test)]
    lease_clock: Option<Arc<std::sync::Mutex<DateTime<FixedOffset>>>>,
}

/// A finished job folder kept during cleanup, with why it stayed in place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeptJobFolder {
    pub path: PathBuf,
    pub reason: String,
}

/// Result of removing finished job folders of one kind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FinishedCleanup {
    pub removed: usize,
    pub kept: Vec<KeptJobFolder>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim {
    Work,
    DueWork,
    RecoverMove,
    RecoverDueMove,
}

#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
thread_local! {
    /// Test hook: the heartbeat of the queues this thread opens.
    #[doc(hidden)]
    pub static TEST_HEARTBEAT: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Queue::DEFAULT_HEARTBEAT) };
}

impl Queue {
    /// Lease renewal interval used outside tests.
    pub const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(5);
    /// A lease is stale after this many missed renewals.
    pub const STALE_INTERVALS: u32 = 3;
    /// How long after its last renewal the holder of a revoked job, whose
    /// process still looks alive, is waited for before
    /// [`Self::remove_revoked`] removes the folder anyway: the PID may
    /// belong to another process by now, and a revoked holder can no longer
    /// commit.
    pub const REVOKED_HOLDER_GRACE: Duration = Duration::from_secs(600);
    /// Folder (inside the queue folder) holding the folders of jobs whose
    /// record could not be read ([`Self::quarantine_invalid`]).
    pub const QUARANTINE_DIR: &str = ".quarantine";

    /// Opens (and creates if needed) `<lib_root>/.queue/`.
    pub fn open(lib_root: impl AsRef<Path>) -> Result<Self> {
        let root = lib_root.as_ref().to_path_buf();
        let dir = root.join(paths::QUEUE_DIR);
        fsutil::create_dir_durable(&dir)?;
        Ok(Self {
            root,
            dir,
            heartbeat: Self::default_heartbeat(),
            #[cfg(test)]
            lease_clock: None,
        })
    }

    /// Removes `journal_dir` recovery entries and clears
    /// `partial_rescue_saved_token` on a recording finalization job once
    /// journal-only discard has removed that capture journal. Settle a
    /// failed upgrade of the adopted partial, preserving verification errors.
    /// Returns `true` when the job is absent or has no remaining
    /// `recording_recovery` items.
    pub(crate) fn clear_discarded_journal_recovery(
        &self,
        tx: &mut WriteTx<'_>,
        id: &JobId,
        journal_dir: &Path,
        partial: Option<&MeetingId>,
        probe: &dyn ProcessProbe,
    ) -> Result<bool> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = match self.get(id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(true),
            Err(e) => return Err(e),
        };
        let references_journal = job
            .input
            .get("journal_dir")
            .and_then(|v| v.as_str())
            .is_some_and(|p| Path::new(p) == journal_dir)
            || job
                .recording_recovery
                .iter()
                .any(|item| item.path == journal_dir || item.path.starts_with(journal_dir));
        if !references_journal {
            return Ok(job.recording_recovery.is_empty());
        }
        let before_len = job.recording_recovery.len();
        let before_token = job.partial_rescue_saved_token.is_some();
        let error = job.error.as_deref();
        let refused = crate::activity::is_partial_upgrade_refusal(error);
        let settle_upgrade = partial.is_some()
            && job.kind == RECORD_FINAL_KIND
            && job.state == JobState::Failed
            && !job.claimable_state()
            && tx
                .library()
                .matches_recording_job_journal(&job, &job.key, journal_dir)
            && (refused
                || (self.recorded_meeting_id(id)?.as_ref() == partial
                    && error.is_some_and(|e| !e.is_empty() && e != "recording_save_unverified")
                    && crate::activity::final_save_recovery(error).is_none()));
        job.recording_recovery
            .retain(|item| item.path != journal_dir && !item.path.starts_with(journal_dir));
        job.partial_rescue_saved_token = None;
        if settle_upgrade {
            // A worker can die after persisting its final failure but before release.
            if !self
                .holder_now(&job, probe)
                .clear_after_takeover(&mut job.lease)
            {
                return Err(Error::LibraryBusy(
                    "Wait for the recording job to finish.".into(),
                ));
            }
            job.state = JobState::Done;
            job.error = None;
            job.progress = Some(1.0);
        }
        if job.recording_recovery.len() != before_len || before_token || settle_upgrade {
            job.updated_at = now();
            if let Err(error) = self.write_job(&job) {
                // A known refusal can be reconciled from the saved meeting.
                // Keep the intent for all other unsettled upgrade failures.
                if settle_upgrade && !refused {
                    return Err(error);
                }
                tracing::warn!(
                    code = error.code(),
                    "could not clear discarded journal references"
                );
                return Ok(false);
            }
        }
        Ok(job.recording_recovery.is_empty())
    }

    /// The queue folder of `lib_root` when it exists, creating nothing:
    /// for reads that must not write (diagnostics, dry runs). `None`: no
    /// job was ever queued there.
    pub fn open_existing(lib_root: impl AsRef<Path>) -> Result<Option<Self>> {
        let root = lib_root.as_ref().to_path_buf();
        let dir = root.join(paths::QUEUE_DIR);
        match fs::metadata(&dir) {
            Ok(m) if m.is_dir() => Ok(Some(Self {
                root,
                dir,
                heartbeat: Self::default_heartbeat(),
                #[cfg(test)]
                lease_clock: None,
            })),
            Ok(_) => Err(Error::Schema(format!("{} is not a folder", dir.display()))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io_at(&dir, e)),
        }
    }

    fn default_heartbeat() -> Duration {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        return TEST_HEARTBEAT.get();
        #[cfg(not(any(test, all(debug_assertions, feature = "test-no-fsync"))))]
        Self::DEFAULT_HEARTBEAT
    }

    /// Sets the heartbeat interval: a test seam (tests use short ones).
    /// Leases go stale after [`Self::STALE_INTERVALS`] intervals.
    pub fn with_heartbeat(mut self, interval: Duration) -> Self {
        self.heartbeat = interval;
        self
    }

    #[inline]
    fn lease_now(&self) -> DateTime<FixedOffset> {
        #[cfg(test)]
        if let Some(clock) = &self.lease_clock {
            return *clock.lock().unwrap_or_else(|error| error.into_inner());
        }
        now()
    }

    /// How long a lease may go unrenewed before it can be reclaimed.
    pub fn stale_after(&self) -> Duration {
        self.heartbeat * Self::STALE_INTERVALS
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Folder of job `id`, where the job may keep extra files.
    pub fn job_dir(&self, id: &JobId) -> PathBuf {
        self.dir.join(id.as_str())
    }

    /// The library this queue belongs to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Adds a job for `(kind, key)`, restarting failed work with fresh input
    /// and attempts. A playback request means the caller needs a usable cache,
    /// so completed playback work can also be queued again. Repeating an
    /// explicit name likewise requests fresh samples after a completed job.
    /// An automatic summary or template takes the place of a waiting one that
    /// could only be refused ([`outdated_generation`]).
    pub fn enqueue(
        &self,
        tx: &mut WriteTx<'_>,
        kind: &str,
        key: &str,
        input: serde_json::Value,
    ) -> Result<JobId> {
        reject_generic_vectors(kind)?;
        if kind.is_empty() {
            return Err(Error::InvalidInput("job kind must not be empty".into()));
        }
        let id = JobId::for_key(kind, key);
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        match self.existing(&id, kind, key)? {
            Some(mut job) => {
                let rebuild = job.state == JobState::Done
                    && (kind == PLAYBACK_KIND
                        || (kind == CONFIRM_KIND
                            && input.get("live_promotion_at").is_none()
                            && (input.get("naming_revision").is_some()
                                || (input.get("lines").is_some()
                                    && input["preserve_existing_samples"] == false))))
                    || outdated_generation(&job, &input);
                if job.state != JobState::Done || rebuild {
                    require_job_profile(tx.library(), &job)?;
                }
                if job.state == JobState::Failed || rebuild {
                    job.profile = tx.library().job_profile().map(str::to_owned);
                    self.restart_job(&mut job, input)?;
                }
                Ok(id)
            }
            None => self.create_job(id, kind, key, input, tx.library()),
        }
    }

    /// Queue voice learning with the transcript that authorized its
    /// follow-ups. A claim must never supply a missing revision itself.
    pub fn enqueue_confirmation(
        &self,
        tx: &mut WriteTx<'_>,
        key: &str,
        input: serde_json::Value,
        revision: &crate::publication::TranscriptRevision,
    ) -> Result<JobId> {
        let request = Self::authorize_confirmation(tx, None, key, input, revision)?;
        self.enqueue(tx, CONFIRM_KIND, &request.key, request.input)
    }

    /// The request [`Self::enqueue_confirmation`] queues, for a caller that
    /// publishes it with `meeting` first; `None` is the saved meeting.
    pub(crate) fn authorize_confirmation(
        tx: &mut WriteTx<'_>,
        meeting: Option<&crate::schema::Meeting>,
        key: &str,
        mut input: serde_json::Value,
        revision: &crate::publication::TranscriptRevision,
    ) -> Result<ConfirmationRequest> {
        bind_confirmation_revision(&mut input, revision)?;
        // Only a new naming or line confirmation can renew a removal that
        // already existed when it was requested. A later removal wins, even
        // when the same audio was confirmed and removed several times.
        if input["preserve_existing_samples"] != true
            && input.get("live_promotion_at").is_none()
            && let Some(person) = input["person_id"].as_str()
        {
            let person = crate::PersonId::parse(person)?;
            // Never authorize renewal from a caller-supplied or unreadable stamp.
            if let Some(fields) = input.as_object_mut() {
                fields.remove("removal_stamps");
            }
            match tx.library().load_voiceprints(&person) {
                Ok(prints)
                    if prints.person_id == person && !prints.removed_confirmations.is_empty() =>
                {
                    input["removal_stamps"] = serde_json::json!(
                        prints
                            .removed_confirmations
                            .values()
                            .flat_map(|r| r.stamps(None))
                            .collect::<Vec<_>>()
                    );
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(
                    code = error.code(),
                    "could not check sample removals; confirmation cannot renew them"
                ),
            }
        }
        // Immediate speaker confirmations (including splits) must keep the
        // authorization from enqueue time even if reanalysis restores a centroid.
        if input.get("speaker_id").is_some()
            && input.get("forget_fence").is_none()
            && let Some(person) = input["person_id"].as_str()
        {
            let person = crate::PersonId::parse(person)?;
            input["forget_fence"] =
                crate::live_identity::forget_fence(tx.library(), person.as_str())?.into();
        }
        if let Some(approval) = &tx.learning_search_confirmation {
            input["search_confirmation"] = approval.clone().into();
        }
        // A repeated explicit name can authorize learning again after Forget
        // or a sample removal. Deduplicate only identical stamped requests.
        let explicit =
            input.get("live_promotion_at").is_none() && input["preserve_existing_samples"] != true;
        let key = if explicit && input.get("speaker_id").is_some() {
            let speaker =
                crate::SpeakerId::parse(input["speaker_id"].as_str().unwrap_or_default())?;
            let (grant, conflicts) = match meeting {
                Some(meeting) => naming_scope(meeting, speaker, None)?,
                None => naming_scope(&tx.load_meeting(revision.meeting())?, speaker, None)?,
            };
            input["naming_revision"] = grant.into();
            input["naming_conflicts"] = serde_json::json!(conflicts);
            let digest = sha256_hex(input.to_string().as_bytes());
            format!("{key}/explicit/{digest}")
        } else {
            key.to_owned()
        };
        // Redo of a speaker or line name must reuse the original removal
        // stamps. A removal made while undone takes precedence.
        let replayed =
            explicit && (input.get("speaker_id").is_some() || input.get("lines").is_some());
        let request = ConfirmationRequest {
            key,
            input,
            revision: revision.clone(),
            profile: tx.library().job_profile().map(str::to_owned),
        };
        if replayed && let Some(edit) = &mut tx.review_edit {
            edit.manual_confirmations.push(request.clone());
        }
        Ok(request)
    }

    /// Enqueues an explicit request for `(kind, key)` with `input`, under the
    /// queue lock: a `done` or `failed` job (or one whose holder crashed:
    /// lease not renewed within [`Self::stale_after`]) restarts with this
    /// input and zero attempts; a `queued` or live `running` one is
    /// `library_busy`; without one a job is created. Enrichment
    /// ([`ENRICH_KIND`], keyed by meeting), templates ([`TEMPLATE_KIND`],
    /// [`template_job_key`]) and translations ([`TRANSLATE_KIND`],
    /// [`translate_job_key`]) reserve their work this way, interactive and
    /// queued runs alike.
    pub fn restart_finished(
        &self,
        tx: &mut WriteTx<'_>,
        kind: &str,
        key: &str,
        input: serde_json::Value,
    ) -> Result<JobId> {
        self.restart_finished_after(tx, kind, key, input, |_| Ok(()))
    }

    /// Reserves reprocessing only after fencing the meeting's unfinished
    /// translations. Admission, cancellation and enqueue share the queue lock.
    pub fn reserve_reprocess(
        &self,
        tx: &mut WriteTx<'_>,
        meeting: &MeetingId,
        input: serde_json::Value,
    ) -> Result<JobId> {
        self.restart_finished_after(tx, REPROCESS_KIND, meeting.as_str(), input, |tx| {
            self.cancel_meeting_translations_locked(tx, meeting)
        })
    }

    fn restart_finished_after(
        &self,
        tx: &mut WriteTx<'_>,
        kind: &str,
        key: &str,
        input: serde_json::Value,
        before_restart: impl FnOnce(&mut WriteTx<'_>) -> Result<()>,
    ) -> Result<JobId> {
        reject_generic_vectors(kind)?;
        if kind.is_empty() {
            return Err(Error::InvalidInput("job kind must not be empty".into()));
        }
        let id = JobId::for_key(kind, key);
        let stale_after = TimeDelta::from_std(self.stale_after()).unwrap_or(TimeDelta::MAX);
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        match self.existing(&id, kind, key)? {
            Some(job) if job.is_active(now(), stale_after) => Err(busy_error(kind, key)),
            Some(mut job) => {
                if job.state != JobState::Done || job.lease.is_some() {
                    require_job_profile(tx.library(), &job)?;
                }
                before_restart(tx)?;
                job.profile = tx.library().job_profile().map(str::to_owned);
                self.restart_job(&mut job, input)?;
                Ok(id)
            }
            None => {
                before_restart(tx)?;
                self.create_job(id, kind, key, input, tx.library())
            }
        }
    }

    /// Adds a request to the job of `(kind, key)` under the queue lock,
    /// creating the job when missing: `f` gets the job as stored now (or
    /// `None`) and returns its new input, so concurrent requests never
    /// overwrite each other. A `queued` or `running` job keeps its state,
    /// lease, attempts and place: its holder reads the new input at its
    /// next lease-checked update ([`LeaseHandle::update_in`]); returning an
    /// existing job is therefore no acknowledgement that a running pass saw
    /// the request. A `done` or `failed` job is queued again at the back
    /// with zero attempts. Either way it may be claimed at once
    /// (`not_before` is cleared). Returns the job as written.
    pub fn request(
        &self,
        tx: &mut WriteTx<'_>,
        kind: &str,
        key: &str,
        f: impl FnOnce(Option<&Job>) -> Result<serde_json::Value>,
    ) -> Result<Job> {
        reject_generic_vectors(kind)?;
        self.request_with_input(tx, kind, key, f)
    }

    fn request_with_input(
        &self,
        tx: &WriteTx<'_>,
        kind: &str,
        key: &str,
        f: impl FnOnce(Option<&Job>) -> Result<serde_json::Value>,
    ) -> Result<Job> {
        if kind.is_empty() {
            return Err(Error::InvalidInput("job kind must not be empty".into()));
        }
        let id = JobId::for_key(kind, key);
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let Some(mut job) = self.existing(&id, kind, key)? else {
            let input = f(None)?;
            self.create_job(id.clone(), kind, key, input, tx.library())?;
            return self.get(&id);
        };
        let job_for_request = if tx.library().can_run_job(&job) {
            Some(&job)
        } else if job.state == JobState::Done && job.lease.is_none() {
            None
        } else {
            return Err(busy_error(kind, key));
        };
        job.input = f(job_for_request)?;
        job.profile = tx.library().job_profile().map(str::to_owned);
        let at = now();
        if matches!(job.state, JobState::Done | JobState::Failed) {
            job.state = JobState::Queued;
            job.attempts = 0;
            job.error = None;
            job.created_at = at;
            job.started_at = None;
            job.generation_run = generation_run(kind);
            job.dismissed_attempt = None;
        }
        job.not_before = None;
        job.updated_at = at;
        self.write_job(&job)?;
        Ok(job)
    }

    /// `library_busy` when the job of `(kind, key)` is queued or running
    /// (under a live lease); see [`Self::restart_finished`].
    pub fn check_idle(&self, kind: &str, key: &str) -> Result<()> {
        if self.busy(kind, key)? {
            return Err(busy_error(kind, key));
        }
        Ok(())
    }

    /// Whether the job of `(kind, key)` is queued or running under a live
    /// lease.
    pub fn busy(&self, kind: &str, key: &str) -> Result<bool> {
        let id = JobId::for_key(kind, key);
        let stale_after = TimeDelta::from_std(self.stale_after()).unwrap_or(TimeDelta::MAX);
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        match self.get(&id) {
            Ok(job) => Ok(job.is_active(now(), stale_after)),
            Err(Error::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// How many jobs run before job `id`: those a scheduler would still take
    /// ([`Job::is_claimable`], not held by a live lease) ordered before it by
    /// `(created_at, id)`, of every kind, as the daemon's scheduler orders
    /// them. 0 when the job is gone, held or not waiting. To rank several
    /// jobs, read one [`Self::snapshot`] and use [`QueueSnapshot::ranks`].
    pub fn jobs_ahead(&self, id: &JobId) -> Result<usize> {
        Ok(self.snapshot()?.jobs_ahead(id))
    }

    /// Every job record and every unreadable one, read in one pass at one
    /// time (no lock: a snapshot for planning, listings and diagnostics).
    pub fn snapshot(&self) -> Result<QueueSnapshot> {
        let at = now();
        let stale_after = TimeDelta::from_std(self.stale_after()).unwrap_or(TimeDelta::MAX);
        let entries = match fs::read_dir(&self.dir) {
            Ok(e) => Some(e),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io_at(&self.dir, e)),
        };
        let mut jobs = Vec::new();
        let mut invalid = Vec::new();
        for entry in entries.into_iter().flatten() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io_at(&self.dir, e)),
            };
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| JobId::parse(n).ok())
            else {
                continue;
            };
            match self.get(&id) {
                Ok(job) => jobs.push(job),
                // An interrupted enqueue or a lost record.
                Err(Error::NotFound(_)) => {}
                Err(e) => {
                    tracing::debug!(job = %id, code = e.code(), "skipping unreadable job record");
                    invalid.push(InvalidJob {
                        path: self.job_dir(&id).join(JOB_JSON),
                        id,
                        error: e.to_string(),
                    });
                }
            }
        }
        jobs.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        invalid.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(QueueSnapshot {
            jobs,
            invalid,
            at,
            stale_after,
        })
    }

    /// `library_busy` when a job working on `meeting` (import, reprocessing,
    /// manifest analysis, recording publication, enrichment, sampling…) is
    /// queued or running under a live lease: its input or key names the
    /// meeting ID, one of its recording hashes or its recording session.
    /// Writes that change what every consumer of the meeting shows (speaker
    /// grouping) refuse to race such jobs.
    pub fn check_meeting_idle(&self, meeting: &crate::schema::Meeting) -> Result<()> {
        self.check_meeting_idle_except(meeting, &[])
    }

    /// [`Queue::check_meeting_idle`] ignoring active jobs of the `ignored`
    /// kinds (identity reevaluation ignores [`CONFIRM_KIND`]: it publishes
    /// voiceprints, never the meeting, and the reevaluation's evidence fence
    /// catches what it changes).
    pub fn check_meeting_idle_except(
        &self,
        meeting: &crate::schema::Meeting,
        ignored: &[&str],
    ) -> Result<()> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        self.active_jobs_locked()?
            .check_meeting_idle_except(meeting, ignored)
    }

    /// Snapshot of currently active, edit-blocking jobs without creating
    /// `.queue/` or lock files. Used by multi-meeting read-only passes
    /// (`identity re-resolve --dry-run`) so the queue is locked and listed
    /// once instead of once per meeting.
    pub fn active_jobs_readonly(lib_root: impl AsRef<Path>) -> Result<ActiveJobSnapshot> {
        let root = lib_root.as_ref();
        let Some(_q) = QueueLock::acquire_existing(root, QueueLock::DEFAULT_WAIT)? else {
            return Ok(ActiveJobSnapshot::default());
        };
        let queue = Self {
            root: root.to_path_buf(),
            dir: root.join(paths::QUEUE_DIR),
            heartbeat: Self::default_heartbeat(),
            #[cfg(test)]
            lease_clock: None,
        };
        queue.active_jobs_locked()
    }

    /// Snapshot of currently active, edit-blocking jobs under the queue lock.
    pub fn active_jobs(&self) -> Result<ActiveJobSnapshot> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        self.active_jobs_locked()
    }

    fn active_jobs_locked(&self) -> Result<ActiveJobSnapshot> {
        let stale_after = TimeDelta::from_std(self.stale_after()).unwrap_or(TimeDelta::MAX);
        let at = now();
        let jobs = self
            .jobs()?
            .into_iter()
            .filter(|job| job.kind != TRANSLATE_KIND && job.is_active(at, stale_after))
            .collect();
        #[cfg(test)]
        AFTER_ACTIVE_JOBS.with_borrow_mut(|hook| hook.iter_mut().for_each(|hook| hook()));
        Ok(ActiveJobSnapshot {
            jobs,
            ..Default::default()
        })
    }

    /// Job `id` when it exists, checked to hold `(kind, key)` and not to keep
    /// a file. Must run under the queue lock.
    fn existing(&self, id: &JobId, kind: &str, key: &str) -> Result<Option<Job>> {
        let job = match self.get(id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        if job.kind != kind || job.key != key {
            return Err(Error::Internal(format!(
                "job {id} holds ({}, {}), not ({kind}, {key})",
                job.kind, job.key
            )));
        }
        if let Some(kept) = job.keeps.as_ref().filter(|_| job.keeps_file()) {
            return Err(Error::AlreadyExists(format!(
                "job {id} keeps {}, the only copy of a moved file; move it out of the \
                 library folder before importing it again",
                kept.display()
            )));
        }
        Ok(Some(job))
    }

    /// Requeues `job` with fresh `input` and attempts, in one atomic write of
    /// `job.json`. Must run under the queue lock.
    fn restart_job(&self, job: &mut Job, input: serde_json::Value) -> Result<()> {
        job.input = input;
        job.generation_run = generation_run(&job.kind);
        job.state = JobState::Queued;
        job.attempts = 0;
        job.error = None;
        crate::cleanup::fence_lease(&mut job.lease);
        job.keeps = None;
        job.not_before = None;
        job.started_at = None;
        job.recording_source_verified = false;
        job.dismissed_attempt = None;
        if !job_holds_legacy_files(job, &self.job_dir(&job.id))? {
            job.owned_staging = true;
        }
        job.updated_at = now();
        self.write_job(job)
    }

    /// Writes a new `queued` job. Must run under the queue lock.
    fn create_job(
        &self,
        id: JobId,
        kind: &str,
        key: &str,
        input: serde_json::Value,
        lib: &Library,
    ) -> Result<JobId> {
        // A restore can bring back staging without its job record.
        let dir = self.job_dir(&id);
        let owned_staging = match fs::create_dir(&dir) {
            Ok(()) => {
                fsutil::sync_dir(&self.dir)?;
                true
            }
            Err(e)
                if e.kind() == ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) =>
            {
                crate::cleanup::entries(&dir)?.is_empty()
            }
            Err(e) => return Err(Error::io_at(&dir, e)),
        };
        if let Some(owner) = crate::ledger::owner_of_job(kind, key) {
            crate::ledger::Store::library(&self.root).record_mark(
                &owner,
                &dir,
                crate::ledger::Kind::Job,
                crate::ledger::job_mark(id.as_str(), &input),
            )?;
        }
        let at = now();
        let job = Job {
            id: id.clone(),
            kind: kind.to_owned(),
            key: key.to_owned(),
            input,
            profile: lib.job_profile().map(str::to_owned),
            state: JobState::Queued,
            lease: None,
            progress: None,
            attempts: 0,
            error: None,
            created_at: at,
            started_at: None,
            updated_at: at,
            generation_run: generation_run(kind),
            keeps: None,
            not_before: None,
            owned_staging,
            owned_files: BTreeMap::new(),
            pending_metadata: BTreeMap::new(),
            stage_ids: BTreeMap::new(),
            private_outputs: BTreeMap::new(),
            move_attempt: None,
            recording_recovery: Vec::new(),
            recording_source_verified: false,
            partial_rescue_saved_token: None,
            dismissed_attempt: None,
        };
        self.write_job(&job)?;
        Ok(id)
    }

    /// Records a direct child file created in job `id`'s folder with its mark.
    pub fn record_owned_file(&self, _tx: &mut WriteTx<'_>, id: &JobId, path: &Path) -> Result<()> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let dir = self.job_dir(id);
        let name = owned_child_name(&dir, path)?;
        let mark = crate::ledger::file_mark(path)?;
        let mut job = self.get(id)?;
        job.owned_files.insert(name, mark);
        self.write_job(&job)
    }

    /// Reads verified job metadata (`hints.json`, `meeting-id`), checking the
    /// job's recorded or pending full-content mark before returning its bytes.
    /// Returns `Ok(None)` when absent, or a conflict when unlisted or changed.
    pub fn read_metadata(
        &self,
        id: &JobId,
        name: &str,
    ) -> Result<Option<(Vec<u8>, crate::ledger::Mark)>> {
        if !is_job_metadata_name(name) {
            return Err(Error::InvalidInput(format!("{name} is no job metadata")));
        }
        let path = self.job_dir(id).join(name);
        if !crate::cleanup::present(&path)? {
            return Ok(None);
        }
        if !crate::cleanup::regular_file(&path)? {
            return Err(crate::ledger::write_conflict(&path));
        }
        let job = self.get(id)?;
        let Some(bytes) = crate::cleanup::read_if_present(&path)? else {
            return Ok(None);
        };
        let Some(expected) = matching_metadata_mark(&job, name, &bytes) else {
            return Err(crate::ledger::write_conflict(&path));
        };
        Ok(Some((bytes, expected.clone())))
    }

    /// Writes job metadata (`hints.json`, `meeting-id`) into job `id`'s
    /// folder and lists the mark of exactly these bytes in its record:
    /// cleanup removes the file only while it still holds them.
    pub fn write_metadata(&self, id: &JobId, name: &str, bytes: &[u8]) -> Result<()> {
        self.store_metadata(id, name, None, bytes)
    }

    /// Rewrites only the checkpoint revision the caller read.
    pub fn rewrite_metadata(
        &self,
        id: &JobId,
        name: &str,
        before: &crate::ledger::Mark,
        bytes: &[u8],
    ) -> Result<()> {
        self.store_metadata(id, name, Some(before), bytes)
    }

    fn check_job_record_for_metadata(&self, id: &JobId, name: &str) -> Result<PathBuf> {
        if !is_job_metadata_name(name) {
            return Err(Error::InvalidInput(format!("{name} is no job metadata")));
        }
        let dir = self.job_dir(id);
        let bound = crate::cleanup::StoreRoot::open(&self.root)?
            .ok_or_else(|| Error::NotFound(self.root.display().to_string()))?;
        bound
            .check(&dir.join(JOB_JSON), fs::Metadata::is_file)
            .map_err(|(path, reason)| crate::cleanup::unproven(&path, reason.words()))?;
        Ok(dir)
    }

    fn store_metadata(
        &self,
        id: &JobId,
        name: &str,
        before: Option<&crate::ledger::Mark>,
        bytes: &[u8],
    ) -> Result<()> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let dir = self.check_job_record_for_metadata(id, name)?;
        let mut job = self.get(id)?;
        self.store_metadata_locked(&mut job, &dir, name, before, bytes)
    }

    /// Publishes job metadata under an already-held queue lock (with
    /// `dir/job.json` already validated as a regular file inside `StoreRoot`):
    /// first records the intended full-content mark in `pending_metadata`,
    /// publishes the file, then promotes the mark into `owned_files` and
    /// clears the pending mark. Any crash, full disk, or uncertain copy
    /// rollback between publication and promotion leaves a proven file that
    /// reads, rewrites, retries and cleanup still recognize.
    fn store_metadata_locked(
        &self,
        job: &mut Job,
        dir: &Path,
        name: &str,
        before: Option<&crate::ledger::Mark>,
        bytes: &[u8],
    ) -> Result<()> {
        let path = dir.join(name);
        let matched = check_metadata_write(&path, job, name, before)?;
        // Promote a previously published pending mark before replacing it so
        // an interruption before publishing `bytes` still recognizes the file
        // currently on disk.
        if let Some(prev) = matched.as_ref()
            && job.pending_metadata.get(name) == Some(prev)
        {
            job.owned_files.insert(name.to_owned(), prev.clone());
        }
        let next_mark = crate::ledger::full_bytes_mark(bytes);
        job.pending_metadata
            .insert(name.to_owned(), next_mark.clone());
        self.write_job(job)?;
        let allowed_existing = matched.as_ref().or_else(|| job.owned_files.get(name));
        let mut published = false;
        let write_result =
            fsutil::write_atomic_checked_tracked(&path, bytes, &mut published, || {
                let replace = crate::ledger::check_file_write(&path, allowed_existing)?;
                if before.is_some() && (!replace || before != matched.as_ref()) {
                    return Err(crate::ledger::write_conflict(&path));
                }
                Ok(replace)
            });
        if let Err(err) = write_result {
            if !published {
                job.pending_metadata.remove(name);
                let _ = self.write_job(job);
            }
            return Err(err);
        }
        job.owned_files.insert(name.to_owned(), next_mark);
        job.pending_metadata.remove(name);
        self.write_job(job)
    }

    /// The job's current record; `not_found` if it does not exist.
    pub fn get(&self, id: &JobId) -> Result<Job> {
        let path = self.job_dir(id).join(JOB_JSON);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::NotFound(format!("job {id}")));
            }
            Err(e) => return Err(Error::io_at(&path, e)),
        };
        let mut job: Job = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Schema(format!("{}: {e}", path.display())))?;
        if job.id != *id || JobId::for_key(&job.kind, &job.key) != *id {
            return Err(Error::Schema(format!(
                "{} has inconsistent job identifiers",
                path.display(),
            )));
        }
        if job.generation_run.is_none()
            && matches!(
                job.kind.as_str(),
                ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND
            )
        {
            // Jobs queued by previous versions have a stable creation time.
            // Every new request from this version replaces it with a token.
            job.generation_run = Some(format!("legacy-{}", job.created_at.to_rfc3339()));
        }
        if let Some(kept) = job.keeps.take() {
            job.keeps = Some(in_job_dir(&self.job_dir(id), kept));
        }
        Ok(job)
    }

    /// Every readable job of `kind`, oldest first (`(created_at, id)`).
    pub fn list(&self, kind: &str) -> Result<Vec<Job>> {
        self.list_kinds(&[kind])
    }

    /// Every readable job whose `kind` is in `kinds`, in a single queue
    /// snapshot, oldest first (`(created_at, id)`).
    pub fn list_kinds(&self, kinds: &[&str]) -> Result<Vec<Job>> {
        Ok(self
            .jobs()?
            .into_iter()
            .filter(|j| kinds.contains(&j.kind.as_str()))
            .collect())
    }

    /// Takes the job if it has no lease, the holder's process is gone, or
    /// its last renewal is beyond the holder grace. `None` when a holder
    /// may still write files, or the job keeps a file ([`Job::keeps_file`]). Taking
    /// over a crashed holder of a `running` or `analyzed` job counts the
    /// crashed run as an attempt; when that uses up the last one the job is
    /// marked `failed` ("worker crashed") instead, so a job runs at most
    /// [`MAX_ATTEMPTS`] times. An interactive job ([`Job::is_interactive`])
    /// is never taken over: a crashed holder's run is marked `failed`
    /// ("interrupted"), and a `failed` interactive job is never claimed.
    /// Starts the heartbeat thread. The handle keeps the record as this
    /// claim wrote it ([`LeaseHandle::claimed_job`]): run that, not a record
    /// read before the claim.
    /// Replacing a lease takes the library lock, excluding in-flight commits.
    pub fn claim(
        &self,
        lib: &Library,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<Option<LeaseHandle>> {
        self.claim_when_free(lib, id, probe, Claim::Work, None)
    }

    /// [`Self::claim`] for a job chosen a while ago: refused while it waits
    /// out [`default_retry_delay`], as after a run that failed meanwhile.
    pub fn claim_due(
        &self,
        lib: &Library,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<Option<LeaseHandle>> {
        self.claim_when_free(lib, id, probe, Claim::DueWork, None)
    }

    /// Claims the reserved generation, refusing a replacement under the same ID.
    pub fn claim_generation(
        &self,
        lib: &Library,
        id: &JobId,
        run: &str,
        probe: &dyn ProcessProbe,
    ) -> Result<Option<LeaseHandle>> {
        self.claim_when_free(lib, id, probe, Claim::Work, Some(run))
    }

    /// [`Self::claim`] for a cleanup that takes a job over to remove it
    /// (a setup import's discard): refused, under the queue lock, while a
    /// live process may still write into its folder
    /// ([`crate::cleanup::Holder::live`]: it holds the lease, or it is
    /// alive and renewed within [`Self::REVOKED_HOLDER_GRACE`]), not only
    /// while it holds the lease. A takeover replaces the lease, so this is
    /// the last moment that holder can be seen.
    pub fn claim_for_cleanup(
        &self,
        lib: &Library,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<Option<LeaseHandle>> {
        self.claim_when_free(lib, id, probe, Claim::Work, None)
    }

    /// Filesystem recovery has its own schedule even after transcription
    /// stopped for good. Pass the same profile-filtered snapshot as for
    /// `pending_work`. A claim rechecks the journal, lease and deadline.
    pub fn pending_move_recoveries(
        &self,
        snapshot: &QueueSnapshot,
        probe: &dyn ProcessProbe,
    ) -> PendingWork {
        let mut work = PendingWork::default();
        for job in &snapshot.jobs {
            if !self.has_pending_move_recovery(job) {
                continue;
            }
            let holder = self.holder(job, probe, snapshot.at);
            if holder.live() {
                if let Some(check) = job
                    .lease
                    .as_ref()
                    .and_then(|lease| holder.next_check(lease, snapshot.stale_after))
                {
                    work.wake_at = Some(work.wake_at.map_or(check, |w| w.min(check)));
                }
                continue;
            }
            if let Some(due) = job.not_before.filter(|due| *due > snapshot.at) {
                work.wake_at = Some(work.wake_at.map_or(due, |w| w.min(due)));
                work.next_due_at = Some(work.next_due_at.map_or(due, |t| t.min(due)));
            } else {
                work.runnable.push(job.id.clone());
            }
        }
        work
    }

    /// A retry deadline alone is not evidence that recovery is still needed.
    pub fn has_pending_move_recovery(&self, job: &Job) -> bool {
        job.can_recover_move() && self.has_move_journal(job).unwrap_or(false)
    }

    fn has_move_journal(&self, job: &Job) -> Result<bool> {
        crate::cleanup::regular_file(&self.job_dir(&job.id).join(MOVE_JOURNAL))
    }

    /// Claims an interrupted import's durable move for filesystem recovery,
    /// even if processing has used all its attempts. The holder and
    /// revocation fences still apply.
    pub fn claim_move_recovery(
        &self,
        lib: &Library,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<Option<LeaseHandle>> {
        self.claim_when_free(lib, id, probe, Claim::RecoverMove, None)
    }

    /// Automatic recovery observes a blocked verification's backoff even
    /// if another process deferred it after the scheduling snapshot.
    pub fn claim_due_move_recovery(
        &self,
        lib: &Library,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<Option<LeaseHandle>> {
        self.claim_when_free(lib, id, probe, Claim::RecoverDueMove, None)
    }

    /// A takeover that could still race the old holder's file writes waits,
    /// even when the lease is already too old to commit.
    fn claim_when_free(
        &self,
        lib: &Library,
        id: &JobId,
        probe: &dyn ProcessProbe,
        purpose: Claim,
        expected_run: Option<&str>,
    ) -> Result<Option<LeaseHandle>> {
        let token = new_token();
        let pid = probe.current_pid();
        let read = || -> Result<Job> {
            let job = self.get(id)?;
            if let Some(run) = expected_run {
                job.require_generation_run(run)?;
            }
            Ok(job)
        };
        // The record as this claim writes it, or `None` when it may not run.
        // An unleased claim keeps the fence and queue lock across the initial
        // read so it passes the already-validated `Job`; reclaiming a lease
        // drops and reacquires locks and therefore passes `None` for a fresh read.
        let claim = |preloaded: Option<Job>| -> Result<Option<Job>> {
            let mut job = match preloaded {
                Some(job) => job,
                None => {
                    let job = read()?;
                    if !lib.can_run_job(&job) {
                        return Ok(None);
                    }
                    job
                }
            };
            let at = self.lease_now();
            let move_recovery = matches!(purpose, Claim::RecoverMove | Claim::RecoverDueMove);
            if move_recovery
                && (!job.can_recover_move()
                    || (purpose == Claim::RecoverDueMove && job.not_before.is_some_and(|t| at < t))
                    || !self.has_move_journal(&job)?)
            {
                return Ok(None);
            }
            if !move_recovery && job.keeps_file() {
                return Ok(None);
            }
            // Kind-specific IDs share one publication and dedupe namespace.
            // Under the queue lock neither side can race the other's claim.
            if is_import_kind(&job.kind) {
                for kind in IMPORT_KINDS.into_iter().filter(|kind| *kind != job.kind) {
                    match self.get(&JobId::for_key(kind, &job.key)) {
                        Ok(other) if self.holder(&other, probe, at).live() => return Ok(None),
                        Ok(_) | Err(Error::NotFound(_)) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            if job.lease.is_some() {
                let holder = self.holder(&job, probe, at);
                if !move_recovery && exhausted(&job, holder) {
                    self.fail_crashed(&mut job, holder, at)?;
                    return Ok(None);
                }
                if !holder.clear_after_takeover(&mut job.lease) {
                    return Ok(None);
                }
                if !move_recovery && matches!(job.state, JobState::Running | JobState::Analyzed) {
                    job.attempts += 1;
                }
            }
            if move_recovery {
                // Consume the old deadline. Only a still-blocked Move sets a new one.
                job.not_before = None;
            } else if !job.is_claimable_at(at)
                || (purpose == Claim::DueWork
                    && job
                        .due_at(at, &default_retry_delay)
                        .is_none_or(|due| at < due))
            {
                return Ok(None);
            }
            if job.profile.is_none() {
                job.profile = lib.job_profile().map(str::to_owned);
            }
            job.progress = None;
            job.started_at.get_or_insert(at);
            job.lease = Some(Lease {
                pid,
                token: token.clone(),
                renewed_at: at,
            });
            if matches!(job.state, JobState::Queued | JobState::Failed) {
                job.state = JobState::Running;
                job.error = None;
                job.dismissed_attempt = None;
            }
            job.updated_at = at;
            self.write_job(&job)?;
            Ok(Some(job))
        };
        // Every claim passes the cleanup fence first (lock order library →
        // fence → queue): a cleanup that planned under it removes the files
        // its plan decided on before any job can be claimed (R19A-1).
        let claimed = {
            let fence = crate::cleanup::claim_fence(&self.root)?;
            let q = self.lock(QueueLock::DEFAULT_WAIT)?;
            let job = read()?;
            if !lib.can_run_job(&job) {
                return Ok(None);
            }
            if job.lease.is_some() {
                if self.holder(&job, probe, self.lease_now()).live() {
                    return Ok(None);
                }
                // Never wait for the library while holding the queue lock:
                // the current commit and its heartbeat both need the queue.
                drop(q);
                drop(fence);
                lib.write(|_| {
                    let _fence = crate::cleanup::claim_fence(&self.root)?;
                    let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
                    claim(None)
                })?
            } else {
                claim(Some(job))?
            }
        };
        Ok(claimed.map(|job| LeaseHandle::start(self.clone(), job, token)))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_exhausted(&self, job: &Job, probe: &dyn ProcessProbe) -> bool {
        exhausted(job, self.holder(job, probe, self.lease_now()))
    }

    /// Marks every [`exhausted`] job `failed`
    /// ("worker crashed", or "interrupted" for an interactive one) and drops
    /// its lease, so re-enqueueing restarts it. Returns their IDs.
    pub fn fail_exhausted(
        &self,
        tx: &mut WriteTx<'_>,
        probe: &dyn ProcessProbe,
    ) -> Result<Vec<JobId>> {
        Ok(self
            .fail_exhausted_jobs(tx, probe)?
            .into_iter()
            .map(|job| job.id)
            .collect())
    }

    /// Marks every [`exhausted`] job `failed` under
    /// the queue lock and returns the freshly updated [`Job`] records sorted
    /// by ID so callers retain exact durable failure identities without a
    /// post-lock re-read.
    pub fn fail_exhausted_jobs(
        &self,
        tx: &mut WriteTx<'_>,
        probe: &dyn ProcessProbe,
    ) -> Result<Vec<Job>> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let at = self.lease_now();
        let mut failed = Vec::new();
        for mut job in self.jobs()? {
            if !tx.library().can_run_job(&job) {
                continue;
            }
            let holder = self.holder(&job, probe, at);
            if exhausted(&job, holder) {
                self.fail_crashed(&mut job, holder, at)?;
                failed.push(job);
            }
        }
        failed.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(failed)
    }

    /// Records a crashed holder's attempt and clears its lease in one write.
    pub fn fail_crashed_holder(
        &self,
        tx: &mut WriteTx<'_>,
        observed: &Job,
        probe: &dyn ProcessProbe,
    ) -> Result<bool> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = match self.get(&observed.id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        if !tx.library().can_run_job(&job)
            || job.lease.is_none()
            || job.lease != observed.lease
            || !matches!(job.state, JobState::Running | JobState::Analyzed)
            || job.keeps_file()
        {
            return Ok(false);
        }
        let at = self.lease_now();
        let holder = self.holder(&job, probe, at);
        if holder.live() {
            return Ok(false);
        }
        self.fail_crashed(&mut job, holder, at)?;
        Ok(true)
    }

    /// Enforces a scheduler's lower attempt limit if the observed job still
    /// has no live holder and has not advanced since the scan.
    pub fn fail_at_attempt_limit(
        &self,
        tx: &mut WriteTx<'_>,
        observed: &Job,
        probe: &dyn ProcessProbe,
        max_attempts: u32,
        error: &str,
    ) -> Result<bool> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = match self.get(&observed.id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        let at = self.lease_now();
        if !tx.library().can_run_job(&job)
            || matches!(job.state, JobState::Done | JobState::Failed)
            || job.updated_at != observed.updated_at
            || job.attempts < max_attempts
            || !job.is_claimable_at(at)
            || self.holder(&job, probe, at).live()
        {
            return Ok(false);
        }
        job.state = JobState::Failed;
        job.error = Some(error.into());
        job.dismissed_attempt = None;
        job.updated_at = at;
        self.write_job(&job)?;
        Ok(true)
    }

    /// Records one bounded failure attempt for `observed` under the caller's
    /// library write transaction, cleanup fence and queue lock, only while the
    /// job is still runnable in this profile, has no live holder or live
    /// sibling import job, still matches the observed state, input, error,
    /// attempt count, generation token, lease, start time and update
    /// timestamp, and satisfies `allow`. Clears any dead stale lease before
    /// writing `Failed`. Returns `Ok(true)` when the failure was recorded.
    pub fn fail_if_unchanged<F>(
        &self,
        tx: &mut WriteTx<'_>,
        observed: &Job,
        probe: &dyn ProcessProbe,
        error: &str,
        allow: F,
    ) -> Result<bool>
    where
        F: FnOnce(&Job) -> Result<bool>,
    {
        let _fence = crate::cleanup::claim_fence(&self.root)?;
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = match self.get(&observed.id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        let at = self.lease_now();
        if !tx.library().can_run_job(&job)
            || job.state != observed.state
            || job.attempts != observed.attempts
            || job.input != observed.input
            || job.error != observed.error
            || job.started_at != observed.started_at
            || job.updated_at != observed.updated_at
            || job.generation_run != observed.generation_run
            || job.lease != observed.lease
            || !job.is_claimable_at(at)
        {
            return Ok(false);
        }
        if is_import_kind(&job.kind) {
            for kind in IMPORT_KINDS.into_iter().filter(|kind| *kind != job.kind) {
                match self.get(&JobId::for_key(kind, &job.key)) {
                    Ok(other) if self.holder(&other, probe, at).live() => return Ok(false),
                    Ok(_) | Err(Error::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let holder = self.holder(&job, probe, at);
        if holder.live() {
            return Ok(false);
        }
        if !allow(&job)? {
            return Ok(false);
        }
        if job.lease.is_some() && !holder.clear_after_takeover(&mut job.lease) {
            return Ok(false);
        }
        if job.profile.is_none() {
            job.profile = tx.library().job_profile().map(str::to_owned);
        }
        job.progress = None;
        job.started_at.get_or_insert(at);
        job.state = JobState::Failed;
        job.error = Some(error.into());
        job.attempts += 1;
        job.dismissed_attempt = None;
        job.updated_at = at;
        self.write_job(&job)?;
        Ok(true)
    }

    fn fail_crashed(
        &self,
        job: &mut Job,
        holder: crate::cleanup::Holder,
        at: DateTime<FixedOffset>,
    ) -> Result<()> {
        if !holder.clear_after_takeover(&mut job.lease) {
            return Ok(());
        }
        if job.is_interactive() {
            mark_interrupted(job, at);
        } else {
            job.state = JobState::Failed;
            job.error = Some("worker crashed".into());
            job.attempts += 1;
            job.dismissed_attempt = None;
            job.updated_at = at;
        }
        self.write_job(job)
    }

    /// Sets a job's state and error without checking any lease (for
    /// administrative resets; lease holders use [`LeaseHandle::commit`]).
    pub fn set_state(
        &self,
        tx: &mut WriteTx<'_>,
        id: &JobId,
        state: JobState,
        error: Option<String>,
    ) -> Result<()> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.get(id)?;
        require_job_profile(tx.library(), &job)?;
        job.state = state;
        job.error = error;
        job.dismissed_attempt = None;
        job.updated_at = now();
        self.write_job(&job)
    }

    /// Durably dismisses a terminal failed job from Activity without removing
    /// its files, recording, or journal. Refuses live jobs, jobs keeping the
    /// user's only copy of a moved file, foreign-profile jobs, and attempts
    /// that changed since `expected_attempt`.
    pub fn dismiss_failed(
        &self,
        tx: &WriteTx<'_>,
        id: &JobId,
        expected_attempt: Option<&str>,
        probe: &dyn ProcessProbe,
    ) -> Result<DismissFailedOutcome> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.get(id)?;
        let lib = tx.library();
        if !lib.can_run_job(&job) {
            return Err(Error::Service {
                code: "job_other_profile",
                message: "Open the BroScribe profile that started this job to dismiss it.".into(),
            });
        }
        if self.is_held(&job, probe) {
            return Err(Error::InvalidInput("This job is still running.".into()));
        }
        if matches!(job.error.as_deref(), Some(GENERATION_CANCELLED | REVOKED)) {
            return Err(Error::InvalidInput(
                "This job is not in a failed state that can be dismissed.".into(),
            ));
        }
        if self.holds_only_copy(&job) {
            return Err(Error::Service {
                code: "holds_only_copy",
                message: "This job keeps the only copy of a moved file. Move the file out of the library folder before dismissing it.".into(),
            });
        }
        let terminal_failed = job.state == JobState::Failed
            && (job.attempts >= MAX_ATTEMPTS || job.is_interactive() || job.keeps_file());
        if !terminal_failed {
            return Err(Error::InvalidInput(
                "This job is not in a failed state that can be dismissed.".into(),
            ));
        }
        let attempt = job.failure_attempt().ok_or_else(|| {
            Error::InvalidInput("This job is not in a failed state that can be dismissed.".into())
        })?;
        if let Some(expected) = expected_attempt
            && expected != attempt
        {
            return Err(Error::Service {
                code: "job_changed",
                message: "This job changed since you viewed it. Refresh Activity and try again."
                    .into(),
            });
        }
        if job.dismissed_attempt.as_deref() == Some(attempt.as_str()) {
            return Ok(DismissFailedOutcome {
                job_id: job.id,
                attempt,
                dismissed: true,
                changed: false,
            });
        }
        job.dismissed_attempt = Some(attempt.clone());
        self.write_job(&job)?;
        Ok(DismissFailedOutcome {
            job_id: job.id,
            attempt,
            dismissed: true,
            changed: true,
        })
    }

    /// Removes permanently `failed` (or revoked) provisional jobs for
    /// `session_id` once the final recording job has finished. Completed
    /// (`done`), queued, held, legacy, referenced, or unlisted-file folders
    /// stay untouched.
    pub fn remove_superseded_provisional(
        &self,
        tx: &mut WriteTx<'_>,
        session_id: &str,
        probe: &dyn ProcessProbe,
    ) -> Result<usize> {
        if session_id.is_empty() {
            return Ok(0);
        }
        let sessions = HashSet::from([session_id.to_owned()]);
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        self.remove_superseded_provisional_locked(tx, &sessions, probe)
    }

    /// Removes permanently `failed` (or revoked) provisional jobs whose
    /// session already has a completed (`done`) final recording job in the
    /// queue. Used at daemon startup to clear stale draft failures left by
    /// earlier versions.
    pub fn sweep_superseded_provisional(
        &self,
        tx: &mut WriteTx<'_>,
        probe: &dyn ProcessProbe,
    ) -> Result<usize> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let done_sessions: HashSet<String> = self
            .list(RECORD_FINAL_KIND)?
            .into_iter()
            .filter(|job| job.state == JobState::Done)
            .filter_map(|job| final_job_session_id(&job).map(str::to_owned))
            .collect();
        if done_sessions.is_empty() {
            return Ok(0);
        }
        self.remove_superseded_provisional_locked(tx, &done_sessions, probe)
    }

    fn remove_superseded_provisional_locked(
        &self,
        tx: &WriteTx<'_>,
        sessions: &HashSet<String>,
        probe: &dyn ProcessProbe,
    ) -> Result<usize> {
        let mut removed = 0;
        let mut references = JobReferences::new(&self.root);
        let at = self.lease_now();
        let lib = tx.library();
        for job in self.list(RECORD_PROVISIONAL_KIND)? {
            let Some(session) = provisional_job_session_id(&job) else {
                continue;
            };
            if !sessions.contains(session) {
                continue;
            }
            if !lib.can_run_job(&job) || self.folder_in_use(&job, probe, at) {
                continue;
            }
            if job.state != JobState::Failed || !failed_for_good(&job) {
                continue;
            }
            let dir = self.job_dir(&job.id);
            if job_holds_legacy_files(&job, &dir)?
                || (dir_holds_non_metadata(&dir) && references.protection(&dir).is_some())
            {
                continue;
            }
            if clean_job_dir(&job, &dir, true)?.removed_dir {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Retry this failed playback request in its own cache destination.
    pub fn retry_playback(
        &self,
        tx: &WriteTx<'_>,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<()> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.get(id)?;
        let lib = tx.library();
        if !lib.can_run_job(&job) {
            return Err(Error::Service {
                code: "job_other_profile",
                message: "Open the BroScribe profile and cache that started this job to retry it."
                    .into(),
            });
        }
        if job.kind != PLAYBACK_KIND || job.state != JobState::Failed || self.is_held(&job, probe) {
            return Err(Error::InvalidInput(
                "This playback job is no longer waiting for a retry.".into(),
            ));
        }
        let meeting = job
            .meeting_id()
            .ok_or_else(|| Error::NotFound("playback meeting".into()))?;
        if !crate::ops::recording_available(lib, &lib.load_meeting(&meeting)?) {
            return Err(Error::NotFound("available meeting recording".into()));
        }
        let input = job.input.clone();
        self.restart_job(&mut job, input)
    }

    /// Repairs the index for a published translation and completes its original
    /// queue run. No provider settings or new generation are needed.
    pub fn repair_translation(
        &self,
        tx: &WriteTx<'_>,
        id: &JobId,
        run: &str,
        probe: &dyn ProcessProbe,
    ) -> Result<()> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.get(id)?;
        let lib = tx.library();
        require_job_profile(lib, &job)?;
        job.require_generation_run(run)?;
        if job.kind != TRANSLATE_KIND {
            return Err(Error::InvalidInput("This job is not a translation.".into()));
        }
        let meeting_id = job
            .meeting_id()
            .ok_or_else(|| Error::NotFound("translation meeting".into()))?;
        let meeting = tx.load_meeting(&meeting_id)?;
        if !job.generation_published(&meeting) {
            return Err(Error::InvalidInput(
                "This translation has no matching publication to repair.".into(),
            ));
        }
        // Reprocessing keeps publication receipts but removes translations.
        let lang = job.input["lang"]
            .as_str()
            .ok_or_else(|| Error::InvalidInput("Missing translation language.".into()))?;
        if !meeting.translations.contains_key(lang) {
            return Err(crate::publication::stale_translation());
        }
        if job.state != JobState::Done
            && !self
                .holder(&job, probe, self.lease_now())
                .clear_after_takeover(&mut job.lease)
        {
            return Err(busy_error(&job.kind, &job.key));
        }
        crate::index::Index::repair_meeting(tx, &meeting, &lib.meeting_dir(&meeting_id)?)?;
        if job.state == JobState::Done {
            return Ok(());
        }
        job.state = JobState::Done;
        job.error = None;
        job.dismissed_attempt = None;
        job.not_before = None;
        job.updated_at = now();
        self.write_job(&job)
    }

    /// Fails job `id` for good, keeping `kept` (see [`Job::keeps`]), unless a
    /// live process holds it: recovery of a kept file whose job a crash
    /// left unmarked. Returns whether it was recorded.
    pub fn keep_file(
        &self,
        tx: &mut WriteTx<'_>,
        id: &JobId,
        kept: PathBuf,
        error: String,
        probe: &dyn ProcessProbe,
    ) -> Result<bool> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.get(id)?;
        if !tx.library().can_run_job(&job) {
            return Ok(false);
        }
        let at = self.lease_now();
        if !self
            .holder(&job, probe, at)
            .clear_after_takeover(&mut job.lease)
        {
            return Ok(false);
        }
        job.state = JobState::Failed;
        job.error = Some(error);
        job.keeps = Some(kept);
        job.attempts = job.attempts.max(MAX_ATTEMPTS);
        job.dismissed_attempt = None;
        job.updated_at = at;
        self.write_job(&job)?;
        Ok(true)
    }

    /// Removes the folders of `done` jobs of `kind` that are no longer in
    /// use ([`Self::folder_in_use`]) and have no recording references.
    /// Returns how many were removed. Callers
    /// must not run this for manifest-import jobs before the batch's resolve
    /// phase has finished: those folders hold the hint embeddings it needs.
    pub fn remove_finished(
        &self,
        tx: &mut WriteTx<'_>,
        kind: &str,
        probe: &dyn ProcessProbe,
    ) -> Result<usize> {
        self.remove_finished_preserving(tx, kind, probe, &[])
    }

    /// Also leaves job folders containing any source used by the current import.
    pub fn remove_finished_preserving(
        &self,
        tx: &mut WriteTx<'_>,
        kind: &str,
        probe: &dyn ProcessProbe,
        sources: &[&Path],
    ) -> Result<usize> {
        Ok(self
            .remove_finished_preserving_report(tx, kind, probe, sources)?
            .removed)
    }

    fn finished_needs_references(
        &self,
        kind: &str,
        probe: &dyn ProcessProbe,
        sources: &[&Path],
    ) -> bool {
        let Ok(jobs) = self.list(kind) else {
            return false;
        };
        let at = now();
        jobs.iter().any(|job| {
            if job.state != JobState::Done || self.folder_in_use(job, probe, at) {
                return false;
            }
            let dir = self.job_dir(&job.id);
            if !sources.is_empty() {
                let canonical = crate::fsutil::stable_path(&dir);
                if sources.iter().any(|source| source.starts_with(&canonical)) {
                    return false;
                }
            }
            !job_holds_legacy_files(job, &dir).unwrap_or(true) && dir_holds_non_metadata(&dir)
        })
    }

    fn prune_needs_references(
        &self,
        snapshot: &QueueSnapshot,
        probe: &dyn ProcessProbe,
        criteria: &PruneCriteria,
    ) -> bool {
        snapshot.jobs.iter().any(|job| {
            if !matches!(
                self.prune_decision(job, snapshot.at, probe, criteria),
                PruneDecision::Remove
            ) {
                return false;
            }
            let dir = self.job_dir(&job.id);
            !job_holds_legacy_files(job, &dir).unwrap_or(true) && dir_holds_non_metadata(&dir)
        })
    }

    /// Warms the process-local versioned [`RecordingReferences`] cache outside
    /// locks when a finished job of `kind` holds non-metadata files that need
    /// a reference check. Callers still run the authoritative check under locks.
    pub fn warm_references_for(&self, kind: &str, probe: &dyn ProcessProbe) {
        if self.finished_needs_references(kind, probe, &[]) {
            let _ = RecordingReferences::read(&self.root);
        }
    }

    /// Warms the process-local versioned [`RecordingReferences`] cache outside
    /// locks when pruning would inspect a job folder holding non-metadata files.
    pub fn warm_references_for_prune(&self, probe: &dyn ProcessProbe, criteria: &PruneCriteria) {
        if let Ok(snapshot) = self.snapshot()
            && self.prune_needs_references(&snapshot, probe, criteria)
        {
            let _ = RecordingReferences::read(&self.root);
        }
    }

    /// Removes finished job folders of `kind` and reports any kept due to
    /// recording references or unreadable meeting records.
    pub fn remove_finished_preserving_report(
        &self,
        _tx: &mut WriteTx<'_>,
        kind: &str,
        probe: &dyn ProcessProbe,
        sources: &[&Path],
    ) -> Result<FinishedCleanup> {
        // Under the already-held `LibraryLock`, canonical `meeting.json` files
        // cannot change: preload references once before acquiring `QueueLock`
        // so `QueueLock` is never held across a reference walk.
        let preloaded = self
            .finished_needs_references(kind, probe, sources)
            .then(|| RecordingReferences::read(&self.root));
        let mut out = FinishedCleanup::default();
        let mut references = JobReferences::with_preloaded(&self.root, preloaded);
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let at = now();
        for job in self.list(kind)? {
            if job.state != JobState::Done || self.folder_in_use(&job, probe, at) {
                continue;
            }
            let dir = self.job_dir(&job.id);
            if !sources.is_empty() {
                let canonical = crate::fsutil::stable_path(&dir);
                if sources.iter().any(|source| source.starts_with(&canonical)) {
                    continue;
                }
            }
            if job_holds_legacy_files(&job, &dir)? {
                let reason = "Created by an older version of BroScribe, so it was left in place.";
                tracing::info!(job = %job.id, reason, "kept legacy finished job folder");
                out.kept.push(KeptJobFolder {
                    path: dir,
                    reason: reason.into(),
                });
                continue;
            }
            if dir_holds_non_metadata(&dir)
                && let Some(protection) = references.protection(&dir)
            {
                let reason = protection.message();
                tracing::info!(job = %job.id, reason, "kept finished job folder");
                out.kept.push(KeptJobFolder {
                    path: dir,
                    reason: reason.into(),
                });
                continue;
            }
            let cleaned = clean_job_dir(&job, &dir, true)?;
            if cleaned.removed_dir {
                out.removed += 1;
            } else {
                let reason = unlisted_files_reason(&cleaned.left);
                tracing::info!(job = %job.id, reason, "kept finished job folder with unlisted files");
                out.kept.push(KeptJobFolder { path: dir, reason });
            }
        }
        Ok(out)
    }

    /// Removes job `id` when it kept a file ([`Job::keeps`]) that is gone
    /// (the user moved it away) and no live process holds it: nothing is
    /// left to protect or retry. Returns whether it was removed and any
    /// unlisted files left behind.
    pub fn remove_released_report(
        &self,
        _tx: &mut WriteTx<'_>,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<JobDirCleanup> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let job = match self.get(id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(JobDirCleanup::default()),
            Err(e) => return Err(e),
        };
        let held = self.holder(&job, probe, now()).may_write();
        if job.keeps.is_none() || job.keeps_file() || held {
            return Ok(JobDirCleanup::default());
        }
        let dir = self.job_dir(id);
        if job_holds_legacy_files(&job, &dir)? {
            tracing::info!(job = %id, "kept legacy released job folder");
            return Ok(JobDirCleanup::default());
        }
        if let Some(protection) = JobReferences::new(&self.root).protection(&dir) {
            tracing::info!(job = %id, reason = protection.message(), "kept released job folder");
            return Ok(JobDirCleanup::default());
        }
        let cleaned = clean_job_dir(&job, &dir, true)?;
        if !cleaned.removed_dir && !cleaned.left.is_empty() {
            tracing::info!(
                job = %id,
                reason = %unlisted_files_reason(&cleaned.left),
                "kept released job folder with unlisted files"
            );
        }
        Ok(cleaned)
    }

    /// Every readable job record in scheduler order (no lock: a snapshot
    /// for planning); unreadable ones are left out ([`Self::snapshot`]
    /// reports them).
    pub fn jobs(&self) -> Result<Vec<Job>> {
        Ok(self.snapshot()?.jobs)
    }

    pub fn recorded_meeting_id(&self, id: &JobId) -> Result<Option<crate::MeetingId>> {
        let path = self
            .job_dir(id)
            .join(crate::lifecycle::RECORD_MEETING_ID_FILE);
        crate::cleanup::read_recorded_meeting_id(&path).map_err(|e| match e {
            Error::Io { .. } => e,
            other => crate::cleanup::unproven(&path, other),
        })
    }

    /// Whether job `id`'s folder holds the user's only copy of a moved
    /// original (a move journal or conflict), whatever its record says; a
    /// folder that cannot be looked at is an error.
    pub fn folder_keeps_only_copy(&self, id: &JobId) -> Result<bool> {
        self.dir_only_copy(&self.job_dir(id))
    }

    /// Whether `job`'s lease is held: renewed within [`Self::stale_after`]
    /// by a process that is alive ([`crate::cleanup::Holder::running`]).
    pub fn is_held(&self, job: &Job, probe: &dyn ProcessProbe) -> bool {
        self.holder(job, probe, self.lease_now()).running()
    }

    /// [`Self::holder`] now (this queue's clock).
    pub(crate) fn holder_now(&self, job: &Job, probe: &dyn ProcessProbe) -> crate::cleanup::Holder {
        self.holder(job, probe, self.lease_now())
    }

    /// What `job`'s holder may still do at `at`: the one holder rule
    /// ([`crate::cleanup::Holder`]) with this queue's claim timeout.
    pub fn holder(
        &self,
        job: &Job,
        probe: &dyn ProcessProbe,
        at: DateTime<FixedOffset>,
    ) -> crate::cleanup::Holder {
        let stale_after = TimeDelta::from_std(self.stale_after()).unwrap_or(TimeDelta::MAX);
        crate::cleanup::Holder::of(job.lease.as_ref(), at, stale_after, probe)
    }

    /// Whether job `job`'s folder must be left alone by a cleanup at `at`:
    /// a holder may still write into it ([`Self::holder_may_write`]) or it
    /// keeps the user's only copy of a moved original
    /// ([`Self::holds_only_copy`], which counts a folder it cannot look at
    /// as one). Time alone never proves a folder free.
    pub fn folder_in_use(
        &self,
        job: &Job,
        probe: &dyn ProcessProbe,
        at: DateTime<FixedOffset>,
    ) -> bool {
        self.holder_may_write(job, probe, at) || self.holds_only_copy(job)
    }

    /// The holder half of [`Self::folder_in_use`], the one rule every
    /// removal from a job folder uses ([`crate::cleanup::Holder::may_write`]):
    /// a holder may still write into it while its lease is fresh (live or
    /// not: it may still be committing, unless it was revoked), or while
    /// its process is alive and renewed within
    /// [`Self::REVOKED_HOLDER_GRACE`] (stalled or suspended).
    pub fn holder_may_write(
        &self,
        job: &Job,
        probe: &dyn ProcessProbe,
        at: DateTime<FixedOffset>,
    ) -> bool {
        self.holder(job, probe, at).may_write()
    }

    /// Whether job `job`'s folder holds the user's only copy of a moved
    /// original: a kept file ([`Job::keeps`]), or an unfinished or
    /// conflicting move journal.
    pub fn holds_only_copy(&self, job: &Job) -> bool {
        job.keeps_file() || self.dir_holds_only_copy(&self.job_dir(&job.id))
    }

    /// Cancels just the generation named by the receipt, under the same
    /// library lock as publication and the same queue lock as claiming.
    pub fn cancel_generation(
        &self,
        tx: &mut WriteTx<'_>,
        id: &JobId,
        expected_run: &str,
    ) -> Result<()> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        self.cancel_generation_locked(tx, id, expected_run)
    }

    fn cancel_generation_locked(
        &self,
        tx: &WriteTx<'_>,
        id: &JobId,
        expected_run: &str,
    ) -> Result<()> {
        let mut job = self.get(id)?;
        if !matches!(
            job.kind.as_str(),
            ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND
        ) {
            return Err(Error::Service {
                code: "generation_changed",
                message: "This generation has changed. Reload and try again.".into(),
            });
        }
        job.require_generation_run(expected_run)?;
        if job.error.as_deref() == Some(GENERATION_CANCELLED) {
            return Ok(());
        }
        let finished = || Error::Service {
            code: "generation_finished",
            message: "This generation already finished.".into(),
        };
        if !matches!(job.state, JobState::Queued | JobState::Running) && !job.claimable_state() {
            return Err(finished());
        }
        if let Some(meeting_id) = job.meeting_id() {
            match tx.load_meeting(&meeting_id) {
                Ok(meeting) if job.generation_published(&meeting) => return Err(finished()),
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        self.revoke_job(&mut job, GENERATION_CANCELLED)?;
        Ok(())
    }

    /// Cancels every translation job of `meeting` that has not finished
    /// (queued, running or still retryable), as [`Self::cancel_generation`]
    /// does for one: a holder's lease is fenced, so its publication finds the
    /// lease lost. Used when reprocessing takes over the transcript. Jobs
    /// that already published or finished are left as they are.
    fn cancel_meeting_translations_locked(
        &self,
        tx: &WriteTx<'_>,
        meeting: &MeetingId,
    ) -> Result<()> {
        for job in self.list(TRANSLATE_KIND)? {
            if job.meeting_id().as_ref() != Some(meeting) {
                continue;
            }
            let Some(run) = job.generation_run.as_deref() else {
                continue;
            };
            match self.cancel_generation_locked(tx, &job.id, run) {
                Ok(())
                | Err(Error::Service {
                    code: "generation_finished" | "generation_changed",
                    ..
                }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Revokes job `id` for good, under the queue lock: `failed` with
    /// [`REVOKED`], no attempts left and its lease token replaced, so a
    /// holder's heartbeat, commit and release all find the lease lost and
    /// no claim or scheduler runs it again; an explicit new request
    /// ([`Self::enqueue`]) still restarts it. The holder's PID stays, so
    /// [`Self::remove_revoked`] waits for that process to end. Returns
    /// whether a live process held it.
    pub fn revoke(
        &self,
        _tx: &mut WriteTx<'_>,
        id: &JobId,
        probe: &dyn ProcessProbe,
    ) -> Result<bool> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = match self.get(id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let held = self.holder(&job, probe, now()).running();
        self.revoke_job(&mut job, REVOKED)?;
        Ok(held)
    }

    fn revoke_job(&self, job: &mut Job, reason: &str) -> Result<()> {
        job.state = JobState::Failed;
        job.error = Some(reason.into());
        job.attempts = job.attempts.max(MAX_ATTEMPTS);
        job.not_before = None;
        job.dismissed_attempt = None;
        crate::cleanup::fence_lease(&mut job.lease);
        job.updated_at = now();
        self.write_job(job)
    }

    /// Moves the folder of job `id`, whose `job.json` cannot be read (see
    /// [`QueueSnapshot::invalid`]), whole into
    /// `.queue/`[`Self::QUARANTINE_DIR`]`/<id>-<unix ms>/`, under the queue
    /// lock: nothing in it is deleted, and the job can be requested again.
    /// Returns the new folder; `None` when the record reads fine (nothing
    /// to do) or the folder holds no record. A folder with a move journal
    /// (the user's only copy of a moved original) or non-metadata files
    /// stays and returns `already_exists`.
    pub fn quarantine_invalid(&self, _tx: &mut WriteTx<'_>, id: &JobId) -> Result<Option<PathBuf>> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        match self.get(id) {
            Ok(_) | Err(Error::NotFound(_)) => return Ok(None),
            Err(_) => {}
        }
        let dir = self.job_dir(id);
        if self.dir_holds_only_copy(&dir) {
            return Err(only_copy_error(id, &dir));
        }
        if dir_holds_non_metadata(&dir) {
            return Err(Error::AlreadyExists(format!(
                "Job {id} stays in place. Unlisted files in {} cannot be moved while job.json is unreadable.",
                dir.display()
            )));
        }
        let quarantine = self.dir.join(Self::QUARANTINE_DIR);
        fsutil::create_dir_durable(&quarantine)?;
        let target = quarantine.join(format!("{id}-{}", now().timestamp_millis()));
        crate::ledger::Store::library(&self.root).list_quarantined_job(&dir, &target)?;
        fs::rename(&dir, &target).map_err(|e| Error::io_at(&dir, e))?;
        fsutil::sync_dir(&self.dir)?;
        fsutil::sync_dir(&quarantine)?;
        Ok(Some(target))
    }

    /// The folders the queue writes atomically into: the queue folder and
    /// each job folder. Read only, no lock.
    pub fn temp_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut dirs = vec![self.dir.clone()];
        let entries = match fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(dirs),
            Err(e) => return Err(Error::io_at(&self.dir, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::io_at(&self.dir, e))?;
            if entry
                .file_type()
                .map_err(|e| Error::io_at(&entry.path(), e))?
                .is_dir()
                && let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| JobId::parse(n).ok())
            {
                dirs.push(self.job_dir(&id));
            }
        }
        crate::cleanup::StoreRoot::contained_dirs(&self.root, dirs)
    }

    /// Removes the temporary files interrupted atomic writes left in
    /// [`Self::temp_dirs`] ([`fsutil::sweep_orphan_temps`]), under the
    /// queue lock, never crossing symlinks. Returns how many were removed.
    pub fn sweep_orphan_temps(
        &self,
        _tx: &mut WriteTx<'_>,
        probe: &dyn ProcessProbe,
        min_age: Duration,
    ) -> Result<usize> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let Some(store) = crate::cleanup::StoreRoot::open(&self.root)? else {
            return Ok(0);
        };
        let mut removed = 0;
        for dir in self.temp_dirs()? {
            removed += store.sweep_orphan_temps_in(&dir, false, probe, min_age)?;
        }
        Ok(removed)
    }

    pub(crate) fn lock_for_maintenance(&self) -> Result<LockGuard> {
        self.lock(QueueLock::DEFAULT_WAIT)
    }

    /// Hands back job `id` whose holder the caller stopped on purpose (the
    /// daemon's planned shutdown of its own worker child), under the library
    /// and queue locks, without counting the stopped run as an attempt (a
    /// takeover of its lease would: [`Self::claim`]). Only that holder's
    /// lease is touched: it must carry `pid` and, when the caller read the
    /// lease while its child was still alive (so the PID could be nobody
    /// else's), `token`. Without a token the PID alone names the holder, so
    /// a live process with that PID (not stopped after all, or the PID
    /// reused) changes nothing ([`StoppedRelease::HolderAlive`]). A revoked
    /// lease, another holder's lease or none changes nothing either. An
    /// interactive run is failed for good ([`StoppedRelease::Interrupted`]),
    /// never offered to a worker. Call it once the holder was stopped and
    /// reaped: a holder still running finds its lease lost and commits
    /// nothing.
    pub fn release_stopped_holder(
        &self,
        tx: &mut WriteTx<'_>,
        id: &JobId,
        pid: u32,
        token: Option<&str>,
        probe: &dyn ProcessProbe,
    ) -> Result<StoppedRelease> {
        let _q = self.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = match self.get(id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(StoppedRelease::NotHeld),
            Err(e) => return Err(e),
        };
        if !tx.library().can_run_job(&job) {
            return Ok(StoppedRelease::NotHeld);
        }
        let Some(lease) = &job.lease else {
            return Ok(StoppedRelease::NotHeld);
        };
        if lease.pid != pid
            || lease.token == REVOKED_TOKEN
            || token.is_some_and(|t| t != lease.token)
        {
            return Ok(StoppedRelease::NotHeld);
        }
        let at = self.lease_now();
        if (token.is_none() && probe.is_alive(pid))
            || !self
                .holder(&job, probe, at)
                .clear_after_takeover(&mut job.lease)
        {
            return Ok(StoppedRelease::HolderAlive);
        }
        if job.is_interactive() && matches!(job.state, JobState::Running | JobState::Analyzed) {
            mark_interrupted(&mut job, at);
            self.write_job(&job)?;
            return Ok(StoppedRelease::Interrupted);
        }
        if job.state == JobState::Running {
            job.state = JobState::Queued;
        }
        job.updated_at = at;
        self.write_job(&job)?;
        Ok(StoppedRelease::Released)
    }

    /// `queue prune`: removes the folders of the finished jobs `criteria`
    /// selects, oldest first, up to its limit; with
    /// [`PruneCriteria::quarantine_invalid`], moves unreadable records into
    /// quarantine ([`Self::quarantine_invalid`], never deleted); removes
    /// empty folders without a record (an interrupted enqueue). Each folder
    /// is decided again under the queue lock just before it goes, inside the
    /// caller's library write, so a claim, request or commit in between
    /// keeps it. Never removed: a job a live holder has (or a revoked one
    /// whose holder may still write), one holding the user's only copy of a
    /// moved original, one with shared staged audio, a failed job that may still be retried or whose
    /// folder keeps other files, an unreadable record, a non-empty folder
    /// without one. Only explicit callers prune; reads never do.
    pub fn prune(
        &self,
        tx: &mut WriteTx<'_>,
        probe: &dyn ProcessProbe,
        criteria: &PruneCriteria,
    ) -> Result<PruneReport> {
        self.run_prune(probe, criteria, Some(tx))
    }

    /// What [`Self::prune`] would do now (`dry_run`): reads one snapshot,
    /// takes no lock and changes nothing.
    pub fn prune_plan(
        &self,
        probe: &dyn ProcessProbe,
        criteria: &PruneCriteria,
    ) -> Result<PruneReport> {
        self.run_prune(probe, criteria, None)
    }

    /// [`Self::prune`] with `tx`, else [`Self::prune_plan`].
    fn run_prune(
        &self,
        probe: &dyn ProcessProbe,
        criteria: &PruneCriteria,
        mut tx: Option<&mut WriteTx<'_>>,
    ) -> Result<PruneReport> {
        let snapshot = self.snapshot()?;
        let apply = tx.is_some();
        let mut report = PruneReport {
            dry_run: !apply,
            checked: snapshot.jobs.len(),
            ..PruneReport::default()
        };
        let mut budget = criteria.limit;
        // When `apply` is true, `LibraryLock` is already held so canonical
        // `meeting.json` files cannot change: preload references once before
        // taking `QueueLock` on any job.
        let preloaded = (apply && self.prune_needs_references(&snapshot, probe, criteria))
            .then(|| RecordingReferences::read(&self.root));
        let mut references = JobReferences::with_preloaded(&self.root, preloaded);
        let keep = |report: &mut PruneReport, id: &JobId, kind: Option<&str>, reason| {
            report.kept.push(KeptJob {
                id: id.clone(),
                kind: kind.map(str::to_owned),
                reason,
            });
        };

        for listed in &snapshot.jobs {
            let _q = if apply {
                Some(self.lock(QueueLock::DEFAULT_WAIT)?)
            } else {
                None
            };
            let fresh;
            let (job, at) = if apply {
                fresh = match self.get(&listed.id) {
                    Ok(job) => job,
                    // Removed meanwhile, or unreadable now (the next run
                    // reports it): nothing to remove.
                    Err(Error::NotFound(_) | Error::Schema(_)) => continue,
                    Err(e) => return Err(e),
                };
                (&fresh, now())
            } else {
                (listed, snapshot.at)
            };
            match self.prune_decision(job, at, probe, criteria) {
                PruneDecision::Skip => {}
                PruneDecision::Keep(reason) => {
                    keep(&mut report, &job.id, Some(job.kind.as_str()), reason);
                }
                PruneDecision::Remove => {
                    let dir = self.job_dir(&job.id);
                    if job_holds_legacy_files(job, &dir)? {
                        keep(
                            &mut report,
                            &job.id,
                            Some(job.kind.as_str()),
                            PruneKeep::LegacyAudio,
                        );
                        continue;
                    }
                    if dir_holds_non_metadata(&dir)
                        && let Some(protection) = references.protection(&dir)
                    {
                        keep(
                            &mut report,
                            &job.id,
                            Some(job.kind.as_str()),
                            protection.into(),
                        );
                        continue;
                    }
                    if budget == 0 {
                        report.remaining += 1;
                        continue;
                    }
                    let cleaned = clean_job_dir(job, &dir, apply)?;
                    if !cleaned.removed_dir {
                        keep(
                            &mut report,
                            &job.id,
                            Some(job.kind.as_str()),
                            PruneKeep::HoldsFiles,
                        );
                        continue;
                    }
                    budget -= 1;
                    report.removed.push(PrunedJob {
                        id: job.id.clone(),
                        kind: job.kind.clone(),
                        state: job.state,
                    });
                }
            }
        }

        for bad in &snapshot.invalid {
            let dir = self.job_dir(&bad.id);
            if self.dir_holds_only_copy(&dir) {
                keep(&mut report, &bad.id, None, PruneKeep::OnlyCopy);
                continue;
            }
            if !criteria.quarantine_invalid {
                keep(&mut report, &bad.id, None, PruneKeep::Unreadable);
                continue;
            }
            if dir_holds_non_metadata(&dir) {
                keep(&mut report, &bad.id, None, PruneKeep::HoldsFiles);
                continue;
            }
            if budget == 0 {
                report.remaining += 1;
                continue;
            }
            let moved = match tx.as_deref_mut() {
                None => true,
                Some(tx) => match self.quarantine_invalid(tx, &bad.id) {
                    Ok(target) => target.is_some(),
                    // A move journal appeared meanwhile.
                    Err(Error::AlreadyExists(_)) => {
                        keep(&mut report, &bad.id, None, PruneKeep::OnlyCopy);
                        false
                    }
                    Err(e) => return Err(e),
                },
            };
            if moved {
                budget -= 1;
                report.quarantined.push(bad.id.clone());
            }
        }

        for id in self.unrecorded_folders()? {
            let _q = if apply {
                Some(self.lock(QueueLock::DEFAULT_WAIT)?)
            } else {
                None
            };
            let dir = self.job_dir(&id);
            // Gone, or enqueued meanwhile (an enqueue writes the record
            // under the queue lock right after creating the folder).
            // A record that cannot be looked at counts as there.
            if !dir.is_dir() || crate::cleanup::present_or_unknown(&dir.join(JOB_JSON)) {
                continue;
            }
            if self.dir_holds_only_copy(&dir) {
                keep(&mut report, &id, None, PruneKeep::OnlyCopy);
                continue;
            }
            if !dir_is_empty(&dir)? {
                keep(&mut report, &id, None, PruneKeep::NoRecord);
                continue;
            }
            if budget == 0 {
                report.remaining += 1;
                continue;
            }
            if apply {
                match fs::remove_dir(&dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(Error::io_at(&dir, e)),
                }
            }
            budget -= 1;
            report.empty_folders += 1;
        }
        tracing::info!(
            dry_run = report.dry_run,
            removed = report.removed.len(),
            quarantined = report.quarantined.len(),
            empty_folders = report.empty_folders,
            kept = report.kept.len(),
            remaining = report.remaining,
            "queue prune"
        );
        Ok(report)
    }

    /// What [`Self::prune`] does with readable `job` at `at`.
    fn prune_decision(
        &self,
        job: &Job,
        at: DateTime<FixedOffset>,
        probe: &dyn ProcessProbe,
        criteria: &PruneCriteria,
    ) -> PruneDecision {
        // Reported whatever the criteria: the user's file is in there.
        if self.holds_only_copy(job) {
            return PruneDecision::Keep(PruneKeep::OnlyCopy);
        }
        if !criteria.kinds.is_empty() && !criteria.kinds.contains(&job.kind) {
            return PruneDecision::Skip;
        }
        let selected = match job.state {
            JobState::Done => criteria.done,
            JobState::Failed if failed_for_good(job) => criteria.failed,
            JobState::Failed if criteria.failed => {
                return PruneDecision::Keep(PruneKeep::Retryable);
            }
            _ => false,
        };
        if !selected {
            return PruneDecision::Skip;
        }
        // The holder rule of every cleanup (a fresh lease, or a live
        // process within the grace; a revoked one only the latter).
        if self.holder(job, probe, at).may_write() {
            return PruneDecision::Keep(if job.error.as_deref() == Some(REVOKED) {
                PruneKeep::RevokedHolder
            } else {
                PruneKeep::Held
            });
        }
        let min_age = TimeDelta::from_std(criteria.min_age).unwrap_or(TimeDelta::MAX);
        if at.signed_duration_since(job.updated_at) < min_age {
            return PruneDecision::Keep(PruneKeep::TooRecent);
        }
        if job.state == JobState::Failed && dir_holds_files(&self.job_dir(&job.id)) {
            return PruneDecision::Keep(PruneKeep::HoldsFiles);
        }
        if !job.recording_recovery.is_empty()
            || job.partial_rescue_saved_token.is_some()
            || job.error.as_deref().is_some_and(|error| {
                error.starts_with(crate::activity::RECORDING_UPGRADE_EDITS_AMBIGUOUS_CAUSE)
            })
        {
            return PruneDecision::Keep(PruneKeep::HoldsFiles);
        }
        PruneDecision::Remove
    }

    /// Job folders (named by a job ID) holding no `job.json`, sorted.
    fn unrecorded_folders(&self) -> Result<Vec<JobId>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::io_at(&self.dir, e)),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| Error::io_at(&self.dir, e))?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| JobId::parse(n).ok())
            else {
                continue;
            };
            if entry.path().is_dir()
                && !crate::cleanup::present_or_unknown(&entry.path().join(JOB_JSON))
            {
                out.push(id);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Whether job folder `dir` keeps the user's only copy of a moved
    /// original through its move journal or conflict
    /// ([`Self::only_copy_of`]). One that cannot be looked at counts as
    /// keeping it.
    fn dir_holds_only_copy(&self, dir: &Path) -> bool {
        self.dir_only_copy(dir).unwrap_or(true)
    }

    /// [`Self::dir_holds_only_copy`], with a failure to look as an error.
    fn dir_only_copy(&self, dir: &Path) -> Result<bool> {
        Ok(self.dir_only_copy_file(dir)?.is_some())
    }

    fn dir_only_copy_file(&self, dir: &Path) -> Result<Option<OnlyCopy>> {
        /// The files a move journal names (the pipeline owns its format).
        #[derive(Deserialize)]
        struct JournalFiles {
            staged: PathBuf,
            #[serde(default)]
            dest: Option<PathBuf>,
            #[serde(default)]
            state: Option<String>,
        }
        for name in [MOVE_JOURNAL, MOVE_CONFLICT] {
            let journal = dir.join(name);
            let Some(bytes) = crate::cleanup::read_if_present(&journal)? else {
                continue;
            };
            // inspected: a parse result; a journal that does not read may protect anything
            let Ok(files) = serde_json::from_slice::<JournalFiles>(&bytes) else {
                return Ok(Some(OnlyCopy::Journal(journal)));
            };
            let staged = in_job_dir(dir, files.staged);
            if crate::cleanup::present(&staged)? {
                return Ok(Some(OnlyCopy::File(staged)));
            }
            if let Some(dest) = files.dest {
                // Stored relative to the library; earlier builds absolute.
                let dest = self.root.join(dest);
                let unpublished = match dest.parent() {
                    Some(folder) => !crate::cleanup::present(&folder.join(paths::MEETING_JSON))?,
                    None => true,
                };
                // Until settlement, the published file may be the only copy too.
                if (files.state.as_deref() != Some("source_removed") || unpublished)
                    && crate::cleanup::present(&dest)?
                {
                    return Ok(Some(OnlyCopy::File(dest)));
                }
            }
        }
        Ok(None)
    }

    /// The user's only copy of a moved original `job`'s folder keeps: its
    /// kept file ([`Job::keeps`]) while that is there, else what its move
    /// journal or conflict protects ([`Self::only_copy_of`]). A file that
    /// cannot be looked at is an error.
    pub fn only_copy_of(&self, job: &Job) -> Result<Option<OnlyCopy>> {
        if let Some(kept) = &job.keeps
            && crate::cleanup::present(kept)?
        {
            return Ok(Some(OnlyCopy::File(kept.clone())));
        }
        self.dir_only_copy_file(&self.job_dir(&job.id))
    }

    /// Writes `job.json` durably.
    fn write_job(&self, job: &Job) -> Result<()> {
        self.store_job(job, true)
    }

    /// Writes `job.json` as compact JSON (a lease renewal rewrites it every
    /// interval), with the kept file relative to the job folder. `durable`:
    /// the replacement survives a power loss; lease renewals do without (the
    /// previous renewal is as good after a crash).
    fn store_job(&self, job: &Job, durable: bool) -> Result<()> {
        let dir = self.job_dir(&job.id);
        let path = dir.join(JOB_JSON);
        let stored;
        let job = match &job.keeps {
            Some(kept) => {
                let mut relative = job.clone();
                relative.keeps = Some(relative_to_job_dir(&dir, kept));
                stored = relative;
                &stored
            }
            None => job,
        };
        let mut bytes = serde_json::to_vec(job)
            .map_err(|e| Error::Internal(format!("serialising job {}: {e}", job.id)))?;
        bytes.push(b'\n');
        if durable {
            fsutil::write_atomic(&path, &bytes)
        } else {
            fsutil::write_atomic_volatile(&path, &bytes)
        }
    }

    /// Takes the queue lock (lease bookkeeping). Never take the library lock
    /// while holding it.
    fn lock(&self, wait: Duration) -> Result<LockGuard> {
        QueueLock::acquire(&self.root, wait)
    }
}

/// A `failed` job no claim takes again: no attempts left, an interrupted
/// interactive run, or revoked.
fn failed_for_good(job: &Job) -> bool {
    job.attempts >= MAX_ATTEMPTS || job.is_interactive() || job.error.as_deref() == Some(REVOKED)
}

/// Whether job folder `dir` keeps files besides its record (and that
/// record's atomic-write temporaries); an unreadable folder counts as
/// keeping some.
fn dir_holds_files(dir: &Path) -> bool {
    let Ok(mut entries) = fs::read_dir(dir) else {
        return true;
    };
    let record = |name: &str| {
        name == JOB_JSON || fsutil::atomic_temp_target(name).is_some_and(|(t, _)| t == JOB_JSON)
    };
    entries.any(|entry| match entry {
        Ok(e) => e.file_name().to_str().is_none_or(|name| !record(name)),
        Err(_) => true,
    })
}

fn is_job_metadata_name(name: &str) -> bool {
    matches!(
        name,
        crate::cleanup::JobArtifact::HINTS_FILE | crate::cleanup::JobArtifact::MEETING_ID_FILE
    )
}

fn matching_metadata_mark<'a>(
    job: &'a Job,
    name: &str,
    bytes: &[u8],
) -> Option<&'a crate::ledger::Mark> {
    [job.owned_files.get(name), job.pending_metadata.get(name)]
        .into_iter()
        .flatten()
        .find(|mark| mark.is_full_content() && mark.matches_bytes(bytes))
}

fn matching_metadata_file_mark<'a>(
    job: &'a Job,
    name: &str,
    path: &Path,
) -> Option<&'a crate::ledger::Mark> {
    [job.owned_files.get(name), job.pending_metadata.get(name)]
        .into_iter()
        .flatten()
        .find(|mark| mark.is_full_content() && mark.matches_file(path).unwrap_or(false))
}

fn check_metadata_write(
    path: &Path,
    job: &Job,
    name: &str,
    before: Option<&crate::ledger::Mark>,
) -> Result<Option<crate::ledger::Mark>> {
    if !crate::cleanup::present(path)? {
        if before.is_some() {
            return Err(crate::ledger::write_conflict(path));
        }
        return Ok(None);
    }
    if !crate::cleanup::regular_file(path)? {
        return Err(crate::ledger::write_conflict(path));
    }
    let Some(matched) = matching_metadata_file_mark(job, name, path).cloned() else {
        return Err(crate::ledger::write_conflict(path));
    };
    if before.is_some_and(|want| want != &matched) {
        return Err(crate::ledger::write_conflict(path));
    }
    Ok(Some(matched))
}

/// Whether job folder `dir` holds anything besides `job.json` (and its
/// atomic-write temps) and known non-audio regular metadata (`hints.json`,
/// `meeting-id`); an unreadable or symlinked folder counts as holding some.
fn dir_holds_non_metadata(dir: &Path) -> bool {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return true;
    }
    let Ok(mut entries) = fs::read_dir(dir) else {
        return true;
    };
    entries.any(|entry| match entry {
        Ok(e) => {
            let path = e.path();
            let Some(name) = e.file_name().to_str().map(str::to_owned) else {
                return true;
            };
            let known_meta = name == JOB_JSON
                || fsutil::atomic_temp_target(&name).is_some_and(|(t, _)| t == JOB_JSON)
                || is_job_metadata_name(&name);
            !known_meta || !matches!(crate::cleanup::regular_file(&path), Ok(true))
        }
        Err(_) => true,
    })
}

/// Whether folder `dir` has no entries.
fn dir_is_empty(dir: &Path) -> Result<bool> {
    match fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(e) => Err(Error::io_at(dir, e)),
    }
}

/// Result of cleaning a single job folder without recursive deletion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobDirCleanup {
    pub removed_dir: bool,
    pub left: Vec<PathBuf>,
}

pub(crate) enum JobChild<'a> {
    Record,
    /// Listed job metadata whose mark still matches.
    Metadata(&'a crate::ledger::Mark),
    /// A listed child whose mark matches, with the identity of the stage
    /// file this version created there when the job recorded one.
    Owned(
        &'a crate::ledger::Mark,
        Option<crate::cleanup::FileIdentity>,
    ),
    Kept(crate::cleanup::Left),
}

/// Whether `path` is explicitly protected by `job.recording_recovery` as a
/// retained recovery staging copy (never removed by normal queue cleanup,
/// pruning, or `Scope::Recording` retention).
pub fn job_protected_recovery_path(job: &Job, path: &Path) -> bool {
    job.recording_recovery.iter().any(|item| {
        item.reason == crate::cleanup::Left::UnverifiedStaging
            && (item.path == path || path.starts_with(&item.path))
    })
}

/// Classifies a direct child of a job folder for cleanup and removal plans.
pub(crate) fn inspect_job_child<'a>(job: Option<&'a Job>, path: &Path) -> Result<JobChild<'a>> {
    use crate::cleanup::{Left, regular_file};

    match path.file_name().and_then(|name| name.to_str()) {
        Some(JOB_JSON) if job.is_some() && regular_file(path)? => Ok(JobChild::Record),
        // Metadata is removable only as the job listed or prepared it: an
        // unlisted or changed `hints.json` or `meeting-id` stays like any
        // other file.
        name => {
            if let Some((job, meta_name)) = job.zip(name).filter(|(_, n)| is_job_metadata_name(n)) {
                if !job.owned_files.contains_key(meta_name)
                    && !job.pending_metadata.contains_key(meta_name)
                {
                    return Ok(JobChild::Kept(Left::Unlisted));
                }
                if !regular_file(path)? {
                    return Ok(JobChild::Kept(Left::Changed));
                }
                return Ok(match matching_metadata_file_mark(job, meta_name, path) {
                    Some(mark) => JobChild::Metadata(mark),
                    None => JobChild::Kept(Left::Changed),
                });
            }
            if job.is_some_and(|j| job_protected_recovery_path(j, path)) {
                return Ok(JobChild::Kept(Left::UnverifiedStaging));
            }
            let Some(expected) = job
                .zip(name)
                .and_then(|(job, name)| job.owned_files.get(name))
            else {
                return Ok(JobChild::Kept(Left::Unlisted));
            };
            if *expected == crate::ledger::Mark::UnfinishedStage {
                return Ok(JobChild::Kept(Left::UnverifiedStaging));
            }
            if !regular_file(path)? {
                return Ok(JobChild::Kept(Left::Changed));
            }
            // A stage with a recorded identity must still be that very file:
            // identical bytes restored under its name are not ours.
            let identity = job
                .zip(name)
                .and_then(|(job, name)| job.stage_ids.get(name).copied());
            let same_file = identity.is_none_or(|expected| {
                path.parent()
                    .and_then(|dir| crate::cleanup::FileIdentity::from_dir(dir).ok())
                    .zip(
                        fs::File::open(path)
                            .and_then(|file| crate::cleanup::FileIdentity::from_file(&file))
                            .ok(),
                    )
                    .is_some_and(|(dir_id, current)| current.matches_persisted(expected, dir_id))
            });
            if same_file && expected.matches_file(path).unwrap_or(false) {
                Ok(JobChild::Owned(expected, identity))
            } else {
                Ok(JobChild::Kept(Left::Changed))
            }
        }
    }
}

/// Removes only listed, marked child files (and known non-audio job metadata
/// once no unlisted files remain), then removes the empty folder. Unlisted or
/// modified entries stay in place and are returned in [`JobDirCleanup::left`].
pub fn clean_job_dir(job: &Job, dir: &Path, apply: bool) -> Result<JobDirCleanup> {
    let Some(store) = crate::cleanup::StoreRoot::open(dir)? else {
        return Ok(JobDirCleanup {
            removed_dir: true,
            left: Vec::new(),
        });
    };
    let mut job_record = None;
    let mut meta = Vec::new();
    let mut listed = Vec::new();
    let mut left = Vec::new();
    for entry in crate::cleanup::entries(dir)? {
        let path = entry.path();
        match inspect_job_child(Some(job), &path)? {
            JobChild::Record => job_record = Some(path),
            JobChild::Metadata(mark) => meta.push((path, mark)),
            JobChild::Owned(mark, identity) => listed.push((path, mark, identity)),
            JobChild::Kept(_) => left.push(path),
        }
    }
    if !apply {
        return Ok(JobDirCleanup {
            removed_dir: left.is_empty(),
            left,
        });
    }
    for (path, mark, identity) in listed {
        let removed = match identity {
            Some(identity) => store.remove_owned_file(&path, mark, identity),
            None => store.remove_file(&path, mark),
        };
        if !removed.unwrap_or(false) && crate::cleanup::present_or_unknown(&path) {
            left.push(path);
        }
    }
    if !left.is_empty() {
        return Ok(JobDirCleanup {
            removed_dir: false,
            left,
        });
    }
    for (path, mark) in meta {
        if !store.remove_file(&path, mark).unwrap_or(false)
            && crate::cleanup::present_or_unknown(&path)
        {
            left.push(path);
        }
    }
    if !left.is_empty() {
        return Ok(JobDirCleanup {
            removed_dir: false,
            left,
        });
    }
    if let Some(record) = job_record {
        store.remove_regular_file(&record)?;
    }
    match fs::remove_dir(dir) {
        Ok(()) => Ok(JobDirCleanup {
            removed_dir: true,
            left: Vec::new(),
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(JobDirCleanup {
            removed_dir: true,
            left: Vec::new(),
        }),
        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => Ok(JobDirCleanup {
            removed_dir: false,
            left: crate::cleanup::entries(dir)?
                .into_iter()
                .map(|entry| entry.path())
                .collect(),
        }),
        Err(e) => Err(Error::io_at(dir, e)),
    }
}

pub fn unlisted_files_reason(left: &[PathBuf]) -> String {
    let names: Vec<_> = left
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        })
        .collect();
    format!("Unlisted files were left in place: {}.", names.join(", "))
}

fn owned_child_name(dir: &Path, path: &Path) -> Result<String> {
    if !crate::cleanup::regular_file(path)? {
        return Err(Error::InvalidInput(format!(
            "not a regular file in job folder: {}",
            path.display()
        )));
    }
    direct_child_name(dir, path)
}

fn direct_child_name(dir: &Path, path: &Path) -> Result<String> {
    let rel = path.strip_prefix(dir).map_err(|_| {
        Error::InvalidInput(format!(
            "{} is not inside job folder {}",
            path.display(),
            dir.display()
        ))
    })?;
    let mut components = rel.components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(name)), None) => name
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::InvalidInput(format!("non-UTF-8 filename: {}", path.display()))),
        _ => Err(Error::InvalidInput(format!(
            "expected direct child of job folder: {}",
            path.display()
        ))),
    }
}

/// Removes a private encoder output folder (`.broscribe-out-audio.<token>.<ext>`)
/// left behind by a killed attempt, ONLY while:
/// 1. the folder itself still carries the exact persisted [`crate::cleanup::FileIdentity`]
///    created by that attempt (never a symlink or replacement directory), AND
/// 2. any child file inside it matches the **prior** persisted [`PrivateStageOutput`]
///    (exact `file_name`, persisted `FileIdentity`, and full-file content
///    [`crate::ledger::Mark::FullFile`]) recorded when the encoder published it
///    before crashing.
///
/// If no prior full-file proof was persisted (including sampled `Mark::File`
/// records), or if a child was replaced (even by a same-name regular file with
/// `nlink == 1` and identical bytes) or modified anywhere in place, or if any
/// unexpected child (including unproven encoder scratch) exists, nothing
/// unproven is removed and the reservation stays listed as `UnverifiedStaging`.
fn clear_killed_private_output(
    path: &Path,
    identity: crate::cleanup::FileIdentity,
    dir_id: Option<crate::cleanup::FileIdentity>,
    expected_out: &str,
    prior_output: Option<&PrivateStageOutput>,
) -> Result<bool> {
    let Some(dir_id) = dir_id else {
        return Ok(false);
    };
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(_) => return Ok(false),
    };
    if !meta.file_type().is_dir() {
        return Ok(false);
    }
    let Some(private_store) = (match crate::cleanup::StoreRoot::open(path) {
        Ok(store) => store,
        Err(_) => return Ok(false),
    }) else {
        return Ok(true);
    };
    let Ok(private_id) = private_store.identity() else {
        return Ok(false);
    };
    if !private_id.matches_persisted(identity, dir_id) {
        return Ok(false);
    }
    let entries = match crate::cleanup::entries(path) {
        Ok(entries) => entries,
        Err(_) => return Ok(false),
    };
    let mut kept_any = false;
    for entry in entries {
        let child_path = entry.path();
        let Ok(child_name) = entry.file_name().into_string() else {
            kept_any = true;
            continue;
        };
        let Some(proof) =
            prior_output.filter(|p| p.file_name == expected_out && p.file_name == child_name)
        else {
            kept_any = true;
            continue;
        };
        if !remove_proven_private_file(&private_store, &child_path, private_id, proof)? {
            kept_any = true;
        }
    }
    if kept_any {
        return Ok(false);
    }
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(_) => Ok(false),
    }
}

fn remove_proven_private_file(
    store: &crate::cleanup::StoreRoot,
    path: &Path,
    parent_id: crate::cleanup::FileIdentity,
    proof: &PrivateStageOutput,
) -> Result<bool> {
    if !proof.mark.is_full_file() {
        return Ok(false);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(_) => return Ok(false),
    };
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(_) => return Ok(false),
    };
    let Ok(current_id) = crate::cleanup::FileIdentity::from_file(&file) else {
        return Ok(false);
    };
    if !current_id.matches_persisted(proof.identity, parent_id) {
        return Ok(false);
    }
    drop(file);
    Ok(store
        .remove_owned_file(path, &proof.mark, proof.identity)
        .unwrap_or(false))
}

/// Returns the single proven private encoder output child `(child_path, mark)`
/// inside `dir` when `dir` is a `.broscribe-out-*` folder listed on `job` with
/// matching directory identity, prior full-file `PrivateStageOutput` proof,
/// matching file identity and full-file content, and no unexpected entries.
/// Used only by explicit user-authorized removals (`discard_session` /
/// `delete_meeting`), never on terminal failure cleanup.
pub(crate) fn proven_private_output_child<'a>(
    job: &'a Job,
    dir: &Path,
) -> Result<Option<(PathBuf, &'a crate::ledger::Mark)>> {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    let Some(expected_out) = crate::cleanup::JobArtifact::private_output_target(name) else {
        return Ok(None);
    };
    if job.owned_files.get(name) != Some(&crate::ledger::Mark::UnfinishedStage) {
        return Ok(None);
    }
    let Some(&expected_dir_id) = job.stage_ids.get(name) else {
        return Ok(None);
    };
    let Some(proof) = job
        .private_outputs
        .get(name)
        .filter(|p| p.file_name == expected_out && p.mark.is_full_file())
    else {
        return Ok(None);
    };
    let Some(job_dir) = dir.parent() else {
        return Ok(None);
    };
    let Ok(job_dir_id) = crate::cleanup::FileIdentity::from_dir(job_dir) else {
        return Ok(None);
    };
    if !matches!(fs::symlink_metadata(dir), Ok(meta) if meta.file_type().is_dir()) {
        return Ok(None);
    }
    let Ok(Some(private_store)) = crate::cleanup::StoreRoot::open(dir) else {
        return Ok(None);
    };
    let Ok(private_id) = private_store.identity() else {
        return Ok(None);
    };
    if !private_id.matches_persisted(expected_dir_id, job_dir_id) {
        return Ok(None);
    }
    let Ok(entries) = crate::cleanup::entries(dir) else {
        return Ok(None);
    };
    if entries.len() != 1 {
        return Ok(None);
    }
    let child_path = entries[0].path();
    let Ok(child_name) = entries[0].file_name().into_string() else {
        return Ok(None);
    };
    if child_name != proof.file_name {
        return Ok(None);
    }
    let Ok(Some((child_id, _))) = private_store.regular_file_info(&child_path) else {
        return Ok(None);
    };
    if !child_id.matches_persisted(proof.identity, private_id) {
        return Ok(None);
    }
    Ok(Some((child_path, &proof.mark)))
}

/// Returns the recorded mark of a protected sealed `JobArtifact::Audio` stage
/// inside a job folder only when the regular file still matches its persisted
/// stage identity (for explicit `discard_session` / `delete_meeting` plans;
/// `removal.marked_file_in` verifies the content mark under `StoreRoot`).
pub(crate) fn proven_protected_stage_mark<'a>(
    job: &'a Job,
    path: &Path,
) -> Result<Option<&'a crate::ledger::Mark>> {
    if !staged_audio_name(path) || !crate::cleanup::regular_file(path)? {
        return Ok(None);
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    let Some(mark) = job.owned_files.get(name).filter(|m| m.is_full_content()) else {
        return Ok(None);
    };
    let Some(&expected_id) = job.stage_ids.get(name) else {
        return Ok(None);
    };
    let same_file = path
        .parent()
        .and_then(|dir| crate::cleanup::FileIdentity::from_dir(dir).ok())
        .zip(
            fs::File::open(path)
                .and_then(|file| crate::cleanup::FileIdentity::from_file(&file))
                .ok(),
        )
        .is_some_and(|(dir_id, current)| current.matches_persisted(expected_id, dir_id));
    if !same_file {
        return Ok(None);
    }
    Ok(Some(mark))
}

/// Lists prior encoded staging copies (both `.broscribe-out-*` private folders
/// and sealed `audio.*.m4a` stages, excluding `exclude_current` when set) so a
/// recording attempt that cannot prove full source integrity can preserve them
/// in `job.recording_recovery` before publication or error exit.
pub fn existing_recovery_stages(
    job: &Job,
    dir: &Path,
    exclude_current: Option<&Path>,
) -> Result<Vec<crate::cleanup::LeftItem>> {
    let mut kept = Vec::new();
    for path in staged_copies(dir)? {
        if exclude_current.is_some_and(|current| current == path) {
            continue;
        }
        let is_private_dir = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(crate::cleanup::JobArtifact::private_output_target)
            .is_some();
        if is_private_dir {
            if let JobChild::Kept(reason) = inspect_job_child(Some(job), &path)? {
                kept.push(crate::cleanup::LeftItem { path, reason });
            }
        } else if staged_audio_name(&path)
            && matches!(fs::symlink_metadata(&path), Ok(m) if m.file_type().is_file())
        {
            kept.push(crate::cleanup::LeftItem {
                path,
                reason: crate::cleanup::Left::UnverifiedStaging,
            });
        }
    }
    Ok(kept)
}

fn only_copy_error(id: &JobId, dir: &Path) -> Error {
    Error::AlreadyExists(format!(
        "job {id} keeps the only copy of a moved file in {}; move it out of the \
         library folder first",
        dir.display()
    ))
}

/// What a job folder keeps that may be the user's only copy of a moved
/// original ([`Queue::only_copy_of`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnlyCopy {
    /// That file itself: once it is out of the library, nothing in the
    /// folder needs protecting.
    File(PathBuf),
    /// A move journal (or conflict) that does not read: what it protects
    /// cannot be told, so the whole folder is kept.
    Journal(PathBuf),
}

fn provisional_job_session_id(job: &Job) -> Option<&str> {
    let key_session = job
        .key
        .split_once('@')
        .map(|(session, _)| session)
        .filter(|s| !s.is_empty());
    job_session_id(job, key_session)
}

fn final_job_session_id(job: &Job) -> Option<&str> {
    job_session_id(job, (!job.key.is_empty()).then_some(job.key.as_str()))
}

// Legacy jobs may only name the session in one place. Never guess on a mismatch.
fn job_session_id<'a>(job: &'a Job, key_session: Option<&'a str>) -> Option<&'a str> {
    let input_session = job
        .input
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty());
    match (key_session, input_session) {
        (Some(k), Some(i)) if k != i => None,
        _ => key_session.or(input_session),
    }
}

/// Whether `job` was created by an older version of BroScribe and its folder
/// still holds files besides `job.json` (which may include staged audio
/// referenced by another meeting or library and must stay frozen).
pub fn job_holds_legacy_files(job: &Job, dir: &Path) -> Result<bool> {
    if job.owned_staging {
        return Ok(false);
    }
    for entry in crate::cleanup::entries(dir)? {
        if entry.file_name().to_str() != Some(JOB_JSON) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn staged_audio_name(path: &Path) -> bool {
    job_artifact(path) == Some(crate::cleanup::JobArtifact::Audio)
}

fn job_artifact(path: &Path) -> Option<crate::cleanup::JobArtifact> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(crate::cleanup::JobArtifact::classify)
}

/// Staged audio and unknown children, which can include older scratch
/// folders with interrupted encodings. Never descend into unknown folders.
pub(crate) fn staged_copies(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in crate::cleanup::entries(dir)? {
        let path = entry.path();
        if matches!(
            job_artifact(&path),
            None | Some(crate::cleanup::JobArtifact::Audio)
        ) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

/// Scratch still present after a successful save, for its Activity receipt.
pub fn unverified_staging(job: &Job, dir: &Path) -> Result<Vec<crate::cleanup::LeftItem>> {
    let mut left = Vec::new();
    for path in staged_copies(dir)? {
        if let JobChild::Kept(reason) = inspect_job_child(Some(job), &path)? {
            left.push(crate::cleanup::LeftItem { path, reason });
        }
    }
    Ok(left)
}

/// Reuses one recording reference scan for all the job folders in a pass.
struct JobReferences<'a> {
    root: &'a Path,
    references: Option<RecordingReferences>,
}

impl<'a> JobReferences<'a> {
    fn new(root: &'a Path) -> Self {
        Self::with_preloaded(root, None)
    }

    fn with_preloaded(root: &'a Path, references: Option<RecordingReferences>) -> Self {
        Self { root, references }
    }

    fn protection(&mut self, dir: &Path) -> Option<ReferenceProtection> {
        self.references
            .get_or_insert_with(|| RecordingReferences::read(self.root))
            .protection(dir, true)
    }
}

/// `path`, a file of the job folder `dir`, as stored: relative to `dir`, so
/// moving the library (and its queue) keeps pointing at it.
pub fn relative_to_job_dir(dir: &Path, path: &Path) -> PathBuf {
    match path.strip_prefix(dir) {
        Ok(rel) => rel.to_owned(),
        Err(_) => path
            .file_name()
            .map_or_else(|| path.to_owned(), PathBuf::from),
    }
}

/// A stored path of a file of the job folder `dir`, resolved. Earlier builds
/// stored absolute paths: one outside `dir` (the library was moved since) is
/// taken as the file of that name in `dir`, where such files always are.
pub fn in_job_dir(dir: &Path, stored: PathBuf) -> PathBuf {
    if stored.is_relative() {
        dir.join(stored)
    } else if stored.starts_with(dir) {
        stored
    } else {
        match stored.file_name() {
            Some(name) => dir.join(name),
            None => stored,
        }
    }
}

/// Whether `job` is `running` or `analyzed` under a crashed holder (past
/// the holder grace or dead) whose crashed run was its last attempt, or that is
/// interactive ([`Job::is_interactive`]): no claim will run it again.
fn exhausted(job: &Job, holder: crate::cleanup::Holder) -> bool {
    job.lease.is_some()
        && !holder.live()
        && matches!(job.state, JobState::Running | JobState::Analyzed)
        && (job.attempts.saturating_add(1) >= MAX_ATTEMPTS || job.is_interactive())
}

/// An interactive job's holder went away: failed for good, so no worker
/// runs it again (see [`Job::is_interactive`]).
fn mark_interrupted(job: &mut Job, at: DateTime<FixedOffset>) {
    job.state = JobState::Failed;
    job.error = Some(INTERRUPTED.into());
    job.attempts = job.attempts.max(MAX_ATTEMPTS);
    job.dismissed_attempt = None;
    job.updated_at = at;
}

fn reject_generic_vectors(kind: &str) -> Result<()> {
    if kind == VECTORS_KIND {
        return Err(Error::InvalidInput(
            "Search jobs require a revision and approval".into(),
        ));
    }
    Ok(())
}

fn bind_confirmation_revision(
    input: &mut serde_json::Value,
    revision: &crate::publication::TranscriptRevision,
) -> Result<()> {
    input["publication_revision"] = serde_json::to_value(revision)
        .map_err(|error| Error::Internal(format!("serialising confirmation revision: {error}")))?;
    Ok(())
}

/// A confirmation that can be dispatched again after a crash or queue outage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfirmationRequest {
    pub key: String,
    pub input: serde_json::Value,
    pub revision: crate::publication::TranscriptRevision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<String>,
}

impl ConfirmationRequest {
    pub fn new(
        tx: &WriteTx<'_>,
        key: String,
        mut input: serde_json::Value,
        revision: crate::publication::TranscriptRevision,
    ) -> Self {
        if let Some(approval) = &tx.learning_search_confirmation {
            input["search_confirmation"] = approval.clone().into();
        }
        Self {
            key,
            input,
            revision,
            profile: tx.library().job_profile().map(str::to_owned),
        }
    }

    /// Bind split or merge learning to the speakers whose audio it may use.
    /// These edits only fill free slots and cannot renew a removed sample.
    pub fn bind_speakers(
        self,
        meeting: &crate::schema::Meeting,
        speakers: impl IntoIterator<Item = crate::SpeakerId>,
    ) -> Result<Self> {
        let centroids = self.input.get("speakers").is_some();
        self.bind_voice(
            MergeVoiceFence::capture(meeting, speakers, centroids)?,
            true,
        )
    }

    /// A manual attribution belongs to the audio segment. Two corrected
    /// lines can join under one speaker without changing either decision.
    pub(crate) fn bind_lines(
        self,
        meeting: &crate::schema::Meeting,
        lines: &[crate::schema::UtterancePerson],
        preserve_samples: bool,
    ) -> Result<Self> {
        let mut fence = MergeVoiceFence::capture(meeting, [], false)?;
        fence.lines = lines
            .iter()
            .filter_map(|line| MergeVoiceFence::line_target(meeting, line))
            .collect();
        self.bind_voice(fence, preserve_samples)
    }

    fn bind_voice(mut self, fence: MergeVoiceFence, preserve_samples: bool) -> Result<Self> {
        self.input["preserve_existing_samples"] = preserve_samples.into();
        self.input["merge_voice_fence"] = serde_json::to_value(fence)
            .map_err(|error| Error::Internal(format!("serialising merge voice fence: {error}")))?;
        Ok(self)
    }

    /// Whether the request holds `person`'s ID anywhere.
    pub(crate) fn names(&self, person: &crate::PersonId) -> bool {
        self.input.to_string().contains(&format!("\"{person}\""))
    }

    /// Takes a forgotten person out; `false` when nothing is left to ask. A
    /// refresh of several voices goes on without theirs, which leaves with
    /// its fences: without them the worker would rebuild it.
    pub(crate) fn forget(&mut self, person: &crate::PersonId) -> bool {
        let person = person.as_str();
        if self.input["person_id"] == person {
            return false;
        }
        let mut theirs = Vec::new();
        for named in ["reconfirm_speakers", "forget_fences"] {
            if let Some(named) = self.input.get_mut(named).and_then(|v| v.as_object_mut()) {
                theirs.extend(
                    named
                        .iter()
                        .filter(|(_, name)| name[0] == person)
                        .map(|(speaker, _)| serde_json::Value::from(speaker.as_str())),
                );
                named.retain(|_, name| name[0] != person);
            }
        }
        if let Some(fences) = self
            .input
            .get_mut("person_forget_fences")
            .and_then(|v| v.as_object_mut())
        {
            fences.remove(person);
        }
        let Some(speakers) = self
            .input
            .get_mut("speakers")
            .and_then(|v| v.as_array_mut())
        else {
            return true;
        };
        speakers.retain(|speaker| !theirs.contains(speaker));
        !speakers.is_empty()
    }

    pub(crate) fn still_pending(
        &self,
        queue: &Queue,
        meeting: &crate::schema::Meeting,
    ) -> Result<bool> {
        if meeting.pending_confirmations.contains(self) {
            return Ok(true);
        }
        match queue.get(&JobId::for_key(CONFIRM_KIND, &self.key)) {
            Ok(job) => {
                Ok(job.claimable_state() && job.profile == self.profile && job.input == self.input)
            }
            Err(Error::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn is_current(&self, meeting: &crate::schema::Meeting) -> Result<bool> {
        if let Some(revision) = self.input["naming_revision"].as_str() {
            let id =
                crate::SpeakerId::parse(self.input["speaker_id"].as_str().unwrap_or_default())?;
            return Ok(meeting.speaker(id).is_some_and(|s| {
                s.assignment == crate::schema::Assignment::Confirmed
                    && s.named_person()
                        .is_some_and(|p| self.input["person_id"] == p.as_str())
            }) && matches_naming_revision(
                meeting,
                id,
                Some(revision),
                naming_conflicts(&self.input)?.as_ref(),
            )?);
        }
        let Some(value) = self.input.get("merge_voice_fence") else {
            return self.revision.matches(meeting);
        };
        let fence: MergeVoiceFence = serde_json::from_value(value.clone())
            .map_err(|error| Error::Internal(format!("reading merge voice fence: {error}")))?;
        if !fence.lines.is_empty() {
            let input: crate::ops::LineConfirmationInput =
                serde_json::from_value(self.input.clone()).map_err(|error| {
                    Error::Internal(format!("reading line confirmation: {error}"))
                })?;
            for line in &input.lines {
                if let Some(current) = fence.current_line(meeting, line)?
                    && !input.clean_ranges(meeting, current).is_empty()
                {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        for &speaker in fence.speakers.keys() {
            if fence.matches(meeting, speaker)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Audio and attribution fences for reversible transcript-merge learning.
/// Search and retention still require the full publication revision.
#[derive(Serialize, Deserialize)]
pub struct MergeVoiceFence {
    recording: String,
    speakers: BTreeMap<crate::SpeakerId, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unnamed_centroids: BTreeSet<crate::SpeakerId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    lines: BTreeSet<u32>,
}

impl MergeVoiceFence {
    fn capture(
        meeting: &crate::schema::Meeting,
        speakers: impl IntoIterator<Item = crate::SpeakerId>,
        centroids: bool,
    ) -> Result<Self> {
        let mut fence = Self {
            recording: Self::recording_revision(meeting)?,
            speakers: BTreeMap::new(),
            unnamed_centroids: BTreeSet::new(),
            lines: BTreeSet::new(),
        };
        for id in speakers {
            if centroids
                && meeting
                    .speaker(id)
                    .is_some_and(|s| s.named_person().is_none())
            {
                fence.unnamed_centroids.insert(id);
            }
            fence
                .speakers
                .insert(id, fence.speaker_revision(meeting, id)?);
        }
        Ok(fence)
    }

    pub fn matches(
        &self,
        meeting: &crate::schema::Meeting,
        speaker: crate::SpeakerId,
    ) -> Result<bool> {
        let Some(expected) = self.speakers.get(&speaker) else {
            return Ok(false);
        };
        Ok(meeting.speaker(speaker).is_some()
            && self.recording == Self::recording_revision(meeting)?
            && *expected == self.speaker_revision(meeting, speaker)?)
    }

    pub fn current_line<'a>(
        &self,
        meeting: &'a crate::schema::Meeting,
        line: &crate::schema::UtterancePerson,
    ) -> Result<Option<&'a crate::schema::UtterancePerson>> {
        let Some(current) = line.matching_attribution(&meeting.utterance_people) else {
            return Ok(None);
        };
        let Some(id) = Self::line_target(meeting, current) else {
            return Ok(None);
        };
        Ok(
            (self.lines.contains(&id) && self.recording == Self::recording_revision(meeting)?)
                .then_some(current),
        )
    }

    fn line_target(
        meeting: &crate::schema::Meeting,
        line: &crate::schema::UtterancePerson,
    ) -> Option<u32> {
        let fingerprint = crate::schema::SegmentFingerprint::from(line);
        meeting
            .segments
            .iter()
            .find(|segment| fingerprint.matches_segment(segment))
            .map(|segment| segment.id)
    }

    pub(crate) fn recording_revision(meeting: &crate::schema::Meeting) -> Result<String> {
        let recording = meeting
            .recording
            .as_ref()
            .map(|r| (r.state, &r.path, &r.sha256, &r.sources));
        crate::config::ProviderConsent::fingerprint(&(
            &meeting.id,
            &meeting.speaker_namespace,
            meeting.processing.status,
            &meeting.tracks,
            recording,
        ))
    }

    fn speaker_revision(
        &self,
        meeting: &crate::schema::Meeting,
        id: crate::SpeakerId,
    ) -> Result<String> {
        // A newly split voice may be named before the worker runs. An unnamed
        // centroid has no person to reconfirm. Bind its raw turns, and let the
        // worker recheck usable audio and forget fences at sampling and commit.
        let audio_only = self.unnamed_centroids.contains(&id);
        let belongs = |speaker| {
            if audio_only {
                speaker
            } else {
                crate::ops::effective_speaker(meeting, speaker)
            }
        };
        let shown = belongs(id);
        let mut segments: Vec<_> = meeting
            .segments
            .iter()
            .zip(crate::ops::effective_attribution(meeting))
            .collect();
        segments.sort_by(|(a, _), (b, _)| {
            a.track
                .cmp(&b.track)
                .then(a.start.total_cmp(&b.start))
                .then(a.id.cmp(&b.id))
        });
        let mut previous: Option<&crate::schema::Segment> = None;
        let mut relevant = Vec::new();
        for (segment, attribution) in segments {
            if segment.speaker.is_some_and(|raw| belongs(raw) == shown) {
                let joins_previous = previous.is_some_and(|p| {
                    p.track == segment.track
                        && p.speaker == segment.speaker
                        && p.speech_overlap.is_empty()
                });
                // Spelling and word alignment can change without moving any audio.
                relevant.push((
                    &segment.track,
                    segment.speaker,
                    segment.start.to_bits(),
                    segment.end.to_bits(),
                    &segment.speech_overlap,
                    (!audio_only).then_some(attribution),
                    joins_previous,
                ));
            }
            previous = Some(segment);
        }
        if audio_only {
            return crate::config::ProviderConsent::fingerprint(&relevant);
        }
        // A centroid refresh can finish before another learning request for
        // the same audio. It does not change the evidence for that request.
        let identity_and_turns = |id| {
            meeting.speaker(id).cloned().map(|mut speaker| {
                speaker.centroid = None;
                speaker
            })
        };
        // A regrouping elsewhere in the meeting cannot change this voice.
        let group = crate::ops::group_of(meeting, id);
        let related_pairs: Vec<_> = meeting
            .not_same
            .iter()
            .filter(|pair| {
                pair.iter()
                    .any(|&speaker| speaker == id || group.is_some_and(|g| g.contains(speaker)))
            })
            .collect();
        crate::config::ProviderConsent::fingerprint(&(
            group,
            related_pairs,
            meeting.speaker_forget_revisions.get(&id),
            identity_and_turns(id),
            (shown != id).then(|| identity_and_turns(shown)),
            relevant,
        ))
    }
}

/// Forgetting a different person on the same speaker does not change the
/// named person's forget fence. Bind session and live names to both scopes.
pub(crate) fn naming_revision(
    meeting: &crate::schema::Meeting,
    speaker: crate::SpeakerId,
) -> Result<String> {
    Ok(naming_scope(meeting, speaker, None)?.0)
}

fn naming_conflicts(input: &serde_json::Value) -> Result<Option<BTreeSet<usize>>> {
    serde_json::from_value(input["naming_conflicts"].clone()).map_err(|error| {
        Error::InvalidInput(format!("invalid speaker confirmation exclusions: {error}"))
    })
}

// Keep the original exclusions in the fingerprint. A new conflict narrows
// the grant at sampling and commit, without invalidating unrelated turns.
// Clearing an original conflict changes the fingerprint and requires a new
// decision. Live and older requests without an exclusion set match exactly.
fn naming_scope(
    meeting: &crate::schema::Meeting,
    speaker: crate::SpeakerId,
    original: Option<&BTreeSet<usize>>,
) -> Result<(String, BTreeSet<usize>)> {
    // A later split or merge supplies its own refresh. The explicit request
    // must not renew removals or evict samples for a different set of turns.
    let shown = crate::ops::effective_speaker(meeting, speaker);
    // Positions refer only to this speaker's ordered, fingerprinted turns.
    let mut conflicts = BTreeSet::new();
    let person = meeting.speaker(shown).and_then(|sp| sp.named_person());
    let turns: Vec<_> = meeting
        .segments
        .iter()
        .zip(crate::ops::effective_attribution(meeting))
        .filter(|(s, _)| {
            s.speaker
                .is_some_and(|id| crate::ops::effective_speaker(meeting, id) == shown)
        })
        .enumerate()
        .map(|(i, (s, attribution))| {
            let conflict = attribution.line_person().is_some_and(|p| Some(p) != person);
            if conflict {
                conflicts.insert(i);
            }
            (
                &s.track,
                s.speaker,
                s.start.to_bits(),
                s.end.to_bits(),
                &s.speech_overlap,
                conflict && original.is_none_or(|set| set.contains(&i)),
            )
        })
        .collect();
    let revision = crate::config::ProviderConsent::fingerprint(&(
        MergeVoiceFence::recording_revision(meeting)?,
        speaker,
        meeting.speaker_forget_revisions.get(&speaker),
        meeting
            .speaker(speaker)
            .and_then(|s| s.live_promotion.as_ref())
            .map(|p| p.at),
        shown,
        turns,
    ))?;
    Ok((revision, conflicts))
}

/// A legacy name cannot establish renewed consent after a local forget.
pub fn matches_naming_revision(
    meeting: &crate::schema::Meeting,
    speaker: crate::SpeakerId,
    revision: Option<&str>,
    conflicts: Option<&BTreeSet<usize>>,
) -> Result<bool> {
    match revision {
        Some(value) => Ok(value == naming_scope(meeting, speaker, conflicts)?.0),
        None => Ok(!meeting.speaker_forget_revisions.contains_key(&speaker)),
    }
}

/// Operation-scoped snapshot of claimable confirmation jobs runnable by `lib`,
/// grouped by `meeting_id` so multi-meeting history captures scan `.queue` once
/// instead of O(M * J).
pub(crate) struct ConfirmationSnapshot {
    by_meeting: HashMap<String, Vec<Job>>,
}

impl ConfirmationSnapshot {
    pub(crate) fn load(lib: &Library) -> Result<Self> {
        let mut by_meeting: HashMap<String, Vec<Job>> = HashMap::new();
        if let Some(queue) = Queue::open_existing(lib.root())? {
            for job in queue.list(CONFIRM_KIND)? {
                if !job.claimable_state() || !lib.can_run_job(&job) {
                    continue;
                }
                if let Some(mid) = job.input["meeting_id"].as_str() {
                    by_meeting.entry(mid.to_owned()).or_default().push(job);
                }
            }
        }
        Ok(Self { by_meeting })
    }
}

/// A pending refresh can carry a renewed confirmation through consecutive
/// edits only while its original speaker, audio and forget checks still hold.
pub(crate) fn pending_reconfirmation(
    lib: &Library,
    meeting: &crate::schema::Meeting,
    speaker: crate::SpeakerId,
    person: &crate::PersonId,
    forget: &str,
    model: &str,
) -> Result<bool> {
    pending_reconfirmation_in(lib, meeting, speaker, person, forget, model, None)
}

pub(crate) fn pending_reconfirmation_in(
    lib: &Library,
    meeting: &crate::schema::Meeting,
    speaker: crate::SpeakerId,
    person: &crate::PersonId,
    forget: &str,
    model: &str,
    snapshot: Option<&ConfirmationSnapshot>,
) -> Result<bool> {
    let matches = |input: &serde_json::Value| -> Result<bool> {
        if input["meeting_id"] != meeting.id.as_str() || input["model"] != model {
            return Ok(false);
        }
        if input.get("speakers").is_some() {
            let Ok(refresh) =
                serde_json::from_value::<crate::ops::SpeakerCentroidsInput>(input.clone())
            else {
                return Ok(false);
            };
            if refresh.speaker_namespace != meeting.speaker_namespace
                || !refresh.speakers.contains(&speaker)
                || refresh.speaker_forget_revisions.get(&speaker)
                    != meeting.speaker_forget_revisions.get(&speaker)
                || !refresh
                    .reconfirm_speakers
                    .get(&speaker)
                    .is_some_and(|(pid, stamp)| pid == person && stamp == forget)
            {
                return Ok(false);
            }
        } else if input.get("lines").is_some()
            || input["speaker_id"] != speaker.to_string()
            || input["person_id"] != person.as_str()
            || input["forget_fence"] != forget
        {
            return Ok(false);
        } else if input.get("merge_voice_fence").is_none() {
            // Use the same evidence as the worker for a pending first sample.
            // A spelling edit changes the publication, but not the voice.
            let Some(sp) = meeting.speaker(speaker) else {
                return Ok(false);
            };
            if sp.assignment != crate::schema::Assignment::Confirmed
                || sp.named_person() != Some(person)
                || match &sp.live_promotion {
                    Some(p) => {
                        input["live_promotion_at"] != serde_json::json!(p.at)
                            || input["live_speaker_namespace"] != meeting.speaker_namespace
                    }
                    None => input.get("live_promotion_at").is_some(),
                }
            {
                return Ok(false);
            }
            let naming = input["naming_revision"].as_str();
            let conflicts = naming_conflicts(input)?;
            if !matches_naming_revision(meeting, speaker, naming, conflicts.as_ref())? {
                return Ok(false);
            }
            if naming.is_some() {
                // A manual name that excluded speech can still learn its
                // eligible turns, but cannot grant a speaker-wide refresh
                // after a merge or split has changed those exclusions.
                return Ok(conflicts.is_none_or(|excluded| excluded.is_empty()));
            }
            // Older splits copied the current forget stamp without checking
            // for renewed consent. Their child cannot authorize itself or a merge.
            if forget != crate::live_identity::NEVER_FORGOTTEN {
                return Ok(false);
            }
            // Older requests have no independent recording and turn proof.
            let Ok(revision) = serde_json::from_value::<crate::publication::TranscriptRevision>(
                input["publication_revision"].clone(),
            ) else {
                return Ok(false);
            };
            return revision
                .retention_target()
                .map_or(Ok(false), |target| target.matches(meeting));
        }
        // Once a centroid is saved its child confirmation carries the same
        // authority until the recording, speaker, promotion or turns change.
        let Ok(fence) =
            serde_json::from_value::<MergeVoiceFence>(input["merge_voice_fence"].clone())
        else {
            return Ok(false);
        };
        fence.matches(meeting, speaker)
    };
    visit_pending_confirmations(lib, meeting, snapshot, |_, input| matches(input))
}

/// Keep the original key, publication and removal stamps for Undo. Changing
/// the speaker's turns alone can invalidate a pending explicit name.
pub(crate) fn displaced_manual_names_in(
    lib: &Library,
    before: &crate::schema::Meeting,
    after: &crate::schema::Meeting,
    model: &str,
    snapshot: Option<&ConfirmationSnapshot>,
) -> Result<Vec<ConfirmationRequest>> {
    let mut pending = Vec::new();
    visit_pending_confirmations(lib, before, snapshot, |key, input| {
        if input["meeting_id"] == before.id.as_str()
            && input["model"] == model
            && input["naming_revision"].is_string()
            && input.get("live_promotion_at").is_none()
            && let Some(speaker) = input["speaker_id"]
                .as_str()
                .and_then(|id| crate::SpeakerId::parse(id).ok())
            && let Some(sp) = before.speaker(speaker)
            && sp.live_promotion.is_none()
            && let Some(person) = sp.named_person()
            && let Some(request) = pending_request(lib, before, key, input)
            && request.is_current(before)?
            // Even a narrowing can suppress part of a pending name.
            // Undo must be able to resume that part after the worker finishes.
            && (!request.is_current(after)? || naming_revision(before, speaker)? != naming_revision(after, speaker)?)
            && input["forget_fence"] == crate::live_identity::forget_fence(lib, person.as_str())?
            && !pending.contains(&request)
        {
            pending.push(request);
        }
        Ok(false)
    })?;
    Ok(pending)
}

fn pending_request(
    lib: &Library,
    meeting: &crate::schema::Meeting,
    key: &str,
    input: &serde_json::Value,
) -> Option<ConfirmationRequest> {
    let revision: crate::publication::TranscriptRevision =
        serde_json::from_value(input["publication_revision"].clone()).ok()?;
    (revision.meeting() == &meeting.id).then(|| ConfirmationRequest {
        key: key.to_owned(),
        input: input.clone(),
        revision,
        profile: lib.job_profile().map(str::to_owned),
    })
}

/// Only resume the displaced line of an explicit batch, with its original
/// authorization. A subset needs its own key while the batch is still queued.
pub(crate) fn pending_line_request(
    lib: &Library,
    meeting: &crate::schema::Meeting,
    key: &str,
    input: &serde_json::Value,
    line: &crate::schema::UtterancePerson,
) -> Option<ConfirmationRequest> {
    if input["preserve_existing_samples"] != false {
        return None;
    }
    let mut request = pending_request(lib, meeting, key, input)?;
    if input["lines"].as_array()?.len() > 1 {
        request.key = format!("{}/line/{:032x}", meeting.id, rand::random::<u128>());
        request.input["lines"] = serde_json::json!([line]);
    }
    Some(request)
}

/// Visit durable and queued work for this profile until the callback returns true.
fn visit_pending_confirmations(
    lib: &Library,
    meeting: &crate::schema::Meeting,
    snapshot: Option<&ConfirmationSnapshot>,
    mut matches: impl FnMut(&str, &serde_json::Value) -> Result<bool>,
) -> Result<bool> {
    for request in &meeting.pending_confirmations {
        if request.profile.as_deref() == lib.job_profile() && matches(&request.key, &request.input)?
        {
            return Ok(true);
        }
    }
    if let Some(snapshot) = snapshot {
        if let Some(jobs) = snapshot.by_meeting.get(meeting.id.as_str()) {
            for job in jobs {
                if matches(&job.key, &job.input)? {
                    return Ok(true);
                }
            }
        }
        return Ok(false);
    }
    if let Some(queue) = Queue::open_existing(lib.root())? {
        for job in queue.list(CONFIRM_KIND)? {
            if job.input["meeting_id"] == meeting.id.as_str()
                && job.claimable_state()
                && lib.can_run_job(&job)
                && matches(&job.key, &job.input)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Only carry pending permission for the exact lines the worker could still
/// learn. A renewal on one line cannot authorize another old attribution.
pub(crate) fn pending_line_confirmations(
    lib: &Library,
    meeting: &crate::schema::Meeting,
    model: &str,
) -> Result<Vec<crate::schema::UtterancePerson>> {
    let mut pending = Vec::new();
    visit_pending_lines_in(lib, meeting, model, None, |line, _, _| {
        pending.push(line.clone())
    })?;
    Ok(pending)
}

pub(crate) fn visit_pending_lines_in(
    lib: &Library,
    meeting: &crate::schema::Meeting,
    model: &str,
    snapshot: Option<&ConfirmationSnapshot>,
    mut visit: impl FnMut(&crate::schema::UtterancePerson, &str, &serde_json::Value),
) -> Result<()> {
    visit_pending_confirmations(lib, meeting, snapshot, |key, input| {
        if input.get("lines").is_none() {
            return Ok(false);
        }
        let Ok(fence) =
            serde_json::from_value::<MergeVoiceFence>(input["merge_voice_fence"].clone())
        else {
            return Ok(false);
        };
        let Ok(request) =
            serde_json::from_value::<crate::ops::LineConfirmationInput>(input.clone())
        else {
            return Ok(false);
        };
        if request.meeting_id != meeting.id
            || request.model != model
            || request.speaker_namespace != meeting.speaker_namespace
            || request.forget_fence
                != crate::live_identity::forget_fence(lib, request.person_id.as_str())?
        {
            return Ok(false);
        }
        for line in &request.lines {
            if let Some(current) = fence.current_line(meeting, line)?
                && !request.clean_ranges(meeting, current).is_empty()
            {
                visit(current, key, input);
            }
        }
        Ok(false)
    })?;
    Ok(())
}

/// The meeting is the durable source until every matching request has reached the queue.
pub fn dispatch_confirmations(
    tx: &mut WriteTx<'_>,
    meeting: &mut crate::schema::Meeting,
) -> Result<()> {
    if meeting.pending_confirmations.is_empty() {
        return Ok(());
    }
    let mut remaining = Vec::new();
    let mut first_error = None;
    let queue = Queue::open(tx.root())?;
    for request in &meeting.pending_confirmations {
        if !request.is_current(meeting)? {
            continue;
        }
        if request.profile.as_deref() != tx.library().job_profile() {
            remaining.push(request.clone());
            continue;
        }
        let mut input = request.input.clone();
        bind_confirmation_revision(&mut input, &request.revision)?;
        if let Err(error) = queue.enqueue(tx, CONFIRM_KIND, &request.key, input) {
            remaining.push(request.clone());
            first_error.get_or_insert(error);
        }
    }
    if remaining != meeting.pending_confirmations {
        let pending = std::mem::replace(&mut meeting.pending_confirmations, remaining);
        if let Err(error) = tx.save_confirmation_queue(meeting) {
            meeting.pending_confirmations = pending;
            return Err(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Keep the narrower Search authorization when requests share a meeting.
pub fn request_vectors(
    tx: &mut WriteTx<'_>,
    meeting: &MeetingId,
    expected: Option<&str>,
) -> Result<JobId> {
    let revision = crate::index::Index::open_readonly(tx.root())?.window_revision(meeting)?;
    request_vector_refresh(tx, meeting, expected, None, revision.as_deref(), None)
}

/// Bind a Search request to the exact transcript being published.
pub fn request_vectors_for_publication(
    tx: &mut WriteTx<'_>,
    revision: &crate::publication::TranscriptRevision,
    expected: Option<&str>,
) -> Result<JobId> {
    request_vector_refresh(
        tx,
        revision.meeting(),
        expected,
        None,
        Some(revision.windows()),
        Some(revision),
    )
}

/// A new model selection replaces older role-only work while preserving
/// approvals attached to specific transcript changes.
pub fn request_role_vectors(
    tx: &mut WriteTx<'_>,
    meeting: &MeetingId,
    expected: &str,
    model: &str,
) -> Result<JobId> {
    let revision = crate::index::Index::open_readonly(tx.root())?.window_revision(meeting)?;
    request_vector_refresh(
        tx,
        meeting,
        Some(expected),
        Some(model),
        revision.as_deref(),
        None,
    )
}

fn request_vector_refresh(
    tx: &mut WriteTx<'_>,
    meeting: &MeetingId,
    expected: Option<&str>,
    selected_model: Option<&str>,
    revision: Option<&str>,
    publication: Option<&crate::publication::TranscriptRevision>,
) -> Result<JobId> {
    let queue = Queue::open(tx.root())?;
    let job = queue.request_with_input(tx, VECTORS_KIND, meeting.as_str(), |existing| {
        let prior = existing.filter(|job| {
            matches!(job.state, JobState::Queued | JobState::Running)
                || (job.state == JobState::Failed
                    && (job.attempts < MAX_ATTEMPTS || expected.is_none()))
                || (job.state == JobState::Done && expected.is_none())
        });
        let prior_confirmation = prior.and_then(|job| job.input["search_confirmation"].as_str());
        let prior_role_only = prior.is_some_and(|job| job.input["search_role_only"] == true);
        let role_only = if expected.is_none() {
            prior_role_only
        } else {
            selected_model.is_some() && (prior_confirmation.is_none() || prior_role_only)
        };
        // Conflicting transcript-specific confirmations permit local
        // inference only. A model selection can supersede its own work.
        let approved = match (prior_confirmation, expected) {
            (_, Some(expected)) if role_only => Some(expected),
            (Some(prior), Some(expected)) if prior != expected => Some(""),
            (prior, expected) => prior.or(expected),
        };
        let mut input = serde_json::json!({ "meeting_id": meeting, "search_revision": revision });
        if let Some(publication) = publication {
            input["publication_revision"] = serde_json::to_value(publication)
                .map_err(|e| Error::Internal(format!("serialising Search publication: {e}")))?;
        } else if selected_model.is_none()
            && expected.is_none()
            && let Some(bound) = prior.and_then(|job| job.input.get("publication_revision"))
        {
            // An unconfirmed refresh cannot reuse a publication's approval
            // for a different transcript.
            input["publication_revision"] = bound.clone();
        }
        if let Some(model) =
            selected_model.or_else(|| prior.and_then(|job| job.input["search_model"].as_str()))
        {
            input["search_model"] = model.into();
        }
        if let Some(approved) = approved {
            input["search_confirmation"] = approved.into();
        }
        if role_only {
            input["search_role_only"] = true.into();
        }
        Ok(input)
    })?;
    Ok(job.id)
}

/// Narrows an existing refresh before a job publishes a revised transcript.
pub fn narrow_pending_vectors(
    tx: &mut WriteTx<'_>,
    revision: &crate::publication::TranscriptRevision,
    expected: &str,
) -> Result<()> {
    let queue = Queue::open(tx.root())?;
    match queue.get(&JobId::for_key(VECTORS_KIND, revision.meeting().as_str())) {
        Ok(job) if job.claimable_state() => {
            request_vectors_for_publication(tx, revision, Some(expected))?;
            Ok(())
        }
        Ok(_) | Err(Error::NotFound(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether `job`'s kind, key or input name `meeting` (its ID, recording
/// session, a recording hash or its manifest source ID): for listing a
/// meeting's jobs only. A cleanup never leaves a job out on this answer: it
/// asks [`Job::owner`], whose "unknown" counts as the meeting's.
pub fn job_refers_to(job: &Job, meeting: &crate::schema::Meeting) -> bool {
    job.owner(&CleanupTarget::Meeting(meeting)).names_target()
}

impl Job {
    /// Whose the job is for a cleanup of `target`
    /// ([`crate::cleanup::job_owner`], the one rule).
    pub fn owner(&self, target: &CleanupTarget<'_>) -> crate::cleanup::Ownership {
        crate::cleanup::job_owner(&self.kind, &self.key, &self.input, target)
    }
}

pub use crate::cleanup::CleanupTarget;

fn recording_journal<'a>(
    kind: &str,
    key: &str,
    input: &'a serde_json::Value,
    session: &str,
) -> Option<&'a Path> {
    let key = match kind {
        RECORD_FINAL_KIND => key,
        RECORD_PROVISIONAL_KIND => key.split_once('@')?.0,
        _ => return None,
    };
    let dir = Path::new(input.get("journal_dir")?.as_str()?);
    (key == session
        && input.get("session_id")?.as_str()? == session
        && dir.is_absolute()
        && dir.file_name()? == session)
        .then_some(dir)
}

fn require_job_profile(lib: &Library, job: &Job) -> Result<()> {
    if lib.can_run_job(job) {
        Ok(())
    } else {
        Err(Error::LibraryBusy(format!(
            "{} belongs to another or unknown profile",
            job.id
        )))
    }
}

fn busy_error(kind: &str, key: &str) -> Error {
    let what = match kind {
        ENRICH_KIND => "an enrichment of this meeting".to_owned(),
        TEMPLATE_KIND => "this template for this meeting".to_owned(),
        TRANSLATE_KIND => "a translation of this meeting into this language".to_owned(),
        other => format!("a {other} job for it"),
    };
    Error::LibraryBusy(format!(
        "{key} ({what} is queued or running; try again when it ends)"
    ))
}

fn new_token() -> String {
    format!(
        "{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    )
}

/// What a heartbeat renewal found.
enum Renewal {
    Renewed,
    Lost,
}

/// A held lease. A heartbeat thread renews it until the handle is dropped or
/// released. Dropping the handle stops the heartbeat but leaves the lease in
/// `job.json`, where it goes stale after three intervals; call
/// [`LeaseHandle::release`] to hand the job back at once.
///
/// Dropping joins the heartbeat thread, which may be waiting up to one
/// interval for the queue lock.
pub struct LeaseHandle {
    queue: Queue,
    /// The record as the claim wrote it, under the queue lock.
    job: Job,
    token: String,
    progress: Arc<Progress>,
    lost: Arc<AtomicBool>,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

/// Receives each whole percent right after a heartbeat stored it.
pub type StoredPercents = Arc<Sender<u8>>;

/// What a run measured, shared with its heartbeat.
#[derive(Default)]
struct Progress {
    /// See [`LeaseHandle::advance`]; 0 until something is measured.
    percent: AtomicU8,
    listener: OnceLock<Weak<Sender<u8>>>,
}

enum FailureBudget {
    Count,
    Preserve,
    Exhaust,
}

impl LeaseHandle {
    fn start(queue: Queue, job: Job, token: String) -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Progress::default());
        let (stop, stopped) = mpsc::channel::<()>();
        let interval = queue.heartbeat;
        // Waiting longer than one interval for the lock would only delay the
        // next attempt; a busy lock is retried on the next tick.
        let thread = {
            let queue = queue.clone();
            let id = job.id.clone();
            let token = token.clone();
            let lost = Arc::clone(&lost);
            let progress = Arc::clone(&progress);
            std::thread::Builder::new()
                .name(format!("lease-{id}"))
                .spawn(move || {
                    loop {
                        match stopped.recv_timeout(interval) {
                            Err(RecvTimeoutError::Timeout) => {}
                            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                        }
                        match renew(&queue, interval, &id, &token, &progress) {
                            Ok(Renewal::Renewed) => {}
                            Ok(Renewal::Lost) => {
                                lost.store(true, Ordering::SeqCst);
                                return;
                            }
                            // Lock busy or a transient I/O error: retry next tick.
                            Err(_) => {}
                        }
                    }
                })
        };
        let thread = match thread {
            Ok(t) => Some(t),
            // Without a heartbeat the lease would go stale under the caller;
            // report it as lost so `commit` refuses instead of racing.
            Err(_) => {
                lost.store(true, Ordering::SeqCst);
                None
            }
        };
        Self {
            queue,
            job,
            token,
            progress,
            lost,
            stop: Some(stop),
            thread,
        }
    }

    pub fn id(&self) -> &JobId {
        &self.job.id
    }

    /// The job exactly as this claim wrote it under the queue lock: its
    /// kind, key and input as of the claim, its state and attempts after
    /// the claim's takeover accounting, and this handle's lease. Never read
    /// again: run this input, not a record read before the claim. Requests
    /// written since reach the holder through [`Self::update_in`].
    pub fn claimed_job(&self) -> &Job {
        &self.job
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn job_dir(&self) -> PathBuf {
        self.queue.job_dir(&self.job.id)
    }

    /// Raises this run's whole percent; the next heartbeat stores it with the
    /// lease. False when it is no higher or the lease is lost.
    pub fn advance(&self, percent: u8) -> bool {
        !self.is_lost() && self.progress.percent.fetch_max(percent, Ordering::SeqCst) < percent
    }

    /// Sends the percents this run stores to `listener` while it lives.
    pub fn report_to(&self, listener: &StoredPercents) {
        let _ = self.progress.listener.set(Arc::downgrade(listener));
    }

    /// [`Queue::read_metadata`] for this job.
    pub fn read_metadata(&self, name: &str) -> Result<Option<(Vec<u8>, crate::ledger::Mark)>> {
        self.queue.read_metadata(&self.job.id, name)
    }

    /// [`Queue::write_metadata`] for this job, refused with `lease_lost`
    /// when this handle no longer owns the job's lease.
    pub fn write_metadata(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if self.is_lost() {
            return Err(self.lost_error());
        }
        let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
        let dir = self
            .queue
            .check_job_record_for_metadata(&self.job.id, name)?;
        let mut job = self.held_job()?;
        self.queue
            .store_metadata_locked(&mut job, &dir, name, None, bytes)
    }

    /// Stamps the job with this attempt as the one starting a Move, refused
    /// while the folder holds a Move journal or receipt to settle first.
    pub fn begin_move(&self, lib: &Library) -> Result<()> {
        let dir = self.job_dir();
        self.update_job(lib, |job| {
            if [MOVE_JOURNAL, MOVE_CONFLICT]
                .iter()
                .any(|name| crate::cleanup::present_or_unknown(&dir.join(name)))
            {
                return Err(Error::AlreadyExists(format!(
                    "job {} holds an unsettled move; it is recovered before another starts",
                    job.id
                )));
            }
            job.move_attempt = Some(self.token.clone());
            Ok(())
        })
    }

    /// Persists an attempt's scratch name before its exclusive creation.
    /// A reservation is never proof that the file at the name is ours.
    pub fn reserve_stage(&self, lib: &Library, path: &Path) -> Result<()> {
        self.write_stage_mark(lib, path, crate::ledger::Mark::UnfinishedStage)
    }

    /// Binds an exclusively created stage to the bytes its writer produced.
    pub fn finish_stage(
        &self,
        lib: &Library,
        path: &Path,
        mark: crate::ledger::Mark,
    ) -> Result<()> {
        self.write_stage_mark(lib, path, mark)
    }

    /// Records the identity of the file this attempt has just created
    /// exclusively at its reserved stage name, before writing into it.
    pub fn created_stage(
        &self,
        lib: &Library,
        path: &Path,
        identity: crate::cleanup::FileIdentity,
    ) -> Result<()> {
        let name = direct_child_name(&self.job_dir(), path)?;
        self.update_job(lib, |job| {
            if job.owned_files.get(&name) != Some(&crate::ledger::Mark::UnfinishedStage) {
                return Err(Error::InvalidInput(format!(
                    "no stage reservation for {}",
                    path.display()
                )));
            }
            job.stage_ids.insert(name, identity);
            Ok(())
        })
    }

    /// Returns a lightweight recorder bound to this attempt's lease so
    /// encoder output publication can persist the real child file's identity
    /// and content mark before `encode()` returns.
    pub fn stage_recorder(&self) -> StageRecorder {
        StageRecorder {
            queue: self.queue.clone(),
            job_id: self.job.id.clone(),
            token: self.token.clone(),
        }
    }

    /// Forgets this attempt's reservation once nothing is at the name (a
    /// private output folder removed empty).
    pub fn drop_stage(&self, lib: &Library, path: &Path) -> Result<()> {
        let name = direct_child_name(&self.job_dir(), path)?;
        self.update_job(lib, |job| {
            if job.owned_files.get(&name) == Some(&crate::ledger::Mark::UnfinishedStage)
                && !crate::cleanup::present(path)?
            {
                job.owned_files.remove(&name);
                job.stage_ids.remove(&name);
                job.private_outputs.remove(&name);
            }
            Ok(())
        })
    }

    /// Removes each stage an earlier attempt created but never marked (a
    /// copy or private encoder output killed part-way) while its name still
    /// holds the exact file (and for a private output folder, exact directory
    /// AND prior persisted child file identity and full-file content mark)
    /// that attempt created. Any unproven entry, replacement, unreadable
    /// private folder or extra file stays listed as unverified staging.
    pub fn clear_killed_stages(&self, lib: &Library) -> Result<()> {
        self.clear_killed_stages_inner(lib, true)
    }

    /// Like [`Self::clear_killed_stages`], but preserves any killed private
    /// encoder output folders (`.broscribe-out-*`) so the caller never deletes
    /// the last intact encoded copy before confirming source completeness or
    /// publishing an equivalent verified replacement.
    pub fn clear_killed_non_private_stages(&self, lib: &Library) -> Result<()> {
        self.clear_killed_stages_inner(lib, false)
    }

    fn clear_killed_stages_inner(&self, lib: &Library, include_private: bool) -> Result<()> {
        use crate::ledger::Mark;
        let dir = self.job_dir();
        self.update_job(lib, |job| {
            let killed: Vec<_> = job
                .stage_ids
                .iter()
                .filter(|(name, _)| {
                    job.owned_files.get(*name) == Some(&Mark::UnfinishedStage)
                        && (include_private
                            || crate::cleanup::JobArtifact::private_output_target(name).is_none())
                })
                .map(|(name, id)| (name.clone(), *id))
                .collect();
            if killed.is_empty() {
                return Ok(());
            }
            let store = crate::cleanup::StoreRoot::open(&dir)?;
            let dir_id = store.as_ref().and_then(|store| store.identity().ok());
            for (name, identity) in killed {
                let path = dir.join(&name);
                let gone = if let Some(expected_out) =
                    crate::cleanup::JobArtifact::private_output_target(&name)
                {
                    clear_killed_private_output(
                        &path,
                        identity,
                        dir_id,
                        expected_out,
                        job.private_outputs.get(&name),
                    )?
                } else {
                    match fs::File::open(&path) {
                        Err(e) if e.kind() == ErrorKind::NotFound => true,
                        Err(_) => false,
                        Ok(mut file) => {
                            dir_id.is_some_and(|dir_id| {
                                crate::cleanup::FileIdentity::from_file(&file).is_ok_and(
                                    |current| current.matches_persisted(identity, dir_id),
                                )
                            }) && store.as_ref().is_some_and(|store| {
                                crate::ledger::handle_mark(&path, &mut file)
                                    .and_then(|m| store.remove_owned_file(&path, &m, identity))
                                    .unwrap_or(false)
                            })
                        }
                    }
                };
                if gone {
                    job.owned_files.remove(&name);
                    job.stage_ids.remove(&name);
                    job.private_outputs.remove(&name);
                    job.recording_recovery.retain(|item| item.path != path);
                }
            }
            Ok(())
        })
    }

    /// Removes sealed staging copies (`audio.*.m4a`) from prior attempts once
    /// a canonical publication from a positively verified complete source has
    /// succeeded. Requires both full-content mark (`Mark::is_full_content`)
    /// and persisted file identity (`stage_ids`); legacy sampled >2 MiB marks,
    /// modified files, and unproven replacements stay in place and remain
    /// reported in `job.recording_recovery`.
    pub fn clear_verified_stages(&self, lib: &Library) -> Result<()> {
        let dir = self.job_dir();
        self.update_job(lib, |job| {
            let sealed: Vec<_> = job
                .stage_ids
                .iter()
                .filter_map(|(name, &id)| {
                    let path = dir.join(name);
                    if !staged_audio_name(&path) {
                        return None;
                    }
                    let mark = job.owned_files.get(name)?;
                    mark.is_full_content()
                        .then(|| (name.clone(), id, mark.clone()))
                })
                .collect();
            if sealed.is_empty() {
                return Ok(());
            }
            let store = crate::cleanup::StoreRoot::open(&dir)?;
            for (name, identity, mark) in sealed {
                let path = dir.join(&name);
                let gone = if !crate::cleanup::present(&path)? {
                    true
                } else {
                    store.as_ref().is_some_and(|store| {
                        store
                            .remove_owned_file(&path, &mark, identity)
                            .unwrap_or(false)
                    })
                };
                if gone {
                    job.owned_files.remove(&name);
                    job.stage_ids.remove(&name);
                    job.recording_recovery.retain(|item| item.path != path);
                }
            }
            Ok(())
        })
    }

    /// Updates this job's record under the library and queue locks while
    /// this handle still holds the lease.
    fn update_job(&self, lib: &Library, f: impl FnOnce(&mut Job) -> Result<()>) -> Result<()> {
        lib.write(|_| {
            let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
            let mut job = self.queue.get(&self.job.id)?;
            if job.lease.as_ref().map(|l| l.token.as_str()) != Some(self.token.as_str()) {
                return Err(Error::LeaseLost(format!("job {}", self.job.id)));
            }
            f(&mut job)?;
            self.queue.write_job(&job)
        })
    }

    fn write_stage_mark(
        &self,
        lib: &Library,
        path: &Path,
        mark: crate::ledger::Mark,
    ) -> Result<()> {
        use crate::ledger::Mark;
        let name = direct_child_name(&self.job_dir(), path)?;
        self.update_job(lib, |job| {
            if mark == Mark::UnfinishedStage {
                if crate::cleanup::present(path)? {
                    return Err(Error::AlreadyExists(path.display().to_string()));
                }
            } else if !mark.is_file() || job.owned_files.get(&name) != Some(&Mark::UnfinishedStage)
            {
                return Err(Error::InvalidInput(format!(
                    "no stage reservation for {}",
                    path.display()
                )));
            }
            job.owned_files.insert(name, mark);
            Ok(())
        })
    }

    /// Whether the heartbeat has seen another holder's token (or the job vanish).
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// Runs `f` inside one [`Library::write`] after checking, under the lock,
    /// that this handle still holds the lease (else `lease_lost` and `f` does
    /// not run), then sets the job's `state` and clears its error (a `failed`
    /// state counts an attempt). If `f` fails, the job record is left
    /// unchanged. The lease stays held.
    pub fn commit<T>(
        &self,
        lib: &Library,
        state: JobState,
        f: impl FnOnce(&mut WriteTx<'_>, &Path) -> Result<T>,
    ) -> Result<T> {
        self.held_write(
            lib,
            |tx, dir| {
                let out = f(tx, dir)?;
                Ok((out, state, None))
            },
            None,
            FailureBudget::Count,
        )
    }

    /// Marks the job `failed` with `error` and counts an attempt, if this
    /// handle still holds it. The lease stays held.
    pub fn fail(&self, lib: &Library, error: impl Into<String>) -> Result<()> {
        let error = error.into();
        self.held_write(
            lib,
            |_, _| Ok(((), JobState::Failed, Some(error))),
            None,
            FailureBudget::Count,
        )
    }

    /// Reports a temporarily blocked move recovery without spending a
    /// processing attempt; automatic runs wait [`MOVE_RECOVERY_RETRY`]
    /// before taking it again. The caller still releases the lease.
    pub fn defer_move_recovery(&self, lib: &Library, error: impl Into<String>) -> Result<()> {
        let error = error.into();
        self.held_write(
            lib,
            |_, _| Ok(((), JobState::Failed, Some(error))),
            None,
            FailureBudget::Preserve,
        )
    }

    /// Fails this request for good. A fresh explicit request can restart it.
    pub fn fail_terminal(&self, lib: &Library, error: impl Into<String>) -> Result<()> {
        let error = error.into();
        self.held_write(
            lib,
            |_, _| Ok(((), JobState::Failed, Some(error))),
            None,
            FailureBudget::Exhaust,
        )
    }

    /// Marks the job `failed` with `error` for good: it keeps `kept`, a file
    /// in its folder that is the user's only copy ([`Job::keeps`]), so it is
    /// never claimed, re-enqueued or removed while that file exists, and has
    /// no attempts left once the user moved the file away.
    pub fn fail_keeping(
        &self,
        lib: &Library,
        error: impl Into<String>,
        kept: PathBuf,
    ) -> Result<()> {
        let error = error.into();
        self.held_write(
            lib,
            |_, _| Ok(((), JobState::Failed, Some(error))),
            Some(kept),
            FailureBudget::Exhaust,
        )
    }

    /// Replaces the job's input if this handle still holds the lease (else
    /// `lease_lost`). State, error and attempts are kept; the lease stays held.
    pub fn set_input(&self, lib: &Library, input: serde_json::Value) -> Result<()> {
        self.replace_input(lib, input, false)
    }

    /// Like [`Self::set_input`], for an explicit new request (a user re-run):
    /// also clears the error and restarts the attempts at zero.
    pub fn restart(&self, lib: &Library, input: serde_json::Value) -> Result<()> {
        self.replace_input(lib, input, true)
    }

    fn replace_input(&self, lib: &Library, input: serde_json::Value, restart: bool) -> Result<()> {
        if self.is_lost() {
            return Err(self.lost_error());
        }
        lib.write(|_| {
            let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
            let mut job = self.held_job()?;
            job.input = input;
            let at = now();
            if restart {
                job.attempts = 0;
                job.error = None;
                job.dismissed_attempt = None;
                job.started_at = Some(at);
                job.progress = None;
            }
            if let Some(lease) = job.lease.as_mut() {
                lease.renewed_at = at;
            }
            job.updated_at = at;
            self.queue.write_job(&job)
        })
    }

    /// Reads the current input after checking the lease. Holding the library
    /// write lets the caller pair it with the state that input authorizes.
    pub fn read_in(&self, _tx: &WriteTx<'_>) -> Result<Job> {
        let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
        self.held_job()
    }

    /// Saves the recording recovery details before publishing the meeting.
    pub fn record_recovery_in(
        &self,
        _tx: &WriteTx<'_>,
        retained: &[crate::cleanup::LeftItem],
    ) -> Result<()> {
        let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.held_job()?;
        if job.recording_recovery != retained {
            job.recording_recovery = retained.to_vec();
            self.queue.write_job(&job)?;
        }
        Ok(())
    }

    /// Persists both `recording_recovery` and `recording_source_verified`
    /// atomically inside a held library write transaction.
    pub fn record_recovery_state_in(
        &self,
        _tx: &WriteTx<'_>,
        retained: &[crate::cleanup::LeftItem],
        source_verified: bool,
    ) -> Result<()> {
        let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.held_job()?;
        if job.recording_recovery != retained || job.recording_source_verified != source_verified {
            job.recording_recovery = retained.to_vec();
            job.recording_source_verified = source_verified;
            self.queue.write_job(&job)?;
        }
        Ok(())
    }

    /// Persists `partial_rescue_saved_token` on this job inside a held library
    /// write transaction (local idempotency token, cleared once full recovery
    /// upgrades the meeting in place).
    pub fn set_partial_rescue_saved_token_in(
        &self,
        _tx: &WriteTx<'_>,
        token: Option<String>,
    ) -> Result<()> {
        let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.held_job()?;
        if job.partial_rescue_saved_token != token {
            job.partial_rescue_saved_token = token;
            self.queue.write_job(&job)?;
        }
        Ok(())
    }

    /// Persists `retained` recovery items on this job under the library and
    /// queue locks while this handle still holds its lease (for error paths
    /// that did not reach a `Done` commit).
    pub fn record_recovery(
        &self,
        lib: &Library,
        retained: &[crate::cleanup::LeftItem],
    ) -> Result<()> {
        self.update_job(lib, |job| {
            if job.recording_recovery != retained {
                job.recording_recovery = retained.to_vec();
            }
            Ok(())
        })
    }

    /// Syncs `job.recording_recovery` after a `Done` commit when post-save
    /// cleanup removes stale stages, without requiring the pre-commit state.
    pub fn sync_recovery_after_done(
        &self,
        lib: &Library,
        retained: &[crate::cleanup::LeftItem],
    ) -> Result<()> {
        self.update_job(lib, |job| {
            if job.recording_recovery != retained {
                job.recording_recovery = retained.to_vec();
            }
            Ok(())
        })
    }

    /// Inside a library write the caller holds: re-reads the job under the
    /// queue lock, checks this handle still holds its lease (else
    /// `lease_lost`; a takeover needs the library lock, so it cannot happen
    /// before the write ends) and lets `f` edit the input as stored now:
    /// requests written since the claim ([`Queue::request`], also under the
    /// library lock) are seen and never overwritten by an older copy. Then
    /// writes the record with `next`: `None` keeps the state,
    /// [`Next::Done`] completes the job, [`Next::Fail`] counts a failure
    /// (exhausting attempts for a terminal failure), and [`Next::Requeue`]
    /// puts it back at the end of the queue, not to be claimed before
    /// `not_before`. Only [`Next::DoneAndRelease`] ends the lease immediately.
    /// Otherwise the caller releases it afterwards.
    pub fn update_in<T>(
        &self,
        _tx: &mut WriteTx<'_>,
        next: Option<Next>,
        f: impl FnOnce(&mut serde_json::Value) -> Result<T>,
    ) -> Result<T> {
        if self.is_lost() {
            return Err(self.lost_error());
        }
        let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = self.held_job()?;
        let out = f(&mut job.input)?;
        let at = now();
        match next {
            None => {}
            Some(Next::Done | Next::DoneAndRelease) => {
                if next == Some(Next::DoneAndRelease)
                    && !crate::cleanup::release_owned_lease(&mut job.lease, &self.token)
                {
                    return Err(self.lost_error());
                }
                job.state = JobState::Done;
                job.error = None;
                job.not_before = None;
                job.dismissed_attempt = None;
            }
            Some(Next::Fail { error, terminal }) => {
                job.state = JobState::Failed;
                job.error = Some(error);
                job.dismissed_attempt = None;
                job.attempts += 1;
                if terminal {
                    job.attempts = job.attempts.max(MAX_ATTEMPTS);
                }
            }
            Some(Next::Requeue { not_before }) => {
                job.state = JobState::Queued;
                job.error = None;
                job.created_at = at;
                job.not_before = not_before;
                job.dismissed_attempt = None;
            }
        }
        if let Some(lease) = job.lease.as_mut() {
            lease.renewed_at = at;
        }
        job.updated_at = at;
        self.queue.write_job(&job)?;
        Ok(out)
    }

    /// Stops the heartbeat and clears the lease so the job can be claimed
    /// again at once. A lease already taken by someone else is left alone.
    /// Takes only the queue lock; `lib` is unused.
    pub fn release(mut self, _lib: &Library) -> Result<()> {
        self.stop_heartbeat();
        let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
        let mut job = match self.queue.get(&self.job.id) {
            Ok(job) => job,
            Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if crate::cleanup::release_owned_lease(&mut job.lease, &self.token) {
            job.updated_at = now();
            self.queue.write_job(&job)?;
        }
        Ok(())
    }

    /// Token-checked write: `f` returns its result plus the state and error
    /// to record; `keeps` makes the job keep that file for good. Holds the
    /// library lock throughout and the queue lock only
    /// while checking the token and while writing `job.json`, so heartbeats
    /// keep renewing while `f` runs.
    fn held_write<T>(
        &self,
        lib: &Library,
        f: impl FnOnce(&mut WriteTx<'_>, &Path) -> Result<(T, JobState, Option<String>)>,
        keeps: Option<PathBuf>,
        budget: FailureBudget,
    ) -> Result<T> {
        if self.is_lost() {
            return Err(self.lost_error());
        }
        lib.write(|tx| {
            {
                let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
                self.held_job()?;
            }
            let dir = self.job_dir();
            let (out, state, error) = f(tx, &dir)?;
            let _q = self.queue.lock(QueueLock::DEFAULT_WAIT)?;
            // Re-read: `f` may have touched the job folder, and the heartbeat
            // renewed the lease meanwhile.
            let mut job = self.held_job()?;
            job.state = state;
            job.error = error;
            job.dismissed_attempt = None;
            if state == JobState::Failed {
                job.attempts = match budget {
                    FailureBudget::Count => job.attempts + 1,
                    FailureBudget::Preserve => job.attempts,
                    FailureBudget::Exhaust => job.attempts.max(MAX_ATTEMPTS),
                };
            }
            if let Some(kept) = keeps {
                job.keeps = Some(kept);
            }
            let at = now();
            if state == JobState::Failed && matches!(budget, FailureBudget::Preserve) {
                job.not_before = TimeDelta::from_std(MOVE_RECOVERY_RETRY)
                    .ok()
                    .and_then(|delay| at.checked_add_signed(delay));
            }
            if let Some(lease) = job.lease.as_mut() {
                lease.renewed_at = at;
            }
            job.updated_at = at;
            self.queue.write_job(&job)?;
            Ok(out)
        })
    }

    /// The job record if this handle still holds its lease, else `lease_lost`.
    /// Must run under the queue lock.
    fn held_job(&self) -> Result<Job> {
        let job = match self.queue.get(&self.job.id) {
            Ok(job) => Some(job),
            Err(Error::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        match job {
            Some(job) if job.lease.as_ref().is_some_and(|l| l.token == self.token) => Ok(job),
            _ => {
                self.lost.store(true, Ordering::SeqCst);
                Err(self.lost_error())
            }
        }
    }

    fn lost_error(&self) -> Error {
        Error::LeaseLost(format!("job {}", self.job.id))
    }

    fn stop_heartbeat(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for LeaseHandle {
    fn drop(&mut self) {
        self.stop_heartbeat();
    }
}

impl fmt::Debug for LeaseHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeaseHandle")
            .field("id", &self.job.id)
            .field("lost", &self.is_lost())
            .finish_non_exhaustive()
    }
}

/// One heartbeat: under the queue lock (waiting up to `wait`), re-read the job
/// and renew if the token is ours. The run's latest percent is stored with it
/// and only then told, so no reader hears a value the file does not hold.
fn renew(
    queue: &Queue,
    wait: Duration,
    id: &JobId,
    token: &str,
    progress: &Progress,
) -> Result<Renewal> {
    let _q = queue.lock(wait)?;
    let mut job = match queue.get(id) {
        Ok(job) => job,
        Err(Error::NotFound(_)) => return Ok(Renewal::Lost),
        Err(e) => return Err(e),
    };
    match job.lease.as_mut() {
        Some(lease) if lease.token == token => {
            lease.renewed_at = queue.lease_now();
            let percent = progress.percent.load(Ordering::SeqCst);
            let measured = (percent > 0).then(|| f64::from(percent) / 100.0);
            let news = job.progress != measured;
            job.progress = measured;
            queue.store_job(&job, false)?;
            if news && let Some(listener) = progress.listener.get().and_then(Weak::upgrade) {
                let _ = listener.send(percent);
            }
            Ok(Renewal::Renewed)
        }
        _ => Ok(Renewal::Lost),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use super::*;
    use crate::schema::tests::sample_meeting;

    /// Short cadence; heartbeat freshness assertions use a per-queue clock
    /// rather than assuming every host thread runs within three intervals.
    const BEAT: Duration = Duration::from_millis(150);

    /// A process probe with a fixed own PID and a set of live PIDs.
    struct Probe {
        me: u32,
        alive: HashSet<u32>,
    }

    impl Probe {
        fn new(me: u32, alive: &[u32]) -> Self {
            let mut alive: HashSet<u32> = alive.iter().copied().collect();
            alive.insert(me);
            Self { me, alive }
        }
    }

    impl ProcessProbe for Probe {
        fn is_alive(&self, pid: u32) -> bool {
            self.alive.contains(&pid)
        }
        fn current_pid(&self) -> u32 {
            self.me
        }
    }

    fn setup() -> (tempfile::TempDir, Library, Queue) {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let queue = Queue::open(tmp.path()).unwrap().with_heartbeat(BEAT);
        (tmp, lib, queue)
    }

    fn enqueue(lib: &Library, q: &Queue, key: &str) -> JobId {
        lib.write(|tx| q.enqueue(tx, "import", key, serde_json::json!({ "path": key })))
            .unwrap()
    }

    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    /// R19A-1 source check: a lease is written (a job claimed) only in
    /// `claim_when_free`, and every path through it takes the cleanup fence
    /// before the queue lock, so no claim passes a cleanup's plan and
    /// commit. A planted claim elsewhere is found.
    #[test]
    fn no_claim_path_bypasses_the_cleanup_fence() {
        fn findings(source: &str) -> Vec<String> {
            let production = crate::cleanup::production_lines(source);
            let lines: Vec<&str> = source.lines().collect();
            let start = (0..lines.len())
                .position(|n| production[n] && lines[n].contains("fn claim_when_free("))
                .expect("claim_when_free");
            let stop = start
                + lines[start..]
                    .iter()
                    .position(|l| *l == "    }")
                    .expect("its end");
            let mut found = Vec::new();
            for (n, line) in lines.iter().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                let claims = code.contains("lease = Some(") || code.contains("lease: Some(");
                if production[n] && claims && !(start..stop).contains(&n) {
                    found.push(format!(
                        "queue.rs:{}: a lease written outside claim_when_free",
                        n + 1
                    ));
                }
            }
            let body = &lines[start..stop];
            let locks: Vec<usize> = (0..body.len())
                .filter(|&n| body[n].contains("self.lock("))
                .collect();
            for at in locks {
                if !body[..at]
                    .iter()
                    .rev()
                    .take(3)
                    .any(|l| l.contains("claim_fence("))
                {
                    found.push(format!(
                        "queue.rs:{}: the queue lock without the fence",
                        start + at + 1
                    ));
                }
            }
            found
        }
        let source = include_str!("queue.rs");
        assert!(findings(source).is_empty(), "{:#?}", findings(source));
        let planted = crate::cleanup::planted(
            source,
            "pub fn set_state(",
            "        job.lease = Some(Lease { pid, token, renewed_at });",
        );
        assert_eq!(findings(&planted).len(), 1);
        let unfenced = source.replacen("crate::cleanup::claim_fence(&self.root)?;", "();", 1);
        assert_eq!(findings(&unfenced).len(), 1);
    }

    #[test]
    fn job_ids_are_stable_and_validated() {
        let a = JobId::for_key("import", "abc");
        assert_eq!(a, JobId::for_key("import", "abc"));
        assert_ne!(a, JobId::for_key("reembed", "abc"));
        assert_eq!(JobId::parse(a.as_str()).unwrap(), a);
        for bad in ["j-123", "x-0123456789abcdef", "j-0123456789ABCDEF"] {
            assert!(JobId::parse(bad).is_err(), "{bad}");
        }
        let json = serde_json::to_string(&JobState::Analyzed).unwrap();
        assert_eq!(json, "\"analyzed\"");
    }

    #[test]
    fn r41_profiles_cannot_claim_each_others_queue_jobs() {
        let (tmp, lib, queue) = setup();
        let (original, copy) = copied_queue_profiles(tmp.path(), &lib);
        let probe = Probe::new(1, &[]);
        let session = "synthetic-session";
        let journal = copy.cleanup_profile().unwrap().join(session);
        let record = copy
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({
                        "session_id": session, "journal_dir": journal,
                    }),
                )
            })
            .unwrap();
        let reprocess = original
            .write(|tx| {
                queue.enqueue(
                    tx,
                    REPROCESS_KIND,
                    "m-000001",
                    serde_json::json!({
                        "meeting_id": "m-000001",
                    }),
                )
            })
            .unwrap();

        for (requester, owner, id) in [(&original, &copy, record), (&copy, &original, reprocess)] {
            let before = fs::read(queue.job_dir(&id).join(JOB_JSON)).unwrap();
            assert!(
                queue.claim(requester, &id, &probe).unwrap().is_none(),
                "{id}"
            );
            assert_eq!(fs::read(queue.job_dir(&id).join(JOB_JSON)).unwrap(), before);
            assert!(queue.claim(owner, &id, &probe).unwrap().is_some());
        }
    }

    #[test]
    fn r41_original_profile_claims_legacy_enrich_job() {
        let (tmp, lib, queue) = setup();
        let (original, copy) = copied_queue_profiles(tmp.path(), &lib);
        let probe = Probe::new(1, &[]);
        // A 0.3.0 queue file has no profile field.
        let id = lib
            .write(|tx| queue.enqueue(tx, ENRICH_KIND, "m-000001", enrich_input(1, false)))
            .unwrap();
        assert!(queue.get(&id).unwrap().profile.is_none());
        let path = queue.job_dir(&id).join(JOB_JSON);
        let before = fs::read(&path).unwrap();
        assert!(queue.claim(&copy, &id, &probe).unwrap().is_none());
        assert_eq!(fs::read(path).unwrap(), before);

        let claim = queue.claim(&original, &id, &probe).unwrap().unwrap();
        assert_eq!(claim.claimed_job().state, JobState::Running);
        assert!(queue.get(&id).unwrap().profile.is_some());
    }

    #[test]
    fn r41_moved_profile_claims_jobs_with_its_original_identity() {
        let (tmp, lib, queue) = setup();
        let (original, copy) = copied_queue_profiles(tmp.path(), &lib);
        let original_dir = tmp.path().join("original");
        let moved_dir = tmp.path().join("moved");
        let identity = crate::maintenance::profile_id(&original_dir).unwrap();
        assert!(identity.is_some());
        assert_ne!(
            crate::maintenance::profile_id(&tmp.path().join("copy")).unwrap(),
            identity
        );
        let id = original
            .write(|tx| queue.enqueue(tx, ENRICH_KIND, "m-000001", enrich_input(1, false)))
            .unwrap();
        assert!(queue.get(&id).unwrap().profile.is_some());
        drop(original);
        fs::rename(&original_dir, &moved_dir).unwrap();
        let lease = crate::maintenance::ModeLease::acquire(&moved_dir, Duration::ZERO).unwrap();
        assert_eq!(
            crate::maintenance::profile_id(&moved_dir).unwrap(),
            identity
        );
        let moved = lib.with_mode_lease(Arc::new(lease)).unwrap();
        assert!(moved.profile_location_confirmed());
        let probe = Probe::new(1, &[]);
        assert!(queue.claim(&copy, &id, &probe).unwrap().is_none());
        assert!(queue.claim(&moved, &id, &probe).unwrap().is_some());
    }

    #[test]
    fn r41_playback_requests_dedupe_only_within_the_destination_profile() {
        let (tmp, lib, queue) = setup();
        let (original, copy) = copied_queue_profiles(tmp.path(), &lib);
        let original = original.with_playback_cache(&tmp.path().join("cache"));
        let other_cache = original
            .clone()
            .with_playback_cache(&tmp.path().join("other-cache"));
        let copy = copy.with_playback_cache(&tmp.path().join("copy-cache"));
        let probe = Probe::new(1, &[]);
        let meeting = MeetingId::parse("m-000001").unwrap();
        let sha = "a".repeat(64);
        let enqueue = |lib| crate::ops::enqueue_playback_cache(lib, &meeting, &sha).unwrap();
        let for_original = enqueue(&original);
        assert_eq!(for_original, enqueue(&original));
        assert!(queue.claim(&copy, &for_original, &probe).unwrap().is_none());
        assert!(
            queue
                .claim(&other_cache, &for_original, &probe)
                .unwrap()
                .is_none()
        );
        let for_other_cache = enqueue(&other_cache);
        assert_ne!(for_original, for_other_cache);
        assert_eq!(
            queue.get(&for_original).unwrap().profile,
            queue.get(&for_other_cache).unwrap().profile
        );
        let for_copy = enqueue(&copy);
        assert_ne!(for_original, for_copy);
        assert_eq!(for_copy, enqueue(&copy));
        assert!(queue.claim(&original, &for_copy, &probe).unwrap().is_none());
        assert!(
            queue
                .claim(&original, &for_original, &probe)
                .unwrap()
                .is_some()
        );
        assert!(queue.claim(&copy, &for_copy, &probe).unwrap().is_some());
    }

    fn copied_queue_profiles(root: &Path, lib: &Library) -> (Library, Library) {
        use crate::maintenance::{ModeLease, PROFILE_LOCATION, PROFILE_MARKER};

        let original = root.join("original");
        let copy = root.join("copy");
        let lease = ModeLease::acquire(&original, Duration::ZERO).unwrap();
        fs::create_dir(&copy).unwrap();
        for file in [PROFILE_MARKER, PROFILE_LOCATION] {
            fs::copy(original.join(file), copy.join(file)).unwrap();
        }
        let copy_lease = ModeLease::acquire(&copy, Duration::ZERO).unwrap();
        (
            lib.clone().with_mode_lease(Arc::new(lease)).unwrap(),
            lib.clone().with_mode_lease(Arc::new(copy_lease)).unwrap(),
        )
    }

    #[test]
    fn r47_unconfirmed_profile_cannot_restart_done_playback() {
        use crate::maintenance::{ModeLease, PROFILE_LOCATION, PROFILE_MARKER};

        let (tmp, lib, queue) = setup();
        let data = tmp.path().join("original");
        let copy = tmp.path().join("unconfirmed");
        let cache = tmp.path().join("cache");
        let lease = ModeLease::acquire(&data, Duration::ZERO).unwrap();
        let original = lib
            .clone()
            .with_mode_lease(Arc::new(lease))
            .unwrap()
            .with_playback_cache(&cache);
        fs::create_dir(&copy).unwrap();
        fs::copy(data.join(PROFILE_MARKER), copy.join(PROFILE_MARKER)).unwrap();
        fs::write(copy.join(PROFILE_LOCATION), "0".repeat(64)).unwrap();
        let unconfirmed = lib.with_cleanup_profile(&copy).with_playback_cache(&cache);
        assert!(!unconfirmed.profile_location_confirmed());

        let meeting = MeetingId::parse("m-000001").unwrap();
        let sha = "a".repeat(64);
        let enqueue = |lib| crate::ops::enqueue_playback_cache(lib, &meeting, &sha);
        let id = enqueue(&original).unwrap();
        let probe = Probe::new(1, &[]);
        let holder = queue.claim(&original, &id, &probe).unwrap().unwrap();
        holder
            .commit(&original, JobState::Done, |_, _| Ok(()))
            .unwrap();
        holder.release(&original).unwrap();

        let record = queue.job_dir(&id).join(JOB_JSON);
        let before = fs::read(&record).unwrap();
        assert_eq!(enqueue(&unconfirmed).unwrap_err().code(), "library_busy");
        assert_eq!(fs::read(record).unwrap(), before);
        assert_eq!(enqueue(&original).unwrap(), id);
        assert_eq!(queue.get(&id).unwrap().state, JobState::Queued);
    }

    #[test]
    fn enqueue_is_idempotent_by_kind_and_key() {
        let (_tmp, lib, q) = setup();
        let a = enqueue(&lib, &q, "sha-1");
        let again = lib
            .write(|tx| q.enqueue(tx, "import", "sha-1", serde_json::json!({ "other": 1 })))
            .unwrap();
        assert_eq!(a, again);
        let job = q.get(&a).unwrap();
        assert_eq!(job.input["path"], "sha-1");
        assert_eq!(job.state, JobState::Queued);
        assert_eq!(job.attempts, 0);

        let b = enqueue(&lib, &q, "sha-2");
        let other_kind = lib
            .write(|tx| q.enqueue(tx, "reembed", "sha-1", serde_json::Value::Null))
            .unwrap();
        assert_ne!(a, b);
        assert_ne!(a, other_kind);
        let ids: Vec<JobId> = q
            .list("import")
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&a) && ids.contains(&b));
        assert_eq!(q.list("reembed").unwrap().len(), 1);
        assert!(q.list("nothing").unwrap().is_empty());
        assert_eq!(
            q.get(&JobId::for_key("import", "missing"))
                .unwrap_err()
                .code(),
            "not_found"
        );
        assert!(
            lib.write(|tx| q.enqueue(tx, "", "k", serde_json::Value::Null))
                .is_err()
        );
    }

    #[test]
    fn crashed_queue_claims_stop_at_limit_and_reenqueue_restarts() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "crash");
        // The first claim is not a crash; each takeover of a dead holder
        // counts the crashed run, so the job runs MAX_ATTEMPTS times in all.
        drop(q.claim(&lib, &id, &Probe::new(1, &[])).unwrap().unwrap());
        assert_eq!(q.get(&id).unwrap().attempts, 0);
        for attempt in 1..MAX_ATTEMPTS {
            let lease = q
                .claim(&lib, &id, &Probe::new(attempt + 1, &[]))
                .unwrap()
                .unwrap();
            assert_eq!(q.get(&id).unwrap().attempts, attempt);
            drop(lease);
        }
        assert!(q.claim(&lib, &id, &Probe::new(99, &[])).unwrap().is_none());
        let failed = q.get(&id).unwrap();
        assert_eq!(failed.state, JobState::Failed);
        assert_eq!(failed.attempts, MAX_ATTEMPTS);
        assert_eq!(failed.error.as_deref(), Some("worker crashed"));
        assert!(failed.lease.is_none());
        assert!(q.claim(&lib, &id, &Probe::new(99, &[])).unwrap().is_none());
        lib.write(|tx| q.enqueue(tx, "import", "crash", serde_json::json!({"retry": true})))
            .unwrap();
        let retry = q.get(&id).unwrap();
        assert_eq!(retry.state, JobState::Queued);
        assert_eq!(retry.attempts, 0);
        assert_eq!(retry.error, None);
        assert_eq!(retry.input["retry"], true);
        assert!(q.claim(&lib, &id, &Probe::new(99, &[])).unwrap().is_some());
    }

    #[test]
    fn normal_claims_do_not_use_up_attempts() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "two-phase");
        let probe = Probe::new(100, &[]);
        // Like a manifest batch: claimed once per phase, released each time.
        for _ in 0..MAX_ATTEMPTS * 2 {
            let lease = q.claim(&lib, &id, &probe).unwrap().unwrap();
            lease
                .commit(&lib, JobState::Analyzed, |_, _| Ok(()))
                .unwrap();
            lease.release(&lib).unwrap();
        }
        assert_eq!(q.get(&id).unwrap().attempts, 0);
        // A crash after all those claims is still taken over.
        drop(q.claim(&lib, &id, &probe).unwrap().unwrap());
        let taker = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap();
        assert!(taker.is_some());
        let job = q.get(&id).unwrap();
        assert_eq!(job.state, JobState::Analyzed);
        assert_eq!(job.attempts, 1);
    }

    #[test]
    fn failures_count_attempts_until_the_job_stays_failed() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "always-fails");
        let probe = Probe::new(100, &[]);
        for attempt in 1..=MAX_ATTEMPTS {
            let lease = q.claim(&lib, &id, &probe).unwrap().unwrap();
            lease.fail(&lib, "decode error").unwrap();
            lease.release(&lib).unwrap();
            let job = q.get(&id).unwrap();
            assert_eq!(job.state, JobState::Failed);
            assert_eq!(job.attempts, attempt);
        }
        assert!(q.claim(&lib, &id, &probe).unwrap().is_none());
        assert_eq!(q.get(&id).unwrap().attempts, MAX_ATTEMPTS);
        lib.write(|tx| q.enqueue(tx, "import", "always-fails", serde_json::Value::Null))
            .unwrap();
        assert_eq!(q.get(&id).unwrap().attempts, 0);
        assert!(q.claim(&lib, &id, &probe).unwrap().is_some());
    }

    #[test]
    fn exhausted_crashed_jobs_are_failed_without_a_claim() {
        let (_tmp, lib, q) = setup();
        // Leases go stale only through a dead holder, never by timing.
        let q = q.with_heartbeat(Duration::from_secs(60));
        let id = enqueue(&lib, &q, "stranded");
        drop(q.claim(&lib, &id, &Probe::new(1, &[])).unwrap().unwrap());
        for pid in 2..MAX_ATTEMPTS {
            drop(q.claim(&lib, &id, &Probe::new(pid, &[])).unwrap().unwrap());
        }
        // The last run: its crash uses up the last attempt.
        let last_pid = MAX_ATTEMPTS;
        let last = q
            .claim(&lib, &id, &Probe::new(last_pid, &[]))
            .unwrap()
            .unwrap();
        let held = enqueue(&lib, &q, "held");
        let _holder = q
            .claim(&lib, &held, &Probe::new(500, &[]))
            .unwrap()
            .unwrap();
        let stranded = q.get(&id).unwrap();
        assert_eq!(stranded.state, JobState::Running);
        assert_eq!(stranded.attempts, MAX_ATTEMPTS - 1);

        // The last holder is still alive and renewing: not exhausted yet.
        let alive = Probe::new(900, &[last_pid, 500]);
        assert!(!q.is_exhausted(&stranded, &alive));
        assert!(
            lib.write(|tx| q.fail_exhausted(tx, &alive))
                .unwrap()
                .is_empty()
        );
        // Then it crashes.
        drop(last);

        let gone = Probe::new(900, &[500]);
        assert!(q.is_exhausted(&stranded, &gone));
        assert!(!q.is_exhausted(&q.get(&held).unwrap(), &gone));
        assert_eq!(
            lib.write(|tx| q.fail_exhausted(tx, &gone)).unwrap(),
            vec![id.clone()]
        );
        let failed = q.get(&id).unwrap();
        assert_eq!(failed.state, JobState::Failed);
        assert_eq!(failed.attempts, MAX_ATTEMPTS);
        assert_eq!(failed.error.as_deref(), Some("worker crashed"));
        assert!(failed.lease.is_none());
        assert_eq!(q.get(&held).unwrap().state, JobState::Running);
    }

    #[test]
    fn a_job_keeping_a_file_is_never_run_reenqueued_or_removed() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "conflicted");
        let probe = Probe::new(100, &[]);
        let kept = q.job_dir(&id).join("audio.wav");
        fs::write(&kept, b"the only copy").unwrap();
        let lease = q.claim(&lib, &id, &probe).unwrap().unwrap();
        lease
            .fail_keeping(&lib, "kept at audio.wav", kept.clone())
            .unwrap();
        lease.release(&lib).unwrap();
        let job = q.get(&id).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.attempts, MAX_ATTEMPTS);
        assert!(job.keeps_file());
        assert!(q.claim(&lib, &id, &probe).unwrap().is_none());
        let refused = lib
            .write(|tx| q.enqueue(tx, "import", "conflicted", serde_json::Value::Null))
            .unwrap_err();
        assert_eq!(refused.code(), "already_exists");
        // Even marked done by an administrative reset, the folder stays.
        lib.write(|tx| q.set_state(tx, &id, JobState::Done, None))
            .unwrap();
        assert_eq!(
            lib.write(|tx| q.remove_finished(tx, "import", &probe))
                .unwrap(),
            0
        );
        assert!(kept.is_file());
        // Once the user moved the file away, an explicit re-run restarts it.
        lib.write(|tx| q.set_state(tx, &id, JobState::Failed, None))
            .unwrap();
        fs::remove_file(&kept).unwrap();
        lib.write(|tx| q.enqueue(tx, "import", "conflicted", serde_json::Value::Null))
            .unwrap();
        let restarted = q.get(&id).unwrap();
        assert_eq!(restarted.state, JobState::Queued);
        assert_eq!(restarted.keeps, None);
        assert!(q.claim(&lib, &id, &probe).unwrap().is_some());
    }

    #[test]
    fn set_input_requires_the_lease_and_keeps_progress() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "input");
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        holder
            .commit(&lib, JobState::Analyzed, |_, _| Ok(()))
            .unwrap();
        holder
            .set_input(&lib, serde_json::json!({ "path": "moved" }))
            .unwrap();
        let job = q.get(&id).unwrap();
        assert_eq!(job.input["path"], "moved");
        assert_eq!(job.state, JobState::Analyzed);
        assert_eq!(job.attempts, 0);
        assert_eq!(job.lease.unwrap().token, holder.token());

        let _taker = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().unwrap();
        let err = holder
            .set_input(&lib, serde_json::json!({ "path": "stale" }))
            .unwrap_err();
        assert_eq!(err.code(), "lease_lost");
        assert_eq!(q.get(&id).unwrap().input["path"], "moved");
    }

    #[test]
    fn restart_replaces_input_and_restarts_attempts() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "restart");
        // Two crashed holders: their takeovers used up two attempts.
        let _first = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        let _second = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().unwrap();
        let holder = q.claim(&lib, &id, &Probe::new(300, &[])).unwrap().unwrap();
        assert_eq!(q.get(&id).unwrap().attempts, 2);
        holder
            .restart(&lib, serde_json::json!({ "path": "new" }))
            .unwrap();
        let job = q.get(&id).unwrap();
        assert_eq!(job.input["path"], "new");
        assert_eq!(job.attempts, 0);
        assert_eq!(job.lease.unwrap().token, holder.token());
    }

    fn age_lease(q: &Queue, id: &JobId, age: Duration) {
        let mut job = q.get(id).unwrap();
        job.lease.as_mut().unwrap().renewed_at = now() - TimeDelta::from_std(age).unwrap();
        q.write_job(&job).unwrap();
    }

    #[test]
    fn claim_refuses_a_live_holder_until_grace_expires() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "k");
        let probe = Probe::new(100, &[]);
        let first = q.claim(&lib, &id, &probe).unwrap().unwrap();
        let job = q.get(&id).unwrap();
        assert_eq!(job.state, JobState::Running);
        assert_eq!(job.attempts, 0);
        assert_eq!(job.lease.as_ref().unwrap().pid, 100);
        assert_eq!(job.lease.as_ref().unwrap().token, first.token());
        assert!(q.claim(&lib, &id, &probe).unwrap().is_none());

        // The stale holder may still write files while within grace.
        drop(first);
        age_lease(&q, &id, q.stale_after() + BEAT * 2);
        assert!(q.claim(&lib, &id, &probe).unwrap().is_none());
        age_lease(
            &q,
            &id,
            Queue::REVOKED_HOLDER_GRACE + Duration::from_secs(1),
        );
        let second = q.claim(&lib, &id, &probe).unwrap().unwrap();
        assert_eq!(q.get(&id).unwrap().attempts, 1);

        // Released leases can be claimed at once.
        second.release(&lib).unwrap();
        assert!(q.get(&id).unwrap().lease.is_none());
        let third = q.claim(&lib, &id, &probe).unwrap().unwrap();
        assert_eq!(q.get(&id).unwrap().attempts, 1, "a plain claim is free");
        drop(third);
    }

    #[test]
    fn claim_reclaims_lease_of_dead_process() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "k");
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        // Another process that still sees 100 alive must wait.
        assert!(
            q.claim(&lib, &id, &Probe::new(200, &[100]))
                .unwrap()
                .is_none()
        );
        // One that sees it gone takes over immediately.
        let taker = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().unwrap();
        let lease = q.get(&id).unwrap().lease.unwrap();
        assert_eq!(lease.pid, 200);
        assert_eq!(lease.token, taker.token());
        // The old holder's heartbeat notices.
        assert!(wait_until(BEAT * 10, || holder.is_lost()));
        assert_eq!(q.get(&id).unwrap().lease.unwrap().token, taker.token());
    }

    #[test]
    fn only_the_current_claim_stores_a_percent() {
        let (_tmp, lib, q) = setup();
        let mut q = q.with_heartbeat(Duration::from_secs(60));
        let clock = Arc::new(std::sync::Mutex::new(now()));
        q.lease_clock = Some(clock.clone());
        let id = enqueue(&lib, &q, "k");
        let probe = Probe::new(100, &[]);
        let (sender, told) = mpsc::channel();
        let listener = Arc::new(sender);
        // What one heartbeat of `lease` leaves in the file, and what it tells.
        let beat = |lease: &LeaseHandle| {
            renew(&q, BEAT, &id, lease.token(), &lease.progress).unwrap();
            (q.get(&id).unwrap().progress, told.try_recv().ok())
        };
        let stale = q.claim(&lib, &id, &probe).unwrap().unwrap();
        stale.report_to(&listener);
        assert_eq!(beat(&stale), (None, None));
        assert!(stale.advance(40) && !stale.advance(39));
        assert_eq!(beat(&stale), (Some(0.4), Some(40)));
        assert_eq!(beat(&stale), (Some(0.4), None), "told once");

        // The same process claims the job again: it starts without a number.
        *clock.lock().unwrap() += Queue::REVOKED_HOLDER_GRACE * 2;
        let current = q.claim(&lib, &id, &probe).unwrap().unwrap();
        current.report_to(&listener);
        assert!(stale.advance(80));
        assert_eq!(beat(&stale), (None, None));
        assert!(current.advance(5));
        assert_eq!(beat(&current), (Some(0.05), Some(5)));
        // A handle that knows it lost the job reports nothing.
        stale.fail(&lib, "late").unwrap_err();
        assert!(!stale.advance(90));
    }

    #[test]
    fn heartbeat_keeps_lease_fresh_during_long_call() {
        let (_tmp, lib, mut q) = setup();
        let clock = Arc::new(std::sync::Mutex::new(now()));
        q.lease_clock = Some(clock.clone());
        let id = enqueue(&lib, &q, "k");
        let probe = Probe::new(100, &[]);
        let holder = q.claim(&lib, &id, &probe).unwrap().unwrap();
        let claimed_at = q.get(&id).unwrap().lease.unwrap().renewed_at;

        // A long operation advances lease time beyond expiry. Wait for a
        // real background heartbeat, then keep time fixed while observing
        // and attempting the competing claim, however long CI schedules it out.
        for window in 1..=3 {
            let at = claimed_at + TimeDelta::from_std(q.stale_after() * 3 * window).unwrap();
            *clock.lock().unwrap() = at;
            assert!(wait_until(BEAT * 10, || {
                q.get(&id).unwrap().lease.unwrap().renewed_at == at
            }));
        }
        assert!(
            q.claim(&lib, &id, &probe).unwrap().is_none(),
            "a second claimant must not take a renewed lease"
        );
        assert!(!holder.is_lost());
        let n = holder.commit(&lib, JobState::Done, |_, _| Ok(7)).unwrap();
        assert_eq!(n, 7);
        assert_eq!(q.get(&id).unwrap().state, JobState::Done);
    }

    #[test]
    fn commit_with_lost_token_is_refused_without_running_closure() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "k");
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        let taker = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().unwrap();

        let ran = AtomicUsize::new(0);
        let err = holder
            .commit(&lib, JobState::Done, |_, _| {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(err.code(), "lease_lost");
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert!(holder.is_lost());
        assert_eq!(holder.fail(&lib, "x").unwrap_err().code(), "lease_lost");
        assert_eq!(q.get(&id).unwrap().state, JobState::Running);

        // Releasing a lost lease leaves the new holder's lease alone.
        holder.release(&lib).unwrap();
        assert_eq!(q.get(&id).unwrap().lease.unwrap().token, taker.token());
        taker.fail(&lib, "decode error").unwrap();
        let job = q.get(&id).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.error.as_deref(), Some("decode error"));
    }

    #[test]
    fn commit_runs_meeting_update_and_job_files_in_one_write() {
        let (_tmp, lib, q) = setup();
        let m = sample_meeting();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();
        let id = enqueue(&lib, &q, "k");
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        let out = holder
            .commit(&lib, JobState::Analyzed, |tx, job_dir| {
                fsutil::write_json_atomic(&job_dir.join("hints.json"), &serde_json::json!([]))?;
                tx.update_meeting(&m.id, |meeting| {
                    meeting.tags.push("imported".into());
                    Ok(())
                })?;
                Ok("ok")
            })
            .unwrap();
        assert_eq!(out, "ok");
        assert!(holder.job_dir().join("hints.json").is_file());
        assert_eq!(q.get(&id).unwrap().state, JobState::Analyzed);
        assert_eq!(
            lib.load_meeting(&m.id).unwrap().tags,
            vec!["imported".to_owned()]
        );

        // A failing closure leaves the job record as it was.
        let err = holder
            .commit(&lib, JobState::Done, |_, _| -> Result<()> {
                Err(Error::Inference("boom".into()))
            })
            .unwrap_err();
        assert_eq!(err.code(), "inference");
        assert_eq!(q.get(&id).unwrap().state, JobState::Analyzed);
    }

    #[test]
    fn resume_after_crash_reclaims_stale_lease_and_keeps_progress() {
        let (tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "k");
        let crashed = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        crashed
            .commit(&lib, JobState::Analyzed, |_, _| {
                crashed.write_metadata("hints.json", b"[]\n")
            })
            .unwrap();
        // The process dies: no release, no more heartbeats.
        drop(crashed);

        // The restarted process (new PID; the old PID was reused and looks alive).
        let lib2 = Library::open(tmp.path()).unwrap();
        let q2 = Queue::open(tmp.path()).unwrap().with_heartbeat(BEAT);
        let probe = Probe::new(300, &[100]);
        assert!(q2.claim(&lib2, &id, &probe).unwrap().is_none());
        age_lease(
            &q2,
            &id,
            Queue::REVOKED_HOLDER_GRACE + Duration::from_secs(1),
        );
        let resumed = q2.claim(&lib2, &id, &probe).unwrap().unwrap();
        let job = q2.get(&id).unwrap();
        assert_eq!(job.state, JobState::Analyzed, "progress is kept");
        assert_eq!(job.attempts, 1);
        assert!(resumed.job_dir().join("hints.json").is_file());
        resumed
            .commit(&lib2, JobState::Done, |_, _| Ok(()))
            .unwrap();
        resumed.release(&lib2).unwrap();

        // Finished jobs are removed; others stay.
        let other = enqueue(&lib2, &q2, "k2");
        let removed = lib2
            .write(|tx| q2.remove_finished(tx, "import", &probe))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!q2.job_dir(&id).exists());
        assert_eq!(q2.get(&other).unwrap().state, JobState::Queued);
        lib2.write(|tx| q2.set_state(tx, &other, JobState::Failed, Some("gone".into())))
            .unwrap();
        assert_eq!(q2.get(&other).unwrap().error.as_deref(), Some("gone"));
    }

    #[test]
    fn long_library_write_does_not_stale_lease() {
        let (tmp, lib, mut q) = setup();
        let clock = Arc::new(std::sync::Mutex::new(now()));
        q.lease_clock = Some(clock.clone());
        let id = enqueue(&lib, &q, "k");
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        let claimed_at = q.get(&id).unwrap().lease.unwrap().renewed_at;

        let lib2 = Library::open(tmp.path()).unwrap();
        let mut q2 = Queue::open(tmp.path()).unwrap().with_heartbeat(BEAT);
        q2.lease_clock = Some(clock.clone());
        lib.write(|_tx| {
            let at = claimed_at + TimeDelta::from_std(q.stale_after() + BEAT * 3).unwrap();
            *clock.lock().unwrap() = at;
            // Renewal must publish while this library write is still held:
            // making the heartbeat take the library lock would fail here.
            assert!(wait_until(BEAT * 10, || {
                q.get(&id).unwrap().lease.unwrap().renewed_at == at
            }));
            // Another process (holder's PID looks alive) while the library is busy.
            assert!(
                q2.claim(&lib2, &id, &Probe::new(200, &[100]))
                    .unwrap()
                    .is_none()
            );
            Ok(())
        })
        .unwrap();
        assert!(!holder.is_lost());
        holder.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        assert_eq!(q.get(&id).unwrap().state, JobState::Done);
    }

    #[test]
    fn reclaim_waits_for_commit_and_rechecks_the_refreshed_lease() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "paused-commit");
        let mut holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        holder.stop_heartbeat();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let commit_lib = lib.clone();
        let commit = std::thread::spawn(move || {
            holder.commit(&commit_lib, JobState::Done, |_, _| {
                entered_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                Ok(())
            })
        });
        entered_rx.recv().unwrap();
        age_lease(
            &q,
            &id,
            Queue::REVOKED_HOLDER_GRACE + Duration::from_secs(1),
        );
        let (result_tx, result_rx) = mpsc::channel();
        let claim_lib = lib.clone();
        let claim_queue = q.clone();
        let claim_id = id.clone();
        let reclaim = std::thread::spawn(move || {
            let result = claim_queue.claim(&claim_lib, &claim_id, &Probe::new(200, &[100]));
            result_tx.send(result.map(|lease| lease.is_some())).unwrap();
        });
        assert!(matches!(
            result_rx.recv_timeout(BEAT * 2),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        finish_tx.send(()).unwrap();
        commit.join().unwrap().unwrap();
        assert!(
            !result_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
        );
        reclaim.join().unwrap();
        assert_eq!(q.get(&id).unwrap().state, JobState::Done);
    }

    fn meeting_id() -> MeetingId {
        MeetingId::parse("m-0000e1").unwrap()
    }

    fn enrich_input(n: u32, interactive: bool) -> serde_json::Value {
        serde_json::json!({ "meeting_id": "m-0000e1", "n": n, "interactive": interactive })
    }

    fn restart_enrich(
        q: &Queue,
        tx: &mut WriteTx<'_>,
        m: &MeetingId,
        input: serde_json::Value,
    ) -> Result<JobId> {
        q.restart_finished(tx, ENRICH_KIND, m.as_str(), input)
    }

    #[test]
    fn template_jobs_reserve_one_job_per_meeting_and_template() {
        let (_tmp, lib, q) = setup();
        let m = meeting_id();
        let input = |t: &str| serde_json::json!({ "meeting_id": "m-0000e1", "template_id": t });
        let key = |t: &str| template_job_key(&m, t);
        let bant = lib
            .write(|tx| q.restart_finished(tx, TEMPLATE_KIND, &key("bant"), input("bant")))
            .unwrap();
        assert_eq!(bant, JobId::for_key(TEMPLATE_KIND, "m-0000e1/bant"));
        // The same template is busy; another template and the enrichment are not.
        let again =
            lib.write(|tx| q.restart_finished(tx, TEMPLATE_KIND, &key("bant"), input("bant")));
        assert_eq!(again.unwrap_err().code(), "library_busy");
        assert!(q.busy(TEMPLATE_KIND, &key("bant")).unwrap());
        assert_eq!(
            q.check_idle(TEMPLATE_KIND, &key("bant"))
                .unwrap_err()
                .code(),
            "library_busy"
        );
        let meddic = lib
            .write(|tx| q.restart_finished(tx, TEMPLATE_KIND, &key("meddic"), input("meddic")))
            .unwrap();
        assert_ne!(meddic, bant);
        q.check_idle(ENRICH_KIND, m.as_str()).unwrap();
        assert!(!q.busy(ENRICH_KIND, m.as_str()).unwrap());
    }

    #[test]
    fn jobs_ahead_counts_waiting_jobs_in_scheduler_order() {
        let (_tmp, lib, q) = setup();
        let a = enqueue(&lib, &q, "a");
        std::thread::sleep(Duration::from_millis(5));
        let b = enqueue(&lib, &q, "b");
        std::thread::sleep(Duration::from_millis(5));
        let c = enqueue(&lib, &q, "c");
        assert_eq!(q.jobs_ahead(&a).unwrap(), 0);
        assert_eq!(q.jobs_ahead(&b).unwrap(), 1);
        assert_eq!(q.jobs_ahead(&c).unwrap(), 2);
        // A held job is running, not ahead; a done one is gone from the line.
        let holder = q.claim(&lib, &a, &Probe::new(100, &[])).unwrap().unwrap();
        assert_eq!(q.jobs_ahead(&c).unwrap(), 1);
        assert_eq!(q.jobs_ahead(&a).unwrap(), 0);
        holder.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        holder.release(&lib).unwrap();
        assert_eq!(q.jobs_ahead(&c).unwrap(), 1);
        lib.write(|tx| q.set_state(tx, &b, JobState::Done, None))
            .unwrap();
        assert_eq!(q.jobs_ahead(&c).unwrap(), 0);
        assert_eq!(q.jobs_ahead(&JobId::for_key("x", "gone")).unwrap(), 0);
    }

    #[test]
    fn kind_labels_name_what_a_job_does() {
        let none = serde_json::json!({});
        assert_eq!(kind_label(ENRICH_KIND, &none), "Generating summary");
        assert_eq!(
            kind_label(
                TEMPLATE_KIND,
                &serde_json::json!({"template_name": "BANT insights"})
            ),
            "Running BANT insights"
        );
        assert_eq!(
            kind_label(TEMPLATE_KIND, &serde_json::json!({"template_id": "retro"})),
            "Running retro"
        );
        assert_eq!(kind_label("refresh-vectors", &none), "Refreshing search");
        assert_eq!(kind_label("something-new", &none), "Background job");
    }

    #[test]
    fn explicit_enrich_requests_restart_finished_jobs_only() {
        let (_tmp, lib, q) = setup();
        let m = meeting_id();
        let restart = |n: u32| lib.write(|tx| restart_enrich(&q, tx, &m, enrich_input(n, false)));
        let id = restart(1).unwrap();
        assert_eq!(id, JobId::for_key(ENRICH_KIND, m.as_str()));
        assert_eq!(restart(2).unwrap_err().code(), "library_busy");
        assert_eq!(
            q.check_idle(ENRICH_KIND, m.as_str()).unwrap_err().code(),
            "library_busy"
        );
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        assert_eq!(restart(2).unwrap_err().code(), "library_busy");
        holder.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        holder.release(&lib).unwrap();
        q.check_idle(ENRICH_KIND, m.as_str()).unwrap();

        // Done: restarted with the new input and fresh attempts.
        assert_eq!(restart(3).unwrap(), id);
        let job = q.get(&id).unwrap();
        assert_eq!(
            (job.state, job.attempts, &job.input["n"]),
            (JobState::Queued, 0, &serde_json::json!(3))
        );
        // Failed: restarted too.
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        holder.fail(&lib, "provider error").unwrap();
        holder.release(&lib).unwrap();
        restart(4).unwrap();
        assert_eq!(q.get(&id).unwrap().state, JobState::Queued);
        // A crashed holder's job (lease no longer renewed) is not busy.
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        drop(holder);
        assert!(wait_until(Duration::from_secs(5), || restart(5).is_ok()));
        assert_eq!(q.get(&id).unwrap().input["n"], 5);

        let fenced = q.get(&id).unwrap().lease.unwrap();
        assert_eq!(fenced.token, REVOKED_TOKEN);
        assert_eq!(fenced.pid, 100);
        assert!(
            q.claim(&lib, &id, &Probe::new(200, &[100]))
                .unwrap()
                .is_none()
        );

        // Queue::enqueue keeps its semantics: done work is left alone (a
        // manifest resume never restarts its finished imports).
        let import = enqueue(&lib, &q, "done-import");
        lib.write(|tx| q.set_state(tx, &import, JobState::Done, None))
            .unwrap();
        let before = q.get(&import).unwrap();
        lib.write(|tx| {
            q.enqueue(
                tx,
                "import",
                "done-import",
                serde_json::json!({ "path": "other" }),
            )
        })
        .unwrap();
        assert_eq!(q.get(&import).unwrap(), before);
        let holder = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().unwrap();
        holder.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        holder.release(&lib).unwrap();
        lib.write(|tx| q.enqueue(tx, ENRICH_KIND, m.as_str(), enrich_input(9, false)))
            .unwrap();
        let job = q.get(&id).unwrap();
        assert_eq!(
            (job.state, &job.input["n"]),
            (JobState::Done, &serde_json::json!(5))
        );
    }

    #[test]
    fn a_concurrent_claim_never_sees_a_half_reset_enrich_job() {
        let (_tmp, lib, q) = setup();
        let m = meeting_id();
        let id = lib
            .write(|tx| restart_enrich(&q, tx, &m, enrich_input(0, false)))
            .unwrap();
        for round in 1..20u32 {
            // The previous request finished.
            let holder = loop {
                if let Some(h) = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap() {
                    break h;
                }
            };
            holder.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
            holder.release(&lib).unwrap();
            std::thread::scope(|s| {
                let claimer = s.spawn(|| {
                    for _ in 0..200 {
                        if let Some(h) = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap() {
                            // Only the restarted request can be claimed.
                            let job = q.get(&id).unwrap();
                            assert_eq!(job.input["n"], round);
                            assert_eq!((job.state, job.attempts), (JobState::Running, 0));
                            h.release(&lib).unwrap();
                            return true;
                        }
                    }
                    false
                });
                lib.write(|tx| restart_enrich(&q, tx, &m, enrich_input(round, false)))
                    .unwrap();
                claimer.join().unwrap();
            });
            let job = q.get(&id).unwrap();
            assert_eq!(job.input["n"], round);
            assert!(matches!(job.state, JobState::Queued | JobState::Running));
        }
    }

    #[test]
    fn interrupted_interactive_jobs_fail_and_are_never_run_again() {
        let (_tmp, lib, q) = setup();
        let m = meeting_id();
        let id = lib
            .write(|tx| restart_enrich(&q, tx, &m, enrich_input(1, true)))
            .unwrap();
        assert!(q.get(&id).unwrap().is_interactive());

        // The terminal holding it went away: a takeover fails it instead.
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        drop(holder);
        assert!(q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().is_none());
        let job = q.get(&id).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.error.as_deref(), Some("interrupted"));
        assert!(job.lease.is_none() && job.attempts >= MAX_ATTEMPTS);
        assert!(q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().is_none());

        // Ctrl-C: the holder fails it itself; nobody claims it afterwards.
        lib.write(|tx| restart_enrich(&q, tx, &m, enrich_input(2, true)))
            .unwrap();
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        holder.fail(&lib, "interrupted").unwrap();
        holder.release(&lib).unwrap();
        let job = q.get(&id).unwrap();
        assert!(job.state == JobState::Failed && job.attempts < MAX_ATTEMPTS);
        assert!(q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().is_none());

        // A crashed interactive run is exhausted at once.
        lib.write(|tx| restart_enrich(&q, tx, &m, enrich_input(3, true)))
            .unwrap();
        drop(q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap());
        let probe = Probe::new(200, &[]);
        assert!(q.is_exhausted(&q.get(&id).unwrap(), &probe));
        assert_eq!(
            lib.write(|tx| q.fail_exhausted(tx, &probe)).unwrap(),
            std::slice::from_ref(&id)
        );
        assert_eq!(q.get(&id).unwrap().error.as_deref(), Some("interrupted"));

        // An explicit new request restarts it.
        lib.write(|tx| restart_enrich(&q, tx, &m, enrich_input(4, false)))
            .unwrap();
        assert!(q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().is_some());
    }
    #[test]
    fn queue_aborting_worker_child() {
        let Some(root) = std::env::var_os("BROSCRIBE_QUEUE_ABORT_TEST") else {
            return;
        };
        let lib = Library::open(&root).unwrap();
        let queue = Queue::open(&root).unwrap();
        let id = JobId::for_key("import", "abort");
        let _lease = queue
            .claim(&lib, &id, &Probe::new(std::process::id(), &[]))
            .unwrap()
            .unwrap();
        // Exit abnormally without running Drop (skipping SIGABRT crash dumps).
        std::process::exit(1);
    }

    #[test]
    fn queue_real_worker_abort_increases_attempts_then_fails() {
        let (tmp, lib, queue) = setup();
        let id = enqueue(&lib, &queue, "abort");
        // The first run is a plain claim; each later run takes over a crash
        // and counts it: MAX_ATTEMPTS runs in all.
        for attempt in 0..MAX_ATTEMPTS {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "queue::tests::queue_aborting_worker_child"])
                .env("BROSCRIBE_QUEUE_ABORT_TEST", tmp.path())
                .status()
                .unwrap();
            assert!(!status.success(), "worker must actually abort");
            assert_eq!(queue.get(&id).unwrap().attempts, attempt);
        }
        assert!(
            queue
                .claim(&lib, &id, &Probe::new(std::process::id(), &[]))
                .unwrap()
                .is_none()
        );
        let job = queue.get(&id).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.attempts, MAX_ATTEMPTS);
        assert_eq!(job.error.as_deref(), Some("worker crashed"));
    }

    #[test]
    fn claimed_job_is_the_record_its_claim_wrote() {
        let (_tmp, lib, q) = setup();
        let request = |n: u32| {
            lib.write(|tx| q.request(tx, "import", "race", |_| Ok(serde_json::json!({ "n": n }))))
                .unwrap()
        };
        let id = request(1).id;
        // A scheduler read the job (input A) and decided to run it…
        let planned = q.get(&id).unwrap();
        assert_eq!(planned.input["n"], 1);
        // …and a request refreshed its input (B) before the claim.
        request(2);
        let lease = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        let claimed = lease.claimed_job();
        assert_eq!(
            claimed.input["n"], 2,
            "the run gets B, not the earlier read"
        );
        assert_eq!((claimed.state, claimed.attempts), (JobState::Running, 0));
        assert_eq!(claimed.lease.as_ref().unwrap().token, lease.token());
        assert_eq!(claimed.lease.as_ref().unwrap().pid, 100);
        let stored = q.get(&id).unwrap();
        assert_eq!(
            (
                &stored.input,
                stored.state,
                stored.attempts,
                &stored.created_at
            ),
            (
                &claimed.input,
                claimed.state,
                claimed.attempts,
                &claimed.created_at
            )
        );

        // A request after the claim leaves this run's input alone; the
        // holder sees it at its next lease-checked update.
        request(3);
        assert_eq!(lease.claimed_job().input["n"], 2);
        let seen = lib
            .write(|tx| lease.update_in(tx, Some(Next::Done), |input| Ok(input["n"].clone())))
            .unwrap();
        assert_eq!(seen, 3);
        lease.release(&lib).unwrap();

        // A takeover's record carries the crashed run's attempt.
        let id = enqueue(&lib, &q, "taken-over");
        drop(q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap());
        let taker = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().unwrap();
        assert_eq!(taker.claimed_job().attempts, 1);
        assert_eq!(taker.claimed_job().input["path"], "taken-over");
    }

    #[test]
    fn an_unreadable_neighbour_never_blocks_healthy_jobs() {
        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[]);
        let healthy = enqueue(&lib, &q, "healthy");
        let bad = JobId::for_key("import", "broken");
        fs::create_dir_all(q.job_dir(&bad)).unwrap();
        fs::write(q.job_dir(&bad).join(JOB_JSON), b"{ not json").unwrap();

        let snapshot = q.snapshot().unwrap();
        let ids: Vec<&JobId> = snapshot.jobs.iter().map(|j| &j.id).collect();
        assert_eq!(ids, [&healthy]);
        assert_eq!(snapshot.invalid.len(), 1);
        assert_eq!(snapshot.invalid[0].id, bad);
        assert_eq!(snapshot.invalid[0].path, q.job_dir(&bad).join(JOB_JSON));
        assert_eq!(q.jobs().unwrap().len(), 1);
        assert_eq!(q.list("import").unwrap().len(), 1);
        assert_eq!(q.jobs_ahead(&healthy).unwrap(), 0);
        q.check_meeting_idle(&sample_meeting()).unwrap();
        assert!(
            lib.write(|tx| q.fail_exhausted(tx, &probe))
                .unwrap()
                .is_empty()
        );

        // The healthy job runs and is cleaned up as usual.
        let lease = q.claim(&lib, &healthy, &probe).unwrap().unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();
        assert_eq!(
            lib.write(|tx| q.remove_finished(tx, "import", &probe))
                .unwrap(),
            1
        );

        // The unreadable one is never claimed or removed by accident.
        assert_eq!(q.claim(&lib, &bad, &probe).unwrap_err().code(), "schema");
        assert!(q.job_dir(&bad).join(JOB_JSON).is_file());

        // Quarantine moves it aside whole; then it can be requested again.
        assert_eq!(
            lib.write(|tx| q.quarantine_invalid(tx, &healthy)).unwrap(),
            None
        );
        let moved = lib
            .write(|tx| q.quarantine_invalid(tx, &bad))
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(moved.join(JOB_JSON)).unwrap(), b"{ not json");
        assert!(moved.starts_with(q.dir().join(Queue::QUARANTINE_DIR)));
        assert!(!q.job_dir(&bad).exists());
        assert!(q.snapshot().unwrap().invalid.is_empty());
        assert_eq!(enqueue(&lib, &q, "broken"), bad);
        assert!(q.claim(&lib, &bad, &probe).unwrap().is_some());

        // A folder holding the only copy of a moved original stays put.
        let kept = JobId::for_key("import", "broken-move");
        fs::create_dir_all(q.job_dir(&kept)).unwrap();
        fs::write(q.job_dir(&kept).join(JOB_JSON), b"[").unwrap();
        fs::write(q.job_dir(&kept).join(MOVE_JOURNAL), b"{}").unwrap();
        let err = lib.write(|tx| q.quarantine_invalid(tx, &kept)).unwrap_err();
        assert_eq!(err.code(), "already_exists");
        assert!(q.job_dir(&kept).join(MOVE_JOURNAL).is_file());
    }

    #[test]
    fn r14_remove_finished_keeps_a_stalled_live_holder() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "stalled");
        let probe = Probe::new(100, &[]);
        let mut holder = q.claim(&lib, &id, &probe).unwrap().unwrap();
        holder.stop_heartbeat();
        holder.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        age_lease(&q, &id, q.stale_after() + Duration::from_secs(1));

        let removed = lib
            .write(|tx| q.remove_finished(tx, "import", &probe))
            .unwrap();
        assert_eq!(removed, 0, "a stalled holder may still write to its folder");
        assert!(q.job_dir(&id).join(JOB_JSON).is_file());

        let exited = Probe::new(200, &[]);
        let removed = lib
            .write(|tx| q.remove_finished(tx, "import", &exited))
            .unwrap();
        assert_eq!(removed, 1, "an expired lease whose holder exited is free");
        assert!(!q.job_dir(&id).exists());
    }

    #[test]
    fn both_import_kinds_exclude_live_holders_of_the_same_recording() {
        let (_tmp, lib, q) = setup();
        let sha = "a".repeat(64);
        let [meeting, audio] = IMPORT_KINDS.map(|kind| {
            lib.write(|tx| q.enqueue(tx, kind, &sha, serde_json::json!({})))
                .unwrap()
        });
        assert_ne!(meeting, audio);
        let me = Probe::new(100, &[]);
        let mut lease = q.claim(&lib, &meeting, &me).unwrap().unwrap();
        assert!(q.claim(&lib, &audio, &me).unwrap().is_none());
        // Stale for commits but the process may still write files.
        lease.stop_heartbeat();
        let mut stale = q.get(&meeting).unwrap();
        stale.lease.as_mut().unwrap().renewed_at = now() - TimeDelta::seconds(30);
        q.write_job(&stale).unwrap();
        assert!(!q.is_held(&stale, &me));
        fs::write(q.job_dir(&audio).join(MOVE_JOURNAL), "{}").unwrap();
        assert!(
            q.claim_due_move_recovery(&lib, &audio, &me)
                .unwrap()
                .is_none()
        );
        let other = Probe::new(200, &[]);
        let active = q
            .claim_due_move_recovery(&lib, &audio, &other)
            .unwrap()
            .unwrap();
        assert!(q.claim(&lib, &meeting, &other).unwrap().is_none());
        active.release(&lib).unwrap();
    }

    #[test]
    fn leases_out_of_line_with_the_clock_are_taken_over_but_stay_fenced() {
        let (_tmp, lib, q) = setup();
        for (key, offset) in [
            // Stamped before a sleep (or a forward jump of the clock).
            ("slept", -TimeDelta::hours(1)),
            // Stamped before the clock went back.
            ("clock-back", TimeDelta::hours(1)),
        ] {
            let id = enqueue(&lib, &q, key);
            let mut holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
            holder.stop_heartbeat();
            let mut job = q.get(&id).unwrap();
            job.lease.as_mut().unwrap().renewed_at = now() + offset;
            q.write_job(&job).unwrap();
            assert!(!q.busy("import", key).unwrap(), "{key}");
            // PID 100 looks alive (the holder, or a reused PID).
            let taker = q
                .claim(&lib, &id, &Probe::new(200, &[100]))
                .unwrap()
                .unwrap();
            assert_eq!(taker.claimed_job().attempts, 1, "{key}");
            let err = holder
                .commit(&lib, JobState::Done, |_, _| Ok(()))
                .unwrap_err();
            assert_eq!(err.code(), "lease_lost", "{key}");
            taker.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
            assert_eq!(q.get(&id).unwrap().state, JobState::Done);
        }
        // A stamp only slightly ahead (clocks agree within the stale window)
        // is still held.
        let id = enqueue(&lib, &q, "slightly-ahead");
        let mut holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        holder.stop_heartbeat();
        let mut job = q.get(&id).unwrap();
        job.lease.as_mut().unwrap().renewed_at = now() + TimeDelta::milliseconds(50);
        q.write_job(&job).unwrap();
        assert!(
            q.claim(&lib, &id, &Probe::new(200, &[100]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn snapshot_ranks_match_jobs_ahead() {
        let (_tmp, lib, q) = setup();
        let a = enqueue(&lib, &q, "a");
        std::thread::sleep(Duration::from_millis(5));
        let b = enqueue(&lib, &q, "b");
        std::thread::sleep(Duration::from_millis(5));
        let c = enqueue(&lib, &q, "c");
        let _held = q.claim(&lib, &a, &Probe::new(100, &[])).unwrap().unwrap();
        let snapshot = q.snapshot().unwrap();
        let ranks = snapshot.ranks();
        assert_eq!(ranks, HashMap::from([(b.clone(), 0), (c.clone(), 1)]));
        for id in [&a, &b, &c] {
            assert_eq!(snapshot.jobs_ahead(id), q.jobs_ahead(id).unwrap(), "{id}");
            assert_eq!(ranks.get(id).copied().unwrap_or(0), snapshot.jobs_ahead(id));
        }
        assert!(!snapshot.is_waiting(&snapshot.jobs[0]));
    }

    #[test]
    fn renewals_keep_the_persisted_lease_layout() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "renewed");
        let holder = q.claim(&lib, &id, &Probe::new(100, &[])).unwrap().unwrap();
        let claimed_at = holder.claimed_job().lease.as_ref().unwrap().renewed_at;
        assert!(wait_until(BEAT * 10, || {
            q.get(&id).unwrap().lease.unwrap().renewed_at > claimed_at
        }));
        let raw = fs::read(q.job_dir(&id).join(JOB_JSON)).unwrap();
        assert!(!raw.windows(3).any(|w| w == b"\n  "), "compact record");
        // Readers of the stored record (any version) find the same fields.
        let stored: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(stored["lease"]["pid"], 100);
        assert_eq!(stored["lease"]["token"], holder.token());
        assert!(stored["lease"]["renewed_at"].is_string());
        assert_eq!(stored["state"], "running");
        let job: Job = serde_json::from_slice(&raw).unwrap();
        assert_eq!(job.input, holder.claimed_job().input);
    }

    #[test]
    fn r66_checkpoint_rewrite_preserves_equal_length_middle_edit() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "hints");
        let mut data = vec![b'a'; (2 << 20) + 512];
        q.write_metadata(&id, "hints.json", &data).unwrap();
        let path = q.job_dir(&id).join("hints.json");
        data[(1 << 20) + 32] = b'Z';
        fs::write(&path, &data).unwrap();
        let err = q
            .write_metadata(&id, "hints.json", b"new checkpoint")
            .unwrap_err();
        assert!(err.to_string().contains("hints.json"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), data);

        // An old sampled Mark::File on a >2 MiB file is insufficient to overwrite.
        let sampled = crate::ledger::bytes_mark(&data);
        assert!(crate::ledger::check_file_write(&path, Some(&sampled)).is_err());
    }

    #[test]
    fn r65_job_metadata_preserves_unlisted_and_changed_hints() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "hints");
        let path = q.job_dir(&id).join("hints.json");
        for listed in [false, true] {
            if listed {
                q.write_metadata(&id, "hints.json", b"first").unwrap();
                q.write_metadata(&id, "hints.json", b"second").unwrap();
            }
            fs::write(&path, b"restored").unwrap();
            let result = q.write_metadata(&id, "hints.json", b"replacement");
            assert_eq!(fs::read(&path).unwrap(), b"restored");
            assert!(result.unwrap_err().to_string().contains("hints.json"));
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn sweep_removes_orphan_temps_in_job_folders() {
        let (_tmp, lib, q) = setup();
        let id = enqueue(&lib, &q, "sweep");
        let dead = q.job_dir(&id).join(".job.json.tmp-4242-0000000a");
        let own = q.job_dir(&id).join(".job.json.tmp-100-0000000b");
        let hints = q.job_dir(&id).join("hints.json");
        for f in [&dead, &own, &hints] {
            fs::write(f, b"x").unwrap();
        }
        let removed = lib
            .write(|tx| q.sweep_orphan_temps(tx, &Probe::new(100, &[]), Duration::ZERO))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!dead.exists() && own.exists() && hints.exists());
        assert_eq!(q.get(&id).unwrap().state, JobState::Queued);
    }

    #[test]
    fn lease_freshness_is_two_sided_and_held_needs_a_live_holder() {
        let at = now();
        let stale = TimeDelta::seconds(15);
        let lease = |offset: TimeDelta| Lease {
            pid: 100,
            token: "t".into(),
            renewed_at: at + offset,
        };
        let alive = Probe::new(1, &[100]);
        let gone = Probe::new(1, &[]);
        for (offset, fresh) in [
            (TimeDelta::zero(), true),
            (-stale, true),
            (stale, true),
            (-stale - TimeDelta::seconds(1), false),
            (stale + TimeDelta::seconds(1), false),
        ] {
            let l = lease(offset);
            assert_eq!(l.is_fresh(at, stale), fresh, "{offset}");
            assert_eq!(l.is_held(at, stale, &alive), fresh, "{offset}");
            assert!(!l.is_held(at, stale, &gone), "{offset}");
        }
    }

    /// A holder stopped on purpose hands its job back without spending an
    /// attempt, and only its own lease is touched: another PID or token, a
    /// live PID named without a token, a takeover's lease or a revoked one
    /// stay as they are; a stopped interactive run is failed for good.
    #[test]
    fn planned_stop_hands_the_job_back_without_an_attempt() {
        let (_tmp, lib, q) = setup();
        let worker = Probe::new(100, &[]);
        let gone = Probe::new(1, &[]);
        let id = enqueue(&lib, &q, "stopped");
        let stop = |pid: u32, token: Option<&str>, probe: &Probe| {
            lib.write(|tx| q.release_stopped_holder(tx, &id, pid, token, probe))
                .unwrap()
        };
        let held = q.claim(&lib, &id, &worker).unwrap().unwrap();
        let token = held.token().to_owned();
        let created_at = held.claimed_job().created_at;
        // Stopped: the heartbeat ends, the lease stays in `job.json`.
        drop(held);
        assert_eq!(stop(200, None, &gone), StoppedRelease::NotHeld);
        assert_eq!(stop(100, Some("another"), &gone), StoppedRelease::NotHeld);
        assert_eq!(stop(100, None, &worker), StoppedRelease::HolderAlive);
        assert_eq!(q.get(&id).unwrap().lease.unwrap().token, token);
        assert_eq!(stop(100, Some(&token), &gone), StoppedRelease::Released);
        let job = q.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
        assert!(job.lease.is_none());
        assert_eq!(job.created_at, created_at, "keeps its place");
        assert!(job.is_claimable());
        assert_eq!(stop(100, None, &gone), StoppedRelease::NotHeld);

        // A crashed holder's lease taken over: the taker's, never released
        // by the stop of the dead one; the takeover alone spent an attempt.
        drop(q.claim(&lib, &id, &worker).unwrap().unwrap());
        let taker = q.claim(&lib, &id, &Probe::new(200, &[])).unwrap().unwrap();
        assert_eq!(stop(100, None, &gone), StoppedRelease::NotHeld);
        assert_eq!(q.get(&id).unwrap().lease.unwrap().token, taker.token());
        let taken = taker.token().to_owned();
        drop(taker);
        assert_eq!(stop(200, Some(&taken), &gone), StoppedRelease::Released);
        assert_eq!(q.get(&id).unwrap().attempts, 1);

        // Revoked meanwhile: stays revoked.
        drop(q.claim(&lib, &id, &worker).unwrap().unwrap());
        lib.write(|tx| q.revoke(tx, &id, &gone)).unwrap();
        assert_eq!(stop(100, None, &gone), StoppedRelease::NotHeld);
        let job = q.get(&id).unwrap();
        assert_eq!(
            (job.state, job.error.as_deref()),
            (JobState::Failed, Some(REVOKED))
        );

        let interactive = lib
            .write(|tx| {
                q.enqueue(
                    tx,
                    "enrich",
                    "m-1",
                    serde_json::json!({ "interactive": true }),
                )
            })
            .unwrap();
        let held = q.claim(&lib, &interactive, &worker).unwrap().unwrap();
        let token = held.token().to_owned();
        drop(held);
        let stopped = lib
            .write(|tx| q.release_stopped_holder(tx, &interactive, 100, Some(&token), &gone))
            .unwrap();
        assert_eq!(stopped, StoppedRelease::Interrupted);
        let job = q.get(&interactive).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert!(!job.is_claimable(), "never re-run by a worker");
    }

    /// R18A-4 / Part 7 probe: a move whose files could not be checked
    /// spends no attempt and waits [`MOVE_RECOVERY_RETRY`] before a
    /// scheduler or an ordinary claim takes it again; an explicit recovery
    /// does not wait, and a second blocked check pushes the deadline on.
    #[test]
    fn a_blocked_move_recovery_waits_for_its_deadline_except_explicitly() {
        let (_tmp, lib, q) = setup();
        let me = Probe::new(100, &[]);
        let job = lib
            .write(|tx| q.enqueue(tx, IMPORT_KIND, "sha-move", serde_json::json!({})))
            .unwrap();
        fs::write(q.job_dir(&job).join(MOVE_JOURNAL), "{}").unwrap();
        let mut deadline = None;
        for pass in 0..2 {
            let h = q.claim_move_recovery(&lib, &job, &me).unwrap().unwrap();
            let before = now();
            h.defer_move_recovery(&lib, "could not be checked").unwrap();
            h.release(&lib).unwrap();
            let blocked = q.get(&job).unwrap();
            assert_eq!((blocked.state, blocked.attempts), (JobState::Failed, 0));
            let due = blocked.not_before.expect("a deadline");
            let delay = TimeDelta::from_std(MOVE_RECOVERY_RETRY).unwrap();
            assert!(due >= before + delay && due <= now() + delay, "pass {pass}");
            assert!(deadline.is_none_or(|d| due >= d));
            deadline = Some(due);
            let work = q.snapshot().unwrap().pending_work(&me, &|_| Duration::ZERO);
            assert!(!work.runnable.contains(&job), "pass {pass}: {work:?}");
            assert_eq!(work.wake_at, Some(due));
            let snap = q.snapshot().unwrap();
            let moves = q.pending_move_recoveries(&snap, &me);
            assert!(moves.runnable.is_empty());
            assert_eq!(moves.wake_at, Some(due));
            assert_eq!(
                q.pending_move_recoveries(&snap.with_at(due), &me).runnable,
                std::slice::from_ref(&job)
            );
            assert!(
                q.claim_due_move_recovery(&lib, &job, &me)
                    .unwrap()
                    .is_none()
            );
            assert!(q.claim(&lib, &job, &me).unwrap().is_none(), "pass {pass}");
        }
    }

    /// The polling scheduler's view: a failed job with attempts left is
    /// retried after its delay, a `not_before` is kept, held jobs and jobs
    /// failed for good are not offered, a dead interactive holder's job is
    /// exhausted.
    #[test]
    fn pending_work_retries_failed_jobs_after_their_delay_and_keeps_not_before() {
        let (_tmp, lib, q) = setup();
        let me = Probe::new(100, &[]);
        let queued = enqueue(&lib, &q, "queued");
        let failed = enqueue(&lib, &q, "failed");
        let h = q.claim(&lib, &failed, &me).unwrap().unwrap();
        h.fail(&lib, "transient").unwrap();
        h.release(&lib).unwrap();
        let waiting = enqueue(&lib, &q, "waiting");
        let h = q.claim(&lib, &waiting, &me).unwrap().unwrap();
        let later = now() + TimeDelta::hours(2);
        lib.write(|tx| {
            h.update_in(
                tx,
                Some(Next::Requeue {
                    not_before: Some(later),
                }),
                |_| Ok(()),
            )
        })
        .unwrap();
        h.release(&lib).unwrap();
        let held = enqueue(&lib, &q, "held");
        let holder = q.claim(&lib, &held, &me).unwrap().unwrap();
        let interactive = lib
            .write(|tx| {
                q.enqueue(
                    tx,
                    "enrich",
                    "m-1",
                    serde_json::json!({ "interactive": true }),
                )
            })
            .unwrap();
        drop(
            q.claim(&lib, &interactive, &Probe::new(300, &[]))
                .unwrap()
                .unwrap(),
        );
        failed_for_good_job(&lib, &q, "for-good", &me, "again");

        let mut snapshot = q.snapshot().unwrap();
        // This plans at the held job's real renewal. Concurrent fsync work
        // must not turn the fixture's 30 ms lease into an accidental expiry.
        snapshot.at = snapshot
            .jobs
            .iter()
            .find(|job| job.id == held)
            .unwrap()
            .lease
            .as_ref()
            .unwrap()
            .renewed_at;
        let not_before = q.get(&waiting).unwrap().not_before;
        let now_work = snapshot.pending_work(&me, &|_: u32| Duration::ZERO);
        assert_eq!(now_work.runnable, vec![queued.clone(), failed.clone()]);
        assert_eq!(now_work.exhausted, vec![interactive]);
        assert_eq!(now_work.wake_at, not_before);

        let backoff = snapshot.pending_work(&me, &|_: u32| Duration::from_secs(3600));
        assert_eq!(backoff.runnable, vec![queued]);
        let retry_at = q.get(&failed).unwrap().updated_at + TimeDelta::hours(1);
        assert_eq!(
            backoff.wake_at,
            Some(retry_at),
            "the earlier of retry and not_before"
        );
        drop(holder);
    }

    #[test]
    fn clock_rollback_does_not_keep_postponing_a_retry() {
        let (_tmp, lib, q) = setup();
        let me = Probe::new(100, &[]);
        let failed = enqueue(&lib, &q, "failed");
        let h = q.claim(&lib, &failed, &me).unwrap().unwrap();
        h.fail(&lib, "transient").unwrap();
        h.release(&lib).unwrap();
        let mut snapshot = q.snapshot().unwrap();
        snapshot.at = snapshot.jobs[0].updated_at - TimeDelta::hours(1);
        for _ in 0..2 {
            let work = snapshot.pending_work(&me, &|_| Duration::from_secs(10));
            assert_eq!(work.runnable, std::slice::from_ref(&failed));
            snapshot.at += TimeDelta::seconds(10);
        }
        let later = snapshot.at + TimeDelta::minutes(1);
        snapshot.jobs[0].not_before = Some(later);
        let work = snapshot.pending_work(&me, &default_retry_delay);
        assert!(work.runnable.is_empty());
        assert_eq!(work.wake_at, Some(later));
    }

    fn finished(lib: &Library, q: &Queue, kind: &str, key: &str, probe: &Probe) -> JobId {
        let id = lib
            .write(|tx| q.enqueue(tx, kind, key, serde_json::json!({ "path": key })))
            .unwrap();
        let h = q.claim(lib, &id, probe).unwrap().unwrap();
        h.commit(lib, JobState::Done, |_, _| Ok(())).unwrap();
        h.release(lib).unwrap();
        id
    }

    fn failed_for_good_job(lib: &Library, q: &Queue, key: &str, probe: &Probe, msg: &str) -> JobId {
        let id = enqueue(lib, q, key);
        for _ in 0..MAX_ATTEMPTS {
            let h = q.claim(lib, &id, probe).unwrap().unwrap();
            h.fail(lib, msg).unwrap();
            h.release(lib).unwrap();
        }
        id
    }

    /// `queue prune` removes only finished jobs no one needs, the dry run
    /// predicts exactly that, and every protected folder is kept with its
    /// reason: the only copy of a moved file, a failed job's staged files,
    /// a retryable job, a live or revoked holder, an unreadable record and
    /// a folder without one. Quarantine moves a record, never deletes it.
    #[test]
    fn prune_removes_only_unprotected_finished_jobs_and_the_dry_run_agrees() {
        let (_tmp, lib, q) = setup();
        let me = Probe::new(100, &[500]);
        let done = finished(&lib, &q, "import", "done", &me);
        let moved = finished(&lib, &q, "import", "moved", &me);
        fs::write(q.job_dir(&moved).join(MOVE_JOURNAL), b"{}").unwrap();
        let dead_end = failed_for_good_job(&lib, &q, "dead-end", &me, "failed");
        let staged = failed_for_good_job(&lib, &q, "staged", &me, "failed");
        fs::write(q.job_dir(&staged).join("audio.wav"), b"synthetic").unwrap();
        let retryable = enqueue(&lib, &q, "retry");
        let h = q.claim(&lib, &retryable, &me).unwrap().unwrap();
        h.fail(&lib, "transient").unwrap();
        h.release(&lib).unwrap();
        let held = enqueue(&lib, &q, "held");
        let holder = q.claim(&lib, &held, &me).unwrap().unwrap();
        holder.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        let revoked = enqueue(&lib, &q, "revoked");
        drop(
            q.claim(&lib, &revoked, &Probe::new(500, &[]))
                .unwrap()
                .unwrap(),
        );
        lib.write(|tx| q.revoke(tx, &revoked, &me)).unwrap();
        enqueue(&lib, &q, "queued");
        let unreadable = JobId::for_key("import", "garbled");
        fs::create_dir_all(q.job_dir(&unreadable)).unwrap();
        fs::write(q.job_dir(&unreadable).join(JOB_JSON), b"{ garbled").unwrap();
        let empty = JobId::for_key("import", "interrupted");
        fs::create_dir_all(q.job_dir(&empty)).unwrap();
        let foreign = JobId::for_key("import", "foreign");
        fs::create_dir_all(q.job_dir(&foreign)).unwrap();
        fs::write(q.job_dir(&foreign).join("notes.txt"), b"synthetic").unwrap();

        let criteria = PruneCriteria {
            failed: true,
            ..PruneCriteria::default()
        };
        let plan = q.prune_plan(&me, &criteria).unwrap();
        assert!(
            q.job_dir(&done).exists() && q.job_dir(&empty).exists(),
            "a plan changes nothing"
        );
        let applied = lib.write(|tx| q.prune(tx, &me, &criteria)).unwrap();
        assert!(plan.dry_run && !applied.dry_run);
        assert_eq!(plan.removed, applied.removed);
        assert_eq!(plan.kept, applied.kept);
        assert_eq!((plan.empty_folders, applied.empty_folders), (1, 1));
        let removed: Vec<JobId> = applied.removed.iter().map(|j| j.id.clone()).collect();
        assert_eq!(removed, vec![done.clone(), dead_end.clone()]);
        let reason = |id: &JobId| applied.kept.iter().find(|k| k.id == *id).map(|k| k.reason);
        for (id, why) in [
            (&moved, PruneKeep::OnlyCopy),
            (&staged, PruneKeep::HoldsFiles),
            (&retryable, PruneKeep::Retryable),
            (&held, PruneKeep::Held),
            (&revoked, PruneKeep::RevokedHolder),
            (&unreadable, PruneKeep::Unreadable),
            (&foreign, PruneKeep::NoRecord),
        ] {
            assert_eq!(reason(id), Some(why), "{id}");
            assert!(q.job_dir(id).exists(), "{id}");
        }
        assert_eq!(applied.kept.len(), 7);
        assert!(applied.quarantined.is_empty() && applied.remaining == 0);
        for id in [&done, &dead_end, &empty] {
            assert!(!q.job_dir(id).exists(), "{id}");
        }
        let report = serde_json::to_string(&applied).unwrap();
        assert!(!report.contains(&q.dir().display().to_string()), "no paths");

        let quarantine = PruneCriteria {
            done: false,
            quarantine_invalid: true,
            ..PruneCriteria::default()
        };
        let r = lib.write(|tx| q.prune(tx, &me, &quarantine)).unwrap();
        assert_eq!(r.quarantined, vec![unreadable.clone()]);
        assert!(!q.job_dir(&unreadable).exists());
        let moved_aside: Vec<_> = fs::read_dir(q.dir().join(Queue::QUARANTINE_DIR))
            .unwrap()
            .map(|e| e.unwrap().path().join(JOB_JSON))
            .collect();
        assert_eq!(moved_aside.len(), 1);
        assert_eq!(fs::read(&moved_aside[0]).unwrap(), b"{ garbled");
        holder.release(&lib).unwrap();
    }

    /// A plan is no promise: a job requested again after it was planned
    /// is live work when the prune runs, and stays.
    #[test]
    fn prune_decides_again_when_it_runs() {
        let (_tmp, lib, q) = setup();
        let me = Probe::new(100, &[]);
        let id = finished(&lib, &q, "import", "again", &me);
        let plan = q.prune_plan(&me, &PruneCriteria::default()).unwrap();
        assert_eq!(plan.removed.len(), 1);
        lib.write(|tx| {
            q.restart_finished(
                tx,
                "import",
                "again",
                serde_json::json!({ "path": "again" }),
            )
        })
        .unwrap();
        let applied = lib
            .write(|tx| q.prune(tx, &me, &PruneCriteria::default()))
            .unwrap();
        assert!(applied.removed.is_empty());
        assert_eq!(q.get(&id).unwrap().state, JobState::Queued);
    }

    /// Kinds, age and the limit bound what one run removes; the rest is
    /// counted for a later run, oldest first.
    #[test]
    fn prune_is_bounded_by_kind_age_and_limit() {
        let (_tmp, lib, q) = setup();
        let me = Probe::new(100, &[]);
        let a = finished(&lib, &q, "import", "a", &me);
        let b = finished(&lib, &q, "import", "b", &me);
        let c = finished(&lib, &q, "import", "c", &me);
        let other = finished(&lib, &q, "other", "k", &me);
        let ids = |r: &PruneReport| r.removed.iter().map(|j| j.id.clone()).collect::<Vec<_>>();

        let young = PruneCriteria {
            min_age: Duration::from_secs(3600),
            ..PruneCriteria::default()
        };
        let r = lib.write(|tx| q.prune(tx, &me, &young)).unwrap();
        assert!(r.removed.is_empty());
        assert!(r.kept.iter().all(|k| k.reason == PruneKeep::TooRecent));
        assert_eq!(r.kept.len(), 4);

        let only_other = PruneCriteria {
            kinds: vec!["other".into()],
            ..PruneCriteria::default()
        };
        assert_eq!(
            ids(&lib.write(|tx| q.prune(tx, &me, &only_other)).unwrap()),
            vec![other]
        );

        let two = PruneCriteria {
            limit: 2,
            ..PruneCriteria::default()
        };
        let r = lib.write(|tx| q.prune(tx, &me, &two)).unwrap();
        assert_eq!((ids(&r), r.remaining), (vec![a, b], 1));
        let r = lib.write(|tx| q.prune(tx, &me, &two)).unwrap();
        assert_eq!((ids(&r), r.remaining), (vec![c], 0));
    }

    #[test]
    fn active_snapshot_keeps_the_first_nonignored_job_in_queue_order() {
        use serde_json::json;

        let mut imported = sample_meeting();
        imported.source_id = Some("recording:s-own".into());
        let id = imported.id.as_str();
        let hash = &imported.recording.as_ref().unwrap().sha256;
        let mut recorded = imported.clone();
        recorded.source = crate::schema::Source::Recording;
        let mut other = imported.clone();
        other.id = MeetingId::parse("m-0000aa").unwrap();
        other.source_id = None;
        other.recording = None;

        let job = |kind: &str, key: &str, input: serde_json::Value| -> Job {
            serde_json::from_value(json!({
                "id": JobId::for_key(kind, key), "kind": kind, "key": key,
                "input": input, "state": "queued", "created_at": now(), "updated_at": now(),
            }))
            .unwrap()
        };
        let snapshot = ActiveJobSnapshot {
            jobs: vec![
                job(MANIFEST_KIND, hash, json!(null)), // ambiguous, not a positive match
                job(CONFIRM_KIND, &format!("{id}/S1"), json!({"meeting_id": id})),
                job(PLAYBACK_KIND, &format!("{}/{hash}", other.id), json!({})),
                job(ENRICH_KIND, id, json!({"meeting_id": 42})),
                job(RECORD_PROVISIONAL_KIND, "s-own@mic3", json!(null)),
                job(
                    MANIFEST_KIND,
                    "recording:s-own",
                    json!({"source_id": "recording:s-own"}),
                ),
                job(TEMPLATE_KIND, &format!("{id}/t"), json!(null)),
                job(REPROCESS_KIND, id, json!({"meeting_id": other.id})),
                job(
                    "future-kind",
                    "opaque",
                    json!({"meeting_id": "bad", "sha256": hash}),
                ),
            ],
            ..Default::default()
        };
        // Peel away each winning kind so the next check has to choose
        // again between repeated IDs and the other forms of evidence.
        for meeting in [&imported, &recorded, &other] {
            let mut ignored = Vec::new();
            loop {
                let expected = snapshot.jobs.iter().find(|job| {
                    !ignored.contains(&job.kind.as_str()) && job_refers_to(job, meeting)
                });
                assert_eq!(snapshot.first_blocker(meeting, &ignored), expected);
                let Some(job) = expected else { break };
                ignored.push(job.kind.as_str());
            }
        }
    }

    #[test]
    fn active_snapshot_indexes_only_on_reuse_and_never_across_snapshots() {
        let (_tmp, lib, q) = setup();
        let meeting = sample_meeting();
        let add = |key| {
            lib.write(|tx| q.enqueue(tx, ENRICH_KIND, key, serde_json::Value::Null))
                .unwrap();
        };
        add("m-000001");
        add("m-000002");
        let active = Queue::active_jobs_readonly(lib.root()).unwrap();
        active.check_meeting_idle_except(&meeting, &[]).unwrap();
        assert!(active.index.get().is_none());
        active.check_meeting_idle_except(&meeting, &[]).unwrap();
        assert_eq!(active.index.get().unwrap().by_meeting.len(), 2);

        add(meeting.id.as_str());
        active.check_meeting_idle_except(&meeting, &[]).unwrap();
        assert!(matches!(
            q.check_meeting_idle(&meeting),
            Err(Error::LibraryBusy(_))
        ));
        let fresh = q.active_jobs().unwrap();
        fresh
            .check_meeting_idle_except(&meeting, &[ENRICH_KIND])
            .unwrap();
        assert!(matches!(
            fresh.check_meeting_idle_except(&meeting, &[]),
            Err(Error::LibraryBusy(_))
        ));
    }

    /// The ownership rule of a record that cannot be read: its kind and
    /// key name what it works on even when its input is lost (a final
    /// record job is its session's); a kind working on a voice model names
    /// another target; an unknown kind keyed by no identifier, with nothing
    /// in its input, names nothing.
    #[test]
    fn kind_and_key_name_a_job_whose_input_is_lost() {
        use crate::cleanup::{Ownership, job_owner};
        let mut meeting = sample_meeting();
        meeting.source = crate::schema::Source::Recording;
        meeting.source_id = Some("recording:s-own".into());
        let sha = meeting.recording.as_ref().unwrap().sha256.clone();
        let session = CleanupTarget::Session("s-own");
        let meeting_t = CleanupTarget::Meeting(&meeting);
        let lost = serde_json::Value::Null;
        let mine = Ownership::from_evidence(true, true);
        let another = Ownership::from_evidence(false, true);
        let unknown = Ownership::from_evidence(false, false);
        for (kind, key, target, owner) in [
            (RECORD_FINAL_KIND, "s-own", &session, mine),
            (RECORD_FINAL_KIND, "s-own", &meeting_t, mine),
            (
                RECORD_PROVISIONAL_KIND,
                "s-own@mic3.system2",
                &session,
                mine,
            ),
            (RECORD_FINAL_KIND, "s-other", &session, another),
            (IMPORT_KIND, sha.as_str(), &meeting_t, mine),
            (IMPORT_OTHER_AUDIO_KIND, sha.as_str(), &meeting_t, mine),
            (IMPORT_KIND, &"c".repeat(64), &meeting_t, another),
            (IMPORT_KIND, &"c".repeat(64), &session, another),
            (ENRICH_KIND, "m-0000aa", &meeting_t, another),
            (
                crate::learning::REIDENTIFY_KIND,
                "model",
                &meeting_t,
                another,
            ),
            ("newer-kind", "opaque", &meeting_t, unknown),
            ("newer-kind", "opaque", &session, unknown),
        ] {
            assert_eq!(
                job_owner(kind, key, &lost, target),
                owner,
                "{kind} {key} for {target}"
            );
        }
        assert_eq!(
            job_owner(
                "newer-kind",
                "opaque",
                &serde_json::json!({"session_id": "s-own"}),
                &session
            ),
            mine
        );
        let job = Job {
            id: JobId::for_key(RECORD_FINAL_KIND, "s-own"),
            kind: RECORD_FINAL_KIND.into(),
            key: "s-own".into(),
            input: serde_json::json!({}),
            profile: None,
            state: JobState::Failed,
            lease: None,
            progress: None,
            attempts: 0,
            error: None,
            created_at: now(),
            started_at: None,
            updated_at: now(),
            generation_run: None,
            keeps: None,
            not_before: None,
            owned_staging: true,
            owned_files: BTreeMap::new(),
            pending_metadata: BTreeMap::new(),
            stage_ids: BTreeMap::new(),
            private_outputs: BTreeMap::new(),
            move_attempt: None,
            recording_recovery: Vec::new(),
            recording_source_verified: false,
            partial_rescue_saved_token: None,
            dismissed_attempt: None,
        };
        assert_eq!(job.owner(&session), mine);
        assert!(job_refers_to(&job, &meeting));
        assert_eq!(job.owner(&CleanupTarget::Session("s-other")), another);
    }

    #[test]
    fn r59_queue_cleanup_and_prune_leave_unlisted_audio_in_current_job_folder() {
        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[]);

        // Finished current job with an unlisted audio file restored into it.
        let done_id = finished(&lib, &q, IMPORT_KIND, "done-unlisted", &probe);
        let done_dir = q.job_dir(&done_id);
        let owned = done_dir.join("owned.wav");
        fs::write(&owned, b"owned staged audio").unwrap();
        lib.write(|tx| q.record_owned_file(tx, &done_id, &owned))
            .unwrap();
        let restored = done_dir.join("restored.wav");
        fs::write(&restored, b"restored audio").unwrap();

        let finished = lib
            .write(|tx| q.remove_finished_preserving_report(tx, "import", &probe, &[]))
            .unwrap();
        assert_eq!(finished.removed, 0);
        assert!(
            finished.kept.iter().any(|k| k.path == done_dir),
            "{finished:?}"
        );
        assert!(!owned.exists(), "listed, marked child should be removed");
        assert_eq!(fs::read(&restored).unwrap(), b"restored audio");

        let plan = q.prune_plan(&probe, &PruneCriteria::default()).unwrap();
        assert!(plan.removed.is_empty(), "{plan:?}");
        assert!(
            plan.kept
                .iter()
                .any(|k| k.id == done_id && k.reason == PruneKeep::HoldsFiles),
            "{plan:?}"
        );
        let pruned = lib
            .write(|tx| q.prune(tx, &probe, &PruneCriteria::default()))
            .unwrap();
        assert!(pruned.removed.is_empty(), "{pruned:?}");
        assert!(
            pruned
                .kept
                .iter()
                .any(|k| k.id == done_id && k.reason == PruneKeep::HoldsFiles),
            "{pruned:?}"
        );
        assert_eq!(fs::read(&restored).unwrap(), b"restored audio");

        // Released job (its kept file was moved away) with an unlisted audio file.
        let rel_id = enqueue(&lib, &q, "released-unlisted");
        let rel_dir = q.job_dir(&rel_id);
        let kept = rel_dir.join("moved-away.wav");
        fs::write(&kept, b"kept").unwrap();
        let lease = q.claim(&lib, &rel_id, &probe).unwrap().unwrap();
        lease.fail_keeping(&lib, "kept", kept.clone()).unwrap();
        lease.release(&lib).unwrap();
        fs::remove_file(&kept).unwrap();
        let rel_unlisted = rel_dir.join("restored-rel.wav");
        fs::write(&rel_unlisted, b"restored rel").unwrap();
        let removed = lib
            .write(|tx| q.remove_released_report(tx, &rel_id, &probe))
            .unwrap()
            .removed_dir;
        assert!(!removed, "unlisted file must keep released folder");
        assert_eq!(fs::read(&rel_unlisted).unwrap(), b"restored rel");

        // Invalid job quarantine must not relocate a folder holding unlisted audio.
        let bad_id = JobId::for_key("import", "bad-unlisted");
        let bad_dir = q.job_dir(&bad_id);
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join(JOB_JSON), b"{ broken").unwrap();
        let bad_audio = bad_dir.join("restored-bad.wav");
        fs::write(&bad_audio, b"restored bad").unwrap();
        let err = lib
            .write(|tx| q.quarantine_invalid(tx, &bad_id))
            .unwrap_err();
        assert_eq!(err.code(), "already_exists");
        assert_eq!(fs::read(&bad_audio).unwrap(), b"restored bad");
    }

    #[test]
    fn remove_superseded_provisional_cleans_terminal_drafts_and_keeps_active_or_other_sessions() {
        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[]);
        let session = "s-20260102-100000-abcd";
        let other_session = "s-20260102-110000-ef01";

        let (
            failed_draft,
            done_draft,
            queued_draft,
            other_draft,
            mismatched_draft,
            unlisted_draft,
            only_copy_draft,
        ) = lib
            .write(|tx| {
                let mut draft = |key_session: &str, count: u32, input_session: &str| {
                    q.enqueue(
                        tx,
                        RECORD_PROVISIONAL_KIND,
                        &format!("{key_session}@mic{count}.system{count}"),
                        serde_json::json!({"session_id": input_session}),
                    )
                };
                Ok((
                    draft(session, 10, session)?,
                    draft(session, 20, session)?,
                    draft(session, 30, session)?,
                    draft(other_session, 10, other_session)?,
                    draft(other_session, 20, session)?,
                    draft(session, 40, session)?,
                    draft(session, 50, session)?,
                ))
            })
            .unwrap();

        for id in [
            &failed_draft,
            &other_draft,
            &mismatched_draft,
            &unlisted_draft,
        ] {
            let lease = q.claim(&lib, id, &probe).unwrap().unwrap();
            lease
                .fail_terminal(&lib, "worker exited without completing the job")
                .unwrap();
            lease.release(&lib).unwrap();
        }
        fs::write(q.job_dir(&unlisted_draft).join("extra.txt"), b"keep").unwrap();

        let kept_file = q.job_dir(&only_copy_draft).join("moved.wav");
        fs::write(&kept_file, b"audio").unwrap();
        lib.write(|tx| {
            q.keep_file(
                tx,
                &only_copy_draft,
                kept_file.clone(),
                "kept".into(),
                &probe,
            )
        })
        .unwrap();

        let lease = q.claim(&lib, &done_draft, &probe).unwrap().unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();

        assert_eq!(
            lib.write(|tx| q.remove_superseded_provisional(tx, "", &probe))
                .unwrap(),
            0
        );

        let removed = lib
            .write(|tx| q.remove_superseded_provisional(tx, session, &probe))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!q.job_dir(&failed_draft).exists());
        assert!(
            q.job_dir(&done_draft).exists(),
            "completed provisional stays for normal history/prune"
        );
        assert!(
            q.job_dir(&queued_draft).exists(),
            "queued provisional stays untouched"
        );
        assert!(
            q.job_dir(&other_draft).exists(),
            "other session's draft stays untouched"
        );
        assert!(
            q.job_dir(&mismatched_draft).exists(),
            "draft whose key and input disagree on session stays untouched"
        );
        assert!(
            q.job_dir(&unlisted_draft).exists(),
            "draft folder with unlisted files stays untouched"
        );
        assert!(
            q.job_dir(&only_copy_draft).exists(),
            "draft folder holding the only copy of a kept file stays untouched"
        );
    }

    #[test]
    fn dismiss_failed_enforces_state_lease_profile_only_copy_and_attempt_guards() {
        let (tmp, lib, q) = setup();
        let probe = Probe::new(100, &[]);

        let other_dir = tmp.path().join("other-profile");
        fs::create_dir_all(&other_dir).unwrap();
        let other_session = "s-20260107-100000-face";
        let (queued, done, retryable, active_lease, revoked, cancelled, only_copy, foreign) = lib
            .write(|tx| {
                Ok((
                    q.enqueue(tx, IMPORT_KIND, "queued", serde_json::json!({}))?,
                    q.enqueue(tx, IMPORT_KIND, "done", serde_json::json!({}))?,
                    q.enqueue(tx, IMPORT_KIND, "retryable", serde_json::json!({}))?,
                    q.enqueue(tx, IMPORT_KIND, "active", serde_json::json!({}))?,
                    q.enqueue(tx, IMPORT_KIND, "revoked", serde_json::json!({}))?,
                    q.enqueue(tx, ENRICH_KIND, "cancelled", serde_json::json!({}))?,
                    q.enqueue(tx, IMPORT_KIND, "only-copy", serde_json::json!({}))?,
                    q.enqueue(
                        tx,
                        RECORD_FINAL_KIND,
                        other_session,
                        serde_json::json!({
                            "session_id": other_session,
                            "journal_dir": crate::lifecycle::journal_root(&other_dir).join(other_session),
                        }),
                    )?,
                ))
            })
            .unwrap();

        let lease = q.claim(&lib, &done, &probe).unwrap().unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();

        let lease = q.claim(&lib, &retryable, &probe).unwrap().unwrap();
        lease.fail(&lib, "temporary error").unwrap();
        lease.release(&lib).unwrap();

        let held = q.claim(&lib, &active_lease, &probe).unwrap().unwrap();

        lib.write(|tx| q.revoke(tx, &revoked, &probe)).unwrap();

        let lease = q.claim(&lib, &cancelled, &probe).unwrap().unwrap();
        lease.fail_terminal(&lib, GENERATION_CANCELLED).unwrap();
        lease.release(&lib).unwrap();

        let kept_file = q.job_dir(&only_copy).join("moved.wav");
        fs::write(&kept_file, b"audio").unwrap();
        lib.write(|tx| q.keep_file(tx, &only_copy, kept_file.clone(), "kept".into(), &probe))
            .unwrap();

        let lease = q.claim(&lib, &foreign, &probe).unwrap().unwrap();
        lease.fail_terminal(&lib, "worker crashed").unwrap();
        lease.release(&lib).unwrap();

        for id in [&queued, &done, &retryable, &revoked, &cancelled] {
            let err = lib
                .write(|tx| q.dismiss_failed(tx, id, None, &probe))
                .unwrap_err();
            assert_eq!(err.code(), "invalid_input", "expected refusal for {id}");
        }

        // Live lease refused even if we try to dismiss it.
        let err = lib
            .write(|tx| q.dismiss_failed(tx, &active_lease, None, &probe))
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        held.release(&lib).unwrap();

        // Only-copy refused with holds_only_copy.
        let err = lib
            .write(|tx| q.dismiss_failed(tx, &only_copy, None, &probe))
            .unwrap_err();
        assert_eq!(err.code(), "holds_only_copy");

        // Foreign profile refused with job_other_profile when profile is scoped.
        let scoped_lib = lib
            .clone()
            .with_cleanup_profile(&tmp.path().join("local-profile"));
        let err = scoped_lib
            .write(|tx| q.dismiss_failed(tx, &foreign, None, &probe))
            .unwrap_err();
        assert_eq!(err.code(), "job_other_profile");

        // Mismatched attempt token refused with job_changed, then matching succeeds.
        let terminal = lib
            .write(|tx| q.enqueue(tx, IMPORT_KIND, "terminal", serde_json::json!({})))
            .unwrap();
        let lease = q.claim(&lib, &terminal, &probe).unwrap().unwrap();
        lease.fail_terminal(&lib, "worker crashed").unwrap();
        lease.release(&lib).unwrap();
        let err = lib
            .write(|tx| q.dismiss_failed(tx, &terminal, Some("queue:wrong"), &probe))
            .unwrap_err();
        assert_eq!(err.code(), "job_changed");
        let attempt = q.get(&terminal).unwrap().failure_attempt().unwrap();
        let ok = lib
            .write(|tx| q.dismiss_failed(tx, &terminal, Some(&attempt), &probe))
            .unwrap();
        assert!(ok.dismissed && ok.changed);
        // Revoking a previously dismissed job clears dismissed_attempt.
        lib.write(|tx| q.revoke(tx, &terminal, &probe)).unwrap();
        assert!(q.get(&terminal).unwrap().dismissed_attempt.is_none());
    }

    #[test]
    fn sweep_removes_superseded_failed_provisional_jobs_and_prune_respects_plan() {
        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[]);
        let superseded_draft = |session: &str, failure: &str| {
            let (draft, final_job) = lib
                .write(|tx| {
                    Ok((
                        q.enqueue(
                            tx,
                            RECORD_PROVISIONAL_KIND,
                            &format!("{session}@mic10.system10"),
                            serde_json::json!({"session_id": session}),
                        )?,
                        q.enqueue(
                            tx,
                            RECORD_FINAL_KIND,
                            session,
                            serde_json::json!({"session_id": session}),
                        )?,
                    ))
                })
                .unwrap();

            let lease = q.claim(&lib, &draft, &probe).unwrap().unwrap();
            lease.fail_terminal(&lib, failure).unwrap();
            lease.release(&lib).unwrap();

            let lease = q.claim(&lib, &final_job, &probe).unwrap().unwrap();
            lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
            lease.release(&lib).unwrap();
            (draft, final_job)
        };
        let (draft, final_job) = superseded_draft(
            "s-20260103-100000-cafe",
            "worker exited without completing the job",
        );

        // Prune strictly matches prune_plan and never removes folders outside its
        // filters, budget, and PruneReport.
        let criteria = PruneCriteria {
            done: true,
            failed: false,
            quarantine_invalid: false,
            min_age: Duration::ZERO,
            kinds: vec![RECORD_FINAL_KIND.into()],
            limit: 1,
        };
        let plan = q.prune_plan(&probe, &criteria).unwrap();
        assert_eq!(plan.removed.len(), 1);
        assert_eq!(plan.removed[0].id, final_job);
        let report = lib.write(|tx| q.prune(tx, &probe, &criteria)).unwrap();
        assert_eq!(report.removed, plan.removed);
        assert!(q.job_dir(&draft).exists());

        // Startup sweep removes leftover superseded failed provisional jobs
        // whose final job is Done in the queue, leaving the Done final job intact.
        let (draft2, final2) = superseded_draft("s-20260104-100000-beef", "worker crashed");

        let swept = lib
            .write(|tx| q.sweep_superseded_provisional(tx, &probe))
            .unwrap();
        assert_eq!(swept, 1);
        assert!(!q.job_dir(&draft2).exists());
        assert!(q.job_dir(&final2).exists());
    }

    #[cfg(unix)]
    #[test]
    fn persisted_stage_ids_accept_shifted_st_dev_and_reject_replaced_inode() {
        use std::os::unix::fs::MetadataExt as _;

        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[]);

        let shift_stage_devs = |job_dir: &Path| {
            let path = job_dir.join(JOB_JSON);
            let mut raw: serde_json::Value = fsutil::read_json(&path).unwrap();
            for val in raw["stage_ids"].as_object_mut().unwrap().values_mut() {
                let dev = val[0].as_u64().unwrap() ^ 1;
                val[0] = serde_json::json!(dev);
            }
            fsutil::write_json_atomic(&path, &raw).unwrap();
        };

        let replace_inode = |path: &Path, bytes: &[u8]| {
            let old = fs::File::open(path).unwrap();
            let replacement = path.with_file_name(".replacement");
            fs::write(&replacement, bytes).unwrap();
            fs::rename(&replacement, path).unwrap();
            assert_ne!(
                fs::metadata(path).unwrap().ino(),
                old.metadata().unwrap().ino()
            );
        };

        // 1. inspect_job_child & clean_job_dir: shifted st_dev passes, replaced inode stays Left::Changed.
        let id1 = lib
            .write(|tx| q.enqueue(tx, IMPORT_KIND, &"a".repeat(64), serde_json::json!({})))
            .unwrap();
        let lease1 = q.claim(&lib, &id1, &probe).unwrap().unwrap();
        let dir1 = lease1.job_dir();
        let kept_same = dir1.join("audio.same.wav");
        let replaced = dir1.join("audio.replaced.wav");
        for path in [&kept_same, &replaced] {
            lease1.reserve_stage(&lib, path).unwrap();
            fs::write(path, b"synthetic staged bytes").unwrap();
            let fid =
                crate::cleanup::FileIdentity::from_file(&fs::File::open(path).unwrap()).unwrap();
            lease1.created_stage(&lib, path, fid).unwrap();
            let mark = crate::ledger::file_mark(path).unwrap();
            lease1.finish_stage(&lib, path, mark).unwrap();
        }
        lease1.release(&lib).unwrap();
        shift_stage_devs(&dir1);

        replace_inode(&replaced, b"synthetic staged bytes");

        let job1 = q.get(&id1).unwrap();
        assert!(matches!(
            inspect_job_child(Some(&job1), &kept_same).unwrap(),
            JobChild::Owned(_, Some(_))
        ));
        assert!(matches!(
            inspect_job_child(Some(&job1), &replaced).unwrap(),
            JobChild::Kept(crate::cleanup::Left::Changed)
        ));
        let cleaned = clean_job_dir(&job1, &dir1, true).unwrap();
        assert!(!kept_same.exists(), "shifted st_dev stage must be removed");
        assert_eq!(cleaned.left, vec![replaced.clone()]);
        assert_eq!(fs::read(&replaced).unwrap(), b"synthetic staged bytes");

        // 2. clear_killed_stages: shifted st_dev clears, replaced inode stays preserved.
        let id2 = lib
            .write(|tx| q.enqueue(tx, IMPORT_KIND, &"b".repeat(64), serde_json::json!({})))
            .unwrap();
        let lease2 = q.claim(&lib, &id2, &probe).unwrap().unwrap();
        let dir2 = lease2.job_dir();
        let k_same = dir2.join("audio.k1.wav");
        let k_replaced = dir2.join("audio.k2.wav");
        for path in [&k_same, &k_replaced] {
            lease2.reserve_stage(&lib, path).unwrap();
            fs::write(path, b"killed copy bytes").unwrap();
            let fid =
                crate::cleanup::FileIdentity::from_file(&fs::File::open(path).unwrap()).unwrap();
            lease2.created_stage(&lib, path, fid).unwrap();
        }
        shift_stage_devs(&dir2);

        replace_inode(&k_replaced, b"killed copy bytes");

        lease2.clear_killed_stages(&lib).unwrap();
        let job2 = q.get(&id2).unwrap();
        assert!(
            !k_same.exists(),
            "killed stage with shifted st_dev must clear"
        );
        assert!(!job2.stage_ids.contains_key("audio.k1.wav"));
        assert!(!job2.owned_files.contains_key("audio.k1.wav"));
        assert_eq!(fs::read(&k_replaced).unwrap(), b"killed copy bytes");
        assert!(job2.stage_ids.contains_key("audio.k2.wav"));
        assert!(job2.owned_files.contains_key("audio.k2.wav"));
        lease2.release(&lib).unwrap();
    }

    #[test]
    fn metadata_pending_mark_recovers_crash_after_publish_and_rejects_foreign_bytes() {
        use crate::cleanup::JobArtifact;

        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[100]);

        // 1. Initial `meeting-id` interrupted immediately after publish, before
        //    promotion into `owned_files`.
        let id = lib
            .write(|tx| q.enqueue(tx, RECORD_FINAL_KIND, "sess-meta-1", serde_json::json!({})))
            .unwrap();
        let lease = q.claim(&lib, &id, &probe).unwrap().unwrap();
        let path = lease.job_dir().join(JobArtifact::MEETING_ID_FILE);

        fsutil::fail_next_dir_sync_for(Some(JobArtifact::MEETING_ID_FILE));
        let err = lease
            .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-001122")
            .unwrap_err();
        assert!(err.to_string().contains("directory sync"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"m-001122");

        let crashed = q.get(&id).unwrap();
        assert!(
            !crashed
                .owned_files
                .contains_key(JobArtifact::MEETING_ID_FILE)
        );
        let pending_mark = crashed
            .pending_metadata
            .get(JobArtifact::MEETING_ID_FILE)
            .expect("pending mark recorded before publish")
            .clone();
        assert!(pending_mark.is_full_content());

        // Retries / reads / cleanup all recognize the proven pending publication.
        let (bytes, read_mark) = lease
            .read_metadata(JobArtifact::MEETING_ID_FILE)
            .unwrap()
            .expect("pending reservation must be readable");
        assert_eq!(bytes, b"m-001122");
        assert_eq!(read_mark, pending_mark);
        assert!(matches!(
            inspect_job_child(Some(&crashed), &path).unwrap(),
            JobChild::Metadata(m) if m == &pending_mark
        ));

        // Subsequent write promotes and clears `pending_metadata` (omitted in JSON).
        lease
            .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-003344")
            .unwrap();
        let promoted = q.get(&id).unwrap();
        assert!(promoted.pending_metadata.is_empty());
        assert_eq!(
            promoted.owned_files.get(JobArtifact::MEETING_ID_FILE),
            Some(&crate::ledger::full_bytes_mark(b"m-003344"))
        );
        let raw = fs::read_to_string(lease.job_dir().join(JOB_JSON)).unwrap();
        assert!(
            !raw.contains("pending_metadata"),
            "empty pending_metadata must be omitted from job.json: {raw}"
        );

        // 2. `hints.json` rewrite interrupted right after publish: read sees
        //    new bytes, stale `before` mark is refused, current pending mark succeeds.
        lease
            .write_metadata(JobArtifact::HINTS_FILE, b"{\"v\":1}")
            .unwrap();
        let (_, mark1) = q
            .read_metadata(&id, JobArtifact::HINTS_FILE)
            .unwrap()
            .unwrap();
        fsutil::fail_next_dir_sync_for(Some(JobArtifact::HINTS_FILE));
        assert!(
            q.rewrite_metadata(&id, JobArtifact::HINTS_FILE, &mark1, b"{\"v\":2}")
                .is_err()
        );
        let (v2_bytes, mark2) = q
            .read_metadata(&id, JobArtifact::HINTS_FILE)
            .unwrap()
            .unwrap();
        assert_eq!(v2_bytes, b"{\"v\":2}");
        assert_ne!(mark2, mark1);
        assert!(matches!(
            q.rewrite_metadata(&id, JobArtifact::HINTS_FILE, &mark1, b"{\"v\":9}"),
            Err(Error::AlreadyExists(_))
        ));
        q.rewrite_metadata(&id, JobArtifact::HINTS_FILE, &mark2, b"{\"v\":3}")
            .unwrap();
        assert_eq!(
            q.read_metadata(&id, JobArtifact::HINTS_FILE)
                .unwrap()
                .unwrap()
                .0,
            b"{\"v\":3}"
        );
        assert!(q.get(&id).unwrap().pending_metadata.is_empty());
        lease.release(&lib).unwrap();

        // 3. Pending mark with missing file reads as absent; partial/foreign
        //    bytes (e.g. interrupted copy fallback) stay refused everywhere.
        let id2 = lib
            .write(|tx| q.enqueue(tx, RECORD_FINAL_KIND, "sess-meta-2", serde_json::json!({})))
            .unwrap();
        let mut job2 = q.get(&id2).unwrap();
        job2.pending_metadata.insert(
            JobArtifact::MEETING_ID_FILE.to_owned(),
            crate::ledger::full_bytes_mark(b"m-009999"),
        );
        q.write_job(&job2).unwrap();
        assert_eq!(
            q.read_metadata(&id2, JobArtifact::MEETING_ID_FILE).unwrap(),
            None
        );

        let partial_path = q.job_dir(&id2).join(JobArtifact::MEETING_ID_FILE);
        fs::write(&partial_path, b"m-009").unwrap();
        assert!(matches!(
            q.read_metadata(&id2, JobArtifact::MEETING_ID_FILE),
            Err(Error::AlreadyExists(_))
        ));
        assert!(matches!(
            q.write_metadata(&id2, JobArtifact::MEETING_ID_FILE, b"m-008888"),
            Err(Error::AlreadyExists(_))
        ));
        assert_eq!(fs::read(&partial_path).unwrap(), b"m-009");
        let job2 = q.get(&id2).unwrap();
        assert!(matches!(
            inspect_job_child(Some(&job2), &partial_path).unwrap(),
            JobChild::Kept(crate::cleanup::Left::Changed)
        ));
        let cleaned = clean_job_dir(&job2, &q.job_dir(&id2), true).unwrap();
        assert!(!cleaned.removed_dir);
        assert_eq!(cleaned.left, vec![partial_path.clone()]);

        // When bytes DO match the pending mark, cleanup removes the folder.
        fs::write(&partial_path, b"m-009999").unwrap();
        let cleaned = clean_job_dir(&job2, &q.job_dir(&id2), true).unwrap();
        assert!(cleaned.removed_dir);
        assert!(!q.job_dir(&id2).exists());
    }

    #[test]
    fn superseded_lease_handle_cannot_overwrite_new_holders_metadata() {
        use crate::cleanup::JobArtifact;

        let (_tmp, lib, q) = setup();
        let probe_a = Probe::new(100, &[100]);
        let probe_both = Probe::new(200, &[100, 200]);

        let id = lib
            .write(|tx| {
                q.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    "sess-takeover",
                    serde_json::json!({}),
                )
            })
            .unwrap();
        let mut lease_a = q.claim(&lib, &id, &probe_a).unwrap().unwrap();
        // Simulate worker A suspended past the ten-minute holder grace: stop its
        // heartbeat thread and backdate the lease so worker B can take over
        // while PID 100 is still alive.
        lease_a.stop_heartbeat();
        age_lease(
            &q,
            &id,
            Queue::REVOKED_HOLDER_GRACE + Duration::from_secs(5),
        );

        // Worker B takes over and writes its reservation and hints.
        let lease_b = q.claim(&lib, &id, &probe_both).unwrap().unwrap();
        assert_ne!(lease_a.token(), lease_b.token());
        lease_b
            .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-00bbbb")
            .unwrap();
        lease_b
            .write_metadata(JobArtifact::HINTS_FILE, b"{\"holder\":\"B\"}")
            .unwrap();

        // Suspended worker A resumes and tries to overwrite both metadata files.
        assert!(matches!(
            lease_a.write_metadata(JobArtifact::MEETING_ID_FILE, b"m-00aaaa"),
            Err(Error::LeaseLost(_))
        ));
        assert!(lease_a.is_lost());
        assert!(matches!(
            lease_a.write_metadata(JobArtifact::HINTS_FILE, b"{\"holder\":\"A\"}"),
            Err(Error::LeaseLost(_))
        ));

        // Worker B's files and marks remain untouched.
        assert_eq!(
            q.read_metadata(&id, JobArtifact::MEETING_ID_FILE)
                .unwrap()
                .unwrap()
                .0,
            b"m-00bbbb"
        );
        let (hints_bytes, hints_mark_b) = q
            .read_metadata(&id, JobArtifact::HINTS_FILE)
            .unwrap()
            .unwrap();
        assert_eq!(hints_bytes, b"{\"holder\":\"B\"}");
        assert!(q.get(&id).unwrap().pending_metadata.is_empty());

        // Even after worker B completes and releases its lease, A stays fenced.
        lease_b.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease_b.release(&lib).unwrap();
        assert!(matches!(
            lease_a.write_metadata(JobArtifact::MEETING_ID_FILE, b"m-00cccc"),
            Err(Error::LeaseLost(_))
        ));
        assert_eq!(
            fs::read(q.job_dir(&id).join(JobArtifact::MEETING_ID_FILE)).unwrap(),
            b"m-00bbbb"
        );

        // Non-lease rewrite_metadata keeps its revision check intact.
        let wrong_mark = crate::ledger::full_bytes_mark(b"{\"holder\":\"wrong\"}");
        assert!(matches!(
            q.rewrite_metadata(
                &id,
                JobArtifact::HINTS_FILE,
                &wrong_mark,
                b"{\"holder\":\"C\"}"
            ),
            Err(Error::AlreadyExists(_))
        ));
        q.rewrite_metadata(
            &id,
            JobArtifact::HINTS_FILE,
            &hints_mark_b,
            b"{\"holder\":\"C\"}",
        )
        .unwrap();
        assert_eq!(
            q.read_metadata(&id, JobArtifact::HINTS_FILE)
                .unwrap()
                .unwrap()
                .0,
            b"{\"holder\":\"C\"}"
        );
    }

    #[test]
    fn metadata_only_job_cleanup_skips_meeting_reference_scans_while_audio_folders_stay_protected()
    {
        use crate::MeetingId;
        use crate::cleanup::JobArtifact;
        use crate::library::meeting_reads;
        use crate::schema::{Handling, Meeting, Recording, Source};

        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[100]);

        // Save 4 canonical meetings so a cold RecordingReferences scan is visible.
        for i in 1..=4u32 {
            let id = MeetingId::parse(&format!("m-0000{i:02x}")).unwrap();
            let mut m = Meeting::new(id, Source::Import, now());
            m.title = Some(format!("Meeting {i}"));
            lib.write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)
            })
            .unwrap();
        }

        // 1. Metadata-only finished jobs (enrich + record-final with meeting-id & hints.json).
        let enrich_id = lib
            .write(|tx| q.enqueue(tx, ENRICH_KIND, "m-000001/", serde_json::json!({})))
            .unwrap();
        let lease = q.claim(&lib, &enrich_id, &probe).unwrap().unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();

        let rec_id = lib
            .write(|tx| {
                q.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    "sess-meta-only",
                    serde_json::json!({}),
                )
            })
            .unwrap();
        let lease = q.claim(&lib, &rec_id, &probe).unwrap().unwrap();
        lease
            .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-000001")
            .unwrap();
        lease
            .write_metadata(JobArtifact::HINTS_FILE, b"{}")
            .unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();

        // Terminal failed provisional draft holding only metadata.
        let prov_id = lib
            .write(|tx| {
                q.enqueue(
                    tx,
                    RECORD_PROVISIONAL_KIND,
                    "sess-meta-only@1",
                    serde_json::json!({ "session_id": "sess-meta-only" }),
                )
            })
            .unwrap();
        let lease = q.claim(&lib, &prov_id, &probe).unwrap().unwrap();
        lease
            .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-000001")
            .unwrap();
        lease.fail_terminal(&lib, "superseded draft").unwrap();
        lease.release(&lib).unwrap();

        // Prune-eligible metadata-only translate job.
        let trans_id = lib
            .write(|tx| q.enqueue(tx, TRANSLATE_KIND, "m-000001/pt", serde_json::json!({})))
            .unwrap();
        let lease = q.claim(&lib, &trans_id, &probe).unwrap().unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();

        let reads_before = meeting_reads();
        let scans_before = crate::library::scan_meeting_folders_count();
        assert_eq!(
            lib.write(|tx| q.remove_finished(tx, ENRICH_KIND, &probe))
                .unwrap(),
            1
        );
        assert_eq!(
            lib.write(|tx| q.remove_superseded_provisional(tx, "sess-meta-only", &probe))
                .unwrap(),
            1
        );
        assert_eq!(
            lib.write(|tx| q.remove_finished(tx, RECORD_FINAL_KIND, &probe))
                .unwrap(),
            1
        );
        let pruned = lib
            .write(|tx| q.prune(tx, &probe, &PruneCriteria::default()))
            .unwrap();
        assert_eq!(pruned.removed.len(), 1);
        // Invalid metadata-only job quarantine and prune also skip meeting scans.
        let bad_id = lib
            .write(|tx| q.enqueue(tx, ENRICH_KIND, "m-000001/invalid", serde_json::json!({})))
            .unwrap();
        fs::write(q.job_dir(&bad_id).join(JOB_JSON), b"{ broken").unwrap();
        let quarantined = lib
            .write(|tx| {
                q.prune(
                    tx,
                    &probe,
                    &PruneCriteria {
                        quarantine_invalid: true,
                        ..PruneCriteria::default()
                    },
                )
            })
            .unwrap();
        assert_eq!(quarantined.quarantined.len(), 1);
        assert_eq!(
            meeting_reads() - reads_before,
            0,
            "metadata-only job cleanups must parse zero meeting.json files"
        );
        assert_eq!(
            crate::library::scan_meeting_folders_count() - scans_before,
            0,
            "metadata-only job cleanups must run zero meeting-folder scans"
        );

        // 2. Audio-bearing finished job: warm_references_for runs outside locks,
        //    authoritative check under locks performs a single scan (no duplicate
        //    walk under QueueLock) and revalidates mutations made after warming.
        let imp_id = finished(&lib, &q, IMPORT_KIND, "audio-shared", &probe);
        let audio = q.job_dir(&imp_id).join("staged.wav");
        fs::write(&audio, b"synthetic wav").unwrap();
        lib.write(|tx| q.record_owned_file(tx, &imp_id, &audio))
            .unwrap();

        let ref_id = MeetingId::parse("m-000005").unwrap();
        let ref_meeting = Meeting::new(ref_id.clone(), Source::Import, now());
        lib.write(|tx| {
            tx.create_meeting_dir(&ref_meeting)?;
            tx.save_meeting(&ref_meeting)
        })
        .unwrap();

        let before_warm_reads = meeting_reads();
        let before_warm_scans = crate::library::scan_meeting_folders_count();
        q.warm_references_for(IMPORT_KIND, &probe);
        assert_eq!(
            crate::library::scan_meeting_folders_count() - before_warm_scans,
            1,
            "warm_references_for should scan meeting folders once"
        );
        assert_eq!(
            meeting_reads() - before_warm_reads,
            5,
            "cold pre-warm outside locks should parse all 5 meetings"
        );

        // Mutate m-000005 BETWEEN warm and locked cleanup to reference `audio`,
        // proving locked cleanup revalidates changed meetings and still only
        // walks meeting folders ONCE (0 duplicate inner scans).
        let mut updated = lib.load_meeting(&ref_id).unwrap();
        updated.recording = Some(Recording {
            path: audio.clone(),
            handling: Handling::Reference,
            state: crate::schema::RecordingState::Available,
            original_path: None,
            bytes: 13,
            sha256: crate::schema::sha256_hex(b"synthetic wav"),
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });
        lib.write(|tx| tx.save_meeting(&updated)).unwrap();

        let before_locked_reads = meeting_reads();
        let before_locked_scans = crate::library::scan_meeting_folders_count();
        let report = lib
            .write(|tx| q.remove_finished_preserving_report(tx, IMPORT_KIND, &probe, &[]))
            .unwrap();
        assert_eq!(
            crate::library::scan_meeting_folders_count() - before_locked_scans,
            1,
            "locked cleanup must scan meeting folders at most once (no duplicate walk)"
        );
        assert_eq!(
            meeting_reads() - before_locked_reads,
            1,
            "locked revalidation should re-parse only the 1 meeting mutated after warm"
        );
        assert_eq!(report.removed, 0);
        assert_eq!(report.kept.len(), 1);
        assert!(
            audio.is_file(),
            "referenced staged audio added after warming must stay protected"
        );

        // Second locked run with no mutations parses 0 meetings and still scans once.
        let before_second_reads = meeting_reads();
        let before_second_scans = crate::library::scan_meeting_folders_count();
        let report_again = lib
            .write(|tx| q.remove_finished_preserving_report(tx, IMPORT_KIND, &probe, &[]))
            .unwrap();
        assert_eq!(
            crate::library::scan_meeting_folders_count() - before_second_scans,
            1
        );
        assert_eq!(meeting_reads() - before_second_reads, 0);
        assert_eq!(report_again.kept.len(), 1);

        // 3. Unreadable meeting record still protects an unreferenced audio folder,
        //    while a metadata-only folder still removes cleanly without parsing meetings.
        let m1_dir = lib
            .meeting_dir(&MeetingId::parse("m-000001").unwrap())
            .unwrap();
        fs::write(m1_dir.join(paths::MEETING_JSON), b"{ broken json").unwrap();

        let imp2 = finished(&lib, &q, IMPORT_KIND, "audio-unreferenced", &probe);
        let audio2 = q.job_dir(&imp2).join("other.wav");
        fs::write(&audio2, b"synthetic wav 2").unwrap();
        lib.write(|tx| q.record_owned_file(tx, &imp2, &audio2))
            .unwrap();

        let report2 = lib
            .write(|tx| q.remove_finished_preserving_report(tx, IMPORT_KIND, &probe, &[]))
            .unwrap();
        assert_eq!(report2.removed, 0);
        assert!(
            audio2.is_file(),
            "unreadable meeting must protect audio folder"
        );

        let enrich2 = lib
            .write(|tx| q.enqueue(tx, ENRICH_KIND, "m-000002/", serde_json::json!({})))
            .unwrap();
        let lease = q.claim(&lib, &enrich2, &probe).unwrap().unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();
        let before_meta_reads = meeting_reads();
        let before_meta_scans = crate::library::scan_meeting_folders_count();
        assert_eq!(
            lib.write(|tx| q.remove_finished(tx, ENRICH_KIND, &probe))
                .unwrap(),
            1
        );
        assert_eq!(meeting_reads() - before_meta_reads, 0);
        assert_eq!(
            crate::library::scan_meeting_folders_count() - before_meta_scans,
            0
        );
    }

    #[test]
    fn metadata_copy_fallback_uncertain_rollback_preserves_pending_mark() {
        use crate::cleanup::JobArtifact;

        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[100]);

        // 1. Copy fallback fails after creating destination AND rollback fails:
        //    destination remains with full bytes, pending_metadata stays intact,
        //    and read/rewrite recover it cleanly.
        let id1 = lib
            .write(|tx| q.enqueue(tx, RECORD_FINAL_KIND, "sess-copy-1", serde_json::json!({})))
            .unwrap();
        let lease1 = q.claim(&lib, &id1, &probe).unwrap().unwrap();
        fsutil::force_copy_fallback_for(Some(JobArtifact::MEETING_ID_FILE));
        crate::cleanup::set_copy_exclusive_failpoint(Some(true));
        let err = lease1
            .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-777777")
            .unwrap_err();
        assert!(err.to_string().contains("injected post-copy"), "{err}");
        let job1 = q.get(&id1).unwrap();
        assert!(
            job1.pending_metadata
                .contains_key(JobArtifact::MEETING_ID_FILE),
            "uncertain post-copy rollback must preserve pending_metadata"
        );
        let (bytes, mark) = lease1
            .read_metadata(JobArtifact::MEETING_ID_FILE)
            .unwrap()
            .expect("published reservation must still be readable");
        assert_eq!(bytes, b"m-777777");
        assert_eq!(mark, crate::ledger::full_bytes_mark(b"m-777777"));
        lease1.release(&lib).unwrap();

        // 2. Copy fallback fails after copy, rollback SUCCEEDS (destination proven
        //    absent): pending_metadata is cleared cleanly.
        let id2 = lib
            .write(|tx| q.enqueue(tx, RECORD_FINAL_KIND, "sess-copy-2", serde_json::json!({})))
            .unwrap();
        let lease2 = q.claim(&lib, &id2, &probe).unwrap().unwrap();
        fsutil::force_copy_fallback_for(Some(JobArtifact::MEETING_ID_FILE));
        crate::cleanup::set_copy_exclusive_failpoint(Some(false));
        assert!(
            lease2
                .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-888888")
                .is_err()
        );
        assert!(!lease2.job_dir().join(JobArtifact::MEETING_ID_FILE).exists());
        assert!(
            q.get(&id2).unwrap().pending_metadata.is_empty(),
            "proven rollback should clear pending_metadata"
        );
        lease2.release(&lib).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn metadata_write_refuses_symlink_and_fifo_job_record_before_reading() {
        use crate::cleanup::JobArtifact;
        use std::os::unix::fs::symlink;

        let (_tmp, lib, q) = setup();
        let probe = Probe::new(100, &[100]);

        // 1. Symlinked job.json refused by both Queue::write_metadata and LeaseHandle::write_metadata.
        let id_link = lib
            .write(|tx| q.enqueue(tx, RECORD_FINAL_KIND, "sess-link", serde_json::json!({})))
            .unwrap();
        let mut lease_link = q.claim(&lib, &id_link, &probe).unwrap().unwrap();
        lease_link.stop_heartbeat();
        let job_path = q.job_dir(&id_link).join(JOB_JSON);
        let external = tempfile::tempdir().unwrap();
        let foreign_job = external.path().join("foreign-job.json");
        fs::copy(&job_path, &foreign_job).unwrap();
        fs::remove_file(&job_path).unwrap();
        symlink(&foreign_job, &job_path).unwrap();

        assert!(
            q.write_metadata(&id_link, JobArtifact::MEETING_ID_FILE, b"m-111111")
                .is_err()
        );
        assert!(
            lease_link
                .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-111111")
                .is_err()
        );
        assert!(
            !q.job_dir(&id_link)
                .join(JobArtifact::MEETING_ID_FILE)
                .exists()
        );

        // 2. FIFO at job.json is refused immediately without blocking on fs::read.
        let id_fifo = lib
            .write(|tx| q.enqueue(tx, RECORD_FINAL_KIND, "sess-fifo", serde_json::json!({})))
            .unwrap();
        let mut lease_fifo = q.claim(&lib, &id_fifo, &probe).unwrap().unwrap();
        lease_fifo.stop_heartbeat();
        let fifo_path = q.job_dir(&id_fifo).join(JOB_JSON);
        fs::remove_file(&fifo_path).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo should run on unix");
        assert!(status.success());

        assert!(
            q.write_metadata(&id_fifo, JobArtifact::MEETING_ID_FILE, b"m-222222")
                .is_err()
        );
        assert!(
            lease_fifo
                .write_metadata(JobArtifact::MEETING_ID_FILE, b"m-222222")
                .is_err()
        );
    }

    #[test]
    fn clear_killed_stages_removes_owned_private_output_and_preserves_replacements() {
        let (_tmp, lib, q) = setup();
        let probe1 = Probe::new(100, &[]);
        let id = lib
            .write(|tx| q.enqueue(tx, RECORD_FINAL_KIND, "sess-priv", serde_json::json!({})))
            .unwrap();
        let mut lease1 = q.claim(&lib, &id, &probe1).unwrap().unwrap();
        lease1.stop_heartbeat();
        let recorder = lease1.stage_recorder();

        let record_private_file = |dir: &Path, file_path: &Path| {
            let mut f = fs::File::open(file_path).unwrap();
            let fid = crate::cleanup::FileIdentity::from_file(&f).unwrap();
            let mark = crate::ledger::full_handle_mark(file_path, &mut f).unwrap();
            recorder
                .record_private_output(&lib, dir, file_path, fid, mark)
                .unwrap();
        };

        // 1. Owned private output folder with prior persisted child identity & mark -> cleaned.
        let owned_name = ".broscribe-out-audio.tok1.m4a";
        let owned_dir = lease1.job_dir().join(owned_name);
        lease1.reserve_stage(&lib, &owned_dir).unwrap();
        fs::create_dir(&owned_dir).unwrap();
        let owned_id = crate::cleanup::FileIdentity::from_dir(&owned_dir).unwrap();
        lease1.created_stage(&lib, &owned_dir, owned_id).unwrap();
        let owned_out = owned_dir.join("audio.tok1.m4a");
        fs::write(&owned_out, b"synthetic-aac").unwrap();
        record_private_file(&owned_dir, &owned_out);

        // 2. Same-name regular replacement (nlink == 1, IDENTICAL bytes!) inside the ORIGINAL
        //    private folder -> prior FileIdentity mismatches -> MUST STAY PRESERVED.
        let swapped_child_name = ".broscribe-out-audio.tok2.m4a";
        let swapped_child_dir = lease1.job_dir().join(swapped_child_name);
        lease1.reserve_stage(&lib, &swapped_child_dir).unwrap();
        fs::create_dir(&swapped_child_dir).unwrap();
        let swapped_dir_id = crate::cleanup::FileIdentity::from_dir(&swapped_child_dir).unwrap();
        lease1
            .created_stage(&lib, &swapped_child_dir, swapped_dir_id)
            .unwrap();
        let orig_child = swapped_child_dir.join("audio.tok2.m4a");
        fs::write(&orig_child, b"identical-bytes").unwrap();
        record_private_file(&swapped_child_dir, &orig_child);
        let replacement_tmp = lease1.job_dir().join(".replacement-file");
        fs::write(&replacement_tmp, b"identical-bytes").unwrap();
        fs::rename(&replacement_tmp, &orig_child).unwrap();

        // 3. In-place byte modification of the same inode -> prior Mark mismatches -> PRESERVED.
        let mutated_name = ".broscribe-out-audio.tok3.m4a";
        let mutated_dir = lease1.job_dir().join(mutated_name);
        lease1.reserve_stage(&lib, &mutated_dir).unwrap();
        fs::create_dir(&mutated_dir).unwrap();
        let mutated_dir_id = crate::cleanup::FileIdentity::from_dir(&mutated_dir).unwrap();
        lease1
            .created_stage(&lib, &mutated_dir, mutated_dir_id)
            .unwrap();
        let mutated_child = mutated_dir.join("audio.tok3.m4a");
        fs::write(&mutated_child, b"original-bytes").unwrap();
        record_private_file(&mutated_dir, &mutated_child);
        fs::write(&mutated_child, b"mutated-in-place").unwrap();

        // 4. Unproven child files (NO prior PrivateStageOutput proof) inside the ORIGINAL
        //    private folder — including matching filename AND `.broscribe-encode-*` scratch
        //    (`audio.m4a`, `track-0.m4a`) -> MUST NEVER BE REMOVED.
        let unproven_name = ".broscribe-out-audio.tok4.m4a";
        let unproven_dir = lease1.job_dir().join(unproven_name);
        lease1.reserve_stage(&lib, &unproven_dir).unwrap();
        fs::create_dir(&unproven_dir).unwrap();
        let unproven_dir_id = crate::cleanup::FileIdentity::from_dir(&unproven_dir).unwrap();
        lease1
            .created_stage(&lib, &unproven_dir, unproven_dir_id)
            .unwrap();
        fs::write(unproven_dir.join("audio.tok4.m4a"), b"unproven-output").unwrap();
        let scratch = unproven_dir.join(format!(
            ".broscribe-encode-{}",
            crate::schema::sha256_hex(b"audio.tok4.m4a")
        ));
        fs::create_dir(&scratch).unwrap();
        fs::write(scratch.join("audio.m4a"), b"unproven-mux").unwrap();
        fs::write(scratch.join("track-0.m4a"), b"unproven-part").unwrap();

        // 5. Replaced private output folder (different directory FileIdentity) -> PRESERVED.
        let replaced_name = ".broscribe-out-audio.tok5.m4a";
        let replaced_dir = lease1.job_dir().join(replaced_name);
        lease1.reserve_stage(&lib, &replaced_dir).unwrap();
        fs::create_dir(&replaced_dir).unwrap();
        let orig_replaced_id = crate::cleanup::FileIdentity::from_dir(&replaced_dir).unwrap();
        lease1
            .created_stage(&lib, &replaced_dir, orig_replaced_id)
            .unwrap();
        let sibling = lease1.job_dir().join(".replacement-dir");
        fs::create_dir(&sibling).unwrap();
        fs::write(sibling.join("audio.tok5.m4a"), b"foreign-keep").unwrap();
        fs::remove_dir(&replaced_dir).unwrap();
        fs::rename(&sibling, &replaced_dir).unwrap();

        // 6. Proven child plus an extra unrelated neighbor -> proven child goes, neighbor & folder stay.
        let extra_name = ".broscribe-out-audio.tok6.m4a";
        let extra_dir = lease1.job_dir().join(extra_name);
        lease1.reserve_stage(&lib, &extra_dir).unwrap();
        fs::create_dir(&extra_dir).unwrap();
        let extra_id = crate::cleanup::FileIdentity::from_dir(&extra_dir).unwrap();
        lease1.created_stage(&lib, &extra_dir, extra_id).unwrap();
        let extra_out = extra_dir.join("audio.tok6.m4a");
        fs::write(&extra_out, b"killed-aac").unwrap();
        record_private_file(&extra_dir, &extra_out);
        fs::write(extra_dir.join("keep.txt"), b"unrelated").unwrap();

        drop(lease1);

        let probe2 = Probe::new(200, &[]);
        let mut lease2 = q.claim(&lib, &id, &probe2).unwrap().unwrap();
        lease2.stop_heartbeat();
        lease2.clear_killed_stages(&lib).unwrap();

        assert!(
            !owned_dir.exists(),
            "proven killed private output must be removed"
        );
        assert_eq!(
            fs::read(&orig_child).unwrap(),
            b"identical-bytes",
            "same-name regular replacement inside original private folder must NEVER be removed"
        );
        assert_eq!(
            fs::read(&mutated_child).unwrap(),
            b"mutated-in-place",
            "in-place modified file must NEVER be removed"
        );
        assert_eq!(
            fs::read(unproven_dir.join("audio.tok4.m4a")).unwrap(),
            b"unproven-output",
            "unproven output without prior file identity must NEVER be removed"
        );
        assert_eq!(
            fs::read(scratch.join("audio.m4a")).unwrap(),
            b"unproven-mux"
        );
        assert_eq!(
            fs::read(scratch.join("track-0.m4a")).unwrap(),
            b"unproven-part"
        );
        assert_eq!(
            fs::read(replaced_dir.join("audio.tok5.m4a")).unwrap(),
            b"foreign-keep",
            "replaced private folder must NEVER be removed"
        );
        assert!(
            !extra_out.exists(),
            "proven child inside original private folder is cleared"
        );
        assert_eq!(
            fs::read(extra_dir.join("keep.txt")).unwrap(),
            b"unrelated",
            "unrelated neighbor inside private folder must stay"
        );

        let job = q.get(&id).unwrap();
        assert!(!job.owned_files.contains_key(owned_name));
        assert!(!job.stage_ids.contains_key(owned_name));
        assert!(!job.private_outputs.contains_key(owned_name));
        for kept in [
            swapped_child_name,
            mutated_name,
            unproven_name,
            replaced_name,
            extra_name,
        ] {
            assert!(
                job.owned_files.contains_key(kept),
                "uncleaned stage {kept} must stay listed as UnfinishedStage"
            );
        }
        let unverified = unverified_staging(&job, &lease2.job_dir()).unwrap();
        assert_eq!(unverified.len(), 5, "{unverified:?}");
    }

    #[test]
    fn clear_killed_stages_uses_full_file_mark_for_large_private_outputs() {
        use std::io::{Seek as _, SeekFrom, Write as _};

        const LARGE_LEN: usize = 2 * 1024 * 1024 + 131_072;

        let (_tmp, lib, q) = setup();
        let probe1 = Probe::new(100, &[]);
        let id = lib
            .write(|tx| {
                q.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    "sess-large-priv",
                    serde_json::json!({}),
                )
            })
            .unwrap();
        let mut lease1 = q.claim(&lib, &id, &probe1).unwrap().unwrap();
        lease1.stop_heartbeat();
        let recorder = lease1.stage_recorder();

        let make_stage = |dir_name: &str, out_name: &str, payload: &[u8]| -> (PathBuf, PathBuf) {
            let dir = lease1.job_dir().join(dir_name);
            lease1.reserve_stage(&lib, &dir).unwrap();
            fs::create_dir(&dir).unwrap();
            let dir_id = crate::cleanup::FileIdentity::from_dir(&dir).unwrap();
            lease1.created_stage(&lib, &dir, dir_id).unwrap();
            let out = dir.join(out_name);
            fs::write(&out, payload).unwrap();
            (dir, out)
        };

        let payload = vec![0x33u8; LARGE_LEN];

        // 1. Legitimate unchanged >2 MiB output with Mark::FullFile -> cleanly removed.
        let clean_name = ".broscribe-out-audio.large-clean.m4a";
        let (clean_dir, clean_out) = make_stage(clean_name, "audio.large-clean.m4a", &payload);
        {
            let mut f = fs::File::open(&clean_out).unwrap();
            let fid = crate::cleanup::FileIdentity::from_file(&f).unwrap();
            // Sampled Mark::File must be refused by record_private_output.
            let sampled = crate::ledger::handle_mark(&clean_out, &mut f).unwrap();
            assert!(!sampled.is_full_file());
            assert!(matches!(
                recorder.record_private_output(&lib, &clean_dir, &clean_out, fid, sampled),
                Err(Error::InvalidInput(_))
            ));
            let full = crate::ledger::full_handle_mark(&clean_out, &mut f).unwrap();
            assert!(full.is_full_file());
            recorder
                .record_private_output(&lib, &clean_dir, &clean_out, fid, full)
                .unwrap();
        }

        // 2. >2 MiB output modified 64 KiB in the middle in place (same inode, same length,
        //    identical first & last MiB) -> full-file mark detects change and preserves file.
        let mid_name = ".broscribe-out-audio.large-mid.m4a";
        let (mid_dir, mid_out) = make_stage(mid_name, "audio.large-mid.m4a", &payload);
        {
            let mut f = fs::File::open(&mid_out).unwrap();
            let fid = crate::cleanup::FileIdentity::from_file(&f).unwrap();
            let full = crate::ledger::full_handle_mark(&mid_out, &mut f).unwrap();
            recorder
                .record_private_output(&lib, &mid_dir, &mid_out, fid, full)
                .unwrap();
        }
        let mut mid_edit = fs::OpenOptions::new().write(true).open(&mid_out).unwrap();
        mid_edit
            .seek(SeekFrom::Start((LARGE_LEN / 2) as u64))
            .unwrap();
        mid_edit.write_all(&[0x5a; 65536]).unwrap();
        drop(mid_edit);
        let expected_mid = fs::read(&mid_out).unwrap();

        // 3. Insufficient sampled Mark::File proof persisted in job.json (e.g. older build)
        //    must NEVER authorize removing the file even when unchanged.
        let sampled_name = ".broscribe-out-audio.large-sampled.m4a";
        let (sampled_dir, sampled_out) =
            make_stage(sampled_name, "audio.large-sampled.m4a", &payload);
        {
            let mut f = fs::File::open(&sampled_out).unwrap();
            let fid = crate::cleanup::FileIdentity::from_file(&f).unwrap();
            let sampled = crate::ledger::handle_mark(&sampled_out, &mut f).unwrap();
            assert!(!sampled.is_full_file());
            let mut job = q.get(&id).unwrap();
            job.private_outputs.insert(
                sampled_name.to_owned(),
                PrivateStageOutput {
                    file_name: "audio.large-sampled.m4a".to_owned(),
                    identity: fid,
                    mark: sampled,
                },
            );
            q.write_job(&job).unwrap();
        }
        let _ = sampled_dir;

        drop(lease1);

        let probe2 = Probe::new(200, &[]);
        let mut lease2 = q.claim(&lib, &id, &probe2).unwrap().unwrap();
        lease2.stop_heartbeat();
        lease2.clear_killed_stages(&lib).unwrap();

        assert!(
            !clean_dir.exists(),
            "unchanged >2 MiB private output with Mark::FullFile must be removed"
        );
        assert_eq!(
            fs::read(&mid_out).unwrap(),
            expected_mid,
            ">2 MiB private output modified in the middle must NEVER be removed"
        );
        assert_eq!(
            fs::read(&sampled_out).unwrap(),
            payload,
            "private output backed only by sampled Mark::File must NEVER be removed"
        );

        let job = q.get(&id).unwrap();
        assert!(!job.owned_files.contains_key(clean_name));
        assert!(!job.private_outputs.contains_key(clean_name));
        assert!(job.owned_files.contains_key(mid_name));
        assert!(job.owned_files.contains_key(sampled_name));
        let unverified = unverified_staging(&job, &lease2.job_dir()).unwrap();
        assert_eq!(unverified.len(), 2, "{unverified:?}");
    }

    #[test]
    fn clear_killed_stages_preserves_unreadable_private_folder_and_non_private_mode_keeps_private_outputs()
     {
        let (_tmp, lib, q) = setup();
        let probe1 = Probe::new(100, &[]);
        let id = lib
            .write(|tx| {
                q.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    "sess-priv-modes",
                    serde_json::json!({}),
                )
            })
            .unwrap();
        let mut lease1 = q.claim(&lib, &id, &probe1).unwrap().unwrap();
        lease1.stop_heartbeat();
        let recorder = lease1.stage_recorder();

        // 1. Killed non-private copy stage -> cleared even in non-private mode.
        let copy_path = lease1.job_dir().join("audio.copy.m4a");
        lease1.reserve_stage(&lib, &copy_path).unwrap();
        fs::write(&copy_path, b"killed-copy").unwrap();
        let copy_id =
            crate::cleanup::FileIdentity::from_file(&fs::File::open(&copy_path).unwrap()).unwrap();
        lease1.created_stage(&lib, &copy_path, copy_id).unwrap();

        // 2. Proven private encoder output -> preserved in non-private mode,
        //    then cleaned when full `clear_killed_stages` runs.
        let priv_name = ".broscribe-out-audio.priv.m4a";
        let priv_dir = lease1.job_dir().join(priv_name);
        lease1.reserve_stage(&lib, &priv_dir).unwrap();
        fs::create_dir(&priv_dir).unwrap();
        let priv_id = crate::cleanup::FileIdentity::from_dir(&priv_dir).unwrap();
        lease1.created_stage(&lib, &priv_dir, priv_id).unwrap();
        let priv_out = priv_dir.join("audio.priv.m4a");
        fs::write(&priv_out, b"intact-last-copy").unwrap();
        {
            let mut f = fs::File::open(&priv_out).unwrap();
            let fid = crate::cleanup::FileIdentity::from_file(&f).unwrap();
            let mark = crate::ledger::full_handle_mark(&priv_out, &mut f).unwrap();
            recorder
                .record_private_output(&lib, &priv_dir, &priv_out, fid, mark)
                .unwrap();
        }

        // 3. Unreadable private folder (unix chmod 000) -> must NOT fail cleanup;
        //    stays listed as `UnverifiedStaging` so a valid save can still proceed.
        #[cfg(unix)]
        let unreadable_dir = {
            use std::os::unix::fs::PermissionsExt as _;
            let name = ".broscribe-out-audio.locked.m4a";
            let dir = lease1.job_dir().join(name);
            lease1.reserve_stage(&lib, &dir).unwrap();
            fs::create_dir(&dir).unwrap();
            let dir_id = crate::cleanup::FileIdentity::from_dir(&dir).unwrap();
            lease1.created_stage(&lib, &dir, dir_id).unwrap();
            fs::write(dir.join("audio.locked.m4a"), b"locked-aac").unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
            dir
        };

        drop(lease1);

        let probe2 = Probe::new(200, &[]);
        let mut lease2 = q.claim(&lib, &id, &probe2).unwrap().unwrap();
        lease2.stop_heartbeat();

        // Non-private mode removes the killed copy stage but keeps the intact private AAC.
        lease2.clear_killed_non_private_stages(&lib).unwrap();
        assert!(!copy_path.exists());
        assert_eq!(fs::read(&priv_out).unwrap(), b"intact-last-copy");

        // Full cleanup removes the proven private AAC AND does not error on the unreadable folder.
        lease2.clear_killed_stages(&lib).unwrap();
        assert!(!priv_dir.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let job = q.get(&id).unwrap();
            let unverified = unverified_staging(&job, &lease2.job_dir()).unwrap();
            assert!(
                unverified.iter().any(|item| item.path == unreadable_dir),
                "unreadable private folder must remain listed as UnverifiedStaging: {unverified:?}"
            );
            // Restore permissions so tempdir cleanup succeeds.
            fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}
