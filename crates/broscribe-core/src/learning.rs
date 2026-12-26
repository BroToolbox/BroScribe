//! Confirmation-driven identity reevaluation requests (design §3.1, §6.4).
//!
//! When confirmed voice evidence changes (a speaker named or corrected on
//! any surface, confirmation samples that actually changed a person's
//! voiceprints, a forgotten voice or person), the write that changes it
//! first records a request in the library's queue, under the same library
//! lock: one coalescing [`REIDENTIFY_KIND`] job per profile and embedding model,
//! keyed by the model. The pipeline's worker runs it: the source meetings
//! first, then every other `done` meeting in short per-meeting writes, with
//! the same planner and acceptance policy as `identity re-resolve`.
//!
//! The job's input ([`ReidentifyInput`]) carries a request generation
//! (`requested`, bumped by every request), the generation the last
//! complete pass covered (`processed`), the source meetings still to
//! process first, the busy meetings deferred to a later run, the current
//! pass's checkpoint ([`Pass`]) and the report of what it changed
//! ([`LearningReport`]). Requests edit the stored input under the queue
//! lock ([`Queue::request`]) and the worker edits it through its lease
//! ([`crate::queue::LeaseHandle::update_in`]), so neither overwrites the
//! other. No embeddings are stored in the job: a pass reads voiceprints from
//! the library and checks [`evidence_fingerprint`] under the lock of every
//! publication.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;

use chrono::{DateTime, FixedOffset, TimeDelta};
use serde::{Deserialize, Serialize};

use crate::config::Thresholds;
use crate::ops::{SpeakerChange, SpeakerState};
use crate::publication::TranscriptRevision;
use crate::queue::{JOB_JSON, Job, JobId, JobState, Queue};
use crate::schema::{Assignment, now};
use crate::{Error, Library, MeetingId, Result, WriteTx, fsutil, paths};

/// Queue kind of identity reevaluation, one reservation per profile and model.
pub const REIDENTIFY_KIND: &str = "reidentify";

/// The legacy reevaluation job of `model`.
pub fn job_id(model: &str) -> JobId {
    JobId::for_key(REIDENTIFY_KIND, model)
}

fn profile_key(lib: &Library, model: &str) -> String {
    lib.job_profile()
        .map_or_else(|| model.to_owned(), |id| format!("{model}/{id}"))
}

/// The preferred reservation for this profile and model.
pub fn profile_job_id(lib: &Library, model: &str) -> JobId {
    JobId::for_key(REIDENTIFY_KIND, &profile_key(lib, model))
}

fn existing_recheck(lib: &Library, model: &str) -> Result<Option<Job>> {
    let preferred = profile_job_id(lib, model);
    let legacy = job_id(model);
    for id in std::iter::once(&preferred).chain((preferred != legacy).then_some(&legacy)) {
        let path = lib
            .root()
            .join(paths::QUEUE_DIR)
            .join(id.as_str())
            .join(JOB_JSON);
        match fsutil::read_json::<Job>(&path) {
            Ok(job) if job.id == *id && lib.can_run_job(&job) => return Ok(Some(job)),
            Ok(_) | Err(Error::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// A recorded reevaluation request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LearningRequest {
    pub job_id: JobId,
    /// The request generation this request raised the job to.
    pub generation: u64,
    /// The meeting reevaluated first, when the request came from one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_meeting: Option<MeetingId>,
}

/// The input of a [`REIDENTIFY_KIND`] job.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReidentifyInput {
    pub model: String,
    /// Request generation: every request adds one.
    #[serde(default)]
    pub requested: u64,
    /// The generation the last complete pass covered.
    #[serde(default)]
    pub processed: u64,
    /// Meetings to reevaluate first, most recent request first. Not
    /// `meeting_id`: the job works on no single meeting, so other writers'
    /// busy checks never wait for it.
    #[serde(default)]
    pub source_meetings: Vec<MeetingId>,
    /// Exact source transcripts for requests raised while publishing them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_publications: BTreeMap<MeetingId, TranscriptRevision>,
    /// Source of the latest request, retained after the worklist is drained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_source: Option<MeetingId>,
    /// Search destination pinned for the whole coalesced recheck.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_confirmation: Option<String>,
    /// `done` meetings another job was working on: retried later.
    #[serde(default)]
    pub deferred: Vec<MeetingId>,
    /// Display paths of unverified captions left in place during this pass, including
    /// visits before the worker yielded to other jobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_captions: Vec<String>,
    /// The pass in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass: Option<Pass>,
    /// A publication that started but whose completion was not recorded
    /// (a crash between the meeting file and its derived state): the next
    /// run checks which of its changes reached the meeting and repairs
    /// their derived state and counts once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<InFlight>,
    /// What the passes since the last idle request changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<LearningReport>,
}

impl ReidentifyInput {
    /// The input of `job` (`None`: the job's stored input does not parse;
    /// a request then starts afresh rather than refuse the user's write).
    pub fn of(job: &Job) -> Option<Self> {
        Self::of_value(&job.input)
    }

    pub fn of_value(input: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(input.clone()).ok()
    }

    pub fn to_value(&self) -> Result<serde_json::Value> {
        serde_json::to_value(self)
            .map_err(|e| Error::Internal(format!("reidentify input does not serialise: {e}")))
    }
}

/// The checkpoint of one pass over the library.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pass {
    /// The request generation the pass started for. A later request
    /// restarts the pass (its sources first).
    pub generation: u64,
    /// The model's thresholds when the pass started; a change restarts it.
    #[serde(default)]
    pub thresholds: Option<Thresholds>,
    /// The sweep visited every meeting ID up to this one (sorted order).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<MeetingId>,
    /// The sweep is complete; only deferred meetings remain.
    #[serde(default)]
    pub swept: bool,
}

impl Pass {
    pub fn new(generation: u64, thresholds: Option<Thresholds>) -> Self {
        Self {
            generation,
            thresholds,
            cursor: None,
            swept: false,
        }
    }
}

/// The changes of one meeting publication, recorded before its files are
/// written so recovery can tell whether they were.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InFlight {
    pub meeting_id: MeetingId,
    pub source: bool,
    pub changes: Vec<SpeakerChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_confirmation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<TranscriptRevision>,
}

/// What reevaluation changed, by speaker: each counts once by its net
/// change since the report started (first state → latest state).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LearningReport {
    /// The request generation of the last update.
    pub generation: u64,
    /// Newly automatic names (the speaker was not auto-named before).
    pub newly_named: usize,
    /// Automatic names replaced by another person.
    pub replaced: usize,
    /// Automatic names that became a suggestion or unassigned.
    pub demoted: usize,
    /// New or changed suggestions.
    pub suggested: usize,
    /// Suggestions removed.
    pub cleared: usize,
    /// Meetings waiting because another job works on them.
    pub deferred: usize,
    pub meetings: Vec<AffectedMeeting>,
    /// Meetings the reevaluation could not read or plan, skipped so later
    /// meetings still run; the next request tries them again.
    #[serde(default)]
    pub unreadable: Vec<UnreadableMeeting>,
}

/// Display totals only. Activity can retain these without the underlying
/// meeting IDs or speaker changes. Both groups use the order of [`change_counts`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LearningCounts {
    pub first: [usize; 5],
    pub others: [usize; 5],
    pub unreadable: usize,
    pub deferred: usize,
}

/// A meeting reevaluation skipped: its ID and the stable error code only
/// (never a path, name or text).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadableMeeting {
    pub meeting_id: MeetingId,
    pub code: String,
}

/// One meeting reevaluation changed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AffectedMeeting {
    pub meeting_id: MeetingId,
    /// A source meeting of a request (reevaluated first).
    pub source: bool,
    pub newly_named: usize,
    pub replaced: usize,
    pub demoted: usize,
    pub suggested: usize,
    pub cleared: usize,
    /// The speakers, with their state before the first and after the latest
    /// change.
    pub changes: Vec<SpeakerChange>,
}

/// The category one net change counts in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Category {
    NewlyNamed,
    Replaced,
    Demoted,
    Suggested,
    Cleared,
}

fn category(before: &SpeakerState, after: &SpeakerState) -> Option<Category> {
    if before.assignment == after.assignment && before.person_id == after.person_id {
        return None;
    }
    Some(match (before.assignment, after.assignment) {
        (Assignment::Auto, Assignment::Auto) => Category::Replaced,
        (_, Assignment::Auto) => Category::NewlyNamed,
        (Assignment::Auto, _) => Category::Demoted,
        (_, Assignment::Suggested) => Category::Suggested,
        _ => Category::Cleared,
    })
}

impl AffectedMeeting {
    fn recount(&mut self) {
        let (mut n, mut r, mut d, mut s, mut c) = (0, 0, 0, 0, 0);
        for ch in &self.changes {
            match category(&ch.before, &ch.after) {
                Some(Category::NewlyNamed) => n += 1,
                Some(Category::Replaced) => r += 1,
                Some(Category::Demoted) => d += 1,
                Some(Category::Suggested) => s += 1,
                Some(Category::Cleared) => c += 1,
                None => {}
            }
        }
        (
            self.newly_named,
            self.replaced,
            self.demoted,
            self.suggested,
            self.cleared,
        ) = (n, r, d, s, c);
    }
}

impl LearningReport {
    /// Counts for the meetings named in, then the rest of the library.
    pub fn counts(&self) -> LearningCounts {
        self.counts_for(None)
    }

    /// A focused result puts only that meeting in the first group.
    pub fn counts_for(&self, focus: Option<&MeetingId>) -> LearningCounts {
        let first = |m: &AffectedMeeting| focus.map_or(m.source, |id| id == &m.meeting_id);
        LearningCounts {
            first: change_counts(self.meetings.iter().filter(|m| first(m))),
            others: change_counts(self.meetings.iter().filter(|m| !first(m))),
            unreadable: self.unreadable.len(),
            deferred: self.deferred,
        }
    }

    /// What changed in the source meetings (or the focused meeting) and elsewhere.
    pub fn result_lines(&self, focus: Option<(&MeetingId, &str)>, pending: bool) -> Vec<String> {
        let (first, others): (Vec<_>, Vec<_>) = self
            .meetings
            .iter()
            .partition(|meeting| focus.map_or(meeting.source, |(id, _)| &meeting.meeting_id == id));
        let so_far = if pending { " so far" } else { "" };
        let label = focus.map_or("Meetings named in", |(_, label)| label);
        let mut lines = Vec::new();
        match counts_text(first) {
            Some(counts) => lines.push(format!("{label}{so_far}: {counts}.")),
            None if !pending && focus.is_some() => {
                lines.push(format!("{label}: no other speaker changed."));
            }
            None => {}
        }
        match counts_text(others) {
            Some(counts) => lines.push(format!("Other meetings{so_far}: {counts}.")),
            None if !pending => lines.push("Other meetings: nothing changed.".to_owned()),
            None => {}
        }
        if !self.unreadable.is_empty() {
            lines.push(match self.unreadable.len() {
                1 => "1 meeting couldn't be read. Its speakers didn't change.".into(),
                count => {
                    format!("{count} meetings couldn't be read. Their speakers didn't change.")
                }
            });
        }
        lines
    }

    /// Folds one meeting's committed `changes` in: a speaker changed again
    /// keeps its first `before`; one back where it started drops out.
    pub fn record(&mut self, meeting: &MeetingId, source: bool, changes: &[SpeakerChange]) {
        if changes.is_empty() {
            return;
        }
        let i = match self.meetings.iter().position(|m| m.meeting_id == *meeting) {
            Some(i) => i,
            None => {
                self.meetings.push(AffectedMeeting {
                    meeting_id: meeting.clone(),
                    source,
                    newly_named: 0,
                    replaced: 0,
                    demoted: 0,
                    suggested: 0,
                    cleared: 0,
                    changes: Vec::new(),
                });
                self.meetings.len() - 1
            }
        };
        let entry = &mut self.meetings[i];
        entry.source |= source;
        for ch in changes {
            match entry
                .changes
                .iter_mut()
                .find(|e| e.speaker_id == ch.speaker_id)
            {
                Some(e) => e.after = ch.after.clone(),
                None => entry.changes.push(ch.clone()),
            }
        }
        entry
            .changes
            .retain(|c| category(&c.before, &c.after).is_some());
        entry.changes.sort_by_key(|c| c.speaker_id);
        entry.recount();
        if entry.changes.is_empty() {
            self.meetings.remove(i);
        }
        self.recount();
    }

    fn recount(&mut self) {
        self.newly_named = self.meetings.iter().map(|m| m.newly_named).sum();
        self.replaced = self.meetings.iter().map(|m| m.replaced).sum();
        self.demoted = self.meetings.iter().map(|m| m.demoted).sum();
        self.suggested = self.meetings.iter().map(|m| m.suggested).sum();
        self.cleared = self.meetings.iter().map(|m| m.cleared).sum();
        // Source meetings first, then by ID.
        self.meetings.sort_by(|a, b| {
            b.source
                .cmp(&a.source)
                .then(a.meeting_id.cmp(&b.meeting_id))
        });
    }

    /// Records `meeting` as unreadable with `code` (an [`Error::code`]).
    pub fn mark_unreadable(&mut self, meeting: &MeetingId, code: &str) {
        self.mark_readable(meeting);
        self.unreadable.push(UnreadableMeeting {
            meeting_id: meeting.clone(),
            code: code.to_owned(),
        });
        self.unreadable
            .sort_by(|a, b| a.meeting_id.cmp(&b.meeting_id));
    }

    /// `meeting` was read since: no longer unreadable.
    pub fn mark_readable(&mut self, meeting: &MeetingId) {
        self.unreadable.retain(|u| u.meeting_id != *meeting);
    }

    /// Short counts for progress lines and logs: never names or text.
    pub fn summary(&self) -> String {
        let mut line = format!(
            "{} meeting(s) updated: {} named, {} replaced, {} demoted, {} suggested, {} cleared; \
             {} waiting",
            self.meetings.len(),
            self.newly_named,
            self.replaced,
            self.demoted,
            self.suggested,
            self.cleared,
            self.deferred
        );
        if !self.unreadable.is_empty() {
            line.push_str(&format!("; {} unreadable", self.unreadable.len()));
        }
        line
    }
}

/// Totals in display order: named, replaced, demoted, suggested, cleared.
pub fn change_counts<'a>(meetings: impl IntoIterator<Item = &'a AffectedMeeting>) -> [usize; 5] {
    let (mut named, mut replaced, mut demoted, mut suggested, mut cleared) = (0, 0, 0, 0, 0);
    for meeting in meetings {
        named += meeting.newly_named;
        replaced += meeting.replaced;
        demoted += meeting.demoted;
        suggested += meeting.suggested;
        cleared += meeting.cleared;
    }
    [named, replaced, demoted, suggested, cleared]
}

/// Summed changes across the supplied meetings, omitting zero counts.
pub fn counts_text<'a>(meetings: impl IntoIterator<Item = &'a AffectedMeeting>) -> Option<String> {
    let [named, replaced, demoted, suggested, cleared] = change_counts(meetings);
    let count = |n, one, many| format!("{n} {}", if n == 1 { one } else { many });
    let parts: Vec<_> = [
        (named, format!("{named} named automatically")),
        (replaced, format!("{replaced} replaced")),
        (demoted, format!("{demoted} returned to review")),
        (suggested, count(suggested, "suggestion", "suggestions")),
        (
            cleared,
            count(cleared, "suggestion withdrawn", "suggestions withdrawn"),
        ),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(_, text)| text)
    .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Records a reevaluation request for `model` in this write, before the
/// caller changes any evidence: the generation goes up, `source` (when
/// given) moves to the front of the source meetings, and a finished job is
/// queued again (its report starts afresh). A running job keeps running
/// and picks the request up at its next per-meeting update.
pub fn request(
    tx: &mut WriteTx<'_>,
    model: &str,
    source: Option<&MeetingId>,
) -> Result<LearningRequest> {
    request_with_search(tx, model, source, None, None)
}

/// A live promotion or a sample retraction triggers a recheck from the
/// transcript being published. The sweep still considers other meetings.
pub fn request_for_publication(
    tx: &mut WriteTx<'_>,
    model: &str,
    publication: &TranscriptRevision,
) -> Result<LearningRequest> {
    request_with_search(
        tx,
        model,
        Some(publication.meeting()),
        None,
        Some(publication),
    )
}

fn request_with_search(
    tx: &mut WriteTx<'_>,
    model: &str,
    source: Option<&MeetingId>,
    search_confirmation: Option<&str>,
    publication: Option<&TranscriptRevision>,
) -> Result<LearningRequest> {
    if model.trim().is_empty() {
        return Err(Error::InvalidInput(
            "a reevaluation request needs an embedding model".into(),
        ));
    }
    let search_confirmation = match (
        tx.learning_search_confirmation.as_deref(),
        search_confirmation,
    ) {
        (Some(bound), Some(explicit)) if bound != explicit => Some(""),
        (bound, explicit) => explicit.or(bound),
    }
    .map(str::to_owned);
    let search_confirmation = search_confirmation.as_deref();
    let queue = Queue::open(tx.root())?;
    let mut generation = 0;
    let key = existing_recheck(tx.library(), model)?
        .filter(|job| job.profile.as_deref() == tx.library().job_profile())
        .map_or_else(|| profile_key(tx.library(), model), |job| job.key);
    let job = queue.request(tx, REIDENTIFY_KIND, &key, |job| {
        let idle = job.is_none_or(|j| matches!(j.state, JobState::Done | JobState::Failed));
        let mut input = job.and_then(ReidentifyInput::of).unwrap_or_default();
        input.model = model.to_owned();
        if idle {
            input.report = None;
        }
        let unfinished = input.requested > input.processed
            || !input.deferred.is_empty()
            || input.in_flight.is_some();
        if idle && !unfinished {
            input.search_confirmation = search_confirmation.map(str::to_owned);
        } else if let Some(confirmed) = search_confirmation {
            // Coalescing cannot widen an earlier request's approval.
            match &input.search_confirmation {
                None => input.search_confirmation = Some(confirmed.to_owned()),
                Some(previous) if previous != confirmed => {
                    input.search_confirmation = Some(String::new())
                }
                Some(_) => {}
            }
        }
        input.requested += 1;
        input.requested_source = source.cloned();
        if let Some(m) = source {
            input.source_meetings.retain(|x| x != m);
            input.source_meetings.insert(0, m.clone());
            if let Some(publication) = publication {
                input
                    .source_publications
                    .insert(m.clone(), publication.clone());
            } else {
                input.source_publications.remove(m);
            }
        }
        generation = input.requested;
        input.to_value()
    })?;
    Ok(LearningRequest {
        job_id: job.id,
        generation,
        source_meeting: source.cloned(),
    })
}

/// Requests reevaluation, without a source meeting, for every model in
/// `models` and every model that already has a reevaluation job: what
/// forgetting a voice or person invalidates.
pub fn request_all(tx: &mut WriteTx<'_>, models: BTreeSet<String>) -> Result<Vec<LearningRequest>> {
    request_all_with_search(tx, models, None)
}

pub fn request_all_with_search(
    tx: &mut WriteTx<'_>,
    models: BTreeSet<String>,
    search_confirmation: Option<&str>,
) -> Result<Vec<LearningRequest>> {
    let mut models = models;
    for job in Queue::open(tx.root())?.list(REIDENTIFY_KIND)? {
        if let Some(input) = ReidentifyInput::of(&job) {
            models.insert(input.model);
        }
    }
    models
        .into_iter()
        .filter(|m| !m.trim().is_empty())
        .map(|m| request_with_search(tx, &m, None, search_confirmation, None))
        .collect()
}

/// A fingerprint of every person's stored voice evidence (the bytes of each
/// `person.md` and `voiceprints.json`), compared under the lock of each
/// reevaluation publication: any profile or sample change (confirmation,
/// enrollment, caption promotion, weak sync, forget, metadata repair) changes
/// it. People are hashed in ID order and each file is streamed through one
/// incremental hasher: deterministic, and never holds a whole library's
/// evidence in memory.
pub fn evidence_fingerprint(lib: &Library) -> Result<String> {
    evidence_fingerprint_inner(lib, true)
        .map(|fp| fp.expect("strict evidence fingerprint always succeeds when Ok"))
}

/// Like [`evidence_fingerprint`], returning `Ok(None)` when an individual
/// `person.md` or optional `voiceprints.json` file cannot be opened or read so
/// tolerant callers can bypass caching and run a degraded load instead of
/// aborting. Directory discovery failures still return `Err`.
pub fn evidence_fingerprint_tolerant(lib: &Library) -> Result<Option<String>> {
    evidence_fingerprint_inner(lib, false)
}

fn evidence_fingerprint_inner(lib: &Library, strict: bool) -> Result<Option<String>> {
    use sha2::{Digest, Sha256};
    let dir = lib.people_dir();
    let mut ids: Vec<String> = match fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| crate::PersonId::parse(n).is_ok())
            .collect(),
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(Error::io_at(&dir, e)),
    };
    ids.sort();
    let mut all = Sha256::new();
    for id in ids {
        let person = dir.join(&id);
        all.update(id.as_bytes());
        match hash_file(&person.join(paths::PERSON_MD)) {
            Ok(Some(digest)) => {
                all.update(b"p");
                all.update(digest);
            }
            Ok(None) => all.update(b"-"),
            Err(error) if !strict => {
                tracing::warn!(
                    person = %id,
                    code = error.code(),
                    "skipping unreadable person metadata while fingerprinting evidence"
                );
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        match hash_file(&person.join(paths::VOICEPRINTS_JSON)) {
            Ok(Some(digest)) => {
                all.update(b"f");
                all.update(digest);
            }
            Ok(None) => all.update(b"-"),
            Err(error) if !strict => {
                tracing::warn!(
                    person = %id,
                    code = error.code(),
                    "skipping unreadable voiceprints file while fingerprinting evidence"
                );
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        all.update([0]);
    }
    Ok(Some(crate::schema::hex(&all.finalize())))
}

/// SHA-256 of the file at `path`, streamed in fixed-size blocks; `None`
/// when it does not exist.
pub(crate) fn hash_file(path: &std::path::Path) -> Result<Option<[u8; 32]>> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io_at(path, e)),
    };
    hash_reader(&mut file, path).map(Some)
}

pub(crate) fn hash_reader(
    file: &mut impl std::io::Read,
    path: &std::path::Path,
) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut block = [0u8; 16 * 1024];
    loop {
        match file.read(&mut block) {
            Ok(0) => break,
            Ok(n) => hasher.update(&block[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::io_at(path, e)),
        }
    }
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&hasher.finalize());
    Ok(digest)
}

/// What `learning status` shows: the reevaluation job of one model.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LearningStatus {
    pub job_id: JobId,
    pub model: String,
    pub state: JobState,
    /// A live worker holds it now.
    pub running: bool,
    pub requested: u64,
    pub processed: u64,
    /// Meetings still to be reevaluated first.
    pub source_meetings: Vec<MeetingId>,
    /// Source of the latest request even after it was processed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_source: Option<MeetingId>,
    /// `done` meetings waiting for another job to finish with them.
    pub deferred: Vec<MeetingId>,
    /// When a job that only waits for deferred meetings runs again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_before: Option<DateTime<FixedOffset>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Retained after the job is done, until the next request after it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<LearningReport>,
}

/// The reevaluation status of `model`, read from `job.json` without taking
/// any lock or creating anything; `None` when no request was ever made.
pub fn status(lib: &Library, model: &str) -> Result<Option<LearningStatus>> {
    let Some(job) = existing_recheck(lib, model)? else {
        return Ok(None);
    };
    let mut input = ReidentifyInput::of(&job).unwrap_or_default();
    // Historical suggestions in job.json have no source. Do not expose a
    // possible activity ratio as voice similarity, or rewrite the stored job.
    if let Some(report) = &mut input.report {
        for change in report.meetings.iter_mut().flat_map(|m| &mut m.changes) {
            for state in [&mut change.before, &mut change.after] {
                if state.assignment == Assignment::Suggested {
                    state.score = None;
                }
            }
        }
    }
    let stale_after = TimeDelta::from_std(Queue::DEFAULT_HEARTBEAT * Queue::STALE_INTERVALS)
        .unwrap_or(TimeDelta::MAX);
    // A lease stamped in the future (clock moved back) is not fresh either.
    let running = matches!(job.state, JobState::Running | JobState::Queued)
        && job
            .lease
            .as_ref()
            .is_some_and(|l| l.is_fresh(now(), stale_after));
    Ok(Some(LearningStatus {
        job_id: job.id,
        model: model.to_owned(),
        state: job.state,
        running,
        requested: input.requested,
        processed: input.processed,
        source_meetings: input.source_meetings,
        requested_source: input.requested_source,
        deferred: input.deferred,
        not_before: job.not_before,
        error: job.error,
        report: input.report,
    }))
}

#[cfg(test)]
mod tests;
