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
    Clip, ReviewFiles, SpeakerFence, effective_rejections, identity_review::review_revision,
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
    /// Where `reference_sample` plays ([`super::clip_of_sample`]).
    #[serde(skip)]
    pub reference_clip: Option<Clip>,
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
    /// Where `source` plays ([`super::clip_of_sample`]).
    #[serde(skip)]
    pub source_clip: Option<Clip>,
    pub score: f32,
    pub similarity_floor: f32,
    pub reference_recordings: usize,
    pub recordings_below_floor: usize,
    pub reference_sample: VoiceprintSource,
    /// Where `reference_sample` plays ([`super::clip_of_sample`]).
    #[serde(skip)]
    pub reference_clip: Option<Clip>,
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
pub struct RemoveSamplePreview {
    pub preview: bool,
    pub person_id: PersonId,
    pub sample_id: String,
    pub model: String,
    pub kind: VoiceprintKind,
    pub strength: Strength,
    /// The same audio kept for other voice models, removed with it.
    pub copies: usize,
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

/// Stored kept-check entry in `identity-checks.json`.
///
/// Entries without a closer-person hint serialize as plain revision strings
/// (matching v0.4.0); entries kept while a closer person was shown store the
/// base revision and closer person ID separately so the check stays kept if the
/// closer-person signal later weakens or disappears, while reopening if a new
/// or different closer person appears.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum KeptValue {
    Legacy(String),
    Detailed {
        revision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        closer_person_id: Option<PersonId>,
    },
}

impl KeptValue {
    fn from_parts(base_revision: String, closer_person_id: Option<PersonId>) -> Self {
        match closer_person_id {
            None => Self::Legacy(base_revision),
            Some(id) => Self::Detailed {
                revision: base_revision,
                closer_person_id: Some(id),
            },
        }
    }

    fn matches(&self, base_revision: &str, current_closer: Option<&PersonId>) -> bool {
        let (kept_base, kept_closer) = match self {
            Self::Legacy(rev) => (rev.as_str(), None),
            Self::Detailed {
                revision,
                closer_person_id,
            } => (revision.as_str(), closer_person_id.as_ref()),
        };
        if kept_base != base_revision {
            return false;
        }
        match current_closer {
            None => true,
            Some(closer) => kept_closer == Some(closer),
        }
    }
}

pub(super) type Kept = BTreeMap<String, KeptValue>;

type RejectionKey = (PersonId, MeetingId, String, SpeakerId);

struct Profile {
    name: Option<Arc<str>>,
    data: Arc<CachedIdentityProfile>,
    kept: Arc<Kept>,
    kept_unreadable: bool,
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

/// Reads `identity-checks.json`, logging and returning `None` if it is corrupt
/// so unrelated speaker writes and Undo capture are never blocked.
pub(super) fn read_kept_or_warn(lib: &Library, person: &PersonId) -> Option<Kept> {
    match read_kept(lib, person) {
        Ok(kept) => Some(kept),
        Err(error) => {
            tracing::warn!(
                person = %person,
                code = error.code(),
                "identity-checks.json could not be read; skipping kept-check update"
            );
            None
        }
    }
}

pub(super) fn write_kept(tx: &WriteTx<'_>, person: &PersonId, kept: &Kept) -> Result<()> {
    if kept.is_empty() {
        forget_identity_checks(tx, person)
    } else {
        let path = kept_path(tx.library(), person);
        let bytes = fsutil::json_bytes(&path, kept)?;
        tx.before_merge_write(person, KEPT_FILE, Some(&bytes))?;
        fsutil::write_atomic(&path, &bytes)
    }
}

pub(super) fn forget_identity_checks(tx: &WriteTx<'_>, person: &PersonId) -> Result<()> {
    let path = kept_path(tx.library(), person);
    tx.before_merge_write(person, KEPT_FILE, None)?;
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
    let Some(mut kept) = read_kept_or_warn(&lib, person) else {
        return Ok(false);
    };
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
    let Some(mut kept) = read_kept_or_warn(&lib, person) else {
        return Ok(false);
    };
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

pub(super) fn rename_sample_kept_checks(
    tx: &mut WriteTx<'_>,
    person: &PersonId,
    renames: &[(String, String)],
) -> Result<bool> {
    if renames.is_empty() {
        return Ok(false);
    }
    let lib = tx.library().clone();
    let Some(mut kept) = read_kept_or_warn(&lib, person) else {
        return Ok(false);
    };
    if !rename_kept_keys(&mut kept, renames) {
        return Ok(false);
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person)?;
    }
    write_kept(tx, person, &kept)?;
    Ok(true)
}

pub(super) fn rename_kept_keys(kept: &mut Kept, renames: &[(String, String)]) -> bool {
    let mut updated = Vec::new();
    for (old_id, new_id) in renames {
        if old_id == new_id {
            continue;
        }
        let keys: Vec<String> = kept
            .keys()
            .filter(|k| parse_sample_key(k).is_some_and(|(sid, _)| sid == old_id))
            .cloned()
            .collect();
        for key in keys {
            if let Some((_, model)) = parse_sample_key(&key) {
                let new_key = sample_key(new_id, model);
                if let Some(val) = kept.remove(&key) {
                    updated.push((new_key, val));
                }
            }
        }
    }
    if updated.is_empty() {
        return false;
    }
    kept.extend(updated);
    true
}

fn parse_sample_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix(SAMPLE_KEY_PREFIX)?;
    rest.split_once('/')
}

fn parse_alert_key(key: &str) -> Option<(&str, &str, &str)> {
    if key.starts_with(SAMPLE_KEY_PREFIX) {
        return None;
    }
    let (meeting, rest) = key.split_once('/')?;
    let (speaker, model) = rest.split_once('/')?;
    Some((meeting, speaker, model))
}

pub(super) fn sample_key_matches(key: &str, sample_ids: &BTreeSet<String>) -> bool {
    parse_sample_key(key).is_some_and(|(sample_id, _)| sample_ids.contains(sample_id))
}

fn build_cached_profile(
    person: &PersonId,
    model: &str,
    below: Option<f32>,
    prints: &Voiceprints,
) -> Result<CachedIdentityProfile> {
    super::validate_voiceprints_owner(person, prints)?;
    let mut samples = Vec::new();
    for print in &prints.embeddings {
        if print.model == model
            && print.strength == Strength::Confirmed
            && (print.source.meeting_id.is_some()
                || (print.source.kind == VoiceprintKind::Enrollment
                    && print.source.sha256.is_some()))
            && let Some(vector) = identity::usable_vector(&print.vector_b64, print.dim)?
            && let Some((vector, norm)) = identity::vector_with_norm(vector)
        {
            samples.push((print.clone(), vector, norm));
        }
    }
    samples.sort_by(|(a, _, _), (b, _, _)| a.id.cmp(&b.id));
    let low_self_samples = match below {
        Some(below) => compute_low_self_samples(&samples, below),
        None => Vec::new(),
    };
    Ok(CachedIdentityProfile {
        samples,
        low_self_samples,
    })
}

fn compute_low_self_samples(samples: &[(Voiceprint, Vec<f32>, f64)], below: f32) -> Vec<usize> {
    let mut low = Vec::new();
    for (index, (print, vector, norm)) in samples.iter().enumerate() {
        let sample_id = print.id.as_str();
        let sample_meeting = print.source.meeting_id.as_ref();
        let sample_sha = print.source.sha256.as_deref();
        let independent = |other: &Voiceprint| {
            other.id != sample_id
                && !(sample_meeting.is_some() && other.source.meeting_id.as_ref() == sample_meeting)
                && !(sample_sha.is_some() && other.source.sha256.as_deref() == sample_sha)
        };
        if let Some(self_stats) = score_against_samples(vector, *norm, samples, below, &independent)
            && self_stats.score < below
        {
            low.push(index);
        }
    }
    low
}

fn load_kept_state(
    load_kept: bool,
    allow_unreadable_kept: bool,
    read: impl FnOnce() -> Result<Arc<Kept>>,
) -> Result<(Arc<Kept>, bool)> {
    if !load_kept {
        return Ok((Arc::new(Kept::new()), false));
    }
    match read() {
        Ok(kept) => Ok((kept, false)),
        Err(_) if allow_unreadable_kept => Ok((Arc::new(Kept::new()), true)),
        Err(error) => Err(error),
    }
}

fn load_profile(
    lib: &Library,
    person: &PersonId,
    model: &str,
    below: Option<f32>,
    load_name: bool,
    load_kept: bool,
    allow_unreadable_kept: bool,
) -> Result<Profile> {
    let name = if load_name {
        let loaded = lib.load_person(person)?;
        Some(Arc::from(super::review_person_name(&loaded)))
    } else {
        None
    };
    let prints = lib.load_voiceprints(person)?;
    let data = Arc::new(build_cached_profile(person, model, below, &prints)?);
    let (kept, kept_unreadable) = load_kept_state(load_kept, allow_unreadable_kept, || {
        Ok(Arc::new(read_kept(lib, person)?))
    })?;
    Ok(Profile {
        name,
        data,
        kept,
        kept_unreadable,
    })
}

fn load_profile_cached(
    lib: &Library,
    person: &PersonId,
    model: &str,
    below: Option<f32>,
    load_kept: bool,
    allow_unreadable_kept: bool,
) -> Result<Profile> {
    let data =
        super::review_voice_files::read_identity_profile(lib, person, model, below, |prints| {
            build_cached_profile(person, model, below, prints)
        })?;
    let (kept, kept_unreadable) = load_kept_state(load_kept, allow_unreadable_kept, || {
        super::review_voice_files::read_kept(lib, person)
    })?;
    Ok(Profile {
        name: None,
        data,
        kept,
        kept_unreadable,
    })
}

/// Lazily resolves a profile's display name for alerts or closer-person
/// candidates without forcing eager `person.md` reads on healthy scans.
/// A corrupt `person.md` on an unrelated profile is recorded once in
/// `unreadable_profiles` and skipped instead of aborting the check.
fn resolve_person_name(
    lib: &Library,
    id: &PersonId,
    profile: &Profile,
    names: &mut BTreeMap<PersonId, Option<String>>,
    unreadable_profiles: &mut BTreeSet<PersonId>,
) -> Option<String> {
    if let Some(name) = &profile.name {
        return Some(name.to_string());
    }
    if let Some(cached) = names.get(id) {
        return cached.clone();
    }
    let loaded = match super::review_voice_files::read_person_name(lib, id) {
        Ok(name) => Some(name.to_string()),
        Err(Error::NotFound(_)) => None,
        Err(_) => {
            unreadable_profiles.insert(id.clone());
            None
        }
    };
    names.insert(id.clone(), loaded.clone());
    loaded
}

pub(super) fn active_person_ids(lib: &Library) -> Result<Vec<PersonId>> {
    let ids = crate::lifecycle::person_ids(lib)?;
    Ok(ids
        .into_iter()
        .filter(|id| lib.person_dir(id).join(crate::paths::PERSON_MD).is_file())
        .collect())
}

fn key(meeting: &MeetingId, speaker: SpeakerId, model: &str) -> String {
    format!("{meeting}/{speaker}/{model}")
}

fn sample_key(sample_id: &str, model: &str) -> String {
    format!("{SAMPLE_KEY_PREFIX}{sample_id}/{model}")
}

/// How a kept doubt of [`super::check_saved_voices`] is saved.
pub(super) fn saved_voice_entry(print: &Voiceprint, revision: &str) -> (String, KeptValue) {
    let key = sample_key(&print.id, &saved_voice_scope(&print.model));
    (key, KeptValue::Legacy(revision.to_owned()))
}

/// Takes the place of the model in the key of a kept sample.
fn saved_voice_scope(model: &str) -> String {
    format!("saved-voice/{model}")
}

/// Why a decision on a sample is refused when its doubt is no longer the one
/// shown.
pub const SAMPLE_CHANGED: &str = "The voice sample or its evidence changed. Check it again.";

pub(super) fn sample_changed() -> Error {
    Error::InvalidInput(SAMPLE_CHANGED.into())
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

    /// Whether `print` comes from another recording.
    fn is_independent(&self, print: &Voiceprint) -> bool {
        let digest = print.source.sha256.as_deref();
        print.source.meeting_id.as_ref() != Some(&self.meeting)
            && !(digest.is_some()
                && (digest == self.recording_sha256.as_deref()
                    || digest == self.source_sha256.as_deref()))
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
    query_norm: f64,
    samples: &'a [(Voiceprint, Vec<f32>, f64)],
    below: f32,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Option<MatchStats<'a>> {
    let comparisons: Vec<_> = samples
        .iter()
        .filter(|(print, sample, _)| sample.len() == vector.len() && independent(print))
        .map(|(print, sample, sample_norm)| {
            (
                print,
                identity::cosine_with_norms(vector, query_norm, sample, *sample_norm),
            )
        })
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
    query_norm: f64,
    profile: &'a Profile,
    below: f32,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Option<MatchStats<'a>> {
    score_against_samples(
        vector,
        query_norm,
        &profile.data.samples,
        below,
        independent,
    )
}

/// Exact zero-allocation upper-bound check for [`find_closer_person`]: the
/// recording-level upper median equals some eligible sample's score, so if no
/// eligible sample reaches both `min_score` and `self_score + margin`, the
/// profile cannot qualify and we skip building `Vec`/`BTreeMap` structures.
fn profile_can_beat(
    vector: &[f32],
    query_norm: f64,
    profile: &Profile,
    min_score: f32,
    self_score: f32,
    margin: f32,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> bool {
    profile
        .data
        .samples
        .iter()
        .any(|(print, sample, sample_norm)| {
            if sample.len() != vector.len() || !independent(print) {
                return false;
            }
            let score = identity::cosine_with_norms(vector, query_norm, sample, *sample_norm);
            score >= min_score && score - self_score >= margin
        })
}

fn closer_thresholds(config: &Config) -> (f32, f32, f32) {
    let below = config.identity_checks.similarity_floor;
    let thresholds = config.thresholds(&config.profile.speaker_embedding);
    let suggest = thresholds
        .and_then(|t| t.suggest)
        .filter(|s| s.is_finite() && *s >= -1.0);
    let auto_name = thresholds
        .and_then(|t| t.auto_name)
        .filter(|s| s.is_finite() && *s >= -1.0);
    let margin = thresholds
        .and_then(|t| t.margin)
        .filter(|m| m.is_finite() && *m >= 0.0)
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
    query_norm: f64,
    subject: (&PersonId, f32),
    rejected: &[PersonId],
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    unreadable_profiles: &mut BTreeSet<PersonId>,
    config: &Config,
    min_score: f32,
    min_recordings: usize,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Option<CloserPerson> {
    let (self_id, self_score) = subject;
    let below = config.identity_checks.similarity_floor;
    let (_, _, margin) = closer_thresholds(config);
    let mut candidates: Vec<(&PersonId, &Profile, f32, usize, VoiceprintSource)> = Vec::new();
    for (other_id, other_profile) in all_profiles {
        if other_id == self_id || rejected.contains(other_id) {
            continue;
        }
        if !profile_can_beat(
            vector,
            query_norm,
            other_profile,
            min_score,
            self_score,
            margin,
            independent,
        ) {
            continue;
        }
        let Some(stats) =
            score_against_profile(vector, query_norm, other_profile, below, independent)
        else {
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
            other_profile,
            stats.score,
            stats.reference_recordings,
            stats.reference.source.clone(),
        ));
    }
    candidates.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(b.0)));
    for (other_id, other_profile, score, reference_recordings, reference_sample) in candidates {
        if let Some(other_name) =
            resolve_person_name(lib, other_id, other_profile, names, unreadable_profiles)
        {
            return Some(CloserPerson {
                person_id: other_id.clone(),
                person_name: other_name,
                score,
                reference_recordings,
                reference_sample,
            });
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn find_qualifying_closer(
    lib: &Library,
    vector: &[f32],
    query_norm: f64,
    subject: (&PersonId, f32),
    self_recordings: usize,
    rejected: &[PersonId],
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    unreadable_profiles: &mut BTreeSet<PersonId>,
    config: &Config,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> (bool, Option<CloserPerson>) {
    let (closer_floor, strong_floor, _) = closer_thresholds(config);
    if self_recordings >= MIN_REFERENCE_RECORDINGS {
        let closer = find_closer_person(
            lib,
            vector,
            query_norm,
            subject,
            rejected,
            all_profiles,
            names,
            unreadable_profiles,
            config,
            closer_floor,
            1,
            independent,
        );
        (true, closer)
    } else {
        // Require a strong closer candidate with >= MIN_STRONG_CLOSER_RECORDINGS
        // so a single-recording match never hides an independently backed one.
        let closer = find_closer_person(
            lib,
            vector,
            query_norm,
            subject,
            rejected,
            all_profiles,
            names,
            unreadable_profiles,
            config,
            strong_floor,
            MIN_STRONG_CLOSER_RECORDINGS,
            independent,
        );
        (closer.is_some(), closer)
    }
}

fn alert_revisions(
    input: &CheckEvidence,
    below: f32,
    evidence: &[(&String, &String, &VoiceprintSource)],
    closer_person: Option<&CloserPerson>,
) -> Result<(String, String)> {
    // Keep the exact 9-tuple input from v0.4.0 for the base revision (and for
    // the wire revision when no closer person is present) so previously kept
    // identifications remain valid across upgrades.
    let base = review_revision(&(
        &input.meeting,
        &input.namespace,
        &input.recording_sha256,
        input.speaker,
        &input.person,
        &input.centroid,
        &input.group,
        below,
        evidence,
    ))?;
    let wire = match closer_person {
        None => base.clone(),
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
        ))?,
    };
    Ok((base, wire))
}

fn sample_outlier_revisions(
    person_id: &PersonId,
    print: &Voiceprint,
    below: f32,
    evidence: &[(&String, &String, &VoiceprintSource)],
    closer_person: Option<&CloserPerson>,
) -> Result<(String, String)> {
    let base = review_revision(&(
        person_id,
        &print.id,
        &print.model,
        &print.vector_b64,
        &print.source,
        below,
        evidence,
    ))?;
    let wire = match closer_person {
        None => base.clone(),
        Some(closer) => review_revision(&(
            person_id,
            &print.id,
            &print.model,
            &print.vector_b64,
            &print.source,
            below,
            evidence,
            &closer.person_id,
        ))?,
    };
    Ok((base, wire))
}

type LegacyEvidenceRefresher<'a> =
    &'a mut dyn FnMut(&CheckEvidence) -> Option<Option<CheckEvidence>>;

/// How a confirmed speaker scores against its own person's samples, with its
/// vector and norm.
fn own_score<'a>(
    input: &CheckEvidence,
    profile: &'a Profile,
    config: &Config,
) -> Result<Option<(Vec<f32>, f64, MatchStats<'a>)>> {
    // Only the kept speaker's own speech backs its centroid.
    if !input.matches(config) {
        return Ok(None);
    }
    let Some((vector, query_norm)) =
        identity::usable_vector(&input.centroid.vector_b64, input.centroid.dim)?
            .and_then(identity::vector_with_norm)
    else {
        return Ok(None);
    };
    let below = config.identity_checks.similarity_floor;
    let independent = |print: &Voiceprint| input.is_independent(print);
    let stats = score_against_profile(&vector, query_norm, profile, below, &independent);
    Ok(stats.map(|stats| (vector, query_norm, stats)))
}

/// Evaluates one confirmed speaker against `profile` and `all_profiles`.
/// Returns `Ok(Some((alert, base_revision)))` when an alert triggers.
#[allow(clippy::too_many_arguments)]
fn evaluate_alert(
    lib: &Library,
    input: &CheckEvidence,
    profile: &Profile,
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    unreadable_profiles: &mut BTreeSet<PersonId>,
    config: &Config,
    refresh_legacy: Option<LegacyEvidenceRefresher<'_>>,
    compared: &mut usize,
    unreadable_meetings: &mut BTreeSet<MeetingId>,
) -> Result<Option<(IdentityAlert, String)>> {
    let below = config.identity_checks.similarity_floor;
    let independent = |print: &Voiceprint| input.is_independent(print);
    let Some((vector, query_norm, self_stats)) = own_score(input, profile, config)? else {
        return Ok(None);
    };
    if self_stats.score >= below {
        if self_stats.reference_recordings >= MIN_REFERENCE_RECORDINGS {
            *compared += 1;
        }
        return Ok(None);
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
                    return Ok(None);
                }
                refreshed = fresh;
                &refreshed
            }
            Some(None) => return Ok(None),
            None => {
                unreadable_meetings.insert(input.meeting.clone());
                return Ok(None);
            }
        }
    } else {
        input
    };
    let (triggered, closer_person) = find_qualifying_closer(
        lib,
        &vector,
        query_norm,
        (&input.person, self_stats.score),
        self_stats.reference_recordings,
        &input.rejected,
        all_profiles,
        names,
        unreadable_profiles,
        config,
        &independent,
    );
    if !triggered {
        return Ok(None);
    }
    let Some(person_name) =
        resolve_person_name(lib, &input.person, profile, names, unreadable_profiles)
    else {
        return Ok(None);
    };
    *compared += 1;
    let evidence: Vec<_> = self_stats
        .comparisons
        .iter()
        .map(|(print, _)| (&print.id, &print.vector_b64, &print.source))
        .collect();
    let (base_revision, revision) =
        alert_revisions(input, below, &evidence, closer_person.as_ref())?;
    let alert = IdentityAlert {
        decision: IdentityCheckDecision {
            meeting_id: input.meeting.clone(),
            speaker_id: input.speaker,
            person_id: input.person.clone(),
            revision,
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
        reference_clip: None,
        closer_person,
    };
    Ok(Some((alert, base_revision)))
}

#[allow(clippy::too_many_arguments)]
fn compare(
    lib: &Library,
    input: &CheckEvidence,
    profile: &Profile,
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    unreadable_profiles: &mut BTreeSet<PersonId>,
    config: &Config,
    refresh_legacy: Option<LegacyEvidenceRefresher<'_>>,
    unreadable_meetings: &mut BTreeSet<MeetingId>,
    checks: &mut IdentityChecks,
) -> Result<()> {
    if profile.kept_unreadable {
        return Ok(());
    }
    let model = &config.profile.speaker_embedding;
    let Some((alert, base_revision)) = evaluate_alert(
        lib,
        input,
        profile,
        all_profiles,
        names,
        unreadable_profiles,
        config,
        refresh_legacy,
        &mut checks.compared,
        unreadable_meetings,
    )?
    else {
        return Ok(());
    };
    let closer_id = alert.closer_person.as_ref().map(|c| &c.person_id);
    if profile
        .kept
        .get(&key(&input.meeting, input.speaker, model))
        .is_some_and(|stored| stored.matches(&base_revision, closer_id))
    {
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
    query_norm: f64,
    profile: &Profile,
    all_profiles: &BTreeMap<PersonId, Profile>,
    rejected: &[PersonId],
    names: &mut BTreeMap<PersonId, Option<String>>,
    unreadable_profiles: &mut BTreeSet<PersonId>,
    config: &Config,
    meeting_title: &mut impl FnMut(&MeetingId) -> Option<String>,
) -> Result<Option<(SampleOutlier, String, bool)>> {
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
    let Some(self_stats) = score_against_profile(vector, query_norm, profile, below, &independent)
    else {
        return Ok(None);
    };
    if self_stats.score >= below {
        return Ok(None);
    }
    let (triggered, closer_person) = find_qualifying_closer(
        lib,
        vector,
        query_norm,
        (person_id, self_stats.score),
        self_stats.reference_recordings,
        rejected,
        all_profiles,
        names,
        unreadable_profiles,
        config,
        &independent,
    );
    if !triggered {
        return Ok(None);
    }
    let Some(person_name) =
        resolve_person_name(lib, person_id, profile, names, unreadable_profiles)
    else {
        return Ok(None);
    };
    let evidence: Vec<_> = self_stats
        .comparisons
        .iter()
        .map(|(other, _)| (&other.id, &other.vector_b64, &other.source))
        .collect();
    let (base_revision, revision) =
        sample_outlier_revisions(person_id, print, below, &evidence, closer_person.as_ref())?;
    let title = print.source.meeting_id.as_ref().and_then(meeting_title);
    let closer_id = closer_person.as_ref().map(|c| &c.person_id);
    let is_kept = profile
        .kept
        .get(&sample_key(&print.id, model))
        .is_some_and(|stored| stored.matches(&base_revision, closer_id));
    let outlier = SampleOutlier {
        person_id: person_id.clone(),
        person_name,
        sample_id: print.id.clone(),
        revision,
        meeting_title: title,
        source: print.source.clone(),
        source_clip: None,
        score: self_stats.score,
        similarity_floor: below,
        reference_recordings: self_stats.reference_recordings,
        recordings_below_floor: self_stats.recordings_below_floor,
        reference_sample: self_stats.reference.source.clone(),
        reference_clip: None,
        closer_person,
    };
    Ok(Some((outlier, base_revision, is_kept)))
}

/// Canonical speaker rejections applicable to a voiceprint sample from `meeting`.
/// Matches on meeting ID, `speaker_namespace`, effective (group-resolved) confirmed
/// speaker, and `person_id` — regardless of speech duration or centroid model.
fn sample_rejections_in_meeting(
    meeting: &Meeting,
    person_id: &PersonId,
    source: &VoiceprintSource,
) -> Vec<PersonId> {
    let Some(sid) = source.speaker_id else {
        return Vec::new();
    };
    if source.meeting_id.as_ref() != Some(&meeting.id)
        || meeting.speaker_namespace != source.speaker_namespace
    {
        return Vec::new();
    }
    let kept = super::effective_speaker(meeting, sid);
    let Some(speaker) = meeting.speaker(kept) else {
        return Vec::new();
    };
    if !is_confirmed(meeting, speaker) || speaker.person_id.as_ref() != Some(person_id) {
        return Vec::new();
    }
    effective_rejections(meeting, kept)
}

#[allow(clippy::too_many_arguments)]
fn collect_sample_outliers(
    lib: &Library,
    target_people: &[PersonId],
    all_profiles: &BTreeMap<PersonId, Profile>,
    speaker_rejections: &BTreeMap<RejectionKey, Vec<PersonId>>,
    fresh_rejections: Option<&BTreeSet<RejectionKey>>,
    mut fallback_rejections: impl FnMut(&PersonId, &VoiceprintSource) -> Vec<PersonId>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    unreadable_profiles: &mut BTreeSet<PersonId>,
    config: &Config,
    mut meeting_title: impl FnMut(&MeetingId) -> Option<String>,
    checks: &mut IdentityChecks,
) -> Result<()> {
    for person_id in target_people {
        let Some(profile) = all_profiles.get(person_id) else {
            continue;
        };
        if profile.kept_unreadable {
            continue;
        }
        for &index in &profile.data.low_self_samples {
            let (print, vector, query_norm) = &profile.data.samples[index];
            let owned_rejected;
            let rejected: &[PersonId] = if let Some((mid, sid)) = print
                .source
                .meeting_id
                .as_ref()
                .zip(print.source.speaker_id)
            {
                let rkey = (
                    person_id.clone(),
                    mid.clone(),
                    print.source.speaker_namespace.clone(),
                    sid,
                );
                if fresh_rejections.is_none_or(|fresh| fresh.contains(&rkey)) {
                    speaker_rejections.get(&rkey).map_or(&[], Vec::as_slice)
                } else {
                    owned_rejected = fallback_rejections(person_id, &print.source);
                    owned_rejected.as_slice()
                }
            } else {
                &[]
            };
            if let Some((outlier, _base_revision, is_kept)) = evaluate_sample_outlier(
                lib,
                person_id,
                print,
                vector,
                *query_norm,
                profile,
                all_profiles,
                rejected,
                names,
                unreadable_profiles,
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
                speaker_track: None,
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
    below: Option<f32>,
    cached: bool,
    load_kept_for_others: bool,
    preloaded: Option<(PersonId, Profile)>,
) -> Result<(BTreeMap<PersonId, Profile>, BTreeSet<PersonId>)> {
    let mut all = BTreeMap::new();
    let preloaded_id = preloaded.as_ref().map(|(id, _)| id.clone());
    if let Some((id, profile)) = preloaded
        && !profile.data.samples.is_empty()
    {
        all.insert(id, profile);
    }
    let mut unreadable_profiles = BTreeSet::new();
    for id in active_person_ids(lib)? {
        if preloaded_id.as_ref() == Some(&id) {
            continue;
        }
        let loaded = if cached {
            load_profile_cached(lib, &id, model, below, load_kept_for_others, true)
        } else {
            load_profile(lib, &id, model, below, false, load_kept_for_others, true)
        };
        match loaded {
            Ok(profile) => {
                if profile.kept_unreadable {
                    unreadable_profiles.insert(id.clone());
                }
                if !profile.data.samples.is_empty() {
                    all.insert(id, profile);
                }
            }
            Err(Error::NotFound(_)) => {}
            Err(_) => {
                unreadable_profiles.insert(id);
            }
        }
    }
    Ok((all, unreadable_profiles))
}

fn record_speaker_rejections(
    map: &mut BTreeMap<RejectionKey, Vec<PersonId>>,
    fresh: &mut BTreeSet<RejectionKey>,
    evidence: &CheckEvidence,
) {
    if evidence.grouping_revision.is_none() {
        return;
    }
    let members = evidence
        .group
        .iter()
        .flat_map(|group| group.members.iter().copied());
    for speaker_id in std::iter::once(evidence.speaker).chain(members) {
        let key = (
            evidence.person.clone(),
            evidence.meeting.clone(),
            evidence.namespace.clone(),
            speaker_id,
        );
        fresh.insert(key.clone());
        if !evidence.rejected.is_empty() {
            map.insert(key, evidence.rejected.clone());
        }
    }
}

fn record_meeting_speaker_rejections(
    map: &mut BTreeMap<RejectionKey, Vec<PersonId>>,
    meeting: &Meeting,
    target_set: &BTreeSet<&PersonId>,
) {
    for speaker in &meeting.speakers {
        if !is_confirmed(meeting, speaker) {
            continue;
        }
        let Some(person) = speaker.person_id.as_ref() else {
            continue;
        };
        if !target_set.contains(person) {
            continue;
        }
        let rejected = effective_rejections(meeting, speaker.id);
        if rejected.is_empty() {
            continue;
        }
        let members = super::group_of(meeting, speaker.id)
            .into_iter()
            .flat_map(|group| group.members.iter().copied());
        for speaker_id in std::iter::once(speaker.id).chain(members) {
            map.insert(
                (
                    person.clone(),
                    meeting.id.clone(),
                    meeting.speaker_namespace.clone(),
                    speaker_id,
                ),
                rejected.clone(),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_indexed_checks(
    lib: &Library,
    index: &Index,
    config: &Config,
    person: Option<(PersonId, Profile)>,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
    include_clips: bool,
) -> Result<IdentityChecks> {
    let model = &config.profile.speaker_embedding;
    let below = config.identity_checks.similarity_floor;
    let only_person = person.as_ref().map(|(id, _)| id.clone());
    let only_person = only_person.as_ref();
    let mut unreadable_meeting_ids = BTreeSet::new();
    let mut pending_titles: BTreeMap<MeetingId, Option<String>> = BTreeMap::new();
    let mut inputs = match only_person {
        Some(id) => index.identity_check_evidence_for_person(id, pending)?,
        None => index.identity_check_evidence(pending)?,
    };
    for id in pending {
        match files.find(id) {
            Ok((_, meeting)) => {
                pending_titles.insert(id.clone(), meeting.title.clone());
                inputs.extend(
                    meeting
                        .speakers
                        .iter()
                        .filter_map(|speaker| CheckEvidence::of(meeting, speaker))
                        .filter(|ev| only_person.is_none_or(|p| &ev.person == p)),
                );
            }
            Err(Error::NotFound(_)) => {}
            Err(_) => {
                unreadable_meeting_ids.insert(id.clone());
            }
        }
    }
    // Someone else's voice matters only once one of the person's own speakers
    // or samples does not match them.
    let mut compare_others = true;
    if let Some((id, profile)) = &person {
        compare_others = !profile.data.low_self_samples.is_empty();
        for input in inputs.iter().filter(|input| &input.person == id) {
            compare_others = compare_others
                || own_score(input, profile, config)?.is_some_and(|(.., own)| own.score < below);
        }
    }
    let (all_profiles, mut unreadable_profile_ids) = if compare_others {
        load_all_profiles(
            lib,
            model,
            only_person.is_none().then_some(below),
            true,
            only_person.is_none(),
            person,
        )?
    } else {
        (person.into_iter().collect(), BTreeSet::new())
    };
    let mut names = BTreeMap::new();
    let mut checks = IdentityChecks {
        unreadable_profiles: unreadable_profile_ids.len(),
        ..IdentityChecks::default()
    };
    if all_profiles.is_empty() {
        return Ok(checks);
    }
    let mut speaker_rejections = BTreeMap::new();
    let mut fresh_rejections = BTreeSet::new();
    for evidence in inputs {
        // Record effective speaker+group rejections before filtering by
        // `matches(config)` so short speakers or other-model centroids still
        // pass their rejections to sample-outlier comparisons.
        record_speaker_rejections(&mut speaker_rejections, &mut fresh_rejections, &evidence);
        if !evidence.matches(config) {
            continue;
        }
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
                &mut unreadable_profile_ids,
                config,
                Some(&mut legacy_refresh),
                &mut unreadable_meeting_ids,
                &mut checks,
            )?;
            let target = if checks.alerts.len() > before_alerts {
                checks.alerts.get_mut(before_alerts)
            } else if checks.kept.len() > before_kept {
                checks.kept.get_mut(before_kept)
            } else {
                None
            };
            // Always refresh rejections from canonical `meeting.json` for
            // legacy rows (`grouping_revision.is_none()`) so plain-text and
            // `--json` runs never disagree on sample outliers; skip clip
            // hydration on modern rows when clips are omitted or no recording
            // exists (`occurrence_sample` is always `None` without a recording).
            let needs_hydration = if include_clips {
                evidence.recording_sha256.is_some() || evidence.grouping_revision.is_none()
            } else {
                evidence.grouping_revision.is_none()
            };
            if let Some(alert) = target
                && needs_hydration
                && let Ok((_, meeting)) = files.find(&evidence.meeting)
                && let Some(speaker) = meeting.speaker(evidence.speaker)
                && let Some(current) = CheckEvidence::of(meeting, speaker)
                && current.person == evidence.person
                && current.namespace == evidence.namespace
                && current.centroid == evidence.centroid
            {
                record_speaker_rejections(&mut speaker_rejections, &mut fresh_rejections, &current);
                if include_clips {
                    alert.occurrence_sample = occurrence_sample(meeting, speaker);
                }
            }
        }
    }
    let target_people: Vec<PersonId> = match only_person {
        Some(id) => vec![id.clone()],
        None => all_profiles.keys().cloned().collect(),
    };
    let mut sample_fallback_rejections = |person_id: &PersonId, source: &VoiceprintSource| {
        let Some(mid) = source.meeting_id.as_ref() else {
            return Vec::new();
        };
        match files.find(mid) {
            Ok((_, meeting)) => sample_rejections_in_meeting(meeting, person_id, source),
            Err(Error::NotFound(_)) => Vec::new(),
            Err(_) => {
                unreadable_meeting_ids.insert(mid.clone());
                Vec::new()
            }
        }
    };
    let mut cached_titles: BTreeMap<MeetingId, Option<String>> = BTreeMap::new();
    let mut title_of = |id: &MeetingId| {
        if !include_clips {
            return None;
        }
        if let Some(cached) = cached_titles.get(id) {
            return cached.clone();
        }
        let title = if pending.contains(id) {
            pending_titles.get(id).cloned().flatten()
        } else if let Ok(title) = index.meeting_title(id) {
            title
        } else {
            lib.load_meeting(id).ok().and_then(|meeting| meeting.title)
        };
        cached_titles.insert(id.clone(), title.clone());
        title
    };
    collect_sample_outliers(
        lib,
        &target_people,
        &all_profiles,
        &speaker_rejections,
        Some(&fresh_rejections),
        &mut sample_fallback_rejections,
        &mut names,
        &mut unreadable_profile_ids,
        config,
        &mut title_of,
        &mut checks,
    )?;
    checks.unreadable_meetings = unreadable_meeting_ids.len();
    checks.unreadable_profiles = unreadable_profile_ids.len();
    if include_clips {
        attach_sample_clips(files, &mut checks);
    }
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

/// Fast indexed identity check: uses the SQLite index plus stamp-validated
/// voiceprint cache when the index is ready, falling back to
/// [`identity_checks`] otherwise.
pub fn identity_checks_indexed(
    lib: &Library,
    person: Option<&PersonId>,
    config: &Config,
) -> Result<IdentityChecks> {
    identity_checks_indexed_with_clips(lib, person, config, true)
}

/// Like [`identity_checks_indexed`], allowing callers that do not display or
/// serialize sample clips, occurrence samples, or outlier meeting titles (such
/// as plain-text CLI output) to skip hydrating those fields.
pub fn identity_checks_indexed_with_clips(
    lib: &Library,
    person: Option<&PersonId>,
    config: &Config,
    include_clips: bool,
) -> Result<IdentityChecks> {
    let mut target = None;
    if let Some(person) = person {
        let model = &config.profile.speaker_embedding;
        let below = config.identity_checks.similarity_floor;
        let name = super::review_voice_files::read_person_name(lib, person)?;
        let mut profile = load_profile_cached(lib, person, model, Some(below), true, false)?;
        if profile.data.samples.is_empty() {
            return Ok(IdentityChecks::default());
        }
        profile.name = Some(name);
        target = Some((person.clone(), profile));
    }
    let pending = Index::pending_review_state(lib.root())?;
    let index = if pending.rebuild {
        None
    } else {
        match Index::open_readonly(lib.root()) {
            Ok(index) if index.review_evidence_ready()? => Some(index),
            _ => None,
        }
    };
    if let Some(index) = index {
        let mut files = ReviewFiles::new(lib);
        run_indexed_checks(
            lib,
            &index,
            config,
            target,
            &pending.meetings,
            &mut files,
            include_clips,
        )
    } else {
        identity_checks(lib, person, config)
    }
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
    identity_checks_indexed(lib, Some(person), config)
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
        let profile = load_profile(lib, id, model, Some(below), true, true, false)?;
        if profile.data.samples.is_empty() {
            return Ok(IdentityChecks::default());
        }
        Some((id.clone(), profile))
    } else {
        None
    };
    let (all_profiles, mut unreadable_profile_ids) = load_all_profiles(
        lib,
        model,
        person.is_none().then_some(below),
        false,
        person.is_none(),
        preloaded,
    )?;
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
        unreadable_profiles: unreadable_profile_ids.len(),
        ..IdentityChecks::default()
    };
    if target_people.is_empty() {
        return Ok(checks);
    }
    let mut meeting_titles: BTreeMap<MeetingId, Option<String>> = BTreeMap::new();
    let mut speaker_rejections = BTreeMap::new();
    let mut unreadable_meeting_ids = BTreeSet::new();
    for dir in lib.list_meeting_dirs()? {
        let Ok(meeting) = lib.load_meeting_without_words_at(&dir) else {
            checks.unreadable_meetings += 1;
            continue;
        };
        meeting_titles.insert(meeting.id.clone(), meeting.title.clone());
        record_meeting_speaker_rejections(&mut speaker_rejections, &meeting, &target_set);
        for speaker in &meeting.speakers {
            if let Some(input) = CheckEvidence::of(&meeting, speaker)
                && target_set.contains(&input.person)
                && let Some(profile) = all_profiles.get(&input.person)
            {
                let before_alerts = checks.alerts.len();
                let before_kept = checks.kept.len();
                compare(
                    lib,
                    &input,
                    profile,
                    &all_profiles,
                    &mut names,
                    &mut unreadable_profile_ids,
                    config,
                    None,
                    &mut unreadable_meeting_ids,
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
    checks.unreadable_meetings += unreadable_meeting_ids.len();
    collect_sample_outliers(
        lib,
        &target_people,
        &all_profiles,
        &speaker_rejections,
        None,
        |_, _| Vec::new(),
        &mut names,
        &mut unreadable_profile_ids,
        config,
        |id| meeting_titles.get(id).cloned().flatten(),
        &mut checks,
    )?;
    checks.unreadable_profiles = unreadable_profile_ids.len();
    attach_sample_clips(&mut ReviewFiles::new(lib), &mut checks);
    finish_checks(&mut checks);
    Ok(checks)
}

/// Where each stored sample of `checks` plays ([`super::clip_of_sample`]),
/// reading the meeting of a sample saved without ranges through `files`.
fn attach_sample_clips(files: &mut ReviewFiles<'_>, checks: &mut IdentityChecks) {
    for alert in checks.alerts.iter_mut().chain(&mut checks.kept) {
        alert.reference_clip =
            files.sample_clip(&alert.decision.person_id, &alert.reference_sample);
    }
    for outlier in checks
        .sample_outliers
        .iter_mut()
        .chain(&mut checks.kept_sample_outliers)
    {
        outlier.source_clip = files.sample_clip(&outlier.person_id, &outlier.source);
        outlier.reference_clip = files.sample_clip(&outlier.person_id, &outlier.reference_sample);
    }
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
    let profile = load_profile(&lib, &decision.person_id, model, None, true, true, false)?;
    let mut kept_map = (*profile.kept).clone();
    let key = key(&decision.meeting_id, decision.speaker_id, model);
    let kept = kept_map.remove(&key);
    let (all_profiles, mut unreadable_profile_ids) = load_all_profiles(
        &lib,
        model,
        None,
        true,
        false,
        Some((
            decision.person_id.clone(),
            Profile {
                name: profile.name.clone(),
                data: Arc::clone(&profile.data),
                kept: Arc::clone(&profile.kept),
                kept_unreadable: false,
            },
        )),
    )?;
    let mut names = BTreeMap::new();
    let mut compared = 0;
    let mut unreadable_meetings = BTreeSet::new();
    let evaluated = meeting
        .speaker(decision.speaker_id)
        .and_then(|speaker| CheckEvidence::of(&meeting, speaker))
        .filter(|input| input.person == decision.person_id)
        .map(|input| {
            evaluate_alert(
                &lib,
                &input,
                &profile,
                &all_profiles,
                &mut names,
                &mut unreadable_profile_ids,
                config,
                None,
                &mut compared,
                &mut unreadable_meetings,
            )
        })
        .transpose()?
        .flatten();
    let Some((alert, base_revision)) = evaluated.filter(|(alert, _)| alert.decision == *decision)
    else {
        return Err(Error::InvalidInput(
            "The identification or its voice evidence changed. Check it again.".into(),
        ));
    };
    let next_kept = KeptValue::from_parts(
        base_revision,
        alert.closer_person.map(|closer| closer.person_id),
    );
    if kept.as_ref() == Some(&next_kept) {
        return Ok(());
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, &decision.person_id)?;
    }
    kept_map.insert(key, next_kept);
    write_kept(tx, &decision.person_id, &kept_map)
}

/// Keep a flagged voice sample outlier for these exact inputs so it no longer
/// prompts for double-checking until voice evidence or a closer match changes.
pub fn keep_sample_outlier(
    tx: &mut WriteTx<'_>,
    decision: &SampleOutlierDecision,
    config: &Config,
) -> Result<()> {
    keep_sample(tx, std::slice::from_ref(decision), config)
}

/// Keeps one sample with every decision shown on it, in one write. Nothing is
/// saved when one of them no longer applies.
pub fn keep_sample(
    tx: &mut WriteTx<'_>,
    decisions: &[SampleOutlierDecision],
    config: &Config,
) -> Result<()> {
    let lib = tx.library().clone();
    let Some(person) = decisions.first().map(|d| &d.person_id) else {
        return Ok(());
    };
    super::check_profile_write(&lib, person)?;
    let mut kept = read_kept(&lib, person)?;
    let before = kept.clone();
    for decision in decisions {
        if decision.person_id != *person {
            return Err(sample_changed());
        }
        let (key, value, _) = kept_entry(&lib, decision, config)?;
        kept.insert(key, value);
    }
    if kept == before {
        return Ok(());
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person)?;
    }
    write_kept(tx, person, &kept)
}

/// Refuses when one of the `decisions` shown on a sample no longer applies or
/// was kept meanwhile.
pub fn check_sample_open(
    lib: &Library,
    decisions: &[SampleOutlierDecision],
    config: &Config,
) -> Result<()> {
    for decision in decisions {
        if kept_entry(lib, decision, config)?.2 {
            return Err(sample_changed());
        }
    }
    Ok(())
}

/// How keeping `decision` is saved and whether it is kept already, refused
/// when it was shown for other evidence.
fn kept_entry(
    lib: &Library,
    decision: &SampleOutlierDecision,
    config: &Config,
) -> Result<(String, KeptValue, bool)> {
    let model = &config.profile.speaker_embedding;
    if (decision.revision).starts_with(super::saved_voices::REVISION) {
        return super::saved_voices::kept_entry(lib, decision, model);
    }
    let below = config.identity_checks.similarity_floor;
    let profile = load_profile(
        lib,
        &decision.person_id,
        model,
        Some(below),
        true,
        true,
        false,
    )?;
    let Some((print, vector, query_norm)) = profile
        .data
        .samples
        .iter()
        .find(|(print, _, _)| print.id == decision.sample_id)
    else {
        return Err(sample_changed());
    };
    let (all_profiles, mut unreadable_profile_ids) = load_all_profiles(
        lib,
        model,
        None,
        true,
        false,
        Some((
            decision.person_id.clone(),
            Profile {
                name: profile.name.clone(),
                data: Arc::clone(&profile.data),
                kept: Arc::clone(&profile.kept),
                kept_unreadable: false,
            },
        )),
    )?;
    let rejected: Vec<PersonId> = print
        .source
        .meeting_id
        .as_ref()
        .and_then(|mid| lib.load_meeting(mid).ok())
        .map(|meeting| sample_rejections_in_meeting(&meeting, &decision.person_id, &print.source))
        .unwrap_or_default();
    let mut names = BTreeMap::new();
    let current = evaluate_sample_outlier(
        lib,
        &decision.person_id,
        print,
        vector,
        *query_norm,
        &profile,
        &all_profiles,
        &rejected,
        &mut names,
        &mut unreadable_profile_ids,
        config,
        &mut |_| None,
    )?;
    let Some((outlier, base_revision, is_kept)) =
        current.filter(|(outlier, _, _)| outlier.revision == decision.revision)
    else {
        return Err(sample_changed());
    };
    let closer = outlier.closer_person.map(|closer| closer.person_id);
    let key = sample_key(&decision.sample_id, model);
    let value = KeptValue::from_parts(base_revision, closer);
    Ok((key, value, is_kept))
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
            kept.retain(|k, _| {
                let key_model = parse_sample_key(k)
                    .map(|(_, m)| m)
                    .or_else(|| parse_alert_key(k).map(|(_, _, m)| m));
                key_model != Some(model) && key_model != Some(&saved_voice_scope(model))
            });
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
    let before = kept.len();
    kept.remove(&sample_key(sample_id, model));
    kept.remove(&sample_key(sample_id, &saved_voice_scope(model)));
    let removed = usize::from(kept.len() != before);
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

fn preflight_remove_voice_sample(
    lib: &Library,
    person_id: &PersonId,
    sample_id: &str,
) -> Result<(Voiceprints, usize)> {
    super::check_profile_write(lib, person_id)?;
    let _ = lib.load_person(person_id)?;
    let vps = lib.load_voiceprints(person_id)?;
    super::validate_voiceprints_owner(person_id, &vps)?;
    let Some(pos) = vps.embeddings.iter().position(|e| e.id == sample_id) else {
        return Err(Error::NotFound(format!("voice sample {sample_id}")));
    };
    if is_live_auto_sample(lib, person_id, &vps.embeddings[pos])? {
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
    Ok((vps, pos))
}

/// The same audio as `sample` on other voice models, for the kinds that leave
/// no removal record: converting such a copy would bring the sample back.
fn copies_on_other_models(
    lib: &Library,
    prints: &Voiceprints,
    sample: &Voiceprint,
) -> BTreeSet<String> {
    let source = &sample.source;
    let unrecorded = matches!(source.kind, VoiceprintKind::Hint | VoiceprintKind::Auto)
        && sample.strength == Strength::Confirmed;
    let Some(meeting) = source.meeting_id.as_ref().filter(|_| unrecorded) else {
        return BTreeSet::new();
    };
    let meeting = lib.load_meeting_without_words(meeting).ok();
    let track_of = |source| super::saved_voices::track_of(meeting.as_ref(), source);
    // A copy can lack the digest. Of unknown tracks it can be another voice.
    let copies = prints.embeddings.iter().filter(|e| {
        let (a, b) = (&e.source, source);
        e.model != sample.model
            && (a.kind, &a.meeting_id) == (b.kind, &b.meeting_id)
            && (a.sha256 == b.sha256 || a.sha256.is_none() || b.sha256.is_none())
            && track_of(a).is_some_and(|track| track_of(b) == Some(track))
            && a.audio_ranges().eq(b.audio_ranges())
    });
    copies.map(|e| e.id.clone()).collect()
}

/// Validates and previews removing a single stored voice sample from
/// `person_id`, running the exact same ownership, profile-write and live-auto
/// checks as [`remove_voice_sample`] without writing any files.
pub fn remove_voice_sample_preview(
    lib: &Library,
    person_id: &PersonId,
    sample_id: &str,
) -> Result<RemoveSamplePreview> {
    let (vps, pos) = preflight_remove_voice_sample(lib, person_id, sample_id)?;
    let sample = &vps.embeddings[pos];
    Ok(RemoveSamplePreview {
        preview: true,
        person_id: person_id.clone(),
        sample_id: sample.id.clone(),
        model: sample.model.clone(),
        kind: sample.source.kind,
        strength: sample.strength,
        copies: copies_on_other_models(lib, &vps, sample).len(),
    })
}

#[cfg(test)]
type RemoveSampleHook = Box<dyn FnOnce() -> Result<()>>;

#[cfg(test)]
thread_local! {
    pub(in crate::ops) static AFTER_REMOVE_SAMPLE_KEPT_WRITE: std::cell::RefCell<Option<RemoveSampleHook>> =
        const { std::cell::RefCell::new(None) };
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
    let (mut vps, pos) = preflight_remove_voice_sample(&lib, person_id, sample_id)?;
    let mut removed = vps.embeddings.remove(pos);
    let mut sample_ids = copies_on_other_models(&lib, &vps, &removed);
    for copy in (vps.embeddings).extract_if(.., |e| sample_ids.contains(&e.id)) {
        learning::request(tx, &copy.model, copy.source.meeting_id.as_ref())?;
    }
    sample_ids.insert(removed.id.clone());
    // Older confirmations lack track provenance. Use the original speaker
    // only in its own namespace, or a recording's sole track. Otherwise
    // leave the removal unscoped so no automatic refresh can bypass it.
    let source = &mut removed.source;
    if source.speaker_track.is_none()
        && source.line.is_none()
        && let Some(id) = &source.meeting_id
        && let Ok(meeting) = lib.load_meeting(id)
    {
        let track = super::saved_voices::track_of(Some(&meeting), source);
        source.speaker_track = track.map(str::to_owned);
    }
    vps.mark_removed(&removed);
    let updated_kept = read_kept_or_warn(&lib, person_id).and_then(|kept| {
        let mut next = kept.clone();
        next.retain(|k, _| !sample_key_matches(k, &sample_ids));
        (next.len() != kept.len()).then_some((kept, next))
    });

    let learning = learning::request(tx, &removed.model, removed.source.meeting_id.as_ref())?;
    // Update `identity-checks.json` before saving `voiceprints.json` so a
    // pre-rename failure leaves the sample present (and rolls back the kept
    // record best-effort), while a post-rename directory-sync failure that
    // already published the deletion preserves both files and returns a usable
    // session Undo receipt.
    if let Some((before_kept, after_kept)) = updated_kept {
        if let Some(edit) = &mut tx.review_edit {
            edit.person(&lib, person_id)?;
        }
        write_kept(tx, person_id, &after_kept)?;
        #[cfg(test)]
        if let Some(hook) = AFTER_REMOVE_SAMPLE_KEPT_WRITE.with(|cell| cell.borrow_mut().take())
            && let Err(error) = hook()
        {
            let _ = write_kept(tx, person_id, &before_kept);
            return Err(error);
        }
        if let Err(error) = tx.save_voiceprints(&vps) {
            let already_deleted = lib.load_voiceprints(person_id).is_ok_and(|saved| {
                saved.person_id == *person_id
                    && !saved.embeddings.iter().any(|e| e.id == removed.id)
            });
            if already_deleted {
                if let Err(sync_err) = fsutil::sync_dir(&lib.person_dir(person_id)) {
                    tracing::warn!(
                        person = %person_id,
                        sample = %removed.id,
                        error = %sync_err,
                        "voiceprints replacement succeeded but directory sync failed"
                    );
                }
            } else {
                let _ = write_kept(tx, person_id, &before_kept);
                return Err(error);
            }
        }
    } else if let Err(error) = tx.save_voiceprints(&vps) {
        let already_deleted = lib.load_voiceprints(person_id).is_ok_and(|saved| {
            saved.person_id == *person_id && !saved.embeddings.iter().any(|e| e.id == removed.id)
        });
        if already_deleted {
            if let Err(sync_err) = fsutil::sync_dir(&lib.person_dir(person_id)) {
                tracing::warn!(
                    person = %person_id,
                    sample = %removed.id,
                    error = %sync_err,
                    "voiceprints replacement succeeded but directory sync failed"
                );
            }
        } else {
            return Err(error);
        }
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
