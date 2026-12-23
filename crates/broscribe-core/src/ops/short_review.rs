//! Bulk "Can't tell" for an explicitly previewed set of short occurrences.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use super::grouping::dismissable_meeting_in;
use super::review::shown_group;
use super::{ReviewFiles, ReviewQueue, configured_review_queue};
use crate::cleanup::{FenceGuard, claim_fence};
use crate::config::Config;
use crate::confirmation::{self, Preview};
use crate::index::Index;
use crate::queue::{ActiveJobSnapshot, Queue};
use crate::retention::{self, DISMISS_GRACE, KeepReason, Verdict};
use crate::schema::{Assignment, Meeting, now};
use crate::{Error, Library, MeetingId, Result, SpeakerId, WriteTx};

type Timestamp = DateTime<FixedOffset>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortReviewTarget {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    pub revision: String,
}

pub(super) fn revision(meeting: &Meeting, id: SpeakerId) -> Result<String> {
    revision_with_evidence(meeting, id, &super::UserSpeakerEvidence::of(meeting))
}

pub(super) fn revision_with_evidence(
    meeting: &Meeting,
    id: SpeakerId,
    evidence: &super::UserSpeakerEvidence,
) -> Result<String> {
    // The kept speaker and its members are the only flags this action can change.
    super::identity_review::review_revision(&(
        &meeting.id,
        &meeting.speaker_namespace,
        evidence.lines(id),
        shown_group(meeting, id)
            .into_iter()
            .map(|member| meeting.speaker(member))
            .collect::<Vec<_>>(),
    ))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingHold {
    pub meeting_id: MeetingId,
    /// Minimum delay after applying the dismissal, before the retention pass
    /// may delete the recording. Other holds and jobs can delay deletion.
    pub eligible_after_s: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortReviewPreview {
    /// One per voice shown, including recurring voices that span meetings.
    pub voices: usize,
    pub meetings: usize,
    /// Every underlying occurrence, even those folded into a recurring voice.
    pub targets: Vec<ShortReviewTarget>,
    pub recordings: Vec<RecordingHold>,
}

impl ShortReviewPreview {
    pub fn read(lib: &Library, config: &Config, queue: &ReviewQueue) -> Result<Self> {
        Self::read_using(config, queue, &mut ReviewFiles::new(lib))
    }

    pub fn read_using(
        config: &Config,
        queue: &ReviewQueue,
        files: &mut ReviewFiles<'_>,
    ) -> Result<Self> {
        Self::read_scoped(config, queue, files, None)
    }

    /// The structured token is also the CLI's round-trippable dry-run report.
    pub fn confirmation(&self) -> Preview<Self, Self> {
        Preview::from_resolved(self, Clone::clone, |preview| Ok(preview.clone()))
            .expect("copying the Review preview cannot fail")
    }

    fn read_scoped(
        config: &Config,
        queue: &ReviewQueue,
        files: &mut ReviewFiles<'_>,
        scope: Option<&BTreeSet<(MeetingId, SpeakerId)>>,
    ) -> Result<Self> {
        let included = |id: &MeetingId, speaker| {
            scope.is_none_or(|scope| scope.contains(&(id.clone(), speaker)))
        };
        let targets: Vec<_> = queue
            .entries
            .iter()
            .filter_map(|entry| entry.short_target.clone())
            .filter(|target| included(&target.meeting_id, target.speaker_id))
            .collect();
        if targets.is_empty() {
            return Ok(Self::default());
        }
        let folded: BTreeSet<_> = queue
            .groups
            .as_deref()
            .unwrap_or_default()
            .iter()
            .flat_map(|group| {
                group
                    .occurrences
                    .iter()
                    .map(super::IdentityOccurrence::key)
                    .filter(|key| included(key.0, key.1))
                    .skip(1)
            })
            .collect();
        let voices = targets
            .iter()
            .filter(|target| !folded.contains(&(&target.meeting_id, target.speaker_id)))
            .count();
        let groups = by_meeting(&targets);
        let at = now();
        let mut recordings = Vec::new();
        for (id, targets) in &groups {
            let (_, before) = files.find(id).map_err(|e| Error::Service {
                code: e.code(),
                message: e.to_string(),
            })?;
            let after = plan_meeting(before, targets, at);
            if let Some(hold) = recording_hold(before, &after, config, at) {
                recordings.push(hold);
            }
        }
        Ok(Self {
            voices,
            meetings: groups.len(),
            targets,
            recordings,
        })
    }
}

pub fn preview_short_reviews(lib: &Library, config: &Config) -> Result<ShortReviewPreview> {
    let mut files = ReviewFiles::new(lib);
    let queue = super::configured_review_queue_using(lib, config, &mut files)?;
    Ok(ShortReviewPreview::read_using(config, &queue, &mut files)?
        .confirmation()
        .label)
}

fn by_meeting(targets: &[ShortReviewTarget]) -> BTreeMap<&MeetingId, Vec<&ShortReviewTarget>> {
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for target in targets {
        groups.entry(&target.meeting_id).or_default().push(target);
    }
    groups
}

fn plan_meeting(before: &Meeting, targets: &[&ShortReviewTarget], at: Timestamp) -> Meeting {
    let mut after = before.clone();
    for target in targets {
        for member in shown_group(before, target.speaker_id) {
            if let Some(speaker) = after.speaker_mut(member) {
                speaker.review_dismissed_at.get_or_insert(at);
            }
        }
    }
    after
}

fn recording_hold(
    before: &Meeting,
    after: &Meeting,
    config: &Config,
    at: Timestamp,
) -> Option<RecordingHold> {
    if retention::eligible(before, config, at, false) != Verdict::Keep(KeepReason::WaitingForNames)
    {
        return None;
    }
    let before_status = retention::explain(before, config, at, false);
    if before_status
        .blocking_speakers
        .iter()
        .all(|speaker| speaker.dismissed_at.is_some())
    {
        return None;
    }
    // Ignore transient jobs to disclose the earliest possible deletion.
    // Pre-existing dismissals also have to finish their own grace period.
    let after = retention::explain(after, config, at, false);
    let settled = after
        .blocking_speakers
        .iter()
        .map(|speaker| speaker.dismissed_at)
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .max()?;
    let delay = settled.signed_duration_since(at) + DISMISS_GRACE;
    Some(RecordingHold {
        meeting_id: before.id.clone(),
        eligible_after_s: delay.num_seconds() + i64::from(delay.subsec_nanos() > 0),
    })
}

fn undisclosed_hold(
    before: &Meeting,
    after: &Meeting,
    config: &Config,
    at: Timestamp,
    disclosed: &BTreeMap<MeetingId, i64>,
) -> bool {
    recording_hold(before, after, config, at).is_some_and(|current| {
        disclosed
            .get(&current.meeting_id)
            .is_none_or(|delay| current.eligible_after_s < *delay)
    })
}

#[derive(Debug, Serialize)]
pub struct ShortReviewSkip {
    #[serde(flatten)]
    pub target: ShortReviewTarget,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retryable: bool,
}

#[derive(Default, Debug, Serialize)]
pub struct ShortReviewOutcome {
    /// Exact occurrences whose dismissal flags changed.
    pub changed: Vec<ShortReviewTarget>,
    pub skipped: Vec<ShortReviewSkip>,
    /// Occurrences left pending or with uncertain state after an I/O error.
    pub incomplete: Vec<ShortReviewTarget>,
    pub error: Option<&'static str>,
}

impl ShortReviewOutcome {
    fn skip(&mut self, target: &ShortReviewTarget, reason: &'static str) {
        self.skipped.push(ShortReviewSkip {
            target: target.clone(),
            reason,
            retryable: false,
        });
    }
}

/// Re-derive the preview for the approved occurrences inside the writer.
/// Other newly arrived voices are outside this approval's scope.
pub fn dismiss_short_reviews(
    tx: &mut WriteTx<'_>,
    config: &Config,
    preview: &ShortReviewPreview,
) -> Result<(ShortReviewOutcome, BulkDismiss)> {
    let scope: BTreeSet<_> = preview
        .targets
        .iter()
        .map(|target| (target.meeting_id.clone(), target.speaker_id))
        .collect();
    if scope.len() != preview.targets.len() {
        return Err(Error::InvalidInput(
            "A short review preview lists an occurrence twice.".into(),
        ));
    }
    let mut admitted_queue: Option<ReviewQueue> = None;
    let current = confirmation::admit(Some(preview), || {
        let lib = tx.library();
        let mut files = ReviewFiles::new(lib);
        let queue = super::configured_review_queue_using(lib, config, &mut files)?;
        let current = ShortReviewPreview::read_scoped(config, &queue, &mut files, Some(&scope))?;
        admitted_queue = Some(queue);
        Ok(current.confirmation())
    })?;
    let mut index = Index::open(tx.root())?;
    apply_with_queue(tx, config, &current.token, admitted_queue, |tx, meeting| {
        tx.save_meeting(meeting)?;
        index.upsert_meeting(tx, meeting)
    })
}

#[cfg(test)]
pub(super) fn apply(
    tx: &mut WriteTx<'_>,
    config: &Config,
    preview: &ShortReviewPreview,
    save: impl FnMut(&mut WriteTx<'_>, &Meeting) -> Result<()>,
) -> Result<(ShortReviewOutcome, BulkDismiss)> {
    apply_with_queue(tx, config, preview, None, save)
}

fn apply_with_queue(
    tx: &mut WriteTx<'_>,
    config: &Config,
    preview: &ShortReviewPreview,
    queue: Option<ReviewQueue>,
    mut save: impl FnMut(&mut WriteTx<'_>, &Meeting) -> Result<()>,
) -> Result<(ShortReviewOutcome, BulkDismiss)> {
    let current = match queue {
        Some(queue) => queue,
        None => configured_review_queue(tx.library(), config)?,
    };
    let current = short_revisions(&current);
    let holds = preview
        .recordings
        .iter()
        .map(|hold| (hold.meeting_id.clone(), hold.eligible_after_s))
        .collect();
    let mut unique = BTreeSet::new();
    if preview
        .targets
        .iter()
        .any(|target| !unique.insert((&target.meeting_id, target.speaker_id)))
    {
        return Err(Error::InvalidInput(
            "A short review preview lists an occurrence twice.".into(),
        ));
    }

    let mut outcome = ShortReviewOutcome::default();
    let mut receipt = BulkDismiss {
        patches: BTreeMap::new(),
        disclosed_holds: holds,
    };
    let at = now();
    let lib = tx.library().clone();
    let lookup = lib.meeting_lookup()?;
    let mut group = None;
    for (id, targets) in by_meeting(&preview.targets) {
        if outcome.error.is_some() {
            outcome.incomplete.extend(targets.into_iter().cloned());
            continue;
        }
        let mut current_meeting = None;
        let eligible: Vec<_> = targets
            .into_iter()
            .filter(|target| {
                if is_current(&current, target) {
                    true
                } else {
                    let meeting = current_meeting
                        .get_or_insert_with(|| lookup.find_without_words(id).ok().map(|(_, m)| m));
                    let reason = if meeting
                        .as_ref()
                        .and_then(|meeting| meeting.speaker(target.speaker_id))
                        .is_some_and(|speaker| {
                            speaker.assignment == Assignment::Suggested
                                || speaker.suggestion.is_some()
                        }) {
                        "new_suggestion"
                    } else {
                        "voice_changed"
                    };
                    outcome.skip(target, reason);
                    false
                }
            })
            .collect();
        if eligible.is_empty() {
            continue;
        }
        let Some(before) =
            open_for_change(tx, &mut group, id, eligible.iter().copied(), &mut outcome)
        else {
            continue;
        };
        let after = plan_meeting(&before, &eligible, at);
        if undisclosed_hold(&before, &after, config, at, &receipt.disclosed_holds) {
            for target in eligible {
                outcome.skip(target, "recording_hold_changed");
            }
            continue;
        }
        let patches = eligible
            .iter()
            .map(|target| Dismissal::between(&before, &after, target))
            .collect::<Vec<_>>();
        let saved = save(tx, &after);
        if publish_result(tx, id, &patches, true, saved, &mut outcome) {
            receipt.patches.insert(id.clone(), patches);
        }
    }
    Ok((outcome, receipt))
}

type Revisions<'a> = HashMap<(&'a MeetingId, SpeakerId), &'a str>;

fn short_revisions(queue: &ReviewQueue) -> Revisions<'_> {
    queue
        .entries
        .iter()
        .filter_map(|entry| entry.short_target.as_ref())
        .map(|target| {
            (
                (&target.meeting_id, target.speaker_id),
                target.revision.as_str(),
            )
        })
        .collect()
}

fn is_current(revisions: &Revisions<'_>, target: &ShortReviewTarget) -> bool {
    revisions.get(&(&target.meeting_id, target.speaker_id)) == Some(&target.revision.as_str())
}

/// One reading of the queue for a few meetings. No job can start on it until
/// they are saved: a claim waits for the fence.
struct QueueGroup {
    jobs: ActiveJobSnapshot,
    meetings_left: usize,
    _fence: FenceGuard,
}

const QUEUE_GROUP: usize = 8;

fn open_in_group(
    tx: &WriteTx<'_>,
    group: &mut Option<QueueGroup>,
    id: &MeetingId,
) -> Result<Meeting> {
    if group.as_ref().is_none_or(|group| group.meetings_left == 0) {
        // Let waiting claims pass first.
        *group = None;
        let fence = claim_fence(tx.root())?;
        *group = Some(QueueGroup {
            jobs: Queue::open(tx.root())?.active_jobs()?,
            meetings_left: QUEUE_GROUP,
            _fence: fence,
        });
    }
    let group = group.as_mut().expect("the group was just read");
    group.meetings_left -= 1;
    dismissable_meeting_in(tx, id, &group.jobs)
}

fn open_for_change<'a>(
    tx: &WriteTx<'_>,
    group: &mut Option<QueueGroup>,
    id: &MeetingId,
    targets: impl IntoIterator<Item = &'a ShortReviewTarget>,
    outcome: &mut ShortReviewOutcome,
) -> Option<Meeting> {
    match open_in_group(tx, group, id) {
        Ok(meeting) => Some(meeting),
        Err(error)
            if matches!(
                error,
                Error::LibraryBusy(_) | Error::NotFound(_) | Error::InvalidInput(_)
            ) =>
        {
            for target in targets {
                outcome.skip(target, error.code());
            }
            None
        }
        Err(error) => {
            outcome.error = Some(error.code());
            outcome.incomplete.extend(targets.into_iter().cloned());
            None
        }
    }
}

/// Read the canonical flags on error. Syncing or rendering derived files
/// can fail after the atomic replacement of meeting.json succeeded.
fn publish_result(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    patches: &[Dismissal],
    dismissed: bool,
    saved: Result<()>,
    outcome: &mut ShortReviewOutcome,
) -> bool {
    let persisted = match saved {
        Ok(()) => true,
        Err(error) => {
            outcome.error = Some(error.code());
            tx.load_meeting(id).is_ok_and(|meeting| {
                patches
                    .iter()
                    .all(|patch| patch.flags_match(&meeting, dismissed))
            })
        }
    };
    let rows = patches.iter().map(|patch| patch.target.clone());
    if persisted {
        outcome.changed.extend(rows);
    } else {
        outcome.incomplete.extend(rows);
    }
    persisted
}

#[derive(Clone)]
struct Dismissal {
    target: ShortReviewTarget,
    // Changed member flags only. A group can have members already dismissed.
    flags: Vec<(SpeakerId, Timestamp)>,
}

impl Dismissal {
    fn between(before: &Meeting, after: &Meeting, target: &ShortReviewTarget) -> Self {
        let flags = shown_group(before, target.speaker_id)
            .into_iter()
            .filter_map(|id| {
                let at = after.speaker(id)?.review_dismissed_at?;
                before
                    .speaker(id)?
                    .review_dismissed_at
                    .is_none()
                    .then_some((id, at))
            })
            .collect();
        Self {
            target: target.clone(),
            flags,
        }
    }

    fn flags_match(&self, meeting: &Meeting, applied: bool) -> bool {
        self.flags.iter().all(|(id, at)| {
            meeting
                .speaker(*id)
                .is_some_and(|speaker| speaker.review_dismissed_at == applied.then_some(*at))
        })
    }

    fn set(&self, meeting: &mut Meeting, applied: bool) {
        for &(id, at) in &self.flags {
            if let Some(speaker) = meeting.speaker_mut(id) {
                speaker.review_dismissed_at = applied.then_some(at);
            }
        }
    }
}

/// Session-only history. Each occurrence is checked independently and only
/// the flags this decision changed are written.
#[derive(Clone, Default)]
pub struct BulkDismiss {
    patches: BTreeMap<MeetingId, Vec<Dismissal>>,
    disclosed_holds: BTreeMap<MeetingId, i64>,
}

impl BulkDismiss {
    pub fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }

    /// Replay unchanged occurrences; return the receipt for the opposite
    /// action. Keep busy meetings and incomplete writes in this receipt for
    /// a safe retry.
    pub fn replay(
        &mut self,
        lib: &Library,
        config: &Config,
        redo: bool,
    ) -> Result<(ShortReviewOutcome, Self)> {
        lib.write(|tx| {
            let current = redo
                .then(|| configured_review_queue(tx.library(), config))
                .transpose()?;
            let current = current.as_ref().map(short_revisions);
            let mut outcome = ShortReviewOutcome::default();
            let mut opposite = Self {
                patches: BTreeMap::new(),
                disclosed_holds: self.disclosed_holds.clone(),
            };
            let mut retry = BTreeMap::new();
            let mut index: Option<Index> = None;
            let at = now();
            let mut group = None;
            for (id, patches) in &self.patches {
                if outcome.error.is_some() {
                    outcome
                        .incomplete
                        .extend(patches.iter().map(|patch| patch.target.clone()));
                    retry.insert(id.clone(), patches.clone());
                    continue;
                }
                let skipped_before = outcome.skipped.len();
                let Some(before) = open_for_change(
                    tx,
                    &mut group,
                    id,
                    patches.iter().map(|patch| &patch.target),
                    &mut outcome,
                ) else {
                    let skipped = &mut outcome.skipped[skipped_before..];
                    let busy = skipped
                        .first()
                        .is_some_and(|skip| skip.reason == "library_busy");
                    if busy {
                        for skip in skipped {
                            skip.retryable = true;
                        }
                    }
                    if busy || outcome.error.is_some() {
                        retry.insert(id.clone(), patches.clone());
                    }
                    continue;
                };
                let mut after = before.clone();
                let mut evidence = before.clone();
                for patch in patches {
                    patch.set(&mut evidence, false);
                }
                let mut eligible = Vec::new();
                for patch in patches {
                    if !patch.flags_match(&before, !redo)
                        || revision(&evidence, patch.target.speaker_id)? != patch.target.revision
                        || current
                            .as_ref()
                            .is_some_and(|current| !is_current(current, &patch.target))
                    {
                        outcome.skip(&patch.target, "voice_changed");
                        continue;
                    }
                    let mut patch = patch.clone();
                    if redo {
                        for (_, timestamp) in &mut patch.flags {
                            *timestamp = at;
                        }
                    }
                    patch.set(&mut after, redo);
                    eligible.push(patch);
                }
                if eligible.is_empty() {
                    continue;
                }
                if redo && undisclosed_hold(&before, &after, config, at, &self.disclosed_holds) {
                    for patch in eligible {
                        outcome.skip(&patch.target, "recording_hold_changed");
                    }
                    continue;
                }
                let saved = tx.save_meeting(&after).and_then(|()| {
                    let idx = match &mut index {
                        Some(idx) => idx,
                        None => index.insert(Index::open(tx.root())?),
                    };
                    idx.upsert_meeting(tx, &after)
                });
                if publish_result(tx, id, &eligible, redo, saved, &mut outcome) {
                    opposite.patches.insert(id.clone(), eligible);
                } else {
                    // Retrying Redo still expects the previous undone state.
                    retry.insert(id.clone(), eligible);
                }
            }
            self.patches = retry;
            Ok((outcome, opposite))
        })
    }
}
