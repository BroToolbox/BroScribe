//! Checks saved voice samples against what their meetings say now. A sample
//! from an earlier version, or from before a line was corrected, can hold
//! someone else's speech or a long pause. Reads files, never audio.
use std::collections::HashMap;

use serde::Serialize;

use super::{
    SampleOutlierDecision, attribution::continues_turn, effective_attribution, effective_speaker,
    identity_checks as checks, identity_review::review_revision, learnable_speech,
    sample_of_speaker, transcript_edits as ranges,
};
use crate::{
    Library, MeetingId, PersonId, Result, SpeakerId, WriteTx,
    schema::{Assignment, Meeting, Strength, Voiceprint, VoiceprintKind},
};

/// Audio without the person's clear speech counts from this share of the
/// sample (*verify*): earlier versions joined turns over every silence, so
/// nearly all their samples hold some.
const MIN_PAUSE_SHARE: f64 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedVoiceDoubt {
    /// Speech of another voice, or a line given to another person.
    OtherVoice,
    /// A long part without the person's clear speech.
    Pause,
    /// Its meeting, recording or speaker is not known.
    Unchecked,
}

/// A confirmed voice sample to listen to, or one that cannot be checked.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SavedVoice {
    /// What [`super::keep_sample_outlier`] takes, bound to this doubt.
    pub decision: SampleOutlierDecision,
    pub person_name: String,
    pub meeting_id: Option<MeetingId>,
    pub doubt: SavedVoiceDoubt,
    /// The longest part in doubt, in meeting seconds.
    pub stretch: Option<[f64; 2]>,
    /// The user kept the sample with this doubt.
    pub kept: bool,
}

impl SavedVoice {
    /// Whether the user still has to decide on it.
    pub fn is_open(&self) -> bool {
        !self.kept && self.doubt != SavedVoiceDoubt::Unchecked
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SavedVoices {
    pub samples: Vec<SavedVoice>,
    /// Samples compared with their meeting, those without a doubt included.
    pub checked: usize,
    pub unreadable_profiles: usize,
}

/// Checks the confirmed samples of `model` learned from meetings, of `person`
/// or of everyone. A voice reading has no other voice, and the sample of a
/// single corrected line goes with its correction: both are left out.
pub fn check_saved_voices(
    lib: &Library,
    person: Option<&PersonId>,
    model: &str,
) -> Result<SavedVoices> {
    let mut out = SavedVoices::default();
    let ids = match person {
        Some(id) => vec![id.clone()],
        None => checks::active_person_ids(lib)?,
    };
    let lookup = lib.meeting_lookup_tolerant()?;
    for id in ids {
        let name = super::review_voice_files::read_person_name(lib, &id);
        let (name, vps) = match name.and_then(|n| Ok((n, lib.load_own_voiceprints(&id)?))) {
            Ok(loaded) => loaded,
            Err(error) if person.is_some() => return Err(error),
            Err(_) => {
                out.unreadable_profiles += 1;
                continue;
            }
        };
        let kept = checks::read_kept_or_warn(lib, &id).unwrap_or_default();
        let mut meetings = HashMap::new();
        for print in vps.embeddings.into_iter().filter(|p| {
            p.model == model
                && p.strength == Strength::Confirmed
                && p.source.kind != VoiceprintKind::Enrollment
                && p.source.line.is_none()
        }) {
            let meeting = meetings
                .entry(print.source.meeting_id.clone())
                .or_insert_with_key(|id| lookup.load_without_words(id.as_ref()?).ok());
            let found = match meeting {
                Some(meeting) => examine(meeting, &id, &print),
                None => Some((SavedVoiceDoubt::Unchecked, Vec::new())),
            };
            out.checked += usize::from(!matches!(found, Some((SavedVoiceDoubt::Unchecked, _))));
            let Some((doubt, parts)) = found else {
                continue;
            };
            let decision = SampleOutlierDecision {
                person_id: id.clone(),
                revision: review_revision(&(&print.id, doubt, &parts))?,
                sample_id: print.id,
            };
            let (key, value) = checks::saved_voice_entry(&decision);
            let length = |[a, b]: &[f64; 2]| b - a;
            out.samples.push(SavedVoice {
                kept: kept.get(&key) == Some(&value),
                decision,
                person_name: name.to_string(),
                meeting_id: print.source.meeting_id,
                doubt,
                stretch: parts
                    .into_iter()
                    .max_by(|x, y| length(x).total_cmp(&length(y))),
            });
        }
    }
    Ok(out)
}

/// What is wrong with `print` of `person` as `meeting` stands, and where;
/// `None` when it holds the person's speech.
fn examine(
    meeting: &Meeting,
    person: &PersonId,
    print: &Voiceprint,
) -> Option<(SavedVoiceDoubt, Vec<[f64; 2]>)> {
    let source = &print.source;
    let mut speakers = meeting.speakers.iter();
    let owner = speakers.find(|s| sample_of_speaker(print, meeting, s.id, None));
    // A manifest hint names no speaker: only names the user gave refute it.
    let track = owner.map(|s| &s.track).or(source.speaker_track.as_ref());
    let located = owner.is_some()
        || source.kind == VoiceprintKind::Hint && (track.is_some() || meeting.tracks.len() <= 1);
    let recording = meeting.recording.as_ref().map(|r| &r.sha256);
    let audio: Vec<_> = source.audio_ranges().map(|r| r.map(f64::from)).collect();
    let length = seconds(&ranges::subtract_ranges(&audio, &[]));
    if !located || length <= 0.0 || source.sha256.as_ref().is_some_and(|s| Some(s) != recording) {
        return Some((SavedVoiceDoubt::Unchecked, Vec::new()));
    }

    let shown = owner.map(|s| effective_speaker(meeting, s.id));
    let is_other = |id: SpeakerId| {
        let speaker = meeting.speaker(effective_speaker(meeting, id));
        speaker.is_some_and(|s| match s.named_person() {
            Some(name) if name == person => false,
            Some(_) if s.assignment == Assignment::Confirmed => true,
            _ => shown.is_some_and(|shown| shown != s.id),
        })
    };
    let on_track = |t: &String| track.is_none_or(|track| track == t);
    let (mut own, mut others, mut clear) = (Vec::new(), Vec::new(), Vec::new());
    for s in meeting.speakers.iter().filter(|s| on_track(&s.track)) {
        if is_other(s.id) {
            others.extend(s.clean_speech.iter().map(|&[a, b]| (a, b)));
        } else {
            clear.extend(learnable_speech(meeting, s.id));
        }
    }
    let lines = effective_attribution(meeting);
    for (segment, line) in meeting.segments.iter().zip(&lines) {
        let list = match line.line_person() {
            _ if !on_track(&segment.track) => continue,
            Some(name) if name == person => &mut own,
            None if !segment.speaker.is_some_and(is_other) => continue,
            _ => &mut others,
        };
        list.push((segment.start, segment.end));
    }
    // A line the user gave to this person is theirs whatever voice it had.
    let rest = ranges::subtract_ranges(&audio, &own);
    let other = ranges::intersect_ranges(&rest, &others);
    if !continues_turn(0.0, seconds(&other)) {
        return Some((SavedVoiceDoubt::OtherVoice, other));
    }
    owner?;
    clear.extend(others);
    let pause = ranges::subtract_ranges(&rest, &clear);
    let pause_s = seconds(&pause);
    (pause_s >= MIN_PAUSE_SHARE * length && !continues_turn(0.0, pause_s))
        .then_some((SavedVoiceDoubt::Pause, pause))
}

fn seconds(ranges: &[[f64; 2]]) -> f64 {
    ranges.iter().map(|[a, b]| b - a).sum()
}

/// Keeps a sample with the doubt `decision` was shown; `false` when it names
/// no doubt of this check.
pub(super) fn keep(
    tx: &mut WriteTx<'_>,
    decision: &SampleOutlierDecision,
    model: &str,
) -> Result<bool> {
    let lib = tx.library().clone();
    let person = &decision.person_id;
    let found = check_saved_voices(&lib, Some(person), model)?;
    let mut open = found.samples.iter().filter(|s| s.is_open());
    if !open.any(|s| s.decision == *decision) {
        return Ok(false);
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person)?;
    }
    let mut kept = checks::read_kept(&lib, person)?;
    let (key, value) = checks::saved_voice_entry(decision);
    kept.insert(key, value);
    checks::write_kept(tx, person, &kept)?;
    Ok(true)
}
