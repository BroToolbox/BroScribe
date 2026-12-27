//! Cross-meeting identity decisions. Suggestions are derived locally; only
//! explicit decisions are saved in the library.
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    NameOutcome, ReviewEntry, ReviewFiles, SpeakerFence, effective_rejections, effective_talk_s,
    group_of, is_grouped_member, resolve_or_new_person, review_dismissed,
};
use crate::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx,
    config::Thresholds,
    identity,
    index::Index,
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
    crate::schema::sha256_json(value).map_err(|e| Error::Internal(e.to_string()))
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
    /// Original embedding vector and its precomputed `f64` L2 norm (using the
    /// exact 4-lane accumulation order of `identity::cosine`), eliminating
    /// O(C²) redundant norm recomputation while remaining bit-for-bit identical
    /// to `identity::cosine` (including threshold boundaries and subnormals).
    vector: Option<(Vec<f32>, f64)>,
    separated: Vec<SpeakerId>,
    talk_s: f64,
}

use crate::identity::{cosine_with_norms, vector_with_norm};

#[derive(Serialize, Deserialize)]
pub(crate) struct GroupEvidence {
    occurrence: IdentityOccurrence,
    centroid: Option<Centroid>,
    separated: Vec<SpeakerId>,
}

impl GroupEvidence {
    pub(crate) fn for_index(meeting: &Meeting, id: SpeakerId) -> Result<Option<Self>> {
        Self::for_index_with_evidence(meeting, id, &super::UserSpeakerEvidence::of(meeting))
    }

    pub(crate) fn for_index_with_evidence(
        meeting: &Meeting,
        id: SpeakerId,
        evidence: &super::UserSpeakerEvidence,
    ) -> Result<Option<Self>> {
        if meeting.processing.status != ProcessingStatus::Done {
            return Ok(None);
        }
        let Some(speaker) = meeting.speaker(id) else {
            return Ok(None);
        };
        if speaker.assignment == Assignment::Confirmed
            || speaker.centroid.is_none()
            || review_dismissed(meeting, id)
            || is_grouped_member(meeting, id)
        {
            return Ok(None);
        }
        Ok(group_evidence_with(meeting, id, evidence)?.filter(|e| e.centroid.is_some()))
    }

    fn candidate(self, model: &str, talk_s: f64) -> Result<Candidate> {
        let vector = match self.centroid.filter(|c| c.model == model) {
            Some(c) => identity::usable_vector(&c.vector_b64, c.dim)?.and_then(vector_with_norm),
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

fn group_evidence_with(
    meeting: &Meeting,
    speaker_id: SpeakerId,
    evidence: &super::UserSpeakerEvidence,
) -> Result<Option<GroupEvidence>> {
    let Some(speaker) = meeting.speaker(speaker_id) else {
        return Ok(None);
    };
    if review_dismissed(meeting, speaker_id) || is_grouped_member(meeting, speaker_id) {
        return Ok(None);
    }
    let group = group_of(meeting, speaker_id);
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

fn candidate_with(
    meeting: &Meeting,
    speaker_id: SpeakerId,
    model: &str,
    evidence: &super::UserSpeakerEvidence,
) -> Result<Option<Candidate>> {
    group_evidence_with(meeting, speaker_id, evidence)?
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
    matches!((&a.vector, &b.vector), (Some((av, na)), Some((bv, nb)))
        if av.len() == bv.len() && cosine_with_norms(av, *na, bv, *nb) >= min)
}

/// Complete-link groups (every member matches every other member) prevent
/// a chain of near matches from joining two dissimilar voices. Existing
/// queue order determines the representative and breaks exact ties.
pub(super) fn identity_groups_using(
    lib: &Library,
    entries: &[ReviewEntry],
    model: &str,
    thresholds: Option<&Thresholds>,
    files: &mut ReviewFiles<'_>,
) -> Result<Vec<IdentityGroup>> {
    let mut candidates = Vec::new();
    let mut evidence_by_meeting: HashMap<MeetingId, super::UserSpeakerEvidence> = HashMap::new();
    let mut settled_people: HashMap<PersonId, bool> = HashMap::new();
    for item in entries
        .iter()
        .filter(|e| !e.without_transcript)
        .map(|e| &e.item)
    {
        let Ok((_, meeting)) = files.find(&item.meeting_id) else {
            continue;
        };
        let evidence = evidence_by_meeting
            .entry(meeting.id.clone())
            .or_insert_with(|| super::UserSpeakerEvidence::of(meeting));
        let Some(candidate) = candidate_with(meeting, item.speaker_id, model, evidence)? else {
            continue;
        };
        if settled_auto_name_cached(lib, meeting, item.speaker_id, &mut settled_people) {
            continue;
        }
        candidates.push(candidate);
    }
    group_candidates(candidates, thresholds)
}

fn settled_auto_name_cached(
    lib: &Library,
    meeting: &Meeting,
    id: SpeakerId,
    cache: &mut HashMap<PersonId, bool>,
) -> bool {
    meeting.speaker(id).is_some_and(|speaker| {
        speaker.assignment == Assignment::Auto
            && speaker.person_id.as_ref().is_some_and(|person| {
                *cache.entry(person.clone()).or_insert_with(|| {
                    lib.load_person(person)
                        .is_ok_and(|person| !person.needs_review)
                })
            })
    })
}

/// A pending index write can leave a newly trusted automatic name in the
/// candidate list. Keep the occurrence visible, but exclude it from groups.
pub(super) fn settled_auto_name(lib: &Library, meeting: &Meeting, id: SpeakerId) -> bool {
    settled_auto_name_cached(lib, meeting, id, &mut HashMap::new())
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
    key: [u8; 32],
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

fn cluster_layout_key(candidates: &[(usize, &Candidate)], min: f32) -> [u8; 32] {
    // Stream raw length-prefixed bytes directly into SHA-256 instead of
    // JSON-serialising megabytes of float vectors on every call.
    let mut h = Sha256::new();
    h.update(min.to_le_bytes());
    h.update((candidates.len() as u64).to_le_bytes());
    for (_, c) in candidates {
        let mid = c.occurrence.meeting_id.as_str().as_bytes();
        h.update((mid.len() as u64).to_le_bytes());
        h.update(mid);
        h.update(c.occurrence.speaker_id.number().to_le_bytes());
        match &c.vector {
            Some((v, _)) => {
                h.update([1u8]);
                h.update((v.len() as u64).to_le_bytes());
                for x in v {
                    h.update(x.to_le_bytes());
                }
            }
            None => h.update([0u8]),
        }
        h.update((c.separated.len() as u64).to_le_bytes());
        for s in &c.separated {
            h.update(s.number().to_le_bytes());
        }
    }
    h.finalize().into()
}

fn cluster_layout(candidates: &[(usize, &Candidate)], min: f32) -> Result<Vec<Vec<usize>>> {
    if candidates.len() < 2 {
        return Ok((0..candidates.len()).map(|i| vec![i]).collect());
    }
    let key = cluster_layout_key(candidates, min);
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

/// Whether one of Review's groups, as the library is now, passes `check`. The
/// `shown` meetings are read from their files. The rest of the queue decides
/// how they group: it comes from the index only when that is complete and
/// nothing waits for repair. Whenever the index cannot confirm the group, the
/// library's files alone decide, also about who waits.
pub fn any_review_group<'a>(
    files: &mut ReviewFiles<'_>,
    index: &Index,
    shown: impl Iterator<Item = &'a MeetingId>,
    model: &str,
    thresholds: Option<&Thresholds>,
    check: impl Fn(&IdentityGroup) -> bool,
) -> Result<bool> {
    let lib = files.lib;
    let indexed = (|| {
        let pending = Index::pending_review_state(lib.root())?;
        if pending != Default::default() || !index.review_evidence_ready()? {
            return Ok(Vec::new());
        }
        let shown = shown.cloned().collect();
        let (_, evidence) =
            super::indexed_review_entries(lib, index, 0.0, &shown, files, &mut false)?;
        indexed_groups(evidence, model, thresholds)
    })();
    match indexed {
        Ok(groups) if groups.iter().any(&check) => return Ok(true),
        Ok(_) => {}
        Err(e) => tracing::warn!(code = e.code(), "grouping voices from the library's files"),
    }
    let items = super::canonical_review_items(lib, files)?;
    let entries = super::review_entries(lib, items, 0.0, files)?;
    let groups = identity_groups_using(lib, &entries, model, thresholds, files)?;
    Ok(groups.iter().any(check))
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
    /// Voices not named, or not known to be, because an error stopped the
    /// batch after it had named others.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<IdentityOccurrence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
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
    let (mut person, created) = resolve_or_new_person(&lib, &batch.person)?;
    let mut files = ReviewFiles::new(&lib);
    let selection: HashSet<_> = batch
        .occurrences
        .iter()
        .map(IdentityOccurrence::key)
        .collect();
    let selected = |group: &IdentityGroup| {
        group.occurrences.len() >= 2
            && batch.occurrences.iter().all(|shown| {
                group.occurrences.iter().any(|current| {
                    current.key() == shown.key()
                        && current.revision == shown.revision
                        && !current.rejected.contains(&person.id)
                })
            })
    };
    if selection.len() != batch.occurrences.len()
        || !any_review_group(
            &mut files,
            index,
            batch.occurrences.iter().map(|shown| &shown.meeting_id),
            model,
            thresholds,
            selected,
        )?
    {
        return Err(Error::InvalidInput(
            "The matching speakers changed or rejected this person. Review the selection again."
                .into(),
        ));
    }
    let mut eligible = Vec::new();
    let mut skipped = Vec::new();
    for occurrence in &batch.occurrences {
        let conflict = if let Ok((_, meeting)) = files.find(&occurrence.meeting_id) {
            super::UserSpeakerEvidence::of(meeting).conflict(
                meeting,
                occurrence.speaker_id,
                Some(&person.id),
            )
        } else {
            let meeting = tx.load_meeting(&occurrence.meeting_id)?;
            super::UserSpeakerEvidence::of(&meeting).conflict(
                &meeting,
                occurrence.speaker_id,
                Some(&person.id),
            )
        };
        if let Some(conflict) = conflict {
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
    // The first name creates the profile and the others use its ID, so a
    // batch never resolves the typed name differently between meetings.
    let mut reference = if created {
        batch.person.clone()
    } else {
        person.id.to_string()
    };
    let mut meetings = BTreeSet::new();
    let mut named = Vec::with_capacity(eligible.len());
    let mut incomplete = Vec::new();
    let mut error = None;
    for (at, occurrence) in eligible.iter().enumerate() {
        match super::name_and_queue(
            tx,
            index,
            &occurrence.meeting_id,
            occurrence.speaker_id,
            &reference,
            model,
        ) {
            Ok(outcome) => {
                person.id.clone_from(&outcome.person_id);
                reference = person.id.to_string();
                meetings.insert(&occurrence.meeting_id);
                named.push(outcome);
            }
            Err(e) if named.is_empty() => return Err(e),
            // The names already saved keep their receipt and Undo.
            Err(e) => {
                tracing::warn!(code = e.code(), "batch identification stopped");
                error = Some(e.code());
                incomplete = eligible[at..].iter().map(|o| (*o).clone()).collect();
                break;
            }
        }
    }
    for (occurrence, conflict) in &mut skipped {
        conflict.candidate = Some(person.id.clone());
        // Only a note on a voice that stays in Review.
        if let Err(e) = tx
            .load_meeting(&occurrence.meeting_id)
            .and_then(|mut meeting| {
                if let Some(speaker) = meeting.speaker_mut(occurrence.speaker_id) {
                    speaker.identity_conflict = Some(conflict.clone());
                    super::save_and_index(tx, index, &mut meeting)?;
                }
                Ok(())
            })
        {
            tracing::warn!(code = e.code(), "conflicting name not noted");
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
        incomplete,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_with_norms_matches_identity_cosine_at_boundary_and_subnormals() {
        // Exact threshold boundary pair where rounding normalized f32 components
        // would drop below 0.90f32 whereas `identity::cosine` evaluates to 0.90f32.
        let a = vec![1.0f32, 3.0];
        let b = vec![-0.128_916_58f32, 0.991_655_47];
        let (av, na) = vector_with_norm(a.clone()).expect("norm a");
        let (bv, nb) = vector_with_norm(b.clone()).expect("norm b");
        let fast = cosine_with_norms(&av, na, &bv, nb);
        let reference = identity::cosine(&a, &b);
        assert_eq!(fast.to_bits(), reference.to_bits());
        assert!(fast >= 0.90f32, "expected >= 0.90, got {fast}");

        // Tiny subnormal embeddings where `(1.0 / norm) as f32` would overflow
        // to +Inf and poison 0.0 components into NaN.
        let tiny = vec![1e-40f32, 0.0, 2e-40, 0.0, 3e-40];
        let (tv, nt) = vector_with_norm(tiny.clone()).expect("subnormal norm");
        let fast_tiny = cosine_with_norms(&tv, nt, &tv, nt);
        let ref_tiny = identity::cosine(&tiny, &tiny);
        assert_eq!(fast_tiny.to_bits(), ref_tiny.to_bits());
        assert!((fast_tiny - 1.0).abs() < 1e-6);

        // Very large finite embeddings and zero vectors.
        let huge = vec![1e38f32, -1e38, 0.0, 1e38];
        let (hv, nh) = vector_with_norm(huge.clone()).expect("huge norm");
        let fast_huge = cosine_with_norms(&hv, nh, &hv, nh);
        assert_eq!(
            fast_huge.to_bits(),
            identity::cosine(&huge, &huge).to_bits()
        );
        assert!((fast_huge - 1.0).abs() < 1e-6);
        assert!(vector_with_norm(vec![0.0; 4]).is_none());
    }
}
