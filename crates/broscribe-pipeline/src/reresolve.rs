//! Identity re-resolution with the current naming thresholds, one meeting
//! at a time: `identity re-resolve`, calibration (`identity calibrate`,
//! `bench … --calibrate`) and the queue's identity reevaluation
//! ([`crate::reidentify`]) share it.
//!
//! The resolver leaves out a meeting's own weak samples, its caption samples
//! included, so resolution alone would drop names this meeting's captions
//! proved, and then their caption samples. Each meeting therefore replays its
//! saved captions after resolving, as recording and reprocessing do.
//!
//! [`visit`] reads one `done` meeting under the caller's library write and
//! plans its outcome on copies ([`plan_meeting`]): identity resolution with
//! the publication policy (`identity::resolve_voice`), the paired
//! microphone's speakers left as recorded, saved captions replayed against
//! the people catalog as it is in that write, and auto groups a
//! caption-proven name made incompatible dissolved. [`publish`] writes the
//! plan in the same write, so nothing changes in between and no meeting
//! refers to a person another meeting only planned to create.
//!
//! The voice evidence is a snapshot held in memory between writes
//! ([`Evidence`]): its fingerprint is checked under every write and the
//! snapshot reloaded when anything but this run changed it. A run's own
//! weak samples never feed back into the rest of the run.
//!
//! [`plan`] (the dry run) plans every meeting and writes nothing;
//! [`re_resolve`] plans and publishes each meeting it changes in a short
//! write, which visits the unchanged ones before it, recording the changes
//! first ([`RERESOLVE_IN_FLIGHT`]) so a publication a
//! crash cut short is repaired by the next run even though the meeting then
//! looks unchanged ([`repair_publication`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::AddAssign;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use broscribe_core::activity::CleanupReceipt;
use broscribe_core::config::{Config, Thresholds, UiSpeakerNaming};
use broscribe_core::index::Index;
use broscribe_core::learning::{InFlight, evidence_fingerprint};
use broscribe_core::library::MeetingLookup;
use broscribe_core::ops::SpeakerState;
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::queue::{ActiveJobSnapshot, CONFIRM_KIND, PLAYBACK_KIND, Queue, VECTORS_KIND};
use broscribe_core::schema::{Assignment, Meeting, Person, ProcessingStatus};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, WriteTx, fsutil, ops};
use broscribe_readers::alignment::RangeEmbeddings;
use serde::Serialize;

use crate::caption_replay;
use crate::record::CaptionWrites;

/// Kinds of active jobs that do not make a meeting busy for re-resolution:
/// confirmation samples publish a person's voiceprints, never the meeting,
/// and the evidence fingerprint catches what they change; a search-vector
/// refresh writes only index vectors, never the meeting, and drops a vector
/// whose window revision moved meanwhile (a publication that changes the
/// windows queues it again); a playback cache writes only a WAV of the
/// recording outside the library, keyed by the recording's hash, which no
/// identity changes.
pub(crate) const IGNORED_BUSY: &[&str] = &[CONFIRM_KIND, VECTORS_KIND, PLAYBACK_KIND];

/// What re-resolution does (or did) to speakers. Each changed speaker
/// counts once by its new state (`auto_named`, `suggested`, `cleared`);
/// `demoted` also counts those that were auto-named before and are now
/// suggested or unassigned (they return to the review queue unless
/// dismissed). Skipped meetings count once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ReresolveCounts {
    pub auto_named: usize,
    pub demoted: usize,
    pub suggested: usize,
    pub cleared: usize,
    /// A job was working on the meeting: left alone.
    pub skipped_busy: usize,
    /// The meeting or its planned changes no longer matched the admitted preview.
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_preview_changed: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl ReresolveCounts {
    fn of(changes: &[ops::SpeakerChange]) -> Self {
        let mut c = Self::default();
        for change in changes {
            match change.after.assignment {
                Assignment::Auto => c.auto_named += 1,
                Assignment::Suggested => c.suggested += 1,
                Assignment::None => c.cleared += 1,
                Assignment::Confirmed => {}
            }
            if change.before.assignment == Assignment::Auto
                && matches!(
                    change.after.assignment,
                    Assignment::Suggested | Assignment::None
                )
            {
                c.demoted += 1;
            }
        }
        c
    }

    /// The sum over `plans`.
    pub fn total(plans: &[MeetingPlan]) -> Self {
        let mut t = Self::default();
        for p in plans {
            t += p.counts;
        }
        t
    }
}

impl AddAssign for ReresolveCounts {
    fn add_assign(&mut self, o: Self) {
        self.auto_named += o.auto_named;
        self.demoted += o.demoted;
        self.suggested += o.suggested;
        self.cleared += o.cleared;
        self.skipped_busy += o.skipped_busy;
        self.skipped_preview_changed += o.skipped_preview_changed;
    }
}

/// One meeting's planned (dry run) or applied re-resolution.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MeetingPlan {
    pub meeting_id: MeetingId,
    #[serde(flatten)]
    pub counts: ReresolveCounts,
    /// The speakers whose assignment or person changes.
    #[serde(skip)]
    pub changes: Vec<ops::SpeakerChange>,
    #[serde(skip)]
    pub search_publication: Option<crate::vectors::SearchPublication>,
    #[serde(skip)]
    pub retention_publication: Option<TranscriptRevision>,
    #[serde(skip)]
    pub approval: Option<String>,
}

impl MeetingPlan {
    fn busy(meeting_id: MeetingId) -> Self {
        Self {
            meeting_id,
            counts: ReresolveCounts {
                skipped_busy: 1,
                ..ReresolveCounts::default()
            },
            changes: Vec::new(),
            search_publication: None,
            retention_publication: None,
            approval: None,
        }
    }

    fn preview_changed(meeting_id: MeetingId) -> Self {
        Self {
            counts: ReresolveCounts {
                skipped_preview_changed: 1,
                ..ReresolveCounts::default()
            },
            ..Self::busy(meeting_id)
        }
    }
}

/// One meeting's re-resolution, planned on copies ([`plan_meeting`]).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Planned {
    base: Meeting,
    meeting: Meeting,
    model: String,
    captions: CaptionWrites,
    pub(crate) changes: Vec<ops::SpeakerChange>,
}

impl Planned {
    pub(crate) fn base(&self) -> &Meeting {
        &self.base
    }

    pub(crate) fn publication(&self) -> Result<TranscriptRevision> {
        TranscriptRevision::capture(&self.meeting)
    }

    pub(crate) fn window_revision(&self) -> String {
        broscribe_core::index::meeting_window_revision(&self.meeting)
    }

    fn summary(&self) -> MeetingPlan {
        MeetingPlan {
            meeting_id: self.base.id.clone(),
            counts: ReresolveCounts::of(&self.changes),
            changes: self.changes.clone(),
            search_publication: None,
            retention_publication: None,
            approval: None,
        }
    }

    /// Bind the whole input and planned write, including changes to groups,
    /// participants, live decisions and review notes with no assignment change.
    /// Use the creating meeting and slot for a caption person created by
    /// this run, so a later plan can match across preview and publication.
    fn approval(&self, bindings: &CaptionBindings) -> Result<String> {
        use broscribe_core::confirmation::digest;
        let people = &self.captions.created;
        let mut outcome =
            serde_json::to_value((&self.meeting, &self.changes, &self.captions.prints))
                .map_err(|error| Error::Internal(format!("encoding a recheck preview: {error}")))?;
        normalize_new_people(&mut outcome, &|id| {
            people
                .iter()
                .position(|person| person.id.as_str() == id)
                .map(|slot| (&self.base.id, slot))
                .or_else(|| bindings.get(id).map(|bound| (&bound.meeting, bound.slot)))
        });
        let names: Vec<_> = people.iter().map(|person| &person.name).collect();
        digest(&(&self.base, outcome, names))
    }
}

type CaptionBindings = BTreeMap<String, CaptionBinding>;

struct CaptionBinding {
    meeting: MeetingId,
    slot: usize,
    profile: Person,
}

fn bind_created_people(
    bindings: &mut CaptionBindings,
    meeting: &MeetingId,
    people: impl Iterator<Item = Result<Person>>,
) -> Result<()> {
    for (slot, person) in people.enumerate() {
        let profile = person?;
        bindings.insert(
            profile.id.to_string(),
            CaptionBinding {
                meeting: meeting.clone(),
                slot,
                profile,
            },
        );
    }
    Ok(())
}

fn normalize_new_people<'a>(
    value: &mut serde_json::Value,
    binding: &impl Fn(&str) -> Option<(&'a MeetingId, usize)>,
) {
    match value {
        serde_json::Value::Object(fields) => {
            for value in fields.values_mut() {
                normalize_new_people(value, binding);
            }
        }
        serde_json::Value::Array(items) => {
            for value in items {
                normalize_new_people(value, binding);
            }
        }
        serde_json::Value::String(id) => {
            if let Some((meeting, slot)) = binding(id) {
                *id = format!("new caption person {meeting}/{slot}");
            }
        }
        _ => {}
    }
}

#[cfg(test)]
thread_local! {
    /// Runs in every write of a sweep, once it has read the queue.
    static ON_EVIDENCE_CHECK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// The voice evidence of one model, held in memory between short writes.
pub(crate) struct Evidence {
    model: String,
    tracked: ops::TrackedPeopleSamples,
    /// The fingerprint the library has unless someone else wrote since.
    expected: String,
    /// Merge-invariant keys of weak `Auto` samples written by this sweep's own
    /// publications so a later reload still keeps them out of scoring
    /// (automatic names never teach the rest of the run, even after a profile
    /// merge re-keys the sample onto a surviving person).
    own_weak_added: BTreeSet<ops::WeakAutoKey>,
}

// The preview and publication both exclude automatic samples this run
// added, even if a dispute forces a reload after several meetings.
fn remember_additions(
    meeting: &Meeting,
    model: &str,
    people: &ops::PeopleSamples,
    added: &mut BTreeSet<ops::WeakAutoKey>,
) {
    for speaker in ops::effective_speakers(meeting) {
        if speaker.assignment == Assignment::Auto
            && let Some(person) = &speaker.person_id
            && speaker.centroid.as_ref().is_some_and(|c| c.model == model)
            && let Some(key) = ops::weak_auto_key(meeting, speaker.id)
            && !people.has_weak_auto(person, &key)
        {
            added.insert(key);
        }
    }
}

impl Evidence {
    /// The samples of `model` as stored now.
    pub(crate) fn load(lib: &Library, model: &str) -> Result<Self> {
        let expected = evidence_fingerprint(lib)?;
        Ok(Self {
            model: model.to_owned(),
            tracked: ops::load_person_samples_strict_tracked(lib, model)?,
            expected,
            own_weak_added: BTreeSet::new(),
        })
    }

    pub(crate) fn people(&self) -> &ops::PeopleSamples {
        &self.tracked.samples
    }

    /// Under the library lock: reloads the snapshot when someone else
    /// changed any voice evidence (a confirmation, enrollment, caption
    /// promotion, forget, profile merge, or reader-source meeting edit) since
    /// it was read or this run last wrote. Returns whether it was reloaded.
    pub(crate) fn check(&mut self, lib: &Library) -> Result<bool> {
        #[cfg(test)]
        ON_EVIDENCE_CHECK.with_borrow_mut(|hook| hook.iter_mut().for_each(|hook| hook()));
        if evidence_fingerprint(lib)? == self.expected && self.tracked.reader_sources_current(lib) {
            return Ok(false);
        }
        let mut next = Self::load(lib, &self.model)?;
        next.own_weak_added = std::mem::take(&mut self.own_weak_added);
        next.tracked
            .samples
            .exclude_weak_auto_samples(&next.own_weak_added);
        *self = next;
        Ok(true)
    }

    /// Under the library lock, after this run published `written`: its own
    /// weak samples (and `written`'s reader-source stamp, if tracked) become
    /// the expected state, while the snapshot in memory stays as read
    /// (automatic names never teach the rest of the run, including after a
    /// later reload or profile merge).
    pub(crate) fn own_write(&mut self, lib: &Library, written: &MeetingId) -> Result<()> {
        let mut disputed = false;
        match lib.load_meeting_without_words(written) {
            Ok(meeting) => {
                remember_additions(
                    &meeting,
                    &self.model,
                    &self.tracked.samples,
                    &mut self.own_weak_added,
                );
                disputed = ops::effective_speakers(&meeting).any(|s| s.has_caption_dispute());
            }
            Err(Error::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        self.expected = evidence_fingerprint(lib)?;
        // A dispute can also withdraw a weak automatic sample from a
        // meeting without a reader-source stamp. Reload before the next
        // batch, still excluding this sweep's own additions.
        if disputed {
            self.tracked.cacheable = false;
        } else {
            self.tracked.refresh_reader_source(lib, written);
        }
        Ok(())
    }
}

/// Plans re-resolving `base`, a `done` meeting, on copies: every speaker
/// that is not `confirmed` nor a grouped member (frozen) and has a centroid
/// of `model`, against `people` with `thresholds`, honouring rejections and
/// leaving the paired microphone's speakers as recorded
/// (`finish::resolve_identities`); then its saved captions replayed,
/// planned against the saved people or the preview's provisional catalog,
/// and auto groups a caption-proven name made
/// incompatible dissolved ([`ops::reconcile_auto_groups`]). `dir` is the
/// meeting's folder, as the caller found it. `None` when nothing would
/// change.
///
/// No audio is decoded: a caption naming keeps the caption sample the
/// recording stored for it (unchanged ranges, same ID) but adds none.
/// Review dismissals ("Can't tell") are kept: they are not identities.
#[allow(clippy::too_many_arguments)]
fn plan_meeting(
    lib: &Library,
    dir: &Path,
    people: &ops::PeopleSamples,
    base: &Meeting,
    model: &str,
    thresholds: Option<&Thresholds>,
    invitees: bool,
    live: &broscribe_core::config::LiveConfig,
    activity_mode: UiSpeakerNaming,
    caption_people: Option<&mut Vec<Person>>,
    kept_captions: &mut Option<PathBuf>,
    vp_cache: &mut HashMap<PersonId, broscribe_core::schema::Voiceprints>,
) -> Result<Option<Planned>> {
    let mut meeting = base.clone();
    crate::live_identity::recheck_meeting(lib, &mut meeting)?;
    let states = caption_replay::speaker_states(&meeting);
    let check_captions = broscribe_core::cleanup::present_or_unknown(&dir.join("captions.jsonl"));
    crate::finish::resolve_identities(
        &mut meeting,
        model,
        people,
        thresholds,
        invitees,
        check_captions,
    )?;
    let mut captions = CaptionWrites::default();
    if check_captions {
        let mut stored;
        let known = if let Some(people) = caption_people {
            people
        } else {
            stored = lib.list_people()?;
            &mut stored
        };
        let replay = caption_replay::plan_saved_captions(
            lib,
            dir,
            known,
            &mut meeting,
            &RangeEmbeddings::default(),
            &[],
            activity_mode,
            &mut captions,
        )?;
        *kept_captions = replay.kept;
    }
    let mut load = |pid: &PersonId| {
        if let Some(cached) = vp_cache.get(pid) {
            return Ok(cached.clone());
        }
        let loaded = lib.load_voiceprints(pid)?;
        vp_cache.insert(pid.clone(), loaded.clone());
        Ok(loaded)
    };
    let proven = ops::caption_proven_with(&meeting, &mut load)?;
    if !ops::reconcile_auto_groups(&mut meeting, &proven).is_empty() {
        meeting.set_generated_stale();
    }
    ops::guard_automatic_names(&mut meeting);
    ops::reconcile_live_speakers_with(lib, &mut meeting, live, load)?;
    // Do not rewrite pre-upgrade meetings solely to backfill `auto_source`
    // when a speaker kept the exact same assignment and person. Preserve
    // fresh activity evidence for weak-sample repair and voice provenance
    // for a newly disputed suggestion, even if its score stayed the same.
    for speaker in &mut meeting.speakers {
        if let Some(prev) = base.speaker(speaker.id)
            && prev.auto_source.is_none()
            && !speaker.has_caption_hold()
            && speaker.auto_source != Some(broscribe_core::schema::AutoNameSource::UiActivity)
            && prev.assignment == speaker.assignment
            && prev.person_id == speaker.person_id
            && prev.suggestion == speaker.suggestion
        {
            speaker.auto_source = None;
        }
    }
    let changes = caption_replay::speaker_changes(&meeting, states);
    if meeting == *base && captions == CaptionWrites::default() {
        return Ok(None);
    }
    Ok(Some(Planned {
        base: base.clone(),
        meeting,
        model: model.to_owned(),
        captions,
        changes,
    }))
}

/// What [`visit`] found.
pub(crate) enum Visit {
    /// Gone, or not `done` (its own finish resolves it with the evidence
    /// current then).
    Skipped,
    /// A job other than [`IGNORED_BUSY`] ones is working on it.
    Busy,
    Unchanged,
    Planned(Box<Planned>),
    /// Its files could not be read or planned (a damaged or newer
    /// `meeting.json`, unreadable captions…): the error, for callers to
    /// report or skip; nothing was written.
    Unreadable(Error),
}

/// Whether `e`, raised reading or planning one meeting, concerns that
/// meeting's files rather than the library or the queue (a busy lock, a
/// lost lease or an internal error stop the caller instead).
pub(crate) fn meeting_error(e: &Error) -> bool {
    matches!(
        e,
        Error::Schema(_)
            | Error::Io { .. }
            | Error::Decode(_)
            | Error::InvalidInput(_)
            | Error::Unsupported(_)
    )
}

/// The meeting folders listed once for a pass of visits
/// ([`Library::meeting_lookup`]), so a pass never lists every folder again
/// for each meeting. Nothing else is kept: each visit reads the meeting's
/// `meeting.json` as it is under its write, and a meeting the listing
/// misses (created, renamed or moved since) is looked up afresh.
pub(crate) struct Meetings<'a>(MeetingLookup<'a>);

impl<'a> Meetings<'a> {
    pub(crate) fn list(lib: &'a Library) -> Result<Self> {
        Ok(Self(lib.meeting_lookup()?))
    }

    /// Meeting `id` as `lib` stores it now, with its folder, skipping
    /// per-word timings so unchanged visits avoid allocating `segments[*].words`.
    fn find_without_words(&self, lib: &Library, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        match self.0.find_without_words(id) {
            Err(Error::NotFound(_)) => {
                let dir = lib.meeting_dir(id)?;
                let meeting = lib.load_meeting_without_words_at(&dir)?;
                Ok((dir, meeting))
            }
            found => found,
        }
    }
}

/// How long one write goes on visiting meetings that need no change: others
/// can write soon, and unchanged sweeps take few locks.
pub(crate) const MAX_FAST_BATCH_TIME: Duration = Duration::from_millis(80);

/// Per-`WriteTx`-turn cache shared across [`visit`] calls inside one exclusive
/// library write batch so unchanged sweeps avoid re-reading every
/// `people/*/person.md` and `voiceprints.json` on each meeting. Must not
/// outlive a single write turn or a [`publish`] call.
#[derive(Default)]
pub(crate) struct VisitCache {
    vp_cache: HashMap<PersonId, broscribe_core::schema::Voiceprints>,
    people: Option<Vec<Person>>,
}

impl VisitCache {
    fn people(&mut self, lib: &Library) -> Result<&mut Vec<Person>> {
        if self.people.is_none() {
            self.people = Some(lib.list_people()?);
        }
        Ok(self.people.as_mut().expect("loaded above"))
    }

    pub(crate) fn clear(&mut self) {
        self.vp_cache.clear();
        self.people = None;
    }
}

/// Under the caller's library write: reads meeting `id` as stored now
/// (found through the pass's `meetings`), checks it is `done` and idle
/// (ignoring [`IGNORED_BUSY`] jobs) and plans it ([`plan_meeting`]). The
/// caller read `active_jobs` and checked `evidence` ([`Evidence::check`]) in
/// this same write, which has changed nothing since; before it publishes the
/// plan it asks the queue again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn visit(
    tx: &WriteTx<'_>,
    meetings: &Meetings<'_>,
    id: &MeetingId,
    evidence: &Evidence,
    thresholds: Option<&Thresholds>,
    live: &broscribe_core::config::LiveConfig,
    activity_mode: UiSpeakerNaming,
    kept_captions: &mut Option<PathBuf>,
    active_jobs: &ActiveJobSnapshot,
    cache: &mut VisitCache,
) -> Result<Visit> {
    let lib = tx.library();
    let (dir, meeting) = match meetings.find_without_words(lib, id) {
        Ok(found) => found,
        Err(Error::NotFound(_)) => return Ok(Visit::Skipped),
        Err(e) if meeting_error(&e) => return Ok(Visit::Unreadable(e)),
        Err(e) => return Err(e),
    };
    if meeting.processing.status != ProcessingStatus::Done {
        return Ok(Visit::Skipped);
    }
    match active_jobs.check_meeting_idle_except(&meeting, IGNORED_BUSY) {
        Ok(()) => {}
        Err(Error::LibraryBusy(_)) => return Ok(Visit::Busy),
        Err(e) => return Err(e),
    }
    let invitees = lib.invitees_for_suggestions();
    let has_captions = broscribe_core::cleanup::present_or_unknown(&dir.join("captions.jsonl"));
    // Caption replay only appends newly created people without mutating
    // existing entries, so rollback via `truncate` keeps the shared turn cache
    // clean across probes and meetings (same invariant as `plan_meetings`).
    let mut run_plan = |target: &Meeting, kept: &mut Option<PathBuf>| -> Result<Option<Planned>> {
        let saved_len = if has_captions {
            Some(cache.people(lib)?.len())
        } else {
            None
        };
        let res = plan_meeting(
            lib,
            &dir,
            evidence.people(),
            target,
            &evidence.model,
            thresholds,
            invitees,
            live,
            activity_mode,
            saved_len.and(cache.people.as_mut()),
            kept,
            &mut cache.vp_cache,
        );
        if let Some(len) = saved_len
            && let Some(people) = cache.people.as_mut()
        {
            people.truncate(len);
        }
        res
    };
    match run_plan(&meeting, kept_captions) {
        Ok(None) => Ok(Visit::Unchanged),
        Ok(Some(_)) => {
            // Reload the complete canonical meeting (including `words`) as a
            // save finds it, refusing conflicting folders, before
            // producing a writable `Planned`, so saving never strips word timings.
            let full = match tx.load_meeting(id) {
                Ok(m) => m,
                Err(Error::NotFound(_)) => return Ok(Visit::Skipped),
                Err(e) if meeting_error(&e) => return Ok(Visit::Unreadable(e)),
                Err(e) => return Err(e),
            };
            // `kept_captions` is per-visit state (populated by a single
            // `plan_meeting` call); reset it before re-planning on the full
            // meeting so the dry-run never leaks partial state into the commit.
            *kept_captions = None;
            match run_plan(&full, kept_captions) {
                Ok(Some(p)) => Ok(Visit::Planned(Box::new(p))),
                Ok(None) => Ok(Visit::Unchanged),
                Err(e) if meeting_error(&e) => Ok(Visit::Unreadable(e)),
                Err(e) => Err(e),
            }
        }
        Err(e) if meeting_error(&e) => Ok(Visit::Unreadable(e)),
        Err(e) => Err(e),
    }
}

/// Writes `plan` in the write that planned it: the people and samples
/// caption replay creates, the meeting and its index rows, and its weak
/// samples ([`ops::sync_rechecked_samples`]); a refresh of its search vectors is
/// queued when its windows changed. Every step is idempotent, so a retry
/// after a crash repairs what the crash left out.
pub(crate) fn publish(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    plan: Planned,
    search_confirmation: Option<&str>,
) -> Result<()> {
    if let Some(confirmation) = search_confirmation {
        tx.bind_learning_search(confirmation);
    }
    if plan.captions != CaptionWrites::default()
        || ops::effective_speakers(&plan.meeting).any(|s| s.has_caption_dispute())
    {
        let mut people = tx.library().list_people()?;
        ops::withdraw_disputed_samples_strict(tx, &plan.meeting, &people)?;
        people.extend(
            plan.captions
                .created
                .iter()
                .filter(|p| !people.iter().any(|q| q.id == p.id))
                .cloned()
                .collect::<Vec<_>>(),
        );
        crate::record::write_caption_names(tx, index, &people, &plan.captions)?;
    }
    let mut meeting = plan.meeting;
    if meeting != plan.base {
        let windows = index.window_revision(&meeting.id)?;
        ops::sync_live_promotions(tx, Some(&plan.base), &meeting, &plan.model)?;
        meeting.updated_at = broscribe_core::schema::now();
        if windows.as_deref() != Some(&broscribe_core::index::meeting_window_revision(&meeting)) {
            // Write the narrower approval before a revised transcript can
            // become visible, including after an interrupted publication.
            broscribe_core::queue::request_vectors_for_publication(
                tx,
                &TranscriptRevision::capture(&meeting)?,
                search_confirmation,
            )?;
        }
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)?;
    }
    ops::sync_rechecked_samples(tx, &meeting, &plan.changes)
}

/// What [`repair_publication`] found.
pub(crate) enum Repaired {
    /// The changes to count (none: nothing reached the meeting, or it is
    /// gone).
    Applied(Vec<ops::SpeakerChange>, Option<TranscriptRevision>),
    /// The meeting cannot be read: nothing to repair now.
    Unreadable(Error),
}

/// Finishes an interrupted publication: the changes of `flight` that the
/// meeting shows now (the speaker reads as their `after` state) reached
/// `meeting.json`, so their index rows and weak samples (added and
/// removed) are repaired (idempotent; a forgotten person gets nothing
/// back) and they are returned to be counted once. Changes the meeting does
/// not show were not written, or a later decision replaced them: they are
/// left alone and the meeting is planned again when visited. Shared by
/// [`re_resolve`] and the queue's reevaluation ([`crate::reidentify`]).
pub(crate) fn repair_publication(
    tx: &mut WriteTx<'_>,
    lib: &Library,
    flight: &InFlight,
) -> Result<Repaired> {
    let meeting = match lib.load_meeting(&flight.meeting_id) {
        Ok(m) => m,
        Err(Error::NotFound(_)) => return Ok(Repaired::Applied(Vec::new(), None)),
        Err(e) if meeting_error(&e) => return Ok(Repaired::Unreadable(e)),
        Err(e) => return Err(e),
    };
    let applied: Vec<ops::SpeakerChange> = flight
        .changes
        .iter()
        .filter(|c| {
            meeting.speaker(c.speaker_id).is_some_and(|s| {
                let now = SpeakerState::of(s);
                now.assignment == c.after.assignment && now.person_id == c.after.person_id
            })
        })
        .cloned()
        .collect();
    if applied.is_empty() {
        // Dissolving a group can change the indexed speakers without
        // changing an assignment. The window hash alone misses that case.
        if flight.changes.is_empty()
            && let Some(publication) = &flight.publication
            && *publication == TranscriptRevision::capture(&meeting)?
        {
            Index::repair_meeting(tx, &meeting, &tx.meeting_dir(&meeting.id)?)?;
        }
        return Ok(Repaired::Applied(applied, None));
    }
    let mut index = Index::open(tx.root())?;
    let revision = TranscriptRevision::capture(&meeting)?;
    let target = flight
        .publication
        .as_ref()
        .and_then(TranscriptRevision::retention_target);
    let approved = match &flight.publication {
        Some(approved) => match &target {
            Some(target) => target.matches(&meeting)?,
            None => approved.matches(&meeting)?,
        },
        None => flight.search_revision.as_deref() == Some(revision.windows()),
    };
    let approval = flight
        .search_confirmation
        .as_deref()
        .filter(|_| approved)
        .unwrap_or_default();
    tx.bind_learning_search(approval);
    broscribe_core::queue::request_vectors_for_publication(tx, &revision, Some(approval))?;
    index.upsert_meeting(tx, &meeting)?;
    ops::sync_rechecked_samples(tx, &meeting, &applied)?;
    // A legacy Search checkpoint cannot authorize retention for the
    // current speaker assignments. Carry the original revision forward.
    let retained = target
        .filter(|_| approved)
        .map(|target| target.revision().clone());
    Ok(Repaired::Applied(applied, retained))
}

/// The library-root file [`re_resolve`] records a meeting's planned
/// changes in ([`InFlight`]: IDs and assignments only, no names) before
/// publishing them, and removes in the same write once they are written.
pub const RERESOLVE_IN_FLIGHT: &str = ".reresolve-in-flight.json";

fn in_flight_path(root: &Path) -> PathBuf {
    root.join(RERESOLVE_IN_FLIGHT)
}

fn remove_in_flight(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

fn read_in_flight(lib: &Library) -> Result<Option<InFlight>> {
    match fsutil::read_json(&in_flight_path(lib.root())) {
        Ok(flight) => Ok(Some(flight)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReresolveRecovery {
    pub meeting_id: MeetingId,
    revision: String,
}

/// Disclose pending checkpoint recovery. Its original Search grant governs
/// the recovered publication.
pub fn preview_recovery(lib: &Library) -> Result<Option<ReresolveRecovery>> {
    let Some(flight) = read_in_flight(lib)? else {
        return Ok(None);
    };
    let meeting = match lib.load_meeting(&flight.meeting_id) {
        Ok(meeting) => Some(meeting),
        Err(Error::NotFound(_)) => None,
        Err(error) => return Err(error),
    };
    let revision = broscribe_core::confirmation::digest(&(&flight, meeting))?;
    Ok(Some(ReresolveRecovery {
        meeting_id: flight.meeting_id,
        revision,
    }))
}

/// Under the caller's write: repairs the publication an interrupted
/// [`re_resolve`] left (its checkpoint) and removes the checkpoint. Returns
/// what the repair counted, when anything had reached the meeting. A
/// meeting that cannot be read keeps the checkpoint and stops the run with
/// its error, as an unreadable meeting does.
fn repair_interrupted(tx: &mut WriteTx<'_>) -> Result<Option<MeetingPlan>> {
    let lib = tx.library().clone();
    let path = in_flight_path(lib.root());
    let Some(flight) = read_in_flight(&lib)? else {
        return Ok(None);
    };
    let (applied, retained) = match repair_publication(tx, &lib, &flight)? {
        Repaired::Applied(applied, retained) => (applied, retained),
        Repaired::Unreadable(e) => return Err(e),
    };
    remove_in_flight(&path)?;
    Ok((!applied.is_empty()).then(|| MeetingPlan {
        meeting_id: flight.meeting_id,
        counts: ReresolveCounts::of(&applied),
        changes: applied,
        search_publication: None,
        retention_publication: retained,
        approval: None,
    }))
}

/// Plans re-resolving every `done` meeting ([`plan_meeting`]) and writes
/// nothing, not even queue folders or lock files
/// ([`Queue::active_jobs_readonly`]): what `identity re-resolve
/// --dry-run` shows. Meetings a job works on are listed as `skipped_busy`;
/// meetings with nothing to change are left out. Every meeting is planned
/// against the saved samples minus earlier dispute withdrawals and a catalog
/// that includes the people earlier plans would create. Planned in meeting ID order, as
/// [`re_resolve`] runs them.
pub fn plan(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<Vec<MeetingPlan>> {
    plan_with_live(
        lib,
        model,
        thresholds,
        &Default::default(),
        UiSpeakerNaming::Auto,
    )
}

pub fn plan_with_live(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    live: &broscribe_core::config::LiveConfig,
    activity_mode: UiSpeakerNaming,
) -> Result<Vec<MeetingPlan>> {
    plan_meetings(lib, model, thresholds, live, activity_mode, &mut Vec::new())
}

fn plan_meetings(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    live: &broscribe_core::config::LiveConfig,
    activity_mode: UiSpeakerNaming,
    kept_unchanged: &mut Vec<PathBuf>,
) -> Result<Vec<MeetingPlan>> {
    let (mut samples, mut people) = ops::SamplePreview::load(lib, model)?;
    let mut caption_people = lib.list_people()?;
    let active_jobs = Queue::active_jobs_readonly(lib.root())?;
    let invitees = lib.invitees_for_suggestions();
    let mut vp_cache = HashMap::new();
    let mut own_weak_added = BTreeSet::new();
    let mut bindings = CaptionBindings::new();
    let mut out = Vec::new();
    for home in lib.meeting_homes(Library::load_meeting_without_words_at)? {
        let (dir, probe) = home?;
        if probe.processing.status != ProcessingStatus::Done {
            continue;
        }
        match active_jobs.check_meeting_idle_except(&probe, IGNORED_BUSY) {
            Ok(()) => {}
            Err(Error::LibraryBusy(_)) => {
                out.push(MeetingPlan::busy(probe.id.clone()));
                continue;
            }
            Err(e) => return Err(e),
        }
        let mut kept = None;
        let has_captions = broscribe_core::cleanup::present_or_unknown(&dir.join("captions.jsonl"));
        // Caption replay only appends newly created people to `caption_people`
        // without mutating existing entries, so rollback via `truncate` avoids
        // cloning the full people list on every probe meeting.
        let saved_people_len = caption_people.len();
        let probe_res = plan_meeting(
            lib,
            &dir,
            &people,
            &probe,
            model,
            thresholds,
            invitees,
            live,
            activity_mode,
            has_captions.then_some(&mut caption_people),
            &mut kept,
            &mut vp_cache,
        );
        caption_people.truncate(saved_people_len);
        let planned = match probe_res? {
            None => None,
            Some(_) => {
                // Reload the complete meeting (including `words`) so
                // `Planned::approval` hashes the exact canonical record that
                // confirmed execution writes.
                let full = lib.load_meeting_at(&dir)?;
                kept = None;
                plan_meeting(
                    lib,
                    &dir,
                    &people,
                    &full,
                    model,
                    thresholds,
                    invitees,
                    live,
                    activity_mode,
                    Some(&mut caption_people),
                    &mut kept,
                    &mut vp_cache,
                )?
            }
        };
        if let Some(p) = planned {
            remember_additions(&p.meeting, model, &people, &mut own_weak_added);
            if let Some(mut updated) =
                samples.apply(lib, model, &p.base, &p.meeting, &p.changes, &mut vp_cache)?
            {
                updated.exclude_weak_auto_samples(&own_weak_added);
                people = updated;
            }
            let mut shown = p.summary();
            shown.approval = Some(p.approval(&bindings)?);
            bind_created_people(
                &mut bindings,
                &p.base.id,
                p.captions.created.into_iter().map(Ok),
            )?;
            out.push(shown);
        } else {
            // Confirmed runs only revisit meetings with a planned write.
            kept_unchanged.extend(kept);
        }
    }
    // Use the canonical IDs for the report, including hand-edited files.
    out.sort_by(|a, b| a.meeting_id.cmp(&b.meeting_id));
    Ok(out)
}

/// Re-resolves every `done` meeting in meeting ID order, in short library
/// writes that each change at most one ([`visit`], [`publish`]): what
/// `identity re-resolve` (without `--dry-run`) and calibration run. Each
/// publication's changes are recorded first ([`RERESOLVE_IN_FLIGHT`]); a
/// publication an earlier run left unfinished is repaired before anything
/// else and listed first. Returns the meetings changed or skipped as busy,
/// in that order; a meeting that cannot be read stops it with that error,
/// as the dry run does.
pub fn re_resolve(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<Vec<MeetingPlan>> {
    re_resolve_with_live(
        lib,
        model,
        thresholds,
        &Default::default(),
        UiSpeakerNaming::Auto,
    )
}

pub fn re_resolve_with_live(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    live: &broscribe_core::config::LiveConfig,
    activity_mode: UiSpeakerNaming,
) -> Result<Vec<MeetingPlan>> {
    let repaired = lib.write(repair_interrupted)?;
    re_resolve_remaining(
        lib,
        model,
        thresholds,
        live,
        activity_mode,
        None,
        repaired,
        None,
    )
}

pub struct ReresolveAdmission {
    pub config: Config,
    pub search: String,
    /// The admitted preview, including its unchanged busy rows. With only a
    /// Search destination confirmation, there is no meeting-scope preview.
    pub preview: Option<ReresolvePreview>,
}

pub struct ReresolvePreview {
    pub meetings: Vec<MeetingPlan>,
    pub recovery: Option<ReresolveRecovery>,
    kept_captions: Vec<PathBuf>,
}

pub fn preview(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    live: &broscribe_core::config::LiveConfig,
    activity_mode: UiSpeakerNaming,
) -> Result<ReresolvePreview> {
    let mut kept_captions = Vec::new();
    Ok(ReresolvePreview {
        meetings: plan_meetings(
            lib,
            model,
            thresholds,
            live,
            activity_mode,
            &mut kept_captions,
        )?,
        recovery: preview_recovery(lib)?,
        kept_captions,
    })
}

/// Admit the confirmed consequences in the same writer that starts the
/// recheck. Subsequent writes use only its targets and revalidate their plans.
pub fn re_resolve_confirmed(
    lib: &Library,
    admit: impl FnOnce() -> Result<ReresolveAdmission>,
) -> Result<(Vec<MeetingPlan>, Config, String)> {
    let (
        repaired,
        ReresolveAdmission {
            config,
            search,
            preview,
        },
    ) = lib.write_admitted(
        || {
            let admitted = admit()?;
            if let Some(preview) = &admitted.preview
                && preview_recovery(lib)? != preview.recovery
            {
                return Err(broscribe_core::confirmation::changed());
            }
            Ok(admitted)
        },
        |tx, admitted| {
            let mut repaired = repair_interrupted(tx)?;
            // The new retention preview covers the newly planned writes.
            if admitted.preview.is_some()
                && let Some(repaired) = &mut repaired
            {
                repaired.retention_publication = None;
            }
            Ok((repaired, admitted))
        },
    )?;
    let model = &config.profile.speaker_embedding;
    let thresholds = config.thresholds(model);
    let plans = re_resolve_remaining(
        lib,
        model,
        thresholds.as_ref(),
        &config.live,
        config.readers.speaker_activity_mode(),
        Some(&search),
        repaired,
        preview,
    )?;
    Ok((plans, config, search))
}

#[allow(clippy::too_many_arguments)]
fn re_resolve_remaining(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    live: &broscribe_core::config::LiveConfig,
    activity_mode: UiSpeakerNaming,
    search_confirmation: Option<&str>,
    repaired: Option<MeetingPlan>,
    preview: Option<ReresolvePreview>,
) -> Result<Vec<MeetingPlan>> {
    let mut out: Vec<MeetingPlan> = repaired.into_iter().collect();
    let start = out.len();
    let mut targets = Vec::new();
    let mut kept_captions = Vec::new();
    if let Some(preview) = preview {
        kept_captions = preview.kept_captions;
        for shown in preview.meetings {
            if shown.counts.skipped_busy > 0 {
                out.push(shown);
            } else if let Some(approval) = shown.approval {
                targets.push((shown.meeting_id, Some(approval)));
            }
        }
    } else {
        targets.extend(lib.list_meeting_ids()?.into_iter().map(|id| (id, None)));
    }
    if targets.is_empty() {
        CleanupReceipt::publish_saved_captions(lib, &kept_captions);
        return Ok(out);
    }
    let mut evidence = Evidence::load(lib, model)?;
    let mut bindings = CaptionBindings::new();
    let meetings = Meetings::list(lib)?;
    let mut targets = targets.into_iter().peekable();
    while targets.peek().is_some() {
        lib.write_batch_turn(|tx| {
            let lib = tx.library().clone();
            // One read of the queue and of the voice evidence serves the
            // meetings that need no change; a job can still be claimed.
            let active_jobs = Queue::open(lib.root())?.active_jobs()?;
            evidence.check(&lib)?;
            let mut visit_cache = VisitCache::default();
            let started = Instant::now();
            while started.elapsed() < MAX_FAST_BATCH_TIME
                && let Some((id, approved)) = targets.next()
            {
                let mut kept = None;
                let visit = visit(
                    tx,
                    &meetings,
                    &id,
                    &evidence,
                    thresholds,
                    live,
                    activity_mode,
                    &mut kept,
                    &active_jobs,
                    &mut visit_cache,
                )?;
                if let Some(approved) = &approved {
                    bindings.retain(|_, bound| {
                        lib.load_person(&bound.profile.id)
                            .as_ref()
                            .is_ok_and(|p| *p == bound.profile)
                    });
                    let unchanged = match &visit {
                        Visit::Planned(plan) => plan.approval(&bindings)? == *approved,
                        // Report the job or the folder that prevents this write.
                        Visit::Busy | Visit::Unreadable(_) => true,
                        _ => false,
                    };
                    if !unchanged {
                        out.push(MeetingPlan::preview_changed(id));
                        continue;
                    }
                }
                let planned = matches!(visit, Visit::Planned(_));
                match visit {
                    Visit::Skipped | Visit::Unchanged => {}
                    Visit::Busy => out.push(MeetingPlan::busy(id)),
                    Visit::Unreadable(e) => return Err(e),
                    Visit::Planned(plan) => {
                        // No job can be claimed from this check to the end of
                        // the publication.
                        let done = broscribe_core::cleanup::fenced(lib.root(), || {
                            match Queue::open(lib.root())?
                                .check_meeting_idle_except(plan.base(), IGNORED_BUSY)
                            {
                                Ok(()) => {}
                                Err(Error::LibraryBusy(_)) => {
                                    kept = None;
                                    return Ok(MeetingPlan::busy(id.clone()));
                                }
                                Err(e) => return Err(e),
                            }
                            let mut summary = plan.summary();
                            // Recorded before any file is written (see
                            // `repair_interrupted`).
                            let checkpoint = in_flight_path(lib.root());
                            if checkpoint
                                .try_exists()
                                .map_err(|e| Error::io_at(&checkpoint, e))?
                            {
                                // Another command may have crashed after admission.
                                // Leave its durable checkpoint for the next recovery.
                                return Err(Error::LibraryBusy(
                                    "an interrupted speaker recheck needs recovery".into(),
                                ));
                            }
                            fsutil::write_json_atomic(
                                &checkpoint,
                                &InFlight {
                                    meeting_id: id.clone(),
                                    source: false,
                                    changes: plan.changes.clone(),
                                    search_confirmation: search_confirmation.map(str::to_owned),
                                    search_revision: Some(plan.window_revision()),
                                    publication: Some(plan.publication()?),
                                },
                            )?;
                            let mut index = Index::open(tx.root())?;
                            let created = approved.is_some().then(|| plan.captions.created.clone());
                            publish(tx, &mut index, *plan, search_confirmation)?;
                            visit_cache.clear();
                            if let Some(created) = created {
                                bind_created_people(
                                    &mut bindings,
                                    &id,
                                    created.iter().map(|p| lib.load_person(&p.id)),
                                )?;
                            }
                            summary.search_publication =
                                crate::vectors::indexed_publication(tx, &index, &id)?;
                            summary.retention_publication =
                                Some(match &summary.search_publication {
                                    Some(revision) => revision.clone(),
                                    None => TranscriptRevision::capture(&tx.load_meeting(&id)?)?,
                                });
                            remove_in_flight(&checkpoint)?;
                            evidence.own_write(&lib, &id)?;
                            Ok(summary)
                        })?;
                        out.push(done);
                    }
                }
                kept_captions.extend(kept);
                if planned {
                    // The queue and the evidence are no longer those read.
                    break;
                }
            }
            Ok(())
        })?;
    }
    CleanupReceipt::publish_saved_captions(lib, &kept_captions);
    // The recovered row, when present, stays first.
    out[start..].sort_by(|a, b| a.meeting_id.cmp(&b.meeting_id));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, mpsc};

    use broscribe_core::config::Thresholds;
    use broscribe_core::index::Index;
    use broscribe_core::schema::{Assignment, Person, VoiceprintKind};
    use broscribe_core::{MeetingId, SpeakerId, ops};

    use super::{MeetingPlan, ReresolveCounts, plan, re_resolve};
    use crate::caption_replay::tests::{caption_models, caption_named_meeting, niko, second_voice};
    use crate::testutil::Fixture;

    fn changes(plans: Vec<MeetingPlan>) -> Vec<ops::SpeakerChange> {
        plans.into_iter().flat_map(|p| p.changes).collect()
    }

    fn loose_thresholds() -> Thresholds {
        Thresholds {
            auto_name: Some(0.5),
            suggest: Some(0.3),
            margin: Some(0.0),
            merge: None,
            auto_merge: None,
        }
    }

    fn strict() -> Thresholds {
        Thresholds {
            auto_name: Some(0.99),
            suggest: Some(0.98),
            margin: Some(0.5),
            merge: None,
            auto_merge: None,
        }
    }

    /// What each write of a sweep does once it read the queue, until dropped.
    struct OnWrite;

    impl OnWrite {
        fn set(hook: impl FnMut() + 'static) -> Self {
            super::ON_EVIDENCE_CHECK.set(Some(Box::new(hook)));
            Self
        }
    }

    impl Drop for OnWrite {
        fn drop(&mut self) {
            super::ON_EVIDENCE_CHECK.set(None);
        }
    }

    /// `n` meetings. With `stale`, no sample supports their automatic name.
    fn sweep(n: u32, stale: bool) -> Fixture {
        let fx = Fixture::new();
        crate::testutil::add_other_meetings(&fx.lib, n);
        let ana = Person::new(fx.lib.new_person_id(), "Ana Example");
        fx.lib
            .write(|tx| {
                tx.save_person(&ana)?;
                for id in fx.lib.list_meeting_ids()?.into_iter().filter(|_| stale) {
                    let mut meeting = tx.load_meeting(&id)?;
                    meeting.speakers[0].assignment = Assignment::Auto;
                    meeting.speakers[0].person_id = Some(ana.id.clone());
                    tx.save_meeting(&meeting)?;
                }
                Ok(())
            })
            .unwrap();
        fx
    }

    #[test]
    fn meetings_that_need_no_change_share_one_check_of_the_voice_evidence() {
        let fx = sweep(12, false);
        let writes = Rc::new(Cell::new(0));
        let count = writes.clone();
        let _hook = OnWrite::set(move || count.set(count.get() + 1));
        let plans = re_resolve(&fx.lib, "fake", Some(&strict())).unwrap();
        assert!(plans.is_empty());
        // A slow machine may need more than one write.
        assert!((1..12).contains(&writes.get()), "{}", writes.get());
    }

    #[test]
    fn a_job_claimed_during_the_sweep_keeps_its_meeting() {
        use broscribe_core::queue::Queue;
        let fx = sweep(1, true);
        let id = fx.lib.list_meeting_ids().unwrap().remove(0);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let input = serde_json::json!({ "meeting_id": &id });
        let job = fx
            .lib
            .write(|tx| queue.enqueue(tx, "reprocess", id.as_str(), input))
            .unwrap();
        // It failed and waits for its retry: no job works on the meeting.
        let claim = move |lib: &broscribe_core::Library| {
            let probe = broscribe_platform::fakes::FakeProcessProbe::new(std::process::id());
            queue.claim(lib, &job, &probe).unwrap().unwrap()
        };
        let lease = claim(&fx.lib);
        lease.fail(&fx.lib, "synthetic failure").unwrap();
        lease.release(&fx.lib).unwrap();
        let before = fx.lib.load_meeting(&id).unwrap();
        let (lib, mut retry) = (fx.lib.clone(), None);
        let _hook = OnWrite::set(move || {
            retry.get_or_insert_with(|| claim(&lib));
        });
        let real = re_resolve(&fx.lib, "fake", Some(&strict())).unwrap();
        assert_eq!(ReresolveCounts::total(&real).skipped_busy, 1);
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), before);
    }

    #[test]
    fn a_waiting_writer_gets_its_turn_between_two_writes() {
        let fx = sweep(3, true);
        let writes = Arc::new(AtomicUsize::new(0));
        let (lib, count) = (fx.lib.clone(), writes.clone());
        let (turn_for, turn) = mpsc::channel();
        let _hook = OnWrite::set(move || {
            if count.fetch_add(1, SeqCst) == 0 {
                let (lib, seen, root) = (lib.clone(), count.clone(), lib.root().to_owned());
                let writer = std::thread::spawn(move || lib.write(|_| Ok(seen.load(SeqCst))));
                broscribe_platform::fakes::wait_for_queued_writer(&root);
                turn_for.send(writer).unwrap();
            }
        });
        let changed = re_resolve(&fx.lib, "fake", Some(&strict())).unwrap();
        assert_eq!(changed.len(), 3);
        assert_eq!(turn.recv().unwrap().join().unwrap().unwrap(), 1);
        assert_eq!(writes.load(SeqCst), 3);
    }

    /// Every folder (`None`) and file (its bytes) under `root`.
    fn files(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut out = BTreeMap::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.insert(path.clone(), None);
                    dirs.push(path);
                } else {
                    out.insert(path.clone(), Some(std::fs::read(&path).unwrap()));
                }
            }
        }
        out
    }

    fn first_voice(fx: &Fixture, id: &MeetingId) -> SpeakerId {
        let meeting = fx.lib.load_meeting(id).unwrap();
        meeting
            .segments
            .iter()
            .find(|s| s.start <= 2.0 && s.end >= 2.0)
            .and_then(|s| s.speaker)
            .unwrap()
    }

    /// The caption-named meeting, with its first voice auto-named as a
    /// person without any voice sample: strict thresholds demote it.
    fn captioned_with_stale_auto_name(fx: &Fixture) -> (MeetingId, SpeakerId, Person) {
        let id = caption_named_meeting(fx);
        let ana = Person::new(fx.lib.new_person_id(), "Synthetic Ana");
        let first = first_voice(fx, &id);
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&ana)?;
            index.upsert_person(tx, &ana)?;
            let mut meeting = tx.library().load_meeting(&id)?;
            let s = meeting.speaker_mut(first).unwrap();
            s.assignment = Assignment::Auto;
            s.person_id = Some(ana.id.clone());
            s.score = Some(0.95);
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        (id, first, ana)
    }

    #[test]
    fn a_pass_listing_reads_meetings_as_stored_now_and_finds_later_ones() {
        use broscribe_core::schema::{Meeting, ProcessingStatus, Source, now};
        let fx = Fixture::new();
        let new_meeting = || {
            let meeting = Meeting::new(fx.lib.new_meeting_id().unwrap(), Source::Import, now());
            let dir = fx
                .lib
                .write(|tx| {
                    let dir = tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)?;
                    Ok(dir)
                })
                .unwrap();
            (meeting, dir)
        };
        let (mut listed, dir) = new_meeting();
        let meetings = super::Meetings::list(&fx.lib).unwrap();
        // Changed after the listing: read as stored now.
        listed.processing.status = ProcessingStatus::Done;
        fx.lib.write(|tx| tx.save_meeting(&listed)).unwrap();
        let (found_dir, found) = meetings.find_without_words(&fx.lib, &listed.id).unwrap();
        assert_eq!(
            (found_dir, found.processing.status),
            (dir.clone(), ProcessingStatus::Done)
        );
        // Moved or created after the listing: found afresh.
        let moved = dir.with_file_name(format!("moved-{}", listed.id.short_hex()));
        std::fs::rename(&dir, &moved).unwrap();
        let (found_dir, found) = meetings.find_without_words(&fx.lib, &listed.id).unwrap();
        assert_eq!((found_dir, found.id), (moved, listed.id.clone()));
        let (later, later_dir) = new_meeting();
        let (found_dir, found) = meetings.find_without_words(&fx.lib, &later.id).unwrap();
        assert_eq!((found_dir, found.id), (later_dir, later.id));
        // Gone: not found.
        let gone = fx.lib.new_meeting_id().unwrap();
        assert!(matches!(
            meetings.find_without_words(&fx.lib, &gone),
            Err(broscribe_core::Error::NotFound(_))
        ));
    }

    fn merge_captioned(fx: &Fixture, id: &MeetingId, model: &str) -> ops::ReviewEdit {
        ops::with_index(&fx.lib, |tx, idx| {
            let m = tx.load_meeting(id)?;
            let spec = ops::plan_line_merge(&m, &[m.segments[0].id], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap()
    }

    fn with_captioned_turns(fx: &Fixture, turns: &[(Option<usize>, f64)]) -> MeetingId {
        use crate::caption_replay::tests::{caption_embeddings, import_captioned_turns};
        use broscribe_core::config::UiSpeakerNaming;

        let id = import_captioned_turns(fx, "Niko Example", turns);
        let embeddings = caption_embeddings(fx, &id);
        ops::with_index(&fx.lib, |tx, idx| {
            crate::caption_replay::realign(tx, idx, &id, &embeddings, &[], UiSpeakerNaming::Auto)
        })
        .unwrap();
        id
    }

    #[test]
    fn undo_sample_removal_after_moving_captioned_speech() {
        check_captioned_sample_removal(VoiceprintKind::Captions, Promotion::Manual);
        check_captioned_sample_removal(VoiceprintKind::Captions, Promotion::None);
        check_captioned_sample_removal(VoiceprintKind::Auto, Promotion::Manual);
    }

    #[test]
    fn undo_sample_removal_after_captions_agree_across_meetings() {
        check_captioned_sample_removal(VoiceprintKind::Captions, Promotion::Agreement);
    }

    enum Promotion {
        None,
        Manual,
        Agreement,
    }

    fn check_captioned_sample_removal(kind: VoiceprintKind, promotion: Promotion) {
        use broscribe_core::schema::Strength;

        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx).id;
        let second = second_voice(&fx, &id).id;
        let model = caption_models().embedder.model_id().to_owned();
        if matches!(promotion, Promotion::Manual) {
            ops::with_index(&fx.lib, |tx, idx| {
                ops::name_speaker(tx, idx, &id, second, person.as_str(), vec![], &model)
            })
            .unwrap();
        } else if matches!(promotion, Promotion::Agreement) {
            // The first voice supplies the comparison for agreement between
            // the two meetings' captioned turns of the second voice.
            let first = first_voice(&fx, &id);
            ops::with_index(&fx.lib, |tx, idx| {
                ops::name_speaker(tx, idx, &id, first, "Synthetic Bo", vec![], &model)
            })
            .unwrap();
            let other = with_captioned_turns(&fx, &[(Some(0), 3.0), (None, 2.0), (Some(1), 4.0)]);
            for meeting in [&id, &other] {
                assert_eq!(second_voice(&fx, meeting).assignment, Assignment::Auto);
            }
        }
        let samples = || fx.lib.load_voiceprints(&person).unwrap();
        let sample = samples()
            .embeddings
            .into_iter()
            .find(|s| s.source.kind == kind && s.source.meeting_id.as_ref() == Some(&id))
            .unwrap();
        assert_eq!(
            sample.strength == Strength::Weak,
            matches!(promotion, Promotion::None)
        );
        let mut removal = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &model, |tx, _| {
                ops::remove_voice_sample(tx, &person, &sample.id)
            })
        })
        .unwrap()
        .1
        .unwrap();
        removal.replay(&fx.lib, false).unwrap();
        assert!(samples().embeddings.contains(&sample));
        removal.replay(&fx.lib, true).unwrap();
        // A separate command moves the audio without touching this history.
        ops::with_index(&fx.lib, |tx, idx| {
            let m = tx.load_meeting(&id)?;
            let spec = ops::plan_line_merge(&m, &[m.segments[0].id], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, &model, &fx.config.live)
        })
        .unwrap();
        let after = samples();
        if kind == VoiceprintKind::Captions {
            assert!(after.explicitly_removed(&sample));
        }
        let undo = removal.replay(&fx.lib, false);
        assert!(
            !samples().embeddings.contains(&sample),
            "restored a {kind:?} sample after a transfer"
        );
        assert_eq!(undo.unwrap_err().code(), "identity_edit_changed");
        assert_eq!(samples(), after);
    }

    #[test]
    fn undo_merge_after_an_unlinked_caption_moves_to_a_corrected_speaker() {
        check_unlinked_caption(false);
    }

    #[test]
    fn undo_merge_after_competing_unlinked_captions_clear_the_conflict() {
        check_unlinked_caption(true);
    }

    fn check_unlinked_caption(competing: bool) {
        use crate::caption_replay::tests::{saved_caption, write_saved_captions};
        let fx = Fixture::new();
        let id = crate::caption_replay::tests::import_captioned(&fx, "Synthetic Kit");
        if competing {
            write_saved_captions(
                &fx,
                &id,
                saved_caption("Synthetic Sam", 0.5) + &saved_caption("Synthetic Kit", 5.5),
            );
        }
        let model = caption_models().embedder.model_id().to_owned();
        let load = || fx.lib.load_meeting(&id).unwrap();
        let first = first_voice(&fx, &id);
        let lines = load()
            .segments
            .iter()
            .map(ops::segment_fingerprint)
            .collect::<Vec<_>>();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::set_utterance_people(tx, idx, &id, &lines, Some("Synthetic Bo"), &model)
        })
        .unwrap();
        re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        let before = load();
        let mut merge = merge_captioned(&fx, &id, &model);
        re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        let refreshed = load();
        let caption = |m: &broscribe_core::schema::Meeting| {
            m.speaker(first)
                .unwrap()
                .identity_conflict
                .as_ref()
                .and_then(|c| c.unlinked_caption.clone())
        };
        assert_eq!(
            caption(&before).as_deref(),
            competing.then_some("Synthetic Sam")
        );
        assert_eq!(
            caption(&refreshed).as_deref(),
            (!competing).then_some("Synthetic Kit")
        );
        merge.replay(&fx.lib, false).unwrap();
        assert_eq!(load().speakers, before.speakers);
        assert_eq!(load().utterance_people, before.utterance_people);
        merge.replay(&fx.lib, true).unwrap();
        re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(load().speakers, refreshed.speakers);
    }

    #[test]
    fn merge_withdraws_promoted_activity_after_the_name_becomes_a_suggestion() {
        check_promoted_reader_transfer(VoiceprintKind::UiActivity);
    }

    #[test]
    fn merge_withdraws_promoted_captions_after_competing_names() {
        check_promoted_reader_transfer(VoiceprintKind::Captions);
    }

    fn promoted_reader_meetings(
        kind: VoiceprintKind,
        middle_turn: bool,
    ) -> (Fixture, MeetingId, MeetingId) {
        use crate::caption_replay::tests::{
            caption_embeddings, import_captioned_turns, saved_caption, write_saved_captions,
        };
        use broscribe_core::config::UiSpeakerNaming;
        use broscribe_readers::{ActivitySignal, ReaderEvent, SpeakerActivityEvent};
        let fx = Fixture::new();
        let model = caption_models().embedder.model_id().to_owned();
        let activity_meeting = |duration, middle: bool| {
            let mut turns = vec![(Some(0), 4.0), (None, 1.0)];
            if middle {
                turns.extend([(Some(2), 4.0), (None, 1.0)]);
            }
            let start_s = turns.iter().map(|(_, length)| length).sum::<f64>();
            turns.push((Some(1), duration));
            let id = import_captioned_turns(&fx, "Niko Example", &turns);
            let event = ReaderEvent::SpeakerActivity(SpeakerActivityEvent {
                methods: Default::default(),
                participant_key: "niko".into(),
                display_name: "Niko Example".into(),
                is_self: false,
                signal: ActivitySignal::Speaking,
                start_s,
                end_s: start_s + duration,
            });
            write_saved_captions(&fx, &id, serde_json::to_string(&event).unwrap() + "\n");
            id
        };
        let realign = |id: &MeetingId| {
            let embeddings = caption_embeddings(&fx, id);
            ops::with_index(&fx.lib, |tx, idx| {
                crate::caption_replay::realign(tx, idx, id, &embeddings, &[], UiSpeakerNaming::Auto)
            })
            .unwrap();
        };
        let captions = kind == VoiceprintKind::Captions;
        let id = if captions {
            let id = import_captioned_turns(
                &fx,
                "Niko Example",
                &[
                    (Some(0), 4.0),
                    (None, 1.0),
                    (Some(1), 4.0),
                    (None, 1.0),
                    (Some(2), 4.0),
                ],
            );
            write_saved_captions(
                &fx,
                &id,
                saved_caption("Niko Example", 5.5) + &saved_caption("Synthetic Kit", 10.5),
            );
            id
        } else {
            activity_meeting(10.0, middle_turn)
        };
        realign(&id);
        let first = first_voice(&fx, &id);
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, first, "Synthetic Bo", vec![], &model)
        })
        .unwrap();
        let other = if captions {
            crate::caption_replay::tests::import_captioned(&fx, "Niko Example")
        } else {
            activity_meeting(11.0, false)
        };
        realign(&other);
        (fx, id, other)
    }

    #[test]
    fn grouped_reader_removal_checks_the_group_name_for_an_automatic_member() {
        check_grouped_reader_removal(
            VoiceprintKind::Captions,
            ReaderWithdrawal::Remove,
            GroupChange::Rename,
        );
    }

    #[test]
    fn grouped_reader_removal_checks_the_group_name_for_a_suggested_member() {
        check_grouped_reader_removal(
            VoiceprintKind::UiActivity,
            ReaderWithdrawal::Remove,
            GroupChange::Rename,
        );
    }

    #[test]
    fn undo_merge_checks_the_group_with_the_caption_sample_it_would_restore() {
        check_grouped_reader_removal(
            VoiceprintKind::Captions,
            ReaderWithdrawal::MergeLastTurn,
            GroupChange::Rename,
        );
    }

    #[test]
    fn undo_merge_checks_the_group_for_a_suggested_member_with_promoted_activity() {
        check_grouped_reader_removal(
            VoiceprintKind::UiActivity,
            ReaderWithdrawal::MergeLastTurn,
            GroupChange::Rename,
        );
    }

    #[test]
    fn grouped_reader_removal_after_the_renamed_group_is_unconfirmed() {
        check_grouped_reader_removal(
            VoiceprintKind::Captions,
            ReaderWithdrawal::Remove,
            GroupChange::Unconfirm,
        );
    }

    #[test]
    fn grouped_reader_removal_after_the_renamed_person_is_forgotten() {
        check_grouped_reader_removal(
            VoiceprintKind::Captions,
            ReaderWithdrawal::Remove,
            GroupChange::Forget,
        );
    }

    #[test]
    fn undo_merge_after_the_group_is_renamed_and_unconfirmed() {
        check_grouped_reader_removal(
            VoiceprintKind::Captions,
            ReaderWithdrawal::MergeLastTurn,
            GroupChange::Unconfirm,
        );
    }

    #[test]
    fn undo_merge_with_an_earlier_group_name_conflict_leaves_the_sample_out() {
        check_grouped_reader_removal(
            VoiceprintKind::UiActivity,
            ReaderWithdrawal::MergeLastTurn,
            GroupChange::NamedBeforeMerge,
        );
    }

    #[test]
    fn undo_merge_with_an_earlier_member_name_conflict_leaves_the_sample_out() {
        check_grouped_reader_removal(
            VoiceprintKind::UiActivity,
            ReaderWithdrawal::MergeLastTurn,
            GroupChange::MemberMatchedBeforeMerge,
        );
    }

    enum GroupChange {
        NamedBeforeMerge,
        MemberMatchedBeforeMerge,
        Rename,
        Unconfirm,
        Forget,
    }

    enum ReaderWithdrawal {
        Remove,
        MergeLastTurn,
    }

    fn check_grouped_reader_removal(
        kind: VoiceprintKind,
        withdrawal: ReaderWithdrawal,
        change: GroupChange,
    ) {
        use broscribe_core::{
            config::UiSpeakerNaming,
            schema::{GroupOrigin, Strength},
        };

        let (fx, id, other) =
            promoted_reader_meetings(kind, matches!(withdrawal, ReaderWithdrawal::MergeLastTurn));
        let model = caption_models().embedder.model_id().to_owned();
        let load = || fx.lib.load_meeting(&id).unwrap();
        let first = first_voice(&fx, &id);
        let bo = load()
            .speaker(first)
            .unwrap()
            .named_person()
            .unwrap()
            .clone();
        // The middle turn separates the group's two lines. Merging the
        // last turn into it leaves the first speaker's own speech intact.
        let (member, person) = match withdrawal {
            ReaderWithdrawal::Remove => (second_voice(&fx, &id).id, niko(&fx).id),
            ReaderWithdrawal::MergeLastTurn => {
                let m = load();
                let last = m.segments.last().unwrap().speaker.unwrap();
                let person = m
                    .speaker(last)
                    .unwrap()
                    .named_person()
                    .cloned()
                    .unwrap_or_else(|| niko(&fx).id);
                (last, person)
            }
        };
        let mut expected = Assignment::Auto;
        if kind == VoiceprintKind::UiActivity {
            let mut thresholds = strict();
            if matches!(change, GroupChange::MemberMatchedBeforeMerge) {
                // Correct the other meeting. Its second voice now matches
                // Kit, while Niko still holds the first meeting's sample.
                let niko_speaker = first_voice(&fx, &other);
                let kit_speaker = second_voice(&fx, &other).id;
                ops::with_index(&fx.lib, |tx, idx| {
                    ops::name_speaker(
                        tx,
                        idx,
                        &other,
                        kit_speaker,
                        "Synthetic Kit",
                        vec![],
                        &model,
                    )?;
                    ops::name_speaker(
                        tx,
                        idx,
                        &other,
                        niko_speaker,
                        person.as_str(),
                        vec![],
                        &model,
                    )
                })
                .unwrap();
                thresholds.margin = Some(0.1);
            } else {
                thresholds.auto_name = None;
                expected = Assignment::Suggested;
            }
            super::re_resolve_with_live(
                &fx.lib,
                &model,
                Some(&thresholds),
                &fx.config.live,
                UiSpeakerNaming::Off,
            )
            .unwrap();
        }
        let name = |who: &str| {
            ops::with_index(&fx.lib, |tx, idx| {
                ops::name_speaker(tx, idx, &id, first, who, vec![], &model)
            })
            .unwrap()
        };
        let group_name = if matches!(change, GroupChange::NamedBeforeMerge) {
            &bo
        } else {
            &person
        };
        name(group_name.as_str());
        let fence = ops::SpeakerFence::of(&load());
        ops::with_index(&fx.lib, |tx, idx| {
            ops::group_speakers(
                tx,
                idx,
                &id,
                first,
                &[member],
                GroupOrigin::User,
                &fence,
                &model,
                None,
            )
        })
        .unwrap();
        // Confirm the group before removal so a later rename leaves the
        // member's recording-time override unchanged.
        name(group_name.as_str());
        let grouped = load();
        assert_eq!(
            grouped.speaker(first).unwrap().named_person(),
            Some(group_name)
        );
        assert_eq!(ops::effective_speaker(&grouped, member), first);
        assert_eq!(grouped.speaker(member).unwrap().assignment, expected);
        if matches!(change, GroupChange::MemberMatchedBeforeMerge) {
            let frozen = grouped.speaker(member).unwrap();
            assert_eq!(
                frozen.auto_source,
                Some(broscribe_core::schema::AutoNameSource::Voice)
            );
            assert_ne!(frozen.named_person().unwrap(), &person);
        }
        let samples = || fx.lib.load_voiceprints(&person).unwrap();
        let sample = samples()
            .embeddings
            .into_iter()
            .find(|p| p.source.kind == kind && p.source.meeting_id.as_ref() == Some(&id))
            .unwrap();
        assert_eq!(sample.source.speaker_id, Some(member));
        if matches!(withdrawal, ReaderWithdrawal::Remove) || kind == VoiceprintKind::UiActivity {
            assert_eq!(sample.strength, Strength::Confirmed);
        }
        let mut removal = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &model, |tx, idx| {
                match withdrawal {
                    ReaderWithdrawal::Remove => {
                        ops::remove_voice_sample(tx, &person, &sample.id)?;
                    }
                    ReaderWithdrawal::MergeLastTurn => {
                        let spec = ops::plan_line_merge(
                            &grouped,
                            &[grouped.segments[1].id],
                            ops::MergeKeep::First,
                        )?;
                        ops::merge_transcript_lines(tx, idx, &id, &spec, &model, &fx.config.live)?;
                    }
                }
                Ok(())
            })
        })
        .unwrap()
        .1
        .unwrap();
        let sample_absent = || !samples().embeddings.iter().any(|p| p.id == sample.id);
        assert!(sample_absent());
        let withdrawn = load();
        removal.replay(&fx.lib, false).unwrap();
        if matches!(
            change,
            GroupChange::NamedBeforeMerge | GroupChange::MemberMatchedBeforeMerge
        ) {
            assert_ne!(person, bo);
            assert!(grouped.utterance_people.is_empty());
            assert_eq!(load().segments, grouped.segments);
            assert_eq!(load().speakers, grouped.speakers);
            assert!(sample_absent());
            removal.replay(&fx.lib, true).unwrap();
            assert_eq!(load().segments, withdrawn.segments);
            assert!(sample_absent());
            return;
        }
        assert!(samples().embeddings.contains(&sample));
        removal.replay(&fx.lib, true).unwrap();
        let before_rename = load();
        name(bo.as_str());
        assert_eq!(load().speaker(first).unwrap().named_person(), Some(&bo));
        match change {
            GroupChange::NamedBeforeMerge
            | GroupChange::MemberMatchedBeforeMerge
            | GroupChange::Rename => {}
            GroupChange::Unconfirm => {
                ops::with_index(&fx.lib, |tx, idx| {
                    ops::unconfirm_speaker(tx, idx, &id, first, Some(bo.as_str()), &model, None)
                })
                .unwrap();
            }
            GroupChange::Forget => {
                ops::with_index(&fx.lib, |tx, idx| ops::forget_person(tx, idx, bo.as_str()))
                    .unwrap();
            }
        }
        let after = load();
        assert_eq!(ops::effective_speaker(&after, member), first);
        if !matches!(change, GroupChange::Rename) {
            assert!(after.speaker(first).unwrap().named_person().is_none());
        }
        assert_eq!(after.speaker(member), before_rename.speaker(member));
        let removed = samples();
        let undo = removal.replay(&fx.lib, false);
        let current = load();
        ops::check_overlay(
            &current,
            Some(&ops::caption_proven(&fx.lib, &current).unwrap()),
        )
        .unwrap();
        assert_eq!(undo.unwrap_err().code(), "identity_edit_changed");
        assert_eq!(samples(), removed);
        assert_eq!(load(), after);
    }

    #[test]
    fn repaired_reader_profile_cannot_teach_speech_moved_while_unreadable() {
        let (fx, id, other) = promoted_reader_meetings(VoiceprintKind::UiActivity, false);
        let model = caption_models().embedder.model_id().to_owned();
        let person = niko(&fx).id;
        let second = second_voice(&fx, &id).id;
        // A later voice check no longer matches anyone. The cross-meeting
        // promotion survives even though the speaker no longer names Niko.
        fx.lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                ops::apply_resolution(
                    meeting.speaker_mut(second).unwrap(),
                    &broscribe_core::identity::Resolution {
                        assignment: Assignment::None,
                        person_id: None,
                        score: None,
                        runner_up_score: None,
                    },
                );
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let evidence = |exclude: &MeetingId| {
            ops::load_person_samples(&fx.lib, &model)
                .unwrap()
                .for_benchmark(exclude)
                .all()
                .iter()
                .find(|p| p.person_id == person)
                .map_or(0, |p| p.confirmed.len())
        };
        assert_eq!(evidence(&other), 1);
        let path = fx
            .lib
            .person_dir(&person)
            .join(broscribe_core::paths::VOICEPRINTS_JSON);
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{").unwrap();
        let mut merge = merge_captioned(&fx, &id, &model);
        std::fs::write(&path, &original).unwrap();
        assert_eq!(evidence(&other), 0);
        assert_eq!(evidence(&id), 1);
        merge.replay(&fx.lib, false).unwrap();
        assert_eq!(evidence(&other), 1);
        merge.replay(&fx.lib, true).unwrap();
        assert_eq!(evidence(&other), 0);
    }

    fn check_promoted_reader_transfer(kind: VoiceprintKind) {
        use broscribe_core::{config::UiSpeakerNaming, schema::Strength};

        let (fx, id, other) = promoted_reader_meetings(kind, false);
        let model = caption_models().embedder.model_id().to_owned();
        let person = niko(&fx).id;
        let samples = || {
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .into_iter()
                .filter(|s| s.source.kind == kind && s.strength == Strength::Confirmed)
                .collect::<Vec<_>>()
        };
        assert_eq!(samples().len(), 2);
        if kind == VoiceprintKind::Captions {
            // Neither caption wins the combined turn after re-identification.
            ops::with_index(&fx.lib, |tx, idx| {
                let m = tx.load_meeting(&id)?;
                let spec = ops::plan_line_merge(&m, &[m.segments[1].id], ops::MergeKeep::First)?;
                ops::merge_transcript_lines(tx, idx, &id, &spec, &model, &fx.config.live)
            })
            .unwrap();
        }
        let thresholds = Thresholds {
            auto_name: None,
            ..strict()
        };
        let recheck = || {
            super::re_resolve_with_live(
                &fx.lib,
                &model,
                Some(&thresholds),
                &fx.config.live,
                UiSpeakerNaming::Off,
            )
            .unwrap()
        };
        recheck();
        let second = second_voice(&fx, &id);
        assert_eq!(second.assignment, Assignment::Suggested);
        let before = samples();
        assert_eq!(before.len(), 2);
        let sample = before
            .iter()
            .find(|p| p.source.meeting_id.as_ref() == Some(&id))
            .unwrap();
        let mut removal = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &model, |tx, _| {
                ops::remove_voice_sample(tx, &person, &sample.id)
            })
        })
        .unwrap()
        .1
        .unwrap();
        removal.replay(&fx.lib, false).unwrap();
        assert_eq!(samples(), before);
        removal.replay(&fx.lib, true).unwrap();
        recheck();
        assert_eq!(samples().len(), 1);
        removal.replay(&fx.lib, false).unwrap();
        assert_eq!(samples(), before);
        let mut merge = merge_captioned(&fx, &id, &model);
        assert!(
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(second.id)
                .is_none()
        );
        assert_eq!(samples().len(), 1);
        assert_eq!(samples()[0].source.meeting_id.as_ref(), Some(&other));
        merge.replay(&fx.lib, false).unwrap();
        assert_eq!(samples(), before);
        merge.replay(&fx.lib, true).unwrap();
        assert_eq!(samples().len(), 1);
        merge.replay(&fx.lib, false).unwrap();
        removal.replay(&fx.lib, true).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::reject_suggestion(
                tx,
                idx,
                &id,
                second.id,
                Some(person.as_str()),
                &model,
                Some(&thresholds),
            )
        })
        .unwrap();
        let rejected = fx.lib.load_voiceprints(&person).unwrap();
        assert_eq!(
            removal.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_voiceprints(&person).unwrap(), rejected);
    }

    #[test]
    fn undo_merge_after_competing_captions_clear_the_kept_name() {
        use crate::caption_replay::tests::{
            caption_embeddings, import_captioned, saved_caption, write_saved_captions,
        };
        use broscribe_core::config::UiSpeakerNaming;

        let fx = Fixture::new();
        let id = import_captioned(&fx, "Niko Example");
        write_saved_captions(
            &fx,
            &id,
            saved_caption("Synthetic Kit", 0.5) + &saved_caption("Niko Example", 5.5),
        );
        let embeddings = caption_embeddings(&fx, &id);
        let realign = || {
            ops::with_index(&fx.lib, |tx, idx| {
                crate::caption_replay::realign(
                    tx,
                    idx,
                    &id,
                    &embeddings,
                    &[],
                    UiSpeakerNaming::Auto,
                )
            })
            .unwrap()
        };
        realign();
        let model = caption_models().embedder.model_id().to_owned();
        let load = || fx.lib.load_meeting(&id).unwrap();
        let first = first_voice(&fx, &id);
        let proven = || ops::caption_proven(&fx.lib, &load()).unwrap();
        let before = proven();
        assert_eq!(before.len(), 2);
        let samples = || fx.lib.load_voiceprints(&before[&first]).unwrap().embeddings;
        let original = samples();
        let mut merge = merge_captioned(&fx, &id, &model);
        assert_eq!(samples(), original);
        re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(load().speaker(first).unwrap().assignment, Assignment::None);
        assert!(samples().is_empty());
        merge.replay(&fx.lib, false).unwrap();
        assert_eq!(proven(), before);
        assert_eq!(samples(), original);

        // Removing the caption sample in People is independent of the merge.
        merge.replay(&fx.lib, true).unwrap();
        let caption = original
            .iter()
            .find(|p| p.source.kind == VoiceprintKind::Captions)
            .unwrap();
        ops::with_index(&fx.lib, |tx, _| {
            ops::remove_voice_sample(tx, &before[&first], &caption.id)
        })
        .unwrap();
        re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        merge.replay(&fx.lib, false).unwrap();
        assert!(!proven().contains_key(&first));
        assert!(samples().iter().all(|p| p.id != caption.id));
        realign();
        assert!(!proven().contains_key(&first));
    }

    #[test]
    fn undo_merge_after_previously_rejected_caption_is_replayed() {
        check_rejected_caption(false);
        check_rejected_caption(true);
    }

    fn check_rejected_caption(grouped: bool) {
        let fx = Fixture::new();
        let id = if grouped {
            with_captioned_turns(
                &fx,
                &[
                    (Some(0), 4.0),
                    (None, 1.0),
                    (Some(1), 4.0),
                    (None, 1.0),
                    (Some(2), 2.5),
                ],
            )
        } else {
            caption_named_meeting(&fx)
        };
        let person = niko(&fx).id;
        let first = first_voice(&fx, &id);
        let model = caption_models().embedder.model_id().to_owned();
        let load = || fx.lib.load_meeting(&id).unwrap();
        let target = if grouped {
            load().segments.last().unwrap().speaker.unwrap()
        } else {
            first
        };
        ops::with_index(&fx.lib, |tx, idx| {
            ops::reject_suggestion(tx, idx, &id, target, Some(person.as_str()), &model, None)
        })
        .unwrap();
        if grouped {
            let fence = ops::SpeakerFence::of(&load());
            ops::with_index(&fx.lib, |tx, idx| {
                ops::group_speakers(
                    tx,
                    idx,
                    &id,
                    first,
                    &[target],
                    broscribe_core::schema::GroupOrigin::User,
                    &fence,
                    &model,
                    None,
                )
            })
            .unwrap();
            assert_eq!(ops::effective_speaker(&load(), target), first);
        }
        let before = load();
        let mut merge = merge_captioned(&fx, &id, &model);
        re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        let refreshed = load();
        let conflict = refreshed
            .speaker(first)
            .unwrap()
            .identity_conflict
            .as_ref()
            .unwrap();
        assert!(conflict.rejected);
        assert_eq!(conflict.candidate, Some(person));
        merge.replay(&fx.lib, false).unwrap();
        assert_eq!(load().speakers, before.speakers);
    }

    #[test]
    fn undo_merge_after_saved_captions_name_the_kept_speaker() {
        use broscribe_core::schema::AutoNameSource;

        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx).id;
        let first = first_voice(&fx, &id);
        let load = || fx.lib.load_meeting(&id).unwrap();
        let samples = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
        let before = load();
        let original = samples();
        assert_eq!(before.speaker(first).unwrap().assignment, Assignment::None);
        assert!(
            original
                .iter()
                .any(|s| s.source.kind == VoiceprintKind::Captions)
        );
        let model = caption_models().embedder.model_id().to_owned();
        let mut merge = merge_captioned(&fx, &id, &model);
        let merged = load();
        assert!(samples().is_empty());
        let refresh = || {
            re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
            let m = load();
            let kept = m.speaker(first).unwrap();
            assert_eq!(kept.auto_source, Some(AutoNameSource::Captions));
            assert_eq!(kept.named_person(), Some(&person));
            assert!(samples().iter().any(|s| {
                s.source.kind == VoiceprintKind::Auto && s.source.speaker_id == Some(first)
            }));
        };
        refresh();
        merge.replay(&fx.lib, false).unwrap();
        assert_eq!(load().speakers, before.speakers);
        assert_eq!(samples(), original);
        re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        merge.replay(&fx.lib, true).unwrap();
        assert_eq!(load().speakers, merged.speakers);
        assert!(samples().is_empty());

        refresh();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::reject_suggestion(tx, idx, &id, first, Some(person.as_str()), &model, None)
        })
        .unwrap();
        let rejected = load();
        let prints = fx.lib.load_voiceprints(&person).unwrap();
        assert_eq!(
            merge.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(load(), rejected);
        assert_eq!(fx.lib.load_voiceprints(&person).unwrap(), prints);
    }

    #[test]
    fn reresolve_keeps_caption_names_and_caption_samples_after_recalibration() {
        let fx = Fixture::new();
        let id = caption_named_meeting(&fx);
        let person = niko(&fx);
        let caption_samples = || {
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .into_iter()
                .filter(|v| v.source.kind == VoiceprintKind::Captions)
                .collect::<Vec<_>>()
        };
        let before = caption_samples();
        assert_eq!(before.len(), 1);
        let model = caption_models().embedder.model_id().to_owned();
        // Strict new thresholds: the resolver alone (which leaves out this
        // meeting's own samples) cannot name the speaker.
        let strict = strict();
        let changes = changes(re_resolve(&fx.lib, &model, Some(&strict)).unwrap());
        assert!(changes.is_empty(), "{changes:?}");
        let speaker = second_voice(&fx, &id);
        assert_eq!(speaker.person_id.as_ref(), Some(&person.id));
        assert_eq!(speaker.assignment, Assignment::Auto);
        let after = caption_samples();
        assert_eq!(
            after.iter().map(|v| &v.id).collect::<Vec<_>>(),
            before.iter().map(|v| &v.id).collect::<Vec<_>>()
        );
        assert_eq!(after[0].vector_b64, before[0].vector_b64);
    }

    /// Re-resolution keeps the paired microphone's segment-level decisions:
    /// a recorded headphones meeting's "Unknown (mic)" speaker stays
    /// unassigned even when loose thresholds would name its track-wide
    /// centroid (finalization's `resolve_identities` policy).
    #[test]
    fn reresolve_leaves_unknown_paired_mic_speech_unassigned() {
        use broscribe_core::SpeakerId;
        use broscribe_core::schema::{
            Centroid, Meeting, Person, ProcessingStatus, Source, Speaker, Strength, Track,
            TrackRole,
        };
        let fx = Fixture::new();
        let remote = Person::new(fx.lib.new_person_id(), "Synthetic Remote");
        let mut meeting = Meeting::new(
            fx.lib.new_meeting_id().unwrap(),
            Source::Recording,
            broscribe_core::schema::now(),
        );
        meeting.setup = Some("headphones".into());
        meeting.processing.status = ProcessingStatus::Done;
        meeting.tracks = vec![
            Track {
                id: "t0".into(),
                role: TrackRole::Mic,
            },
            Track {
                id: "t1".into(),
                role: TrackRole::System,
            },
        ];
        for (number, track, vector) in [(1, "t0", [1.0, 0.0]), (2, "t1", [0.0, 1.0])] {
            let mut speaker = Speaker::new(SpeakerId::new(number).unwrap(), track);
            speaker.centroid = Some(Centroid::new("fake", &vector, 1));
            speaker.talk_s = 3.0;
            meeting.speakers.push(speaker);
        }
        // A confirmed sample from elsewhere that matches the mic speaker.
        let mut voiceprint = ops::weak_sample(&meeting, SpeakerId::new(1).unwrap(), &remote.id)
            .unwrap()
            .unwrap();
        voiceprint.source.meeting_id = None;
        voiceprint.strength = Strength::Confirmed;
        fx.lib
            .write(|tx| {
                tx.save_person(&remote)?;
                tx.upsert_voiceprints(&remote.id, vec![voiceprint])?;
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let loose = Thresholds {
            auto_name: Some(0.1),
            suggest: Some(0.05),
            margin: Some(0.0),
            merge: None,
            auto_merge: None,
        };
        let changes = changes(re_resolve(&fx.lib, "fake", Some(&loose)).unwrap());
        let saved = fx.lib.load_meeting(&meeting.id).unwrap();
        let unknown = saved.speaker(SpeakerId::new(1).unwrap()).unwrap();
        assert_eq!(unknown.assignment, Assignment::None);
        assert!(unknown.person_id.is_none());
        assert!(
            changes.iter().all(|c| c.speaker_id != unknown.id),
            "{changes:?}"
        );
        assert_eq!(
            fx.lib
                .load_voiceprints(&remote.id)
                .unwrap()
                .embeddings
                .len(),
            1,
            "no weak sample from unverified mic speech"
        );
    }

    /// `identity re-resolve --dry-run` writes nothing (every library file
    /// byte-identical), and its counts are the real run's; the caption
    /// name survives both, the sample-less auto name is demoted.
    #[test]
    fn dry_run_writes_nothing_and_counts_like_the_real_run() {
        let fx = Fixture::new();
        let (id, first, _) = captioned_with_stale_auto_name(&fx);
        let model = caption_models().embedder.model_id().to_owned();
        let person = niko(&fx);
        // Snapshot before the first dry run: it creates nothing at all.
        let before = files(fx.lib.root());
        let dry = plan(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(files(fx.lib.root()), before, "a dry run writes nothing");
        let expected = ReresolveCounts {
            demoted: 1,
            cleared: 1,
            ..ReresolveCounts::default()
        };
        assert_eq!(ReresolveCounts::total(&dry), expected);
        assert_eq!(dry.len(), 1);
        assert_eq!(dry[0].meeting_id, id);

        let real = re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(
            real.iter()
                .map(|p| (&p.meeting_id, p.counts))
                .collect::<Vec<_>>(),
            dry.iter()
                .map(|p| (&p.meeting_id, p.counts))
                .collect::<Vec<_>>()
        );
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let demoted = meeting.speaker(first).unwrap();
        assert_eq!(demoted.assignment, Assignment::None);
        assert!(demoted.person_id.is_none());
        let named = second_voice(&fx, &id);
        assert_eq!(named.person_id.as_ref(), Some(&person.id));
        assert_eq!(named.assignment, Assignment::Auto);

        // Idempotent: nothing left to change.
        assert!(plan(&fx.lib, &model, Some(&strict())).unwrap().is_empty());
        assert!(
            re_resolve(&fx.lib, &model, Some(&strict()))
                .unwrap()
                .is_empty()
        );
    }

    /// A naming written between a dry run and the real run is kept: the
    /// real run plans each meeting under the write that publishes it (no
    /// demotion counted). The naming's reevaluation request does not make
    /// the meeting busy.
    #[test]
    fn naming_after_a_dry_run_is_kept() {
        let fx = Fixture::new();
        let (id, first, ana) = captioned_with_stale_auto_name(&fx);
        let model = caption_models().embedder.model_id().to_owned();
        let dry = plan(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(ReresolveCounts::total(&dry).demoted, 1);

        ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(tx, index, &id, first, ana.id.as_str(), Vec::new(), &model)
        })
        .unwrap();

        let real = re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(ReresolveCounts::total(&real).demoted, 0);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let s = meeting.speaker(first).unwrap();
        assert_eq!(s.assignment, Assignment::Confirmed);
        assert_eq!(s.person_id.as_ref(), Some(&ana.id));
    }

    /// Meetings a job works on are counted and left alone, in the dry run
    /// and the real run.
    #[test]
    fn busy_meetings_are_skipped() {
        let fx = Fixture::new();
        let (id, first, ana) = captioned_with_stale_auto_name(&fx);
        let model = caption_models().embedder.model_id().to_owned();
        fx.lib
            .write(|tx| {
                broscribe_core::queue::Queue::open(tx.root())?
                    .enqueue(
                        tx,
                        "reprocess",
                        id.as_str(),
                        serde_json::json!({ "meeting_id": id.as_str() }),
                    )
                    .map(|_| ())
            })
            .unwrap();
        let busy = ReresolveCounts {
            skipped_busy: 1,
            ..ReresolveCounts::default()
        };
        let dry = plan(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(ReresolveCounts::total(&dry), busy);
        let real = re_resolve(&fx.lib, &model, Some(&strict())).unwrap();
        assert_eq!(ReresolveCounts::total(&real), busy);
        let s = fx
            .lib
            .load_meeting(&id)
            .unwrap()
            .speaker(first)
            .cloned()
            .unwrap();
        assert_eq!(s.assignment, Assignment::Auto);
        assert_eq!(s.person_id.as_ref(), Some(&ana.id));
    }

    #[test]
    fn confirmed_recheck_keeps_its_admitted_targets_and_search_publications() {
        use broscribe_core::config::ProviderConfig;
        use broscribe_core::queue::{Queue, VECTORS_KIND};
        use broscribe_core::schema::{
            Centroid, Meeting, ProcessingStatus, Segment, Source, Speaker, now,
        };

        let fx = Fixture::new();
        let person = Person::new(fx.lib.new_person_id(), "Synthetic Ana");
        let add_target = |hex: &str| {
            let id = MeetingId::parse(&format!("m-{hex}")).unwrap();
            let mut meeting = Meeting::new(id.clone(), Source::Import, now());
            meeting.processing.status = ProcessingStatus::Done;
            let sid = SpeakerId::new(1).unwrap();
            let mut speaker = Speaker::new(sid, "t0");
            speaker.centroid = Some(Centroid::new("fake", &[1.0, 0.0], 1));
            speaker.assignment = Assignment::Auto;
            speaker.person_id = Some(person.id.clone());
            speaker.talk_s = 5.0;
            meeting.speakers.push(speaker);
            meeting.segments = vec![Segment {
                original_text: None,
                id: 1,
                track: "t0".into(),
                start: 0.0,
                end: 5.0,
                speaker: Some(sid),
                text: format!("Prior synthetic excerpt {hex}"),
                words: Vec::new(),
                speech_overlap: Vec::new(),
            }];
            ops::with_index(&fx.lib, |tx, index| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
            // Leave a missing Search refresh, which is exactly what would
            // send this meeting's excerpt if the new plan were published.
            meeting.segments[0].text = format!("Synthetic excerpt {hex}");
            fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
            id
        };
        fx.lib.write(|tx| tx.save_person(&person)).unwrap();
        let ready = add_target("000001");
        let busy = add_target("000002");
        let edited = add_target("000003");
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    "reprocess",
                    busy.as_str(),
                    serde_json::json!({ "meeting_id": busy }),
                )
            })
            .unwrap();
        let approved = fx
            .lib
            .admit(|| {
                super::preview(
                    &fx.lib,
                    "fake",
                    Some(&strict()),
                    &Default::default(),
                    super::UiSpeakerNaming::Auto,
                )
            })
            .unwrap();
        assert_eq!(ReresolveCounts::total(&approved.meetings).skipped_busy, 1);
        assert_eq!(ReresolveCounts::total(&approved.meetings).demoted, 2);

        // The confirmation transaction has ended. A busy meeting becomes
        // idle, an admitted meeting keeps its assignment but gains different
        // search text, and a new meeting appears before the pass visits them.
        let busy_before = fx.lib.load_meeting(&busy).unwrap();
        let edited_before = ops::with_index(&fx.lib, |tx, index| {
            queue.revoke(tx, &job, &fx.probe)?;
            let mut meeting = tx.load_meeting(&edited)?;
            meeting.segments[0].text = "Different synthetic excerpt".into();
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)?;
            Ok(meeting)
        })
        .unwrap();
        let arrived = add_target("000004");
        let arrived_before = fx.lib.load_meeting(&arrived).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = fx.config.clone();
        let provider = "openai-embeddings";
        config.profile.text_embedding = provider.into();
        config.providers.insert(
            provider.into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(now()),
                base_url: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
                model: Some("synthetic-search".into()),
                ..Default::default()
            },
        );
        let data = fx._tmp.path();
        config.save(data).unwrap();
        let approval = crate::vectors::search_confirmation(&config, data).unwrap();

        let results = super::re_resolve_remaining(
            &fx.lib,
            "fake",
            Some(&strict()),
            &Default::default(),
            super::UiSpeakerNaming::Auto,
            Some(&approval),
            None,
            Some(approved),
        )
        .unwrap();
        assert_eq!(fx.lib.load_meeting(&busy).unwrap(), busy_before);
        assert_eq!(fx.lib.load_meeting(&edited).unwrap(), edited_before);
        assert_eq!(fx.lib.load_meeting(&arrived).unwrap(), arrived_before);
        assert_eq!(ReresolveCounts::total(&results).skipped_busy, 1);
        assert_eq!(ReresolveCounts::total(&results).skipped_preview_changed, 1);
        assert_eq!(ReresolveCounts::total(&results).demoted, 1);
        let search: Vec<_> = results
            .iter()
            .filter_map(|row| row.search_publication.clone())
            .collect();
        assert_eq!(search.len(), 1);
        assert_eq!(search[0].meeting(), &ready);
        let retention: Vec<_> = results
            .iter()
            .filter_map(|row| row.retention_publication.as_ref())
            .collect();
        assert_eq!(retention.len(), 1);
        assert_eq!(retention[0].meeting(), &ready);
        let jobs = queue.list(VECTORS_KIND).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].meeting_id(), Some(ready));
        assert_eq!(jobs[0].input["search_confirmation"], approval);

        listener.set_nonblocking(true).unwrap();
        let receiver = listener.try_clone().unwrap();
        let request = std::thread::spawn(move || receive_search_request(&receiver));
        crate::vectors::refresh_publications_bound(
            &fx.lib,
            &search,
            &config,
            &approval,
            data,
            &broscribe_platform::fakes::FakeSecretStore::default(),
            &fx.execution,
        )
        .unwrap();
        assert_eq!(
            request.join().unwrap()["input"],
            serde_json::json!(["Synthetic excerpt 000001"])
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    fn receive_search_request(listener: &std::net::TcpListener) -> serde_json::Value {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("expected a Search request: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut len = 0;
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line).unwrap(),
                0,
                "missing HTTP headers"
            );
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = value.trim().parse().unwrap();
            }
            if line == "\r\n" {
                break;
            }
        }
        let mut payload = vec![0; len];
        reader.read_exact(&mut payload).unwrap();
        let reply = r#"{"data":[{"index":0,"embedding":[1,0]}]}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        serde_json::from_slice(&payload).unwrap()
    }

    #[test]
    fn confirmed_recheck_reuses_the_caption_person_across_meetings() {
        use crate::caption_replay::tests::{import_captioned, import_captioned_turns};

        let fx = Fixture::new();
        let first = import_captioned(&fx, "Synthetic Niko");
        let second = import_captioned_turns(
            &fx,
            "Synthetic Niko",
            &[(Some(0), 4.0), (None, 1.0), (Some(1), 4.0), (None, 2.0)],
        );
        assert_ne!(first, second);
        let mut config = fx.config.clone();
        config.profile.speaker_embedding = caption_models().embedder.model_id().to_owned();
        let meetings = plan(&fx.lib, &config.profile.speaker_embedding, None).unwrap();
        assert_eq!(ReresolveCounts::total(&meetings).auto_named, 2);

        // A second folder ending with a meeting's ID, as an interrupted
        // restore leaves it, stops that recheck before it creates anyone.
        let blocked = [&first, &second].map(|id| {
            let dir = fx.lib.meeting_dir(id).unwrap();
            dir.with_file_name(format!("restored-{}", id.short_hex()))
        });
        for dir in &blocked {
            std::fs::create_dir(dir).unwrap();
        }
        let confirm = || {
            super::re_resolve_confirmed(&fx.lib, || {
                Ok(super::ReresolveAdmission {
                    config: config.clone(),
                    search: String::new(),
                    preview: Some(super::ReresolvePreview {
                        meetings: meetings.clone(),
                        recovery: None,
                        kept_captions: Vec::new(),
                    }),
                })
            })
        };
        let refused = re_resolve(&fx.lib, &config.profile.speaker_embedding, None);
        assert_eq!(refused.unwrap_err().code(), "invalid_input");
        // A confirmed recheck names the folders, not a changed preview.
        let refused = confirm().map(|(results, _, _)| results).unwrap_err();
        assert!(
            refused.to_string().contains("conflicting folders"),
            "{refused}"
        );
        assert!(fx.lib.list_people().unwrap().is_empty());
        assert!(!fx.lib.root().join(super::RERESOLVE_IN_FLIGHT).exists());
        for dir in &blocked {
            std::fs::remove_dir(dir).unwrap();
        }

        let (results, _, _) = confirm().unwrap();
        let counts = ReresolveCounts::total(&results);
        assert_eq!(counts.skipped_preview_changed, 0);
        assert_eq!(counts.auto_named, 2);
        let people = fx.lib.list_people().unwrap();
        assert_eq!(people.len(), 1);
        assert_eq!(
            second_voice(&fx, &first).person_id,
            Some(people[0].id.clone())
        );
        assert_eq!(
            second_voice(&fx, &second).person_id,
            Some(people[0].id.clone())
        );
    }

    #[test]
    fn caption_person_allocation_keeps_a_recheck_approval_stable() {
        let fx = Fixture::new();
        let id = crate::caption_replay::tests::import_captioned(&fx, "Synthetic Niko");
        let mut config = fx.config.clone();
        config.profile.speaker_embedding = caption_models().embedder.model_id().to_owned();
        let shown = super::plan_with_live(
            &fx.lib,
            &config.profile.speaker_embedding,
            None,
            &config.live,
            config.readers.speaker_activity_mode(),
        )
        .unwrap();
        let (results, _, _) = super::re_resolve_confirmed(&fx.lib, || {
            let current = super::plan_with_live(
                &fx.lib,
                &config.profile.speaker_embedding,
                None,
                &config.live,
                config.readers.speaker_activity_mode(),
            )?;
            assert_ne!(
                shown[0].changes, current[0].changes,
                "fresh random person ID"
            );
            assert_eq!(shown[0].approval, current[0].approval);
            Ok(super::ReresolveAdmission {
                config,
                search: String::new(),
                preview: Some(super::ReresolvePreview {
                    meetings: current,
                    recovery: None,
                    kept_captions: Vec::new(),
                }),
            })
        })
        .unwrap();
        assert_eq!(results[0].counts.skipped_preview_changed, 0);
        assert_eq!(results[0].counts.auto_named, 1);
        let person = fx
            .lib
            .load_person(second_voice(&fx, &id).person_id.as_ref().unwrap())
            .unwrap();
        assert_eq!(person.name, "Synthetic Niko");
    }

    /// New thresholds name more speakers, never touching confirmations,
    /// rejections or review dismissals ("Can't tell" stays: the speaker is
    /// auto-named and still listed as dismissed).
    #[test]
    fn re_resolve_keeps_confirmations_rejections_and_dismissals() {
        use broscribe_core::schema::{
            Centroid, Meeting, ProcessingStatus, Source, Speaker, Strength,
        };
        let fx = Fixture::new();
        let ana = Person::new(fx.lib.new_person_id(), "Synthetic Ana");
        let bia = Person::new(fx.lib.new_person_id(), "Synthetic Bia");
        let mut meeting = Meeting::new(
            fx.lib.new_meeting_id().unwrap(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.processing.status = ProcessingStatus::Done;
        let voices: [(u32, [f32; 2]); 4] = [
            (1, [1.0, 0.0]),
            (2, [1.0, 0.0]),
            (3, [0.99, 0.14]),
            (4, [0.0, 1.0]),
        ];
        for (n, v) in voices {
            let mut s = Speaker::new(SpeakerId::new(n).unwrap(), "t0");
            s.centroid = Some(Centroid::new("fake", &v, 1));
            s.talk_s = 3.0;
            meeting.speakers.push(s);
        }
        let sid = |n| SpeakerId::new(n).unwrap();
        let dismissed_at = broscribe_core::schema::now();
        {
            let s1 = meeting.speaker_mut(sid(1)).unwrap();
            s1.assignment = Assignment::Confirmed;
            s1.person_id = Some(bia.id.clone());
            meeting.speaker_mut(sid(2)).unwrap().rejected_person_ids = vec![ana.id.clone()];
            meeting.speaker_mut(sid(3)).unwrap().review_dismissed_at = Some(dismissed_at);
        }
        let print = |person: &Person, n: u32| {
            let mut vp = ops::weak_sample(&meeting, sid(n), &person.id)
                .unwrap()
                .unwrap();
            vp.source.meeting_id = None;
            vp.strength = Strength::Confirmed;
            vp
        };
        let (ana_print, bia_print) = (print(&ana, 2), print(&bia, 4));
        fx.lib
            .write(|tx| {
                for p in [&ana, &bia] {
                    tx.save_person(p)?;
                }
                tx.upsert_voiceprints(&ana.id, vec![ana_print])?;
                tx.upsert_voiceprints(&bia.id, vec![bia_print])?;
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Index::rebuild(tx)?;
                Ok(())
            })
            .unwrap();
        let loose = loose_thresholds();
        // A library that never queued a job has no queue lock file; a dry
        // run creates none (nor anything else).
        let queue_lock = fx
            .lib
            .root()
            .join(broscribe_core::paths::QUEUE_DIR)
            .join(broscribe_core::paths::LOCK_FILE);
        assert!(!queue_lock.exists());
        let before = files(fx.lib.root());
        let dry = plan(&fx.lib, "fake", Some(&loose)).unwrap();
        assert_eq!(ReresolveCounts::total(&dry).auto_named, 2);
        assert_eq!(files(fx.lib.root()), before, "a dry run creates nothing");
        assert!(!queue_lock.exists());
        let applied = re_resolve(&fx.lib, "fake", Some(&loose)).unwrap();
        assert_eq!(
            ReresolveCounts::total(&applied),
            ReresolveCounts {
                auto_named: 2,
                ..ReresolveCounts::default()
            }
        );
        let saved = fx.lib.load_meeting(&meeting.id).unwrap();
        let s = |n| saved.speaker(sid(n)).unwrap();
        assert_eq!(s(1).assignment, Assignment::Confirmed);
        assert_eq!(s(1).person_id.as_ref(), Some(&bia.id));
        assert_ne!(s(2).person_id.as_ref(), Some(&ana.id));
        assert_eq!(s(2).rejected_person_ids, vec![ana.id.clone()]);
        assert_eq!(s(3).assignment, Assignment::Auto);
        assert_eq!(s(3).person_id.as_ref(), Some(&ana.id));
        assert_eq!(s(3).review_dismissed_at, Some(dismissed_at));
        assert_eq!(s(4).person_id.as_ref(), Some(&bia.id));
        let dismissed = ops::dismissed_speakers(&fx.lib).unwrap();
        assert_eq!(dismissed.len(), 1);
        assert_eq!(dismissed[0].speaker_id, sid(3));
        assert_eq!(dismissed[0].assignment, Assignment::Auto);
    }

    /// The dry run lists meetings in the order the real run reports them
    /// (meeting ID), even when folder order (start time) differs; a queued
    /// search-vector refresh makes neither skip a meeting.
    #[test]
    fn dry_run_and_real_run_list_meetings_in_the_same_order() {
        use broscribe_core::schema::{
            Centroid, Meeting, ProcessingStatus, Source, Speaker, Strength,
        };
        let fx = Fixture::new();
        let ana = Person::new(fx.lib.new_person_id(), "Synthetic Ana");
        let sid = SpeakerId::new(1).unwrap();
        // The larger ID starts first, so its folder sorts first.
        let meetings: Vec<Meeting> = [
            ("m-0000b2", "2026-11-02T10:00:00+00:00"),
            ("m-0000a1", "2026-11-03T10:00:00+00:00"),
        ]
        .into_iter()
        .map(|(id, started)| {
            let mut m = Meeting::new(MeetingId::parse(id).unwrap(), Source::Import, at(started));
            m.processing.status = ProcessingStatus::Done;
            let mut s = Speaker::new(sid, "t0");
            s.centroid = Some(Centroid::new("fake", &[1.0, 0.0], 1));
            s.talk_s = 3.0;
            m.speakers.push(s);
            m
        })
        .collect();
        let mut print = ops::weak_sample(&meetings[0], sid, &ana.id)
            .unwrap()
            .unwrap();
        print.source.meeting_id = None;
        print.strength = Strength::Confirmed;
        fx.lib
            .write(|tx| {
                tx.save_person(&ana)?;
                tx.upsert_voiceprints(&ana.id, vec![print])?;
                for m in &meetings {
                    tx.create_meeting_dir(m)?;
                    tx.save_meeting(m)?;
                }
                Index::rebuild(tx)?;
                broscribe_core::queue::request_vectors(tx, &meetings[1].id, None).map(|_| ())
            })
            .unwrap();
        let folders: Vec<MeetingId> = fx
            .lib
            .list_meeting_dirs()
            .unwrap()
            .iter()
            .map(|d| fx.lib.load_meeting_at(d).unwrap().id)
            .collect();
        assert_eq!(folders, [meetings[0].id.clone(), meetings[1].id.clone()]);
        // An old copy is no meeting of its own: neither run lists it.
        let dir = fx.lib.meeting_dir(&meetings[0].id).unwrap();
        let copy = dir.with_file_name("0-backup");
        std::fs::create_dir(&copy).unwrap();
        std::fs::copy(dir.join("meeting.json"), copy.join("meeting.json")).unwrap();
        let loose = loose_thresholds();
        let listed = |plans: &[MeetingPlan]| {
            plans
                .iter()
                .map(|p| (p.meeting_id.clone(), p.counts))
                .collect::<Vec<_>>()
        };
        let dry = plan(&fx.lib, "fake", Some(&loose)).unwrap();
        let real = re_resolve(&fx.lib, "fake", Some(&loose)).unwrap();
        let named = ReresolveCounts {
            auto_named: 1,
            ..ReresolveCounts::default()
        };
        assert_eq!(
            listed(&dry),
            [
                (meetings[1].id.clone(), named),
                (meetings[0].id.clone(), named)
            ]
        );
        assert_eq!(listed(&real), listed(&dry));
    }

    /// A re-resolve run crashed after saving a demotion in `meeting.json`
    /// but before removing the demoted name's weak sample. The meeting now
    /// plans as unchanged, yet the next run repairs it from the recorded
    /// changes: the sample goes, the repair is counted once and the
    /// checkpoint is removed.
    #[test]
    fn an_interrupted_publication_is_repaired_though_the_meeting_looks_unchanged() {
        use broscribe_core::learning::InFlight;
        use broscribe_core::ops::{SpeakerChange, SpeakerState};
        use broscribe_core::schema::{
            Centroid, Meeting, ProcessingStatus, Source, Speaker, Strength,
        };
        let fx = Fixture::new();
        let ana = Person::new(fx.lib.new_person_id(), "Synthetic Ana");
        let sid = SpeakerId::new(1).unwrap();
        let mut meeting = Meeting::new(
            fx.lib.new_meeting_id().unwrap(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.processing.status = ProcessingStatus::Done;
        let mut speaker = Speaker::new(sid, "t0");
        speaker.centroid = Some(Centroid::new("fake", &[1.0, 0.0], 1));
        speaker.talk_s = 3.0;
        meeting.speakers.push(speaker);
        // The weak sample the earlier automatic name left; the demotion
        // itself already reached the (unassigned) meeting.
        let leftover = ops::weak_sample(&meeting, sid, &ana.id).unwrap().unwrap();
        assert_eq!(leftover.strength, Strength::Weak);
        let flight = InFlight {
            meeting_id: meeting.id.clone(),
            source: false,
            changes: vec![SpeakerChange {
                meeting_id: meeting.id.clone(),
                speaker_id: sid,
                before: SpeakerState {
                    assignment: Assignment::Auto,
                    person_id: Some(ana.id.clone()),
                    score: Some(0.95),
                },
                after: SpeakerState {
                    assignment: Assignment::None,
                    person_id: None,
                    score: None,
                },
            }],
            publication: None,
            search_confirmation: Some("reviewed-search".into()),
            search_revision: Some(broscribe_core::index::meeting_window_revision(&meeting)),
        };
        let checkpoint = fx.lib.root().join(super::RERESOLVE_IN_FLIGHT);
        fx.lib
            .write(|tx| {
                tx.save_person(&ana)?;
                tx.upsert_voiceprints(&ana.id, vec![leftover])?;
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Index::rebuild(tx)?;
                broscribe_core::fsutil::write_json_atomic(&checkpoint, &flight)
            })
            .unwrap();
        // Without the checkpoint the meeting plans as unchanged.
        assert!(plan(&fx.lib, "fake", Some(&strict())).unwrap().is_empty());
        let mut config = fx.config.clone();
        config.profile.speaker_embedding = "fake".into();
        let admit = |recovery| {
            Ok(super::ReresolveAdmission {
                config: config.clone(),
                search: "new-confirmation".into(),
                preview: Some(super::ReresolvePreview {
                    meetings: Vec::new(),
                    recovery,
                    kept_captions: Vec::new(),
                }),
            })
        };
        let error = super::re_resolve_confirmed(&fx.lib, || admit(None)).unwrap_err();
        assert_eq!(error.code(), broscribe_core::confirmation::CHANGED_CODE);
        assert!(checkpoint.exists());
        let recovery = super::preview_recovery(&fx.lib).unwrap();
        assert_eq!(recovery.as_ref().unwrap().meeting_id, meeting.id);
        let (real, _, _) = super::re_resolve_confirmed(&fx.lib, || admit(recovery)).unwrap();
        assert_eq!(real.len(), 1);
        assert_eq!(real[0].meeting_id, meeting.id);
        assert_eq!(
            real[0].counts,
            ReresolveCounts {
                demoted: 1,
                cleared: 1,
                ..ReresolveCounts::default()
            }
        );
        assert!(!checkpoint.exists());
        let queue = broscribe_core::queue::Queue::open(fx.lib.root()).unwrap();
        let jobs = queue.list(broscribe_core::queue::VECTORS_KIND).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].input["search_confirmation"], "reviewed-search");
        assert!(real[0].retention_publication.is_none());

        let weak_left = fx
            .lib
            .load_voiceprints(&ana.id)
            .map(|v| v.embeddings)
            .unwrap_or_default()
            .into_iter()
            .filter(|v| v.source.meeting_id.as_ref() == Some(&meeting.id))
            .count();
        assert_eq!(weak_left, 0, "the demoted name's sample is gone");
        // Counted once: the next run has nothing to repair or change.
        assert!(
            re_resolve(&fx.lib, "fake", Some(&strict()))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn interrupted_group_only_publication_repairs_only_the_saved_revision() {
        use broscribe_core::schema::{GroupOrigin, Speaker, SpeakerGroup};
        let fx = sweep(1, false);
        let id = fx.lib.list_meeting_ids().unwrap().remove(0);
        let mut meeting = fx.lib.load_meeting(&id).unwrap();
        let second = SpeakerId::new(2).unwrap();
        meeting.speakers.push(Speaker::new(second, "t0"));
        meeting.speaker_groups.push(SpeakerGroup::new(
            meeting.speakers[0].id,
            [second],
            GroupOrigin::Auto { score: 0.99 },
        ));
        fx.lib
            .write(|tx| {
                tx.save_meeting(&meeting)?;
                Index::rebuild(tx)?;
                Ok(())
            })
            .unwrap();
        let grouped = super::TranscriptRevision::capture(&meeting).unwrap();
        meeting.speaker_groups.clear();
        fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let current = super::TranscriptRevision::capture(&meeting).unwrap();
        assert_eq!(grouped.windows(), current.windows());
        assert_ne!(grouped, current);
        let pending = || Index::health_for(&fx.lib).unwrap().meetings.contains(&id);
        assert!(pending());
        for (publication, still_pending) in [(grouped, true), (current, false)] {
            let flight = super::InFlight {
                meeting_id: id.clone(),
                source: false,
                changes: Vec::new(),
                search_confirmation: None,
                search_revision: Some(publication.windows().into()),
                publication: Some(publication),
            };
            fx.lib
                .write(|tx| {
                    super::fsutil::write_json_atomic(&super::in_flight_path(tx.root()), &flight)?;
                    assert!(super::repair_interrupted(tx)?.is_none());
                    Ok(())
                })
                .unwrap();
            assert_eq!(pending(), still_pending);
        }
    }

    #[test]
    fn corrupt_unrelated_voiceprints_allows_finish_while_strict_reresolve_refuses() {
        let fx = sweep(1, true);
        let ana = fx.lib.list_people().unwrap().remove(0);
        let bia = Person::new(fx.lib.new_person_id(), "Bia Example");
        let v_ana = vec![0.91_f32, (1.0 - 0.91_f32 * 0.91_f32).sqrt()];
        let v_bia = vec![0.89_f32, (1.0 - 0.89_f32 * 0.89_f32).sqrt()];
        let make_enroll = |id: &str, v: &[f32]| broscribe_core::schema::Voiceprint {
            id: id.into(),
            model: "fake".into(),
            dim: v.len(),
            vector_b64: broscribe_core::schema::encode_vector(v),
            source: broscribe_core::schema::VoiceprintSource::new(
                VoiceprintKind::Enrollment,
                0.0,
                2.0,
            ),
            device: None,
            strength: broscribe_core::schema::Strength::Confirmed,
            created_at: broscribe_core::schema::now(),
        };
        fx.lib
            .write(|tx| {
                tx.save_person(&bia)?;
                tx.upsert_voiceprints(&ana.id, vec![make_enroll("vp-ana", &v_ana)])?;
                tx.upsert_voiceprints(&bia.id, vec![make_enroll("vp-bia", &v_bia)])
            })
            .unwrap();

        let existing_id = fx.lib.list_meeting_ids().unwrap().remove(0);
        let before_speaker = fx.lib.load_meeting(&existing_id).unwrap().speakers[0].clone();
        assert_eq!(before_speaker.assignment, Assignment::Auto);

        // File-level I/O failure on unrelated Bia's voiceprints.json (directory
        // at file path fails open/read on every OS, exercising both tolerant
        // `evidence_fingerprint_tolerant` and `CachedPeopleSamples`).
        let bia_vp_path = fx
            .lib
            .person_dir(&bia.id)
            .join(broscribe_core::paths::VOICEPRINTS_JSON);
        let bia_vp_bytes = std::fs::read(&bia_vp_path).unwrap();
        std::fs::remove_file(&bia_vp_path).unwrap();
        std::fs::create_dir(&bia_vp_path).unwrap();

        // Background re-resolution stays strictly fail-closed so a damaged
        // profile cannot withdraw existing automatic names.
        assert!(super::Evidence::load(&fx.lib, "fake").is_err());
        assert!(plan(&fx.lib, "fake", Some(&strict())).is_err());
        assert!(re_resolve(&fx.lib, "fake", Some(&strict())).is_err());
        assert_eq!(
            fx.lib.load_meeting(&existing_id).unwrap().speakers[0],
            before_speaker
        );

        // Cached batch import finish succeeds past the file-level I/O failure,
        // carries `degraded = true`, and downgrades the close-pair winner (Ana
        // 0.91 vs damaged Bia 0.89) to Suggested without teaching weak Auto.
        let mut cache = crate::finish::CachedPeopleSamples::new("fake");
        let thresholds = Thresholds {
            suggest: Some(0.70),
            auto_name: Some(0.80),
            margin: Some(0.10),
            merge: None,
            auto_merge: None,
        };
        let mut finish = |v: &[f32]| {
            let lib = &fx.lib;
            let mut m = broscribe_core::schema::Meeting::new(
                lib.new_meeting_id().unwrap(),
                broscribe_core::schema::Source::Recording,
                broscribe_core::schema::now(),
            );
            m.processing.status = broscribe_core::schema::ProcessingStatus::Analyzed;
            let mut s1 = broscribe_core::schema::Speaker::new(SpeakerId::new(1).unwrap(), "system");
            s1.centroid = Some(broscribe_core::schema::Centroid {
                model: "fake".into(),
                dim: v.len(),
                vector_b64: broscribe_core::schema::encode_vector(v),
                n_turns: 1,
                ranges: vec![[0.0, 2.0]],
            });
            m.speakers.push(s1);
            lib.write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                let mut index = Index::open(tx.root())?;
                crate::finish::finish_meeting_with_cache(
                    tx,
                    &mut index,
                    &m.id,
                    "fake",
                    Some(&thresholds),
                    Some(&mut cache),
                    broscribe_core::config::UiSpeakerNaming::Off,
                )
            })
            .unwrap();
            lib.load_meeting(&m.id).unwrap()
        };
        let m1 = finish(&[1.0, 0.0]);
        assert_eq!(
            m1.processing.status,
            broscribe_core::schema::ProcessingStatus::Done
        );
        assert_eq!(m1.speakers[0].assignment, Assignment::Suggested);
        assert_eq!(
            m1.speakers[0].suggestion.as_ref().map(|s| &s.person_id),
            Some(&ana.id)
        );
        assert!(
            !fx.lib
                .load_voiceprints(&ana.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|v| v.strength == broscribe_core::schema::Strength::Weak)
        );

        // Repair Bia's file and verify cached finish recovers cleanly (and
        // strict reresolve also rejects an owner-mismatched voiceprints.json).
        std::fs::remove_dir(&bia_vp_path).unwrap();
        std::fs::write(&bia_vp_path, &bia_vp_bytes).unwrap();
        let cai = Person::new(fx.lib.new_person_id(), "Cai Example");
        fx.lib
            .write(|tx| {
                tx.save_person(&cai)?;
                tx.upsert_voiceprints(&cai.id, vec![make_enroll("vp-cai", &[0.0, 1.0])])
            })
            .unwrap();
        let m2 = finish(&[0.0, 1.0]);
        assert_eq!(m2.speakers[0].assignment, Assignment::Auto);
        assert_eq!(m2.speakers[0].person_id.as_ref(), Some(&cai.id));

        // Strict reresolve also refuses an owner-mismatched voiceprints.json.
        let mut mismatched = fx.lib.load_voiceprints(&bia.id).unwrap();
        mismatched.person_id = ana.id.clone();
        broscribe_core::fsutil::write_json_atomic(&bia_vp_path, &mismatched).unwrap();
        assert!(super::Evidence::load(&fx.lib, "fake").is_err());
    }

    #[test]
    fn reresolve_invalidates_strict_evidence_when_reader_source_rejected_between_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(tmp.path().join("library")).unwrap();
        let ana = Person::new(lib.new_person_id(), "Ana Example");

        // M1 holds Ana's ONLY evidence: a Confirmed Captions sample.
        let mut m1 = broscribe_core::schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Recording,
            broscribe_core::schema::now(),
        );
        m1.processing.status = broscribe_core::schema::ProcessingStatus::Done;
        let mut s1 = broscribe_core::schema::Speaker::new(SpeakerId::new(1).unwrap(), "system");
        s1.assignment = Assignment::Auto;
        s1.person_id = Some(ana.id.clone());
        s1.clean_speech = vec![[0.0, 2.0]];
        m1.speakers.push(s1);
        m1.segments.push(broscribe_core::schema::Segment::new(
            0,
            "system",
            Some(SpeakerId::new(1).unwrap()),
            0.0,
            2.0,
            "Synthetic line.",
        ));

        // M2 is an unnamed target meeting whose centroid matches Ana closely.
        let mut m2 = broscribe_core::schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Recording,
            broscribe_core::schema::now(),
        );
        m2.processing.status = broscribe_core::schema::ProcessingStatus::Done;
        let mut s2 = broscribe_core::schema::Speaker::new(SpeakerId::new(1).unwrap(), "system");
        s2.centroid = Some(broscribe_core::schema::Centroid {
            model: "fake".into(),
            dim: 2,
            vector_b64: broscribe_core::schema::encode_vector(&[1.0, 0.0]),
            n_turns: 1,
            ranges: vec![[0.0, 2.0]],
        });
        m2.speakers.push(s2);

        let mut cap_vp = broscribe_core::schema::Voiceprint {
            id: "vp-ana-cap".into(),
            model: "fake".into(),
            dim: 2,
            vector_b64: broscribe_core::schema::encode_vector(&[1.0, 0.0]),
            source: broscribe_core::schema::VoiceprintSource {
                meeting_id: Some(m1.id.clone()),
                ..broscribe_core::schema::VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 2.0)
            },
            device: None,
            strength: broscribe_core::schema::Strength::Confirmed,
            created_at: broscribe_core::schema::now(),
        };
        cap_vp.source.set_speaker(&m1, SpeakerId::new(1).unwrap());
        ops::with_index(&lib, |tx, index| {
            tx.save_person(&ana)?;
            index.upsert_person(tx, &ana)?;
            tx.create_meeting_dir(&m1)?;
            tx.save_meeting(&m1)?;
            index.upsert_meeting(tx, &m1)?;
            tx.create_meeting_dir(&m2)?;
            tx.save_meeting(&m2)?;
            index.upsert_meeting(tx, &m2)?;
            tx.upsert_voiceprints(&ana.id, vec![cap_vp])
        })
        .unwrap();

        let thresholds = Thresholds {
            suggest: Some(0.5),
            auto_name: Some(0.8),
            margin: Some(0.1),
            merge: None,
            auto_merge: None,
        };

        // Prime strict Evidence while Ana's Confirmed Captions sample is eligible.
        let mut evidence = super::Evidence::load(&lib, "fake").unwrap();
        assert_eq!(
            evidence.people().for_meeting(&m2.id).len(),
            1,
            "confirmed caption sample is initially eligible"
        );
        // Counter-check: sweep's own write on an unrelated meeting keeps the
        // loaded snapshot intact (own weak writes never teach later targets).
        evidence.own_write(&lib, &m2.id).unwrap();
        assert!(
            !evidence.check(&lib).unwrap(),
            "unchanged reader sources must not trigger a reload"
        );

        // Reject Ana in M1 in a separate write: voiceprints.json stays
        // byte-identical, yet M1's meeting.json changes.
        let ana_vp_path = lib
            .person_dir(&ana.id)
            .join(broscribe_core::paths::VOICEPRINTS_JSON);
        let ana_vp_before = std::fs::read(&ana_vp_path).unwrap();
        ops::with_index(&lib, |tx, index| {
            ops::reject_suggestion(
                tx,
                index,
                &m1.id,
                SpeakerId::new(1).unwrap(),
                Some(ana.id.as_str()),
                "fake",
                None,
            )
        })
        .unwrap();
        assert_eq!(
            std::fs::read(&ana_vp_path).unwrap(),
            ana_vp_before,
            "voiceprints.json bytes stay identical on confirmed caption rejection"
        );

        // Under the write lock, `Evidence::check` MUST detect the edited reader
        // source and reload so visiting M2 produces no automatic name or weak
        // sample (matching a fresh strict load).
        let live = broscribe_core::config::LiveConfig::default();
        let meetings = super::Meetings::list(&lib).unwrap();
        let visited = lib
            .write(|tx| {
                let active = broscribe_core::queue::Queue::open(tx.root())?.active_jobs()?;
                assert!(
                    evidence.check(tx.library())?,
                    "reader-source rejection must reload strict Evidence"
                );
                let mut kept = None;
                let mut cache = super::VisitCache::default();
                super::visit(
                    tx,
                    &meetings,
                    &m2.id,
                    &evidence,
                    Some(&thresholds),
                    &live,
                    broscribe_core::config::UiSpeakerNaming::Auto,
                    &mut kept,
                    &active,
                    &mut cache,
                )
            })
            .unwrap();
        assert!(
            matches!(visited, super::Visit::Unchanged),
            "target M2 must not be named from rejected caption audio"
        );
        let m2_after = lib.load_meeting(&m2.id).unwrap();
        assert_eq!(m2_after.speakers[0].assignment, Assignment::None);
        assert!(
            !lib.load_voiceprints(&ana.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|p| p.strength == broscribe_core::schema::Strength::Weak),
            "no weak Auto sample may be written from rejected caption audio"
        );
    }

    fn at(s: &str) -> chrono::DateTime<chrono::FixedOffset> {
        chrono::DateTime::parse_from_rfc3339(s).unwrap()
    }

    fn make_target(id: &str, started: &str, vector: &[f32]) -> broscribe_core::schema::Meeting {
        let mut m = broscribe_core::schema::Meeting::new(
            MeetingId::parse(id).unwrap(),
            broscribe_core::schema::Source::Recording,
            at(started),
        );
        m.processing.status = broscribe_core::schema::ProcessingStatus::Done;
        let mut s = broscribe_core::schema::Speaker::new(SpeakerId::new(1).unwrap(), "system");
        s.centroid = Some(broscribe_core::schema::Centroid {
            model: "fake".into(),
            dim: 2,
            vector_b64: broscribe_core::schema::encode_vector(vector),
            n_turns: 1,
            ranges: vec![[0.0, 2.0]],
        });
        m.speakers.push(s);
        m
    }

    fn enrollment(id: &str, model: &str) -> broscribe_core::schema::Voiceprint {
        broscribe_core::schema::Voiceprint {
            id: id.into(),
            model: model.into(),
            dim: 2,
            vector_b64: broscribe_core::schema::encode_vector(&[1.0, 0.0]),
            source: broscribe_core::schema::VoiceprintSource::new(
                VoiceprintKind::Enrollment,
                0.0,
                2.0,
            ),
            device: None,
            strength: broscribe_core::schema::Strength::Confirmed,
            created_at: broscribe_core::schema::now(),
        }
    }

    fn voice_thresholds() -> Thresholds {
        Thresholds {
            suggest: Some(0.60),
            auto_name: Some(0.80),
            margin: Some(0.10),
            merge: None,
            auto_merge: None,
        }
    }

    // Resolve the original second target with only its own weak sample removed.
    fn assignment_with_first_sample(
        lib: &broscribe_core::Library,
        mut t2: broscribe_core::schema::Meeting,
        t2_after: &broscribe_core::schema::Meeting,
        thresholds: &Thresholds,
    ) -> Assignment {
        let mut pool = ops::load_person_samples_strict(lib, "fake").unwrap();
        let key =
            ops::weak_auto_key(t2_after, SpeakerId::new(1).unwrap()).expect("t2 weak auto key");
        pool.exclude_weak_auto_samples(&[key].into());
        ops::resolve_meeting(&mut t2, "fake", &pool, Some(thresholds), None).unwrap();
        t2.speakers[0].assignment
    }

    #[test]
    fn degraded_preview_sees_the_first_meetings_withdrawn_sample() {
        use broscribe_core::schema::{AutoNameSource, Strength};
        let fx = Fixture::new();
        let lib = &fx.lib;
        let voice = Person::new(lib.new_person_id(), "Pat Example");
        let damaged = Person::new(lib.new_person_id(), "Other Example");
        let mut first = make_target("m-000001", "2026-01-01T10:00:00Z", &[1., 0.]);
        let last = make_target("m-000002", "2026-01-02T10:00:00Z", &[1., 0.]);
        let speaker = &mut first.speakers[0];
        speaker.assignment = Assignment::Auto;
        speaker.auto_source = Some(AutoNameSource::Voice);
        speaker.person_id = Some(voice.id.clone());
        let mut weak = enrollment("vp-weak", "fake");
        weak.strength = Strength::Weak;
        weak.source.kind = VoiceprintKind::Auto;
        weak.source.meeting_id = Some(first.id.clone());
        weak.source.set_speaker(&first, first.speakers[0].id);
        ops::with_index(lib, |tx, idx| {
            for p in [&voice, &damaged] {
                tx.save_person(p)?;
                idx.upsert_person(tx, p)?;
            }
            for m in [&first, &last] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
                idx.upsert_meeting(tx, m)?;
            }
            tx.upsert_voiceprints(&voice.id, vec![weak])
        })
        .unwrap();
        std::fs::write(lib.person_dir(&damaged.id).join("person.md"), b"broken").unwrap();
        let preview = plan(lib, "fake", Some(&voice_thresholds())).unwrap();
        let actual = re_resolve(lib, "fake", Some(&voice_thresholds())).unwrap();
        assert!(
            lib.load_own_voiceprints(&voice.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
        assert_eq!(
            lib.load_meeting(&last.id).unwrap().speakers[0].assignment,
            Assignment::None
        );
        assert_eq!(changes(preview), changes(actual));
    }

    #[test]
    fn preview_rechecks_member_samples_against_the_planned_group_after_a_dispute() {
        use broscribe_core::schema::{
            AutoNameSource, GroupOrigin, Segment, Speaker, SpeakerGroup, Strength, Suggestion,
            encode_vector,
        };

        let fx = Fixture::new();
        let lib = &fx.lib;
        let sam = Person::new(lib.new_person_id(), "Sam Example");
        let pat = Person::new(lib.new_person_id(), "Pat Example");
        // The first meeting's kept voice will match Pat. The member's
        // caption remains on file but can no longer teach Sam's voice.
        let mut group = make_target("m-000001", "2026-01-01T10:00:00Z", &[0., 1.]);
        let kept = group.speakers[0].id;
        let member = SpeakerId::new(2).unwrap();
        let mut speaker = Speaker::new(member, "system");
        speaker.clean_speech = vec![[3., 5.]];
        speaker.assignment = Assignment::Auto;
        speaker.person_id = Some(sam.id.clone());
        speaker.auto_source = Some(AutoNameSource::Captions);
        group.speakers.push(speaker);
        group
            .segments
            .push(Segment::new(0, "system", Some(kept), 0., 2., "First turn"));
        group.segments.push(Segment::new(
            1,
            "system",
            Some(member),
            3.,
            5.,
            "Second turn",
        ));
        group
            .speaker_groups
            .push(SpeakerGroup::new(kept, [kept, member], GroupOrigin::User));
        let mut caption = enrollment("vp-caption", "fake");
        caption.strength = Strength::Weak;
        caption.source.kind = VoiceprintKind::Captions;
        caption.source.meeting_id = Some(group.id.clone());
        caption.source.set_speaker(&group, member);
        caption.source.start = 3.;
        caption.source.end = 5.;
        let mut voice = enrollment("vp-voice", "fake");
        voice.vector_b64 = encode_vector(&[0., 1.]);
        // A revised score on a held voice refreshes the pool before
        // the last meeting, which matches only Sam's caption sample.
        let mut held = make_target("m-000002", "2026-01-02T10:00:00Z", &[0., 1.]);
        let s = &mut held.speakers[0];
        s.assignment = Assignment::Suggested;
        s.auto_source = Some(AutoNameSource::Voice);
        s.suggestion = Some(Suggestion {
            person_id: pat.id.clone(),
            score: 0.87,
        });
        s.caption_review = Some(broscribe_core::schema::CaptionReview::Disputed);
        let last = make_target("m-000003", "2026-01-03T10:00:00Z", &[1., 0.]);
        ops::with_index(lib, |tx, index| {
            for person in [&sam, &pat] {
                tx.save_person(person)?;
                index.upsert_person(tx, person)?;
            }
            for m in [&group, &held, &last] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
                index.upsert_meeting(tx, m)?;
            }
            tx.upsert_voiceprints(&pat.id, vec![voice])?;
            tx.upsert_voiceprints(&sam.id, vec![caption])
        })
        .unwrap();
        let preview = plan(lib, "fake", Some(&voice_thresholds())).unwrap();
        assert_eq!(
            lib.load_meeting(&group.id).unwrap().speakers[0].assignment,
            Assignment::None
        );
        let actual = re_resolve(lib, "fake", Some(&voice_thresholds())).unwrap();
        assert!(actual.iter().any(|m| m.meeting_id == held.id));
        assert_eq!(
            lib.load_meeting(&group.id).unwrap().speakers[0].named_person(),
            Some(&pat.id)
        );
        assert_eq!(lib.load_voiceprints(&sam.id).unwrap().embeddings.len(), 1);
        assert!(
            actual
                .iter()
                .all(|m| m.meeting_id != last.id || m.changes.is_empty())
        );
        assert_eq!(changes(preview), changes(actual));
    }

    #[test]
    fn reresolve_keeps_own_weak_samples_excluded_after_reader_reload() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::mpsc;

        let tmp = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(tmp.path().join("library")).unwrap();

        let ana = Person::new(lib.new_person_id(), "Ana Example");
        let bia = Person::new(lib.new_person_id(), "Bia Example");

        // Geometry: Ana has 1 confirmed enrollment `(1, 0)`. Targets 1 and 2
        // have unit centroids `(0.85, ±sqrt(1 - 0.85²))`: each scores 0.85
        // against Ana alone (`Auto`), while Target 1's weak Auto sample has
        // cosine 0.445 with Target 2, dragging the ordinary score down to
        // `(0.85 + 0.5 * 0.445) / 1.5 = 0.715` (`Suggested`) if leaked across
        // a reload.
        let y = (1.0_f32 - 0.85_f32 * 0.85_f32).sqrt();
        // Explicit ordered MeetingIds guarantee `re_resolve` visits t1 -> t2 -> t3 -> m_reader.
        let t1 = make_target("m-000001", "2026-01-01T10:00:00Z", &[0.85, y]);
        let t2 = make_target("m-000002", "2026-01-02T10:00:00Z", &[0.85, -y]);
        // Target 3 matches Bia's confirmed Captions sample `(0, 1)`, so once
        // Bia's caption source is rejected between Turn 1 and Turn 2, Target 3
        // must NOT be named Bia.
        let t3 = make_target("m-000003", "2026-01-03T10:00:00Z", &[0.0, 1.0]);

        // Unrelated reader-source meeting holding Bia's sole evidence.
        let mut m_reader = broscribe_core::schema::Meeting::new(
            MeetingId::parse("m-000004").unwrap(),
            broscribe_core::schema::Source::Recording,
            at("2026-01-04T10:00:00Z"),
        );
        m_reader.processing.status = broscribe_core::schema::ProcessingStatus::Done;
        let mut rs = broscribe_core::schema::Speaker::new(SpeakerId::new(1).unwrap(), "system");
        rs.assignment = Assignment::Auto;
        rs.person_id = Some(bia.id.clone());
        rs.clean_speech = vec![[0.0, 2.0]];
        m_reader.speakers.push(rs);
        m_reader.segments.push(broscribe_core::schema::Segment::new(
            0,
            "system",
            Some(SpeakerId::new(1).unwrap()),
            0.0,
            2.0,
            "Reader source line.",
        ));

        let ana_enroll = enrollment("vp-ana-enroll", "fake");
        let mut bia_cap = broscribe_core::schema::Voiceprint {
            id: "vp-bia-cap".into(),
            model: "fake".into(),
            dim: 2,
            vector_b64: broscribe_core::schema::encode_vector(&[0.0, 1.0]),
            source: broscribe_core::schema::VoiceprintSource {
                meeting_id: Some(m_reader.id.clone()),
                ..broscribe_core::schema::VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 2.0)
            },
            device: None,
            strength: broscribe_core::schema::Strength::Confirmed,
            created_at: broscribe_core::schema::now(),
        };
        bia_cap
            .source
            .set_speaker(&m_reader, SpeakerId::new(1).unwrap());

        ops::with_index(&lib, |tx, index| {
            tx.save_person(&ana)?;
            index.upsert_person(tx, &ana)?;
            tx.save_person(&bia)?;
            index.upsert_person(tx, &bia)?;
            for m in [&t1, &t2, &t3, &m_reader] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
                index.upsert_meeting(tx, m)?;
            }
            tx.upsert_voiceprints(&ana.id, vec![ana_enroll])?;
            tx.upsert_voiceprints(&bia.id, vec![bia_cap])
        })
        .unwrap();

        let thresholds = voice_thresholds();

        let bia_vp_path = lib
            .person_dir(&bia.id)
            .join(broscribe_core::paths::VOICEPRINTS_JSON);
        let bia_vp_before = std::fs::read(&bia_vp_path).unwrap();

        // Queue an external writer during Turn 1 (while Target 1 publishes and
        // writes its weak Auto sample for Ana). Between Turn 1 and Turn 2, the
        // queued writer rejects Bia in M_reader (leaving voiceprints.json
        // byte-identical), forcing `Evidence::check` on Turn 2 to reload.
        let checks = Arc::new(AtomicUsize::new(0));
        let (tx_join, rx_join) = mpsc::channel();
        let lib_bg = lib.clone();
        let t1_id = t1.id.clone();
        let ana_id = ana.id.clone();
        let reader_id = m_reader.id.clone();
        let bia_id = bia.id.clone();
        let checks_hook = Arc::clone(&checks);
        let _hook = OnWrite::set(move || {
            if checks_hook.fetch_add(1, SeqCst) == 0 {
                let lib_bg = lib_bg.clone();
                let t1_id = t1_id.clone();
                let ana_id = ana_id.clone();
                let reader_id = reader_id.clone();
                let bia_id = bia_id.clone();
                let root = lib_bg.root().to_owned();
                let handle = std::thread::spawn(move || {
                    ops::with_index(&lib_bg, |tx, index| {
                        let ana_vps = tx.library().load_voiceprints(&ana_id)?;
                        assert!(
                            ana_vps.embeddings.iter().any(|p| {
                                p.strength == broscribe_core::schema::Strength::Weak
                                    && p.source.kind == VoiceprintKind::Auto
                                    && p.source.meeting_id.as_ref() == Some(&t1_id)
                            }),
                            "Target 1 must publish its weak Auto sample before the queued reader rejection runs"
                        );
                        ops::reject_suggestion(
                            tx,
                            index,
                            &reader_id,
                            SpeakerId::new(1).unwrap(),
                            Some(bia_id.as_str()),
                            "fake",
                            None,
                        )
                    })
                    .unwrap();
                });
                broscribe_platform::fakes::wait_for_queued_writer(&root);
                tx_join.send(handle).unwrap();
            }
        });

        let plans = re_resolve(&lib, "fake", Some(&thresholds)).unwrap();
        rx_join.recv().unwrap().join().unwrap();
        assert!(
            checks.load(SeqCst) >= 2,
            "sweep must span at least two write turns"
        );
        assert_eq!(
            std::fs::read(&bia_vp_path).unwrap(),
            bia_vp_before,
            "voiceprints.json bytes stay identical on confirmed caption rejection"
        );

        let t1_after = lib.load_meeting(&t1.id).unwrap();
        let t2_after = lib.load_meeting(&t2.id).unwrap();
        let t3_after = lib.load_meeting(&t3.id).unwrap();
        assert_eq!(t1_after.speakers[0].assignment, Assignment::Auto);
        assert_eq!(t1_after.speakers[0].person_id.as_ref(), Some(&ana.id));
        assert_eq!(
            t2_after.speakers[0].assignment,
            Assignment::Auto,
            "Target 2 must stay Auto across reader-source reload and never be dragged down by Target 1's own weak Auto sample"
        );
        assert_eq!(t2_after.speakers[0].person_id.as_ref(), Some(&ana.id));
        assert_eq!(
            t3_after.speakers[0].assignment,
            Assignment::None,
            "reload must still honor Bia's revoked reader evidence on Target 3"
        );
        assert!(
            plans.iter().any(|p| p.meeting_id == t1.id)
                && plans.iter().any(|p| p.meeting_id == t2.id)
        );
        // Positive counter-check: a fresh strict load INCLUDING Target 1's weak
        // sample (without sweep exclusion) genuinely drags a fresh copy of
        // Target 2 down to Suggested (`0.715 < 0.80`), proving our geometry
        // catches the leak.
        assert_eq!(
            assignment_with_first_sample(&lib, t2, &t2_after, &thresholds),
            Assignment::Suggested,
            "counter-check: leaking Target 1's weak Auto sample drags Target 2 down to Suggested"
        );
    }

    #[test]
    fn reresolve_keeps_own_weak_samples_excluded_after_profile_merge() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::mpsc;

        let tmp = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(tmp.path().join("library")).unwrap();

        // Profile A holds the sole confirmed enrollment `(1, 0)`; profile B is
        // name-only. Merging A into B (keeping B) between Turn 1 and Turn 2
        // re-keys both the confirmation and Target 1's newly written weak Auto
        // sample onto B.
        let person_a = Person::new(lib.new_person_id(), "Ana Merge Source");
        let person_b = Person::new(lib.new_person_id(), "Bia Merge Keep");
        let y = (1.0_f32 - 0.85_f32 * 0.85_f32).sqrt();
        let t1 = make_target("m-000001", "2026-01-01T10:00:00Z", &[0.85, y]);
        let t2 = make_target("m-000002", "2026-01-02T10:00:00Z", &[0.85, -y]);

        let a_enroll = enrollment("vp-a-enroll", "fake");
        ops::with_index(&lib, |tx, index| {
            tx.save_person(&person_a)?;
            index.upsert_person(tx, &person_a)?;
            tx.save_person(&person_b)?;
            index.upsert_person(tx, &person_b)?;
            for m in [&t1, &t2] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
                index.upsert_meeting(tx, m)?;
            }
            tx.upsert_voiceprints(&person_a.id, vec![a_enroll])
        })
        .unwrap();

        let thresholds = voice_thresholds();

        let checks = Arc::new(AtomicUsize::new(0));
        let (tx_join, rx_join) = mpsc::channel();
        let lib_bg = lib.clone();
        let t1_id = t1.id.clone();
        let a_id = person_a.id.clone();
        let b_id = person_b.id.clone();
        let checks_hook = Arc::clone(&checks);
        let _hook = OnWrite::set(move || {
            if checks_hook.fetch_add(1, SeqCst) == 0 {
                let lib_bg = lib_bg.clone();
                let t1_id = t1_id.clone();
                let a_id = a_id.clone();
                let b_id = b_id.clone();
                let root = lib_bg.root().to_owned();
                let handle = std::thread::spawn(move || {
                    // Wait until Turn 1 releases the library write lock so
                    // `preview_person_merge` sees Target 1's committed weak sample.
                    ops::with_index(&lib_bg, |tx, index| {
                        let a_vps = tx.library().load_voiceprints(&a_id)?;
                        assert!(
                            a_vps.embeddings.iter().any(|p| {
                                p.strength == broscribe_core::schema::Strength::Weak
                                    && p.source.kind == VoiceprintKind::Auto
                                    && p.source.meeting_id.as_ref() == Some(&t1_id)
                            }),
                            "Target 1 must publish its weak Auto sample onto A before merge"
                        );
                        let pair = ops::PersonPair::new(a_id.clone(), b_id.clone());
                        let preview = ops::preview_person_merge(tx.library(), &pair, "fake")?;
                        let request = ops::MergePeople {
                            keep: b_id.clone(),
                            source: a_id.clone(),
                            revision: preview.revision,
                        };
                        ops::merge_people(tx, index, &request, "fake", Some(&thresholds))?;
                        let b_vps = tx.library().load_voiceprints(&b_id)?;
                        assert!(
                            b_vps.embeddings.iter().any(|p| {
                                p.strength == broscribe_core::schema::Strength::Weak
                                    && p.source.kind == VoiceprintKind::Auto
                                    && p.source.meeting_id.as_ref() == Some(&t1_id)
                            }),
                            "merge_people must transfer Target 1's weak Auto sample onto B on disk"
                        );
                        Ok(())
                    })
                    .unwrap();
                });
                broscribe_platform::fakes::wait_for_queued_writer(&root);
                tx_join.send(handle).unwrap();
            }
        });

        let plans = re_resolve(&lib, "fake", Some(&thresholds)).unwrap();
        rx_join.recv().unwrap().join().unwrap();
        assert!(
            checks.load(SeqCst) >= 2,
            "sweep must span at least two write turns"
        );

        let t1_after = lib.load_meeting(&t1.id).unwrap();
        let t2_after = lib.load_meeting(&t2.id).unwrap();
        assert_eq!(t1_after.speakers[0].assignment, Assignment::Auto);
        assert_eq!(t1_after.speakers[0].person_id.as_ref(), Some(&person_b.id));
        assert_eq!(
            t2_after.speakers[0].assignment,
            Assignment::Auto,
            "Target 2 must stay Auto for B after A->B merge and never be dragged down by Target 1's transferred weak sample"
        );
        assert_eq!(t2_after.speakers[0].person_id.as_ref(), Some(&person_b.id));
        assert!(
            plans.iter().any(|p| p.meeting_id == t1.id)
                && plans.iter().any(|p| p.meeting_id == t2.id)
        );

        // Positive counter-check: scoring a fresh copy of Target 2 against B's
        // disk pool WITH Target 1's transferred weak sample included (dropping
        // only Target 2's own weak sample) drags Target 2 down to Suggested.
        assert_eq!(
            assignment_with_first_sample(&lib, t2, &t2_after, &thresholds),
            Assignment::Suggested,
            "counter-check: leaking Target 1's transferred weak Auto sample onto B drags Target 2 down to Suggested"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reresolve_keeps_own_weak_samples_excluded_with_uncacheable_reader_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(tmp.path().join("library")).unwrap();

        let ana = Person::new(lib.new_person_id(), "Ana Example");
        let cai = Person::new(lib.new_person_id(), "Cai Symlink");
        let y = (1.0_f32 - 0.85_f32 * 0.85_f32).sqrt();
        let t1 = make_target("m-000001", "2026-01-01T10:00:00Z", &[0.85, y]);
        let t2 = make_target("m-000002", "2026-01-02T10:00:00Z", &[0.85, -y]);

        // Unrelated meeting whose canonical meeting.json is a dangling symlink
        // referenced by Cai's Captions voiceprint, making strict tracked loads
        // uncacheable so every `Evidence::check` reloads even with no external writer.
        let m_dangling = broscribe_core::schema::Meeting::new(
            MeetingId::parse("m-000003").unwrap(),
            broscribe_core::schema::Source::Recording,
            at("2026-01-03T10:00:00Z"),
        );
        let ana_enroll = enrollment("vp-ana-enroll", "fake");
        let cai_cap = broscribe_core::schema::Voiceprint {
            id: "vp-cai-cap".into(),
            model: "fake".into(),
            dim: 2,
            vector_b64: broscribe_core::schema::encode_vector(&[0.0, 1.0]),
            source: broscribe_core::schema::VoiceprintSource {
                meeting_id: Some(m_dangling.id.clone()),
                ..broscribe_core::schema::VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 2.0)
            },
            device: None,
            strength: broscribe_core::schema::Strength::Confirmed,
            created_at: broscribe_core::schema::now(),
        };
        ops::with_index(&lib, |tx, index| {
            tx.save_person(&ana)?;
            index.upsert_person(tx, &ana)?;
            tx.save_person(&cai)?;
            index.upsert_person(tx, &cai)?;
            for m in [&t1, &t2, &m_dangling] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
                index.upsert_meeting(tx, m)?;
            }
            tx.upsert_voiceprints(&ana.id, vec![ana_enroll])?;
            tx.upsert_voiceprints(&cai.id, vec![cai_cap])
        })
        .unwrap();

        let dangling_dir = lib.meeting_dir(&m_dangling.id).unwrap();
        let canonical = dangling_dir.join(broscribe_core::paths::MEETING_JSON);
        std::fs::remove_file(&canonical).unwrap();
        symlink(tmp.path().join("missing-target.json"), &canonical).unwrap();

        let thresholds = voice_thresholds();
        re_resolve(&lib, "fake", Some(&thresholds)).unwrap();
        assert_eq!(
            lib.load_meeting(&t1.id).unwrap().speakers[0].assignment,
            Assignment::Auto
        );
        assert_eq!(
            lib.load_meeting(&t2.id).unwrap().speakers[0].assignment,
            Assignment::Auto,
            "uncacheable reload on Turn 2 must still exclude Target 1's own weak Auto sample"
        );
    }

    #[test]
    fn visit_cache_reuses_voiceprints_and_lazy_people_and_rolls_back_probe_additions() {
        use crate::caption_replay::tests::{caption_models, import_captioned};
        use broscribe_core::config::UiSpeakerNaming;
        use broscribe_core::queue::Queue;
        use broscribe_core::schema::ProcessingStatus;

        let fx = Fixture::new();
        let lib = &fx.lib;
        let model = caption_models().embedder.model_id().to_owned();
        let ana = Person::new(lib.new_person_id(), "Ana Example");
        let vp = enrollment("vp-ana-enroll", &model);
        let thresholds = voice_thresholds();
        let mut m_plain = broscribe_core::schema::Meeting::new(
            MeetingId::parse("m-000001").unwrap(),
            broscribe_core::schema::Source::Recording,
            at("2026-01-01T10:00:00Z"),
        );
        m_plain.processing.status = ProcessingStatus::Done;
        let sid = SpeakerId::new(1).unwrap();
        let mut s = broscribe_core::schema::Speaker::new(sid, "system");
        s.person_id = Some(ana.id.clone());
        s.assignment = Assignment::Auto;
        s.centroid = Some(broscribe_core::schema::Centroid {
            model: model.clone(),
            dim: 2,
            vector_b64: broscribe_core::schema::encode_vector(&[1.0, 0.0]),
            n_turns: 1,
            ranges: vec![[0.0, 2.0]],
        });
        m_plain.speakers.push(s);
        m_plain.segments.push(broscribe_core::schema::Segment {
            id: 1,
            track: "system".into(),
            speaker: Some(sid),
            start: 0.0,
            end: 2.0,
            text: "Hello everyone from synthetic test".into(),
            original_text: None,
            words: Vec::new(),
            speech_overlap: Vec::new(),
        });
        ops::with_index(lib, |tx, index| {
            tx.save_person(&ana)?;
            index.upsert_person(tx, &ana)?;
            tx.upsert_voiceprints(&ana.id, vec![vp])?;
            tx.create_meeting_dir(&m_plain)?;
            tx.save_meeting(&m_plain)?;
            index.upsert_meeting(tx, &m_plain)?;
            Ok(())
        })
        .unwrap();
        // Settle `m_plain` once so subsequent visits are canonically `Unchanged`
        // while keeping `ana` auto-assigned (exercising `vp_cache`).
        re_resolve(lib, &model, Some(&thresholds)).unwrap();
        assert_eq!(
            lib.load_meeting(&m_plain.id).unwrap().speakers[0].assignment,
            Assignment::Auto
        );

        // Add a second captioned meeting whose verified `captions.jsonl` names
        // a brand-new person ("Morgan Caption"), so caption replay appends to
        // `caption_people` during both probe and full-plan passes.
        let m_captioned = import_captioned(&fx, "Morgan Caption");

        let evidence = super::Evidence::load(lib, &model).unwrap();
        let meetings = super::Meetings::list(lib).unwrap();
        let active_jobs = Queue::open(lib.root()).unwrap().active_jobs().unwrap();
        let live = broscribe_core::config::LiveConfig::default();

        lib.write(|tx| {
            let mut cache = super::VisitCache::default();
            let mut kept = None;
            let mut visit = |id: &MeetingId, cache: &mut super::VisitCache| {
                super::visit(
                    tx,
                    &meetings,
                    id,
                    &evidence,
                    Some(&thresholds),
                    &live,
                    UiSpeakerNaming::Auto,
                    &mut kept,
                    &active_jobs,
                    cache,
                )
            };
            // Non-captioned visit populates `vp_cache` without loading `people`.
            let v1 = visit(&m_plain.id, &mut cache)?;
            assert!(matches!(v1, super::Visit::Unchanged));
            assert!(cache.people.is_none(), "people must be loaded lazily");
            assert!(cache.vp_cache.contains_key(&ana.id));

            // Captioned visit loads `people` once and rolls back probe additions.
            let v2 = visit(&m_captioned, &mut cache)?;
            let super::Visit::Planned(plan) = v2 else {
                panic!("expected Planned for captioned meeting");
            };
            assert!(
                plan.captions
                    .created
                    .iter()
                    .any(|p| p.name == "Morgan Caption"),
                "caption replay must plan creating Morgan Caption"
            );
            assert_eq!(
                cache.people.as_ref().map(Vec::len),
                Some(1),
                "probe-created caption person must be rolled back via truncate"
            );

            // Visiting another non-captioned meeting preserves the cached people list.
            let v3 = visit(&m_plain.id, &mut cache)?;
            assert!(matches!(v3, super::Visit::Unchanged));
            assert_eq!(cache.people.as_ref().map(Vec::len), Some(1));

            cache.clear();
            assert!(cache.people.is_none());
            assert!(cache.vp_cache.is_empty());
            Ok(())
        })
        .unwrap();
    }
}
