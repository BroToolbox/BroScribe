//! Second checks of confirmed names and voice samples, based on independent local voice samples.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::PathBuf,
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use super::{
    ReviewFiles, SpeakerFence, effective_rejections, identity_review::review_revision,
    is_grouped_member, review_voice_files::CachedIdentityProfile, sample_clips,
};
use crate::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx,
    config::Config,
    fsutil, identity,
    index::Index,
    learning::{self, LearningRequest},
    schema::{
        Assignment, Centroid, Meeting, ProcessingStatus, RecordingState, Speaker, SpeakerGroup,
        Strength, Voiceprint, VoiceprintKind, VoiceprintOrigin, VoiceprintSource, Voiceprints,
    },
};

pub(crate) const KEPT_FILE: &str = "identity-checks.json";
const SAMPLE_KEY_PREFIX: &str = "sample/";
const MIN_REFERENCE_RECORDINGS: usize = 3;
const MIN_STRONG_CLOSER_RECORDINGS: usize = 2;
const UNCALIBRATED_CLOSER_FLOOR: f32 = 0.55;
const UNCALIBRATED_STRONG_CLOSER_FLOOR: f32 = 0.65;
const MIN_CLOSER_MARGIN: f32 = 0.10;
const DEFAULT_CLOSER_MARGIN: f32 = 0.15;

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityCheckDecision {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    pub person_id: PersonId,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleOutlierDecision {
    pub person_id: PersonId,
    pub sample_id: String,
    pub revision: String,
}

/// Another known person whose confirmed voice samples match the checked voice
/// significantly better than the assigned person.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CloserPerson {
    pub person_id: PersonId,
    pub person_name: String,
    pub score: f32,
    pub reference_recordings: usize,
    pub reference_sample: VoiceprintSource,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct IdentityAlert {
    pub decision: IdentityCheckDecision,
    pub person_name: String,
    pub meeting_title: Option<String>,
    #[serde(skip)]
    pub speaker_fence: SpeakerFence,
    #[serde(skip)]
    pub group_members: Vec<SpeakerId>,
    pub talk_s: f64,
    /// Upper median of the best cosine similarity from each reference recording.
    pub score: f32,
    pub similarity_floor: f32,
    pub reference_recordings: usize,
    pub recordings_below_floor: usize,
    pub occurrence_sample: Option<VoiceprintSource>,
    pub reference_sample: VoiceprintSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closer_person: Option<CloserPerson>,
}

/// A confirmed voiceprint sample in a person's profile that disagrees with
/// their other independent confirmed recordings (or strongly matches another
/// known person).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SampleOutlier {
    pub person_id: PersonId,
    pub person_name: String,
    pub sample_id: String,
    pub revision: String,
    pub meeting_title: Option<String>,
    pub source: VoiceprintSource,
    pub score: f32,
    pub similarity_floor: f32,
    pub reference_recordings: usize,
    pub recordings_below_floor: usize,
    pub reference_sample: VoiceprintSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closer_person: Option<CloserPerson>,
}

impl SampleOutlier {
    pub fn decision(&self) -> SampleOutlierDecision {
        SampleOutlierDecision {
            person_id: self.person_id.clone(),
            sample_id: self.sample_id.clone(),
            revision: self.revision.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemoveSampleOutcome {
    pub person_id: PersonId,
    pub sample_id: String,
    pub model: String,
    pub kind: VoiceprintKind,
    pub strength: Strength,
    pub learning: LearningRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IdentityCheckGroup {
    pub person_id: PersonId,
    pub person_name: String,
    pub meeting_count: usize,
    /// Zero-based positions in `IdentityChecks::alerts`, strongest mismatch first.
    pub alert_indices: Vec<usize>,
    /// Zero-based positions in `IdentityChecks::sample_outliers` for standalone
    /// outlier samples not already represented by an active or kept speaker alert.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_outlier_indices: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct IdentityChecks {
    pub alerts: Vec<IdentityAlert>,
    pub groups: Vec<IdentityCheckGroup>,
    pub compared: usize,
    pub unreadable_meetings: usize,
    /// Other people's profiles whose voiceprint or kept-check files could not
    /// be read while evaluating cross-person comparisons.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unreadable_profiles: usize,
    /// Mismatched identifications previously marked with Keep identification
    /// for the current evidence revision.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<IdentityAlert>,
    /// Active confirmed voice samples that sound unlike the person's other
    /// independent confirmed recordings (or much closer to another known person).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_outliers: Vec<SampleOutlier>,
    /// Outlier voice samples previously marked with Keep sample for the current
    /// evidence revision.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kept_sample_outliers: Vec<SampleOutlier>,
}

pub(super) type Kept = BTreeMap<String, String>;

struct Profile {
    data: Arc<CachedIdentityProfile>,
    kept: Arc<Kept>,
}

fn kept_path(lib: &Library, person: &PersonId) -> PathBuf {
    lib.person_dir(person).join(KEPT_FILE)
}

pub(super) fn read_kept(lib: &Library, person: &PersonId) -> Result<Kept> {
    match fsutil::read_json(&kept_path(lib, person)) {
        Ok(kept) => Ok(kept),
        Err(Error::NotFound(_)) => Ok(Kept::new()),
        Err(e) => Err(e),
    }
}

pub(super) fn write_kept(tx: &WriteTx<'_>, person: &PersonId, kept: &Kept) -> Result<()> {
    if kept.is_empty() {
        forget_identity_checks(tx, person)
    } else {
        fsutil::write_json_atomic(&kept_path(tx.library(), person), kept)
    }
}

pub(super) fn forget_identity_checks(tx: &WriteTx<'_>, person: &PersonId) -> Result<()> {
    let path = kept_path(tx.library(), person);
    match fs::remove_file(&path) {
        Ok(()) => fsutil::sync_dir(&tx.library().person_dir(person)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io_at(&path, e)),
    }
}

/// Remove any kept-identification entries for `(meeting, speaker)` (across all
/// embedding models) on `person`. Returns whether any entry was removed.
pub(super) fn clear_speaker_kept_checks(
    tx: &mut WriteTx<'_>,
    person: &PersonId,
    meeting: &MeetingId,
    speaker: SpeakerId,
) -> Result<bool> {
    let lib = tx.library().clone();
    let mut kept = read_kept(&lib, person)?;
    let prefix = format!("{meeting}/{speaker}/");
    let before = kept.len();
    kept.retain(|k, _| !k.starts_with(&prefix));
    if kept.len() == before {
        return Ok(false);
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person)?;
    }
    write_kept(tx, person, &kept)?;
    Ok(true)
}

/// Remove any kept-sample entries for `sample_ids` (across all models) on
/// `person`. Returns whether any entry was removed.
pub(super) fn clear_sample_kept_checks(
    tx: &mut WriteTx<'_>,
    person: &PersonId,
    sample_ids: &BTreeSet<String>,
) -> Result<bool> {
    if sample_ids.is_empty() {
        return Ok(false);
    }
    let lib = tx.library().clone();
    let mut kept = read_kept(&lib, person)?;
    let before = kept.len();
    kept.retain(|k, _| !sample_key_matches(k, sample_ids));
    if kept.len() == before {
        return Ok(false);
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person)?;
    }
    write_kept(tx, person, &kept)?;
    Ok(true)
}

pub(super) fn sample_key_matches(key: &str, sample_ids: &BTreeSet<String>) -> bool {
    let Some(rest) = key.strip_prefix(SAMPLE_KEY_PREFIX) else {
        return false;
    };
    let Some((sample_id, _model)) = rest.rsplit_once('/') else {
        return false;
    };
    sample_ids.contains(sample_id)
}

fn validate_voiceprints_owner(person: &PersonId, prints: &Voiceprints) -> Result<()> {
    if prints.person_id != *person {
        return Err(Error::InvalidInput(
            "Voice samples belong to a different profile.".into(),
        ));
    }
    Ok(())
}

fn build_cached_profile(
    person: &PersonId,
    model: &str,
    below: f32,
    prints: &Voiceprints,
) -> Result<CachedIdentityProfile> {
    validate_voiceprints_owner(person, prints)?;
    let mut samples = Vec::new();
    for print in &prints.embeddings {
        if print.model == model
            && print.strength == Strength::Confirmed
            && (print.source.meeting_id.is_some()
                || (print.source.kind == VoiceprintKind::Enrollment
                    && print.source.sha256.is_some()))
            && let Some(vector) = identity::usable_vector(&print.vector_b64, print.dim)?
            && vector.iter().any(|x| *x != 0.0)
        {
            samples.push((print.clone(), vector));
        }
    }
    samples.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
    let low_self_samples = compute_low_self_samples(&samples, below);
    Ok(CachedIdentityProfile {
        samples,
        low_self_samples,
    })
}

fn compute_low_self_samples(samples: &[(Voiceprint, Vec<f32>)], below: f32) -> Vec<usize> {
    let mut low = Vec::new();
    for (index, (print, vector)) in samples.iter().enumerate() {
        let sample_id = print.id.as_str();
        let sample_meeting = print.source.meeting_id.as_ref();
        let sample_sha = print.source.sha256.as_deref();
        let independent = |other: &Voiceprint| {
            other.id != sample_id
                && !(sample_meeting.is_some() && other.source.meeting_id.as_ref() == sample_meeting)
                && !(sample_sha.is_some() && other.source.sha256.as_deref() == sample_sha)
        };
        if let Some(self_stats) = score_against_samples(vector, samples, below, &independent)
            && self_stats.score < below
        {
            low.push(index);
        }
    }
    low
}

fn load_profile(lib: &Library, person: &PersonId, model: &str, below: f32) -> Result<Profile> {
    let _ = lib.load_person(person)?;
    let prints = lib.load_voiceprints(person)?;
    let data = Arc::new(build_cached_profile(person, model, below, &prints)?);
    let kept = Arc::new(read_kept(lib, person)?);
    Ok(Profile { data, kept })
}

fn load_profile_cached(
    lib: &Library,
    person: &PersonId,
    model: &str,
    below: f32,
) -> Result<Profile> {
    let data =
        super::review_voice_files::read_identity_profile(lib, person, model, below, |prints| {
            build_cached_profile(person, model, below, prints)
        })?;
    let kept = super::review_voice_files::read_kept(lib, person)?;
    Ok(Profile { data, kept })
}

fn active_person_ids(lib: &Library) -> Result<Vec<PersonId>> {
    let ids = crate::lifecycle::person_ids(lib)?;
    Ok(ids
        .into_iter()
        .filter(|id| lib.person_dir(id).join(crate::paths::PERSON_MD).is_file())
        .collect())
}

fn person_name(
    lib: &Library,
    id: &PersonId,
    names: &mut BTreeMap<PersonId, Option<String>>,
) -> Result<Option<String>> {
    if let Some(cached) = names.get(id) {
        return Ok(cached.clone());
    }
    let loaded = match lib.load_person(id) {
        Ok(person) => Some(super::review_person_name(&person)),
        Err(Error::NotFound(_)) => None,
        Err(e) => return Err(e),
    };
    names.insert(id.clone(), loaded.clone());
    Ok(loaded)
}

fn key(meeting: &MeetingId, speaker: SpeakerId, model: &str) -> String {
    format!("{meeting}/{speaker}/{model}")
}

fn sample_key(sample_id: &str, model: &str) -> String {
    format!("{SAMPLE_KEY_PREFIX}{sample_id}/{model}")
}

/// Immutable meeting-side inputs to the confirmed-name comparison. The
/// current voice samples, settings and kept decisions are resolved at read time.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CheckEvidence {
    pub person: PersonId,
    meeting: MeetingId,
    speaker: SpeakerId,
    title: Option<String>,
    namespace: String,
    recording_sha256: Option<String>,
    source_sha256: Option<String>,
    talk_s: f64,
    centroid: Centroid,
    group: Option<SpeakerGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rejected: Vec<PersonId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grouping_revision: Option<String>,
}

impl CheckEvidence {
    pub(crate) fn of(meeting: &Meeting, speaker: &Speaker) -> Option<Self> {
        if !is_confirmed(meeting, speaker) || !speaker.talk_s.is_finite() {
            return None;
        }
        Some(Self {
            person: speaker.person_id.clone()?,
            meeting: meeting.id.clone(),
            speaker: speaker.id,
            title: meeting.title.clone(),
            namespace: meeting.speaker_namespace.clone(),
            recording_sha256: meeting.recording.as_ref().map(|rec| rec.sha256.clone()),
            source_sha256: meeting
                .recording
                .as_ref()
                .and_then(|rec| rec.source_sha256.clone()),
            talk_s: speaker.talk_s,
            centroid: speaker.centroid.clone()?,
            group: super::group_of(meeting, speaker.id).cloned(),
            rejected: effective_rejections(meeting, speaker.id),
            grouping_revision: Some(meeting.grouping_revision()),
        })
    }

    fn matches(&self, config: &Config) -> bool {
        self.talk_s >= config.review_min_speech_s()
            && self.centroid.model == config.profile.speaker_embedding
    }

    fn speaker_fence(&self) -> SpeakerFence {
        SpeakerFence {
            speaker_namespace: self.namespace.clone(),
            grouping_revision: self.grouping_revision.clone().unwrap_or_default(),
        }
    }
}

struct MatchStats<'a> {
    score: f32,
    reference: &'a Voiceprint,
    reference_recordings: usize,
    recordings_below_floor: usize,
    comparisons: Vec<(&'a Voiceprint, f32)>,
}

fn score_against_samples<'a>(
    vector: &[f32],
    samples: &'a [(Voiceprint, Vec<f32>)],
    below: f32,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Option<MatchStats<'a>> {
    let comparisons: Vec<_> = samples
        .iter()
        .filter(|(print, sample)| sample.len() == vector.len() && independent(print))
        .map(|(print, sample)| (print, identity::cosine(vector, sample)))
        .collect();
    // One vote per recording, regardless of how many clips it provided.
    // A strict majority must disagree, so one good match cannot hide a
    // minority cluster and a tie still gives the name the benefit of doubt.
    let recording_by_meeting: BTreeMap<_, _> = comparisons
        .iter()
        .filter_map(|(print, _)| {
            Some((
                print.source.meeting_id.as_ref()?,
                print.source.sha256.as_deref()?,
            ))
        })
        .collect();
    let mut by_origin = BTreeMap::<_, (&Voiceprint, f32)>::new();
    for &(print, score) in &comparisons {
        let Some(origin) = VoiceprintOrigin::of_source(&print.source) else {
            continue;
        };
        let origin = match origin {
            VoiceprintOrigin::Recording { sha256 } => (0, sha256),
            // Older samples can lack a digest even when other clips from
            // that meeting have it. They still count as the same recording.
            VoiceprintOrigin::Meeting { id } => recording_by_meeting
                .get(id)
                .map_or((1, id.as_str()), |sha256| (0, *sha256)),
        };
        let best = by_origin.entry(origin).or_insert((print, score));
        if score > best.1 {
            *best = (print, score);
        }
    }
    let mut references: Vec<_> = by_origin.into_values().collect();
    if references.is_empty() {
        return None;
    }
    references.sort_by(|a, b| a.1.total_cmp(&b.1));
    let (reference, score) = references[references.len() / 2];
    let recordings_below_floor = references.partition_point(|(_, s)| *s < below);
    Some(MatchStats {
        score,
        reference,
        reference_recordings: references.len(),
        recordings_below_floor,
        comparisons,
    })
}

fn score_against_profile<'a>(
    vector: &[f32],
    profile: &'a Profile,
    below: f32,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Option<MatchStats<'a>> {
    score_against_samples(vector, &profile.data.samples, below, independent)
}

fn closer_thresholds(config: &Config) -> (f32, f32, f32) {
    let below = config.identity_checks.similarity_floor;
    let thresholds = config.thresholds(&config.profile.speaker_embedding);
    let suggest = thresholds
        .and_then(|t| t.suggest)
        .filter(|s| (-1.0..=1.0).contains(s));
    let auto_name = thresholds
        .and_then(|t| t.auto_name)
        .filter(|s| (-1.0..=1.0).contains(s));
    let margin = thresholds
        .and_then(|t| t.margin)
        .filter(|m| m.is_finite() && *m > 0.0)
        .unwrap_or(DEFAULT_CLOSER_MARGIN)
        .max(MIN_CLOSER_MARGIN);
    let closer_floor = suggest.unwrap_or(UNCALIBRATED_CLOSER_FLOOR).max(below);
    let strong_floor = auto_name
        .unwrap_or(UNCALIBRATED_STRONG_CLOSER_FLOOR)
        .max(closer_floor);
    (closer_floor, strong_floor, margin)
}

#[allow(clippy::too_many_arguments)]
fn find_closer_person(
    lib: &Library,
    vector: &[f32],
    subject: (&PersonId, f32),
    rejected: &[PersonId],
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    min_score: f32,
    min_recordings: usize,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Result<Option<CloserPerson>> {
    let (self_id, self_score) = subject;
    let below = config.identity_checks.similarity_floor;
    let (_, _, margin) = closer_thresholds(config);
    let mut candidates: Vec<(&PersonId, f32, usize, VoiceprintSource)> = Vec::new();
    for (other_id, other_profile) in all_profiles {
        if other_id == self_id || rejected.contains(other_id) {
            continue;
        }
        let Some(stats) = score_against_profile(vector, other_profile, below, independent) else {
            continue;
        };
        if stats.reference_recordings < min_recordings
            || stats.score < min_score
            || stats.score - self_score < margin
        {
            continue;
        }
        candidates.push((
            other_id,
            stats.score,
            stats.reference_recordings,
            stats.reference.source.clone(),
        ));
    }
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    for (other_id, score, reference_recordings, reference_sample) in candidates {
        if let Some(other_name) = person_name(lib, other_id, names)? {
            return Ok(Some(CloserPerson {
                person_id: other_id.clone(),
                person_name: other_name,
                score,
                reference_recordings,
                reference_sample,
            }));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn find_qualifying_closer(
    lib: &Library,
    vector: &[f32],
    subject: (&PersonId, f32),
    self_recordings: usize,
    rejected: &[PersonId],
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Result<(bool, Option<CloserPerson>)> {
    let (closer_floor, strong_floor, _) = closer_thresholds(config);
    if self_recordings >= MIN_REFERENCE_RECORDINGS {
        let closer = find_closer_person(
            lib,
            vector,
            subject,
            rejected,
            all_profiles,
            names,
            config,
            closer_floor,
            1,
            independent,
        )?;
        Ok((true, closer))
    } else {
        // Require a strong closer candidate with >= MIN_STRONG_CLOSER_RECORDINGS
        // so a single-recording match never hides an independently backed one.
        let closer = find_closer_person(
            lib,
            vector,
            subject,
            rejected,
            all_profiles,
            names,
            config,
            strong_floor,
            MIN_STRONG_CLOSER_RECORDINGS,
            independent,
        )?;
        Ok((closer.is_some(), closer))
    }
}

fn alert_revision(
    input: &CheckEvidence,
    below: f32,
    evidence: &[(&String, &String, &VoiceprintSource)],
    closer_person: Option<&CloserPerson>,
) -> Result<String> {
    // Keep the exact 9-tuple input from v0.4.0 when no closer person is present
    // so previously kept identifications remain valid across upgrades.
    match closer_person {
        None => review_revision(&(
            &input.meeting,
            &input.namespace,
            &input.recording_sha256,
            input.speaker,
            &input.person,
            &input.centroid,
            &input.group,
            below,
            evidence,
        )),
        Some(closer) => review_revision(&(
            &input.meeting,
            &input.namespace,
            &input.recording_sha256,
            input.speaker,
            &input.person,
            &input.centroid,
            &input.group,
            below,
            evidence,
            &closer.person_id,
        )),
    }
}

fn sample_outlier_revision(
    person_id: &PersonId,
    print: &Voiceprint,
    below: f32,
    evidence: &[(&String, &String, &VoiceprintSource)],
    closer_person: Option<&CloserPerson>,
) -> Result<String> {
    match closer_person {
        None => review_revision(&(
            person_id,
            &print.id,
            &print.model,
            &print.vector_b64,
            &print.source,
            below,
            evidence,
        )),
        Some(closer) => review_revision(&(
            person_id,
            &print.id,
            &print.model,
            &print.vector_b64,
            &print.source,
            below,
            evidence,
            &closer.person_id,
        )),
    }
}

type LegacyEvidenceRefresher<'a> =
    &'a mut dyn FnMut(&CheckEvidence) -> Option<Option<CheckEvidence>>;

#[allow(clippy::too_many_arguments)]
fn compare(
    lib: &Library,
    input: &CheckEvidence,
    profile: &Profile,
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    refresh_legacy: Option<LegacyEvidenceRefresher<'_>>,
    checks: &mut IdentityChecks,
) -> Result<()> {
    // Only the kept speaker's own speech backs its centroid.
    let model = &config.profile.speaker_embedding;
    if !input.matches(config) {
        return Ok(());
    }
    let Some(vector) = identity::usable_vector(&input.centroid.vector_b64, input.centroid.dim)?
        .filter(|v| v.iter().any(|x| *x != 0.0))
    else {
        return Ok(());
    };
    let independent = |print: &Voiceprint| {
        let digest = print.source.sha256.as_deref();
        print.source.meeting_id.as_ref() != Some(&input.meeting)
            && !(digest.is_some()
                && (digest == input.recording_sha256.as_deref()
                    || digest == input.source_sha256.as_deref()))
    };
    let below = config.identity_checks.similarity_floor;
    let Some(self_stats) = score_against_profile(&vector, profile, below, &independent) else {
        return Ok(());
    };
    if self_stats.score >= below {
        if self_stats.reference_recordings >= MIN_REFERENCE_RECORDINGS {
            checks.compared += 1;
        }
        return Ok(());
    }
    // Rows indexed before `rejected` and `grouping_revision` were added lack
    // `grouping_revision`; read the canonical meeting once to get current
    // rejections and fence only for mismatched candidates.
    let refreshed;
    let input = if input.grouping_revision.is_none()
        && let Some(refresh) = refresh_legacy
    {
        match refresh(input) {
            Some(Some(fresh)) => {
                if !fresh.matches(config) || fresh.person != input.person {
                    return Ok(());
                }
                refreshed = fresh;
                &refreshed
            }
            Some(None) => return Ok(()),
            None => {
                checks.unreadable_meetings += 1;
                return Ok(());
            }
        }
    } else {
        input
    };
    let (triggered, closer_person) = find_qualifying_closer(
        lib,
        &vector,
        (&input.person, self_stats.score),
        self_stats.reference_recordings,
        &input.rejected,
        all_profiles,
        names,
        config,
        &independent,
    )?;
    if !triggered {
        return Ok(());
    }
    checks.compared += 1;
    let Some(person_name) = person_name(lib, &input.person, names)? else {
        return Ok(());
    };
    let evidence: Vec<_> = self_stats
        .comparisons
        .iter()
        .map(|(print, _)| (&print.id, &print.vector_b64, &print.source))
        .collect();
    let revision = alert_revision(input, below, &evidence, closer_person.as_ref())?;
    let alert = IdentityAlert {
        decision: IdentityCheckDecision {
            meeting_id: input.meeting.clone(),
            speaker_id: input.speaker,
            person_id: input.person.clone(),
            revision: revision.clone(),
        },
        person_name,
        meeting_title: input.title.clone(),
        speaker_fence: input.speaker_fence(),
        group_members: input
            .group
            .as_ref()
            .map(|g| g.members.clone())
            .unwrap_or_default(),
        talk_s: input.talk_s,
        score: self_stats.score,
        similarity_floor: below,
        reference_recordings: self_stats.reference_recordings,
        recordings_below_floor: self_stats.recordings_below_floor,
        occurrence_sample: None,
        reference_sample: self_stats.reference.source.clone(),
        closer_person,
    };
    if profile.kept.get(&key(&input.meeting, input.speaker, model)) == Some(&revision) {
        checks.kept.push(alert);
    } else {
        checks.alerts.push(alert);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn evaluate_sample_outlier(
    lib: &Library,
    person_id: &PersonId,
    print: &Voiceprint,
    vector: &[f32],
    profile: &Profile,
    all_profiles: &BTreeMap<PersonId, Profile>,
    rejected: &[PersonId],
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    meeting_title: &mut impl FnMut(&MeetingId) -> Option<String>,
) -> Result<Option<(SampleOutlier, bool)>> {
    let below = config.identity_checks.similarity_floor;
    let model = &config.profile.speaker_embedding;
    let sample_id = print.id.as_str();
    let sample_meeting = print.source.meeting_id.as_ref();
    let sample_sha = print.source.sha256.as_deref();
    let independent = |other: &Voiceprint| {
        other.id != sample_id
            && !(sample_meeting.is_some() && other.source.meeting_id.as_ref() == sample_meeting)
            && !(sample_sha.is_some() && other.source.sha256.as_deref() == sample_sha)
    };
    let Some(self_stats) = score_against_profile(vector, profile, below, &independent) else {
        return Ok(None);
    };
    if self_stats.score >= below {
        return Ok(None);
    }
    let (triggered, closer_person) = find_qualifying_closer(
        lib,
        vector,
        (person_id, self_stats.score),
        self_stats.reference_recordings,
        rejected,
        all_profiles,
        names,
        config,
        &independent,
    )?;
    if !triggered {
        return Ok(None);
    }
    let Some(person_name) = person_name(lib, person_id, names)? else {
        return Ok(None);
    };
    let evidence: Vec<_> = self_stats
        .comparisons
        .iter()
        .map(|(other, _)| (&other.id, &other.vector_b64, &other.source))
        .collect();
    let revision =
        sample_outlier_revision(person_id, print, below, &evidence, closer_person.as_ref())?;
    let title = print.source.meeting_id.as_ref().and_then(meeting_title);
    let is_kept = profile.kept.get(&sample_key(&print.id, model)) == Some(&revision);
    let outlier = SampleOutlier {
        person_id: person_id.clone(),
        person_name,
        sample_id: print.id.clone(),
        revision,
        meeting_title: title,
        source: print.source.clone(),
        score: self_stats.score,
        similarity_floor: below,
        reference_recordings: self_stats.reference_recordings,
        recordings_below_floor: self_stats.recordings_below_floor,
        reference_sample: self_stats.reference.source.clone(),
        closer_person,
    };
    Ok(Some((outlier, is_kept)))
}

#[allow(clippy::too_many_arguments)]
fn collect_sample_outliers(
    lib: &Library,
    target_people: &[PersonId],
    all_profiles: &BTreeMap<PersonId, Profile>,
    speaker_rejections: &BTreeMap<(MeetingId, SpeakerId), Vec<PersonId>>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    mut meeting_title: impl FnMut(&MeetingId) -> Option<String>,
    checks: &mut IdentityChecks,
) -> Result<()> {
    for person_id in target_people {
        let Some(profile) = all_profiles.get(person_id) else {
            continue;
        };
        for &index in &profile.data.low_self_samples {
            let (print, vector) = &profile.data.samples[index];
            let rejected: &[PersonId] = print
                .source
                .meeting_id
                .as_ref()
                .zip(print.source.speaker_id)
                .and_then(|(m, s)| speaker_rejections.get(&(m.clone(), s)))
                .map_or(&[], Vec::as_slice);
            if let Some((outlier, is_kept)) = evaluate_sample_outlier(
                lib,
                person_id,
                print,
                vector,
                profile,
                all_profiles,
                rejected,
                names,
                config,
                &mut meeting_title,
            )? {
                if is_kept {
                    checks.kept_sample_outliers.push(outlier);
                } else {
                    checks.sample_outliers.push(outlier);
                }
            }
        }
    }
    Ok(())
}

fn occurrence_sample(meeting: &Meeting, speaker: &Speaker) -> Option<VoiceprintSource> {
    meeting
        .recording
        .as_ref()
        .filter(|rec| rec.state != RecordingState::Deleted)
        .and_then(|rec| {
            let clip = sample_clips(meeting, speaker.id).into_iter().find(|clip| {
                meeting.segments.iter().any(|segment| {
                    segment.speaker == Some(speaker.id)
                        && segment.start == clip.start
                        && segment.end >= clip.end
                })
            })?;
            Some(VoiceprintSource {
                kind: VoiceprintKind::Confirmation,
                meeting_id: Some(meeting.id.clone()),
                sha256: Some(rec.sha256.clone()),
                start: clip.start,
                end: clip.end,
                ranges: Vec::new(),
                speaker_id: Some(speaker.id),
                speaker_namespace: meeting.speaker_namespace.clone(),
                line: None,
            })
        })
}

fn is_confirmed(meeting: &Meeting, speaker: &Speaker) -> bool {
    meeting.processing.status == ProcessingStatus::Done
        && speaker.assignment == Assignment::Confirmed
        && !is_grouped_member(meeting, speaker.id)
}

fn group_checks(
    alerts: &[IdentityAlert],
    kept: &[IdentityAlert],
    sample_outliers: &[SampleOutlier],
) -> Vec<IdentityCheckGroup> {
    let covered: BTreeSet<(&PersonId, &MeetingId, &str, SpeakerId)> = alerts
        .iter()
        .chain(kept)
        .flat_map(|alert| {
            let ns = alert.speaker_fence.speaker_namespace.as_str();
            std::iter::once(alert.decision.speaker_id)
                .chain(alert.group_members.iter().copied())
                .map(move |speaker_id| {
                    (
                        &alert.decision.person_id,
                        &alert.decision.meeting_id,
                        ns,
                        speaker_id,
                    )
                })
        })
        .collect();
    let mut by_person = BTreeMap::<&PersonId, (&str, Vec<usize>, Vec<usize>)>::new();
    for (index, alert) in alerts.iter().enumerate() {
        by_person
            .entry(&alert.decision.person_id)
            .or_insert_with(|| (&alert.person_name, Vec::new(), Vec::new()))
            .1
            .push(index);
    }
    for (index, outlier) in sample_outliers.iter().enumerate() {
        let is_covered = outlier
            .source
            .meeting_id
            .as_ref()
            .zip(outlier.source.speaker_id)
            .is_some_and(|(meeting_id, speaker_id)| {
                covered.contains(&(
                    &outlier.person_id,
                    meeting_id,
                    outlier.source.speaker_namespace.as_str(),
                    speaker_id,
                ))
            });
        if is_covered {
            continue;
        }
        by_person
            .entry(&outlier.person_id)
            .or_insert_with(|| (&outlier.person_name, Vec::new(), Vec::new()))
            .2
            .push(index);
    }
    let mut groups: Vec<_> = by_person
        .into_iter()
        .map(
            |(person_id, (person_name, alert_indices, sample_outlier_indices))| {
                let meeting_count = alert_indices
                    .iter()
                    .map(|&index| &alerts[index].decision.meeting_id)
                    .collect::<BTreeSet<_>>()
                    .len();
                IdentityCheckGroup {
                    person_id: person_id.clone(),
                    person_name: person_name.to_owned(),
                    meeting_count,
                    alert_indices,
                    sample_outlier_indices,
                }
            },
        )
        .collect();
    groups.sort_by(|a, b| {
        let score_of = |group: &IdentityCheckGroup| {
            let alert_score = group.alert_indices.first().map(|&i| alerts[i].score);
            let sample_score = group
                .sample_outlier_indices
                .first()
                .map(|&i| sample_outliers[i].score);
            match (alert_score, sample_score) {
                (Some(x), Some(y)) => x.min(y),
                (Some(x), None) => x,
                (None, Some(y)) => y,
                (None, None) => f32::INFINITY,
            }
        };
        score_of(a)
            .total_cmp(&score_of(b))
            .then_with(|| {
                a.alert_indices
                    .first()
                    .copied()
                    .unwrap_or(usize::MAX)
                    .cmp(&b.alert_indices.first().copied().unwrap_or(usize::MAX))
            })
            .then_with(|| a.person_id.cmp(&b.person_id))
    });
    groups
}

/// Loads all readable profiles with usable confirmed samples for `model`.
/// A corrupt or mismatched unrelated profile is skipped and counted rather than
/// failing the whole scan. When `preloaded` is provided, that profile is reused
/// without re-reading it from disk.
fn load_all_profiles(
    lib: &Library,
    model: &str,
    below: f32,
    cached: bool,
    preloaded: Option<(PersonId, Profile)>,
) -> Result<(BTreeMap<PersonId, Profile>, usize)> {
    let mut all = BTreeMap::new();
    let preloaded_id = preloaded.as_ref().map(|(id, _)| id.clone());
    if let Some((id, profile)) = preloaded
        && !profile.data.samples.is_empty()
    {
        all.insert(id, profile);
    }
    let mut unreadable_profiles = 0;
    for id in active_person_ids(lib)? {
        if preloaded_id.as_ref() == Some(&id) {
            continue;
        }
        let loaded = if cached {
            load_profile_cached(lib, &id, model, below)
        } else {
            load_profile(lib, &id, model, below)
        };
        match loaded {
            Ok(profile) => {
                if !profile.data.samples.is_empty() {
                    all.insert(id, profile);
                }
            }
            Err(Error::NotFound(_)) => {}
            Err(_) => {
                unreadable_profiles += 1;
            }
        }
    }
    Ok((all, unreadable_profiles))
}

fn record_speaker_rejections(
    map: &mut BTreeMap<(MeetingId, SpeakerId), Vec<PersonId>>,
    evidence: &CheckEvidence,
) {
    if !evidence.rejected.is_empty() {
        map.insert(
            (evidence.meeting.clone(), evidence.speaker),
            evidence.rejected.clone(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_indexed_checks(
    lib: &Library,
    index: &Index,
    config: &Config,
    only_person: Option<&PersonId>,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
    include_clips: bool,
) -> Result<IdentityChecks> {
    let model = &config.profile.speaker_embedding;
    let below = config.identity_checks.similarity_floor;
    let preloaded = if let Some(id) = only_person {
        let _ = lib.load_person(id)?;
        let profile = load_profile_cached(lib, id, model, below)?;
        if profile.data.samples.is_empty() {
            return Ok(IdentityChecks::default());
        }
        Some((id.clone(), profile))
    } else {
        None
    };
    let (all_profiles, unreadable_profiles) =
        load_all_profiles(lib, model, below, true, preloaded)?;
    let mut names = BTreeMap::new();
    let mut checks = IdentityChecks {
        unreadable_profiles,
        ..IdentityChecks::default()
    };
    if all_profiles.is_empty() {
        return Ok(checks);
    }
    let mut inputs = match only_person {
        Some(id) => index.identity_check_evidence_for_person(id, pending)?,
        None => index.identity_check_evidence(pending)?,
    };
    for id in pending {
        match files.find(id) {
            Ok((_, meeting)) => inputs.extend(
                meeting
                    .speakers
                    .iter()
                    .filter_map(|speaker| CheckEvidence::of(meeting, speaker))
                    .filter(|ev| only_person.is_none_or(|p| &ev.person == p)),
            ),
            Err(Error::NotFound(_)) => {}
            Err(_) => checks.unreadable_meetings += 1,
        }
    }
    let mut speaker_rejections = BTreeMap::new();
    for evidence in inputs.into_iter().filter(|input| input.matches(config)) {
        record_speaker_rejections(&mut speaker_rejections, &evidence);
        if let Some(profile) = all_profiles.get(&evidence.person) {
            let before_alerts = checks.alerts.len();
            let before_kept = checks.kept.len();
            let mut legacy_refresh = |legacy: &CheckEvidence| match files.find(&legacy.meeting) {
                Ok((_, meeting)) => Some(
                    meeting
                        .speaker(legacy.speaker)
                        .and_then(|speaker| CheckEvidence::of(meeting, speaker)),
                ),
                Err(Error::NotFound(_)) => Some(None),
                Err(_) => None,
            };
            compare(
                lib,
                &evidence,
                profile,
                &all_profiles,
                &mut names,
                config,
                Some(&mut legacy_refresh),
                &mut checks,
            )?;
            if include_clips {
                let target = if checks.alerts.len() > before_alerts {
                    checks.alerts.get_mut(before_alerts)
                } else if checks.kept.len() > before_kept {
                    checks.kept.get_mut(before_kept)
                } else {
                    None
                };
                if let Some(alert) = target
                    && let Ok((_, meeting)) = files.find(&evidence.meeting)
                    && let Some(speaker) = meeting.speaker(evidence.speaker)
                    && let Some(current) = CheckEvidence::of(meeting, speaker)
                    && current.person == evidence.person
                    && current.namespace == evidence.namespace
                    && current.centroid == evidence.centroid
                {
                    record_speaker_rejections(&mut speaker_rejections, &current);
                    alert.occurrence_sample = occurrence_sample(meeting, speaker);
                }
            }
        }
    }
    let target_people: Vec<PersonId> = match only_person {
        Some(id) => vec![id.clone()],
        None => all_profiles.keys().cloned().collect(),
    };
    collect_sample_outliers(
        lib,
        &target_people,
        &all_profiles,
        &speaker_rejections,
        &mut names,
        config,
        |id| {
            if !include_clips {
                return None;
            }
            if !pending.contains(id)
                && let Ok(title) = index.meeting_title(id)
            {
                return title;
            }
            files
                .find(id)
                .ok()
                .and_then(|(_, meeting)| meeting.title.clone())
        },
        &mut checks,
    )?;
    finish_checks(&mut checks);
    Ok(checks)
}

pub(super) fn indexed_checks(
    lib: &Library,
    index: &Index,
    config: &Config,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
    include_clips: bool,
) -> Result<IdentityChecks> {
    run_indexed_checks(lib, index, config, None, pending, files, include_clips)
}

/// Fast person-scoped check for People navigation: returns immediately when the
/// person has no usable confirmed voice samples, and uses the SQLite index plus
/// stamp-validated voiceprint cache when the index is ready, falling back to
/// [`identity_checks`] otherwise.
pub fn identity_checks_for_person_indexed(
    lib: &Library,
    person: &PersonId,
    config: &Config,
) -> Result<IdentityChecks> {
    let model = &config.profile.speaker_embedding;
    let below = config.identity_checks.similarity_floor;
    let _ = lib.load_person(person)?;
    let profile = load_profile_cached(lib, person, model, below)?;
    if profile.data.samples.is_empty() {
        return Ok(IdentityChecks::default());
    }
    let index = match Index::open_readonly(lib.root()) {
        Ok(index) if index.review_evidence_ready()? => Some(index),
        _ => None,
    };
    if let Some(index) = index {
        let pending = Index::pending_review_meetings(lib.root())?;
        let mut files = ReviewFiles::new(lib);
        run_indexed_checks(
            lib,
            &index,
            config,
            Some(person),
            &pending,
            &mut files,
            true,
        )
    } else {
        identity_checks(lib, Some(person), config)
    }
}

fn finish_checks(checks: &mut IdentityChecks) {
    let sort_alerts = |list: &mut Vec<IdentityAlert>| {
        list.sort_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| a.decision.meeting_id.cmp(&b.decision.meeting_id))
                .then_with(|| a.decision.speaker_id.cmp(&b.decision.speaker_id))
        });
    };
    let sort_outliers = |list: &mut Vec<SampleOutlier>| {
        list.sort_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| a.person_id.cmp(&b.person_id))
                .then_with(|| a.sample_id.cmp(&b.sample_id))
        });
    };
    sort_alerts(&mut checks.alerts);
    sort_alerts(&mut checks.kept);
    sort_outliers(&mut checks.sample_outliers);
    sort_outliers(&mut checks.kept_sample_outliers);
    checks.groups = group_checks(&checks.alerts, &checks.kept, &checks.sample_outliers);
}

/// Check the current canonical confirmations and confirmed voice samples. New
/// samples can change a result in either direction, including for meetings
/// already reviewed.
pub fn identity_checks(
    lib: &Library,
    person: Option<&PersonId>,
    config: &Config,
) -> Result<IdentityChecks> {
    let model = &config.profile.speaker_embedding;
    let below = config.identity_checks.similarity_floor;
    let preloaded = if let Some(id) = person {
        let profile = load_profile(lib, id, model, below)?;
        if profile.data.samples.is_empty() {
            return Ok(IdentityChecks::default());
        }
        Some((id.clone(), profile))
    } else {
        None
    };
    let (all_profiles, unreadable_profiles) =
        load_all_profiles(lib, model, below, false, preloaded)?;
    let mut names = BTreeMap::new();
    let target_people: Vec<PersonId> = match person {
        Some(id) => all_profiles
            .contains_key(id)
            .then(|| id.clone())
            .into_iter()
            .collect(),
        None => all_profiles.keys().cloned().collect(),
    };
    let target_set: BTreeSet<&PersonId> = target_people.iter().collect();
    let mut checks = IdentityChecks {
        unreadable_profiles,
        ..IdentityChecks::default()
    };
    if target_people.is_empty() {
        return Ok(checks);
    }
    let mut meeting_titles: BTreeMap<MeetingId, Option<String>> = BTreeMap::new();
    let mut speaker_rejections = BTreeMap::new();
    for dir in lib.list_meeting_dirs()? {
        let Ok(meeting) = lib.load_meeting_at(&dir) else {
            checks.unreadable_meetings += 1;
            continue;
        };
        meeting_titles.insert(meeting.id.clone(), meeting.title.clone());
        for speaker in &meeting.speakers {
            if let Some(input) = CheckEvidence::of(&meeting, speaker)
                && target_set.contains(&input.person)
                && let Some(profile) = all_profiles.get(&input.person)
            {
                record_speaker_rejections(&mut speaker_rejections, &input);
                let before_alerts = checks.alerts.len();
                let before_kept = checks.kept.len();
                compare(
                    lib,
                    &input,
                    profile,
                    &all_profiles,
                    &mut names,
                    config,
                    None,
                    &mut checks,
                )?;
                if let Some(alert) = checks.alerts.get_mut(before_alerts) {
                    alert.occurrence_sample = occurrence_sample(&meeting, speaker);
                } else if let Some(alert) = checks.kept.get_mut(before_kept) {
                    alert.occurrence_sample = occurrence_sample(&meeting, speaker);
                }
            }
        }
    }
    collect_sample_outliers(
        lib,
        &target_people,
        &all_profiles,
        &speaker_rejections,
        &mut names,
        config,
        |id| meeting_titles.get(id).cloned().flatten(),
        &mut checks,
    )?;
    finish_checks(&mut checks);
    Ok(checks)
}

/// Keep a reviewed name for these exact inputs. The library lock fences
/// refreshing the evidence and recording the decision.
pub fn keep_identification(
    tx: &mut WriteTx<'_>,
    decision: &IdentityCheckDecision,
    config: &Config,
) -> Result<()> {
    let lib = tx.library().clone();
    super::check_profile_write(&lib, &decision.person_id)?;
    let meeting = lib.load_meeting(&decision.meeting_id)?;
    let model = &config.profile.speaker_embedding;
    let below = config.identity_checks.similarity_floor;
    let profile = load_profile(&lib, &decision.person_id, model, below)?;
    let mut kept_map = (*profile.kept).clone();
    let key = key(&decision.meeting_id, decision.speaker_id, model);
    let kept = kept_map.remove(&key);
    let profile_without_key = Profile {
        data: Arc::clone(&profile.data),
        kept: Arc::new(kept_map.clone()),
    };
    let (all_profiles, _) = load_all_profiles(
        &lib,
        model,
        below,
        false,
        Some((
            decision.person_id.clone(),
            Profile {
                data: Arc::clone(&profile.data),
                kept: Arc::clone(&profile.kept),
            },
        )),
    )?;
    let mut names = BTreeMap::new();
    let mut checks = IdentityChecks::default();
    if let Some(input) = meeting
        .speaker(decision.speaker_id)
        .and_then(|speaker| CheckEvidence::of(&meeting, speaker))
        .filter(|input| input.person == decision.person_id)
    {
        compare(
            &lib,
            &input,
            &profile_without_key,
            &all_profiles,
            &mut names,
            config,
            None,
            &mut checks,
        )?;
    }
    if !checks
        .alerts
        .iter()
        .any(|alert| alert.decision == *decision)
    {
        return Err(Error::InvalidInput(
            "The identification or its voice evidence changed. Check it again.".into(),
        ));
    }
    if kept.as_ref() == Some(&decision.revision) {
        return Ok(());
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, &decision.person_id)?;
    }
    kept_map.insert(key, decision.revision.clone());
    write_kept(tx, &decision.person_id, &kept_map)
}

/// Keep a flagged voice sample outlier for these exact inputs so it no longer
/// prompts for double-checking until voice evidence or a closer match changes.
pub fn keep_sample_outlier(
    tx: &mut WriteTx<'_>,
    decision: &SampleOutlierDecision,
    config: &Config,
) -> Result<()> {
    let lib = tx.library().clone();
    super::check_profile_write(&lib, &decision.person_id)?;
    let model = &config.profile.speaker_embedding;
    let below = config.identity_checks.similarity_floor;
    let profile = load_profile(&lib, &decision.person_id, model, below)?;
    let Some((print, vector)) = profile
        .data
        .samples
        .iter()
        .find(|(print, _)| print.id == decision.sample_id)
    else {
        return Err(Error::InvalidInput(
            "The voice sample or its evidence changed. Check it again.".into(),
        ));
    };
    let mut kept_map = (*profile.kept).clone();
    let skey = sample_key(&decision.sample_id, model);
    let previous_kept = kept_map.remove(&skey);
    let profile_without_key = Profile {
        data: Arc::clone(&profile.data),
        kept: Arc::new(kept_map.clone()),
    };
    let (all_profiles, _) = load_all_profiles(
        &lib,
        model,
        below,
        false,
        Some((
            decision.person_id.clone(),
            Profile {
                data: Arc::clone(&profile.data),
                kept: Arc::clone(&profile.kept),
            },
        )),
    )?;
    let rejected: Vec<PersonId> = print
        .source
        .meeting_id
        .as_ref()
        .zip(print.source.speaker_id)
        .and_then(|(mid, sid)| {
            let meeting = lib.load_meeting(mid).ok()?;
            let speaker = meeting.speaker(sid)?;
            CheckEvidence::of(&meeting, speaker)
                .filter(|ev| ev.person == decision.person_id)
                .map(|ev| ev.rejected)
        })
        .unwrap_or_default();
    let mut names = BTreeMap::new();
    let current = evaluate_sample_outlier(
        &lib,
        &decision.person_id,
        print,
        vector,
        &profile_without_key,
        &all_profiles,
        &rejected,
        &mut names,
        config,
        &mut |_| None,
    )?;
    if !current.is_some_and(|(outlier, _)| outlier.revision == decision.revision) {
        return Err(Error::InvalidInput(
            "The voice sample or its evidence changed. Check it again.".into(),
        ));
    }
    if previous_kept.as_ref() == Some(&decision.revision) {
        return Ok(());
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, &decision.person_id)?;
    }
    kept_map.insert(skey, decision.revision.clone());
    write_kept(tx, &decision.person_id, &kept_map)
}

/// Reopen one kept identification (when `meeting_id` and `speaker_id` are
/// given) or all kept identifications and kept sample outliers for `person_id`
/// on `model` (when both are `None`). Returns the number of kept decisions cleared.
pub fn reopen_identification(
    tx: &mut WriteTx<'_>,
    person_id: &PersonId,
    meeting_id: Option<&MeetingId>,
    speaker_id: Option<SpeakerId>,
    model: &str,
) -> Result<usize> {
    let lib = tx.library().clone();
    super::check_profile_write(&lib, person_id)?;
    // Verify the profile exists.
    let _ = lib.load_person(person_id)?;
    let mut kept = read_kept(&lib, person_id)?;
    let before = kept.len();
    match (meeting_id, speaker_id) {
        (Some(meeting_id), Some(speaker_id)) => {
            kept.remove(&key(meeting_id, speaker_id, model));
        }
        (None, None) => {
            let suffix = format!("/{model}");
            kept.retain(|k, _| !k.ends_with(&suffix));
        }
        _ => {
            return Err(Error::InvalidInput(
                "give both meeting_id and speaker_id, or omit both to reopen all".into(),
            ));
        }
    }
    let removed = before.saturating_sub(kept.len());
    if removed == 0 {
        return Ok(0);
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person_id)?;
    }
    write_kept(tx, person_id, &kept)?;
    Ok(removed)
}

/// Reopen one kept voice-sample outlier for `person_id` on `model`.
/// Returns `1` if cleared or `0` if it was not kept.
pub fn reopen_sample_outlier(
    tx: &mut WriteTx<'_>,
    person_id: &PersonId,
    sample_id: &str,
    model: &str,
) -> Result<usize> {
    let lib = tx.library().clone();
    super::check_profile_write(&lib, person_id)?;
    let _ = lib.load_person(person_id)?;
    let mut kept = read_kept(&lib, person_id)?;
    let removed = usize::from(kept.remove(&sample_key(sample_id, model)).is_some());
    if removed == 0 {
        return Ok(0);
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person_id)?;
    }
    write_kept(tx, person_id, &kept)?;
    Ok(removed)
}

/// Whether `print` is a weak automatic sample still backed by an automatic
/// speaker assignment in `meeting` (so `sync_weak_samples` would recreate it).
pub fn is_live_auto_sample_in_meeting(
    meeting: &Meeting,
    person_id: &PersonId,
    print: &Voiceprint,
) -> Result<bool> {
    if print.strength != Strength::Weak || print.source.kind != VoiceprintKind::Auto {
        return Ok(false);
    }
    if print.source.meeting_id.as_ref() != Some(&meeting.id) {
        return Ok(false);
    }
    for speaker in super::effective_speakers(meeting) {
        if speaker.assignment == Assignment::Auto
            && speaker.person_id.as_ref() == Some(person_id)
            && super::weak_sample(meeting, speaker.id, person_id)?
                .is_some_and(|weak| weak.id == print.id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `print` is a live weak automatic sample whose meeting still auto-names
/// that speaker as `person_id`.
pub fn is_live_auto_sample(
    lib: &Library,
    person_id: &PersonId,
    print: &Voiceprint,
) -> Result<bool> {
    if print.strength != Strength::Weak || print.source.kind != VoiceprintKind::Auto {
        return Ok(false);
    }
    let Some(meeting_id) = &print.source.meeting_id else {
        return Ok(false);
    };
    let meeting = match lib.load_meeting(meeting_id) {
        Ok(meeting) => meeting,
        Err(Error::NotFound(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    is_live_auto_sample_in_meeting(&meeting, person_id, print)
}

/// Remove a single stored voice sample from `person_id` by sample ID and
/// request background reevaluation for its embedding model.
///
/// Refuses to remove a live unconfirmed `auto` sample whose meeting speaker is
/// still automatically named as `person_id` (reconciliation would recreate it;
/// reject the automatic name in that meeting instead). Removing an enrollment
/// sample keeps its underlying `enrollment/<sha>.wav` file on disk so session
/// Undo can restore playable audio and other models can still reference it;
/// `Forget voice` deletes enrollment audio via the provenance ledger.
pub fn remove_voice_sample(
    tx: &mut WriteTx<'_>,
    person_id: &PersonId,
    sample_id: &str,
) -> Result<RemoveSampleOutcome> {
    let lib = tx.library().clone();
    super::check_profile_write(&lib, person_id)?;
    let _ = lib.load_person(person_id)?;
    let mut vps = lib.load_voiceprints(person_id)?;
    validate_voiceprints_owner(person_id, &vps)?;
    let Some(pos) = vps.embeddings.iter().position(|e| e.id == sample_id) else {
        return Err(Error::NotFound(format!("voice sample {sample_id}")));
    };
    if is_live_auto_sample(&lib, person_id, &vps.embeddings[pos])? {
        let meeting = vps.embeddings[pos]
            .source
            .meeting_id
            .as_ref()
            .map(MeetingId::as_str)
            .unwrap_or("its meeting");
        return Err(Error::InvalidInput(format!(
            "This unconfirmed sample comes from an automatic name in {meeting}; reject that speaker in the meeting instead."
        )));
    }
    let removed = vps.embeddings.remove(pos);
    let mut kept = read_kept(&lib, person_id)?;
    let sample_ids = BTreeSet::from([removed.id.clone()]);
    let kept_before = kept.len();
    kept.retain(|k, _| !sample_key_matches(k, &sample_ids));
    let kept_changed = kept.len() != kept_before;

    let learning = learning::request(tx, &removed.model, removed.source.meeting_id.as_ref())?;
    tx.save_voiceprints(&vps)?;
    if kept_changed {
        write_kept(tx, person_id, &kept)?;
    }
    Ok(RemoveSampleOutcome {
        person_id: person_id.clone(),
        sample_id: removed.id,
        model: removed.model,
        kind: removed.source.kind,
        strength: removed.strength,
        learning,
    })
}
