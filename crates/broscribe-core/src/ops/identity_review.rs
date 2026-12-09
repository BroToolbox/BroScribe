//! Cross-meeting identity decisions. Suggestions are derived locally; only
//! explicit decisions are saved in the library.
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::{
    NameOutcome, ReviewEntry, ReviewFiles, SpeakerFence, effective_rejections, effective_talk_s,
    group_of, is_grouped_member, name_speaker, resolve_or_new_person, review_dismissed,
};
use crate::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx,
    config::Thresholds,
    identity,
    index::Index,
    publication::TranscriptRevision,
    queue::Queue,
    schema::{Assignment, Centroid, Meeting, ProcessingStatus},
};

/// When the active model has no fitted automatic naming threshold, offer
/// only high-scoring matches for human review. Never used for auto-naming.
const UNCALIBRATED_REVIEW_MIN: f32 = 0.90;

pub(super) fn review_min(thresholds: Option<&Thresholds>) -> f32 {
    thresholds
        .and_then(|t| t.auto_name)
        .unwrap_or(UNCALIBRATED_REVIEW_MIN)
        .max(UNCALIBRATED_REVIEW_MIN)
}

pub(super) fn review_revision(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value).map_err(|e| Error::Internal(e.to_string()))?;
    Ok(crate::schema::sha256_hex(&bytes))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityOccurrence {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    pub meeting_title: Option<String>,
    /// Fences the raw voice, decisions, and grouping seen at review time.
    pub revision: String,
    pub rejected: Vec<PersonId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_on_lines: Vec<PersonId>,
}

impl IdentityOccurrence {
    pub fn key(&self) -> (&MeetingId, SpeakerId) {
        (&self.meeting_id, self.speaker_id)
    }

    pub fn allows(&self, person: Option<&PersonId>) -> bool {
        person.is_none_or(|id| !self.rejected.contains(id))
            && self
                .named_on_lines
                .iter()
                .all(|named| Some(named) == person)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IdentityGroup {
    pub occurrences: Vec<IdentityOccurrence>,
    pub meeting_count: usize,
    pub talk_s: f64,
}

struct Candidate {
    occurrence: IdentityOccurrence,
    vector: Option<Vec<f32>>,
    separated: Vec<SpeakerId>,
    talk_s: f64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct GroupEvidence {
    occurrence: IdentityOccurrence,
    centroid: Option<Centroid>,
    separated: Vec<SpeakerId>,
}

impl GroupEvidence {
    pub(crate) fn for_index(meeting: &Meeting, id: SpeakerId) -> Result<Option<Self>> {
        if meeting.speaker(id).is_none_or(|s| s.centroid.is_none()) {
            return Ok(None);
        }
        Ok(group_evidence(meeting, id)?.filter(|e| e.centroid.is_some()))
    }

    fn candidate(self, model: &str, talk_s: f64) -> Result<Candidate> {
        let vector = match self.centroid.filter(|c| c.model == model) {
            Some(c) => identity::usable_vector(&c.vector_b64, c.dim)?
                .filter(|v| v.iter().any(|x| *x != 0.0)),
            None => None,
        };
        Ok(Candidate {
            occurrence: self.occurrence,
            vector,
            separated: self.separated,
            talk_s,
        })
    }
}

fn group_evidence(meeting: &Meeting, speaker_id: SpeakerId) -> Result<Option<GroupEvidence>> {
    let Some(speaker) = meeting.speaker(speaker_id) else {
        return Ok(None);
    };
    if review_dismissed(meeting, speaker_id) || is_grouped_member(meeting, speaker_id) {
        return Ok(None);
    }
    let group = group_of(meeting, speaker_id);
    let evidence = super::UserSpeakerEvidence::of(meeting);
    let lines = evidence.lines(speaker_id);
    let members: Vec<_> = group
        .into_iter()
        .flat_map(|g| g.members.iter())
        .filter_map(|id| meeting.speaker(*id))
        .collect();
    // A settled speaker can still be shown individually by the old queue
    // (for example a confirmed placeholder), but never changed in a batch.
    let centroid = if meeting.processing.status == ProcessingStatus::Done
        && speaker.assignment != Assignment::Confirmed
        && evidence.conflict(meeting, speaker_id, None).is_none()
        && members
            .iter()
            .all(|member| member.assignment != Assignment::Confirmed)
    {
        speaker.centroid.clone()
    } else {
        None
    };
    let separated = meeting
        .not_same
        .iter()
        .filter_map(|[a, b]| {
            let a = super::effective_speaker(meeting, *a);
            let b = super::effective_speaker(meeting, *b);
            if a == speaker_id {
                Some(b)
            } else {
                (b == speaker_id).then_some(a)
            }
        })
        .collect();
    Ok(Some(GroupEvidence {
        occurrence: IdentityOccurrence {
            meeting_id: meeting.id.clone(),
            speaker_id,
            meeting_title: meeting.title.clone(),
            revision: review_revision(&(
                SpeakerFence::of(meeting),
                speaker,
                members,
                meeting.processing.status,
                lines,
            ))?,
            rejected: effective_rejections(meeting, speaker_id),
            named_on_lines: lines
                .iter()
                .map(|line| line.person_id.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        },
        centroid,
        separated,
    }))
}

fn candidate(meeting: &Meeting, speaker_id: SpeakerId, model: &str) -> Result<Option<Candidate>> {
    group_evidence(meeting, speaker_id)?
        .map(|e| e.candidate(model, effective_talk_s(meeting, speaker_id)))
        .transpose()
}

fn similar(a: &Candidate, b: &Candidate, min: f32) -> bool {
    if a.occurrence.meeting_id == b.occurrence.meeting_id
        && (a.separated.contains(&b.occurrence.speaker_id)
            || b.separated.contains(&a.occurrence.speaker_id))
    {
        return false;
    }
    matches!((&a.vector, &b.vector), (Some(a), Some(b))
        if a.len() == b.len() && identity::cosine(a, b) >= min)
}

/// Complete-link groups (every member matches every other member) prevent
/// a chain of near matches from joining two dissimilar voices. Existing
/// queue order determines the representative and breaks exact ties.
pub fn identity_groups(
    lib: &Library,
    entries: &[ReviewEntry],
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<Vec<IdentityGroup>> {
    identity_groups_using(lib, entries, model, thresholds, &mut ReviewFiles::new(lib))
}

pub(super) fn identity_groups_using(
    lib: &Library,
    entries: &[ReviewEntry],
    model: &str,
    thresholds: Option<&Thresholds>,
    files: &mut ReviewFiles<'_>,
) -> Result<Vec<IdentityGroup>> {
    let mut candidates = Vec::new();
    for item in entries
        .iter()
        .filter(|e| !e.without_transcript)
        .map(|e| &e.item)
    {
        let Ok((_, meeting)) = files.find(&item.meeting_id) else {
            continue;
        };
        let Some(candidate) = candidate(meeting, item.speaker_id, model)? else {
            continue;
        };
        if settled_auto_name(lib, meeting, item.speaker_id) {
            continue;
        }
        candidates.push(candidate);
    }
    group_candidates(candidates, thresholds)
}

/// A pending index write can leave a newly trusted automatic name in the
/// candidate list. Keep the occurrence visible, but exclude it from groups.
pub(super) fn settled_auto_name(lib: &Library, meeting: &Meeting, id: SpeakerId) -> bool {
    meeting.speaker(id).is_some_and(|speaker| {
        speaker.assignment == Assignment::Auto
            && speaker.person_id.as_ref().is_some_and(|person| {
                lib.load_person(person)
                    .is_ok_and(|person| !person.needs_review)
            })
    })
}

pub(super) fn indexed_groups(
    evidence: Vec<(GroupEvidence, f64)>,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<Vec<IdentityGroup>> {
    let candidates = evidence
        .into_iter()
        .map(|(evidence, talk_s)| evidence.candidate(model, talk_s))
        .collect::<Result<Vec<_>>>()?;
    group_candidates(candidates, thresholds)
}

struct ClusterLayout {
    key: String,
    groups: Vec<Vec<usize>>,
}

// Reuse the complete-link partition across Review, the badge and meeting
// rows. Cache only positions, so fresh display text and decision fences are
// preserved. The key is the exact ordered comparison input, independent of
// unrelated index writes. A short cache bounds memory across libraries.
static CLUSTER_LAYOUTS: Mutex<VecDeque<ClusterLayout>> = Mutex::new(VecDeque::new());

#[cfg(test)]
thread_local! {
    pub(crate) static CLUSTER_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn cluster_layout(candidates: &[(usize, &Candidate)], min: f32) -> Result<Vec<Vec<usize>>> {
    if candidates.len() < 2 {
        return Ok((0..candidates.len()).map(|i| vec![i]).collect());
    }
    let inputs: Vec<_> = candidates
        .iter()
        .map(|(_, c)| (c.occurrence.key(), &c.vector, &c.separated))
        .collect();
    let key = review_revision(&(min, inputs))?;
    let mut cache = CLUSTER_LAYOUTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = cache.iter().find(|cached| cached.key == key) {
        return Ok(cached.groups.clone());
    }
    #[cfg(test)]
    CLUSTER_RUNS.set(CLUSTER_RUNS.get() + 1);
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (pos, &(_, candidate)) in candidates.iter().enumerate() {
        if let Some(group) = groups.iter_mut().find(|group| {
            group
                .iter()
                .all(|&i| similar(candidates[i].1, candidate, min))
        }) {
            group.push(pos);
        } else {
            groups.push(vec![pos]);
        }
    }
    if cache.len() == 4 {
        cache.pop_front();
    }
    cache.push_back(ClusterLayout {
        key,
        groups: groups.clone(),
    });
    Ok(groups)
}

fn group_candidates(
    candidates: Vec<Candidate>,
    thresholds: Option<&Thresholds>,
) -> Result<Vec<IdentityGroup>> {
    let mut singletons = Vec::new();
    let mut eligible = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if candidate.talk_s > 0.0 && candidate.vector.is_some() {
            eligible.push((index, candidate));
        } else {
            singletons.push(vec![index]);
        }
    }
    let mut layout: Vec<_> = cluster_layout(&eligible, review_min(thresholds))?
        .into_iter()
        .map(|group| group.into_iter().map(|i| eligible[i].0).collect::<Vec<_>>())
        .chain(singletons)
        .collect();
    // Preserve the original tie-break from the ordered candidate list.
    layout.sort_unstable_by_key(|group| group[0]);
    let mut candidates: Vec<_> = candidates.into_iter().map(Some).collect();
    let mut groups: Vec<_> = layout
        .into_iter()
        .map(|indices| {
            let members: Vec<_> = indices
                .into_iter()
                .map(|i| candidates[i].take().expect("one cluster per occurrence"))
                .collect();
            IdentityGroup {
                meeting_count: members
                    .iter()
                    .map(|m| &m.occurrence.meeting_id)
                    .collect::<HashSet<_>>()
                    .len(),
                talk_s: members.iter().map(|m| m.talk_s).sum(),
                occurrences: members.into_iter().map(|m| m.occurrence).collect(),
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.meeting_count
            .cmp(&a.meeting_count)
            .then_with(|| b.talk_s.total_cmp(&a.talk_s))
    });
    Ok(groups)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IdentifyBatch {
    pub person: String,
    pub occurrences: Vec<IdentityOccurrence>,
}

#[derive(Clone, Debug, Serialize)]
pub struct IdentifyOutcome {
    pub person_id: PersonId,
    pub person_name: String,
    pub meeting_count: usize,
    pub named: Vec<NameOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_conflicts: Vec<IdentityOccurrence>,
}

/// Verify the whole selection under the writer lock before applying any
/// names. This also rejects requests assembled from unrelated queue groups.
pub fn identify_batch(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    batch: &IdentifyBatch,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<IdentifyOutcome> {
    if batch.occurrences.is_empty() {
        return Err(Error::InvalidInput(
            "Select at least one occurrence.".into(),
        ));
    }
    let lib = tx.library().clone();
    let (person, created) = resolve_or_new_person(&lib, &batch.person)?;
    let mut files = ReviewFiles::new(&lib);
    let entries = super::read_review_entries(&lib, 0.0, &mut files)?;
    let groups = identity_groups_using(&lib, &entries, model, thresholds, &mut files)?;
    let selection: HashSet<_> = batch
        .occurrences
        .iter()
        .map(IdentityOccurrence::key)
        .collect();
    if selection.len() != batch.occurrences.len()
        || !groups.iter().any(|group| {
            group.occurrences.len() >= 2
                && batch.occurrences.iter().all(|shown| {
                    group.occurrences.iter().any(|current| {
                        current.key() == shown.key()
                            && current.revision == shown.revision
                            && !current.rejected.contains(&person.id)
                    })
                })
        })
    {
        return Err(Error::InvalidInput(
            "The matching speakers changed or rejected this person. Review the selection again."
                .into(),
        ));
    }
    let mut eligible = Vec::new();
    let mut skipped = Vec::new();
    for occurrence in &batch.occurrences {
        let meeting = lib.load_meeting(&occurrence.meeting_id)?;
        if let Some(conflict) = super::UserSpeakerEvidence::of(&meeting).conflict(
            &meeting,
            occurrence.speaker_id,
            Some(&person.id),
        ) {
            skipped.push((occurrence, conflict));
        } else {
            eligible.push(occurrence);
        }
    }
    if eligible.is_empty() {
        return Err(Error::InvalidInput(
            "Your earlier speaker decisions conflict with this name.".into(),
        ));
    }
    let meetings: BTreeSet<_> = eligible.iter().map(|o| &o.meeting_id).collect();
    // Create the profile once, so a batch never resolves the typed name
    // differently between meetings. The regular write clears needs_review.
    if created {
        tx.save_person(&person)?;
        index.upsert_person(tx, &person)?;
    }
    let queue = Queue::open(tx.root())?;
    let mut named = Vec::with_capacity(eligible.len());
    for occurrence in eligible {
        let meeting = &occurrence.meeting_id;
        let outcome = name_speaker(
            tx,
            index,
            meeting,
            occurrence.speaker_id,
            person.id.as_str(),
            Vec::new(),
            model,
        )?;
        let speaker = outcome.speaker_id;
        let person = &outcome.person_id;
        let revision = TranscriptRevision::capture(&tx.load_meeting(meeting)?)?;
        queue.enqueue_confirmation(
            tx,
            &format!("{meeting}/{speaker}/{person}/{model}"),
            serde_json::json!({
                "meeting_id": meeting,
                "speaker_id": speaker,
                "person_id": person,
                "model": model,
            }),
            &revision,
        )?;
        if !outcome.separated.is_empty() {
            crate::queue::request_vectors(tx, meeting, None)?;
        }
        named.push(outcome);
    }
    for (occurrence, conflict) in &skipped {
        let mut meeting = lib.load_meeting(&occurrence.meeting_id)?;
        if let Some(speaker) = meeting.speaker_mut(occurrence.speaker_id) {
            speaker.identity_conflict = Some(conflict.clone());
            super::refresh_identity_conflict_notes(&lib, &mut meeting)?;
            super::save_and_index(tx, index, &mut meeting)?;
        }
    }
    let person_name = super::review_person_name(&person);
    Ok(IdentifyOutcome {
        person_id: person.id,
        person_name,
        meeting_count: meetings.len(),
        named,
        skipped_conflicts: skipped
            .into_iter()
            .map(|(occurrence, _)| occurrence.clone())
            .collect(),
    })
}
