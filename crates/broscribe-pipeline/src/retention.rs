//! Applying recording retention (design §7.2, plan §§9.10, 10): deletes the
//! recordings [`broscribe_core::retention::eligible`] marks as due, with
//! their intermediates, and keeps `recording.delete_after` current.
//!
//! What a deletion removes: the owned recording in the meeting folder,
//! playback caches under `<cache dir>/playback/` named by the recording's
//! SHA-256, the staged `audio.*` copies in the settled queue job folders of
//! the same recording (folders derived from its keys whose record is gone
//! go whole) and the saved capture journal of its session. Transcripts,
//! enrichment, metadata and voice embeddings stay. A referenced original is
//! never touched.
//!
//! Each meeting is one removal ([`cleanup::remove`], design.md "Deletion
//! and cleanup invariants"), planned by [`Planner::plan_meeting`] — the one
//! plan `explain`, a dry run, the `delete-now` preview and the locked
//! commit render — and decided again under the library lock and the
//! cleanup fence. Anything not proven (a job folder that may be another
//! meeting's or is in use, a record or folder that cannot be read, an
//! unreadable `meeting.json`) removes nothing of that meeting and leaves a
//! pending entry Activity shows with Try again; the other meetings of the
//! pass go on. The record and index are saved before unlinking, so Try again
//! can finish removing files left after the record says `deleted`.
//!
//! Triggers: workers apply retention after import, batch, reprocess, recording
//! finalization and confirmation jobs; CLI/MCP naming operations also use
//! scoped retention. A library-wide [`apply`] also removes the kept
//! enrollment readings (`people/*/enrollment/*.wav`) that are due, one
//! removal per person. Only counts are logged.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use broscribe_core::cleanup::{self, Doubt, PendingEntry, Removal, Removed, Target};
use broscribe_core::config::{Config, Retention};
use broscribe_core::confirmation::{self, Preview};
use broscribe_core::index::Index;
use broscribe_core::ledger;
use broscribe_core::lifecycle::{self, owned_recording_file as owned_file};
use broscribe_core::process::ProcessProbe;
use broscribe_core::publication::{RetentionTarget, TranscriptRevision};
use broscribe_core::queue::{Job, JobId, JobState, Queue, RECORD_FINAL_KIND};
pub use broscribe_core::retention::Interruption;
use broscribe_core::retention::{self, DeleteReason, RetentionStatus, StopReason, Verdict};
use broscribe_core::schema::{self, Meeting, RecordingState};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, WriteTx};
use chrono::{DateTime, FixedOffset, TimeDelta};
use serde::{Deserialize, Serialize};

/// Options of one retention run.
#[derive(Clone, Debug, Default)]
pub struct RetentionOptions {
    pub delete_now: bool,
    /// The confirmed removal for an immediate, single-recording deletion.
    pub expected_removal: Option<String>,
    /// Report what would happen; change nothing.
    pub dry_run: bool,
    /// Only these meetings. `None` also covers kept enrollment readings.
    pub meetings: Option<Vec<MeetingId>>,
    /// The application cache directory (playback caches live under
    /// [`retention::PLAYBACK_CACHE_DIR`] inside it); `None`: no caches to
    /// clean.
    pub cache_dir: Option<PathBuf>,
    /// The capture journals (`<data_dir>/journal`); `None`: the data
    /// folder's when the run knows it, else none.
    pub journal_root: Option<PathBuf>,
    /// The time to decide at; `None`: now.
    pub now: Option<DateTime<FixedOffset>>,
}

/// The retention preview that was admitted for a batch of summaries.
#[derive(Debug, Deserialize, Serialize)]
pub struct PublicationConfirmation {
    pub scope: Vec<MeetingId>,
    pub token: String,
}

/// What a run did (or, with `dry_run`, would do). Counts, and the pending
/// removals with their plain reasons.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RetentionReport {
    pub dry_run: bool,
    /// Meetings looked at.
    pub checked: usize,
    /// Settled removal attempts (or their plans under `dry_run`).
    /// Each entry reports the outcome for its main recording file.
    pub deleted: Vec<Deletion>,
    /// Due recordings left alone because a queue job works on the meeting.
    pub kept_for_live_jobs: usize,
    /// Recorded size of those recordings: a later run deletes them once the
    /// job is over.
    pub kept_for_live_jobs_bytes: u64,
    /// Meetings whose `recording.delete_after` was updated (or would be).
    pub due_dates_updated: usize,
    /// Leftover files of earlier, interrupted deletions removed (meetings
    /// with leftovers, under `dry_run`).
    pub leftovers_removed: usize,
    /// Files in proven recording and leftover removal plans, including copies.
    #[serde(skip)]
    pub recording_files: usize,
    /// Why the pass stopped, with the targets it left untouched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interruption: Option<Interruption>,
    /// Enrollment WAVs removed (or due under `dry_run`).
    pub enrollment_files_removed: usize,
    /// Scheduled expiry is independent of audio deletion and its confirmations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub visual_text_removed: Vec<MeetingId>,
    /// A journal need not have a meeting ID. Report only a count.
    #[serde(skip_serializing_if = "is_zero")]
    pub journal_visual_text_removed: usize,
    /// Image selections removed on schedule, counting files rather than crops.
    #[serde(skip_serializing_if = "is_zero")]
    pub visual_crops_removed: usize,
    /// Folders whose `meeting.json` could not be read and whose name gives
    /// no meeting ID (one that does is pending instead).
    pub unreadable: usize,
    /// People whose kept voice readings are pending because their profile
    /// could not be read.
    pub unreadable_people: usize,
    /// Queue records that could not be read.
    pub unreadable_jobs: usize,
    /// Removals this run left pending (or, under `dry_run`, would): each
    /// target with its items, their reasons and the one instruction.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<PendingEntry>,
    /// Items left in place by leftover cleanup (not attached to a `Deletion`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_in_place: Vec<cleanup::LeftItem>,
    /// Exact affected recordings and readings behind the public counts.
    #[serde(skip)]
    targets: Vec<String>,
    #[serde(skip)]
    removals: BTreeMap<String, String>,
}

/// One meeting's retention verdict with what decided it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MeetingRetention {
    pub meeting_id: MeetingId,
    /// The verdict, its due date and the blocking shown speakers
    /// ([`retention::explain`]), or `cannot_inspect` when its removal would
    /// be pending.
    #[serde(flatten)]
    pub verdict: Explained,
    /// The queue jobs holding the recording back (what makes the verdict
    /// `live_jobs`); empty for any other.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub live_jobs: Vec<JobId>,
}

impl MeetingRetention {
    /// The decided verdict; `None` when the removal would be pending.
    pub fn status(&self) -> Option<&RetentionStatus> {
        match &self.verdict {
            Explained::Decided(status) => Some(status),
            Explained::CannotInspect(_) => None,
        }
    }
}

/// What [`explain`] can say of one meeting.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Explained {
    /// The plan decided: `verdict`, `reason`, `due_at`, `blocking_speakers`.
    Decided(RetentionStatus),
    /// Its removal would be pending (`verdict: cannot_inspect`): nothing
    /// goes until the listed items are dealt with.
    CannotInspect(Box<CannotInspect>),
}

/// [`Explained::CannotInspect`]: the pending removal the plan would leave.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CannotInspect {
    /// Always `cannot_inspect`, where a decided verdict says `delete` or
    /// `keep`.
    pub verdict: &'static str,
    /// Always [`cleanup::PENDING`].
    pub reason: &'static str,
    /// The reasons in plain words, then the one instruction.
    pub message: String,
    pub pending: PendingEntry,
}

impl CannotInspect {
    fn of(entry: PendingEntry) -> Self {
        Self {
            verdict: cleanup::CANNOT_INSPECT,
            reason: cleanup::PENDING,
            message: format!("{} {}", entry.summary(), entry.advice),
            pending: entry,
        }
    }
}

/// What [`explain`] read: identifiers, reasons and counts only.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RetentionExplanation {
    /// In library order.
    pub meetings: Vec<MeetingRetention>,
    /// Folders whose `meeting.json` could not be read and whose name gives
    /// no meeting ID.
    pub unreadable: usize,
    /// Queue records that could not be read.
    pub unreadable_jobs: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Deletion {
    pub meeting_id: MeetingId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub reason: DeleteReason,
    pub recording_outcome: RecordingOutcome,
    /// Size of the recording file deleted (its recorded size under `dry_run`).
    pub bytes: u64,
    /// Files removed: the recording plus intermediates (0 under `dry_run`).
    pub files: usize,
    /// What the removal leaves where it is (a recording another meeting
    /// still uses, a file changed since BroScribe made it).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_in_place: Vec<cleanup::LeftItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingOutcome {
    Removed,
    LeftInPlace,
    AlreadyAbsent,
}

/// `retention apply [--dry-run]`: decides every meeting (or
/// `opts.meetings`) and applies the verdicts.
pub fn apply(
    lib: &Library,
    config: &Config,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
) -> Result<RetentionReport> {
    apply_with(
        lib,
        config,
        PolicySource::Snapshot,
        probe,
        opts,
        &mut Writer::Library(lib),
    )
}

/// [`apply`] under the policy configured in `data_dir` now, read again
/// under the lock before each deletion: the user may switch the policy
/// while a long-running worker or a run is under way, and a recording the
/// current policy keeps is never deleted.
pub fn apply_current(
    lib: &Library,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
) -> Result<RetentionReport> {
    let config = Config::load(data_dir)?;
    let source = if opts.meetings.is_none() && !opts.dry_run {
        PolicySource::Scheduled(data_dir)
    } else {
        PolicySource::Latest(data_dir)
    };
    let report = apply_with(lib, &config, source, probe, opts, &mut Writer::Library(lib))?;
    if opts.meetings.is_none()
        && !opts.dry_run
        && (report.has_deletions()
            || !report.deleted.is_empty()
            || !report.left_in_place.is_empty()
            || report.interruption.is_some())
    {
        publish_storage_receipt(lib, &report);
    }
    Ok(report)
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

fn publish_storage_receipt(lib: &Library, report: &RetentionReport) {
    let deleted = report.recording_count(RecordingOutcome::Removed);
    let mut words = format!(
        "Recordings removed: {deleted}. Kept voice readings removed: {}.",
        report.enrollment_files_removed
    );
    let visual_files = report.visual_text_removed.len() + report.journal_visual_text_removed;
    if visual_files > 0 {
        words.push_str(&format!(" Visual text files removed: {visual_files}."));
    }
    if report.visual_crops_removed > 0 {
        words.push_str(&format!(
            " Screen crop files removed: {}.",
            report.visual_crops_removed
        ));
    }
    if report.leftovers_removed > 0 {
        words.push_str(&format!(
            " Leftover recording files removed: {}.",
            report.leftovers_removed
        ));
    }
    let retained: Vec<_> = report
        .deleted
        .iter()
        .flat_map(|item| item.left_in_place.iter().cloned())
        .chain(report.left_in_place.iter().cloned())
        .collect();
    let mut details = vec![cleanup::LeftItem::details(&retained)];
    let visual_pending = retained
        .iter()
        .any(|item| item.path.ends_with(cleanup::VISUAL_CONTEXT));
    if visual_pending {
        words.push_str(" Visual text cleanup was incomplete.");
    }
    if retained
        .iter()
        .any(|item| item.path.ends_with(cleanup::VISUAL_CROPS))
    {
        words.push_str(" Screen crop cleanup was incomplete.");
    }
    if !retained.is_empty() {
        words.push_str(" Some files stayed in place. See Copy details.");
    }
    if let Some(stop) = &report.interruption {
        words.push(' ');
        words.push_str(&stop.reason.summary(
            stop.changed_target.as_deref(),
            stop.untouched_targets.iter().map(String::as_str),
        ));
        details.extend(
            report
                .deleted
                .iter()
                .map(|item| format!("Processed {}.", item.meeting_id)),
        );
        details.extend(stop.details());
    }
    if let Err(error) = broscribe_core::activity::CleanupReceipt::publish_scheduled_storage(
        lib,
        words,
        details
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        report.interruption.is_some(),
        report,
    ) {
        tracing::warn!(
            code = error.code(),
            "could not publish the Storage rule receipt"
        );
    }
}

/// [`apply_current`] for a caller that already holds `config`: it picks
/// the candidates; every deletion and due-date write decides again under
/// the lock with the policy read from `data_dir` there.
pub fn apply_reloading(
    lib: &Library,
    config: &Config,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
) -> Result<RetentionReport> {
    apply_with(
        lib,
        config,
        PolicySource::Latest(data_dir),
        probe,
        opts,
        &mut Writer::Library(lib),
    )
}

pub fn apply_locked(
    tx: &mut WriteTx<'_>,
    config: &Config,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
) -> Result<RetentionReport> {
    let lib = tx.library().clone();
    apply_with(
        &lib,
        config,
        PolicySource::Latest(data_dir),
        probe,
        opts,
        &mut Writer::Held(tx),
    )
}

/// Retention after publication applies only to the revisions that completed.
pub fn apply_publications(
    lib: &Library,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    publications: &[TranscriptRevision],
    cache_dir: &Path,
) -> Result<RetentionReport> {
    let targets: Vec<_> = publications
        .iter()
        .filter_map(TranscriptRevision::retention_target)
        .collect();
    apply_targets(lib, data_dir, probe, &targets, cache_dir)
}

pub fn apply_targets(
    lib: &Library,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    targets: &[RetentionTarget],
    cache_dir: &Path,
) -> Result<RetentionReport> {
    if targets.is_empty() {
        return Ok(RetentionReport::default());
    }
    let config = Config::load(data_dir)?;
    let mut ids: Vec<_> = targets
        .iter()
        .map(|target| target.revision().meeting().clone())
        .collect();
    ids.sort();
    ids.dedup();
    apply_with(
        lib,
        &config,
        PolicySource::Published(data_dir, targets),
        probe,
        &RetentionOptions {
            meetings: Some(ids),
            cache_dir: Some(cache_dir.to_owned()),
            ..Default::default()
        },
        &mut Writer::Library(lib),
    )
}

/// Apply a policy the caller has already previewed. Recheck the expected
/// rule before each policy-driven write, using the existing library lock.
pub fn apply_expected(
    lib: &Library,
    config: &Config,
    data_dir: &Path,
    expected: Retention,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
) -> Result<RetentionReport> {
    if config.retention != expected {
        return Err(policy_changed());
    }
    apply_with(
        lib,
        config,
        PolicySource::Expected(data_dir),
        probe,
        opts,
        &mut Writer::Library(lib),
    )
}

/// A preview is scoped to the library, requested meetings and policy, even
/// when two scopes have the same displayed totals.
pub fn confirmation(
    lib: &Library,
    config: &Config,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
) -> Result<Preview<RetentionReport>> {
    let mut dry_run = opts.clone();
    dry_run.dry_run = true;
    let report = apply(lib, config, probe, &dry_run)?;
    Preview::from_resolved(&report, Clone::clone, |report| {
        confirmation::digest(&(
            lib.root(),
            config.retention,
            &opts.meetings,
            report,
            &report.targets,
            &report.removals,
        ))
    })
}

/// Admit the batch under the writer and recheck each target under its own
/// write lock. The preview and commits use the same decision time.
pub fn apply_confirmed(
    lib: &Library,
    data_dir: &Path,
    expected_policy: Option<Retention>,
    expected: &str,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
) -> Result<(Retention, RetentionReport)> {
    apply_confirmed_scope(lib, data_dir, expected_policy, expected, probe, opts, None)
}

/// Recheck the approved batch scope, then apply retention only to completed
/// publications whose transcript is still current.
pub fn apply_confirmed_publications(
    lib: &Library,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    publications: &[TranscriptRevision],
    cache_dir: &Path,
    approved: &PublicationConfirmation,
) -> Result<RetentionReport> {
    let targets: Vec<_> = publications
        .iter()
        .filter_map(TranscriptRevision::retention_target)
        .collect();
    if targets.is_empty() {
        return Ok(RetentionReport::default());
    }
    let opts = RetentionOptions {
        meetings: Some(approved.scope.clone()),
        cache_dir: Some(cache_dir.to_owned()),
        ..Default::default()
    };
    apply_confirmed_scope(
        lib,
        data_dir,
        None,
        &approved.token,
        probe,
        &opts,
        Some(&targets),
    )
    .map(|(_, report)| report)
}

fn apply_confirmed_scope(
    lib: &Library,
    data_dir: &Path,
    expected_policy: Option<Retention>,
    expected: &str,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
    publications: Option<&[RetentionTarget]>,
) -> Result<(Retention, RetentionReport)> {
    let mut opts = opts.clone();
    opts.journal_root = opts
        .journal_root
        .or_else(|| Some(lifecycle::journal_root(data_dir)));
    let (config, now, removals) = lib.write_admitted(
        || {
            let config = Config::load(data_dir)?;
            if expected_policy.is_some_and(|policy| policy != config.retention) {
                return Err(confirmation::changed());
            }
            let mut preview_opts = opts.clone();
            preview_opts.now = Some(opts.now.unwrap_or_else(schema::now));
            let preview = cleanup::fenced(lib.root(), || {
                confirmation::admit(Some(expected), || {
                    confirmation(lib, &config, probe, &preview_opts)
                })
            })?;
            Ok((config, preview_opts.now, preview.label.removals))
        },
        |_, admitted| Ok(admitted),
    )?;
    opts.now = now;
    let progress = std::cell::RefCell::new(ConfirmedProgress {
        pending: removals.keys().cloned().collect(),
        ..ConfirmedProgress::default()
    });
    let report = apply_with(
        lib,
        &config,
        PolicySource::Confirmed {
            data_dir,
            publications,
            removals: &removals,
            progress: &progress,
        },
        probe,
        &opts,
        &mut Writer::Library(lib),
    )?;
    Ok((config.retention, report))
}

#[derive(Default)]
struct ConfirmedProgress {
    pending: BTreeSet<String>,
    changed: Option<String>,
}

enum Writer<'a, 'lib> {
    Library(&'a Library),
    Held(&'a mut WriteTx<'lib>),
}

impl Writer<'_, '_> {
    fn write<T>(&mut self, f: impl FnOnce(&mut WriteTx<'_>) -> Result<T>) -> Result<T> {
        match self {
            Self::Library(lib) => lib.write_batch_turn(f),
            Self::Held(tx) => f(tx),
        }
    }
}

#[derive(Clone, Copy)]
enum PolicySource<'a> {
    Snapshot,
    Latest(&'a Path),
    Scheduled(&'a Path),
    Published(&'a Path, &'a [RetentionTarget]),
    Expected(&'a Path),
    Confirmed {
        data_dir: &'a Path,
        publications: Option<&'a [RetentionTarget]>,
        removals: &'a BTreeMap<String, String>,
        progress: &'a std::cell::RefCell<ConfirmedProgress>,
    },
}

impl PolicySource<'_> {
    fn accepts(self, meeting: &Meeting) -> Result<bool> {
        if let Self::Published(_, targets)
        | Self::Confirmed {
            publications: Some(targets),
            ..
        } = self
        {
            for target in targets
                .iter()
                .filter(|target| target.revision().meeting() == &meeting.id)
            {
                if target.matches(meeting)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        Ok(true)
    }

    fn expects(self, target: &Target) -> bool {
        matches!(self, Self::Confirmed { removals, .. } if removals.contains_key(&target.key()))
    }

    fn interruption(
        self,
        error: &Error,
        target: Option<&Target>,
        preserve_receipt: bool,
        remaining: impl FnOnce() -> Vec<String>,
    ) -> Option<Interruption> {
        let reason = match error.code() {
            POLICY_CHANGED => Some(StopReason::PolicyChanged),
            cleanup::RECOVERY_UNWRITABLE => Some(StopReason::PendingWriteFailed),
            cleanup::RECOVERY_PROGRESS_UNWRITABLE => Some(StopReason::ProgressWriteFailed),
            _ => None,
        };
        let fallback = || {
            (preserve_receipt || matches!(self, Self::Scheduled(_)))
                .then(|| StopReason::failed(error))
        };
        if let Self::Confirmed { progress, .. } = self {
            let progress = progress.borrow();
            let reason = reason
                .or_else(|| {
                    progress
                        .changed
                        .is_some()
                        .then_some(StopReason::TargetChanged)
                })
                .or_else(fallback)?;
            let mut untouched = progress.pending.clone();
            if let Some(changed) = &progress.changed {
                untouched.remove(changed);
            }
            if reason == StopReason::PendingWriteFailed
                && let Some(target) = target
            {
                // Checking the confirmed plan consumed this key, but it never unlinked anything.
                untouched.insert(target.key());
            }
            return Some(Interruption {
                reason,
                untouched_targets: untouched.into_iter().collect(),
                changed_target: progress.changed.clone(),
            });
        }
        reason.or_else(fallback).map(|reason| Interruption {
            reason,
            changed_target: None,
            untouched_targets: remaining(),
        })
    }

    fn check_removal(self, target: &Target, removal: Option<&Removal>) -> Result<()> {
        if let Self::Confirmed {
            removals, progress, ..
        } = self
        {
            let current = removal
                .filter(|removal| removal.is_proven())
                .map(Removal::digest)
                .transpose()?;
            let key = target.key();
            let mut progress = progress.borrow_mut();
            if removals.get(&key) != current.as_ref() {
                progress.changed = Some(key);
                return Err(confirmation::changed());
            }
            progress.pending.remove(&key);
        }
        Ok(())
    }
}

/// The data folder a policy source reads, whose journals a run inspects.
fn source_data_dir<'a>(source: &PolicySource<'a>) -> Option<&'a Path> {
    match *source {
        PolicySource::Snapshot => None,
        PolicySource::Latest(dir)
        | PolicySource::Scheduled(dir)
        | PolicySource::Published(dir, _)
        | PolicySource::Expected(dir)
        | PolicySource::Confirmed { data_dir: dir, .. } => Some(dir),
    }
}

const POLICY_CHANGED: &str = "retention_policy_changed";

fn policy_changed() -> Error {
    Error::Service {
        code: POLICY_CHANGED,
        message: "The retention rule changed. Preview the current rule before applying it.".into(),
    }
}

fn apply_with(
    lib: &Library,
    config: &Config,
    source: PolicySource<'_>,
    probe: &dyn ProcessProbe,
    opts: &RetentionOptions,
    writer: &mut Writer<'_, '_>,
) -> Result<RetentionReport> {
    let now = opts.now.unwrap_or_else(schema::now);
    let queue = if opts.dry_run {
        Queue::open_existing(lib.root())?
    } else {
        Some(Queue::open(lib.root())?)
    };
    let invalid = match &queue {
        Some(queue) => queue.snapshot()?.invalid,
        None => Vec::new(),
    };
    let journal_root = opts
        .journal_root
        .clone()
        .or_else(|| source_data_dir(&source).map(lifecycle::journal_root));
    let mut report = RetentionReport {
        dry_run: opts.dry_run,
        unreadable_jobs: invalid.len(),
        ..RetentionReport::default()
    };
    let planner = Planner::new(
        lib,
        queue.as_ref(),
        probe,
        now,
        Locations {
            cache_dir: opts.cache_dir.as_deref(),
            journal_root: journal_root.as_deref(),
        },
        PlanPurpose::for_run(opts.delete_now),
    );
    let entries = cleanup::pending_entries(lib.root())?;
    let pending: BTreeMap<_, _> = entries
        .iter()
        .filter_map(|entry| match &entry.target {
            Target::Recording(id) => Some((id.clone(), entry)),
            _ => None,
        })
        .collect();
    let strict = !matches!(config.retention, Retention::KeepForever);
    let mut first_error = None;
    let mut candidates = candidates(
        lib,
        opts.meetings.as_deref(),
        source,
        &mut report.unreadable,
    )?
    .into_iter();
    // An interrupted recording removal must not strand later visual deadlines.
    if let PolicySource::Scheduled(data) = source
        && !opts.delete_now
    {
        let data = broscribe_core::fsutil::stable_path(data);
        if lib.cleanup_data_dir() == Some(data.as_path()) {
            let root = lifecycle::journal_root(&data);
            if opts
                .journal_root
                .as_deref()
                .is_none_or(|path| broscribe_core::fsutil::stable_path(path) == root)
            {
                report.expire_journal_text(writer, &root, now);
            }
        }
        use ledger::visual::SelectionFile;
        for (candidate, _) in candidates.as_slice() {
            for selection in [SelectionFile::Text, SelectionFile::Crops] {
                report.expire_visual_selection(writer, candidate, now, selection);
            }
        }
    }
    while let Some((candidate, accepted)) = candidates.next() {
        let target = candidate.target();
        let confirmed = source.expects(&target);
        // Each meeting is planned, committed and reported on its own: one
        // whose removal is pending keeps everything of it; the others go on.
        let mut progress = CommitProgress::default();
        let mut planned = false;
        let outcome = (|| -> Result<()> {
            let decision = match candidate {
                Candidate::Meeting(dir, mut meeting) => {
                    if !accepted? {
                        return Ok(());
                    }
                    report.checked += 1;
                    let dispatch = !opts.dry_run && !meeting.pending_confirmations.is_empty();
                    if dispatch {
                        meeting = writer.write(|tx| {
                            let mut latest = tx.load_meeting(&meeting.id)?;
                            if source.accepts(&latest)? {
                                dispatch_before_cleanup(tx, &mut latest);
                            }
                            Ok(Box::new(latest))
                        })?;
                        if !source.accepts(&meeting)? {
                            return Ok(());
                        }
                    }
                    // Dispatch can either transfer the hold to a queued job or
                    // clear stale work. Report the former without expanding the
                    // set of recordings approved for deletion in the latter.
                    let unapproved = dispatch
                        && matches!(source, PolicySource::Confirmed { .. })
                        && !confirmed
                        && meeting.pending_confirmations.is_empty();
                    let plan = planner.plan_meeting(config, dir, *meeting, true);
                    if unapproved && !matches!(plan.action, Action::KeptForLiveJobs { .. }) {
                        return Ok(());
                    }
                    Decision::Plan(Box::new(plan))
                }
                Candidate::Blocked(removal) => {
                    if !strict
                        && !opts.delete_now
                        && !target.meeting().is_some_and(|id| pending.contains_key(id))
                    {
                        return Ok(());
                    }
                    Decision::Blocked(*removal)
                }
            };
            let existing = target.meeting().and_then(|id| pending.get(id).copied());
            if !opts.delete_now
                && !confirmed
                && let Some(entry) = existing
                && !auto_resumes_after_record_repair(entry)
            {
                report.render_commit(Committed::Pending(entry.clone(), 0));
                return Ok(());
            }
            if opts.dry_run {
                return report.render_preview(decision);
            }
            if !confirmed && let Decision::Plan(plan) = &decision {
                match &plan.action {
                    Action::None if existing.is_none() => return Ok(()),
                    Action::KeptForLiveJobs { bytes } => {
                        report.kept_for_live(*bytes);
                        return Ok(());
                    }
                    // Nothing to remove now: the library lock is not taken.
                    Action::Leftovers(removal) if removal.is_empty() && existing.is_none() => {
                        return Ok(());
                    }
                    _ => {}
                }
            }
            planned = matches!(&decision, Decision::Plan(plan) if plan.action.removes_files());
            let committed = commit_locked(
                writer,
                config,
                source,
                &planner,
                &target,
                opts.expected_removal.as_deref(),
                &mut progress,
            )?;
            report.render_commit(committed);
            if let Some(error) = progress.stop.take() {
                return Err(error);
            }
            #[cfg(test)]
            if let Some(hook) = AFTER_MEETING_COMMIT.take() {
                hook();
            }
            Ok(())
        })();
        if let Err(e) = outcome {
            let preserve = report.has_deletions();
            if let Some(stop) = source.interruption(&e, Some(&target), preserve, || {
                let mut targets = BTreeSet::new();
                let scheduled = matches!(source, PolicySource::Scheduled(_));
                if (!scheduled || planned) && (!progress.attempted || no_removal_attempt(&e)) {
                    targets.insert(target.key());
                }
                targets.extend(candidates.by_ref().filter_map(|(candidate, _)| {
                    let target = candidate.target();
                    if scheduled {
                        let Candidate::Meeting(dir, meeting) = candidate else {
                            return None;
                        };
                        if pending
                            .get(&meeting.id)
                            .is_some_and(|entry| !auto_resumes_after_record_repair(entry))
                            || !planner
                                .plan_meeting(config, dir, *meeting, true)
                                .action
                                .removes_files()
                        {
                            return None;
                        }
                    }
                    Some(target.key())
                }));
                if opts.meetings.is_none()
                    && (matches!(source, PolicySource::Scheduled(_))
                        || matches!(
                            e.code(),
                            cleanup::RECOVERY_UNWRITABLE | cleanup::RECOVERY_PROGRESS_UNWRITABLE
                        ))
                {
                    match person_folders(lib) {
                        Ok(people) => {
                            targets.extend(
                                people
                                    .into_iter()
                                    .filter(|id| {
                                        !matches!(source, PolicySource::Scheduled(_))
                                            || plan_readings(lib, config, now, id).removes_files()
                                    })
                                    .map(|id| Target::Readings(id).key()),
                            );
                        }
                        Err(error) => tracing::warn!(
                            code = error.code(),
                            "couldn't list the remaining kept readings"
                        ),
                    }
                }
                targets.into_iter().collect()
            }) {
                report.interruption = Some(stop);
                return Ok(report);
            }
            if e.code() == confirmation::CHANGED_CODE {
                return Err(e);
            }
            // Continue after other target errors and remember the first one.
            tracing::warn!(code = e.code(), "retention left a meeting undecided");
            first_error.get_or_insert(e);
        }
    }
    if opts.meetings.is_none() {
        match remove_enrollments(lib, writer, config, source, now, opts.dry_run, None) {
            Ok(enrollments) => report.add_enrollments(enrollments),
            Err(e) => {
                if let Some(stop) = source.interruption(&e, None, report.has_deletions(), Vec::new)
                {
                    report.interruption = Some(stop);
                    return Ok(report);
                }
                if e.code() == confirmation::CHANGED_CODE {
                    return Err(e);
                }
                tracing::warn!(code = e.code(), "retention left kept readings undecided");
                first_error.get_or_insert(e);
            }
        }
    }
    if report.interruption.is_some() {
        return Ok(report);
    }
    report.targets.sort_unstable();
    tracing::info!(
        dry_run = report.dry_run,
        checked = report.checked,
        deleted = report.recording_count(RecordingOutcome::Removed),
        kept_for_live_jobs = report.kept_for_live_jobs,
        due_dates_updated = report.due_dates_updated,
        leftovers_removed = report.leftovers_removed,
        unreadable_jobs = report.unreadable_jobs,
        pending = report.pending.len(),
        "retention"
    );
    if let Some(error) = first_error {
        report.interruption = source.interruption(&error, None, report.has_deletions(), Vec::new);
        if report.interruption.is_none() {
            return Err(error);
        }
    }
    Ok(report)
}

fn no_removal_attempt(error: &Error) -> bool {
    matches!(
        error.code(),
        "library_busy" | POLICY_CHANGED | cleanup::RECOVERY_UNWRITABLE
    )
}

fn blocked_explanation(removal: &Removal) -> MeetingRetention {
    let entry = removal.pending().expect("a blocked recording is pending");
    MeetingRetention {
        meeting_id: entry.target.meeting().expect("recording target").clone(),
        verdict: Explained::CannotInspect(Box::new(CannotInspect::of(entry))),
        live_jobs: Vec::new(),
    }
}

/// An untouched scheduled retention entry blocked only on an unreadable
/// meeting record resumes automatically once the record is readable again.
fn auto_resumes_after_record_repair(entry: &PendingEntry) -> bool {
    entry.untouched
        && !entry.delete_now
        && !entry.preview_only
        && !entry.items.is_empty()
        && entry
            .items
            .iter()
            .all(|item| item.reason == Doubt::RestoreMeeting)
}

impl RetentionReport {
    // Enumerate the current profile once, outside the write lock. Open a
    // transaction only for a journal containing selection data or its proof.
    fn expire_journal_text(
        &mut self,
        writer: &mut Writer<'_, '_>,
        root: &Path,
        now: DateTime<FixedOffset>,
    ) {
        use ledger::visual::{self, Outcome};
        if !cleanup::present_or_unknown(root) {
            return;
        }
        let Ok(entries) = cleanup::entries(root) else {
            self.left_in_place.push(cleanup::LeftItem {
                path: root.to_owned(),
                reason: cleanup::Left::Unreadable,
            });
            return;
        };
        for entry in entries {
            let name = entry.file_name();
            let Some(session) = name.to_str().filter(|s| lifecycle::is_session_id(s)) else {
                continue;
            };
            let dir = entry.path();
            let path = dir.join(cleanup::VISUAL_CONTEXT);
            let reason = match entry.file_type() {
                Err(_) => cleanup::Left::Unreadable,
                Ok(kind) if !kind.is_dir() => continue,
                _ if !cleanup::present_or_unknown(&path)
                    && !cleanup::present_or_unknown(&cleanup::journal_proof_path(&path)) =>
                {
                    continue;
                }
                _ => match writer.write(|tx| visual::expire_journal_text(tx, session, now)) {
                    Ok(Outcome::Absent | Outcome::NotDue) => continue,
                    Ok(Outcome::Removed) => {
                        self.journal_visual_text_removed += 1;
                        continue;
                    }
                    Ok(Outcome::Retained(reason)) => reason,
                    Err(error) => {
                        tracing::warn!(
                            code = error.code(),
                            "journal visual text cleanup is pending"
                        );
                        cleanup::Left::Unreadable
                    }
                },
            };
            self.left_in_place.push(cleanup::LeftItem { path, reason });
        }
    }

    /// Reuse the scheduled meeting scan. Keep explicit audio removals, policy
    /// previews and saves out of this path, even if a deadline has passed.
    fn expire_visual_selection(
        &mut self,
        writer: &mut Writer<'_, '_>,
        candidate: &Candidate,
        now: DateTime<FixedOffset>,
        selection: ledger::visual::SelectionFile,
    ) {
        use ledger::visual::{self, Outcome, Request, SelectionFile};
        let (dir, meeting) = match candidate {
            Candidate::Meeting(dir, meeting) => (dir, meeting),
            Candidate::Blocked(removal) => {
                for item in removal
                    .pending()
                    .into_iter()
                    .flat_map(|pending| pending.items)
                {
                    let path = item.path.join(selection.name());
                    if cleanup::present_or_unknown(&path) {
                        self.left_in_place.push(cleanup::LeftItem {
                            path,
                            reason: cleanup::Left::Unreadable,
                        });
                    }
                }
                return;
            }
        };
        let path = dir.join(selection.name());
        if !cleanup::present_or_unknown(&path) {
            return;
        }
        let id = &meeting.id;
        match writer.write(|tx| visual::retire_selection(tx, id, selection, Request::Expire(now))) {
            Ok(Outcome::Absent | Outcome::NotDue) => {}
            Ok(Outcome::Removed) => match selection {
                SelectionFile::Text => self.visual_text_removed.push(id.clone()),
                SelectionFile::Crops => self.visual_crops_removed += 1,
            },
            Ok(Outcome::Retained(reason)) => {
                self.left_in_place.push(cleanup::LeftItem { path, reason })
            }
            Err(error) => {
                tracing::warn!(code = error.code(), "visual cleanup is pending");
                self.left_in_place.push(cleanup::LeftItem {
                    path,
                    reason: cleanup::Left::Unreadable,
                });
            }
        }
    }

    pub fn recording_count(&self, outcome: RecordingOutcome) -> usize {
        self.deleted
            .iter()
            .filter(|entry| entry.recording_outcome == outcome)
            .count()
    }

    fn kept_for_live(&mut self, bytes: u64) {
        self.kept_for_live_jobs += 1;
        self.kept_for_live_jobs_bytes += bytes;
    }

    fn preview_pending(&mut self, entry: PendingEntry) -> Result<()> {
        self.targets.push(confirmation::digest(&(
            "pending",
            &entry.target,
            &entry.items,
        ))?);
        self.pending.push(entry);
        Ok(())
    }

    /// A dry run's account of one meeting's plan.
    fn render_preview(&mut self, decision: Decision) -> Result<()> {
        let plan = match decision {
            Decision::Plan(plan) => *plan,
            Decision::Blocked(removal) => {
                let entry = removal.pending().expect("a blocked recording is pending");
                return self.preview_pending(entry);
            }
        };
        let meeting = &plan.meeting;
        let target =
            |kind, due| confirmation::digest(&(kind, &meeting.id, &meeting.recording, due));
        match plan.action {
            Action::None => {}
            Action::Delete {
                reason,
                outcome,
                bytes,
                removal,
                ..
            } => match removal.pending() {
                Some(entry) => self.preview_pending(entry)?,
                None => {
                    self.recording_files += removal.file_count();
                    self.targets.push(target("delete", None)?);
                    self.removals
                        .insert(removal.target().key(), removal.digest()?);
                    self.deleted.push(Deletion {
                        meeting_id: meeting.id.clone(),
                        title: meeting.title.clone(),
                        reason,
                        recording_outcome: outcome,
                        bytes,
                        files: 0,
                        left_in_place: removal.left_items(),
                    });
                }
            },
            Action::KeptForLiveJobs { bytes } => {
                self.targets.push(target("busy", None)?);
                self.kept_for_live(bytes);
            }
            Action::Leftovers(removal) => match removal.pending() {
                Some(entry) => self.preview_pending(entry)?,
                None if !removal.is_empty() => {
                    self.recording_files += removal.file_count();
                    self.targets.push(target("leftovers", None)?);
                    self.removals
                        .insert(removal.target().key(), removal.digest()?);
                    self.leftovers_removed += 1;
                }
                None => {}
            },
            Action::DueDate(due) => {
                self.targets.push(target("date", due)?);
                self.due_dates_updated += 1;
            }
        }
        Ok(())
    }

    /// What one meeting's locked commit did.
    fn render_commit(&mut self, committed: Committed) {
        match committed {
            Committed::Nothing => {}
            Committed::Deleted(deletion) => self.deleted.push(deletion),
            Committed::KeptForLiveJobs(bytes) => self.kept_for_live(bytes),
            Committed::Leftovers {
                files,
                left_in_place,
            } => {
                self.leftovers_removed += files;
                self.left_in_place.extend(left_in_place);
            }
            Committed::DueDate => self.due_dates_updated += 1,
            Committed::Pending(entry, files) => {
                self.leftovers_removed += files;
                self.pending.push(entry);
            }
        }
    }

    pub fn has_deletions(&self) -> bool {
        !self.dry_run
            && (self.leftovers_removed > 0
                || !self.visual_text_removed.is_empty()
                || self.journal_visual_text_removed > 0
                || self.visual_crops_removed > 0
                || self.enrollment_files_removed > 0
                || self.deleted.iter().any(|deletion| deletion.files > 0))
    }

    fn add_enrollments(&mut self, scan: EnrollmentReport) {
        self.enrollment_files_removed += scan.removed;
        self.unreadable_people += scan.unreadable_people;
        self.removals.extend(scan.removals);
        self.pending.extend(scan.pending);
        self.interruption = scan.interruption;
    }
}

/// Where a run finds the files a recording leaves outside the library.
#[derive(Clone, Copy, Debug, Default)]
pub struct Locations<'a> {
    /// The application cache directory (playback caches).
    pub cache_dir: Option<&'a Path>,
    /// The capture journals (`<data_dir>/journal`).
    pub journal_root: Option<&'a Path>,
}

/// What a retry decided under the current retention policy.
pub enum RetryOutcome {
    Deleted,
    DeletedWithItems(Vec<cleanup::LeftItem>),
    PrimaryAbsent {
        files: usize,
        left_in_place: Vec<cleanup::LeftItem>,
    },
    Kept,
    KeptByOverride,
    KeptWithItems(Vec<cleanup::LeftItem>),
    Gone,
    InUse,
    Pending(PendingEntry),
}

/// Restarts the failed final save of `meeting`'s capture (this profile's
/// only), so it settles on the deleted recording instead of still asking
/// for the audio to be restored.
fn restart_failed_final_save(tx: &mut WriteTx<'_>, meeting: &Meeting) -> Result<()> {
    let (Some(session), Some(queue)) = (
        lifecycle::recording_session(meeting),
        Queue::open_existing(tx.root())?,
    ) else {
        return Ok(());
    };
    let id = JobId::for_key(RECORD_FINAL_KIND, session);
    match queue.get(&id) {
        Ok(job)
            if job.state == JobState::Failed
                && tx.library().can_run_job(&job)
                && queue.recorded_meeting_id(&id)?.as_ref() == Some(&meeting.id) =>
        {
            queue
                .enqueue(tx, RECORD_FINAL_KIND, session, job.input)
                .map(drop)
        }
        Ok(_) | Err(Error::NotFound(_) | Error::Schema(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

fn dispatch_before_cleanup(tx: &mut WriteTx<'_>, meeting: &mut Meeting) {
    if let Err(error) = broscribe_core::queue::dispatch_confirmations(tx, meeting) {
        tracing::warn!(code = error.code(), "confirmation requests still pending");
    }
}

/// Re-plan a pending retention target inside its admitted transaction.
pub fn retry_pending(
    tx: &mut WriteTx<'_>,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    locations: Locations<'_>,
    entry: &PendingEntry,
) -> Result<RetryOutcome> {
    let lib = tx.library().clone();
    cleanup::fenced(lib.root(), || {
        let config = Config::load(data_dir)?;
        let now = schema::now();
        match &entry.target {
            Target::Recording(id) => {
                // Dispatch can create the queue. Open it afterwards so the
                // planner sees any jobs that just took over the audio hold.
                if let Some(Candidate::Meeting(_, mut meeting)) = Candidate::for_id(&lib, id)? {
                    dispatch_before_cleanup(tx, &mut meeting);
                }
                let queue = Queue::open_existing(lib.root())?;
                let planner = Planner::new(
                    &lib,
                    queue.as_ref(),
                    probe,
                    now,
                    locations,
                    PlanPurpose::for_retry(entry.delete_now),
                );
                let planned = cleanup::decide(|| {
                    let mut decision =
                        plan_target(&lib, &config, PolicySource::Latest(data_dir), &planner, id)?;
                    if !entry.untouched
                        && let Some(Decision::Plan(plan)) = &mut decision
                        && plan.status.verdict == Verdict::Keep(retention::KeepReason::Override)
                    {
                        // The earlier commit kept the primary recording. Retry
                        // any derived files while the primary is still protected.
                        let dir = lib.meeting_dir(id)?;
                        let (mut removal, _) = lifecycle::plan_recording_removal(
                            probe,
                            &planner.stores,
                            &plan.meeting,
                            (&lib, &dir),
                        );
                        removal.delete_now = entry.delete_now;
                        if audio_stays(owned_file(&dir, &plan.meeting).as_deref(), &removal) {
                            plan.action = Action::Delete {
                                reason: DeleteReason::Override,
                                outcome: RecordingOutcome::LeftInPlace,
                                legacy_audio: false,
                                bytes: 0,
                                removal,
                            };
                        }
                    }
                    Ok(decision)
                })?;
                match planned.get() {
                    None if listed_items_gone(entry, locations.cache_dir) => {
                        match lifecycle::remaining_meeting_recordings(&lib, id)? {
                            Some(remaining) if remaining.is_empty() => {
                                cleanup::clear_pending(tx, std::slice::from_ref(&entry.target))?;
                                return Ok(RetryOutcome::Gone);
                            }
                            Some(remaining) => {
                                let mut updated = entry.clone();
                                updated.items = remaining
                                    .into_iter()
                                    .map(|item| cleanup::PendingItem {
                                        path: item.path,
                                        reason: match item.reason {
                                            cleanup::Left::Unreadable => Doubt::Unreadable,
                                            cleanup::Left::Unlisted => Doubt::UnlistedRecording,
                                            _ => Doubt::NotRemoved,
                                        },
                                    })
                                    .collect();
                                updated.refresh_advice();
                                let saved = cleanup::put_pending(tx, &updated)?;
                                return Ok(RetryOutcome::Pending(saved));
                            }
                            None => return Ok(RetryOutcome::Pending(entry.clone())),
                        }
                    }
                    None => return Ok(RetryOutcome::Pending(entry.clone())),
                    Some(Decision::Plan(plan))
                        if entry.untouched
                            && plan.meeting.recording.as_ref().is_some_and(|r| {
                                r.retention_override == Some(schema::RetentionOverride::Keep)
                            }) =>
                    {
                        cleanup::clear_pending(tx, std::slice::from_ref(&entry.target))?;
                        return Ok(if entry.delete_now {
                            RetryOutcome::KeptByOverride
                        } else {
                            RetryOutcome::Kept
                        });
                    }
                    Some(Decision::Plan(plan))
                        if matches!(plan.action, Action::KeptForLiveJobs { .. }) =>
                    {
                        return Ok(RetryOutcome::InUse);
                    }
                    _ => {}
                }
                Ok(match commit_meeting(tx, planned, None)? {
                    Committed::Deleted(deletion)
                        if deletion.recording_outcome == RecordingOutcome::LeftInPlace =>
                    {
                        if deletion.left_in_place.is_empty() {
                            RetryOutcome::Kept
                        } else {
                            RetryOutcome::KeptWithItems(deletion.left_in_place)
                        }
                    }
                    Committed::Deleted(deletion)
                        if deletion.recording_outcome == RecordingOutcome::AlreadyAbsent =>
                    {
                        RetryOutcome::PrimaryAbsent {
                            files: deletion.files,
                            left_in_place: deletion.left_in_place,
                        }
                    }
                    Committed::Deleted(deletion) if !deletion.left_in_place.is_empty() => {
                        RetryOutcome::DeletedWithItems(deletion.left_in_place)
                    }
                    Committed::Leftovers { left_in_place, .. } if !left_in_place.is_empty() => {
                        RetryOutcome::DeletedWithItems(left_in_place)
                    }
                    Committed::Deleted(_) | Committed::Leftovers { files: 1.., .. } => {
                        RetryOutcome::Deleted
                    }
                    Committed::Leftovers { files: 0, .. } => RetryOutcome::Gone,
                    Committed::Pending(entry, _) => RetryOutcome::Pending(entry),
                    _ => RetryOutcome::Kept,
                })
            }
            Target::Readings(id) => {
                let planned = cleanup::decide(|| Ok(plan_readings(&lib, &config, now, id)))?;
                let scan = commit_readings(tx, planned, None)?;
                Ok(match scan.removed {
                    Removed::Deleted { files: 1.. } => RetryOutcome::Deleted,
                    Removed::Deleted { .. } if !scan.has_readings => RetryOutcome::Gone,
                    Removed::Deleted { .. } => RetryOutcome::Kept,
                    Removed::Pending { entry, .. } => RetryOutcome::Pending(entry),
                })
            }
            Target::PlaybackCache => {
                let readable = locations.cache_dir.is_some_and(playback_cache_readable);
                if readable {
                    cleanup::clear_pending(tx, &[Target::PlaybackCache])?;
                    Ok(RetryOutcome::Gone)
                } else {
                    Ok(RetryOutcome::Pending(entry.clone()))
                }
            }
            _ => Err(Error::Internal("not a retention target".into())),
        }
    })
}

fn listed_items_gone(entry: &PendingEntry, cache_dir: Option<&Path>) -> bool {
    entry.items.iter().all(|item| {
        item.reason != Doubt::RestoreMeeting
            && (item.reason == Doubt::UnlistedRecording
                || lifecycle::foreign_playback_cache(&item.path, cache_dir)
                || !cleanup::present_or_unknown(&item.path))
    })
}

fn playback_cache_readable(cache_dir: &Path) -> bool {
    cleanup::entries(&cache_dir.join(retention::PLAYBACK_CACHE_DIR)).is_ok()
}

/// The retention verdict of every meeting (or of `meetings`) at `now`
/// (`None`: now) under `config`, with its reasons, rendered from the same
/// per-meeting plan a dry run and the deletion carry out, with the same
/// cache and journal locations ([`Planner::plan_meeting`]): a meeting whose
/// removal would be pending is `cannot_inspect` with its reasons and the
/// one instruction, never a definite verdict. Reads only.
pub fn explain(
    lib: &Library,
    config: &Config,
    probe: &dyn ProcessProbe,
    meetings: Option<&[MeetingId]>,
    now: Option<DateTime<FixedOffset>>,
    at: Locations<'_>,
) -> Result<RetentionExplanation> {
    let now = now.unwrap_or_else(schema::now);
    let mut out = RetentionExplanation::default();
    let candidates = candidates(lib, meetings, PolicySource::Snapshot, &mut out.unreadable)?;
    let queue = Queue::open_existing(lib.root())?;
    if let Some(queue) = &queue {
        out.unreadable_jobs = queue.snapshot()?.invalid.len();
    }
    let planner = Planner::new(
        lib,
        queue.as_ref(),
        probe,
        now,
        at,
        PlanPurpose::StorageRule,
    );
    for (candidate, _) in candidates {
        out.meetings.push(match candidate {
            Candidate::Meeting(dir, meeting) => planner
                .plan_meeting(config, dir, *meeting, true)
                .explained(),
            Candidate::Blocked(removal) => blocked_explanation(&removal),
        });
    }
    Ok(out)
}

/// Preview an explicit Delete recording request.
pub fn explain_delete_now(
    lib: &Library,
    config: &Config,
    probe: &dyn ProcessProbe,
    meeting: Meeting,
    at: Locations<'_>,
) -> Result<(MeetingRetention, Option<RemovalPreview>)> {
    let candidate = Candidate::for_id(lib, &meeting.id)?
        .ok_or_else(|| Error::NotFound(format!("meeting {}", meeting.id)))?;
    let dir = match candidate {
        Candidate::Meeting(dir, _) => dir,
        Candidate::Blocked(removal) => return Ok((blocked_explanation(&removal), None)),
    };
    let queue = Queue::open_existing(lib.root())?;
    let planner = Planner::new(
        lib,
        queue.as_ref(),
        probe,
        schema::now(),
        at,
        PlanPurpose::DeletePreview,
    );
    let audio = owned_file(&dir, &meeting);
    let plan = planner.plan_meeting(config, dir, meeting, true);
    let preview = plan
        .removal()
        .map(|removal| -> Result<_> {
            Ok(RemovalPreview {
                digest: removal.digest()?,
                recording_outcome: plan.recording_outcome(),
                audio_stays: audio_stays(audio.as_deref(), removal),
                legacy_recording_kept: legacy_primary(audio.as_deref(), removal)
                    .map(Path::to_owned),
                paths_to_remove: removal.proven().map(Path::to_path_buf).collect(),
                left_in_place: removal.left_items(),
            })
        })
        .transpose()?;
    Ok((plan.explained(), preview))
}

pub struct RemovalPreview {
    pub digest: String,
    pub recording_outcome: RecordingOutcome,
    pub audio_stays: bool,
    pub legacy_recording_kept: Option<PathBuf>,
    pub paths_to_remove: Vec<PathBuf>,
    pub left_in_place: Vec<cleanup::LeftItem>,
}

fn audio_stays(audio: Option<&Path>, removal: &Removal) -> bool {
    audio.is_some_and(|audio| removal.left().iter().any(|(path, _)| path == audio))
}

fn legacy_primary<'a>(audio: Option<&'a Path>, removal: &Removal) -> Option<&'a Path> {
    audio.filter(|audio| {
        removal
            .left()
            .iter()
            .any(|(path, reason)| path.as_path() == *audio && *reason == cleanup::Left::LegacyAudio)
    })
}

/// The trigger after identity completion and naming operations: applies
/// retention to `meetings` only.
pub fn apply_to(
    lib: &Library,
    config: &Config,
    probe: &dyn ProcessProbe,
    cache_dir: Option<&Path>,
    meetings: &[MeetingId],
) -> Result<RetentionReport> {
    apply(
        lib,
        config,
        probe,
        &RetentionOptions {
            dry_run: false,
            meetings: Some(meetings.to_vec()),
            cache_dir: cache_dir.map(Path::to_path_buf),
            ..RetentionOptions::default()
        },
    )
}

/// A meeting folder a run decides.
enum Candidate {
    Meeting(PathBuf, Box<Meeting>),
    Blocked(Box<Removal>),
}

impl Candidate {
    fn for_id(lib: &Library, id: &MeetingId) -> Result<Option<Self>> {
        Ok(Self::from_folders(
            id.clone(),
            lifecycle::meeting_record_folders(lib, id)?,
        ))
    }

    fn from_folders(id: MeetingId, mut folders: Vec<(PathBuf, Result<Meeting>)>) -> Option<Self> {
        if folders.len() == 1 && folders[0].1.is_ok() {
            let (dir, meeting) = folders.pop().expect("one folder");
            return Some(Self::Meeting(
                dir,
                Box::new(meeting.expect("readable meeting")),
            ));
        }
        let dir = &folders.first()?.0;
        let mut removal = Removal::new(Target::Recording(id), None, dir);
        let doubt = if folders.len() > 1 {
            Doubt::DuplicateMeeting
        } else {
            Doubt::RestoreMeeting
        };
        for (dir, _) in folders {
            removal.doubt(dir, doubt);
        }
        Some(Self::Blocked(Box::new(removal)))
    }

    fn target(&self) -> Target {
        match self {
            Self::Meeting(_, meeting) => Target::Recording(meeting.id.clone()),
            Self::Blocked(removal) => removal.target().clone(),
        }
    }
}

/// The meetings to decide with their folders, read without the lock. A
/// folder whose `meeting.json` cannot be read is a candidate too when its
/// name gives its meeting ID (its removal is pending: R20A-3); the others
/// are counted in `unreadable`. Only a failure to list the library itself
/// stops the run. Each comes with whether `source` accepts the transcript
/// read here, never with the transcript: only one is in memory at a time.
fn candidates(
    lib: &Library,
    only: Option<&[MeetingId]>,
    source: PolicySource<'_>,
    unreadable: &mut usize,
) -> Result<Vec<(Candidate, Result<bool>)>> {
    let published = matches!(
        source,
        PolicySource::Published(..)
            | PolicySource::Confirmed {
                publications: Some(_),
                ..
            }
    );
    let mut skipped = Vec::new();
    let dirs = lib.scan_meeting_folders(&mut skipped)?;
    *unreadable += skipped.len();
    let scope = only.map(|ids| ids.iter().collect::<BTreeSet<_>>());
    let mut positions = BTreeMap::new();
    let mut groups = Vec::<(_, Vec<_>, _)>::with_capacity(dirs.len());
    for dir in dirs {
        let id = lifecycle::meeting_id_of_folder(&dir);
        if let Some(scope) = &scope
            && !id.as_ref().is_some_and(|id| scope.contains(id))
        {
            continue;
        }
        let mut accepted = Ok(true);
        let loaded = if published {
            lib.load_meeting_candidate(&dir).map(|found| {
                found.map(|mut meeting| {
                    accepted = source.accepts(&meeting);
                    meeting.strip_segments();
                    meeting
                })
            })
        } else {
            lib.load_meeting_candidate_without_segments(&dir)
        };
        let (id, meeting) = match loaded {
            Ok(Some(m)) if scope.is_none() || id.as_ref() == Some(&m.id) => (m.id.clone(), Ok(m)),
            Ok(_) => continue,
            Err(error) => match id {
                Some(id) => (id, Err(error)),
                None => {
                    *unreadable += 1;
                    continue;
                }
            },
        };
        let index = *positions.entry(id.clone()).or_insert_with(|| {
            groups.push((id, Vec::new(), Ok(true)));
            groups.len() - 1
        });
        groups[index].1.push((dir, meeting));
        // Asked only of a meeting with one folder: more are blocked.
        groups[index].2 = accepted;
    }
    Ok(groups
        .into_iter()
        .filter_map(|(id, folders, accepted)| {
            Some((Candidate::from_folders(id, folders)?, accepted))
        })
        .collect())
}

/// A job that may still read the recording: the one rule Keep's disclosure
/// and retention use ([`broscribe_core::ops::recording_job_in_use`]).
fn is_live(job: &Job, queue: &Queue, probe: &dyn ProcessProbe, now: DateTime<FixedOffset>) -> bool {
    broscribe_core::ops::recording_job_in_use(queue, job, probe, now)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlanPurpose {
    StorageRule,
    DeletePreview,
    DeleteRequest,
    DeleteRetry,
}

impl PlanPurpose {
    fn for_run(delete_now: bool) -> Self {
        if delete_now {
            Self::DeleteRequest
        } else {
            Self::StorageRule
        }
    }

    fn for_retry(delete_now: bool) -> Self {
        if delete_now {
            Self::DeleteRetry
        } else {
            Self::StorageRule
        }
    }

    fn is_delete_request(self) -> bool {
        matches!(self, Self::DeleteRequest | Self::DeleteRetry)
    }
}

/// What a run plans with: the queue, the time, the cache folder and the
/// ledgers of the library and this profile.
struct Planner<'a> {
    lib: &'a Library,
    queue: Option<&'a Queue>,
    probe: &'a dyn ProcessProbe,
    now: DateTime<FixedOffset>,
    stores: ledger::Stores,
    purpose: PlanPurpose,
    preflight: std::cell::OnceCell<broscribe_core::library::MeetingUpdatePreflight>,
}

impl<'a> Planner<'a> {
    fn new(
        lib: &'a Library,
        queue: Option<&'a Queue>,
        probe: &'a dyn ProcessProbe,
        now: DateTime<FixedOffset>,
        at: Locations<'a>,
        purpose: PlanPurpose,
    ) -> Self {
        Self {
            lib,
            queue,
            probe,
            now,
            stores: lifecycle::stores(lib, at.cache_dir, at.journal_root),
            purpose,
            preflight: std::cell::OnceCell::new(),
        }
    }

    fn preflight(&self) -> &broscribe_core::library::MeetingUpdatePreflight {
        self.preflight
            .get_or_init(|| self.lib.prepare_meeting_update_preflight())
    }
}

/// One meeting's retention plan: the single source of truth `explain`, a
/// dry run (and the `delete-now` preview) render, and the one the locked
/// commit carries out — decided again under the library lock and the
/// cleanup fence with the same function ([`Planner::plan_meeting`]).
#[derive(Debug)]
struct MeetingPlan {
    meeting: Meeting,
    /// The verdict with what decided it, live jobs included.
    status: RetentionStatus,
    /// The jobs that may still read the recording.
    live_jobs: Vec<JobId>,
    action: Action,
}

impl MeetingPlan {
    fn removal(&self) -> Option<&Removal> {
        match &self.action {
            Action::Delete { removal, .. } | Action::Leftovers(removal) => Some(removal),
            _ => None,
        }
    }

    fn recording_outcome(&self) -> RecordingOutcome {
        match &self.action {
            Action::Delete { outcome, .. } => *outcome,
            _ => RecordingOutcome::AlreadyAbsent,
        }
    }

    /// What `explain` says of it.
    fn explained(self) -> MeetingRetention {
        let pending = self.removal().and_then(Removal::pending);
        let verdict = match pending {
            Some(entry) => Explained::CannotInspect(Box::new(CannotInspect::of(entry))),
            None => Explained::Decided(self.status.clone()),
        };
        let held = matches!(
            self.status.verdict,
            Verdict::Keep(retention::KeepReason::LiveJobs | retention::KeepReason::NotProcessed)
        );
        MeetingRetention {
            meeting_id: self.meeting.id,
            verdict,
            live_jobs: if held { self.live_jobs } else { Vec::new() },
        }
    }
}

/// What a meeting's plan does.
#[derive(Debug)]
enum Action {
    None,
    /// Attempt to remove the recording and its derived files.
    Delete {
        reason: DeleteReason,
        outcome: RecordingOutcome,
        /// The main recording stayed because it was created by an older version,
        /// so retention does not need to write a `Keep` override for it.
        legacy_audio: bool,
        /// The file's size now (its recorded size under a dry run).
        bytes: u64,
        removal: Removal,
    },
    /// Due, and kept while jobs may read it (its recorded size).
    KeptForLiveJobs {
        bytes: u64,
    },
    /// What an earlier deletion left goes.
    Leftovers(Removal),
    /// `recording.delete_after` becomes this.
    DueDate(Option<DateTime<FixedOffset>>),
}

impl Action {
    fn removes_files(&self) -> bool {
        matches!(self, Self::Delete { removal, .. } | Self::Leftovers(removal)
            if removal.file_count() > 0)
    }
}

/// What a run decides of one meeting folder.
// Built once per meeting and consumed at once; Windows paths make it
// larger than the lint's limit there.
#[allow(clippy::large_enum_variant)]
enum Decision {
    Plan(Box<MeetingPlan>),
    Blocked(Removal),
}

impl Planner<'_> {
    /// Plans `meeting` (in folder `dir`) under `config`: its verdict with
    /// every job that may read the recording (from the shared inventory
    /// wherever the plan may remove something, or the run names the
    /// meeting), and what goes or changes. A failure to look is a doubt of
    /// the removal, never an error: the meeting stays and is pending.
    fn plan_meeting(
        &self,
        config: &Config,
        dir: PathBuf,
        mut meeting: Meeting,
        dry_run: bool,
    ) -> MeetingPlan {
        let now = self.now;
        if self.purpose == PlanPurpose::StorageRule
            && let Some(status) = retention::legacy_storage_status(self.lib, &dir, &meeting)
        {
            return MeetingPlan {
                meeting,
                status,
                live_jobs: Vec::new(),
                action: Action::None,
            };
        }
        if self.purpose != PlanPurpose::StorageRule
            && let Some(recording) = &mut meeting.recording
            && !(self.purpose == PlanPurpose::DeleteRetry
                && recording.retention_override == Some(schema::RetentionOverride::Keep))
        {
            recording.retention_override = Some(schema::RetentionOverride::DeleteNow);
        }
        let leftovers = meeting
            .recording
            .as_ref()
            .is_some_and(|r| r.state == RecordingState::Deleted)
            && owned_file(&dir, &meeting).is_some();
        let due = retention::eligible(&meeting, config, now, false).is_delete();
        // The jobs the meeting's ledger lists; one that cannot be read is
        // the removal's doubt (its plan reads the same ledger).
        let live_jobs: Vec<JobId> = match self.queue {
            Some(queue) => broscribe_core::ops::listed_jobs(self.lib, queue, &meeting)
                // inspected: a ledger that cannot be read is the removal's doubt
                .ok()
                .into_iter()
                .flat_map(Vec::into_iter)
                .filter(|j| match self.purpose {
                    PlanPurpose::StorageRule => {
                        // A released lease during retry backoff still needs the audio.
                        is_live(j, queue, self.probe, now)
                            || (j.kind == broscribe_core::queue::CONFIRM_KIND
                                && j.state == JobState::Failed
                                && j.claimable_state())
                    }
                    PlanPurpose::DeletePreview
                    | PlanPurpose::DeleteRequest
                    | PlanPurpose::DeleteRetry => {
                        is_live(j, queue, self.probe, now)
                            && !(j.kind == broscribe_core::queue::RECORD_FINAL_KIND
                                && j.state == broscribe_core::queue::JobState::Failed
                                && !j.claimable_state()
                                && !queue.holder(j, self.probe, now).running())
                    }
                })
                .map(|j| j.id)
                .collect(),
            None => Vec::new(),
        };
        let held = !live_jobs.is_empty()
            || broscribe_core::ops::confirmations_hold_recording(
                self.lib,
                &meeting,
                self.purpose != PlanPurpose::StorageRule,
            );
        let mut status = retention::explain(&meeting, config, now, held);
        let missing_retry = self.purpose == PlanPurpose::DeleteRetry
            && meeting.processing.status == schema::ProcessingStatus::Done
            && meeting.recording.as_ref().is_some_and(|rec| {
                rec.state == RecordingState::Missing
                    && rec.handling != schema::Handling::Reference
                    && rec.retention_override != Some(schema::RetentionOverride::Keep)
            });
        if self.purpose != PlanPurpose::StorageRule
            && status.verdict == Verdict::Keep(retention::KeepReason::NotAvailable)
            && (missing_retry
                || lifecycle::failed_missing_recording(self.lib, self.queue, &dir, &meeting))
        {
            status.verdict = if !held {
                Verdict::Delete(DeleteReason::Override)
            } else {
                Verdict::Keep(retention::KeepReason::LiveJobs)
            };
        }
        let recorded_bytes = meeting.recording.as_ref().map_or(0, |r| r.bytes);
        let removal = || {
            lifecycle::plan_recording_removal_with_preflight(
                self.probe,
                &self.stores,
                &meeting,
                (self.lib, &dir),
                dry_run.then(|| self.preflight()),
            )
            .0
        };
        let action = if let Verdict::Delete(reason) = status.verdict {
            let mut removal = removal();
            removal.delete_now = self.purpose.is_delete_request();
            let audio = owned_file(&dir, &meeting);
            let legacy_audio = legacy_primary(audio.as_deref(), &removal).is_some();
            let (outcome, bytes) = match audio.as_deref() {
                Some(path) if audio_stays(Some(path), &removal) => {
                    (RecordingOutcome::LeftInPlace, 0)
                }
                Some(path) if removal.proven().any(|file| file == path) => {
                    let bytes = if dry_run {
                        recorded_bytes
                    } else {
                        fs::symlink_metadata(path).map_or(0, |m| m.len())
                    };
                    (RecordingOutcome::Removed, bytes)
                }
                _ => (RecordingOutcome::AlreadyAbsent, 0),
            };
            Action::Delete {
                reason,
                outcome,
                legacy_audio,
                bytes,
                removal,
            }
        } else if held {
            if due || self.purpose.is_delete_request() {
                Action::KeptForLiveJobs {
                    bytes: recorded_bytes,
                }
            } else {
                Action::None
            }
        } else if leftovers {
            Action::Leftovers(removal())
        } else {
            let due = retention::delete_after(&meeting, config);
            if meeting
                .recording
                .as_ref()
                .is_some_and(|r| r.delete_after != due)
            {
                Action::DueDate(due)
            } else {
                Action::None
            }
        };
        MeetingPlan {
            meeting,
            status,
            live_jobs,
            action,
        }
    }
}

/// What one meeting's locked commit did.
enum Committed {
    Nothing,
    Deleted(Deletion),
    KeptForLiveJobs(u64),
    Leftovers {
        files: usize,
        left_in_place: Vec<cleanup::LeftItem>,
    },
    DueDate,
    /// The removal is pending; `usize` files went before a failure.
    Pending(PendingEntry, usize),
}

#[derive(Default)]
struct CommitProgress {
    attempted: bool,
    stop: Option<Error>,
}

/// Plans the recording target again under the library lock and the cleanup
/// fence — with the policy read again from `data_dir` there, when the
/// source says — and commits what that plan decided: one removal
/// ([`cleanup::remove`]) or the record change alone. No job can be claimed
/// until the commit ends.
fn commit_locked(
    writer: &mut Writer<'_, '_>,
    config: &Config,
    source: PolicySource<'_>,
    planner: &Planner<'_>,
    target: &Target,
    expected: Option<&str>,
    progress: &mut CommitProgress,
) -> Result<Committed> {
    writer.write(|tx| {
        #[cfg(test)]
        if let Some(hook) = IN_MEETING_COMMIT.take() {
            hook();
        }
        let root = tx.root().to_owned();
        cleanup::fenced(&root, || {
            let mut fresh = None;
            let config = policy_now(config, source, &mut fresh)?;
            let lib = tx.library().clone();
            let Target::Recording(id) = target else {
                return Err(Error::Internal("not a recording".into()));
            };
            if let Some(entry) = cleanup::pending_entry(lib.root(), target)? {
                if planner.purpose == PlanPurpose::StorageRule
                    && !auto_resumes_after_record_repair(&entry)
                {
                    source.check_removal(&entry.target, None)?;
                    return Ok(Committed::Pending(entry, 0));
                }
                entry.check_profile(&lib)?;
            }
            let planned = cleanup::decide(|| plan_target(&lib, config, source, planner, id))?;
            let removal = match planned.get() {
                Some(Decision::Plan(plan)) => plan.removal(),
                _ => None,
            };
            source.check_removal(target, removal)?;
            if let Some(expected) = expected {
                let effect = removal.map(Removal::digest).transpose()?;
                if effect.as_deref() != Some(expected) {
                    return Err(confirmation::changed());
                }
            }
            progress.attempted = true;
            commit_meeting(tx, planned, Some(&mut progress.stop))
        })
    })
}

fn plan_target(
    lib: &Library,
    config: &Config,
    source: PolicySource<'_>,
    planner: &Planner<'_>,
    id: &MeetingId,
) -> Result<Option<Decision>> {
    Ok(match Candidate::for_id(lib, id)? {
        Some(Candidate::Meeting(dir, meeting)) if source.accepts(&meeting)? => Some(
            Decision::Plan(Box::new(planner.plan_meeting(config, dir, *meeting, false))),
        ),
        Some(Candidate::Blocked(mut removal)) => {
            removal.delete_now = planner.purpose.is_delete_request();
            Some(Decision::Blocked(*removal))
        }
        _ => None,
    })
}

/// The commit of one meeting's decided plan: for a deletion the record
/// (`deleted`) and index, then the removal; for leftovers the removal;
/// for a due date the record. A meeting decided without removing anything
/// has its pending entry taken off.
fn commit_meeting(
    tx: &mut WriteTx<'_>,
    planned: cleanup::Planned<Option<Decision>>,
    stop: Option<&mut Option<Error>>,
) -> Result<Committed> {
    let Some(planned) = planned.transpose() else {
        return Ok(Committed::Nothing);
    };
    let (plan, removal) = planned.unzip(|decision| match decision {
        Decision::Blocked(removal) => (None, Some(removal)),
        Decision::Plan(plan) => {
            let plan = *plan;
            match plan.action {
                Action::Delete {
                    reason,
                    outcome,
                    legacy_audio,
                    bytes,
                    removal,
                } => (
                    Some((
                        plan.meeting,
                        Settle::Delete(reason, outcome, legacy_audio, bytes),
                    )),
                    Some(removal),
                ),
                Action::Leftovers(removal) => {
                    (Some((plan.meeting, Settle::Leftovers)), Some(removal))
                }
                Action::None => (Some((plan.meeting, Settle::Decided(None))), None),
                Action::KeptForLiveJobs { bytes } => (
                    Some((
                        plan.meeting,
                        Settle::Decided(Some(Committed::KeptForLiveJobs(bytes))),
                    )),
                    None,
                ),
                Action::DueDate(due) => (Some((plan.meeting, Settle::DueDate(due))), None),
            }
        }
    });
    let plan = plan.into_plan();
    let Some(removal) = removal.transpose() else {
        let Some((mut meeting, settle)) = plan else {
            return Ok(Committed::Nothing);
        };
        cleanup::clear_pending(tx, &[Target::Recording(meeting.id.clone())])?;
        return Ok(match settle {
            Settle::DueDate(due) => {
                if let Some(rec) = meeting.recording.as_mut() {
                    rec.delete_after = due;
                    meeting.updated_at = schema::now();
                    save_retention_record(tx, &meeting, None)?;
                }
                Committed::DueDate
            }
            Settle::Decided(committed) => committed.unwrap_or(Committed::Nothing),
            Settle::Delete(..) | Settle::Leftovers => Committed::Nothing,
        });
    };
    let mut kept_templates = Vec::new();
    let save_and_index = |tx: &mut WriteTx<'_>,
                          meeting: &Meeting,
                          kept: &mut Vec<cleanup::LeftItem>|
     -> Result<()> {
        save_retention_record(tx, meeting, Some(kept))?;
        Index::open(tx.root())?.upsert_meeting(tx, meeting)
    };
    let recorded_deleted = std::cell::Cell::new(false);
    let record_deleted = |tx: &mut WriteTx<'_>,
                          id: &MeetingId,
                          reason,
                          stays,
                          kept: &mut Vec<cleanup::LeftItem>|
     -> Result<()> {
        let mut meeting = tx.library().load_meeting(id)?;
        if let Some(rec) = meeting.recording.as_mut() {
            if stays {
                rec.retention_override = Some(schema::RetentionOverride::Keep);
            } else {
                rec.state = RecordingState::Deleted;
            }
            if !stays && reason == DeleteReason::Override {
                rec.retention_override = Some(schema::RetentionOverride::DeleteNow);
            }
            rec.delete_after = None;
        }
        if !stays {
            // The deletion and cancellation of foreign, undispatched work
            // are one record write. A preview or failed preflight cancels nothing.
            meeting.pending_confirmations.clear();
        }
        meeting.updated_at = schema::now();
        save_and_index(tx, &meeting, kept)?;
        recorded_deleted.set(!stays);
        Ok(())
    };
    let mut left_in_place = removal.get().left_items();
    let removed = match &plan {
        Some((_, Settle::Delete(_, RecordingOutcome::LeftInPlace, true, _))) => {
            cleanup::remove_reporting_progress(tx, removal, |_| Ok(()), stop)
        }
        Some((meeting, Settle::Delete(reason, outcome, _, _))) => {
            let id = meeting.id.clone();
            let stays = *outcome == RecordingOutcome::LeftInPlace;
            cleanup::remove_reporting_progress(
                tx,
                removal,
                |tx| record_deleted(tx, &id, *reason, stays, &mut kept_templates),
                stop,
            )
        }
        Some((meeting, Settle::Leftovers)) => {
            // Always commit the record and index before removing leftovers.
            cleanup::remove_reporting_progress(
                tx,
                removal,
                |tx| save_and_index(tx, meeting, &mut kept_templates),
                stop,
            )
        }
        _ => cleanup::remove_reporting_progress(tx, removal, |_| Ok(()), stop),
    };
    // A convenience after the record commit: its failure never changes the
    // deletion's outcome.
    if recorded_deleted.get()
        && let Some((meeting, _)) = &plan
        && let Err(error) = restart_failed_final_save(tx, meeting)
    {
        tracing::warn!(
            code = error.code(),
            "could not restart the failed save of a deleted recording"
        );
    }
    let removed = removed?;
    left_in_place.extend(kept_templates);
    Ok(match (removed, plan) {
        (Removed::Pending { entry, files }, _) => Committed::Pending(entry, files),
        (
            Removed::Deleted { files },
            Some((meeting, Settle::Delete(reason, outcome, _, bytes))),
        ) => {
            let (outcome, bytes) = if outcome == RecordingOutcome::Removed && files == 0 {
                (RecordingOutcome::AlreadyAbsent, 0)
            } else {
                (outcome, bytes)
            };
            Committed::Deleted(Deletion {
                meeting_id: meeting.id,
                title: meeting.title,
                reason,
                recording_outcome: outcome,
                bytes,
                files,
                left_in_place,
            })
        }
        (Removed::Deleted { files }, _) => Committed::Leftovers {
            files,
            left_in_place,
        },
    })
}

fn save_retention_record(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    kept: Option<&mut Vec<cleanup::LeftItem>>,
) -> Result<()> {
    tx.save_meeting_keeping_templates(meeting, kept)
}

/// What a decided plan's commit records besides its removal.
// Built once per meeting and consumed at once; Windows paths make it
// larger than the lint's limit there.
#[allow(clippy::large_enum_variant)]
enum Settle {
    Delete(DeleteReason, RecordingOutcome, bool, u64),
    Leftovers,
    DueDate(Option<DateTime<FixedOffset>>),
    Decided(Option<Committed>),
}

/// The policy to act on under the lock: read again from `data_dir` (into
/// `fresh`) when given, else `config`.
fn policy_now<'c>(
    config: &'c Config,
    source: PolicySource<'_>,
    fresh: &'c mut Option<Config>,
) -> Result<&'c Config> {
    match source {
        PolicySource::Snapshot => Ok(config),
        PolicySource::Latest(dir)
        | PolicySource::Scheduled(dir)
        | PolicySource::Published(dir, _) => Ok(fresh.insert(Config::load(dir)?)),
        PolicySource::Expected(dir) | PolicySource::Confirmed { data_dir: dir, .. } => {
            let updated = Config::load(dir)?;
            if updated.retention != config.retention {
                return Err(policy_changed());
            }
            Ok(fresh.insert(updated))
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Runs once inside a meeting commit, with the library lock held.
    static IN_MEETING_COMMIT: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };

    /// Runs once after a successful meeting commit in a retention pass.
    pub(crate) static AFTER_MEETING_COMMIT: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };

    /// Test hook run between the unlocked enrollment scan and the locked
    /// deletion, to change the policy there.
    static BEFORE_ENROLLMENT_LOCK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// What the kept enrollment readings' removals did (or would do).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct EnrollmentReport {
    interruption: Option<Interruption>,
    removals: BTreeMap<String, String>,
    /// Due readings removed (due, under a dry run).
    removed: usize,
    /// People pending because their profile could not be read.
    unreadable_people: usize,
    pending: Vec<PendingEntry>,
}

/// Apply enrollment retention to the person whose reading was just saved.
pub fn apply_to_enrollment(lib: &Library, data_dir: &Path, person: &PersonId) -> Result<()> {
    let config = Config::load(data_dir)?;
    remove_enrollments(
        lib,
        &mut Writer::Library(lib),
        &config,
        PolicySource::Latest(data_dir),
        schema::now(),
        false,
        Some(person),
    )?;
    Ok(())
}

/// Enrollment is owned audio, independent of meeting retention overrides:
/// one removal per person ([`Target::Readings`]), its due readings planned
/// again under the lock with the policy read from `data_dir`, when given.
/// A person whose profile cannot be read, while their folder holds a
/// reading, is pending on that profile.
fn remove_enrollments(
    lib: &Library,
    writer: &mut Writer<'_, '_>,
    config: &Config,
    source: PolicySource<'_>,
    now: DateTime<FixedOffset>,
    dry_run: bool,
    person: Option<&PersonId>,
) -> Result<EnrollmentReport> {
    let mut report = EnrollmentReport::default();
    let pending: BTreeMap<_, _> = cleanup::pending_entries(lib.root())?
        .into_iter()
        .filter_map(|entry| match &entry.target {
            Target::Readings(id) => Some((id.clone(), entry)),
            _ => None,
        })
        .collect();
    if matches!(config.retention, Retention::KeepForever) && pending.is_empty() {
        return Ok(report);
    }
    let people = match person {
        Some(person) => vec![person.clone()],
        None => person_folders(lib)?,
    };
    // A folder lost since admission would otherwise skip its locked plan check.
    if let PolicySource::Confirmed { removals, .. } = source {
        for key in removals.keys() {
            if let Target::Readings(id) = Target::parse(key)?
                && people.binary_search(&id).is_err()
            {
                source.check_removal(&Target::Readings(id), None)?;
            }
        }
    }
    #[cfg(test)]
    if !dry_run && let Some(hook) = BEFORE_ENROLLMENT_LOCK.take() {
        hook();
    }
    let scheduled = matches!(source, PolicySource::Scheduled(_));
    let untouched = |current: Option<&Target>, people: std::vec::IntoIter<PersonId>| {
        current
            .into_iter()
            .map(Target::key)
            .chain(
                people
                    .filter(|id| {
                        !scheduled
                            || (!pending.contains_key(id)
                                && plan_readings(lib, config, now, id).removes_files())
                    })
                    .map(|id| Target::Readings(id).key()),
            )
            .collect()
    };
    let mut people = people.into_iter();
    while let Some(id) = people.next() {
        let scan = plan_readings(lib, config, now, &id);
        let confirmed = source.expects(scan.removal.target());
        if !confirmed && let Some(entry) = pending.get(&id) {
            report.unreadable_people += usize::from(scan.unreadable_profile);
            report.pending.push(entry.clone());
            continue;
        }
        if dry_run {
            report.add(scan, true)?;
            continue;
        }
        if scan.removal.is_empty() && !confirmed {
            continue;
        }
        let was_planned = scan.removes_files();
        let mut stop = None;
        let mut attempted = false;
        let result = writer.write(|tx| {
            let lib = tx.library().clone();
            cleanup::fenced(lib.root(), || {
                if let Some(entry) =
                    cleanup::pending_entry(lib.root(), &Target::Readings(id.clone()))?
                {
                    source.check_removal(&entry.target, None)?;
                    return Ok(ReadingsScan {
                        removed: Removed::Pending { entry, files: 0 },
                        ..scan
                    });
                }
                let planned = cleanup::decide(|| {
                    let mut fresh = None;
                    let config = policy_now(config, source, &mut fresh)?;
                    Ok(plan_readings(&lib, config, now, &id))
                })?;
                let removal = &planned.get().removal;
                source.check_removal(removal.target(), (!removal.is_empty()).then_some(removal))?;
                attempted = true;
                commit_readings(tx, planned, Some(&mut stop))
            })
        });
        let result = result.and_then(|scan| {
            report.add(scan, false)?;
            stop.map_or(Ok(()), Err)
        });
        match result {
            Ok(()) => {}
            Err(error) => {
                let target = Target::Readings(id);
                let preserve = report.removed > 0;
                let Some(stop) = source
                    .interruption(&error, Some(&target), preserve, || {
                        let current = (!scheduled || was_planned)
                            && (!attempted || no_removal_attempt(&error));
                        untouched(current.then_some(&target), people)
                    })
                    .filter(|stop| {
                        person.is_none()
                            || !matches!(
                                stop.reason,
                                StopReason::PendingWriteFailed | StopReason::ProgressWriteFailed
                            )
                    })
                else {
                    return Err(error);
                };
                report.interruption = Some(stop);
                break;
            }
        }
    }
    Ok(report)
}

fn commit_readings(
    tx: &mut WriteTx<'_>,
    planned: cleanup::Planned<ReadingsScan>,
    stop: Option<&mut Option<Error>>,
) -> Result<ReadingsScan> {
    let (scan, removal) = planned.unzip(|scan| {
        let removal = scan.removal.clone();
        (scan, removal)
    });
    let mut scan = scan.into_plan();
    scan.removed = cleanup::remove_reporting_progress(tx, removal, |_| Ok(()), stop)?;
    Ok(scan)
}

/// One person's kept readings a removal takes now.
struct ReadingsScan {
    removal: Removal,
    has_readings: bool,
    /// The profile could not be read.
    unreadable_profile: bool,
    removed: Removed,
}

impl ReadingsScan {
    fn removes_files(&self) -> bool {
        self.removal.is_proven() && self.removal.file_count() > 0
    }
}

impl EnrollmentReport {
    fn add(&mut self, scan: ReadingsScan, dry_run: bool) -> Result<()> {
        self.unreadable_people += usize::from(scan.unreadable_profile);
        if dry_run {
            match scan.removal.pending() {
                Some(entry) => self.pending.push(entry),
                None if !scan.removal.is_empty() => {
                    self.removed += scan.removal.len();
                    self.removals
                        .insert(scan.removal.target().key(), scan.removal.digest()?);
                }
                None => {}
            }
            return Ok(());
        }
        self.removed += scan.removed.files();
        if let Some(entry) = scan.removed.pending() {
            self.pending.push(entry.clone());
        }
        Ok(())
    }
}

/// Plans the removal of the due kept readings of person `id` under
/// `config`: every regular `.wav` in their enrollment folder that the
/// policy makes due (immediately, once a committed enrollment print
/// exists; after its days, from the file's creation time). A profile that
/// cannot be read leaves whether a reading is due unknown: it is a doubt.
fn plan_readings(
    lib: &Library,
    config: &Config,
    now: DateTime<FixedOffset>,
    id: &PersonId,
) -> ReadingsScan {
    let dir = lib.person_dir(id).join("enrollment");
    let profile = lib.person_dir(id).join(broscribe_core::paths::PERSON_MD);
    let person = load_regular_profile(lib, id);
    let mut scan = ReadingsScan {
        removal: Removal::new(
            Target::Readings(id.clone()),
            // inspected: a name for the entry; why it is unreadable is below
            person.as_ref().ok().map(|p| p.name.clone()),
            &dir,
        ),
        has_readings: false,
        unreadable_profile: false,
        removed: Removed::Deleted { files: 0 },
    };
    let removal = &mut scan.removal;
    let readings = match enrollment_readings(&dir) {
        Ok(readings) => readings,
        Err(e) => {
            removal.failed(&e, &dir);
            return scan;
        }
    };
    scan.has_readings = !readings.is_empty();
    if !scan.has_readings || matches!(config.retention, Retention::KeepForever) {
        return scan;
    }
    let person = match person {
        Ok(person) => person,
        Err(why) => {
            if matches!(cleanup::present(&profile), Ok(false)) {
                for (path, _) in readings {
                    removal.doubt(path, Doubt::OwnerUnknown);
                }
            } else {
                removal.doubt(&profile, why);
            }
            scan.unreadable_profile = true;
            return scan;
        }
    };
    let committed = match lib.load_own_voiceprints(&person.id) {
        Ok(prints) => prints
            .embeddings
            .iter()
            .any(|v| v.source.kind == schema::VoiceprintKind::Enrollment),
        Err(e) => {
            removal.failed(
                &e,
                &lib.person_dir(id)
                    .join(broscribe_core::paths::VOICEPRINTS_JSON),
            );
            return scan;
        }
    };
    for (path, metadata) in readings {
        let due = match config.retention {
            Retention::KeepForever => false,
            Retention::DeleteImmediately { .. } => committed,
            Retention::DeleteAfterDays { days } => {
                match recorded_at(metadata.created(), || metadata.modified()) {
                    Ok(created) => {
                        let created = chrono::DateTime::<chrono::Utc>::from(created);
                        now.signed_duration_since(created) >= TimeDelta::days(i64::from(days))
                    }
                    Err(_) => {
                        removal.doubt(&path, Doubt::Unreadable);
                        continue;
                    }
                }
            }
        };
        if due {
            removal.file(&path);
        }
    }
    scan
}

/// The regular `.wav` files of the enrollment folder `dir` with their
/// metadata (a link or anything else is no reading); none when it is
/// missing.
fn enrollment_readings(dir: &Path) -> Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut out = Vec::new();
    for entry in cleanup::entries(dir)? {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|e| Error::io_at(&path, e))?;
        // inspected: the entry's own metadata, already read
        if metadata.is_file() && path.extension().is_some_and(|ext| ext == "wav") {
            out.push((path, metadata));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// The IDs of the person folders in the library, sorted: every visible
/// folder named like a person ID, whether its `person.md` can be loaded or
/// not (`Library::list_people_with_skipped` passes over a folder without a
/// `person.md` file, which may still hold an enrollment recording).
fn person_folders(lib: &Library) -> Result<Vec<PersonId>> {
    let dir = lib.people_dir();
    let mut ids = Vec::new();
    for entry in cleanup::entries(&dir)? {
        let is_dir = entry
            .file_type()
            .map_err(|e| Error::io_at(&entry.path(), e))?
            // inspected: the entry's own type
            .is_dir();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_dir || name.starts_with('.') {
            continue;
        }
        // inspected: a parse result (a folder named otherwise is no person)
        if let Ok(id) = PersonId::parse(name) {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

/// The person's profile, when `person.md` is a regular file that loads;
/// else why not. Any other type (missing, a directory, a symbolic link, a
/// FIFO, a socket or a device) is never opened: reading a FIFO would block
/// the pass.
fn load_regular_profile(
    lib: &Library,
    id: &PersonId,
) -> std::result::Result<schema::Person, Doubt> {
    let path = lib.person_dir(id).join(broscribe_core::paths::PERSON_MD);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(Doubt::NotRegular),
        Err(_) => return Err(Doubt::Unreadable),
    }
    lib.load_person(id).map_err(|e| match e {
        Error::Schema(_) | Error::Decode(_) => Doubt::Damaged,
        _ => Doubt::Unreadable,
    })
}

/// When an enrollment file was written: its creation time, else (file
/// systems without one, such as tmpfs or NFS) its modification time, which
/// enrollment never changes after writing.
fn recorded_at(
    created: std::io::Result<std::time::SystemTime>,
    modified: impl FnOnce() -> std::io::Result<std::time::SystemTime>,
) -> std::io::Result<std::time::SystemTime> {
    created.or_else(|_| modified())
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use broscribe_core::queue::JobState;
    use broscribe_core::retention::PLAYBACK_CACHE_DIR;
    use broscribe_core::schema::Handling;

    use super::*;
    use crate::import::{ImportOptions, import_file};
    use crate::testutil::{Fixture, models};
    use broscribe_core::PersonId;
    use broscribe_core::config::Retention;
    use broscribe_core::ops;
    use broscribe_core::paths;
    use broscribe_core::schema::{Assignment, RetentionOverride};
    use broscribe_platform::fakes::wait_for_queued_writer;

    /// Imports a two-voice recording; `voice` (0..=2) makes the content unique.
    fn import(
        fx: &Fixture,
        name: &str,
        voice: usize,
        handling: Handling,
        started: Option<&str>,
    ) -> MeetingId {
        let file = fx.wav(name, &[(Some(voice), 3.0), (Some(voice + 1), 3.0)]);
        let opts = ImportOptions {
            handling: Some(handling),
            started_at: started.map(|s| DateTime::parse_from_rfc3339(s).unwrap()),
            ..ImportOptions::default()
        };
        import_file(&fx.env(), &mut models(), &file, &opts)
            .unwrap()
            .meeting_id
    }

    fn run(fx: &Fixture, cache: Option<&Path>, dry_run: bool) -> RetentionReport {
        apply(
            &fx.lib,
            &fx.config,
            &fx.probe,
            &RetentionOptions {
                dry_run,
                cache_dir: cache.map(Path::to_path_buf),
                ..RetentionOptions::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn r52_retention_removes_unrelated_playback_copies() {
        use broscribe_core::activity;
        let mut fx = Fixture::new();
        let cache = fx.input.join("cache");
        let store = ledger::Store::cache(&cache, fx.lib.root());
        let copies: Vec<_> = (0..3)
            .map(|i| {
                let id = import(
                    &fx,
                    &format!("r{i}.wav"),
                    i,
                    Handling::Copy,
                    Some(&format!("2026-01-0{}T00:00:00Z", i + 1)),
                );
                let meeting = fx.lib.load_meeting(&id).unwrap();
                let sha = meeting.recording.unwrap().sha256;
                let path =
                    ops::playback_cache_candidate(&cache, meeting.started_at, &sha, 1).unwrap();
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, b"synthetic playback").unwrap();
                list_cache(&fx, &cache, &id, &path);
                (id, path)
            })
            .collect();
        fs::write(
            store.file(&ledger::Owner::Meeting(copies[2].0.clone())),
            b"{ damaged",
        )
        .unwrap();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let retained = copies[0].1.with_file_name("changed-copy.wav");
        fs::write(&retained, b"old copy").unwrap();
        list_cache(&fx, &cache, &copies[0].0, &retained);
        fs::write(&retained, b"replacement").unwrap();
        let data = fx.input.join("data");
        fx.config.save(&data).unwrap();
        let opts = RetentionOptions {
            cache_dir: Some(cache),
            ..Default::default()
        };
        let report = apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
        assert_eq!(report.recording_count(RecordingOutcome::Removed), 2);
        assert!(!copies[0].1.exists() && !copies[1].1.exists(), "{report:?}");
        assert!(copies[2].1.is_file() && audio(&fx, &copies[2].0).is_file());
        let snapshot = activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        assert!(
            snapshot.cleanup_details["scheduled-storage"]
                .text
                .contains(&retained.display().to_string())
        );
        assert_eq!(fs::read(&retained).unwrap(), b"replacement");
    }

    fn trigger(fx: &Fixture, id: &MeetingId) -> RetentionReport {
        apply_to(
            &fx.lib,
            &fx.config,
            &fx.probe,
            None,
            std::slice::from_ref(id),
        )
        .unwrap()
    }

    fn retry(fx: &Fixture, target: &Target, locations: Locations<'_>) -> RetryOutcome {
        let data = fx.input.join("data");
        Config::update(&data, |config| {
            config.retention = fx.config.retention;
            Ok(())
        })
        .unwrap();
        fx.lib
            .write(|tx| {
                let entry = cleanup::pending_entry(tx.root(), target)?.expect("pending removal");
                retry_pending(tx, &data, &fx.probe, locations, &entry)
            })
            .unwrap()
    }

    fn retry_recording(fx: &Fixture, id: &MeetingId) -> RetryOutcome {
        retry(fx, &Target::Recording(id.clone()), Locations::default())
    }

    fn edit(fx: &Fixture, id: &MeetingId, f: impl FnOnce(&mut Meeting)) {
        fx.lib
            .write(|tx| {
                tx.update_meeting(id, |m| {
                    f(m);
                    Ok(())
                })
            })
            .unwrap();
    }

    fn audio(fx: &Fixture, id: &MeetingId) -> PathBuf {
        let m = fx.lib.load_meeting(id).unwrap();
        fx.lib
            .meeting_dir(id)
            .unwrap()
            .join(&m.recording.unwrap().path)
    }

    /// Lists `file` in meeting `id`'s ledger of the profile cache `cache`,
    /// as the playback writer does when it makes it.
    fn list_cache(fx: &Fixture, cache: &Path, id: &MeetingId, file: &Path) {
        ledger::Store::cache(cache, fx.lib.root())
            .record(
                &ledger::Owner::Meeting(id.clone()),
                file,
                ledger::Kind::PlaybackCache,
            )
            .unwrap();
    }

    /// Lists job folder `job` in meeting `id`'s ledger, as the import or
    /// meeting job that made it does.
    fn list_job(fx: &Fixture, id: &MeetingId, job: &JobId) {
        let dir = Queue::open(fx.lib.root()).unwrap().job_dir(job);
        ledger::Store::library(fx.lib.root())
            .record(&ledger::Owner::Meeting(id.clone()), &dir, ledger::Kind::Job)
            .unwrap();
    }

    fn state(fx: &Fixture, id: &MeetingId) -> RecordingState {
        fx.lib.load_meeting(id).unwrap().recording.unwrap().state
    }

    fn import_month(fx: &Fixture, month: usize) -> MeetingId {
        import(
            fx,
            &format!("recording-{month}.wav"),
            month - 1,
            Handling::Copy,
            Some(&format!("2026-0{month}-01T00:00:00Z")),
        )
    }

    #[test]
    fn waiting_writer_gets_a_turn_during_retention() {
        let mut fx = Fixture::new();
        let ids = [1, 2].map(|month| import_month(&fx, month));
        let recordings = ids.clone().map(|id| audio(&fx, &id));
        let writer = fx.lib.clone();
        let (started, queued) = std::sync::mpsc::channel();
        IN_MEETING_COMMIT.set(Some(Box::new(move || {
            let root = writer.root().to_owned();
            let turn = std::thread::spawn(move || {
                writer.write(|_| Ok(recordings.map(|recording| recording.exists())))
            });
            wait_for_queued_writer(&root);
            started.send(turn).unwrap();
        })));

        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let report = apply_to(&fx.lib, &fx.config, &fx.probe, None, &ids).unwrap();
        let turn = queued.try_recv().expect("a meeting commit ran");
        assert_eq!(
            turn.join().unwrap().unwrap(),
            [false, true],
            "the queued writer's turn comes between the two deletions"
        );
        assert_eq!(report.deleted.len(), 2);
    }

    #[test]
    fn retention_releases_writer_and_rechecks_sharing_between_meetings() {
        let mut fx = Fixture::new();
        let first = import(
            &fx,
            "first.wav",
            0,
            Handling::Copy,
            Some("2026-01-01T00:00:00Z"),
        );
        let second = import(
            &fx,
            "second.wav",
            1,
            Handling::Copy,
            Some("2026-02-01T00:00:00Z"),
        );
        let first_audio = audio(&fx, &first);
        let second_audio = audio(&fx, &second);
        let writer = fx.lib.clone().with_lock_wait(std::time::Duration::ZERO);

        let keep_id = second.clone();
        let claimed = second_audio.clone();
        AFTER_MEETING_COMMIT.set(Some(Box::new(move || {
            assert!(!first_audio.exists());
            assert!(claimed.is_file());
            std::thread::spawn(move || {
                // Another writer saves a Keep override between retention targets.
                writer.write(|tx| {
                    tx.update_meeting(&keep_id, |m| {
                        let rec = m.recording.as_mut().expect("second's recording");
                        rec.retention_override = Some(schema::RetentionOverride::Keep);
                        Ok(())
                    })
                    .map(|_| ())
                })
            })
            .join()
            .unwrap()
            .expect("a different writer can commit between retention targets");
        })));

        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let report = apply_to(
            &fx.lib,
            &fx.config,
            &fx.probe,
            None,
            &[first.clone(), second.clone()],
        )
        .unwrap();
        assert_eq!(state(&fx, &first), RecordingState::Deleted);
        assert_eq!(state(&fx, &second), RecordingState::Available);
        assert!(second_audio.is_file());
        assert_eq!(report.deleted.len(), 1);
        assert_eq!(report.deleted[0].meeting_id, first);
    }

    #[test]
    fn confirmed_dispatch_counts_the_hold_through_retry_backoff_only() {
        use broscribe_core::{
            publication::TranscriptRevision,
            queue::{CONFIRM_KIND, ConfirmationRequest},
        };
        let mut fx = Fixture::new();
        let id = import(&fx, "held.wav", 0, Handling::Copy, None);
        let data = fx.input.join("data");
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        let bytes = fx
            .lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                meeting.pending_confirmations.push(ConfirmationRequest::new(
                    tx,
                    format!("{id}/centroids/deferred"),
                    serde_json::json!({"meeting_id": id}),
                    TranscriptRevision::capture(&meeting)?,
                ));
                tx.save_meeting(&meeting)?;
                Ok(meeting.recording.unwrap().bytes)
            })
            .unwrap();
        let opts = RetentionOptions::default();
        let preview = confirmation(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        let (_, report) =
            apply_confirmed(&fx.lib, &data, None, &preview.token, &fx.probe, &opts).unwrap();
        assert_eq!(
            (report.kept_for_live_jobs, report.kept_for_live_jobs_bytes),
            (1, bytes)
        );
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue.list(CONFIRM_KIND).unwrap().pop().unwrap().id;
        let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        lease.fail(&fx.lib, "temporary").unwrap();
        lease.release(&fx.lib).unwrap();
        assert_eq!(run(&fx, None, false).kept_for_live_jobs, 1);
        assert!(audio(&fx, &id).is_file());
        let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        lease.fail_terminal(&fx.lib, "needs review").unwrap();
        lease.release(&fx.lib).unwrap();
        assert_eq!(run(&fx, None, false).deleted.len(), 1);
    }

    #[test]
    fn pending_confirmations_do_not_expand_approved_deletions_or_trap_foreign_audio() {
        use broscribe_core::{publication::TranscriptRevision, queue::ConfirmationRequest};

        let mut fx = Fixture::new();
        let held = import(
            &fx,
            "held.wav",
            0,
            Handling::Copy,
            Some("2026-01-01T00:00:00Z"),
        );
        let approved = import(
            &fx,
            "approved.wav",
            1,
            Handling::Copy,
            Some("2026-02-01T00:00:00Z"),
        );
        let data = fx.input.join("data");
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        let defer = |foreign| {
            fx.lib
                .write(|tx| {
                    let mut meeting = tx.load_meeting(&held)?;
                    let revision = TranscriptRevision::capture(&meeting)?;
                    let mut request = ConfirmationRequest::new(
                        tx,
                        "test".into(),
                        serde_json::json!({}),
                        revision,
                    );
                    if foreign {
                        let mut value = serde_json::to_value(request).unwrap();
                        value["profile"] = "another-profile".into();
                        request = serde_json::from_value(value).unwrap();
                    } else {
                        meeting.segments[0].text.push_str(" changed");
                    }
                    meeting.pending_confirmations.push(request);
                    tx.save_meeting(&meeting)
                })
                .unwrap()
        };
        defer(false);
        let opts = RetentionOptions::default();
        let preview = confirmation(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(preview.label.recording_count(RecordingOutcome::Removed), 1);
        apply_confirmed(&fx.lib, &data, None, &preview.token, &fx.probe, &opts).unwrap();
        assert_eq!(state(&fx, &held), RecordingState::Available);
        assert!(
            fx.lib
                .load_meeting(&held)
                .unwrap()
                .pending_confirmations
                .is_empty()
        );
        assert_eq!(state(&fx, &approved), RecordingState::Deleted);

        defer(true);
        run(&fx, None, false);
        assert_eq!(state(&fx, &held), RecordingState::Available);
        let explicit = RetentionOptions {
            delete_now: true,
            meetings: Some(vec![held.clone()]),
            ..Default::default()
        };
        apply(&fx.lib, &fx.config, &fx.probe, &explicit).unwrap();
        assert_eq!(state(&fx, &held), RecordingState::Deleted);
        assert!(
            fx.lib
                .load_meeting(&held)
                .unwrap()
                .pending_confirmations
                .is_empty()
        );
    }

    /// Only its own profile can queue a saved voice request. Merging from
    /// another one would void it, and the recording would go with it.
    #[test]
    fn merging_waits_for_a_voice_request_of_another_profile() {
        use broscribe_core::{ops, queue::ConfirmationRequest};

        let mut fx = Fixture::new();
        let id = import(&fx, "two-profiles.wav", 0, Handling::Copy, None);
        let model = fx.config.profile.speaker_embedding.clone();
        let speakers = fx.lib.load_meeting(&id).unwrap().speakers;
        let (named, other) = (speakers[0].id, speakers[1].id);
        let outcome = ops::with_index(&fx.lib, |tx, index| {
            ops::name_and_queue(tx, index, &id, named, "Ana Example", &model)
        })
        .unwrap();
        // As if that writer, on another profile, died before it asked the queue.
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue.get(&outcome.confirm_job_id.unwrap()).unwrap();
        let request: ConfirmationRequest = serde_json::from_value(serde_json::json!({
            "key": job.key,
            "revision": job.input["publication_revision"],
            "input": job.input,
            "profile": "another-profile",
        }))
        .unwrap();
        fs::remove_dir_all(queue.job_dir(&job.id)).unwrap();
        fx.lib
            .write(|tx| {
                tx.update_meeting(&id, |m| {
                    m.pending_confirmations.push(request);
                    Ok(())
                })
            })
            .unwrap();

        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        let fence = ops::SpeakerFence::of(&fx.lib.load_meeting(&id).unwrap());
        let entries = [(None, id.clone())];
        let automatic = fx
            .lib
            .write(|tx| ops::auto_group_meetings_batch(tx, &entries, &model, None, false))
            .unwrap();
        let merged = ops::with_index(&fx.lib, |tx, index| {
            let origin = schema::GroupOrigin::User;
            Ok(ops::group_speakers(
                tx,
                index,
                &id,
                named,
                &[other],
                origin,
                &fence,
                &model,
                None,
            ))
        })
        .unwrap();
        run(&fx, None, false);
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert_eq!(merged.unwrap_err().code(), "library_busy");
        assert!(matches!(
            &automatic.items[..],
            [ops::AutoGroupBatchItem::Ok(outcome, None)] if outcome.skipped.is_some()
        ));
    }

    #[test]
    fn confirmed_retention_reports_a_changed_second_plan_and_untouched_targets() {
        let mut fx = Fixture::new();
        let [first, second, third] = [1, 2, 3].map(|month| import_month(&fx, month));
        let first_audio = audio(&fx, &first);
        let second_audio = audio(&fx, &second);
        let data = fx.input.join("data");
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        let opts = RetentionOptions {
            meetings: Some(vec![first.clone(), second.clone(), third.clone()]),
            ..Default::default()
        };
        let preview = confirmation(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(preview.label.recording_count(RecordingOutcome::Removed), 3);

        let writer = fx.lib.clone().with_lock_wait(std::time::Duration::ZERO);
        let changed = second_audio.clone();
        AFTER_MEETING_COMMIT.set(Some(Box::new(move || {
            assert!(!first_audio.exists());
            std::thread::spawn(move || {
                writer.write(|_| {
                    fs::write(&changed, b"changed synthetic audio")
                        .map_err(|error| Error::io_at(&changed, error))
                })
            })
            .join()
            .unwrap()
            .expect("a different writer can commit between confirmed retention targets");
        })));

        let (_, report) =
            apply_confirmed(&fx.lib, &data, None, &preview.token, &fx.probe, &opts).unwrap();
        assert_eq!(report.deleted.len(), 1);
        assert_eq!(report.deleted[0].meeting_id, first);
        assert_eq!(
            report.interruption,
            Some(Interruption {
                reason: StopReason::TargetChanged,
                changed_target: Some(Target::Recording(second.clone()).key()),
                untouched_targets: vec![Target::Recording(third.clone()).key()],
            })
        );
        assert!(audio(&fx, &third).is_file());
        assert_eq!(state(&fx, &second), RecordingState::Available);
        assert_eq!(fs::read(second_audio).unwrap(), b"changed synthetic audio");
    }

    #[test]
    fn confirmed_retention_stops_before_readings_if_an_approved_folder_disappears() {
        let mut fx = Fixture::new();
        let meeting = import(&fx, "recording.wav", 0, Handling::Copy, None);
        let mut readings = [add_kept_reading(&fx), add_kept_reading(&fx)];
        readings.sort();
        let [(kept, wav), (missing, _)] = readings;
        let folder = fx.lib.person_dir(&missing);
        let data = fx.input.join("data");
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        let opts = RetentionOptions::default();
        let preview = confirmation(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(preview.label.enrollment_files_removed, 2);
        AFTER_MEETING_COMMIT.set(Some(Box::new(move || {
            fs::remove_dir_all(folder).unwrap();
        })));

        let (_, report) =
            apply_confirmed(&fx.lib, &data, None, &preview.token, &fx.probe, &opts).unwrap();
        assert_eq!(report.deleted[0].meeting_id, meeting);
        assert_eq!(report.enrollment_files_removed, 0);
        assert_eq!(
            report.interruption,
            Some(Interruption {
                reason: StopReason::TargetChanged,
                changed_target: Some(Target::Readings(missing).key()),
                untouched_targets: vec![Target::Readings(kept).key()],
            })
        );
        assert!(wav.is_file());
    }

    #[test]
    fn r54_scheduled_partial_retention_has_an_activity_receipt() {
        busy_retention_receipt(true);
    }

    #[test]
    fn r47_policy_change_preserves_committed_retention_receipt() {
        partial_retention_receipt(false, "policy_changed", |data, _| {
            Config::update(data, |config| {
                config.retention = Retention::KeepForever;
                Ok(())
            })
            .unwrap();
        });
    }

    #[test]
    #[cfg(unix)]
    fn r49_pending_write_failure_preserves_the_partial_retention_receipt() {
        use std::os::unix::fs::PermissionsExt as _;
        partial_retention_receipt(false, "pending_write_failed", |_, root| {
            fs::set_permissions(root, fs::Permissions::from_mode(0o500)).unwrap();
        });
    }

    #[test]
    fn r52_library_busy_preserves_the_partial_retention_receipt() {
        busy_retention_receipt(false);
    }

    #[test]
    fn r58_scheduled_enrollment_stop_lists_only_planned_removals() {
        let mut fx = Fixture::new();
        let empty = schema::Person::new(PersonId::parse("p-ffffff").unwrap(), "Lee Example");
        fx.lib.write(|tx| tx.save_person(&empty)).unwrap();
        let (_, reading) = person_with_kept_reading(&mut fx);
        let due = person_folders(&fx.lib).unwrap().remove(0);
        let data = fx.input.join("data");
        fx.config.save(&data).unwrap();
        let gate = fx.lib.root().join(".lock-waiters");
        BEFORE_ENROLLMENT_LOCK.set(Some(Box::new(move || {
            fs::remove_file(&gate).unwrap();
            fs::create_dir(&gate).unwrap();
        })));
        let report =
            apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default()).unwrap();
        assert_eq!(
            report.interruption.unwrap().untouched_targets,
            [Target::Readings(due).key()]
        );
        let feed = broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        assert!(
            !feed.cleanup_details["scheduled-storage"]
                .text
                .contains(empty.id.as_str())
        );
        assert!(reading.is_file());
    }

    #[test]
    fn scheduled_retention_reports_untouched_cache_when_recording_is_absent() {
        let mut fx = Fixture::new();
        let id = import(&fx, "missing.wav", 0, Handling::Copy, None);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let cache = fx.input.join("cache");
        let sha = meeting.recording.unwrap().sha256;
        let cached = ops::playback_cache_candidate(&cache, meeting.started_at, &sha, 1).unwrap();
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"synthetic playback").unwrap();
        list_cache(&fx, &cache, &id, &cached);
        fs::remove_file(audio(&fx, &id)).unwrap();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let data = fx.input.join("data");
        fx.config.save(&data).unwrap();
        let preview = run(&fx, Some(&cache), true);
        assert_eq!(preview.recording_count(RecordingOutcome::AlreadyAbsent), 1);
        assert!(preview.recording_files > 0);

        let opts = RetentionOptions {
            cache_dir: Some(cache),
            ..Default::default()
        };
        let busy = fx.lib.clone().with_lock_wait(std::time::Duration::ZERO);
        let report = fx
            .lib
            .write(|_| apply_current(&busy, &data, &fx.probe, &opts))
            .unwrap();
        assert_eq!(
            report.interruption.unwrap().untouched_targets,
            [Target::Recording(id).key()]
        );
        assert!(cached.is_file());
    }

    #[test]
    fn r57_scheduled_storage_reports_only_planned_work_after_lock_failure() {
        for reason in ["library_busy", "io"] {
            let mut fx = Fixture::new();
            let early = Some("2026-01-01T00:00:00Z");
            let later = Some("2026-02-01T00:00:00Z");
            let id = import(&fx, "recording.wav", 0, Handling::Copy, early);
            let excluded = import(&fx, "external.wav", 1, Handling::Reference, later);
            let (_, reading) = person_with_kept_reading(&mut fx);
            let person = fx.lib.list_people().unwrap().pop().unwrap().id;
            let data = fx.input.join("data");
            fx.config.save(&data).unwrap();
            let lib = fx
                .lib
                .clone()
                .with_lock_wait(std::time::Duration::from_millis(50));
            let run = || apply_current(&lib, &data, &fx.probe, &RetentionOptions::default());
            let report = if reason == "library_busy" {
                fx.lib.write(|_| run()).unwrap()
            } else {
                let gate = lib.root().join(".lock-waiters");
                fs::remove_file(&gate).unwrap();
                fs::create_dir(&gate).unwrap();
                run().unwrap()
            };
            assert!(!report.has_deletions());
            let stop = report.interruption.unwrap();
            assert!(matches!(stop.reason, StopReason::Failed { code, .. } if code == reason));
            assert_eq!(
                stop.untouched_targets,
                [
                    Target::Readings(person).key(),
                    Target::Recording(id.clone()).key()
                ]
            );
            let feed = broscribe_core::activity::snapshot(&lib, &fx.probe, schema::now()).unwrap();
            assert!(
                !feed.cleanup_details["scheduled-storage"]
                    .text
                    .contains(excluded.as_str())
            );
            assert!(
                feed.cleanup_details["scheduled-storage"]
                    .text
                    .contains(id.as_str())
            );
            assert!(audio(&fx, &id).is_file() && reading.is_file());
        }
    }

    fn busy_retention_receipt(scheduled: bool) {
        use std::{sync::mpsc::channel, time::Duration};

        let (ready, locked) = channel();
        let (release, hold) = channel::<()>();
        partial_retention_receipt(scheduled, "library_busy", move |_, root| {
            let other = Library::open(root).unwrap();
            std::thread::spawn(move || {
                other
                    .write(|_| {
                        ready.send(()).unwrap();
                        let _ = hold.recv();
                        Ok(())
                    })
                    .unwrap();
            });
            locked.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        drop(release);
    }

    fn partial_retention_receipt(
        scheduled: bool,
        reason: &str,
        interrupt: impl FnOnce(&Path, &Path) + 'static,
    ) {
        let mut fx = Fixture::new();
        let [first, second, third] = [1, 2, 3].map(|month| import_month(&fx, month));
        let first_audio = audio(&fx, &first);
        let second_audio = audio(&fx, &second);
        let data = fx.input.join("data");
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        let opts = RetentionOptions {
            meetings: Some(vec![first.clone(), second.clone(), third.clone()]),
            ..Default::default()
        };
        let preview = confirmation(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(preview.label.recording_count(RecordingOutcome::Removed), 3);

        let changed = data.clone();
        let root = fx.lib.root().to_path_buf();
        let permissions = fs::metadata(&root).unwrap().permissions();
        let fault = root.clone();
        AFTER_MEETING_COMMIT.set(Some(Box::new(move || {
            assert!(!first_audio.exists());
            interrupt(&changed, &fault);
        })));

        let lib = fx
            .lib
            .clone()
            .with_lock_wait(std::time::Duration::from_millis(250));
        let result = if scheduled {
            apply_current(&lib, &data, &fx.probe, &RetentionOptions::default())
        } else {
            apply_confirmed(&lib, &data, None, &preview.token, &fx.probe, &opts)
                .map(|(_, report)| report)
        };
        fs::set_permissions(root, permissions).unwrap();
        let report = result.unwrap();
        assert_eq!(report.recording_count(RecordingOutcome::Removed), 1);
        assert_eq!(report.deleted[0].meeting_id, first);
        let interruption = serde_json::to_value(report.interruption.unwrap()).unwrap();
        let reported_reason = &interruption["reason"];
        assert_eq!(
            reported_reason
                .as_str()
                .or_else(|| reported_reason["failed"]["code"].as_str()),
            Some(reason),
        );
        let mut untouched = [
            Target::Recording(second).key(),
            Target::Recording(third.clone()).key(),
        ];
        untouched.sort_unstable();
        assert_eq!(
            interruption["untouched_targets"],
            serde_json::json!(untouched)
        );
        assert!(second_audio.is_file() && audio(&fx, &third).is_file());
        if scheduled {
            use broscribe_core::activity::{self, ActivityState};
            let snapshot = activity::snapshot(&lib, &fx.probe, schema::now()).unwrap();
            let row = snapshot
                .items
                .iter()
                .find(|row| row.id == "scheduled-storage")
                .unwrap();
            assert_eq!(row.state, ActivityState::DoneWithProblems);
            assert!(row.progress.words.contains("Recordings removed: 1"));
            assert!(
                row.progress
                    .words
                    .contains("2 recordings were left untouched")
            );
            assert!(row.progress.words.contains("another process is writing"));
            let details = &snapshot.cleanup_details["scheduled-storage"].text;
            assert!(details.contains(first.as_str()) && details.contains(third.as_str()));
        }
    }

    #[test]
    fn confirmed_retention_skips_superseded_publications_in_its_approved_scope() {
        let mut fx = Fixture::new();
        let changed = import(&fx, "changed.wav", 0, Handling::Copy, None);
        let current = import(&fx, "current.wav", 1, Handling::Copy, None);
        let scope = vec![changed.clone(), current.clone()];
        let revisions = scope
            .iter()
            .map(|id| TranscriptRevision::capture(&fx.lib.load_meeting(id).unwrap()).unwrap())
            .collect::<Vec<_>>();
        let data = fx.input.join("data");
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        let preview = confirmation(
            &fx.lib,
            &fx.config,
            &fx.probe,
            &RetentionOptions {
                meetings: Some(scope.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(preview.label.deleted.len(), 2);
        edit(&fx, &changed, |meeting| {
            meeting.segments[0].text = "A revised synthetic transcript.".into();
        });

        let report = apply_confirmed_publications(
            &fx.lib,
            &data,
            &fx.probe,
            &revisions,
            &fx.input.join("cache"),
            &PublicationConfirmation {
                scope,
                token: preview.token,
            },
        )
        .unwrap();
        assert_eq!(report.deleted.len(), 1);
        assert_eq!(report.deleted[0].meeting_id, current);
        assert!(audio(&fx, &changed).is_file());
        assert!(!audio(&fx, &current).exists());
    }

    /// Three published meetings, all due at once: the fixture, its data folder, the
    /// meetings and the transcripts they were published with.
    fn three_published() -> (Fixture, PathBuf, [MeetingId; 3], Vec<TranscriptRevision>) {
        let mut fx = Fixture::new();
        let ids = [0, 1, 2].map(|i| import(&fx, &format!("p{i}.wav"), i, Handling::Copy, None));
        let revisions = ids
            .iter()
            .map(|id| TranscriptRevision::capture(&fx.lib.load_meeting(id).unwrap()).unwrap())
            .collect();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let data = fx.input.join("data");
        fx.config.save(&data).unwrap();
        (fx, data, ids, revisions)
    }

    /// A large import never has all its transcripts in memory: the listing keeps only
    /// whether each still is the published one.
    #[test]
    fn published_meetings_are_listed_without_their_transcripts() {
        let (fx, data, ids, revisions) = three_published();
        edit(&fx, &ids[1], |meeting| {
            meeting.segments[0].text = "A revised synthetic transcript.".into();
        });
        let targets: Vec<_> = revisions
            .iter()
            .filter_map(TranscriptRevision::retention_target)
            .collect();
        let listed: Vec<_> = candidates(
            &fx.lib,
            Some(&ids),
            PolicySource::Published(&data, &targets),
            &mut 0,
        )
        .unwrap()
        .into_iter()
        .map(|(candidate, accepted)| match candidate {
            Candidate::Meeting(_, meeting) => (meeting.segments.len(), accepted.unwrap()),
            Candidate::Blocked(_) => panic!("readable"),
        })
        .collect();
        assert_eq!(listed, [(0, true), (0, false), (0, true)]);
    }

    /// An approved recording whose transcript changed, or whose meeting vanished, after
    /// the run began stops the run: what comes after it is not deleted.
    #[test]
    fn a_target_changed_during_a_confirmed_run_stops_it() {
        for vanish in [false, true] {
            let (fx, data, ids, revisions) = three_published();
            let [first, second, third] = &ids;
            let preview = confirmation(
                &fx.lib,
                &fx.config,
                &fx.probe,
                &RetentionOptions {
                    meetings: Some(ids.to_vec()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(preview.label.deleted.len(), 3);
            let (lib, changed) = (fx.lib.clone(), second.clone());
            AFTER_MEETING_COMMIT.set(Some(Box::new(move || {
                if vanish {
                    fs::remove_dir_all(lib.meeting_dir(&changed).unwrap()).unwrap();
                    return;
                }
                lib.write(|tx| {
                    tx.update_meeting(&changed, |meeting| {
                        meeting.segments[0].text = "A revised synthetic transcript.".into();
                        Ok(())
                    })
                })
                .unwrap();
            })));
            let report = apply_confirmed_publications(
                &fx.lib,
                &data,
                &fx.probe,
                &revisions,
                &fx.input.join("cache"),
                &PublicationConfirmation {
                    scope: ids.to_vec(),
                    token: preview.token,
                },
            )
            .unwrap();
            assert_eq!(report.deleted.len(), 1, "{report:?}");
            assert_eq!(&report.deleted[0].meeting_id, first);
            assert_eq!(
                report.interruption,
                Some(Interruption {
                    reason: StopReason::TargetChanged,
                    changed_target: Some(Target::Recording(second.clone()).key()),
                    untouched_targets: vec![Target::Recording(third.clone()).key()],
                }),
                "vanish={vanish}"
            );
            assert!(audio(&fx, third).is_file());
            assert!(vanish || audio(&fx, second).is_file());
        }
    }

    /// A record that becomes unreadable during an unconfirmed run waits in Activity and
    /// holds nobody else up; repaired, the next run finishes it.
    #[test]
    fn a_record_damaged_during_a_published_run_is_requested_again() {
        let (fx, data, ids, revisions) = three_published();
        let [first, second, third] = &ids;
        let record = fx
            .lib
            .meeting_dir(second)
            .unwrap()
            .join(paths::MEETING_JSON);
        let good = fs::read(&record).unwrap();
        let damaged = record.clone();
        AFTER_MEETING_COMMIT.set(Some(Box::new(move || {
            fs::write(&damaged, b"{ not json").unwrap();
        })));
        let apply = || {
            apply_publications(
                &fx.lib,
                &data,
                &fx.probe,
                &revisions,
                &fx.input.join("cache"),
            )
            .unwrap()
        };
        let report = apply();
        assert_eq!(report.interruption, None, "{report:?}");
        let deleted: Vec<_> = report.deleted.iter().map(|d| &d.meeting_id).collect();
        assert_eq!(deleted, [first, third]);
        let pending: Vec<_> = cleanup::pending_entries(fx.lib.root())
            .unwrap()
            .into_iter()
            .map(|entry| entry.target)
            .collect();
        assert_eq!(pending, [Target::Recording(second.clone())]);

        fs::write(&record, &good).unwrap();
        assert!(audio(&fx, second).is_file());
        assert_eq!(&apply().deleted[0].meeting_id, second);
        assert!(cleanup::pending_entries(fx.lib.root()).unwrap().is_empty());
        assert!(!audio(&fx, second).exists());
    }

    #[test]
    fn r78_storage_keeps_a_primary_wav_with_an_edited_middle() {
        let mut fx = Fixture::new();
        let file = fx.wav("synthetic-long.wav", &[(Some(0), 100.0)]);
        let opts = ImportOptions {
            handling: Some(Handling::Move),
            ..Default::default()
        };
        let id = import_file(&fx.env(), &mut models(), &file, &opts)
            .unwrap()
            .meeting_id;
        assert!(!file.exists());
        let published = audio(&fx, &id);
        let mut edited = fs::read(&published).unwrap();
        assert!(edited.len() > 2 * 1024 * 1024);
        let middle = edited.len() / 2;
        edited[middle] ^= 1;
        let replacement = published.with_extension("restore");
        fs::write(&replacement, &edited).unwrap();
        fs::rename(&replacement, &published).unwrap();
        let store = ledger::Store::library(fx.lib.root());
        let mark = store
            .current_mark(
                &ledger::Owner::Meeting(id.clone()),
                &published,
                ledger::Kind::Recording,
            )
            .unwrap();
        assert!(mark.matches_file(&published).unwrap());

        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let data = fx.input.join("data");
        fx.config.save(&data).unwrap();
        let report = apply_current(&fx.lib, &data, &fx.probe, &Default::default()).unwrap();
        assert_eq!(report.recording_count(RecordingOutcome::LeftInPlace), 1);
        assert!(
            report.deleted[0]
                .left_in_place
                .iter()
                .any(|entry| entry.path == published)
        );
        let (_, preview) = explain_delete_now(
            &fx.lib,
            &fx.config,
            &fx.probe,
            fx.lib.load_meeting(&id).unwrap(),
            Locations::default(),
        )
        .unwrap();
        assert!(preview.unwrap().audio_stays);
        let opts = RetentionOptions {
            delete_now: true,
            meetings: Some(vec![id.clone()]),
            ..Default::default()
        };
        let report = apply(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(report.recording_count(RecordingOutcome::LeftInPlace), 1);

        let opts = lifecycle::DeleteOptions {
            journal_root: data.join("journal"),
            cache_dir: None,
        };
        let preview = lifecycle::delete_plan(&fx.lib, &fx.probe, &opts, &id).unwrap();
        assert!(preview.owned_audio.is_empty());
        let report = lifecycle::delete_meeting(&fx.lib, &fx.probe, &opts, &id).unwrap();
        assert!(
            report
                .left_in_place
                .iter()
                .any(|entry| entry.path == published)
        );
        assert_eq!(fs::read(&published).unwrap(), edited);
    }

    #[test]
    fn delete_immediately_removes_audio_and_caches_once() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let sha = meeting.recording.unwrap().sha256;
        let cache = fx.input.join("cache");
        let playback = cache.join(PLAYBACK_CACHE_DIR);
        fs::create_dir_all(&playback).unwrap();
        let cached = ops::playback_cache_candidate(&cache, meeting.started_at, &sha, 1).unwrap();
        fs::write(&cached, b"pcm").unwrap();
        fs::write(playback.join("other.caf"), b"pcm").unwrap();
        list_cache(&fx, &cache, &id, &cached);
        let file = audio(&fx, &id);
        assert!(file.is_file());
        let original = fs::read(&file).unwrap();

        // Keep forever (default): nothing happens.
        let r = run(&fx, Some(&cache), false);
        assert_eq!(r.checked, 1);
        assert!(r.deleted.is_empty());
        assert!(file.is_file());

        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        // Dry run: reported, nothing touched.
        let r = run(&fx, Some(&cache), true);
        assert_eq!(r.deleted.len(), 1);
        assert_eq!(r.deleted[0].reason, DeleteReason::Immediately);
        assert!(file.is_file());
        assert_eq!(state(&fx, &id), RecordingState::Available);

        let r = run(&fx, Some(&cache), false);
        assert_eq!(r.deleted.len(), 1);
        assert_eq!(r.deleted[0].files, 2);
        assert!(r.deleted[0].bytes > 0);
        assert!(!file.exists());
        assert!(!cached.exists());
        assert!(playback.join("other.caf").exists());
        let m = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(m.recording.as_ref().unwrap().state, RecordingState::Deleted);
        // Transcript and identity stay.
        assert!(!m.segments.is_empty() && !m.speakers.is_empty());
        let md =
            fs::read_to_string(fx.lib.meeting_dir(&id).unwrap().join(paths::MEETING_MD)).unwrap();
        assert!(md.contains("state: deleted"), "{md}");
        assert!(fx.lib.meeting_audio_path(&m).unwrap().is_none());

        // Idempotent.
        let r = run(&fx, Some(&cache), false);
        assert!(r.deleted.is_empty() && r.leftovers_removed == 0);

        // An interrupted deletion (record saved, file left) is finished.
        fs::write(&file, &original).unwrap();
        let r = run(&fx, None, false);
        assert_eq!(r.leftovers_removed, 1);
        assert!(!file.exists());
        // A file BroScribe did not make there is left in place.
        fs::write(&file, b"the person's own file").unwrap();
        let r = run(&fx, None, false);
        assert_eq!(r.leftovers_removed, 0);
        assert!(file.exists());
    }

    #[test]
    fn r54_scheduled_leftover_removal_has_an_activity_receipt() {
        let fx = Fixture::new();
        let id = import(&fx, "gone.wav", 0, Handling::Copy, None);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let sha = meeting.recording.unwrap().sha256;
        fs::remove_file(audio(&fx, &id)).unwrap();
        edit(&fx, &id, |m| {
            m.recording.as_mut().unwrap().state = RecordingState::Deleted
        });
        let cache = fx.input.join("cache");
        let playback = cache.join(PLAYBACK_CACHE_DIR);
        fs::create_dir_all(&playback).unwrap();
        let cached = ops::playback_cache_candidate(&cache, meeting.started_at, &sha, 1).unwrap();
        fs::write(&cached, b"synthetic").unwrap();
        list_cache(&fx, &cache, &id, &cached);
        assert_eq!(run(&fx, Some(&cache), true).leftovers_removed, 1);
        assert!(cached.exists());
        let report = apply_current(
            &fx.lib,
            &fx.input.join("data"),
            &fx.probe,
            &RetentionOptions {
                cache_dir: Some(cache.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.leftovers_removed, 1);
        assert!(!cached.exists());
        let snapshot =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        assert!(snapshot.items.iter().any(|row| {
            row.id == "scheduled-storage"
                && row
                    .progress
                    .words
                    .contains("Leftover recording files removed: 1")
        }));
        assert_eq!(run(&fx, Some(&cache), false).leftovers_removed, 0);
        assert_eq!(run(&fx, Some(&cache), true).leftovers_removed, 0);
    }

    #[test]
    fn retention_never_removes_audio_a_conflicted_move_kept() {
        use crate::import::{MOVE_CONFLICT, MoveJournal, MoveState};
        use broscribe_core::queue::IMPORT_KIND;
        let mut fx = Fixture::new();
        let id = import(&fx, "dup.wav", 0, Handling::Copy, None);
        let rec = fx.lib.load_meeting(&id).unwrap().recording.unwrap();
        // Recorded the way a multi-source manifest import is: the source's
        // hash stays the meeting's even once its recording is deleted.
        edit(&fx, &id, |m| {
            m.recording.as_mut().unwrap().source_sha256 = Some(rec.sha256.clone());
        });
        // A move of the same content ended in the duplicate conflict: the
        // meeting already has it, another file took the original path, so
        // the moved audio stays in its job folder, the user's only copy.
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    &rec.sha256,
                    serde_json::json!({"handling": "move"}),
                )
            })
            .unwrap();
        let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let kept = lease.job_dir().join("audio.wav");
        fs::copy(fx.input.join("dup.wav"), &kept).unwrap();
        let journal = MoveJournal {
            source: fx.input.join("dup.wav"),
            staged: "audio.wav".into(),
            dest: None,
            sha256: rec.sha256.clone(),
            bytes: rec.bytes,
            renamed: true,
            publication: None,
            state: MoveState::Verified,
            modified: None,
            source_identity: None,
            source_mark: None,
            staged_identity: None,
            attempt: None,
        };
        broscribe_core::fsutil::write_json_atomic(&lease.job_dir().join(MOVE_CONFLICT), &journal)
            .unwrap();
        lease
            .fail_keeping(&fx.lib, "already in the library", kept.clone())
            .unwrap();
        lease.release(&fx.lib).unwrap();
        let content = fs::read(&kept).unwrap();

        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        // The import's own folder (its job is the meeting's import, listed
        // in its ledger) keeps the only copy of an original: the removal is
        // pending on it and nothing goes.
        let r = run(&fx, None, false);
        assert!(r.deleted.is_empty(), "{r:?}");
        let pending = &r.pending[0];
        assert!(
            pending
                .items
                .iter()
                .any(|i| i.path == kept && i.reason == Doubt::OnlyCopy),
            "{pending:#?}"
        );
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert_eq!(fs::read(&kept).unwrap(), content);
        let outside = fx._tmp.path().join("kept-original.wav");
        fs::rename(&kept, &outside).unwrap();
        assert!(run(&fx, None, false).deleted.is_empty());
        assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Deleted));
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
        assert_eq!(fs::read(&outside).unwrap(), content);
        // What an interrupted deletion left (the recording as BroScribe
        // placed it) goes; anything else at that path stays.
        let file = audio(&fx, &id);
        fs::write(&file, &content).unwrap();
        assert_eq!(run(&fx, None, false).leftovers_removed, 1);
        assert!(!file.exists());
    }

    #[test]
    fn retention_without_work_takes_no_library_lock() {
        let fx = Fixture::new();
        let id = import(&fx, "clean.wav", 0, Handling::Copy, None);
        fs::remove_file(audio(&fx, &id)).unwrap();
        edit(&fx, &id, |m| {
            m.recording.as_mut().unwrap().state = RecordingState::Deleted
        });
        let person = broscribe_core::schema::Person::new(fx.lib.new_person_id(), "Ari Example");
        fx.lib.write(|tx| tx.save_person(&person)).unwrap();
        let dir = fx.lib.person_dir(&person.id).join("enrollment");
        fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("synthetic.wav");
        fs::write(&wav, b"synthetic").unwrap();
        // Another writer holds the lock throughout.
        let busy = fx
            .lib
            .clone()
            .with_lock_wait(std::time::Duration::from_millis(50));
        let busy_run = |config: &Config, dry_run: bool| {
            apply(
                &busy,
                config,
                &fx.probe,
                &RetentionOptions {
                    dry_run,
                    ..RetentionOptions::default()
                },
            )
        };
        fx.lib
            .write(|_| {
                // Keep forever, nothing left over: no lock for either pass.
                let r = busy_run(&fx.config, false)?;
                assert_eq!((r.leftovers_removed, r.enrollment_files_removed), (0, 0));
                // A dry run reports due enrollment audio without the lock.
                let mut config = fx.config.clone();
                config.retention = Retention::DeleteAfterDays { days: 0 };
                assert_eq!(busy_run(&config, true)?.enrollment_files_removed, 1);
                Ok(())
            })
            .unwrap();
        assert!(wav.exists());
    }

    #[test]
    fn enrollment_age_falls_back_to_modification_time() {
        let modified = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(7);
        let unsupported = std::io::Error::new(ErrorKind::Unsupported, "no birth time");
        assert_eq!(
            recorded_at(Err(unsupported), || Ok(modified)).unwrap(),
            modified
        );
        let created = std::time::SystemTime::UNIX_EPOCH;
        assert_eq!(recorded_at(Ok(created), || Ok(modified)).unwrap(), created);
    }

    #[test]
    fn enrollment_retention_checks_only_the_person_who_enrolled() {
        let fx = Fixture::new();
        let data = tempfile::tempdir().unwrap();
        let person_with_reading = |name| {
            let person = schema::Person::new(fx.lib.new_person_id(), name);
            fx.lib.write(|tx| tx.save_person(&person)).unwrap();
            let dir = fx.lib.person_dir(&person.id).join("enrollment");
            fs::create_dir_all(&dir).unwrap();
            let reading = dir.join("synthetic.wav");
            fs::write(&reading, b"synthetic").unwrap();
            (person.id, reading)
        };
        let (enrolled, new_reading) = person_with_reading("Ari Example");
        let (_, other_reading) = person_with_reading("Lee Example");
        let mut config = fx.config.clone();
        config.retention = Retention::DeleteAfterDays { days: 0 };
        config.save(data.path()).unwrap();

        apply_to_enrollment(&fx.lib, data.path(), &enrolled).unwrap();
        assert!(!new_reading.exists());
        assert_eq!(fs::read(other_reading).unwrap(), b"synthetic");
    }

    fn save_enrollment_print(fx: &Fixture, person: &PersonId) {
        let mut prints = schema::Voiceprints::empty(person.clone());
        prints.embeddings.push(schema::Voiceprint {
            id: "synthetic".into(),
            model: "test".into(),
            dim: 1,
            vector_b64: schema::encode_vector(&[1.0]),
            source: schema::VoiceprintSource::new(schema::VoiceprintKind::Enrollment, 0.0, 1.0),
            device: None,
            strength: schema::Strength::Confirmed,
            created_at: schema::now(),
        });
        fx.lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
    }

    #[test]
    fn enrollment_retention_uses_creation_time_and_requires_committed_prints() {
        let mut fx = Fixture::new();
        let person = broscribe_core::schema::Person::new(fx.lib.new_person_id(), "Ari Example");
        fx.lib.write(|tx| tx.save_person(&person)).unwrap();
        let dir = fx.lib.person_dir(&person.id).join("enrollment");
        fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("synthetic.wav");
        fs::write(&wav, b"synthetic").unwrap();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        run(&fx, None, false);
        assert!(wav.exists());
        save_enrollment_print(&fx, &person.id);
        let dry = RetentionOptions {
            dry_run: true,
            ..Default::default()
        };
        assert_eq!(
            apply(&fx.lib, &fx.config, &fx.probe, &dry)
                .unwrap()
                .enrollment_files_removed,
            1
        );
        assert!(wav.exists());
        assert_eq!(run(&fx, None, false).enrollment_files_removed, 1);
        assert!(!wav.exists());
        fs::write(&wav, b"synthetic").unwrap();
        fx.config.retention = Retention::DeleteAfterDays { days: 30 };
        let metadata = fs::metadata(&wav).unwrap();
        let recorded = recorded_at(metadata.created(), || metadata.modified()).unwrap();
        let created = chrono::DateTime::<chrono::Utc>::from(recorded).fixed_offset();
        let before = RetentionOptions {
            now: Some(created + TimeDelta::days(29)),
            ..Default::default()
        };
        assert_eq!(
            apply(&fx.lib, &fx.config, &fx.probe, &before)
                .unwrap()
                .enrollment_files_removed,
            0
        );
        let due = RetentionOptions {
            now: Some(created + TimeDelta::days(30)),
            ..Default::default()
        };
        assert_eq!(
            apply(&fx.lib, &fx.config, &fx.probe, &due)
                .unwrap()
                .enrollment_files_removed,
            1
        );
    }

    /// Saves an invented person with valid enrollment voiceprints and a kept
    /// reading under `processed`, and checks a dry run counts the reading as
    /// due; returns the person's folder and the reading.
    fn person_with_kept_reading(fx: &mut Fixture) -> (PathBuf, PathBuf) {
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let (id, wav) = add_kept_reading(fx);
        let dry = run(fx, None, true);
        assert_eq!(dry.enrollment_files_removed, 1);
        assert_eq!(dry.unreadable_people, 0);
        (fx.lib.person_dir(&id), wav)
    }

    fn add_kept_reading(fx: &Fixture) -> (PersonId, PathBuf) {
        let person = broscribe_core::schema::Person::new(fx.lib.new_person_id(), "Ari Example");
        fx.lib.write(|tx| tx.save_person(&person)).unwrap();
        save_enrollment_print(fx, &person.id);
        let folder = fx.lib.person_dir(&person.id);
        fs::create_dir_all(folder.join("enrollment")).unwrap();
        let wav = folder.join("enrollment/synthetic.wav");
        fs::write(&wav, b"synthetic").unwrap();
        (person.id, wav)
    }

    #[test]
    fn misplaced_enrollment_prints_do_not_authorize_reading_removal() {
        let mut fx = Fixture::new();
        let (folder, wav) = person_with_kept_reading(&mut fx);
        let (other, other_wav) = add_kept_reading(&fx);
        fs::remove_file(other_wav).unwrap();
        let prints = folder.join(paths::VOICEPRINTS_JSON);
        fs::copy(
            fx.lib.person_dir(&other).join(paths::VOICEPRINTS_JSON),
            &prints,
        )
        .unwrap();
        for dry_run in [true, false] {
            let report = run(&fx, None, dry_run);
            assert_eq!(report.enrollment_files_removed, 0);
            assert_eq!(report.pending[0].items[0].path, prints);
            assert!(wav.is_file());
        }
    }

    #[test]
    fn scheduled_retention_reports_a_reading_request_saved_after_the_snapshot() {
        let mut fx = Fixture::new();
        let (_, wav) = person_with_kept_reading(&mut fx);
        let id = person_folders(&fx.lib).unwrap().remove(0);
        let mut removal = Removal::new(Target::Readings(id), None, wav.parent().unwrap());
        removal.doubt(&wav, Doubt::NotRemoved);
        let entry = removal.pending().unwrap();
        let data = fx.input.join("data");
        fx.config.save(&data).unwrap();
        let writer = fx.lib.clone();
        BEFORE_ENROLLMENT_LOCK.set(Some(Box::new(move || {
            writer.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        })));

        let report =
            apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default()).unwrap();
        assert_eq!(report.pending.len(), 1);
        assert_eq!(
            report.pending,
            cleanup::pending_entries(fx.lib.root()).unwrap()
        );
        assert_eq!(report.enrollment_files_removed, 0);
        assert!(wav.is_file());
    }

    /// A person folder with valid enrollment voiceprints and a kept reading
    /// whose `person.md` is missing, a directory, or invalid.
    /// Whether the reading is due is unknown, so every pass counts the
    /// folder and leaves the reading alone.
    #[test]
    fn enrollment_beside_an_unloadable_profile_is_counted_and_kept() {
        for what in ["missing", "directory", "invalid"] {
            let mut fx = Fixture::new();
            let (folder, wav) = person_with_kept_reading(&mut fx);

            let profile = folder.join(paths::PERSON_MD);
            match what {
                "missing" => fs::remove_file(&profile).unwrap(),
                "directory" => {
                    fs::remove_file(&profile).unwrap();
                    fs::create_dir(&profile).unwrap();
                }
                _ => fs::write(&profile, b"\xff\xfe not a profile").unwrap(),
            }
            for policy in [
                Retention::DeleteImmediately {
                    wait_until_named: false,
                },
                Retention::DeleteImmediately {
                    wait_until_named: true,
                },
                Retention::DeleteAfterDays { days: 1 },
            ] {
                fx.config.retention = policy;
                let dry = run(&fx, None, true);
                assert_eq!(dry.unreadable_people, 1, "{what} {policy:?}");
                assert_eq!(dry.enrollment_files_removed, 0, "{what} {policy:?}");
            }
            fx.config.retention = Retention::DeleteImmediately {
                wait_until_named: false,
            };
            let real = run(&fx, None, false);
            assert_eq!(real.unreadable_people, 1, "{what}");
            assert_eq!(real.enrollment_files_removed, 0, "{what}");
            assert!(wav.is_file(), "{what}");

            // Without a reading there is nothing unknown.
            fs::remove_file(&wav).unwrap();
            assert_eq!(run(&fx, None, true).unreadable_people, 0, "{what}");
        }
    }

    /// A `person.md` that is a FIFO, or a symbolic link to a valid profile,
    /// is never opened: the pass finishes, counts the folder and leaves the
    /// reading alone. Reading the FIFO would wait for a writer forever, so
    /// the passes run on their own thread against a deadline.
    #[cfg(unix)]
    #[test]
    fn enrollment_beside_a_fifo_or_linked_profile_is_counted_without_opening_it() {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        use std::time::Duration;

        let (done, finished) = channel();
        let passes = std::thread::spawn(move || {
            for what in ["fifo", "symlink"] {
                let mut fx = Fixture::new();
                let (folder, wav) = person_with_kept_reading(&mut fx);
                let profile = folder.join(paths::PERSON_MD);
                if what == "fifo" {
                    fs::remove_file(&profile).unwrap();
                    let made = std::process::Command::new("mkfifo")
                        .arg(&profile)
                        .status()
                        .unwrap();
                    assert!(made.success());
                } else {
                    let target = fx._tmp.path().join("linked-person.md");
                    fs::rename(&profile, &target).unwrap();
                    std::os::unix::fs::symlink(&target, &profile).unwrap();
                }
                let dry = run(&fx, None, true);
                assert_eq!(dry.unreadable_people, 1, "{what}");
                assert_eq!(dry.enrollment_files_removed, 0, "{what}");
                let real = run(&fx, None, false);
                assert_eq!(real.unreadable_people, 1, "{what}");
                assert_eq!(real.enrollment_files_removed, 0, "{what}");
                assert!(wav.is_file(), "{what}");
            }
            done.send(()).unwrap();
        });
        match finished.recv_timeout(Duration::from_secs(60)) {
            Ok(()) => passes.join().unwrap(),
            Err(RecvTimeoutError::Timeout) => panic!("a retention pass blocked on person.md"),
            Err(RecvTimeoutError::Disconnected) => {
                if let Err(panic) = passes.join() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }

    #[test]
    fn enrichment_jobs_do_not_keep_audio() {
        let mut fx = Fixture::new();
        let id = import(&fx, "enrich.wav", 0, Handling::Copy, None);
        fx.lib
            .write(|tx| {
                crate::enrich::enqueue_enrich(
                    tx,
                    &TranscriptRevision::capture(&tx.load_meeting(&id)?)?,
                    None,
                )
            })
            .unwrap();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        assert_eq!(trigger(&fx, &id).deleted.len(), 1);
    }

    #[test]
    fn wait_until_named_and_overrides() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        assert!(run(&fx, None, false).deleted.is_empty());

        // A suggestion is not a name.
        edit(&fx, &id, |m| {
            for s in &mut m.speakers {
                s.assignment = Assignment::Suggested;
            }
        });
        assert!(trigger(&fx, &id).deleted.is_empty());
        assert_eq!(state(&fx, &id), RecordingState::Available);

        // Every speaker named, but the user chose to keep this recording.
        edit(&fx, &id, |m| {
            for s in &mut m.speakers {
                s.person_id = Some(PersonId::parse("p-a1a1a1").unwrap());
                s.assignment = Assignment::Confirmed;
            }
            m.recording.as_mut().unwrap().retention_override = Some(RetentionOverride::Keep);
        });
        assert!(trigger(&fx, &id).deleted.is_empty());
        // Without the override, the trigger after naming deletes.
        edit(&fx, &id, |m| {
            m.recording.as_mut().unwrap().retention_override = None;
        });
        assert_eq!(trigger(&fx, &id).deleted.len(), 1);
        assert_eq!(state(&fx, &id), RecordingState::Deleted);

        // Keep forever with a per-meeting "delete now".
        fx.config.retention = Retention::KeepForever;
        let other = import(&fx, "b.wav", 1, Handling::Copy, None);
        edit(&fx, &other, |m| {
            m.recording.as_mut().unwrap().retention_override = Some(RetentionOverride::DeleteNow);
        });
        let r = run(&fx, None, false);
        assert_eq!(r.deleted.len(), 1);
        assert_eq!(r.deleted[0].reason, DeleteReason::Override);
        assert_eq!(state(&fx, &other), RecordingState::Deleted);
    }

    /// "Can't tell" settles a speaker for `wait_until_named` only after
    /// [`retention::DISMISS_GRACE`]: a maintenance pass inside the Undo
    /// window keeps the recording, Undo returns it to waiting, and a pass
    /// after the grace with the dismissal still set deletes it.
    #[test]
    fn wait_until_named_counts_a_dismissal_after_its_grace() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        let ids: Vec<_> = fx
            .lib
            .load_meeting(&id)
            .unwrap()
            .speakers
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids.len(), 2);
        edit(&fx, &id, |m| {
            let s = m.speaker_mut(ids[0]).unwrap();
            s.person_id = Some(PersonId::parse("p-a1a1a1").unwrap());
            s.assignment = Assignment::Confirmed;
        });
        let set = |dismiss: bool| {
            let fence = ops::SpeakerFence::of(&fx.lib.load_meeting(&id).unwrap());
            ops::with_index(&fx.lib, |tx, index| {
                if dismiss {
                    ops::dismiss_review(tx, index, &id, ids[1], &fence)
                } else {
                    ops::restore_review(tx, index, &id, ids[1], &fence)
                }
            })
            .unwrap()
        };
        let at = |fx: &Fixture, after: TimeDelta| {
            let m = fx.lib.load_meeting(&id).unwrap();
            let dismissed = m.speaker(ids[1]).unwrap().review_dismissed_at;
            apply(
                &fx.lib,
                &fx.config,
                &fx.probe,
                &RetentionOptions {
                    now: Some(dismissed.unwrap_or_else(schema::now) + after),
                    ..RetentionOptions::default()
                },
            )
            .unwrap()
        };

        // The last unresolved speaker dismissed: within the grace, kept.
        assert!(set(true).changed);
        assert!(trigger(&fx, &id).deleted.is_empty());
        assert!(at(&fx, TimeDelta::minutes(5)).deleted.is_empty());
        assert_eq!(state(&fx, &id), RecordingState::Available);
        // Undo: waiting for a name again, however much later.
        assert!(set(false).changed);
        assert!(at(&fx, TimeDelta::hours(1)).deleted.is_empty());
        assert_eq!(state(&fx, &id), RecordingState::Available);
        // Dismissed again and left so: the pass after the grace deletes.
        set(true);
        assert_eq!(
            at(&fx, retention::DISMISS_GRACE).deleted.len(),
            1,
            "settled once the grace has passed"
        );
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
    }

    #[test]
    fn reference_files_are_never_deleted() {
        let mut fx = Fixture::new();
        let id = import(&fx, "ref.wav", 0, Handling::Reference, None);
        fx.config.retention = Retention::DeleteAfterDays { days: 0 };
        edit(&fx, &id, |m| {
            m.recording.as_mut().unwrap().retention_override = Some(RetentionOverride::DeleteNow);
        });
        let r = run(&fx, None, false);
        assert!(r.deleted.is_empty());
        assert!(fx.input.join("ref.wav").is_file());
        assert_eq!(state(&fx, &id), RecordingState::Available);
    }

    #[test]
    fn r39_fallback_ledger_keeps_recording_during_live_jobs_without_staged_audio() {
        use broscribe_core::queue::{ENRICH_KIND, PLAYBACK_KIND, REPROCESS_KIND};

        let mut fx = Fixture::new();
        let id = import(&fx, "legacy.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let sha = fx.lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
        let queue = Queue::open(fx.lib.root()).unwrap();
        let ledger =
            ledger::Store::library(fx.lib.root()).file(&ledger::Owner::Meeting(id.clone()));
        for (kind, key) in [
            (REPROCESS_KIND, id.to_string()),
            (PLAYBACK_KIND, ops::playback_cache_key(&id, &sha)),
            (ENRICH_KIND, id.to_string()),
        ] {
            let job = fx
                .lib
                .write(|tx| queue.enqueue(tx, kind, &key, serde_json::json!({ "meeting_id": id })))
                .unwrap();
            let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            fs::remove_file(&ledger).unwrap();
            let applied = run(&fx, None, false);
            assert!(applied.deleted.is_empty(), "{kind}: {applied:?}");
            assert!(audio(&fx, &id).is_file(), "{kind}");
            let shown = explain(
                &fx.lib,
                &fx.config,
                &fx.probe,
                Some(std::slice::from_ref(&id)),
                None,
                Locations::default(),
            )
            .unwrap();
            assert_eq!(
                shown.meetings[0].status().unwrap().verdict,
                Verdict::Keep(broscribe_core::retention::KeepReason::Legacy),
                "{kind}"
            );
            let (plan, _) = lifecycle::plan_recording_removal(
                &fx.probe,
                &lifecycle::stores(&fx.lib, None, None),
                &fx.lib.load_meeting(&id).unwrap(),
                (&fx.lib, &fx.lib.meeting_dir(&id).unwrap()),
            );
            assert!(
                plan.pending().unwrap().items.iter().any(|item| {
                    item.path == queue.job_dir(&job) && item.reason == Doubt::InUse
                })
            );
            lease.release(&fx.lib).unwrap();
            fs::remove_dir_all(queue.job_dir(&job)).unwrap();
        }
        // Under the pre-upgrade freeze, the Storage rule never deletes legacy recordings.
        assert!(run(&fx, None, false).deleted.is_empty());
        assert!(audio(&fx, &id).is_file());
    }

    #[test]
    fn r39_damaged_listed_job_without_staged_audio_is_pending_in_why() {
        let mut fx = Fixture::new();
        let id = import(&fx, "damaged.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let job = job_id_of(&id);
        let folder = Queue::open(fx.lib.root()).unwrap().job_dir(&job);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(broscribe_core::queue::JOB_JSON), b"{ damaged").unwrap();
        list_job(&fx, &id, &job);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let (in_use, pending) =
            ops::recording_retention(&fx.lib, &fx.probe, &fx.config, &meeting, None, None).unwrap();
        assert!(!in_use);
        assert!(
            pending
                .unwrap()
                .items
                .iter()
                .any(|item| item.path == folder)
        );
        assert!(run(&fx, None, false).deleted.is_empty());
        assert!(audio(&fx, &id).is_file());
    }

    #[test]
    fn live_jobs_keep_the_recording() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    broscribe_core::queue::REPROCESS_KIND,
                    id.as_str(),
                    serde_json::json!({ "meeting_id": id }),
                )
            })
            .unwrap();
        let r = run(&fx, None, false);
        assert!(r.deleted.is_empty());
        assert_eq!(r.kept_for_live_jobs, 1);
        let recorded = fx.lib.load_meeting(&id).unwrap().recording.unwrap().bytes;
        assert!(recorded > 0);
        assert_eq!(r.kept_for_live_jobs_bytes, recorded);
        assert!(audio(&fx, &id).is_file());

        // A finished job whose lease a live process still holds also counts.
        let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        lease
            .commit(&fx.lib, JobState::Done, |_, _| Ok(()))
            .unwrap();
        assert_eq!(run(&fx, None, false).kept_for_live_jobs, 1);
        lease.release(&fx.lib).unwrap();

        // Finished and released: deleted.
        let r = run(&fx, None, false);
        assert_eq!(r.deleted.len(), 1);
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
    }

    /// Part 7 probe: every job kind that names the meeting, in every holder
    /// state. A job that may still read the recording (queued, running,
    /// awaiting a confirmation retry, or still leased) keeps it in preview,
    /// explanation and deletion. Enrichment only counts while it has a
    /// live holder, and transcript-only jobs never count.
    #[test]
    fn every_job_kind_and_holder_state_decides_retention_one_way() {
        use broscribe_core::queue::{
            CONFIRM_KIND, ENRICH_KIND, IMPORT_KIND, MANIFEST_KIND, PLAYBACK_KIND, REPROCESS_KIND,
            TEMPLATE_KIND, TRANSLATE_KIND, VECTORS_KIND, request_vectors,
        };

        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let sha = fx.lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
        let queue = Queue::open(fx.lib.root()).unwrap();
        // The import's own finished job is not part of the matrix.
        let _ = fs::remove_dir_all(queue.job_dir(&JobId::for_key(IMPORT_KIND, &sha)));
        let meeting = serde_json::json!({ "meeting_id": id });
        let kinds: Vec<(&str, String, serde_json::Value)> = vec![
            (
                IMPORT_KIND,
                sha.clone(),
                serde_json::json!({ "sha256": sha }),
            ),
            (
                MANIFEST_KIND,
                sha.clone(),
                serde_json::json!({ "sha256": sha, "meeting_id": id }),
            ),
            (REPROCESS_KIND, id.to_string(), meeting.clone()),
            (VECTORS_KIND, id.to_string(), meeting.clone()),
            (
                PLAYBACK_KIND,
                broscribe_core::ops::playback_cache_key(&id, &sha),
                meeting.clone(),
            ),
            (CONFIRM_KIND, format!("{id}/p-0000aa"), meeting.clone()),
            (ENRICH_KIND, id.to_string(), meeting.clone()),
            (
                TEMPLATE_KIND,
                broscribe_core::queue::template_job_key(&id, "synthetic"),
                meeting.clone(),
            ),
            (
                TRANSLATE_KIND,
                broscribe_core::queue::translate_job_key(&id, "pt-BR"),
                meeting.clone(),
            ),
        ];
        for (kind, key, input) in kinds {
            let reads_audio = !matches!(
                kind,
                ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND | VECTORS_KIND
            );
            for holder in [
                "queued",
                "running",
                "done_held",
                "done",
                "failed",
                "terminal",
            ] {
                let job = fx
                    .lib
                    .write(|tx| {
                        if kind == VECTORS_KIND {
                            request_vectors(tx, &id, None)
                        } else {
                            queue.enqueue(tx, kind, &key, input.clone())
                        }
                    })
                    .unwrap();
                // Imports are listed when their meeting is saved.
                list_job(&fx, &id, &job);
                let lease = (holder != "queued")
                    .then(|| queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap());
                match (holder, &lease) {
                    ("done_held" | "done", Some(lease)) => lease
                        .commit(&fx.lib, JobState::Done, |_, _| Ok(()))
                        .unwrap(),
                    ("failed", Some(lease)) => lease.fail(&fx.lib, "synthetic").unwrap(),
                    ("terminal", Some(lease)) => lease.fail_terminal(&fx.lib, "synthetic").unwrap(),
                    _ => {}
                }
                let lease = match (holder, lease) {
                    ("done" | "failed" | "terminal", Some(lease)) => {
                        lease.release(&fx.lib).unwrap();
                        None
                    }
                    (_, lease) => lease,
                };
                let live = (reads_audio && matches!(holder, "queued" | "running" | "done_held"))
                    || (kind == CONFIRM_KIND && holder == "failed")
                    || (kind == ENRICH_KIND && matches!(holder, "running" | "done_held"));
                let case = format!("{kind} {holder}");
                let preview = run(&fx, None, true);
                assert_eq!(
                    preview.deleted.len(),
                    usize::from(!live),
                    "{case}: {preview:?}"
                );
                assert_eq!(preview.kept_for_live_jobs, usize::from(live), "{case}");
                let shown = explain(
                    &fx.lib,
                    &fx.config,
                    &fx.probe,
                    Some(std::slice::from_ref(&id)),
                    None,
                    Locations::default(),
                )
                .unwrap();
                assert_eq!(
                    shown.meetings[0].live_jobs,
                    if live { vec![job.clone()] } else { Vec::new() },
                    "{case}"
                );
                if live {
                    // The deletion itself agrees with its preview.
                    let applied = trigger(&fx, &id);
                    assert!(applied.deleted.is_empty(), "{case}");
                    assert!(audio(&fx, &id).is_file(), "{case}");
                }
                if let Some(lease) = lease {
                    lease.release(&fx.lib).unwrap();
                }
                fs::remove_dir_all(queue.job_dir(&job)).unwrap();
            }
        }
        let applied = trigger(&fx, &id);
        assert_eq!(applied.deleted.len(), 1);
        assert!(!audio(&fx, &id).exists());
    }

    #[test]
    fn delete_after_days_sets_the_date_then_deletes_when_due() {
        let mut fx = Fixture::new();
        let old = import(
            &fx,
            "old.wav",
            0,
            Handling::Copy,
            Some("2026-01-05T10:00:00-03:00"),
        );
        let recent = import(
            &fx,
            "new.wav",
            1,
            Handling::Copy,
            Some("2026-11-10T10:00:00-03:00"),
        );
        fx.config.retention = Retention::DeleteAfterDays { days: 30 };
        let now = DateTime::parse_from_rfc3339("2026-11-14T12:00:00-03:00").unwrap();
        let opts = RetentionOptions {
            now: Some(now),
            ..RetentionOptions::default()
        };
        let r = apply(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(r.deleted.len(), 1);
        assert_eq!(r.deleted[0].meeting_id, old);
        assert_eq!(r.deleted[0].reason, DeleteReason::AfterDays);
        assert_eq!(r.due_dates_updated, 1);
        let rec = fx.lib.load_meeting(&recent).unwrap().recording.unwrap();
        assert_eq!(
            rec.delete_after,
            Some(DateTime::parse_from_rfc3339("2026-12-10T10:00:00-03:00").unwrap())
        );
        assert_eq!(rec.state, RecordingState::Available);
        let md = fs::read_to_string(fx.lib.meeting_dir(&recent).unwrap().join(paths::MEETING_MD))
            .unwrap();
        assert!(md.contains("delete_after"), "{md}");
        // Nothing changes on a second run.
        let r = apply(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert!(r.deleted.is_empty());
        assert_eq!(r.due_dates_updated, 0);

        // Back to keep forever: the date is cleared.
        fx.config.retention = Retention::KeepForever;
        let r = apply(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(r.due_dates_updated, 1);
        assert_eq!(
            fx.lib
                .load_meeting(&recent)
                .unwrap()
                .recording
                .unwrap()
                .delete_after,
            None
        );
    }

    #[test]
    fn enrollment_kept_when_the_policy_switches_during_the_pass() {
        let fx = Fixture::new();
        let data = fx.input.join("data");
        let mut config = Config::default();
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        config.save(&data).unwrap();
        let person = broscribe_core::schema::Person::new(fx.lib.new_person_id(), "Ari Example");
        fx.lib.write(|tx| tx.save_person(&person)).unwrap();
        let dir = fx.lib.person_dir(&person.id).join("enrollment");
        fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("synthetic.wav");
        fs::write(&wav, b"synthetic").unwrap();
        save_enrollment_print(&fx, &person.id);
        // The user switches to keep forever after the scan found it due.
        let switch = data.clone();
        BEFORE_ENROLLMENT_LOCK.set(Some(Box::new(move || {
            let mut c = Config::load(&switch).unwrap();
            c.retention = Retention::KeepForever;
            c.save(&switch).unwrap();
        })));
        let r = apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default()).unwrap();
        assert_eq!(r.enrollment_files_removed, 0);
        assert!(wav.exists());
    }

    /// A real pass reports what its deleting scan under the library lock
    /// found: a profile that stopped loading after the first scan keeps its
    /// reading and is counted, rather than the first scan's count staying.
    #[test]
    fn enrollment_reports_the_locked_scan_when_a_profile_changes_between_scans() {
        let mut fx = Fixture::new();
        let (folder, wav) = person_with_kept_reading(&mut fx);
        let profile = folder.join(paths::PERSON_MD);
        BEFORE_ENROLLMENT_LOCK.set(Some(Box::new(move || {
            fs::write(&profile, b"\xff\xfe not a profile").unwrap();
        })));
        let real = run(&fx, None, false);
        assert!(
            BEFORE_ENROLLMENT_LOCK.take().is_none(),
            "the lock was taken"
        );
        assert_eq!(real.enrollment_files_removed, 0);
        assert_eq!(real.unreadable_people, 1);
        assert!(wav.is_file());
    }

    /// `explain` gives the core's verdict with the shown speakers holding a
    /// `wait_until_named` recording and the jobs holding one back, and
    /// changes nothing on the way.
    #[test]
    fn explain_names_blocking_speakers_and_live_jobs_without_changing_anything() {
        use broscribe_core::retention::KeepReason;
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        let before = fx.lib.load_meeting(&id).unwrap();
        let read = |fx: &Fixture| {
            let only = std::slice::from_ref(&id);
            let mut e = explain(
                &fx.lib,
                &fx.config,
                &fx.probe,
                Some(only),
                None,
                Locations::default(),
            )
            .unwrap();
            assert_eq!(e.meetings.len(), 1);
            e.meetings.remove(0)
        };

        let waiting = read(&fx);
        assert_eq!(
            waiting.status().unwrap().verdict,
            Verdict::Keep(KeepReason::WaitingForNames)
        );
        assert!(waiting.live_jobs.is_empty());
        assert!(!waiting.status().unwrap().blocking_speakers.is_empty());
        for b in &waiting.status().unwrap().blocking_speakers {
            let s = before
                .speaker(b.speaker_id)
                .expect("a speaker of the meeting");
            assert!(s.named_person().is_none());
            assert!(b.dismissed_at.is_none());
        }

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    broscribe_core::queue::REPROCESS_KIND,
                    id.as_str(),
                    serde_json::json!({ "meeting_id": id }),
                )
            })
            .unwrap();
        let held = read(&fx);
        assert_eq!(
            held.status().unwrap().verdict,
            Verdict::Keep(KeepReason::LiveJobs)
        );
        assert_eq!(held.live_jobs, vec![job.clone()]);
        assert!(held.status().unwrap().blocking_speakers.is_empty());

        assert_eq!(fx.lib.load_meeting(&id).unwrap(), before);
        assert!(audio(&fx, &id).is_file());
        assert_eq!(queue.get(&job).unwrap().state, JobState::Queued);
    }

    /// A settled job of meeting `id` (listed in its ledger) holding a
    /// staged copy and a move journal that does not read: the copy may be
    /// the only one of an original, so a removal of the recording is
    /// pending on it.
    fn only_copy_job(fx: &Fixture, id: &MeetingId) -> PathBuf {
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                let job = queue.enqueue(
                    tx,
                    broscribe_core::queue::REPROCESS_KIND,
                    id.as_str(),
                    serde_json::json!({ "meeting_id": id }),
                )?;
                queue.set_state(tx, &job, JobState::Done, None)?;
                Ok(job)
            })
            .unwrap();
        let dir = queue.job_dir(&job);
        fs::write(dir.join("audio.wav"), b"synthetic").unwrap();
        fs::write(dir.join(broscribe_core::queue::MOVE_JOURNAL), b"{ torn").unwrap();
        dir
    }

    fn job_id_of(id: &MeetingId) -> JobId {
        JobId::for_key(broscribe_core::queue::REPROCESS_KIND, id.as_str())
    }

    /// Runs retention with a journal root (the data folder's journals).
    fn run_with(
        fx: &Fixture,
        cache: Option<&Path>,
        journal: Option<&Path>,
        dry_run: bool,
    ) -> RetentionReport {
        apply(
            &fx.lib,
            &fx.config,
            &fx.probe,
            &RetentionOptions {
                dry_run,
                cache_dir: cache.map(Path::to_path_buf),
                journal_root: journal.map(Path::to_path_buf),
                ..RetentionOptions::default()
            },
        )
        .unwrap()
    }

    /// The imported meeting as a saved recording of `session`.
    fn as_recording(fx: &Fixture, id: &MeetingId, session: &str) {
        edit(fx, id, |m| {
            m.source = broscribe_core::schema::Source::Recording;
            m.source_id = Some(format!("recording:{session}"));
        });
        let path = audio(fx, id);
        let file_id = cleanup::FileIdentity::from_file(&fs::File::open(&path).unwrap()).unwrap();
        let mark = ledger::full_file_mark(&path).unwrap();
        ledger::Store::library(fx.lib.root())
            .record_owned_mark(
                &ledger::Owner::Meeting(id.clone()),
                &path,
                ledger::Kind::Recording,
                mark,
                file_id,
            )
            .unwrap();
    }

    fn journal(root: &Path, lib: &Library, id: &MeetingId, session: &str, state: &str) -> PathBuf {
        let dir = root.join(session);
        fs::create_dir_all(dir.join("mic")).unwrap();
        let chunk = dir.join("mic").join("000000.f32");
        fs::write(&chunk, [0u8; 64]).unwrap();
        let mark = broscribe_core::ledger::file_mark(&chunk).unwrap();
        let file_id = cleanup::file_identity(&fs::File::open(&chunk).unwrap()).unwrap();
        fs::write(
            dir.join(broscribe_core::lifecycle::SESSION_MANIFEST),
            serde_json::json!({
                "version": broscribe_core::lifecycle::SESSION_MANIFEST_VERSION, "session_id": session, "state": state, "owner_pid": 1,
                "started_at": lib.load_meeting(id).unwrap().started_at,
                "meta": { "library_root": lib.root().canonicalize().unwrap() },
                "mic": { "chunks": [{ "seq": 0, "owned": true, "mark": mark, "file_id": file_id }] },
            })
            .to_string(),
        )
        .unwrap();
        dir
    }

    /// R20A-1: the stopped capture journal of a saved recording holds its raw
    /// audio; retention takes it with the recording. A journal still
    /// recording keeps the removal pending; nothing is reported deleted
    /// while it remains.
    #[test]
    fn retention_takes_the_stopped_journal_and_waits_for_a_live_one() {
        let mut fx = Fixture::new();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let root = fx._tmp.path().join("journal");
        let session = "s-20261116-100000-abcd";
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        as_recording(&fx, &id, session);
        let live = journal(&root, &fx.lib, &id, session, "recording");
        // As capture and the record job's publication list it.
        let journals = ledger::Store::journal(&root, fx.lib.root());
        journals
            .record(
                &ledger::Owner::Session(session.into()),
                &live,
                ledger::Kind::Journal,
            )
            .unwrap();
        journals.adopt(session, &id).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| {
                let job = queue.enqueue(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({"session_id": session, "journal_dir": live}),
                )?;
                queue.set_state(tx, &job, JobState::Done, None)
            })
            .unwrap();
        let preview = run_with(&fx, None, Some(&root), true);
        assert_eq!(preview.pending[0].target, Target::Recording(id.clone()));
        assert!(cleanup::pending_entries(fx.lib.root()).unwrap().is_empty());
        let r = run_with(&fx, None, Some(&root), false);
        assert!(r.deleted.is_empty(), "{r:?}");
        assert_eq!(r.pending[0].items[0].path, live);
        assert_eq!(r.pending[0].items[0].reason, Doubt::RecordingInUse);
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert!(audio(&fx, &id).exists());
        journal(&root, &fx.lib, &id, session, "stopped");
        assert!(run_with(&fx, None, Some(&root), false).deleted.is_empty());
        let target = Target::Recording(id.clone());
        assert!(matches!(
            retry(
                &fx,
                &target,
                Locations {
                    journal_root: Some(&root),
                    cache_dir: None
                }
            ),
            RetryOutcome::Deleted
        ));
        assert!(!live.exists(), "the raw audio went too");
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
        assert!(
            cleanup::pending_entry(fx.lib.root(), &Target::Recording(id))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_unreadable_cleanup_list_blocks_even_proven_retention() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let list = fx.lib.root().join(cleanup::PENDING_FILE);
        fs::write(&list, "damaged list").unwrap();

        let error =
            apply(&fx.lib, &fx.config, &fx.probe, &RetentionOptions::default()).unwrap_err();
        assert_eq!(error.code(), "schema");
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert!(audio(&fx, &id).is_file());
        assert_eq!(fs::read_to_string(list).unwrap(), "damaged list");
    }

    #[test]
    #[cfg(unix)]
    fn r43_retention_keeps_audio_when_a_meeting_folder_cannot_be_traversed() {
        use std::os::unix::fs::PermissionsExt;

        let mut fx = Fixture::new();
        let stuck = import(&fx, "a.wav", 0, Handling::Copy, None);
        let other = import(&fx, "b.wav", 1, Handling::Copy, None);
        let dir = fx.lib.meeting_dir(&stuck).unwrap();
        let stuck_audio = audio(&fx, &stuck);
        let other_audio = audio(&fx, &other);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o600)).unwrap();
        let scoped = apply_to(
            &fx.lib,
            &fx.config,
            &fx.probe,
            None,
            std::slice::from_ref(&stuck),
        );
        // A missing index must still let the pass report the pending audio.
        fs::remove_file(Index::path(fx.lib.root())).unwrap();
        let whole = apply(&fx.lib, &fx.config, &fx.probe, &RetentionOptions::default());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        let whole = whole.unwrap();
        // The unreadable folder keeps its own audio pending while unrelated healthy
        // meetings proceed (the one-time kept-list scan already completed).
        assert_eq!(whole.deleted.len(), 1, "{whole:?}");
        assert_eq!(whole.deleted[0].meeting_id, other);
        assert!(!other_audio.exists());
        assert!(stuck_audio.exists());
        let scoped = scoped.unwrap();
        assert!(scoped.deleted.is_empty());
        assert_eq!(scoped.pending.len(), 1);
        assert_eq!(scoped.pending[0].target, Target::Recording(stuck.clone()));
        assert_eq!(whole.pending.len(), 1);
        assert_eq!(whole.pending[0].target, Target::Recording(stuck.clone()));
        for entry in scoped.pending.iter().chain(&whole.pending) {
            assert_eq!(entry.items[0].path, dir);
            assert_eq!(entry.items[0].reason, Doubt::RestoreMeeting);
        }
        assert!(matches!(
            retry_recording(&fx, &stuck),
            RetryOutcome::Deleted
        ));
        assert!(!stuck_audio.exists());
    }

    #[test]
    fn r21a_retention_reports_a_busy_writer_as_retryable() {
        use broscribe_core::lock::LibraryLock;
        use std::time::Duration;

        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let guard = LibraryLock::acquire(fx.lib.root(), Duration::ZERO).unwrap();
        let lib = fx.lib.clone().with_lock_wait(Duration::ZERO);
        let result = apply_to(&lib, &fx.config, &fx.probe, None, std::slice::from_ref(&id));
        drop(guard);

        assert_eq!(result.unwrap_err().code(), "library_busy");
        assert!(audio(&fx, &id).exists());
        assert_eq!(trigger(&fx, &id).deleted.len(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn r25_recording_removal_accepts_a_symlinked_library_root() {
        for delete_now in [true, false] {
            let mut fx = Fixture::new();
            let id = import(&fx, "linked.wav", 0, Handling::Copy, None);
            let owned = audio(&fx, &id);
            let link = fx._tmp.path().join("linked-library");
            std::os::unix::fs::symlink(fx.lib.root(), &link).unwrap();
            fx.lib = Library::open_existing(link).unwrap();
            if !delete_now {
                fx.config.retention = Retention::DeleteImmediately {
                    wait_until_named: false,
                };
            }
            let report = apply(
                &fx.lib,
                &fx.config,
                &fx.probe,
                &RetentionOptions {
                    delete_now,
                    meetings: delete_now.then_some(vec![id.clone()]),
                    ..RetentionOptions::default()
                },
            )
            .unwrap();
            assert!(report.pending.is_empty(), "{report:?}");
            assert_eq!(state(&fx, &id), RecordingState::Deleted);
            assert!(!owned.exists());
        }
    }

    #[test]
    #[cfg(unix)]
    fn r21a_retention_refuses_an_owned_path_with_a_linked_parent() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        let dir = fx.lib.meeting_dir(&id).unwrap();
        let inside = dir.join("inside");
        fs::create_dir(&inside).unwrap();
        let link = inside.join("nested");
        let outside = fx._tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let saved = outside.join("a.wav");
        fs::rename(audio(&fx, &id), &saved).unwrap();
        edit(&fx, &id, |m| {
            m.recording.as_mut().unwrap().path = "inside/nested/a.wav".into();
        });
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };

        // The file the record now names was not placed there by BroScribe
        // (the ledger lists `audio.wav`): it is never removed, and the
        // result says it stays.
        let preview = run(&fx, None, true);
        let applied = trigger(&fx, &id);
        assert!(saved.is_file());
        assert_eq!(state(&fx, &id), RecordingState::Available);
        for report in [preview, applied] {
            assert!(report.pending.is_empty(), "{report:?}");
            assert_eq!(
                report.deleted[0].left_in_place,
                [cleanup::LeftItem {
                    path: link.join("a.wav"),
                    reason: cleanup::Left::Unlisted,
                }]
            );
        }
    }

    /// An unwritable meeting folder blocks the record update before unlinking.
    #[test]
    #[cfg(unix)]
    fn an_unwritable_meeting_folder_leaves_the_recording_available_and_pending() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let file = audio(&fx, &id);
        let dir = file.parent().unwrap().to_owned();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let r = run(&fx, None, false);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(r.deleted.is_empty(), "{r:?}");
        let entry = &r.pending[0];
        assert_eq!(entry.items[0].path, dir.join("meeting.json"));
        assert_eq!(entry.items[0].reason, Doubt::NotUpdated);
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert!(file.exists());
        assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Deleted));
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
    }

    /// R20A-2 (enrollment): a kept reading that cannot be removed after
    /// another already went: the count says what went, the rest is pending
    /// with its reason, never "left alone". (An immutable file: macOS.)
    #[test]
    #[cfg(target_os = "macos")]
    fn an_enrollment_unlink_failure_reports_what_went_and_what_is_pending() {
        let mut fx = Fixture::new();
        let (folder, second) = person_with_kept_reading(&mut fx);
        let first = folder.join("enrollment/a.wav");
        fs::write(&first, b"synthetic").unwrap();
        let flags = |flag: &str| {
            let status = std::process::Command::new("chflags")
                .arg(flag)
                .arg(&second)
                .status()
                .unwrap();
            assert!(status.success());
        };
        flags("uchg");
        let r = run(&fx, None, false);
        flags("nouchg");
        assert_eq!(r.enrollment_files_removed, 1, "{r:?}");
        assert!(!first.exists());
        let entry = r
            .pending
            .iter()
            .find(|e| matches!(e.target, Target::Readings(_)))
            .unwrap();
        assert_eq!(entry.items[0].path, second);
        assert_eq!(entry.items[0].reason, Doubt::NotRemoved);
        assert!(second.exists());
        assert!(matches!(
            retry(&fx, &entry.target, Locations::default()),
            RetryOutcome::Deleted
        ));
        assert!(cleanup::pending_entries(fx.lib.root()).unwrap().is_empty());
        assert!(!second.exists());
    }

    /// R20A-4: Explain renders the same plan as the dry run and the apply,
    /// with the real cache: an unusable playback cache folder makes all
    /// three say the removal is pending (it used to say "delete" in
    /// Explain).
    #[test]
    #[cfg(unix)]
    fn explain_dry_run_and_apply_agree_on_an_unusable_cache() {
        use std::os::unix::fs::PermissionsExt;
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let cache = fx._tmp.path().join("cache");
        let playback = cache.join(PLAYBACK_CACHE_DIR);
        fs::create_dir_all(&playback).unwrap();
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let sha = meeting.recording.unwrap().sha256;
        let cached = ops::playback_cache_candidate(&cache, meeting.started_at, &sha, 1).unwrap();
        fs::write(&cached, b"synthetic").unwrap();
        list_cache(&fx, &cache, &id, &cached);
        fs::set_permissions(&playback, fs::Permissions::from_mode(0o000)).unwrap();
        let explained = explain(
            &fx.lib,
            &fx.config,
            &fx.probe,
            None,
            None,
            Locations {
                cache_dir: Some(&cache),
                journal_root: None,
            },
        )
        .unwrap();
        let planned = run(&fx, Some(&cache), true);
        let applied = run(&fx, Some(&cache), false);
        fs::set_permissions(&playback, fs::Permissions::from_mode(0o700)).unwrap();
        let Explained::CannotInspect(shown) = &explained.meetings[0].verdict else {
            panic!("{explained:?}");
        };
        assert_eq!(shown.pending.items[0].path, cached);
        assert_eq!(planned.pending[0].items, shown.pending.items);
        assert_eq!(applied.pending[0].items, shown.pending.items);
        assert!(planned.deleted.is_empty() && applied.deleted.is_empty());
        assert_eq!(state(&fx, &id), RecordingState::Available);
    }

    /// Keep settles an untouched pending recording. A complete meeting
    /// deletion also removes the recording's entry.
    #[test]
    fn a_pending_entry_goes_only_when_its_meeting_is_decided() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let bad = only_copy_job(&fx, &id);
        let target = Target::Recording(id.clone());
        run(&fx, None, false);
        assert!(
            cleanup::pending_entry(fx.lib.root(), &target)
                .unwrap()
                .is_some()
        );
        // Kept by the person: decided, nothing to remove; the entry goes.
        ops::set_recording_keep(&fx.lib, fx._tmp.path(), &id, true, None).unwrap();
        assert!(
            cleanup::pending_entry(fx.lib.root(), &target)
                .unwrap()
                .is_none()
        );
        assert!(run(&fx, None, false).deleted.is_empty());
        // Pending again; then the whole meeting goes: so does the entry.
        edit(&fx, &id, |m| {
            m.recording.as_mut().unwrap().retention_override = None
        });
        run(&fx, None, false);
        assert!(
            cleanup::pending_entry(fx.lib.root(), &target)
                .unwrap()
                .is_some()
        );
        fs::rename(&bad, fx._tmp.path().join("kept-job")).unwrap();
        let opts = broscribe_core::lifecycle::DeleteOptions {
            journal_root: fx._tmp.path().join("journal"),
            cache_dir: None,
        };
        let report =
            broscribe_core::lifecycle::delete_meeting(&fx.lib, &fx.probe, &opts, &id).unwrap();
        assert_eq!(
            report.state,
            broscribe_core::lifecycle::DeleteState::Deleted
        );
        assert!(
            cleanup::pending_entry(fx.lib.root(), &target)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_unreadable_queue_record_is_counted_and_left_alone() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        let bad = queue.job_dir(&job_id_of(&id));
        fs::create_dir_all(&bad).unwrap();
        fs::write(bad.join(broscribe_core::queue::JOB_JSON), b"{ not json").unwrap();
        fs::write(bad.join("audio.wav"), b"synthetic").unwrap();

        // No ledger of the meeting lists it: it neither blocks the
        // recording's removal nor is touched by it.
        let planned = run(&fx, None, true);
        assert_eq!(planned.unreadable_jobs, 1);
        assert_eq!(planned.deleted.len(), 1);
        let applied = run(&fx, None, false);
        assert_eq!(applied.unreadable_jobs, 1);
        assert_eq!(applied.deleted.len(), 1);
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
        assert!(
            bad.join("audio.wav").is_file(),
            "unknown owner: never removed"
        );
        assert!(bad.join(broscribe_core::queue::JOB_JSON).is_file());
    }

    /// A job record that cannot be read: only a folder the meeting's
    /// ledger lists is the meeting's. One that this version cannot read
    /// (a newer version's state) keeps the recording's removal pending on
    /// it; moved out of the library, the next run deletes the recording.
    /// Folders no ledger of the meeting lists neither block nor are touched.
    #[test]
    fn r35_only_a_listed_unreadable_job_folder_keeps_the_removal_pending() {
        let mut fx = Fixture::new();
        let id = import(&fx, "a.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        let record = |job: &JobId, bytes: &[u8]| {
            let dir = queue.job_dir(job);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(broscribe_core::queue::JOB_JSON), bytes).unwrap();
            fs::write(dir.join("audio.wav"), b"synthetic").unwrap();
            dir
        };
        let newer = |meeting: &str| {
            let job = JobId::for_key(broscribe_core::queue::REPROCESS_KIND, meeting);
            let bytes = serde_json::json!({
                "id": job, "kind": broscribe_core::queue::REPROCESS_KIND, "key": meeting,
                "input": { "meeting_id": meeting }, "state": "paused",
            })
            .to_string();
            (job, bytes)
        };
        let torn = JobId::parse("j-00000000000000aa").unwrap();
        let torn_dir = record(&torn, b"{ torn");
        let (mine, bytes) = newer(id.as_str());
        let mine_dir = record(&mine, bytes.as_bytes());
        list_job(&fx, &id, &mine);
        let (theirs, bytes) = newer("m-0000ff");
        let theirs_dir = record(&theirs, bytes.as_bytes());

        let planned = run(&fx, None, true);
        assert_eq!(planned.unreadable_jobs, 3);
        assert!(planned.deleted.is_empty());
        let entry = &planned.pending[0];
        let listed: Vec<_> = entry.items.iter().map(|i| (&i.path, i.reason)).collect();
        assert_eq!(listed, [(&mine_dir, Doubt::Damaged)]);
        let applied = run(&fx, None, false);
        assert!(applied.deleted.is_empty(), "{applied:?}");
        assert_eq!(applied.pending[0].items, entry.items);
        assert_eq!(state(&fx, &id), RecordingState::Available);
        for dir in [&torn_dir, &mine_dir, &theirs_dir] {
            assert!(dir.join("audio.wav").is_file(), "nothing removed");
        }
        fs::rename(&mine_dir, fx._tmp.path().join("kept-outside")).unwrap();
        assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Deleted));
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
        for dir in [&torn_dir, &theirs_dir] {
            assert!(dir.join("audio.wav").is_file(), "never touched");
        }
    }

    /// The source check of `broscribe_core::cleanup` on this crate's
    /// deletion, retention, discard and cleanup paths: each function that
    /// decides what is removed, kept or reported asks the file system only
    /// with questions that tell "absent" from "could not look".
    #[test]
    fn pipeline_cleanup_paths_ask_only_through_the_cleanup_helpers() {
        let mut found = Vec::new();
        for (file, source, regions) in [
            (
                "retention.rs",
                include_str!("retention.rs"),
                &[
                    "fn apply_with(",
                    "fn candidates(",
                    "fn plan_meeting(",
                    "fn commit_locked(",
                    "fn plan_target(",
                    "fn commit_meeting(",
                    "pub fn retry_pending(",
                    "fn render_preview(",
                    "fn render_commit(",
                    "pub fn explain_delete_now(",
                    "fn remove_enrollments(",
                    "fn plan_readings(",
                    "fn enrollment_readings(",
                    "pub fn explain(",
                    "fn is_live(",
                ][..],
            ),
            (
                "import.rs",
                include_str!("import.rs"),
                &[
                    "fn setup_import_abandoned(",
                    "pub(crate) fn setup_import_discarded(",
                    "fn discard_setup_imports_where(",
                    "fn discard_setup_import(",
                    "fn finish_source(",
                ][..],
            ),
            (
                "batch.rs",
                include_str!("batch.rs"),
                &["    fn cleanup(&self"][..],
            ),
            (
                "reprocess.rs",
                include_str!("reprocess.rs"),
                &["fn audio_available("][..],
            ),
            (
                "worker.rs",
                include_str!("worker.rs"),
                &["fn confirmation_meeting(", "fn line_confirmation_meeting("][..],
            ),
        ] {
            found.extend(broscribe_core::cleanup::unchecked_inspections(
                file, source, regions,
            ));
        }
        assert!(found.is_empty(), "{found:#?}");
    }

    /// One unlink path: retention never unlinks a file itself; every
    /// recording and kept reading goes through `cleanup::remove`. A
    /// violation planted in real production code (past a test-only item)
    /// is found.
    #[test]
    fn retention_unlinks_only_through_the_one_removal() {
        let source = include_str!("retention.rs");
        let found = cleanup::unlinks_outside_remove("retention.rs", source, &[]);
        assert!(found.is_empty(), "{found:#?}");
        for region in [
            "fn plan_readings(",
            "fn plan_meeting(",
            "fn commit_meeting(",
            "fn remove_enrollments(",
        ] {
            let planted = cleanup::planted(source, region, "        fs::remove_file(&path)?;");
            let found = cleanup::unlinks_outside_remove("retention.rs", &planted, &[]);
            assert_eq!(found.len(), 1, "{region}: {found:#?}");
            let found = cleanup::unchecked_inspections(
                "retention.rs",
                &cleanup::planted(source, region, "        let _ = path.exists();"),
                &[region],
            );
            assert!(!found.is_empty(), "{region}");
        }
    }

    #[test]
    fn r47_one_unreadable_record_creates_one_request_and_resumes_on_next_pass() {
        let mut fx = Fixture::new();
        let ids: Vec<_> = (0..4)
            .map(|i| {
                let file = fx.wav(
                    &format!("r{i}.wav"),
                    &[(Some(0), 2.0 + i as f64 * 0.1), (Some(1), 2.0)],
                );
                import_file(
                    &fx.env(),
                    &mut models(),
                    &file,
                    &ImportOptions {
                        handling: Some(Handling::Copy),
                        ..ImportOptions::default()
                    },
                )
                .unwrap()
                .meeting_id
            })
            .collect();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let bad = fx
            .lib
            .meeting_dir(&ids[3])
            .unwrap()
            .join(paths::MEETING_JSON);
        let good = fs::read(&bad).unwrap();
        fs::write(&bad, b"{ not json").unwrap();

        let pass1 = run(&fx, None, false);
        assert_eq!(pass1.deleted.len(), 3, "{pass1:?}");
        let stored = cleanup::pending_entries(fx.lib.root()).unwrap();
        assert_eq!(
            stored.len(),
            1,
            "only one request for the unreadable record: {stored:?}"
        );
        assert_eq!(stored[0].target, Target::Recording(ids[3].clone()));

        fs::write(&bad, &good).unwrap();
        let pass2 = run(&fx, None, false);
        assert_eq!(pass2.deleted.len(), 1, "{pass2:?}");
        assert!(cleanup::pending_entries(fx.lib.root()).unwrap().is_empty());
        assert!(ids.iter().all(|id| !audio(&fx, id).exists()));
    }

    #[test]
    fn r47_retention_proceeds_for_unrelated_meetings_with_damaged_ledger() {
        let mut fx = Fixture::new();
        let ids: Vec<_> = (0..3)
            .map(|i| import(&fx, &format!("d{i}.wav"), i, Handling::Copy, None))
            .collect();
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let store = ledger::Store::library(fx.lib.root());
        let bad_ledger = store.file(&ledger::Owner::Meeting(ids[2].clone()));
        fs::write(&bad_ledger, b"{ damaged").unwrap();

        let pass = run(&fx, None, false);
        assert_eq!(pass.deleted.len(), 2, "{pass:?}");
        assert!(!audio(&fx, &ids[0]).exists());
        assert!(!audio(&fx, &ids[1]).exists());
        assert!(audio(&fx, &ids[2]).exists());
    }

    #[test]
    fn r65_storage_and_delete_recording_refuse_duplicate_canonical_folders() {
        let mut fx = Fixture::new();
        let id = import(&fx, "current.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let dir = fx.lib.meeting_dir(&id).unwrap();
        let audio = audio(&fx, &id);
        let name = dir.file_name().unwrap().to_str().unwrap();
        let (stem, hex) = name.rsplit_once('-').unwrap();
        let restored = dir.with_file_name(format!("{stem}-zzz-restored-{hex}"));
        fs::create_dir(&restored).unwrap();
        let record = dir.join("meeting.json");
        let canonical_bytes = fs::read(&record).unwrap();
        fs::copy(&record, restored.join("meeting.json")).unwrap();
        let restored_audio = restored.join(audio.file_name().unwrap());
        let audio_bytes = fs::read(&audio).unwrap();
        fs::copy(&audio, &restored_audio).unwrap();

        let data = fx.input.join("data");
        fx.config.save(&data).unwrap();
        let (explained, removal) = explain_delete_now(
            &fx.lib,
            &fx.config,
            &fx.probe,
            fx.lib.load_meeting_at(&dir).unwrap(),
            Locations::default(),
        )
        .unwrap();
        assert!(matches!(explained.verdict, Explained::CannotInspect(_)));
        assert!(removal.is_none());

        for (dry_run, delete_now) in [(false, false), (true, false), (true, true), (false, true)] {
            let opts = RetentionOptions {
                dry_run,
                delete_now,
                meetings: (dry_run || delete_now).then(|| vec![id.clone()]),
                ..Default::default()
            };
            let result = apply_current(&fx.lib, &data, &fx.probe, &opts);
            assert_eq!(fs::read(&audio).unwrap(), audio_bytes);
            assert_eq!(fs::read(&restored_audio).unwrap(), audio_bytes);
            assert_eq!(fs::read(&record).unwrap(), canonical_bytes);
            assert_eq!(
                fs::read(restored.join("meeting.json")).unwrap(),
                canonical_bytes
            );
            let report = result.unwrap();
            assert!(report.deleted.is_empty(), "{report:?}");
            assert_eq!(report.pending.len(), 1, "{report:?}");
            assert_eq!(report.pending[0].items.len(), 2, "{report:?}");
            assert!(
                report.pending[0]
                    .items
                    .iter()
                    .all(|item| item.reason == Doubt::DuplicateMeeting),
                "{report:?}"
            );
        }
    }

    #[test]
    fn r57_storage_rule_ignores_legacy_recordings_and_deletes_current_version() {
        let mut fx = Fixture::new();
        let legacy = import(&fx, "legacy.wav", 0, Handling::Copy, None);
        let current = import(&fx, "current.wav", 1, Handling::Copy, None);

        // Simulate legacy provenance by removing the current-version ledger and
        // migration marker so the meeting is pre-upgrade.
        let store = ledger::Store::library(fx.lib.root());
        fs::remove_file(store.file(&ledger::Owner::Meeting(legacy.clone()))).unwrap();
        let _ = fs::remove_file(fx.lib.root().join(".ledger/.migrated"));
        fx.lib.write(|_| Ok(())).unwrap(); // migrates legacy ledger with legacy: true

        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };

        let explained = explain(
            &fx.lib,
            &fx.config,
            &fx.probe,
            None,
            None,
            Locations::default(),
        )
        .unwrap();
        let legacy_status = explained
            .meetings
            .iter()
            .find(|m| m.meeting_id == legacy)
            .unwrap()
            .status()
            .unwrap();
        assert_eq!(
            legacy_status.verdict,
            Verdict::Keep(broscribe_core::retention::KeepReason::Legacy)
        );

        let preview = run(&fx, None, true);
        assert_eq!(preview.deleted.len(), 1, "{preview:?}");
        assert_eq!(preview.deleted[0].meeting_id, current);

        let applied = run(&fx, None, false);
        assert_eq!(applied.deleted.len(), 1, "{applied:?}");
        assert_eq!(applied.deleted[0].meeting_id, current);
        assert!(!audio(&fx, &current).exists());
        assert!(
            audio(&fx, &legacy).is_file(),
            "Storage rule must never delete legacy audio"
        );

        // Explicit Delete recording (delete-now) also keeps legacy audio and reports Left::LegacyAudio.
        let opts = RetentionOptions {
            meetings: Some(vec![legacy.clone()]),
            delete_now: true,
            ..RetentionOptions::default()
        };
        let delete_now = apply(&fx.lib, &fx.config, &fx.probe, &opts).unwrap();
        assert_eq!(delete_now.deleted.len(), 1, "{delete_now:?}");
        assert_eq!(
            delete_now.deleted[0].recording_outcome,
            RecordingOutcome::LeftInPlace
        );
        assert!(
            delete_now.deleted[0]
                .left_in_place
                .iter()
                .any(|item| item.path == audio(&fx, &legacy)
                    && item.reason == cleanup::Left::LegacyAudio),
            "{delete_now:?}"
        );
        assert!(audio(&fx, &legacy).is_file());
        assert_eq!(
            fx.lib
                .load_meeting(&legacy)
                .unwrap()
                .recording
                .unwrap()
                .retention_override,
            None,
            "legacy recording must not get a bogus Keep override"
        );
    }

    fn immediate_retention_fixture() -> (Fixture, PathBuf, MeetingId) {
        let mut fx = Fixture::new();
        let data = fx.input.join("data");
        fx.lib = fx.lib.clone().with_cleanup_profile(&data);
        let id = import(&fx, "current.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        (fx, data, id)
    }

    // Stand in for a future writer. No production path saves visual content.
    fn visual_text_fixture(end: DateTime<FixedOffset>) -> (Fixture, PathBuf, MeetingId, PathBuf) {
        let (mut fx, data, id) = immediate_retention_fixture();
        fx.config.retention = Retention::KeepForever;
        fx.config.save(&data).unwrap();
        let path = add_visual_text(&fx, &id, end);
        (fx, data, id, path)
    }

    fn add_visual_text(fx: &Fixture, id: &MeetingId, end: DateTime<FixedOffset>) -> PathBuf {
        add_visual_file(fx, id, end, cleanup::VISUAL_CONTEXT, b"synthetic text")
    }

    fn add_visual_file(
        fx: &Fixture,
        id: &MeetingId,
        end: DateTime<FixedOffset>,
        name: &str,
        bytes: &[u8],
    ) -> PathBuf {
        let path = fx.lib.meeting_dir(id).unwrap().join(name);
        fs::write(&path, bytes).unwrap();
        let store = ledger::Store::library(fx.lib.root());
        let owner = ledger::Owner::Meeting(id.clone());
        store
            .record_owned_mark(
                &owner,
                &path,
                ledger::Kind::Sidecar,
                ledger::full_file_mark(&path).unwrap(),
                cleanup::FileIdentity::from_file(&fs::File::open(&path).unwrap()).unwrap(),
            )
            .unwrap();
        store
            .update(&owner, |ledger| {
                let entry = ledger
                    .entries
                    .iter_mut()
                    .find(|e| store.resolve(e) == path)
                    .unwrap();
                entry.visual_lifetime = Some(ledger::visual::Lifetime::Until(end));
            })
            .unwrap();
        path
    }

    #[test]
    fn visual_text_expiry_reaches_a_proven_journal_without_approval_or_a_saved_recording() {
        use broscribe_core::maintenance::{ModeLease, profile_id};
        let (mut fx, data, id) = immediate_retention_fixture();
        fx.config.retention = Retention::KeepForever;
        fx.config.save(&data).unwrap();
        let _lease = ModeLease::acquire(&data, std::time::Duration::ZERO).unwrap();
        fx.lib = fx.lib.with_cleanup_profile(&data);
        let root = lifecycle::journal_root(fx.lib.cleanup_data_dir().unwrap());
        let session = "s-20261116-100000-abcd";
        let dir = journal(&root, &fx.lib, &id, session, "stopped");
        ledger::Store::journal(&root, fx.lib.root())
            .record(
                &ledger::Owner::Session(session.into()),
                &dir,
                ledger::Kind::Journal,
            )
            .unwrap();
        let path = dir.join(cleanup::VISUAL_CONTEXT);
        let proof = cleanup::journal_proof_path(&path);
        let start = fx.lib.load_meeting(&id).unwrap().started_at;
        let end = start + TimeDelta::days(1);
        let doc = serde_json::json!({
            "version": 1, "profile": schema::sha256_hex(profile_id(&data).unwrap().unwrap().as_bytes()),
            "session": session, "started_at": start, "capture_ms": 60000, "expires_at": end,
            "excerpts": [{
                "id": 1, "revision": 1, "app": "example.slides", "area": "window",
                "method": "accessibility", "kind": "title", "first_ms": 0, "last_ms": 1000,
                "text": "Synthetic selection"
            }]
        });
        cleanup::write_journal_metadata_checked(&path, &doc, None).unwrap();
        let apply = |options| apply_current(&fx.lib, &data, &fx.probe, &options).unwrap();
        let due = RetentionOptions {
            now: Some(end),
            ..Default::default()
        };
        for options in [
            RetentionOptions {
                dry_run: true,
                ..due.clone()
            },
            RetentionOptions {
                meetings: Some(vec![id]),
                ..due.clone()
            },
            RetentionOptions {
                delete_now: true,
                ..due.clone()
            },
        ] {
            assert_eq!(apply(options).journal_visual_text_removed, 0);
            assert!(path.exists() && proof.exists());
        }
        let original = fs::read(&proof).unwrap();
        fs::write(&proof, b"changed").unwrap();
        let kept = apply(due.clone());
        assert!(kept.left_in_place.iter().any(|item| item.path == path));
        assert!(path.exists());
        assert!(
            !serde_json::to_string(&kept)
                .unwrap()
                .contains("Synthetic selection")
        );
        fs::write(&proof, original).unwrap();
        let report = apply(due.clone());
        assert_eq!(report.journal_visual_text_removed, 1);
        assert!(report.has_deletions() && report.visual_text_removed.is_empty());
        assert!(!path.exists() && !proof.exists());
        assert!(
            dir.join(lifecycle::SESSION_MANIFEST).is_file() && dir.join("mic/000000.f32").is_file()
        );
        assert!(!apply(due).has_deletions());
    }

    #[test]
    fn visual_text_expires_only_on_schedule_independently_of_audio() {
        let end = schema::now();
        let (fx, data, id, path) = visual_text_fixture(end);
        let apply = |options| apply_current(&fx.lib, &data, &fx.probe, &options).unwrap();
        let due = RetentionOptions {
            now: Some(end),
            ..Default::default()
        };
        for options in [
            RetentionOptions {
                now: Some(end - TimeDelta::seconds(1)),
                ..due.clone()
            },
            RetentionOptions {
                dry_run: true,
                ..due.clone()
            },
            RetentionOptions {
                meetings: Some(vec![id.clone()]),
                ..due.clone()
            },
        ] {
            let report = apply(options);
            assert!(report.visual_text_removed.is_empty() && report.left_in_place.is_empty());
            assert!(path.is_file());
        }
        let report = apply(due.clone());
        assert_eq!(report.visual_text_removed, std::slice::from_ref(&id));
        assert!(report.has_deletions() && !path.exists());
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert!(!apply(due).has_deletions());
    }

    #[test]
    fn visual_crops_expire_without_expiring_text_or_audio() {
        let end = schema::now();
        let (fx, data, id, text) = visual_text_fixture(end + TimeDelta::days(1));
        let crops = add_visual_file(&fx, &id, end, cleanup::VISUAL_CROPS, b"synthetic pixels");
        let apply = |options| apply_current(&fx.lib, &data, &fx.probe, &options).unwrap();
        let due = RetentionOptions {
            now: Some(end),
            ..Default::default()
        };
        for options in [
            RetentionOptions {
                now: Some(end - TimeDelta::seconds(1)),
                ..due.clone()
            },
            RetentionOptions {
                dry_run: true,
                ..due.clone()
            },
            RetentionOptions {
                meetings: Some(vec![id.clone()]),
                ..due.clone()
            },
        ] {
            assert!(!apply(options).has_deletions());
            assert!(crops.is_file());
        }
        let report = apply(due.clone());
        assert_eq!(report.visual_crops_removed, 1);
        assert!(!crops.exists());
        assert!(report.has_deletions() && report.visual_text_removed.is_empty());
        assert!(text.is_file());
        let feed = broscribe_core::activity::snapshot(&fx.lib, &fx.probe, end).unwrap();
        assert!(
            feed.items
                .iter()
                .any(|row| row.progress.words.contains("Screen crop files removed: 1."))
        );
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert!(!apply(due).has_deletions());
    }

    #[test]
    fn visual_text_expiry_reaches_both_meetings_even_if_audio_cleanup_stops_at_the_first() {
        let end = schema::now();
        let (mut fx, data, first, path) = visual_text_fixture(end);
        let second = import(&fx, "second.wav", 1, Handling::Copy, None);
        let other = add_visual_text(&fx, &second, end);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        // Simulate a bad settings edit at the first audio commit.
        let config = Config::path(&data);
        IN_MEETING_COMMIT.set(Some(Box::new(move || fs::write(config, b"[").unwrap())));
        let report =
            apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default()).unwrap();
        assert!(report.interruption.is_some());
        assert_eq!(report.visual_text_removed.len(), 2);
        assert!(!path.exists() && !other.exists());
        for id in [first, second] {
            assert_eq!(state(&fx, &id), RecordingState::Available);
        }
    }

    #[test]
    fn visual_text_revocation_retries_only_the_original_file_after_interruption() {
        use ledger::visual::{self, Lifetime, Outcome, Request};
        let now = schema::now();
        let (fx, data, id, path) = visual_text_fixture(now + TimeDelta::days(1));
        let mark = ledger::full_file_mark(&path).unwrap();
        let other = ledger::full_bytes_mark(b"other revision");
        let revoke = |mark| {
            fx.lib
                .write(|tx| visual::retire(tx, &id, Request::Revoke(mark)))
                .unwrap()
        };
        assert_eq!(revoke(&other), Outcome::Retained(cleanup::Left::Changed));
        let original = fx.input.join("original");
        fs::rename(&path, &original).unwrap();
        fs::copy(&original, &path).unwrap();
        assert_eq!(revoke(&mark), Outcome::Retained(cleanup::Left::Changed));
        let store = ledger::Store::library(fx.lib.root());
        let owner = ledger::Owner::Meeting(id.clone());
        let entry = store
            .read(&owner)
            .unwrap()
            .unwrap()
            .entries
            .into_iter()
            .find(|e| store.resolve(e) == path)
            .unwrap();
        assert_eq!(entry.visual_lifetime, Some(Lifetime::Revoked));
        let sweep =
            || apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default()).unwrap();
        assert!(sweep().left_in_place.iter().any(|item| item.path == path));
        assert_eq!(fs::read(&path).unwrap(), b"synthetic text");
        fs::remove_file(&path).unwrap();
        fs::rename(original, &path).unwrap();
        fs::write(&path, b"synthetic edit").unwrap();
        assert_eq!(revoke(&mark), Outcome::Retained(cleanup::Left::Changed));
        assert_eq!(fs::read(&path).unwrap(), b"synthetic edit");
        fs::write(&path, b"synthetic text").unwrap();
        broscribe_core::fsutil::fail_next_dir_sync_for(Some(ledger::LIBRARY_DIR));
        assert!(sweep().left_in_place.iter().any(|item| item.path == path));
        assert!(path.is_file());
        assert_eq!(sweep().visual_text_removed, [id]);
        assert!(!path.exists());
    }

    #[test]
    fn visual_text_with_lifetime_lost_to_an_older_writer_stays_for_review() {
        use broscribe_core::activity;
        let (fx, data, id, path) = visual_text_fixture(schema::now());
        let crops = add_visual_file(
            &fx,
            &id,
            schema::now(),
            cleanup::VISUAL_CROPS,
            b"synthetic pixels",
        );
        let store = ledger::Store::library(fx.lib.root());
        let owner = ledger::Owner::Meeting(id);
        // A pre-expiry version can read Entry but drops fields it doesn't know
        // when it rewrites the ledger.
        store
            .update(&owner, |ledger| {
                for entry in &mut ledger.entries {
                    entry.visual_lifetime = None;
                }
            })
            .unwrap();
        let report =
            apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default()).unwrap();
        assert!(
            report
                .left_in_place
                .iter()
                .any(|item| { item.path == path && item.reason == cleanup::Left::Unreadable })
        );
        assert!(path.is_file() && report.visual_text_removed.is_empty());
        assert!(crops.is_file() && report.visual_crops_removed == 0);
        let feed = activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        let row = feed
            .items
            .iter()
            .find(|row| row.id == activity::SCHEDULED_STORAGE_ROW)
            .unwrap();
        assert_eq!(row.state, activity::ActivityState::DoneWithProblems);
        assert!(
            row.progress
                .words
                .contains("Screen crop cleanup was incomplete.")
        );
        assert!(
            row.progress
                .words
                .contains("Visual text cleanup was incomplete")
        );
    }

    #[test]
    fn r71_storage_and_delete_recording_commit_record_before_unlink() {
        if std::env::consts::OS != "macos" {
            return;
        }
        for (delete_now, block_record, keep_primary) in [
            (false, true, false),
            (true, true, false),
            (false, false, false),
            (true, false, false),
            (false, false, true),
        ] {
            let (fx, data, id) = immediate_retention_fixture();
            let wav = audio(&fx, &id);
            let foreign = wav.with_file_name("foreign.wav");
            if keep_primary {
                fs::write(&foreign, b"synthetic foreign audio").unwrap();
                edit(&fx, &id, |m| {
                    m.recording.as_mut().unwrap().path = "foreign.wav".into()
                });
            }
            let path = if block_record {
                fx.lib.meeting_dir(&id).unwrap().join("meeting.json")
            } else {
                wav.clone()
            };
            let acl = |args: &[&str]| {
                assert!(
                    std::process::Command::new("/bin/chmod")
                        .args(args)
                        .arg(&path)
                        .status()
                        .unwrap()
                        .success()
                );
            };
            let opts = RetentionOptions {
                meetings: delete_now.then(|| vec![id.clone()]),
                delete_now,
                ..RetentionOptions::default()
            };
            acl(&["+a", "everyone deny delete"]);
            assert!(fs::OpenOptions::new().write(true).open(&path).is_ok());
            let report = apply_current(&fx.lib, &data, &fx.probe, &opts);
            acl(&["-a", "everyone deny delete"]);
            let report = report.unwrap();
            assert!(wav.is_file(), "{report:?}");
            assert!(report.deleted.is_empty());
            assert_eq!(report.pending.len(), 1);
            if block_record {
                assert!(report.pending[0].untouched);
                assert!(Index::health(fx.lib.root()).unwrap().is_current());
            } else {
                assert!(!report.pending[0].untouched);
            }
            let (reason, expected_state) = if block_record {
                (Doubt::NotUpdated, RecordingState::Available)
            } else if keep_primary {
                (Doubt::NotRemoved, RecordingState::Available)
            } else {
                (Doubt::NotRemoved, RecordingState::Deleted)
            };
            assert!(
                report.pending[0]
                    .items
                    .iter()
                    .any(|item| item.path == path && item.reason == reason)
            );
            assert_eq!(state(&fx, &id), expected_state);
            let retry = retry_recording(&fx, &id);
            if keep_primary {
                assert!(matches!(retry, RetryOutcome::KeptWithItems(_)));
                assert!(foreign.is_file());
            } else {
                assert!(matches!(retry, RetryOutcome::Deleted));
                assert_eq!(state(&fx, &id), RecordingState::Deleted);
            }
            assert!(!wav.exists());
        }
    }

    #[test]
    #[cfg(unix)]
    fn r71_meeting_save_replaces_read_only_records() {
        let fx = Fixture::new();
        let id = import(&fx, "current.wav", 0, Handling::Copy, None);
        let dir = fx.lib.meeting_dir(&id).unwrap();
        for record in ["meeting.json", "meeting.md"] {
            let path = dir.join(record);
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(path, permissions).unwrap();
        }
        edit(&fx, &id, |meeting| meeting.title = Some("New title".into()));
        assert_eq!(
            fx.lib.load_meeting(&id).unwrap().title.as_deref(),
            Some("New title")
        );
    }

    #[test]
    fn r71_retry_finishes_index_update_before_unlink() {
        let (fx, data, id) = immediate_retention_fixture();
        let wav = audio(&fx, &id);
        let db = Index::path(fx.lib.root());
        let backup = db.with_extension("backup");
        fs::rename(&db, &backup).unwrap();
        fs::write(&db, b"synthetic damaged index").unwrap();

        let report =
            apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default()).unwrap();
        assert_eq!(report.pending.len(), 1, "{report:?}");
        assert!(wav.is_file(), "{report:?}");
        assert_eq!(state(&fx, &id), RecordingState::Deleted);
        assert!(matches!(
            retry_recording(&fx, &id),
            RetryOutcome::Pending(_)
        ));
        assert!(wav.is_file());

        fs::remove_file(&db).unwrap();
        fs::rename(&backup, &db).unwrap();
        assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Deleted));
        assert!(!wav.exists());
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
    }

    #[test]
    fn retry_dispatches_a_pending_confirmation_and_keeps_its_audio() {
        use broscribe_core::{publication::TranscriptRevision, queue::ConfirmationRequest};

        let mut fx = Fixture::new();
        let id = import(&fx, "held.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let blocker = fx.lib.root().join(".index/pending.json");
        fs::create_dir(&blocker).unwrap();
        assert_eq!(trigger(&fx, &id).pending.len(), 1);
        fs::remove_dir(&blocker).unwrap();
        fx.lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                meeting.pending_confirmations.push(ConfirmationRequest::new(
                    tx,
                    format!("{id}/centroids/deferred"),
                    serde_json::json!({"meeting_id": id}),
                    TranscriptRevision::capture(&meeting)?,
                ));
                tx.save_meeting(&meeting)
            })
            .unwrap();
        assert!(matches!(retry_recording(&fx, &id), RetryOutcome::InUse));
        assert!(
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .pending_confirmations
                .is_empty()
        );
        assert!(audio(&fx, &id).is_file());
        assert_eq!(
            Queue::open(fx.lib.root())
                .unwrap()
                .list(broscribe_core::queue::CONFIRM_KIND)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn r68_storage_and_delete_recording_preflight_index_pending() {
        for delete_now in [false, true] {
            let (fx, data, id) = immediate_retention_fixture();
            let pending = fx.lib.root().join(".index/pending.json");
            fs::create_dir(&pending).unwrap();
            let opts = RetentionOptions {
                meetings: delete_now.then(|| vec![id.clone()]),
                delete_now,
                ..RetentionOptions::default()
            };
            for _ in 0..2 {
                let report = apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
                assert!(audio(&fx, &id).is_file(), "{report:?}");
                assert!(report.deleted.is_empty());
                assert_eq!(report.pending.len(), 1);
                assert!(report.pending[0].untouched);
                assert!(
                    report.pending[0]
                        .items
                        .iter()
                        .any(|item| item.path == pending)
                );
                assert_eq!(
                    fx.lib.load_meeting(&id).unwrap().recording.unwrap().state,
                    RecordingState::Available
                );
            }
            fs::remove_dir(&pending).unwrap();
            assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Deleted));
            assert!(!audio(&fx, &id).exists());
        }
    }

    #[test]
    fn r66_storage_and_delete_recording_keep_edited_template_and_preflight_record() {
        for delete_now in [false, true] {
            let mut fx = Fixture::new();
            let data = fx.input.join("data");
            fx.lib = fx.lib.clone().with_cleanup_profile(&data);
            let id = import(&fx, "current.wav", 0, Handling::Copy, None);
            let mut m = fx.lib.load_meeting(&id).unwrap();
            m.template_results.push(
                serde_json::from_value(serde_json::json!({
                    "template_id": "notes",
                    "template_name": "Notes",
                    "instructions_sha256": "",
                    "provider": "synthetic",
                    "created_at": m.started_at,
                    "markdown": "Rendered notes",
                }))
                .unwrap(),
            );
            fx.lib.write(|tx| tx.save_meeting(&m)).unwrap();
            let notes = fx
                .lib
                .meeting_dir(&id)
                .unwrap()
                .join(broscribe_core::paths::MEETING_TEMPLATES_DIR)
                .join("notes.md");
            fs::write(&notes, "Hand edited template notes").unwrap();
            fx.config.retention = Retention::DeleteImmediately {
                wait_until_named: false,
            };
            fx.config.save(&data).unwrap();

            let opts = if delete_now {
                RetentionOptions {
                    meetings: Some(vec![id.clone()]),
                    delete_now: true,
                    ..RetentionOptions::default()
                }
            } else {
                RetentionOptions::default()
            };
            let report = apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
            assert!(
                report.pending.is_empty(),
                "delete_now={delete_now}: {report:?}"
            );
            assert_eq!(
                report.deleted.len(),
                1,
                "delete_now={delete_now}: {report:?}"
            );
            assert!(!audio(&fx, &id).exists());
            assert_eq!(
                fx.lib.load_meeting(&id).unwrap().recording.unwrap().state,
                RecordingState::Deleted
            );
            assert_eq!(
                fs::read_to_string(&notes).unwrap(),
                "Hand edited template notes"
            );
            assert!(
                report.deleted[0]
                    .left_in_place
                    .iter()
                    .any(|item| item.path == notes && item.reason == cleanup::Left::Changed),
                "delete_now={delete_now}: {report:?}"
            );
            if !delete_now {
                let snap =
                    broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
                assert!(
                    snap.cleanup_details["scheduled-storage"]
                        .text
                        .contains("notes.md"),
                    "{}",
                    snap.cleanup_details["scheduled-storage"].text
                );
            }
        }

        // Every record output the save writes is checked before the WAV goes
        // (r42 A42-2, B42-3, C42-2: a directory at `meeting.md`).
        for (blocker, delete_now) in [
            ("templates", false),
            ("templates", true),
            ("meeting.md", false),
            ("meeting.md", true),
        ] {
            let mut fx = Fixture::new();
            let data = fx.input.join("data");
            let id = import(&fx, "linked.wav", 0, Handling::Copy, None);
            let dir = fx.lib.meeting_dir(&id).unwrap();
            let templates = dir.join(blocker);
            if blocker == "templates" {
                #[cfg(not(unix))]
                continue;
                #[cfg(unix)]
                {
                    let outside = fx.input.join("outside");
                    fs::create_dir_all(&outside).unwrap();
                    std::os::unix::fs::symlink(&outside, &templates).unwrap();
                }
            } else {
                fs::remove_file(&templates).unwrap();
                fs::create_dir(&templates).unwrap();
            }
            fx.config.retention = Retention::DeleteImmediately {
                wait_until_named: false,
            };
            fx.config.save(&data).unwrap();

            let opts = if delete_now {
                RetentionOptions {
                    meetings: Some(vec![id.clone()]),
                    delete_now: true,
                    ..RetentionOptions::default()
                }
            } else {
                RetentionOptions::default()
            };
            for _pass in 0..2 {
                let report = apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
                assert!(
                    report.deleted.is_empty(),
                    "delete_now={delete_now}: {report:?}"
                );
                assert_eq!(
                    report.pending.len(),
                    1,
                    "delete_now={delete_now}: {report:?}"
                );
                assert!(
                    report.pending[0].untouched,
                    "delete_now={delete_now}: {report:?}"
                );
                assert!(
                    report.pending[0]
                        .items
                        .iter()
                        .any(|item| item.path == templates
                            && item.reason.words() == "has a file type BroScribe can't use here"),
                    "delete_now={delete_now}: {report:?}"
                );
                assert!(
                    audio(&fx, &id).is_file(),
                    "audio must stay when record preflight fails"
                );
                assert_eq!(
                    fx.lib.load_meeting(&id).unwrap().recording.unwrap().state,
                    RecordingState::Available
                );
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn r72_blocked_record_update_rolls_back_index_and_stays_untouched() {
        use std::os::unix::fs::PermissionsExt;

        for delete_now in [false, true] {
            let (fx, data, id) = immediate_retention_fixture();
            let wav = audio(&fx, &id);
            let dir = fx.lib.meeting_dir(&id).unwrap();
            assert!(Index::health(fx.lib.root()).unwrap().is_current());

            let opts = RetentionOptions {
                meetings: delete_now.then(|| vec![id.clone()]),
                delete_now,
                ..RetentionOptions::default()
            };
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
            let report = apply_current(&fx.lib, &data, &fx.probe, &opts);
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let report = report.unwrap();

            assert!(wav.is_file());
            assert_eq!(state(&fx, &id), RecordingState::Available);
            assert_eq!(report.pending.len(), 1);
            let entry = &report.pending[0];
            assert!(entry.untouched, "delete_now={delete_now}: {entry:?}");
            assert!(entry.can_dismiss(), "delete_now={delete_now}: {entry:?}");
            assert!(
                !entry
                    .message()
                    .contains("Some items may already have been removed"),
                "delete_now={delete_now}: {}",
                entry.message()
            );
            assert!(
                Index::health(fx.lib.root()).unwrap().is_current(),
                "delete_now={delete_now}: failed pre-write must not dirty index"
            );

            // Keep this recording must remain allowed and clear the pending entry.
            broscribe_core::ops::set_recording_keep(&fx.lib, &data, &id, true, None).unwrap();
            assert!(
                cleanup::pending_entry(fx.lib.root(), &Target::Recording(id.clone()))
                    .unwrap()
                    .is_none()
            );
            assert!(wav.is_file());
        }

        // Direct failed meeting save also rolls back a newly added index mark,
        // without clearing a pre-existing pending mark.
        let fx = Fixture::new();
        let id = import(&fx, "direct.wav", 0, Handling::Copy, None);
        let dir = fx.lib.meeting_dir(&id).unwrap();
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let err = fx.lib.write(|tx| {
            tx.update_meeting(&id, |m| {
                m.title = Some("Blocked".into());
                Ok(())
            })
        });
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err.is_err());
        assert!(Index::health(fx.lib.root()).unwrap().is_current());

        // Pre-existing index pending mark must survive a failed save.
        let mut m = fx.lib.load_meeting(&id).unwrap();
        m.title = Some("Needs index".into());
        fx.lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert!(!Index::health(fx.lib.root()).unwrap().is_current());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let err = fx.lib.write(|tx| {
            tx.update_meeting(&id, |m| {
                m.title = Some("Still blocked".into());
                Ok(())
            })
        });
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err.is_err());
        assert!(!Index::health(fx.lib.root()).unwrap().is_current());
    }

    #[test]
    #[cfg(unix)]
    fn r72_retry_commits_record_and_index_after_two_different_failures() {
        use std::os::unix::fs::PermissionsExt;

        for delete_now in [false, true] {
            let (fx, data, id) = immediate_retention_fixture();
            let wav = audio(&fx, &id);
            let db = Index::path(fx.lib.root());
            let backup = db.with_extension("backup");
            fs::rename(&db, &backup).unwrap();
            fs::write(&db, b"synthetic unreadable index").unwrap();

            let opts = RetentionOptions {
                meetings: delete_now.then(|| vec![id.clone()]),
                delete_now,
                ..RetentionOptions::default()
            };
            // Failure 1: meeting.json updates to Deleted, index fails.
            let report = apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
            assert_eq!(report.pending.len(), 1);
            assert!(!report.pending[0].untouched);
            assert!(wav.is_file());
            assert_eq!(state(&fx, &id), RecordingState::Deleted);
            assert!(Index::open(fx.lib.root()).is_err());

            // Failure 2: WAV becomes unreadable while index is still broken.
            fs::set_permissions(&wav, fs::Permissions::from_mode(0o000)).unwrap();
            let second = retry_recording(&fx, &id);
            fs::set_permissions(&wav, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(matches!(second, RetryOutcome::Pending(_)));
            assert!(wav.is_file());

            // Attempt 3: WAV is readable again, but index is STILL broken.
            // Must NOT unlink WAV or clear the pending entry.
            let third = retry_recording(&fx, &id);
            assert!(
                matches!(third, RetryOutcome::Pending(_)),
                "delete_now={delete_now}: retry must still fail while index cannot open"
            );
            assert!(
                wav.is_file(),
                "delete_now={delete_now}: WAV must not be unlinked while index fails"
            );
            assert!(
                cleanup::pending_entry(fx.lib.root(), &Target::Recording(id.clone()))
                    .unwrap()
                    .is_some()
            );

            // Attempt 4: index restored -> succeeds, unlinks WAV, clears pending.
            fs::remove_file(&db).unwrap();
            fs::rename(&backup, &db).unwrap();
            assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Deleted));
            assert!(!wav.exists());
            assert!(
                cleanup::pending_entry(fx.lib.root(), &Target::Recording(id.clone()))
                    .unwrap()
                    .is_none()
            );
            assert!(Index::health(fx.lib.root()).unwrap().is_current());
        }

        // Failure order 2: blocked record write (untouched) -> corrupt index (touched) -> retry succeeds.
        let mut fx = Fixture::new();
        let data = fx.input.join("data");
        fx.lib = fx.lib.clone().with_cleanup_profile(&data);
        let id = import(&fx, "order2.wav", 0, Handling::Copy, None);
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(&data).unwrap();
        let wav = audio(&fx, &id);
        let dir = fx.lib.meeting_dir(&id).unwrap();
        let db = Index::path(fx.lib.root());
        let backup = db.with_extension("backup");

        // Failure 1: unwritable meeting folder -> untouched, index stays current.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let first = apply_current(&fx.lib, &data, &fx.probe, &RetentionOptions::default());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let first = first.unwrap();
        assert_eq!(first.pending.len(), 1);
        assert!(first.pending[0].untouched);
        assert_eq!(state(&fx, &id), RecordingState::Available);
        assert!(Index::health(fx.lib.root()).unwrap().is_current());

        // Failure 2: folder writable, index corrupt -> meeting.json becomes Deleted, WAV stays.
        fs::rename(&db, &backup).unwrap();
        fs::write(&db, b"synthetic unreadable index").unwrap();
        let second = retry_recording(&fx, &id);
        let RetryOutcome::Pending(second_entry) = second else {
            panic!("expected Pending while index is corrupt");
        };
        assert!(!second_entry.untouched);
        assert!(wav.is_file());
        assert_eq!(state(&fx, &id), RecordingState::Deleted);

        // Attempt 3: index restored -> WAV deleted, pending cleared, index current.
        fs::remove_file(&db).unwrap();
        fs::rename(&backup, &db).unwrap();
        assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Deleted));
        assert!(!wav.exists());
        assert!(
            cleanup::pending_entry(fx.lib.root(), &Target::Recording(id.clone()))
                .unwrap()
                .is_none()
        );
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
    }

    #[test]
    fn r72_retry_reports_kept_recordings_instead_of_gone() {
        for (delete_now, replace_primary) in
            [(false, true), (true, true), (false, false), (true, false)]
        {
            let (fx, data, id) = immediate_retention_fixture();
            let wav = audio(&fx, &id);
            let backup_dir = wav.with_file_name("backup");
            fs::create_dir(&backup_dir).unwrap();
            let extra = backup_dir.join("copy.wav");
            fs::copy(&wav, &extra).unwrap();

            // Block index on attempt 1 so meeting.json becomes Deleted and removal stays pending.
            let db = Index::path(fx.lib.root());
            let db_bak = db.with_extension("backup");
            fs::rename(&db, &db_bak).unwrap();
            fs::write(&db, b"synthetic unreadable index").unwrap();
            let opts = RetentionOptions {
                meetings: delete_now.then(|| vec![id.clone()]),
                delete_now,
                ..RetentionOptions::default()
            };
            let report = apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
            assert_eq!(report.pending.len(), 1);
            assert!(wav.is_file());

            // Restore index. Optionally replace primary WAV with an unproven file.
            fs::remove_file(&db).unwrap();
            fs::rename(&db_bak, &db).unwrap();
            if replace_primary {
                fs::remove_file(&wav).unwrap();
                fs::write(&wav, b"synthetic restored replacement").unwrap();
            }

            let outcome = retry_recording(&fx, &id);
            let RetryOutcome::DeletedWithItems(items) = outcome else {
                panic!(
                    "delete_now={delete_now} replace_primary={replace_primary}: expected DeletedWithItems"
                );
            };
            assert!(extra.is_file());
            assert!(
                items
                    .iter()
                    .any(|i| i.path == extra && i.reason == cleanup::Left::Unlisted),
                "{items:?}"
            );
            if replace_primary {
                assert_eq!(fs::read(&wav).unwrap(), b"synthetic restored replacement");
                assert!(
                    items
                        .iter()
                        .any(|i| i.path == wav && i.reason == cleanup::Left::Changed),
                    "{items:?}"
                );
            } else {
                assert!(!wav.exists());
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn r72_removal_reports_unreadable_subfolder_as_left_in_place() {
        use std::os::unix::fs::PermissionsExt;

        for delete_now in [false, true] {
            let (fx, data, id) = immediate_retention_fixture();
            let wav = audio(&fx, &id);
            let sub = wav.parent().unwrap().join("restored");
            fs::create_dir(&sub).unwrap();
            let nested = sub.join("second.wav");
            fs::write(&nested, b"synthetic extra recording").unwrap();

            let opts = RetentionOptions {
                meetings: delete_now.then(|| vec![id.clone()]),
                delete_now,
                ..RetentionOptions::default()
            };
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
            let report = apply_current(&fx.lib, &data, &fx.probe, &opts);
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
            let report = report.unwrap();

            assert!(!wav.exists());
            assert!(nested.is_file());
            assert!(report.pending.is_empty(), "{report:?}");
            assert_eq!(report.deleted.len(), 1, "{report:?}");
            assert!(
                report.deleted[0]
                    .left_in_place
                    .iter()
                    .any(|i| i.path == sub && i.reason == cleanup::Left::Unreadable),
                "delete_now={delete_now}: expected unreadable subfolder in {:?}",
                report.deleted[0].left_in_place
            );
            assert!(
                cleanup::LeftItem::details(&report.deleted[0].left_in_place)
                    .contains("couldn’t check its contents")
            );
        }
    }

    #[test]
    fn r74_retry_clears_when_record_and_audio_removed_but_folder_stays() {
        for (delete_now, keep_extra_wav, dismiss) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (false, true, true),
            (true, true, true),
        ] {
            let (fx, data, id) = immediate_retention_fixture();
            let wav = audio(&fx, &id);
            let dir = fx.lib.meeting_dir(&id).unwrap();

            // Block index on attempt 1 so meeting.json becomes Deleted, WAV stays,
            // and the pending entry is non-dismissible (started).
            let db = Index::path(fx.lib.root());
            let db_bak = db.with_extension("backup");
            fs::rename(&db, &db_bak).unwrap();
            fs::write(&db, b"synthetic unreadable index").unwrap();
            let opts = RetentionOptions {
                meetings: delete_now.then(|| vec![id.clone()]),
                delete_now,
                ..RetentionOptions::default()
            };
            let report = apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
            assert_eq!(report.pending.len(), 1);
            assert!(!report.pending[0].can_dismiss());
            assert!(wav.is_file());

            // Restore index; remove meeting.json and the listed WAV, keeping meeting.md
            // and the folder (optionally with an extra unlisted WAV).
            fs::remove_file(&db).unwrap();
            fs::rename(&db_bak, &db).unwrap();
            let extra = dir.join("backup-copy.wav");
            if keep_extra_wav {
                fs::copy(&wav, &extra).unwrap();
            }
            fs::remove_file(dir.join("meeting.json")).unwrap();
            fs::remove_file(&wav).unwrap();
            assert!(dir.join("meeting.md").is_file());

            if keep_extra_wav {
                let RetryOutcome::Pending(pending) = retry_recording(&fx, &id) else {
                    panic!(
                        "delete_now={delete_now}: expected Pending while backup-copy.wav remains"
                    );
                };
                assert!(
                    pending.items.iter().any(|item| item.path == extra),
                    "expected pending items to name {extra:?}, got {:?}",
                    pending.items
                );
                assert!(pending.can_dismiss(), "{pending:?}");
                assert!(pending.message().contains("Choose Dismiss"));
                assert!(pending.details().contains("backup-copy.wav"));
                let mut unreadable = pending.clone();
                unreadable.items.push(cleanup::PendingItem {
                    path: dir.clone(),
                    reason: Doubt::Unreadable,
                });
                assert!(!unreadable.can_dismiss());
                assert!(extra.is_file());
                if dismiss {
                    fx.lib.write(|tx| cleanup::dismiss(tx, &pending)).unwrap();
                    assert!(extra.is_file());
                } else {
                    fs::remove_file(&extra).unwrap();
                }
            }
            if !dismiss {
                assert!(matches!(retry_recording(&fx, &id), RetryOutcome::Gone));
            }
            assert!(
                cleanup::pending_entry(fx.lib.root(), &Target::Recording(id.clone()))
                    .unwrap()
                    .is_none()
            );
        }
    }
}
