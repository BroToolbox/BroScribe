//! Second checks of confirmed names and voice samples, based on independent local voice samples.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use super::{ReviewFiles, identity_review::review_revision, is_grouped_member, sample_clips};
use crate::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx,
    config::Config,
    fsutil, identity,
    index::Index,
    learning::{self, LearningRequest},
    publication::TranscriptRevision,
    schema::{
        Assignment, Centroid, Meeting, ProcessingStatus, RecordingState, Speaker, SpeakerGroup,
        Strength, Voiceprint, VoiceprintKind, VoiceprintOrigin, VoiceprintSource, Voiceprints,
    },
};

pub(crate) const KEPT_FILE: &str = "identity-checks.json";
const MIN_REFERENCE_RECORDINGS: usize = 3;
const MIN_STRONG_CLOSER_RECORDINGS: usize = 2;
const UNCALIBRATED_CLOSER_FLOOR: f32 = 0.55;
const UNCALIBRATED_STRONG_CLOSER_FLOOR: f32 = 0.65;
const MIN_CLOSER_MARGIN: f32 = 0.10;
const DEFAULT_CLOSER_MARGIN: f32 = 0.15;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityCheckDecision {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    pub person_id: PersonId,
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
    pub speaker_namespace: String,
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
    /// Mismatched identifications previously marked with Keep identification
    /// for the current evidence revision.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<IdentityAlert>,
    /// Confirmed voice samples that sound unlike the person's other independent
    /// confirmed recordings (or much closer to another known person).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_outliers: Vec<SampleOutlier>,
}

pub(super) type Kept = BTreeMap<String, String>;

struct Profile {
    samples: Vec<(Voiceprint, Vec<f32>)>,
    kept: Kept,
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

fn load_profile(lib: &Library, person: &PersonId, model: &str) -> Result<Profile> {
    let _ = lib.load_person(person)?;
    profile_from_prints(lib, person, model, &lib.load_voiceprints(person)?)
}

fn profile_from_prints(
    lib: &Library,
    person: &PersonId,
    model: &str,
    prints: &Voiceprints,
) -> Result<Profile> {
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
    Ok(Profile {
        samples,
        kept: read_kept(lib, person)?,
    })
}

fn list_person_ids(lib: &Library) -> Result<Vec<PersonId>> {
    let dir = lib.root().join(crate::paths::PEOPLE_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io_at(&dir, e)),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io_at(&dir, e))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Ok(id) = PersonId::parse(&name)
            && entry.path().join(crate::paths::PERSON_MD).is_file()
        {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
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

/// Immutable meeting-side inputs to the confirmed-name comparison. The
/// current voice samples, settings and kept decisions are resolved at read time.
#[derive(PartialEq, Serialize, Deserialize)]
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
        })
    }
    fn matches(&self, config: &Config) -> bool {
        self.talk_s >= config.review_min_speech_s()
            && self.centroid.model == config.profile.speaker_embedding
    }
}

struct MatchStats<'a> {
    score: f32,
    reference: &'a Voiceprint,
    reference_recordings: usize,
    recordings_below_floor: usize,
    comparisons: Vec<(&'a Voiceprint, f32)>,
}

fn score_against_profile<'a>(
    vector: &[f32],
    profile: &'a Profile,
    below: f32,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Option<MatchStats<'a>> {
    let comparisons: Vec<_> = profile
        .samples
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

fn find_closer_person(
    lib: &Library,
    vector: &[f32],
    subject: (&PersonId, f32),
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    independent: &impl Fn(&Voiceprint) -> bool,
) -> Result<Option<CloserPerson>> {
    let (self_id, self_score) = subject;
    let below = config.identity_checks.similarity_floor;
    let (closer_floor, _, margin) = closer_thresholds(config);
    let mut best: Option<(&PersonId, f32, usize, VoiceprintSource)> = None;
    for (other_id, other_profile) in all_profiles {
        if other_id == self_id {
            continue;
        }
        let Some(stats) = score_against_profile(vector, other_profile, below, independent) else {
            continue;
        };
        if stats.score < closer_floor || stats.score - self_score < margin {
            continue;
        }
        let is_better = match &best {
            None => true,
            Some((prev_id, prev_score, _, _)) => {
                stats.score > *prev_score || (stats.score == *prev_score && other_id < *prev_id)
            }
        };
        if is_better {
            best = Some((
                other_id,
                stats.score,
                stats.reference_recordings,
                stats.reference.source.clone(),
            ));
        }
    }
    match best {
        Some((other_id, score, reference_recordings, reference_sample)) => {
            let Some(other_name) = person_name(lib, other_id, names)? else {
                return Ok(None);
            };
            Ok(Some(CloserPerson {
                person_id: other_id.clone(),
                person_name: other_name,
                score,
                reference_recordings,
                reference_sample,
            }))
        }
        None => Ok(None),
    }
}

fn is_strong_closer(closer: Option<&CloserPerson>, config: &Config) -> bool {
    let (_, strong_floor, _) = closer_thresholds(config);
    closer.is_some_and(|c| {
        c.reference_recordings >= MIN_STRONG_CLOSER_RECORDINGS && c.score >= strong_floor
    })
}

fn compare(
    lib: &Library,
    input: &CheckEvidence,
    profile: &Profile,
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    checks: &mut IdentityChecks,
) -> Result<()> {
    // Only the kept speaker's own speech backs its centroid.
    let model = &config.profile.speaker_embedding;
    let centroid = &input.centroid;
    if !input.matches(config) {
        return Ok(());
    }
    let Some(vector) = identity::usable_vector(&centroid.vector_b64, centroid.dim)?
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
    let closer_person = find_closer_person(
        lib,
        &vector,
        (&input.person, self_stats.score),
        all_profiles,
        names,
        config,
        &independent,
    )?;
    let strong_closer = is_strong_closer(closer_person.as_ref(), config);
    if self_stats.reference_recordings < MIN_REFERENCE_RECORDINGS && !strong_closer {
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
    let revision = review_revision(&(
        &input.meeting,
        &input.namespace,
        &input.recording_sha256,
        input.speaker,
        &input.person,
        centroid,
        &input.group,
        below,
        evidence,
        closer_person.as_ref().map(|c| &c.person_id),
    ))?;
    let alert = IdentityAlert {
        decision: IdentityCheckDecision {
            meeting_id: input.meeting.clone(),
            speaker_id: input.speaker,
            person_id: input.person.clone(),
            revision: revision.clone(),
        },
        person_name,
        meeting_title: input.title.clone(),
        speaker_namespace: input.namespace.clone(),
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

fn collect_sample_outliers(
    lib: &Library,
    target_people: &[PersonId],
    all_profiles: &BTreeMap<PersonId, Profile>,
    names: &mut BTreeMap<PersonId, Option<String>>,
    config: &Config,
    mut meeting_title: impl FnMut(&MeetingId) -> Option<String>,
    checks: &mut IdentityChecks,
) -> Result<()> {
    let below = config.identity_checks.similarity_floor;
    for person_id in target_people {
        let Some(profile) = all_profiles.get(person_id) else {
            continue;
        };
        for (print, vector) in &profile.samples {
            let sample_id = print.id.as_str();
            let sample_meeting = print.source.meeting_id.as_ref();
            let sample_sha = print.source.sha256.as_deref();
            let independent = |other: &Voiceprint| {
                other.id != sample_id
                    && !(sample_meeting.is_some()
                        && other.source.meeting_id.as_ref() == sample_meeting)
                    && !(sample_sha.is_some() && other.source.sha256.as_deref() == sample_sha)
            };
            let Some(self_stats) = score_against_profile(vector, profile, below, &independent)
            else {
                continue;
            };
            if self_stats.score >= below {
                continue;
            }
            let closer_person = find_closer_person(
                lib,
                vector,
                (person_id, self_stats.score),
                all_profiles,
                names,
                config,
                &independent,
            )?;
            let strong_closer = is_strong_closer(closer_person.as_ref(), config);
            if self_stats.reference_recordings < MIN_REFERENCE_RECORDINGS && !strong_closer {
                continue;
            }
            let Some(person_name) = person_name(lib, person_id, names)? else {
                continue;
            };
            let title = print
                .source
                .meeting_id
                .as_ref()
                .and_then(&mut meeting_title);
            checks.sample_outliers.push(SampleOutlier {
                person_id: person_id.clone(),
                person_name,
                sample_id: print.id.clone(),
                meeting_title: title,
                source: print.source.clone(),
                score: self_stats.score,
                similarity_floor: below,
                reference_recordings: self_stats.reference_recordings,
                recordings_below_floor: self_stats.recordings_below_floor,
                reference_sample: self_stats.reference.source.clone(),
                closer_person,
            });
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
    let covered: BTreeSet<(&PersonId, &MeetingId, SpeakerId)> = alerts
        .iter()
        .chain(kept)
        .map(|alert| {
            (
                &alert.decision.person_id,
                &alert.decision.meeting_id,
                alert.decision.speaker_id,
            )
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
                covered.contains(&(&outlier.person_id, meeting_id, speaker_id))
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

fn load_all_profiles(
    lib: &Library,
    model: &str,
    cached: bool,
) -> Result<BTreeMap<PersonId, Profile>> {
    let mut all = BTreeMap::new();
    for id in list_person_ids(lib)? {
        let profile = if cached {
            let prints = super::review_voice_files::read(lib, &id)?;
            profile_from_prints(lib, &id, model, &prints)?
        } else {
            let prints = lib.load_voiceprints(&id)?;
            profile_from_prints(lib, &id, model, &prints)?
        };
        if !profile.samples.is_empty() {
            all.insert(id, profile);
        }
    }
    Ok(all)
}

pub(super) fn indexed_checks(
    lib: &Library,
    index: &Index,
    config: &Config,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
    include_clips: bool,
) -> Result<IdentityChecks> {
    let model = &config.profile.speaker_embedding;
    let all_profiles = load_all_profiles(lib, model, true)?;
    let mut names = BTreeMap::new();
    let mut checks = IdentityChecks::default();
    if all_profiles.is_empty() {
        return Ok(checks);
    }
    let mut inputs = index.identity_check_evidence(pending)?;
    for id in pending {
        match files.find(id) {
            Ok((_, meeting)) => inputs.extend(
                meeting
                    .speakers
                    .iter()
                    .filter_map(|speaker| CheckEvidence::of(meeting, speaker)),
            ),
            Err(Error::NotFound(_)) => {}
            Err(_) => checks.unreadable_meetings += 1,
        }
    }
    for evidence in inputs.into_iter().filter(|input| input.matches(config)) {
        if let Some(profile) = all_profiles.get(&evidence.person) {
            let before_alerts = checks.alerts.len();
            let before_kept = checks.kept.len();
            compare(
                lib,
                &evidence,
                profile,
                &all_profiles,
                &mut names,
                config,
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
                    && CheckEvidence::of(meeting, speaker).as_ref() == Some(&evidence)
                {
                    alert.occurrence_sample = occurrence_sample(meeting, speaker);
                }
            }
        }
    }
    let target_people: Vec<PersonId> = all_profiles.keys().cloned().collect();
    collect_sample_outliers(
        lib,
        &target_people,
        &all_profiles,
        &mut names,
        config,
        |id| {
            if !include_clips {
                return None;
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

fn finish_checks(checks: &mut IdentityChecks) {
    let sort_alerts = |list: &mut Vec<IdentityAlert>| {
        list.sort_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| a.decision.meeting_id.cmp(&b.decision.meeting_id))
                .then_with(|| a.decision.speaker_id.cmp(&b.decision.speaker_id))
        });
    };
    sort_alerts(&mut checks.alerts);
    sort_alerts(&mut checks.kept);
    checks.sample_outliers.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.person_id.cmp(&b.person_id))
            .then_with(|| a.sample_id.cmp(&b.sample_id))
    });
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
    if let Some(id) = person {
        // Ensure a missing person returns NotFound immediately.
        let _ = load_profile(lib, id, model)?;
    }
    let all_profiles = load_all_profiles(lib, model, false)?;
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
    let mut checks = IdentityChecks::default();
    if target_people.is_empty() {
        return Ok(checks);
    }
    let mut meeting_titles: BTreeMap<MeetingId, Option<String>> = BTreeMap::new();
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
                let before_alerts = checks.alerts.len();
                let before_kept = checks.kept.len();
                compare(
                    lib,
                    &input,
                    profile,
                    &all_profiles,
                    &mut names,
                    config,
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
    let all_profiles = load_all_profiles(&lib, model, false)?;
    let mut names = BTreeMap::new();
    let mut profile = load_profile(&lib, &decision.person_id, model)?;
    let key = key(&decision.meeting_id, decision.speaker_id, model);
    let kept = profile.kept.remove(&key);
    let mut checks = IdentityChecks::default();
    if let Some(input) = meeting
        .speaker(decision.speaker_id)
        .and_then(|speaker| CheckEvidence::of(&meeting, speaker))
        .filter(|input| input.person == decision.person_id)
    {
        compare(
            &lib,
            &input,
            &profile,
            &all_profiles,
            &mut names,
            config,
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
    profile.kept.insert(key, decision.revision.clone());
    write_kept(tx, &decision.person_id, &profile.kept)
}

/// Reopen one kept identification (when `meeting_id` and `speaker_id` are
/// given) or all kept identifications for `person_id` on `model` (when both
/// are `None`). Returns the number of kept decisions cleared.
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

/// Remove a single stored voice sample from `person_id` by sample ID and
/// request background reevaluation for its embedding model.
pub fn remove_voice_sample(
    tx: &mut WriteTx<'_>,
    person_id: &PersonId,
    sample_id: &str,
) -> Result<RemoveSampleOutcome> {
    let lib = tx.library().clone();
    super::check_profile_write(&lib, person_id)?;
    let _ = lib.load_person(person_id)?;
    let mut vps = lib.load_voiceprints(person_id)?;
    let Some(pos) = vps.embeddings.iter().position(|e| e.id == sample_id) else {
        return Err(Error::NotFound(format!("voice sample {sample_id}")));
    };
    let removed = vps.embeddings.remove(pos);
    let learning = if let Some(meeting_id) = &removed.source.meeting_id
        && let Ok(meeting) = lib.load_meeting(meeting_id)
        && let Ok(revision) = TranscriptRevision::capture(&meeting)
    {
        learning::request_for_publication(tx, &removed.model, &revision)?
    } else {
        learning::request_all(tx, [removed.model.clone()].into())?
            .into_iter()
            .next()
            .ok_or_else(|| Error::InvalidInput("sample model is missing".into()))?
    };
    tx.save_voiceprints(&vps)?;
    Ok(RemoveSampleOutcome {
        person_id: person_id.clone(),
        sample_id: removed.id,
        model: removed.model,
        kind: removed.source.kind,
        strength: removed.strength,
        learning,
    })
}
