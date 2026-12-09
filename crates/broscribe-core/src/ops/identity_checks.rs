//! Second checks of confirmed names, based on independent local voice samples.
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
    schema::{
        Assignment, Centroid, Meeting, ProcessingStatus, RecordingState, Speaker, SpeakerGroup,
        Strength, Voiceprint, VoiceprintKind, VoiceprintOrigin, VoiceprintSource, Voiceprints,
    },
};

pub(crate) const KEPT_FILE: &str = "identity-checks.json";
const MIN_REFERENCE_RECORDINGS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityCheckDecision {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    pub person_id: PersonId,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct IdentityAlert {
    pub decision: IdentityCheckDecision,
    pub person_name: String,
    pub meeting_title: Option<String>,
    pub talk_s: f64,
    /// Upper median of the best cosine similarity from each reference recording.
    pub score: f32,
    pub similarity_floor: f32,
    pub reference_recordings: usize,
    pub recordings_below_floor: usize,
    pub occurrence_sample: Option<VoiceprintSource>,
    pub reference_sample: VoiceprintSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IdentityCheckGroup {
    pub person_id: PersonId,
    pub person_name: String,
    pub meeting_count: usize,
    /// Zero-based positions in `IdentityChecks::alerts`, strongest mismatch first.
    pub alert_indices: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct IdentityChecks {
    pub alerts: Vec<IdentityAlert>,
    pub groups: Vec<IdentityCheckGroup>,
    pub compared: usize,
    pub unreadable_meetings: usize,
}

type Kept = BTreeMap<String, String>;

struct Profile {
    name: String,
    samples: Vec<(Voiceprint, Vec<f32>)>,
    kept: Kept,
}

fn kept_path(lib: &Library, person: &PersonId) -> PathBuf {
    lib.person_dir(person).join(KEPT_FILE)
}

fn read_kept(lib: &Library, person: &PersonId) -> Result<Kept> {
    match fsutil::read_json(&kept_path(lib, person)) {
        Ok(kept) => Ok(kept),
        Err(Error::NotFound(_)) => Ok(Kept::new()),
        Err(e) => Err(e),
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

fn load_profile(lib: &Library, person: &PersonId, model: &str) -> Result<Profile> {
    profile_from_prints(lib, person, model, &lib.load_voiceprints(person)?)
}

fn profile_from_prints(
    lib: &Library,
    person: &PersonId,
    model: &str,
    prints: &Voiceprints,
) -> Result<Profile> {
    let name = super::review_person_name(&lib.load_person(person)?);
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
        name,
        samples,
        kept: read_kept(lib, person)?,
    })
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

fn compare(
    input: &CheckEvidence,
    profile: &Profile,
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
    let comparisons: Vec<_> = profile
        .samples
        .iter()
        .filter(|(print, sample)| sample.len() == vector.len() && independent(print))
        .map(|(print, sample)| (print, identity::cosine(&vector, sample)))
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
    if references.len() < MIN_REFERENCE_RECORDINGS {
        return Ok(());
    }
    references.sort_by(|a, b| a.1.total_cmp(&b.1));
    let (reference, score) = references[references.len() / 2];
    let below = config.identity_checks.similarity_floor;
    checks.compared += 1;
    if score >= below {
        return Ok(());
    }
    let evidence: Vec<_> = comparisons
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
    ))?;
    if profile.kept.get(&key(&input.meeting, input.speaker, model)) == Some(&revision) {
        return Ok(());
    }
    checks.alerts.push(IdentityAlert {
        decision: IdentityCheckDecision {
            meeting_id: input.meeting.clone(),
            speaker_id: input.speaker,
            person_id: input.person.clone(),
            revision,
        },
        person_name: profile.name.clone(),
        meeting_title: input.title.clone(),
        talk_s: input.talk_s,
        score,
        similarity_floor: below,
        reference_recordings: references.len(),
        recordings_below_floor: references.partition_point(|(_, score)| *score < below),
        occurrence_sample: None,
        reference_sample: reference.source.clone(),
    });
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

fn group_alerts(alerts: &[IdentityAlert]) -> Vec<IdentityCheckGroup> {
    let mut by_person = BTreeMap::<_, Vec<_>>::new();
    for (index, alert) in alerts.iter().enumerate() {
        by_person
            .entry(&alert.decision.person_id)
            .or_default()
            .push(index);
    }
    let mut groups: Vec<_> = by_person
        .into_iter()
        .map(|(person_id, alert_indices)| IdentityCheckGroup {
            person_id: person_id.clone(),
            person_name: alerts[alert_indices[0]].person_name.clone(),
            meeting_count: alert_indices
                .iter()
                .map(|&index| &alerts[index].decision.meeting_id)
                .collect::<BTreeSet<_>>()
                .len(),
            alert_indices,
        })
        .collect();
    groups.sort_by_key(|group| group.alert_indices[0]);
    groups
}

fn profiles(
    lib: &Library,
    person: Option<&PersonId>,
    config: &Config,
) -> Result<BTreeMap<PersonId, Profile>> {
    let people = match person {
        Some(id) => vec![id.clone()],
        None => lib.list_people()?.into_iter().map(|p| p.id).collect(),
    };
    let mut profiles = BTreeMap::new();
    for id in people {
        let profile = load_profile(lib, &id, &config.profile.speaker_embedding)?;
        if profile.samples.len() >= MIN_REFERENCE_RECORDINGS {
            profiles.insert(id, profile);
        }
    }
    Ok(profiles)
}

pub(super) fn indexed_checks(
    lib: &Library,
    index: &Index,
    config: &Config,
    pending: &BTreeSet<MeetingId>,
    files: &mut ReviewFiles<'_>,
    include_clips: bool,
) -> Result<IdentityChecks> {
    let mut profiles = BTreeMap::new();
    let mut checks = IdentityChecks::default();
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
        let profile = match profiles.entry(evidence.person.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                // A missing indexed profile has no independent references.
                let profile = match super::review_voice_files::read(lib, &evidence.person).and_then(
                    |prints| {
                        profile_from_prints(
                            lib,
                            &evidence.person,
                            &config.profile.speaker_embedding,
                            &prints,
                        )
                    },
                ) {
                    Ok(profile) => {
                        (profile.samples.len() >= MIN_REFERENCE_RECORDINGS).then_some(profile)
                    }
                    Err(Error::NotFound(_)) => None,
                    Err(error) => return Err(error),
                };
                entry.insert(profile)
            }
        };
        if let Some(profile) = profile {
            let before = checks.alerts.len();
            compare(&evidence, profile, config, &mut checks)?;
            if include_clips
                && let Some(alert) = checks.alerts.get_mut(before)
                && let Ok((_, meeting)) = files.find(&evidence.meeting)
                && let Some(speaker) = meeting.speaker(evidence.speaker)
                && CheckEvidence::of(meeting, speaker).as_ref() == Some(&evidence)
            {
                alert.occurrence_sample = occurrence_sample(meeting, speaker);
            }
        }
    }
    finish_checks(&mut checks);
    Ok(checks)
}

fn finish_checks(checks: &mut IdentityChecks) {
    checks.alerts.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.decision.meeting_id.cmp(&b.decision.meeting_id))
            .then_with(|| a.decision.speaker_id.cmp(&b.decision.speaker_id))
    });
    checks.groups = group_alerts(&checks.alerts);
}

/// Check the current canonical confirmations. New samples can change a
/// result in either direction, including for meetings already reviewed.
pub fn identity_checks(
    lib: &Library,
    person: Option<&PersonId>,
    config: &Config,
) -> Result<IdentityChecks> {
    let profiles = profiles(lib, person, config)?;
    let mut checks = IdentityChecks::default();
    if profiles.is_empty() {
        return Ok(checks);
    }
    for dir in lib.list_meeting_dirs()? {
        let Ok(meeting) = lib.load_meeting_at(&dir) else {
            checks.unreadable_meetings += 1;
            continue;
        };
        for speaker in &meeting.speakers {
            if let Some(input) = CheckEvidence::of(&meeting, speaker)
                && let Some(profile) = profiles.get(&input.person)
            {
                let before = checks.alerts.len();
                compare(&input, profile, config, &mut checks)?;
                if let Some(alert) = checks.alerts.get_mut(before) {
                    alert.occurrence_sample = occurrence_sample(&meeting, speaker);
                }
            }
        }
    }
    finish_checks(&mut checks);
    Ok(checks)
}

/// Keep a reviewed name for these exact inputs. The library lock fences
/// refreshing the evidence and recording the decision.
pub fn keep_identification(
    tx: &WriteTx<'_>,
    decision: &IdentityCheckDecision,
    config: &Config,
) -> Result<()> {
    let lib = tx.library();
    super::check_profile_write(lib, &decision.person_id)?;
    let meeting = lib.load_meeting(&decision.meeting_id)?;
    let model = &config.profile.speaker_embedding;
    let mut profile = load_profile(lib, &decision.person_id, model)?;
    let key = key(&decision.meeting_id, decision.speaker_id, model);
    let kept = profile.kept.remove(&key);
    let mut checks = IdentityChecks::default();
    if let Some(input) = meeting
        .speaker(decision.speaker_id)
        .and_then(|speaker| CheckEvidence::of(&meeting, speaker))
        .filter(|input| input.person == decision.person_id)
    {
        compare(&input, &profile, config, &mut checks)?;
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
    profile.kept.insert(key, decision.revision.clone());
    fsutil::write_json_atomic(&kept_path(lib, &decision.person_id), &profile.kept)
}
