//! Speaker grouping (design §6.4): over-split speakers of one meeting shown
//! as one voice through `Meeting::speaker_groups`, an overlay of speaker IDs.
//! Speakers, segments, centroids, assignments and samples are never
//! rewritten, so ungrouping is exact. Everything that displays, indexes or
//! names speakers reads them through [`effective_speaker`]; automatic
//! identity producers leave grouped members frozen ([`is_grouped_member`]).
//!
//! Invariants (checked on every save, [`check_overlay`]; a loaded file that
//! breaks them has the offending groups ignored, [`sanitize_overlay`]): a
//! speaker is in at most one group; the kept speaker is not a member; every
//! ID exists; members share the kept speaker's track, never the paired
//! microphone track; and no group holds two speakers proven to be different
//! people, a person another member rejected, or a `not_same` pair.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{sample_of_speaker, save_and_index};
use crate::config::Thresholds;
use crate::identity::{self, MergeInput};
use crate::index::Index;
use crate::publication::TranscriptRevision;
use crate::schema::{
    Assignment, GroupOrigin, Meeting, ProcessingStatus, ReviewSource, Speaker, SpeakerGroup,
    Strength, VoiceprintKind, Voiceprints,
};
use crate::{Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx};

// ---- reading the overlay ----

/// The speaker `id` is shown as: its group's kept speaker when it is a
/// grouped member, else itself. The one rule every consumer applies.
pub fn effective_speaker(meeting: &Meeting, id: SpeakerId) -> SpeakerId {
    meeting
        .speaker_groups
        .iter()
        .find(|g| g.members.contains(&id))
        .map_or(id, |g| g.kept)
}

/// The group `id` belongs to (as kept speaker or member).
pub fn group_of(meeting: &Meeting, id: SpeakerId) -> Option<&SpeakerGroup> {
    meeting.speaker_groups.iter().find(|g| g.contains(id))
}

/// Whether `id` is a grouped member (shown as another speaker). Members are
/// frozen: automatic identity producers leave their assignment, suggestion
/// and rejections intact. A group dispute also withdraws reader and
/// weak automatic samples from the members' speech.
pub fn is_grouped_member(meeting: &Meeting, id: SpeakerId) -> bool {
    meeting
        .speaker_groups
        .iter()
        .any(|g| g.members.contains(&id))
}

/// The speakers shown, in meeting order: every speaker that is not a
/// grouped member.
pub fn effective_speakers(meeting: &Meeting) -> impl Iterator<Item = &Speaker> {
    meeting
        .speakers
        .iter()
        .filter(|s| !is_grouped_member(meeting, s.id))
}

/// Talk time shown for `id`: its group's total when it is a kept speaker,
/// else its own.
pub fn effective_talk_s(meeting: &Meeting, id: SpeakerId) -> f64 {
    match meeting.speaker_groups.iter().find(|g| g.kept == id) {
        Some(g) => g
            .speakers()
            .filter_map(|s| meeting.speaker(s))
            .map(|s| s.talk_s)
            .sum(),
        None => meeting.speaker(id).map_or(0.0, |s| s.talk_s),
    }
}

/// Speakers of `meeting` auto-named as a person whose voiceprints hold a
/// caption sample learned from that speaker in this meeting: for grouping
/// they count like confirmed speakers.
pub fn caption_proven(lib: &Library, meeting: &Meeting) -> Result<BTreeMap<SpeakerId, PersonId>> {
    caption_proven_with(meeting, |person| lib.load_voiceprints(person))
}

/// [`caption_proven`] with a caller-provided voiceprint loader so batch
/// callers can cache loaded voiceprints across meetings.
pub fn caption_proven_with(
    meeting: &Meeting,
    mut load: impl FnMut(&PersonId) -> Result<Voiceprints>,
) -> Result<BTreeMap<SpeakerId, PersonId>> {
    let mut out = BTreeMap::new();
    let mut prints: BTreeMap<PersonId, Voiceprints> = BTreeMap::new();
    for s in &meeting.speakers {
        let (Assignment::Auto, Some(person)) = (s.assignment, &s.person_id) else {
            continue;
        };
        if !prints.contains_key(person) {
            prints.insert(person.clone(), load(person)?);
        }
        if prints[person].embeddings.iter().any(|e| {
            matches!(
                e.source.kind,
                VoiceprintKind::Captions | VoiceprintKind::UiActivity
            ) && sample_of_speaker(e, meeting, s.id, None)
        }) {
            out.insert(s.id, person.clone());
        }
    }
    Ok(out)
}

// ---- invariants ----

fn identity_input(speaker: &Speaker, proven: &BTreeMap<SpeakerId, PersonId>) -> MergeInput {
    MergeInput {
        id: speaker.id,
        centroid: Vec::new(),
        talk_s: speaker.talk_s,
        confirmed_person: identity::proven_person(speaker, proven).cloned(),
        rejected: speaker.rejected_person_ids.clone(),
    }
}

/// Why `speakers` cannot be one group under the compatibility rule, naming
/// the first offending pair; `None` when they can.
fn incompatibility(
    meeting: &Meeting,
    speakers: &[SpeakerId],
    proven: &BTreeMap<SpeakerId, PersonId>,
    not_same: &[[SpeakerId; 2]],
) -> Option<String> {
    let inputs: Vec<MergeInput> = speakers
        .iter()
        .filter_map(|id| meeting.speaker(*id))
        .map(|s| identity_input(s, proven))
        .collect();
    if identity::compatible(&inputs, not_same) {
        return None;
    }
    for (i, a) in inputs.iter().enumerate() {
        for b in &inputs[i + 1..] {
            if identity::compatible(&[a.clone(), b.clone()], not_same) {
                continue;
            }
            let why = match (&a.confirmed_person, &b.confirmed_person) {
                (Some(p), Some(q)) if p != q => "are different people".to_owned(),
                (Some(p), _) if b.rejected.contains(p) => {
                    format!("{} was marked not to be {p}", b.id)
                }
                (_, Some(q)) if a.rejected.contains(q) => {
                    format!("{} was marked not to be {q}", a.id)
                }
                _ => "were marked as not the same person".to_owned(),
            };
            return Some(format!("{} and {} {why}", a.id, b.id));
        }
    }
    Some("the speakers are not compatible".to_owned())
}

/// What is wrong with `group` given the groups `accepted` before it; `None`
/// when it is valid.
fn group_problem(
    meeting: &Meeting,
    group: &SpeakerGroup,
    accepted: &[SpeakerGroup],
    proven: &BTreeMap<SpeakerId, PersonId>,
) -> Option<String> {
    if group.members.is_empty() {
        return Some("it has no members".into());
    }
    if group.members.windows(2).any(|w| w[0] >= w[1]) || group.members.contains(&group.kept) {
        return Some("it lists a speaker twice".into());
    }
    if accepted.iter().any(|g| g.id == group.id) {
        return Some(format!("another group is also {}", group.id));
    }
    let Some(kept) = meeting.speaker(group.kept) else {
        return Some(format!("speaker {} does not exist", group.kept));
    };
    for m in &group.members {
        match meeting.speaker(*m) {
            None => return Some(format!("speaker {m} does not exist")),
            Some(s) if s.track != kept.track => {
                return Some(format!("{m} is on another track than {}", group.kept));
            }
            Some(_) => {}
        }
    }
    if meeting.paired_mic_track() == Some(kept.track.as_str()) {
        return Some("it is on the paired microphone track".into());
    }
    if let Some(s) = group
        .speakers()
        .find(|s| accepted.iter().any(|g| g.contains(*s)))
    {
        return Some(format!("{s} is already in another group"));
    }
    let speakers: Vec<SpeakerId> = group.speakers().collect();
    incompatibility(meeting, &speakers, proven, &meeting.not_same)
}

/// The first problem of `meeting`'s grouping overlay; `Ok` when it holds
/// every invariant. `proven` adds caption-proven speakers to the confirmed
/// ones (`None`: confirmed only, as on load and save, which read no
/// voiceprints).
pub fn check_overlay(
    meeting: &Meeting,
    proven: Option<&BTreeMap<SpeakerId, PersonId>>,
) -> std::result::Result<(), String> {
    let none = BTreeMap::new();
    let proven = proven.unwrap_or(&none);
    for (i, g) in meeting.speaker_groups.iter().enumerate() {
        if let Some(why) = group_problem(meeting, g, &meeting.speaker_groups[..i], proven) {
            return Err(format!("group {}: {why}", g.id));
        }
    }
    for (i, &[a, b]) in meeting.not_same.iter().enumerate() {
        if a >= b || meeting.speaker(a).is_none() || meeting.speaker(b).is_none() {
            return Err(format!(
                "not_same pair {a}/{b} is not two existing speakers in order"
            ));
        }
        if meeting.not_same[..i].contains(&[a, b]) {
            return Err(format!("not_same pair {a}/{b} is listed twice"));
        }
    }
    Ok(())
}

/// The people `id` is never named or suggested as: its own rejections and,
/// for a group's kept speaker, every member's too (the group is one voice).
pub fn effective_rejections(meeting: &Meeting, id: SpeakerId) -> Vec<PersonId> {
    let mut out: Vec<PersonId> = Vec::new();
    let speakers: Vec<SpeakerId> = match meeting.speaker_groups.iter().find(|g| g.kept == id) {
        Some(g) => g.speakers().collect(),
        None => vec![id],
    };
    for s in speakers.iter().filter_map(|s| meeting.speaker(*s)) {
        for p in &s.rejected_person_ids {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
    }
    out
}

/// Removes the weak `auto` samples `members` of `meeting` learned from their
/// own auto names: for speakers a publication grouped after it had already
/// synced their weak samples (a full reprocess), so a grouped member's auto
/// name teaches nothing, as when grouping precedes the sync. Caption and
/// confirmed samples stay.
pub fn drop_member_auto_samples(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    members: &[SpeakerId],
) -> Result<()> {
    let named: Vec<_> = members
        .iter()
        .filter_map(|&m| meeting.speaker(m))
        .filter(|s| s.assignment == Assignment::Auto)
        .filter_map(|s| Some((s.id, s.person_id.as_ref()?)))
        .collect();
    super::check_voiceprint_owners(tx.library(), named.iter().map(|&(_, person)| person))?;
    for (m, person) in named {
        let auto_id = super::weak_sample(meeting, m, person)?.map(|v| v.id);
        let mut prints = tx.library().load_own_voiceprints(person)?;
        let before = prints.embeddings.len();
        prints.embeddings.retain(|e| {
            !(e.strength == Strength::Weak
                && e.source.kind == VoiceprintKind::Auto
                && sample_of_speaker(e, meeting, m, auto_id.as_ref()))
        });
        if prints.embeddings.len() != before {
            tx.save_voiceprints(&prints)?;
        }
    }
    Ok(())
}

/// Dissolves the groups that break an invariant (in order, each against
/// the groups kept before it) and drops invalid `not_same` pairs. A note
/// (`grouping`) names each dissolved group when `note` says so for its
/// origin. Returns the dissolved groups.
fn dissolve_invalid(
    meeting: &mut Meeting,
    proven: &BTreeMap<SpeakerId, PersonId>,
    note: impl Fn(&SpeakerGroup) -> bool,
) -> Vec<SpeakerGroup> {
    // Pairs first: a hand-edited reversed pair still separates its speakers.
    let mut pairs: Vec<[SpeakerId; 2]> = Vec::with_capacity(meeting.not_same.len());
    for [a, b] in std::mem::take(&mut meeting.not_same) {
        let pair = sorted(a, b);
        if a != b
            && meeting.speaker(a).is_some()
            && meeting.speaker(b).is_some()
            && !pairs.contains(&pair)
        {
            pairs.push(pair);
        }
    }
    pairs.sort();
    meeting.not_same = pairs;
    let mut kept: Vec<SpeakerGroup> = Vec::with_capacity(meeting.speaker_groups.len());
    let mut dissolved = Vec::new();
    let mut notes = Vec::new();
    for g in std::mem::take(&mut meeting.speaker_groups) {
        match group_problem(meeting, &g, &kept, proven) {
            None => kept.push(g),
            Some(why) => {
                if note(&g) {
                    notes.push(format!(
                        "the merge of {} with {} was undone: {why}",
                        g.kept,
                        g.members
                            .iter()
                            .map(SpeakerId::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                dissolved.push(g);
            }
        }
    }
    meeting.speaker_groups = kept;
    meeting.add_review_notes(ReviewSource::Grouping, notes);
    dissolved
}

/// Load-time leniency: groups of `meeting` that break an invariant (only
/// possible from a hand-edited file) are ignored, each with a `grouping`
/// review note, and invalid `not_same` pairs are dropped; never an error.
/// Returns whether anything was dropped.
pub fn sanitize_overlay(meeting: &mut Meeting) -> bool {
    if meeting.speaker_groups.is_empty() && meeting.not_same.is_empty() {
        return false;
    }
    if check_overlay(meeting, None).is_ok() {
        return false;
    }
    dissolve_invalid(meeting, &BTreeMap::new(), |_| true);
    true
}

/// Dissolves every group an identity change made incompatible (with
/// caption-proven speakers counted as confirmed): `Auto` groups silently,
/// `User` groups with a `grouping` review note. Returns the dissolved groups.
pub fn reconcile_auto_groups(
    meeting: &mut Meeting,
    proven: &BTreeMap<SpeakerId, PersonId>,
) -> Vec<SpeakerGroup> {
    let mut removed = dissolve_invalid(meeting, proven, |g| g.origin == GroupOrigin::User);
    let evidence = super::UserSpeakerEvidence::of(meeting);
    let blocked: Vec<_> = meeting
        .speaker_groups
        .iter()
        .filter(|group| {
            matches!(group.origin, GroupOrigin::Auto { .. })
                && evidence.conflict(meeting, group.kept, None).is_some()
        })
        .cloned()
        .collect();
    meeting
        .speaker_groups
        .retain(|group| !blocked.contains(group));
    removed.extend(blocked);
    removed
}

/// What [`apply_auto_groups`] changed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct GroupingChange {
    /// Groups created or grown.
    pub groups_added: usize,
    /// Groups dissolved because they became incompatible.
    pub dissolved: Vec<SpeakerGroup>,
}

/// The automatic grouping step every publishing path runs after
/// resolution and caption naming: [`reconcile_auto_groups`], then
/// [`identity::auto_groups`] at `auto_merge` (none set: no new groups),
/// with the meeting's roster as floor.
pub fn apply_auto_groups(
    meeting: &mut Meeting,
    model: &str,
    thresholds: Option<&Thresholds>,
    proven: &BTreeMap<SpeakerId, PersonId>,
) -> Result<GroupingChange> {
    let before = meeting.speaker_groups.clone();
    let mut dissolved = reconcile_auto_groups(meeting, proven);
    let floor = meeting.roster_floor();
    meeting.speaker_groups = identity::auto_groups(
        meeting,
        model,
        thresholds.and_then(|t| t.auto_merge),
        floor,
        proven,
    )?;
    dissolved.extend(reconcile_auto_groups(meeting, proven));
    Ok(GroupingChange {
        groups_added: meeting
            .speaker_groups
            .iter()
            .filter(|g| !before.contains(g))
            .count(),
        dissolved,
    })
}

// ---- suggestions ----

/// Two shown speakers that may be one voice ([`duplicate_suggestions`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DuplicateSuggestion {
    /// The speaker a merge would keep.
    pub a: SpeakerId,
    /// The speaker that sounds like `a`.
    pub b: SpeakerId,
    /// Cosine of the two (group) centroids.
    pub score: f32,
}

/// Pairs of shown speakers (a group counts as one, with its talk-weighted
/// centroid of `model`) on the same track, never the paired microphone,
/// that are compatible, not separated (`not_same`) and whose similarity is
/// in [`merge`, `auto_merge`) (no upper bound without `auto_merge`). Empty
/// without a calibrated `merge`. Best first. Pure: `proven` comes from
/// [`caption_proven`]. Computed on demand, never stored.
pub fn duplicate_suggestions(
    meeting: &Meeting,
    model: &str,
    thresholds: Option<&Thresholds>,
    proven: &BTreeMap<SpeakerId, PersonId>,
) -> Result<Vec<DuplicateSuggestion>> {
    let Some(merge) = thresholds.and_then(|t| t.merge) else {
        return Ok(Vec::new());
    };
    let upper = thresholds.and_then(|t| t.auto_merge);
    let paired = meeting.paired_mic_track();
    let inputs: Vec<MergeInput> = meeting
        .speakers
        .iter()
        .map(|s| identity::merge_input(s, model, proven))
        .collect::<Result<_>>()?;
    let position = |id: SpeakerId| meeting.speakers.iter().position(|s| s.id == id);
    let units: Vec<(&str, Vec<usize>, Vec<f32>)> = effective_speakers(meeting)
        .filter(|s| Some(s.track.as_str()) != paired)
        .filter_map(|s| {
            let members: Vec<usize> = match group_of(meeting, s.id) {
                Some(g) => g.speakers().filter_map(position).collect(),
                None => position(s.id).into_iter().collect(),
            };
            let centroid = identity::group_centroid(&inputs, &members)?;
            Some((s.track.as_str(), members, centroid))
        })
        .collect();
    let mut out = Vec::new();
    for (i, (track_a, a, ca)) in units.iter().enumerate() {
        for (track_b, b, cb) in &units[i + 1..] {
            if track_a != track_b {
                continue;
            }
            let score = identity::cosine(ca, cb);
            if score.is_nan() || score < merge || upper.is_some_and(|u| score >= u) {
                continue;
            }
            let both: Vec<MergeInput> = a.iter().chain(b).map(|&k| inputs[k].clone()).collect();
            if !identity::compatible(&both, &meeting.not_same) {
                continue;
            }
            let all: Vec<usize> = a.iter().chain(b).copied().collect();
            let kept = identity::kept_speaker(&inputs, &all).expect("two units");
            let (ka, kb) = (
                effective_speaker(meeting, inputs[a[0]].id),
                effective_speaker(meeting, inputs[b[0]].id),
            );
            let (first, second) = if a.contains(&kept) {
                (ka, kb)
            } else {
                (kb, ka)
            };
            out.push(DuplicateSuggestion {
                a: first,
                b: second,
                score,
            });
        }
    }
    out.sort_by(|x, y| {
        y.score
            .total_cmp(&x.score)
            .then(x.a.cmp(&y.a))
            .then(x.b.cmp(&y.b))
    });
    Ok(out)
}

// ---- writes ----

/// What a grouping or identity write prepared outside the lock assumed:
/// the meeting's raw speaker numbering and its grouping overlay. Writes
/// refuse to act on a meeting that changed since ([`check_speaker_fence`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeakerFence {
    pub speaker_namespace: String,
    pub grouping_revision: String,
}

impl SpeakerFence {
    pub fn of(meeting: &Meeting) -> Self {
        Self {
            speaker_namespace: meeting.speaker_namespace.clone(),
            grouping_revision: meeting.grouping_revision(),
        }
    }
}

/// Revision of a displayed speaker and the kept speaker a naming would
/// affect. The fence also detects reanalysis and changes to speaker groups.
pub fn speaker_revision(meeting: &Meeting, speaker: &Speaker) -> String {
    let kept_id = effective_speaker(meeting, speaker.id);
    let kept = meeting.speaker(kept_id).filter(|s| s.id != speaker.id);
    let snapshot = (&meeting.id, SpeakerFence::of(meeting), speaker, kept);
    crate::schema::sha256_hex(&serde_json::to_vec(&snapshot).expect("speaker snapshot serializes"))
}

pub fn check_speaker_revision(meeting: &Meeting, speaker: SpeakerId, expected: &str) -> Result<()> {
    if meeting
        .speaker(speaker)
        .is_some_and(|s| speaker_revision(meeting, s) == expected)
    {
        return Ok(());
    }
    Err(Error::Service {
        code: "speaker_changed",
        message: "The speaker or suggestion changed. Read the meeting again, then decide.".into(),
    })
}

/// `speakers_reanalysed` when `meeting` was reanalysed since `fence` was
/// taken, `speakers_regrouped` when its speakers were grouped or separated
/// since. Callers of identity writes (`name_speaker`, `reject_suggestion`)
/// run [`check_speaker_fence_at`] in the same write.
pub fn check_speaker_fence(meeting: &Meeting, fence: &SpeakerFence) -> Result<()> {
    if meeting.speaker_namespace != fence.speaker_namespace {
        return Err(Error::Service {
            code: "speakers_reanalysed",
            message: format!(
                "the speakers of {} were reanalysed; review again",
                meeting.id
            ),
        });
    }
    if meeting.grouping_revision() != fence.grouping_revision {
        return Err(Error::Service {
            code: "speakers_regrouped",
            message: format!(
                "the speakers of {} were regrouped; review again",
                meeting.id
            ),
        });
    }
    Ok(())
}

/// [`check_speaker_fence`] on the meeting as stored, inside a write.
pub fn check_speaker_fence_at(
    tx: &WriteTx<'_>,
    meeting_id: &MeetingId,
    fence: &SpeakerFence,
) -> Result<()> {
    check_speaker_fence(
        &tx.library().load_meeting_without_segments(meeting_id)?,
        fence,
    )
}

/// The meeting, if "Can't tell" may change it now: processing done and no job
/// working on it ([`crate::queue::Queue::check_meeting_idle`]). A voice job
/// learns the same turns whatever is dismissed.
pub(super) fn dismissable_meeting(tx: &mut WriteTx<'_>, meeting_id: &MeetingId) -> Result<Meeting> {
    super::editable_meeting(
        tx,
        meeting_id,
        WRITING,
        super::EditBusy::ExceptConfirmAndVectors,
    )
}

/// [`dismissable_meeting`] for grouping, which changes the turns a voice job is
/// bound to and so waits for it.
pub(super) fn writable_meeting(tx: &mut WriteTx<'_>, meeting_id: &MeetingId) -> Result<Meeting> {
    super::editable_meeting(tx, meeting_id, WRITING, super::EditBusy::ExceptVectors)
}

const WRITING: &str = "changing its speakers";

/// [`dismissable_meeting`] checked against `jobs`, read under a cleanup fence
/// the caller holds until the meeting is saved.
pub(super) fn dismissable_meeting_in(
    tx: &WriteTx<'_>,
    meeting_id: &MeetingId,
    jobs: &crate::queue::ActiveJobSnapshot,
) -> Result<Meeting> {
    debug_assert!(crate::cleanup::fence_held());
    let meeting = super::processed_meeting(tx, meeting_id, WRITING)?;
    jobs.check_meeting_idle_except(&meeting, super::BESIDE_CONFIRM)?;
    Ok(meeting)
}

fn sorted(a: SpeakerId, b: SpeakerId) -> [SpeakerId; 2] {
    if a <= b { [a, b] } else { [b, a] }
}

fn add_not_same(meeting: &mut Meeting, a: SpeakerId, b: SpeakerId) -> Option<[SpeakerId; 2]> {
    let pair = sorted(a, b);
    (a != b && !meeting.not_same.contains(&pair)).then(|| {
        meeting.not_same.push(pair);
        meeting.not_same.sort();
        pair
    })
}

/// Takes `member` out of its group (dissolving a group left without
/// members) and remembers it as `not_same` with the kept speaker and every
/// remaining member, so it is never grouped back automatically with any of
/// them (an automatic run may still regroup the others among themselves).
/// Returns the group's kept speaker.
pub(super) fn separate_member(meeting: &mut Meeting, member: SpeakerId) -> Option<SpeakerId> {
    let g = meeting
        .speaker_groups
        .iter_mut()
        .find(|g| g.members.contains(&member))?;
    let kept = g.kept;
    g.members.retain(|m| *m != member);
    let remaining = g.members.clone();
    meeting.speaker_groups.retain(|g| !g.members.is_empty());
    for other in std::iter::once(kept).chain(remaining) {
        add_not_same(meeting, other, member);
    }
    Some(kept)
}

fn count_shown(meeting: &Meeting) -> usize {
    effective_speakers(meeting).count()
}

/// Result of [`group_speakers`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GroupOutcome {
    pub meeting_id: MeetingId,
    /// The group as saved.
    pub group: SpeakerGroup,
    /// The speaker the request asked to keep.
    pub requested_kept: SpeakerId,
    /// The kept speaker differs from the requested one: the rule keeps a
    /// confirmed (or caption-proven) member with the most talk time.
    pub kept_swapped: bool,
    /// `false` when the speakers were already one group.
    pub changed: bool,
    pub grouping_revision: String,
    /// The grouping is saved, but this work after it did not finish.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
}

/// Groups `kept` and `members` of a `done` meeting (design §6.4): their
/// groups join too (adding to a group extends it). The kept speaker follows
/// the rule of [`identity::kept_speaker`] (proven member with the most talk
/// time, else most talk time), whatever the request named. Refused when the
/// speakers span tracks, are on the paired microphone track, or are proven
/// to be different people / a person one of them rejected; `Auto` groups
/// also respect `not_same`, while a `User` merge clears the pairs it joins.
/// Fenced by `fence`; refused while a job works on the meeting. The
/// enrichment is marked stale. A kept speaker named or suggested as a
/// person a member rejected is resolved again (centroid of `model`,
/// `thresholds`), with its weak samples synced.
#[allow(clippy::too_many_arguments)]
pub fn group_speakers(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    kept: SpeakerId,
    members: &[SpeakerId],
    origin: GroupOrigin,
    fence: &SpeakerFence,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<GroupOutcome> {
    let lib = tx.library().clone();
    let mut meeting = writable_meeting(tx, meeting_id)?;
    check_speaker_fence(&meeting, fence)?;
    let mut set: BTreeSet<SpeakerId> = BTreeSet::new();
    let mut joined: Vec<SpeakerGroup> = Vec::new();
    let track = meeting
        .speaker(kept)
        .ok_or_else(|| super::speaker_not_found(meeting_id, kept))?
        .track
        .as_str();
    for id in std::iter::once(kept).chain(members.iter().copied()) {
        if id != kept && meeting.speaker(id).is_none() {
            return Err(super::speaker_not_found(meeting_id, id));
        }
        match group_of(&meeting, id) {
            Some(g) => {
                set.extend(g.speakers());
                if !joined.contains(g) {
                    joined.push(g.clone());
                }
            }
            None => {
                set.insert(id);
            }
        }
    }
    if set.len() < 2 {
        return Err(Error::InvalidInput(
            "name at least two different speakers to merge".into(),
        ));
    }
    if let [only] = joined.as_slice()
        && only.speakers().collect::<BTreeSet<_>>() == set
    {
        return Ok(GroupOutcome {
            meeting_id: meeting_id.clone(),
            group: only.clone(),
            requested_kept: kept,
            kept_swapped: only.kept != kept,
            changed: false,
            grouping_revision: meeting.grouping_revision(),
            followup_warnings: Vec::new(),
        });
    }
    let ids: Vec<SpeakerId> = set.iter().copied().collect();
    if let Some(other) = ids
        .iter()
        .find(|id| meeting.speaker(**id).is_some_and(|s| s.track != track))
    {
        return Err(Error::InvalidInput(format!(
            "{other} is on another track than {kept}; only speakers of one track can be merged"
        )));
    }
    if meeting.paired_mic_track() == Some(track) {
        return Err(Error::InvalidInput(format!(
            "{kept} is on the microphone track, whose speakers the two-track analysis already \
             decided; it cannot be merged"
        )));
    }
    let proven = caption_proven(&lib, &meeting)?;
    let origin = joined
        .iter()
        .fold(origin, |origin, group| match (origin, group.origin) {
            (GroupOrigin::Auto { score }, GroupOrigin::Auto { score: other }) => {
                GroupOrigin::Auto {
                    score: score.min(other),
                }
            }
            _ => GroupOrigin::User,
        });
    let not_same: Vec<[SpeakerId; 2]> = if origin == GroupOrigin::User {
        meeting
            .not_same
            .iter()
            .filter(|[a, b]| !(set.contains(a) && set.contains(b)))
            .copied()
            .collect()
    } else {
        meeting.not_same.clone()
    };
    if let Some(why) = incompatibility(&meeting, &ids, &proven, &not_same) {
        return Err(Error::InvalidInput(format!("cannot merge: {why}")));
    }
    let inputs: Vec<MergeInput> = ids
        .iter()
        .filter_map(|id| meeting.speaker(*id))
        .map(|s| identity_input(s, &proven))
        .collect();
    let all: Vec<usize> = (0..inputs.len()).collect();
    let new_kept = inputs[identity::kept_speaker(&inputs, &all).expect("two speakers")].id;
    meeting
        .speaker_groups
        .retain(|g| !g.speakers().any(|s| set.contains(&s)));
    let group = SpeakerGroup::new(new_kept, ids.iter().copied(), origin);
    meeting.speaker_groups.push(group.clone());
    meeting.speaker_groups.sort_by_key(|g| g.kept);
    meeting.not_same = not_same;
    check_overlay(&meeting, Some(&proven)).map_err(Error::Internal)?;
    let (mut renamed, _) = resolve_kept_against_members(&lib, &mut meeting, model, thresholds)?;
    tx.begin_transcript_merge(meeting_id)?;
    let result = (|| -> Result<GroupOutcome> {
        let _ = super::live_speaker::line_evidence_changed(tx, &mut meeting)?;
        for ch in &mut renamed {
            if let Some(sp) = meeting.speaker(ch.speaker_id) {
                ch.after = super::SpeakerState::of(sp);
            }
        }
        // Grouping changes the speakers shown in generated text and references.
        meeting.set_generated_stale();
        crate::learning::request_for_publication(
            tx,
            model,
            &TranscriptRevision::capture(&meeting)?,
        )?;
        if meeting
            .speaker(group.kept)
            .is_some_and(Speaker::has_caption_dispute)
        {
            super::withdraw_disputed_samples(tx, &meeting, &lib.list_people()?)?;
        }
        super::sync_weak_samples(tx, &meeting, &renamed)?;
        let followup_warnings = super::publish_and_index(tx, index, &mut meeting)?;
        Ok(GroupOutcome {
            meeting_id: meeting_id.clone(),
            kept_swapped: group.kept != kept,
            group,
            requested_kept: kept,
            changed: true,
            grouping_revision: meeting.grouping_revision(),
            followup_warnings,
        })
    })();
    tx.finish_transcript_merge(result)
}

/// Result of [`ungroup_speakers`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UngroupOutcome {
    pub meeting_id: MeetingId,
    /// The group removed.
    pub group: SpeakerGroup,
    /// Pairs newly remembered as separate: they are never grouped
    /// automatically again.
    pub not_same_added: Vec<[SpeakerId; 2]>,
    pub grouping_revision: String,
    /// The ungrouping is saved, but this work after it did not finish.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
    /// Whether ungrouping queued a background speaker recheck.
    /// Kept off the serialized CLI/MCP JSON wire shape.
    #[serde(skip)]
    pub learning_requested: bool,
}

/// Unmerge: removes group `group_id` (e.g. `G2`, case-insensitive) of a
/// `done` meeting. Its speakers are checked against their own current lines,
/// and every pair inside the group is remembered in `not_same`. Fenced by
/// `fence`; refused while a job works on the meeting. The enrichment is
/// marked stale.
pub fn ungroup_speakers(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    group_id: &str,
    fence: &SpeakerFence,
) -> Result<UngroupOutcome> {
    let mut meeting = writable_meeting(tx, meeting_id)?;
    check_speaker_fence(&meeting, fence)?;
    let wanted = group_id.trim();
    let Some(pos) = meeting
        .speaker_groups
        .iter()
        .position(|g| g.id.eq_ignore_ascii_case(wanted))
    else {
        return Err(Error::NotFound(format!(
            "speaker group {wanted} in meeting {meeting_id}"
        )));
    };
    let group = meeting.speaker_groups.remove(pos);
    let speakers: Vec<SpeakerId> = group.speakers().collect();
    let mut not_same_added = Vec::new();
    for (i, a) in speakers.iter().enumerate() {
        for b in &speakers[i + 1..] {
            not_same_added.extend(add_not_same(&mut meeting, *a, *b));
        }
    }
    tx.begin_transcript_merge(meeting_id)?;
    let result = (|| {
        let evidence = super::live_speaker::line_evidence_changed(tx, &mut meeting)?;
        meeting.set_generated_stale();
        let followup_warnings = super::publish_and_index(tx, index, &mut meeting)?;
        Ok(UngroupOutcome {
            meeting_id: meeting_id.clone(),
            group,
            not_same_added,
            grouping_revision: meeting.grouping_revision(),
            followup_warnings,
            learning_requested: evidence.learning_requested,
        })
    })();
    tx.finish_transcript_merge(result)
}

/// Result of [`mark_not_same`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NotSameOutcome {
    pub meeting_id: MeetingId,
    pub pair: [SpeakerId; 2],
    /// `false` when the pair was already remembered.
    pub added: bool,
    pub grouping_revision: String,
}

/// "Not the same person": remembers that `a` and `b` of a `done` meeting
/// are different speakers, so they are never grouped automatically nor
/// suggested as duplicates. Refused while they are merged (unmerge first).
/// Fenced by `fence`; refused while a job works on the meeting.
pub fn mark_not_same(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    a: SpeakerId,
    b: SpeakerId,
    fence: &SpeakerFence,
) -> Result<NotSameOutcome> {
    let mut meeting = writable_meeting(tx, meeting_id)?;
    check_speaker_fence(&meeting, fence)?;
    for id in [a, b] {
        if meeting.speaker(id).is_none() {
            return Err(Error::NotFound(format!(
                "speaker {id} in meeting {meeting_id}"
            )));
        }
    }
    if a == b {
        return Err(Error::InvalidInput("name two different speakers".into()));
    }
    if let Some(g) = group_of(&meeting, a).filter(|g| g.contains(b)) {
        return Err(Error::InvalidInput(format!(
            "{a} and {b} are merged as {}; unmerge them first",
            g.id
        )));
    }
    let pair = sorted(a, b);
    let added = add_not_same(&mut meeting, a, b).is_some();
    if added {
        save_and_index(tx, index, &mut meeting)?;
    }
    Ok(NotSameOutcome {
        meeting_id: meeting_id.clone(),
        pair,
        added,
        grouping_revision: meeting.grouping_revision(),
    })
}

/// What automatic grouping did to one meeting.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutoGroupOutcome {
    pub meeting_id: MeetingId,
    /// Groups created or grown.
    pub groups_added: usize,
    /// Speakers shown before and after (a group counts once).
    pub speakers_before: usize,
    pub speakers_after: usize,
    /// Why the meeting was left alone: not done, or a job is working on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// Per-entry outcome of [`auto_group_meetings_batch`].
pub enum AutoGroupBatchItem {
    Ok(AutoGroupOutcome, Option<TranscriptRevision>),
    /// Canonical `meeting.json` was durably persisted, but a follow-up step
    /// (rendered output, SQLite index update, or weak-sample sync) failed.
    /// The committed outcome and revision are preserved so callers still run
    /// post-commit follow-up and report the error without claiming the meeting
    /// was skipped.
    CommittedWithError {
        outcome: AutoGroupOutcome,
        revision: TranscriptRevision,
        error: Error,
    },
    /// Entry failed before any canonical meeting mutation persisted on disk.
    SkippedError {
        meeting_id: MeetingId,
        error: Error,
    },
}

/// Outcome of one [`auto_group_meetings_batch`] write turn.
pub struct AutoGroupBatchTurn {
    /// Processed prefix (`<= entries.len()`).
    pub items: Vec<AutoGroupBatchItem>,
    /// Stopping error when `!continue_on_error`.
    pub fatal: Option<Error>,
    /// Committed transcript revision for the entry that raised `fatal`, when
    /// canonical `meeting.json` persistence succeeded before a follow-up failed.
    pub fatal_committed: Option<TranscriptRevision>,
}

/// Maximum mutated meetings per [`auto_group_meetings_batch`] write turn so
/// heavy grouping batches yield the library lock promptly to waiting writers.
const AUTO_GROUP_MAX_WRITES_PER_TURN: usize = 4;
/// Soft wall-clock budget per [`auto_group_meetings_batch`] turn once at least
/// one entry has been processed.
const AUTO_GROUP_TURN_BUDGET: std::time::Duration = std::time::Duration::from_millis(800);

/// Applies automatic grouping ([`apply_auto_groups`]) to a bounded prefix of
/// `entries` inside one [`WriteTx`], reusing `tx`'s directory cache, a single
/// preliminary [`crate::queue::ActiveJobSnapshot`], one voiceprint cache and at
/// most one SQLite [`Index`] handle. Whenever a meeting actually changes,
/// re-checks meeting idleness live under the queue claim fence before mutating
/// files. Returns [`AutoGroupBatchTurn`] covering the processed prefix
/// (`<= entries.len()`) so callers can release the library lock and resume
/// remaining entries on the next turn once the write or wall-clock budget is
/// reached, and can still run post-commit follow-up for every persisted meeting
/// (including late failures after canonical `publish_meeting_edit`).
///
/// Meetings not `done` or busy are skipped, not errors. Existing groups and
/// `not_same` pairs are respected, so a second run adds nothing. The
/// enrichment is marked stale when grouping changed.
pub fn auto_group_meetings_batch(
    tx: &mut WriteTx<'_>,
    entries: &[(Option<std::path::PathBuf>, MeetingId)],
    model: &str,
    thresholds: Option<&Thresholds>,
    continue_on_error: bool,
) -> Result<AutoGroupBatchTurn> {
    auto_group_meetings_batch_with_budget(
        tx,
        entries,
        model,
        thresholds,
        continue_on_error,
        AUTO_GROUP_MAX_WRITES_PER_TURN,
        AUTO_GROUP_TURN_BUDGET,
    )
}

pub(crate) fn auto_group_meetings_batch_with_budget(
    tx: &mut WriteTx<'_>,
    entries: &[(Option<std::path::PathBuf>, MeetingId)],
    model: &str,
    thresholds: Option<&Thresholds>,
    continue_on_error: bool,
    max_writes: usize,
    turn_budget: std::time::Duration,
) -> Result<AutoGroupBatchTurn> {
    if entries.is_empty() {
        return Ok(AutoGroupBatchTurn {
            items: Vec::new(),
            fatal: None,
            fatal_committed: None,
        });
    }
    let started = std::time::Instant::now();
    let active_jobs = crate::queue::Queue::open(tx.root())?.active_jobs()?;
    let mut index: Option<Index> = None;
    let mut vp_cache: std::collections::HashMap<PersonId, Voiceprints> =
        std::collections::HashMap::new();
    let mut results = Vec::with_capacity(entries.len());
    let mut writes = 0usize;
    for (dir_hint, meeting_id) in entries {
        if writes >= max_writes || (!results.is_empty() && started.elapsed() >= turn_budget) {
            break;
        }
        let mut committed: Option<(AutoGroupOutcome, TranscriptRevision)> = None;
        match auto_group_meeting_inner(
            tx,
            &mut index,
            dir_hint.as_deref(),
            meeting_id,
            model,
            thresholds,
            &active_jobs,
            &mut vp_cache,
            &mut committed,
        ) {
            Ok((outcome, publication)) => {
                if publication.is_some() {
                    // Weak-sample sync may have updated voiceprints on disk.
                    vp_cache.clear();
                    writes += 1;
                }
                results.push(AutoGroupBatchItem::Ok(outcome, publication));
            }
            Err(error) if continue_on_error => {
                // A late error (after canonical `meeting.json` rename, SQLite
                // indexing, or partial weak-sample sync) may have mutated files
                // on disk; clear cached prints, charge write budget when
                // committed, and preserve the committed outcome + revision.
                vp_cache.clear();
                if let Some((outcome, revision)) = committed {
                    writes += 1;
                    results.push(AutoGroupBatchItem::CommittedWithError {
                        outcome,
                        revision,
                        error,
                    });
                } else {
                    results.push(AutoGroupBatchItem::SkippedError {
                        meeting_id: meeting_id.clone(),
                        error,
                    });
                }
            }
            Err(error) => {
                return Ok(AutoGroupBatchTurn {
                    items: results,
                    fatal: Some(error),
                    fatal_committed: committed.map(|(_, revision)| revision),
                });
            }
        }
        // Stop the batch turn if an un-rolled-back or uncleaned merge recovery
        // receipt remains on disk (or its absence cannot be verified) so a
        // later meeting cannot overwrite it; a fresh writer will recover first.
        match crate::Library::transcript_merge_pending(tx.root()) {
            Ok(false) => {}
            Ok(true) => break,
            Err(error) => {
                return Ok(AutoGroupBatchTurn {
                    items: results,
                    fatal: Some(error),
                    fatal_committed: None,
                });
            }
        }
    }
    Ok(AutoGroupBatchTurn {
        items: results,
        fatal: None,
        fatal_committed: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn auto_group_meeting_inner(
    tx: &mut WriteTx<'_>,
    index: &mut Option<Index>,
    dir_hint: Option<&Path>,
    meeting_id: &MeetingId,
    model: &str,
    thresholds: Option<&Thresholds>,
    active_jobs: &crate::queue::ActiveJobSnapshot,
    vp_cache: &mut std::collections::HashMap<PersonId, Voiceprints>,
    committed_out: &mut Option<(AutoGroupOutcome, TranscriptRevision)>,
) -> Result<(AutoGroupOutcome, Option<TranscriptRevision>)> {
    let lib = tx.library().clone();
    let mut out = AutoGroupOutcome {
        meeting_id: meeting_id.clone(),
        groups_added: 0,
        speakers_before: 0,
        speakers_after: 0,
        skipped: None,
    };
    let (dir, mut meeting) = tx.find_meeting_without_segments(meeting_id)?;
    if let Some(hint) = dir_hint
        && hint != dir
    {
        return Err(Error::InvalidInput(format!(
            "folder {} is not the authoritative folder for meeting {meeting_id}",
            hint.display()
        )));
    }
    out.speakers_before = count_shown(&meeting);
    out.speakers_after = out.speakers_before;
    // As `editable_meeting`; the jobs read before do not list these.
    let queued = !meeting.pending_confirmations.is_empty();
    let waiting = if queued {
        let mut saved = tx.load_meeting(meeting_id)?;
        super::queue_saved_requests(tx, &mut saved).err()
    } else {
        None
    };
    let editable_err = match meeting.processing.status {
        ProcessingStatus::Done if waiting.is_some() => waiting,
        ProcessingStatus::Done if queued => crate::queue::Queue::open(tx.root())?
            .check_meeting_idle_except(&meeting, &[crate::queue::VECTORS_KIND])
            .err(),
        ProcessingStatus::Done => active_jobs
            .check_meeting_idle_except(&meeting, &[crate::queue::VECTORS_KIND])
            .err(),
        ProcessingStatus::Failed => Some(Error::InvalidInput(format!(
            "{meeting_id} failed processing; reprocess it before changing its speakers"
        ))),
        _ => Some(Error::LibraryBusy(format!(
            "{meeting_id} (it is still being processed; try again when it is done)"
        ))),
    };
    if let Some(err) = editable_err {
        return match err {
            e @ (Error::LibraryBusy(_) | Error::InvalidInput(_)) => {
                out.skipped = Some(e.to_string());
                Ok((out, None))
            }
            e => Err(e),
        };
    }
    // `UserSpeakerEvidence` (when `utterance_people` is non-empty) and
    // legacy `caption_proven` ranges (when an `Auto` speaker is present) read
    // `meeting.segments` (never `words`).
    let needs_segments = !meeting.utterance_people.is_empty()
        || meeting
            .speakers
            .iter()
            .any(|s| s.assignment == Assignment::Auto && s.person_id.is_some());
    if needs_segments {
        meeting = lib.load_meeting_without_words_at(&dir)?;
    }
    let before = (
        meeting.speaker_groups.clone(),
        meeting.speakers.clone(),
        meeting.review_notes.clone(),
    );
    let proven = caption_proven_with(&meeting, |pid| {
        if let Some(cached) = vp_cache.get(pid) {
            return Ok(cached.clone());
        }
        let loaded = lib.load_voiceprints(pid)?;
        vp_cache.insert(pid.clone(), loaded.clone());
        Ok(loaded)
    })?;
    let change = apply_auto_groups(&mut meeting, model, thresholds, &proven)?;
    out.groups_added = change.groups_added;
    out.speakers_after = count_shown(&meeting);
    let (renamed, _) = resolve_kept_against_members(&lib, &mut meeting, model, thresholds)?;
    let changed = meeting.speaker_groups != before.0
        || meeting.speakers != before.1
        || meeting.review_notes != before.2
        || !renamed.is_empty();
    if !changed {
        return Ok((out, None));
    }
    // Fence against concurrent job claims between the preliminary check and
    // mutation by re-checking live idleness under the queue claim fence.
    // Record any canonical `TranscriptRevision` written by `publish_meeting_edit`
    // into `committed_out` so a late render, SQLite index, or `sync_weak_samples`
    // failure never loses search-vector / retention follow-up or bypasses the
    // batch budget.
    crate::cleanup::fenced(lib.root(), || {
        if let Err(err) = crate::queue::Queue::open(lib.root())?
            .check_meeting_idle_except(&meeting, &[crate::queue::VECTORS_KIND])
        {
            return match err {
                e @ Error::LibraryBusy(_) => {
                    out.groups_added = 0;
                    out.speakers_after = out.speakers_before;
                    out.skipped = Some(e.to_string());
                    Ok((out, None))
                }
                e => Err(e),
            };
        }
        // Reload the complete meeting (including per-word timings) before saving so
        // the persisted file keeps all word timestamps intact.
        let mut full = lib.load_meeting_at(&dir)?;
        let _ = apply_auto_groups(&mut full, model, thresholds, &proven)?;
        let (mut renamed, recheck) =
            resolve_kept_against_members(&lib, &mut full, model, thresholds)?;
        tx.begin_transcript_merge(&full.id)?;
        let result = (|| {
            let _ = super::live_speaker::line_evidence_changed(tx, &mut full)?;
            for ch in &mut renamed {
                if let Some(sp) = full.speaker(ch.speaker_id) {
                    ch.after = super::SpeakerState::of(sp);
                }
            }
            full.set_generated_stale();
            full.updated_at = crate::schema::now();
            // Capture the canonical transcript revision and sync weak samples
            // under this meeting's merge receipt before `publish_meeting_edit`:
            // pre-rename errors roll profiles back cleanly, while any late
            // render or SQLite index failure still leaves the committed meeting
            // and cleaned weak samples aligned and receives follow-up.
            let revision = TranscriptRevision::capture(&full)?;
            if recheck {
                crate::learning::request_for_publication(tx, model, &revision)?;
            }
            super::sync_weak_samples(tx, &full, &renamed)?;
            let mut follow_up_err = tx.publish_meeting_edit(&full)?;
            *committed_out = Some((out.clone(), revision.clone()));
            let index_res = match index {
                Some(idx) => idx.upsert_meeting(tx, &full),
                None => Index::open(tx.root())
                    .and_then(|opened| index.insert(opened).upsert_meeting(tx, &full)),
            };
            if let Err(err) = index_res {
                follow_up_err.get_or_insert(err);
            }
            if let Some(err) = follow_up_err {
                return Err(err);
            }
            Ok((out, Some(revision)))
        })();
        tx.finish_transcript_merge(result)
    })
}

fn has_rejected_kept(meeting: &Meeting) -> bool {
    meeting.speaker_groups.iter().any(|g| {
        let Some(s) = meeting.speaker(g.kept) else {
            return false;
        };
        if s.assignment == Assignment::Confirmed {
            return false;
        }
        let rejected = effective_rejections(meeting, g.kept);
        super::SpeakerState::of(s)
            .person_id
            .as_ref()
            .is_some_and(|p| rejected.contains(p))
    })
}

/// [`super::resolve_rejected_kept`] with the meeting's roster and the
/// stored samples of `model`.
fn resolve_kept_against_members(
    lib: &Library,
    meeting: &mut Meeting,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<(Vec<super::SpeakerChange>, bool)> {
    if !has_rejected_kept(meeting) {
        return Ok((Vec::new(), false));
    }
    let people = super::load_person_samples(lib, model)?;
    let roster = meeting.roster_person_ids(lib.invitees_for_suggestions());
    let pending = super::has_saved_captions(lib, &meeting.id)?;
    super::resolve_rejected_kept(meeting, model, &people, thresholds, Some(&roster), pending)
}
