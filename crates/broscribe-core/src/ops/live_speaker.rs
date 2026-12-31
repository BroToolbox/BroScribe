//! Final speaker names supported by the user's recording-time decisions.

use std::collections::{BTreeMap, BTreeSet};

use super::{UserSpeakerEvidence, caption_proven_with, check_voiceprint_owners, group_of, review};
use crate::config::LiveConfig;
use crate::index::Index;
use crate::live_identity::{self, LiveOutcome, LivePromotion, LiveSpeakerNaming, NEVER_FORGOTTEN};
use crate::queue::{self, CONFIRM_KIND, Queue, VECTORS_KIND};
use crate::schema::{
    self, Assignment, Meeting, ProcessingStatus, Speaker, Suggestion, VoiceprintKind,
};
use crate::{Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx};

/// Keep an explicit speaker edit across a split or renumbering even when
/// the normal one-to-one confirmation mapping has no single successor.
/// Only speech on a line carrying recording-time evidence passes this fence.
pub fn carry_live_speaker_overrides(old: &Meeting, new: &mut Meeting) {
    if !old
        .speakers
        .iter()
        .any(|speaker| speaker.live_speaker_override)
    {
        return;
    }
    let overrides: Vec<_> = old
        .segments
        .iter()
        .zip(super::effective_attribution(old))
        .filter(|(segment, attribution)| {
            attribution.live_decision.is_some()
                && segment
                    .speaker
                    .and_then(|id| old.speaker(id))
                    .is_some_and(|speaker| speaker.live_speaker_override)
        })
        .map(|(segment, _)| segment)
        .collect();
    let successors: BTreeSet<_> = new
        .segments
        .iter()
        .filter(|segment| {
            overrides.iter().any(|prior| {
                segment.track == prior.track
                    && segment.end.min(prior.end) - segment.start.max(prior.start)
                        > live_identity::ROUNDING_S
            })
        })
        .filter_map(|segment| segment.speaker)
        .collect();
    for speaker in &mut new.speakers {
        speaker.live_speaker_override |= successors.contains(&speaker.id);
    }
}

/// Reconcile live names with the final line attributions. The caller saves
/// the meeting and synchronizes the accompanying learning jobs and samples.
pub fn reconcile_live_speakers(
    lib: &Library,
    meeting: &mut Meeting,
    settings: &LiveConfig,
) -> Result<()> {
    reconcile_live_speakers_with(lib, meeting, settings, |id| lib.load_voiceprints(id))
}

/// A library preview must check live names against the same projected
/// samples it used to reconcile groups, including earlier evictions.
pub fn reconcile_live_speakers_with(
    lib: &Library,
    meeting: &mut Meeting,
    settings: &LiveConfig,
    load: impl FnMut(&PersonId) -> Result<schema::Voiceprints>,
) -> Result<()> {
    reconcile_selected_speakers(lib, meeting, settings, |_| true, load)
}

fn reconcile_selected_speakers(
    lib: &Library,
    meeting: &mut Meeting,
    settings: &LiveConfig,
    selected: impl Fn(SpeakerId) -> bool,
    load: impl FnMut(&PersonId) -> Result<schema::Voiceprints>,
) -> Result<()> {
    if meeting.processing.status != ProcessingStatus::Done
        || meeting.live_attributions.is_empty()
            && meeting
                .speakers
                .iter()
                .all(|s| s.live_promotion.is_none() && s.live_suggestion_lines.is_none())
    {
        return Ok(());
    }
    let evidence = UserSpeakerEvidence::of(meeting);
    let records: BTreeMap<_, _> = meeting
        .live_attributions
        .iter()
        .map(|record| (record.decision, record))
        .collect();
    let mut forgotten_by_track: std::collections::HashMap<&str, Vec<(f64, f64)>> =
        std::collections::HashMap::new();
    for record in records.values() {
        if record.outcome == LiveOutcome::Forgotten
            && let (Some(a), Some(b)) = (record.from_s, record.to_s)
        {
            forgotten_by_track
                .entry(record.range.track.as_str())
                .or_default()
                .push((a, b));
        }
    }
    let proven = caption_proven_with(meeting, load)?;
    let mut updates = Vec::new();
    let required_lines = settings.promotion_min_lines();
    for original in super::effective_speakers(meeting).filter(|sp| selected(sp.id)) {
        let id = original.id;
        let mut speaker = original.clone();
        let old = speaker.live_promotion.take();
        if old.is_some() || speaker.live_suggestion_lines.take().is_some() {
            clear_name(&mut speaker);
        }
        if speaker.assignment == Assignment::Confirmed || speaker.live_speaker_override {
            updates.push(speaker);
            continue;
        }
        let group: Vec<_> =
            group_of(meeting, id).map_or_else(|| vec![id], |group| group.speakers().collect());
        let (lines, most_on_one_speaker) = supporting_lines(&evidence, &records, &group);
        if let Some(first) = lines.first() {
            let person = &first.person_id;
            let conflict = evidence.conflict(meeting, id, Some(person));
            if conflict.is_some() {
                // When the disagreement is between the lines themselves,
                // neither of those names is a proposed speaker identity.
                speaker.identity_conflict = evidence.conflict(meeting, id, None).or(conflict);
                clear_name(&mut speaker);
            } else if let Some(profile) = live_person(lib, person)?
                && (meeting.paired_mic_track() != Some(speaker.track.as_str()) || profile.is_self)
                && group.iter().all(|raw| {
                    meeting.speaker(*raw).is_some_and(|member| {
                        !member.live_speaker_override
                            && (member.assignment != Assignment::Confirmed
                                || member.live_promotion.is_some()
                                || member.named_person() == Some(person))
                    }) && proven.get(raw).is_none_or(|named| named == person)
                })
            {
                let decisions = promotion_decisions(&records, &lines, person);
                let fence = live_identity::forget_fence(lib, person.as_str())?;
                let current = decisions.iter().all(|decision| {
                    records[decision]
                        .forget_fence
                        .as_deref()
                        .unwrap_or(NEVER_FORGOTTEN)
                        == fence
                });
                let withdrawn_claim = !forgotten_by_track.is_empty()
                    && meeting
                        .segments
                        .iter()
                        .filter(|segment| segment.speaker.is_some_and(|id| group.contains(&id)))
                        .any(|segment| {
                            forgotten_by_track
                                .get(segment.track.as_str())
                                .is_some_and(|ranges| {
                                    ranges.iter().any(|&(a, b)| {
                                        b.min(segment.end) - a.max(segment.start)
                                            > live_identity::ROUNDING_S
                                    })
                                })
                        });
                if current && !withdrawn_claim && most_on_one_speaker >= required_lines {
                    speaker.live_promotion = Some(LivePromotion {
                        person_id: person.clone(),
                        decision_ids: decisions.into_iter().collect(),
                        line_count: lines.len(),
                        required_lines,
                        at: old
                            .as_ref()
                            .filter(|old| old.person_id == *person)
                            .map_or_else(schema::now, |old| old.at),
                    });
                    speaker.assignment = Assignment::Confirmed;
                    speaker.caption_review = None;
                    speaker.auto_source = None;
                    speaker.person_id = Some(person.clone());
                    speaker.score = None;
                    speaker.suggestion = None;
                    speaker.identity_conflict = None;
                } else if current && !withdrawn_claim {
                    clear_name(&mut speaker);
                    speaker.assignment = Assignment::Suggested;
                    speaker.suggestion = Some(Suggestion {
                        person_id: person.clone(),
                        score: 0.0,
                    });
                    speaker.live_suggestion_lines = Some(lines.len());
                }
            }
        }
        updates.push(speaker);
    }
    for speaker in updates {
        let id = speaker.id;
        let newly_promoted = speaker.live_promotion.is_some()
            && meeting
                .speaker(id)
                .is_some_and(|s| s.live_promotion.is_none());
        *meeting.speaker_mut(id).expect("existing speaker") = speaker;
        if newly_promoted {
            review::clear_dismissal(meeting, id);
        }
    }
    Ok(())
}

fn live_person(lib: &Library, person: &PersonId) -> Result<Option<schema::Person>> {
    match lib.load_person(person) {
        Ok(person) => Ok(Some(person)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A group shares its live evidence, but at least one original speaker
/// must independently meet the promotion threshold.
fn supporting_lines<'a>(
    evidence: &'a UserSpeakerEvidence,
    records: &BTreeMap<u64, &live_identity::LiveAttribution>,
    group: &[SpeakerId],
) -> (Vec<&'a super::identity_conflict::NamedLine>, usize) {
    let mut lines = Vec::new();
    let mut most = 0;
    for raw in group {
        let start = lines.len();
        lines.extend(evidence.raw_lines(*raw).iter().filter(|line| {
            line.live_decision.is_some() && supporting_decisions(records, line).next().is_some()
        }));
        most = most.max(lines.len() - start);
    }
    (lines, most)
}

// A line can keep its original decision ID when another decision for
// the same person also supports it. An override disqualifies only that ID.
fn supporting_decisions<'a>(
    records: &'a BTreeMap<u64, &live_identity::LiveAttribution>,
    line: &'a super::identity_conflict::NamedLine,
) -> impl Iterator<Item = u64> + 'a {
    let primary = line.live_decision.and_then(|id| records.get(&id));
    records
        .values()
        .filter(move |r| {
            !r.user_override
                && r.outcome == LiveOutcome::Applied
                && r.person_id.as_ref() == Some(&line.person_id)
                && primary.is_some_and(|first| {
                    first.range.track == r.range.track
                        && (first.decision == r.decision
                            || r.supported.contains(&[line.start, line.end]))
                })
        })
        .map(|r| r.decision)
}

fn promotion_decisions(
    records: &BTreeMap<u64, &live_identity::LiveAttribution>,
    lines: &[&super::identity_conflict::NamedLine],
    person: &PersonId,
) -> BTreeSet<u64> {
    lines
        .iter()
        .filter(|line| &line.person_id == person)
        .flat_map(|line| supporting_decisions(records, line))
        .collect()
}

pub(super) fn clear_name(speaker: &mut Speaker) {
    speaker.assignment = Assignment::None;
    speaker.caption_review = None;
    speaker.auto_source = None;
    speaker.person_id = None;
    speaker.score = None;
    speaker.suggestion = None;
    speaker.live_suggestion_lines = None;
}

fn same_promotion(a: &LivePromotion, b: &LivePromotion) -> bool {
    a.at == b.at && a.person_id == b.person_id
}

/// A recording-time name can still be a suggestion below the threshold.
pub(super) fn live_name(speaker: &Speaker) -> Option<&PersonId> {
    if let Some(promotion) = &speaker.live_promotion {
        return Some(&promotion.person_id);
    }
    if speaker.assignment == Assignment::Suggested && speaker.live_suggestion_lines.is_some() {
        return speaker.suggestion.as_ref().map(|s| &s.person_id);
    }
    None
}

/// A confirmed recording-time name accepts a profile created from captions.
fn accept_live_profile(tx: &mut WriteTx<'_>, person: &PersonId) -> Result<()> {
    let mut profile = tx.library().load_person(person)?;
    if profile.needs_review {
        profile.needs_review = false;
        tx.save_person(&profile)?;
        Index::open(tx.root())?.upsert_person(tx, &profile)?;
    }
    Ok(())
}

/// Queue the ordinary clean-sample job, fenced to this particular promotion.
/// Remove only samples taught by a retracted live naming. Both operations
/// are safe to retry before the caller writes the meeting.
pub fn sync_live_promotions(
    tx: &mut WriteTx<'_>,
    before: Option<&Meeting>,
    meeting: &Meeting,
    model: &str,
) -> Result<()> {
    if let Some(before) = before {
        retract_live_samples(tx, before, meeting)?;
    }
    let mut publication = None;
    for new in live_identity::speaker_namings(meeting) {
        let person = &new.promotion.person_id;
        let speaker = new.speaker_id;
        if let Some(old) = before
            && old.speaker_namespace == meeting.speaker_namespace
            && old
                .speaker(speaker)
                .and_then(|sp| sp.live_promotion.as_ref())
                .is_some_and(|p| same_promotion(p, &new.promotion))
        {
            // Realignment can change the turns without changing the live name.
            // Replace only work still authorized on the previous turns.
            if old.speaker_forget_revisions.get(&speaker)
                == meeting.speaker_forget_revisions.get(&speaker)
                && queue::MergeVoiceFence::recording_revision(old)?
                    == queue::MergeVoiceFence::recording_revision(meeting)?
                && queue::naming_revision(old, speaker)?
                    != queue::naming_revision(meeting, speaker)?
                && queue::pending_reconfirmation(
                    tx.library(),
                    old,
                    speaker,
                    person,
                    &live_identity::forget_fence(tx.library(), person.as_str())?,
                    model,
                )?
            {
                let revision = crate::publication::TranscriptRevision::capture(meeting)?;
                let request = super::transcript_edits::reconfirm_request(
                    tx, meeting, speaker, person, model, &revision,
                )?;
                Queue::open(tx.root())?.enqueue_confirmation(
                    tx,
                    &request.key,
                    request.input,
                    &revision,
                )?;
            }
            continue;
        }
        accept_live_profile(tx, person)?;
        let stamp = new.promotion.at.to_rfc3339();
        let queue = Queue::open(tx.root())?;
        if publication.is_none() {
            publication = Some(crate::publication::TranscriptRevision::capture(meeting)?);
        }
        queue.enqueue_confirmation(tx, &format!("{}/{speaker}/{person}/{model}/live/{}/{stamp}", meeting.id, meeting.speaker_namespace), serde_json::json!({
            "meeting_id": meeting.id, "speaker_id": speaker, "person_id": person, "model": model,
            "live_promotion_at": new.promotion.at, "live_speaker_namespace": meeting.speaker_namespace,
            "naming_revision": crate::queue::naming_revision(meeting, speaker)?,
        }), publication.as_ref().expect("promotion publication captured"))?;
    }
    if let Some(publication) = publication {
        crate::learning::request_for_publication(tx, model, &publication)?;
    }
    Ok(())
}

pub(super) fn retracted_promotions(before: &Meeting, meeting: &Meeting) -> Vec<LiveSpeakerNaming> {
    let current = live_identity::speaker_namings(meeting);
    let mut retracted = live_identity::speaker_namings(before);
    retracted.retain(|old| {
        !current
            .iter()
            .any(|new| same_promotion(&new.promotion, &old.promotion))
    });
    retracted
}

/// Removes samples whose supporting speaker name was withdrawn. `before`
/// identifies the analysis namespace those samples are filed under.
pub fn retract_live_samples(
    tx: &mut WriteTx<'_>,
    before: &Meeting,
    meeting: &Meeting,
) -> Result<()> {
    let retracted = retracted_promotions(before, meeting);
    check_voiceprint_owners(
        tx.library(),
        retracted.iter().map(|old| &old.promotion.person_id),
    )?;
    for old in &retracted {
        let _ = remove_samples(tx, before, meeting, old)?;
    }
    Ok(())
}

fn remove_samples(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    published: &Meeting,
    naming: &LiveSpeakerNaming,
) -> Result<usize> {
    let person = &naming.promotion.person_id;
    let mut prints = tx.library().load_own_voiceprints(person)?;
    let before_count = prints.embeddings.len();
    let models = withdraw_promotion_samples(&mut prints, meeting, naming.speaker_id);
    if !models.is_empty() {
        let revision = crate::publication::TranscriptRevision::capture(published)?;
        for model in models {
            crate::learning::request_for_publication(tx, &model, &revision)?;
        }
        tx.save_voiceprints(&prints)?;
    }
    Ok(before_count.saturating_sub(prints.embeddings.len()))
}

/// Remove only the recording-time evidence for this speaker. Naming can
/// then save its replacement samples in the same profile write.
pub(super) fn withdraw_promotion_samples(
    prints: &mut schema::Voiceprints,
    meeting: &Meeting,
    speaker: SpeakerId,
) -> BTreeSet<String> {
    let mut models = BTreeSet::new();
    prints.embeddings.retain(|print| {
        let remove = print.source.kind == VoiceprintKind::LiveConfirmation
            && print.source.meeting_id.as_ref() == Some(&meeting.id)
            && print.source.speaker_namespace == meeting.speaker_namespace
            && print.source.speaker_id == Some(speaker);
        if remove {
            models.insert(print.model.clone());
        }
        !remove
    });
    models
}

/// Queued background work requested while undoing a live speaker promotion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UndoLivePromotionOutcome {
    pub learning_requested: bool,
    pub vectors_requested: bool,
}

/// Undo from speaker history. The independently named lines remain.
pub fn undo_live_promotion(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &MeetingId,
    naming: &LiveSpeakerNaming,
) -> Result<UndoLivePromotionOutcome> {
    let mut meeting = tx.library().load_meeting(id)?;
    Queue::open(tx.root())?.check_meeting_idle_except(&meeting, &[CONFIRM_KIND, VECTORS_KIND])?;
    let speaker = meeting
        .speaker_mut(naming.speaker_id)
        .filter(|speaker| speaker.live_promotion.as_ref() == Some(&naming.promotion))
        .ok_or_else(|| Error::Service {
            code: "identity_edit_changed",
            message: "The speaker name changed after it was shown.".into(),
        })?;
    speaker.live_promotion = None;
    speaker.live_speaker_override = true;
    clear_name(speaker);
    mark_group_override(&mut meeting, naming.speaker_id);
    tx.begin_transcript_merge(id)?;
    let result = (|| {
        let removed = remove_samples(tx, &meeting, &meeting, naming)?;
        super::mark_generated_stale(&mut meeting);
        let _ = super::publish_and_index(tx, index, &mut meeting)?;
        let vectors_requested = match crate::queue::request_vectors(tx, id, None) {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "live promotion undo saved; search refresh could not be queued"
                );
                false
            }
        };
        Ok(UndoLivePromotionOutcome {
            learning_requested: removed > 0,
            vectors_requested,
        })
    })();
    tx.finish_transcript_merge(result)
}

pub(super) fn mark_group_override(meeting: &mut Meeting, id: crate::SpeakerId) {
    if let Some(group) = group_of(meeting, id) {
        let members = group.members.clone();
        for member in members {
            if let Some(speaker) = meeting.speaker_mut(member) {
                speaker.live_speaker_override = true;
            }
        }
    }
}

pub(super) fn forget_live_promotion(meeting: &mut Meeting, id: &PersonId) {
    for speaker in &mut meeting.speakers {
        if speaker
            .live_promotion
            .as_ref()
            .is_some_and(|promotion| promotion.person_id == *id)
        {
            speaker.live_promotion = None;
            speaker.centroid = None;
            clear_name(speaker);
        }
        if speaker
            .suggestion
            .as_ref()
            .is_some_and(|suggestion| suggestion.person_id == *id)
        {
            speaker.live_suggestion_lines = None;
        }
    }
}

#[derive(Default)]
pub(super) struct LineEvidenceChange {
    pub(super) voiceprints_withdrawn: usize,
    pub(super) learning_requested: bool,
}

/// A recording-time decision can cover lines on several shown speakers.
/// Rechecking it may remove a line, or leave the label in place while the
/// override stops it counting towards a speaker name.
pub(super) fn include_changed_live_speakers(
    before: &Meeting,
    after: &Meeting,
    affected: &mut BTreeSet<SpeakerId>,
) {
    // Rechecking updates the same records in place, in decision order.
    let changed: BTreeSet<_> = before
        .live_attributions
        .iter()
        .zip(&after.live_attributions)
        .filter_map(|(old, new)| (old != new).then_some(old.decision))
        .collect();
    if changed.is_empty() {
        return;
    }
    let prior = UserSpeakerEvidence::of(before);
    let current = UserSpeakerEvidence::of(after);
    for speaker in super::effective_speakers(before) {
        let lines = prior.lines(speaker.id);
        let line_changed = lines
            .iter()
            .filter_map(|line| line.live_decision)
            .any(|id| changed.contains(&id));
        // Multiple decisions can jointly support one line.
        let promotion_changed = speaker
            .live_promotion
            .as_ref()
            .is_some_and(|p| p.decision_ids.iter().any(|id| changed.contains(id)));
        if lines != current.lines(speaker.id) || line_changed || promotion_changed {
            affected.insert(speaker.id);
        }
    }
}

/// Plan the profile writes before the merge checks ownership and captures Undo.
pub(super) struct MergedLineEvidence {
    pub(super) promoted: BTreeSet<(SpeakerId, PersonId)>,
    retracted: Vec<LiveSpeakerNaming>,
    changes: Vec<super::SpeakerChange>,
}

impl MergedLineEvidence {
    pub(super) fn publish(
        self,
        tx: &mut WriteTx<'_>,
        meeting: &Meeting,
    ) -> Result<LineEvidenceChange> {
        for (_, person) in &self.promoted {
            accept_live_profile(tx, person)?;
        }
        publish_line_evidence(tx, meeting, self.retracted, self.changes)
    }
}

/// Moving live lines can cross the promotion threshold in either direction.
/// Apply the same rules as background identification before binding the edit's
/// confirmation jobs. Unrelated speakers keep their current assignments.
pub(super) fn merged_line_evidence(
    lib: &Library,
    meeting: &mut Meeting,
    affected: &BTreeSet<SpeakerId>,
    settings: &LiveConfig,
) -> Result<MergedLineEvidence> {
    let changes = super::guard_automatic_names(meeting);
    let previous = live_identity::speaker_namings(meeting);
    reconcile_selected_speakers(
        lib,
        meeting,
        settings,
        |id| affected.contains(&id),
        |id| lib.load_voiceprints(id),
    )?;
    let mut promoted = BTreeSet::new();
    for new in live_identity::speaker_namings(meeting) {
        if !previous.iter().any(|old| {
            old.speaker_id == new.speaker_id && same_promotion(&old.promotion, &new.promotion)
        }) {
            promoted.insert((new.speaker_id, new.promotion.person_id));
        }
    }
    let retracted = previous
        .into_iter()
        .filter(|old| {
            meeting
                .speaker(old.speaker_id)
                .and_then(|sp| sp.live_promotion.as_ref())
                .is_none_or(|current| !same_promotion(&old.promotion, current))
        })
        .collect();
    Ok(MergedLineEvidence {
        promoted,
        retracted,
        changes,
    })
}

/// Recheck shown speakers after a transcript edit or a change to grouping.
/// This can retract names and samples immediately.
pub(super) fn line_evidence_changed(
    tx: &mut WriteTx<'_>,
    meeting: &mut Meeting,
) -> Result<LineEvidenceChange> {
    let evidence = UserSpeakerEvidence::of(meeting);
    let records = meeting
        .live_attributions
        .iter()
        .map(|record| (record.decision, record))
        .collect();
    let mut retracted = Vec::new();
    for i in 0..meeting.speakers.len() {
        let current = &meeting.speakers[i];
        let Some(person) = live_name(current) else {
            continue;
        };
        let id = current.id;
        if super::is_grouped_member(meeting, id) {
            continue;
        }
        let conflict = evidence
            .conflict(meeting, id, None)
            .or_else(|| evidence.conflict(meeting, id, Some(person)));
        let group: Vec<_> =
            group_of(meeting, id).map_or_else(|| vec![id], |group| group.speakers().collect());
        let (lines, most_on_one_speaker) = supporting_lines(&evidence, &records, &group);
        let speaker = &mut meeting.speakers[i];
        let Some(mut promotion) = speaker.live_promotion.take() else {
            if lines.is_empty() || conflict.is_some() {
                clear_name(speaker);
            } else {
                speaker.live_suggestion_lines = Some(lines.len());
            }
            continue;
        };
        if conflict.is_some() || most_on_one_speaker < promotion.required_lines {
            speaker.identity_conflict = conflict;
            clear_name(speaker);
            retracted.push(LiveSpeakerNaming {
                speaker_id: id,
                promotion,
            });
        } else {
            // Snapshot the remaining evidence before the edit captures its
            // Undo receipt and binds learning to this speaker.
            promotion.line_count = lines.len();
            promotion.decision_ids = promotion_decisions(&records, &lines, &promotion.person_id)
                .into_iter()
                .collect();
            speaker.live_promotion = Some(promotion);
        }
    }
    let changes = super::guard_automatic_names(meeting);
    publish_line_evidence(tx, meeting, retracted, changes)
}

fn publish_line_evidence(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    retracted: Vec<LiveSpeakerNaming>,
    changes: Vec<super::SpeakerChange>,
) -> Result<LineEvidenceChange> {
    let mut out = LineEvidenceChange::default();
    check_voiceprint_owners(
        tx.library(),
        retracted
            .iter()
            .map(|naming| &naming.promotion.person_id)
            .chain(
                changes
                    .iter()
                    .flat_map(|change| [change.before.auto_person(), change.after.auto_person()])
                    .flatten(),
            ),
    )?;
    for naming in retracted {
        let removed = remove_samples(tx, meeting, meeting, &naming)?;
        out.voiceprints_withdrawn += removed;
        out.learning_requested |= removed > 0;
    }
    for change in &changes {
        if let Some(model) = meeting
            .speaker(change.speaker_id)
            .and_then(|s| s.centroid.as_ref())
            .map(|c| &c.model)
        {
            crate::learning::request_for_publication(
                tx,
                model,
                &crate::publication::TranscriptRevision::capture(meeting)?,
            )?;
            out.learning_requested = true;
        }
    }
    if !changes.is_empty() {
        super::sync_weak_samples(tx, meeting, &changes)?;
    }
    Ok(out)
}
