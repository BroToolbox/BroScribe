//! Checks saved voice samples against what their meetings say now. A sample
//! from an earlier version, or from before a line was corrected, can hold
//! someone else's speech or a long pause. Reads files, never audio.
use std::{collections::BTreeMap, iter, sync::Arc};

use serde::Serialize;

use super::{
    SampleOutlierDecision, SegmentAttribution, UserSpeakerEvidence, attribution::continues_turn,
    effective_attribution, effective_speaker, has_saved_speech, holds_own_speech,
    identity_checks as checks, identity_review::review_revision, learnable_speech,
    review_voice_files::read_person_name, sample_of_speaker, transcript_edits as ranges,
};
use crate::{
    Library, MeetingId, PersonId, Result, SpeakerId, WriteTx,
    schema::{Assignment, Meeting, Strength, Voiceprint, VoiceprintKind},
};

/// Silence counts from this share of the sample (*verify*): earlier versions
/// joined turns over every silence, so nearly all their samples hold some.
const MIN_PAUSE_SHARE: f64 = 0.25;

/// Starts the revision of a decision on this check, unlike one on the sound.
pub(super) const REVISION: &str = "saved-voice:";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedVoiceDoubt {
    /// Speech of another voice, or a line given to another person.
    OtherVoice,
    /// A long part without the person's clear speech.
    Pause,
    /// Its meeting, recording, track or speaker is not known.
    Unchecked,
}

/// A confirmed voice sample to listen to, or one that cannot be checked.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SavedVoice {
    pub person_id: PersonId,
    pub person_name: String,
    pub sample_id: String,
    /// For [`super::keep_sample_outlier`]. An unchecked sample has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub meeting_id: Option<MeetingId>,
    pub doubt: SavedVoiceDoubt,
    /// The longest part in doubt, in meeting seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stretch: Option<[f64; 2]>,
    /// The user kept the sample with this doubt.
    pub kept: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SavedVoices {
    pub samples: Vec<SavedVoice>,
    /// Samples compared with their meeting, those without a doubt included.
    pub checked: usize,
    pub unreadable_profiles: usize,
}

type Profile = (PersonId, Arc<str>, checks::Kept);

/// A profile, and its confirmed samples of `model` that a meeting can refute.
/// Not those checked elsewhere: a single line's, or from a meeting app.
fn load(lib: &Library, id: &PersonId, model: &str) -> Result<(Profile, Vec<Voiceprint>)> {
    use VoiceprintKind::{Auto, Confirmation, Hint, LiveConfirmation};
    let mut prints = lib.load_own_voiceprints(id)?.embeddings;
    prints.retain(|p| {
        p.model == model
            && p.strength == Strength::Confirmed
            && p.source.line.is_none()
            && matches!(p.source.kind, Auto | Confirmation | Hint | LiveConfirmation)
    });
    let kept = checks::read_kept(lib, id)?;
    Ok(((id.clone(), read_person_name(lib, id)?, kept), prints))
}

/// Checks the confirmed samples learned from meetings, of `person` or of
/// everyone.
pub fn check_saved_voices(
    lib: &Library,
    person: Option<&PersonId>,
    model: &str,
) -> Result<SavedVoices> {
    let mut out = SavedVoices::default();
    let mut people = Vec::new();
    // By meeting, so that each is read once and one is held at a time.
    let mut by_meeting = BTreeMap::<_, Vec<(usize, Voiceprint)>>::new();
    let ids = match person {
        Some(id) => vec![id.clone()],
        None => checks::active_person_ids(lib)?,
    };
    for id in ids {
        match load(lib, &id, model) {
            Ok((profile, prints)) => {
                for print in prints {
                    let slot = by_meeting.entry(print.source.meeting_id.clone());
                    slot.or_default().push((people.len(), print));
                }
                people.push(profile);
            }
            Err(error) if person.is_some() => return Err(error),
            Err(_) => out.unreadable_profiles += 1,
        }
    }
    let lookup = lib.meeting_lookup_tolerant()?;
    for (id, prints) in by_meeting {
        let meeting = id.and_then(|id| lookup.load_without_words(&id).ok());
        let lines = meeting.as_ref().map(effective_attribution);
        let meeting = meeting.as_ref().zip(lines.as_deref());
        for (ix, print) in prints {
            let found = examine(meeting, &people[ix], &print)?;
            out.checked += usize::from(found.as_ref().is_none_or(|f| f.revision.is_some()));
            out.samples.extend(found);
        }
    }
    out.samples.sort_by_cached_key(|s| {
        (
            s.person_name.clone(),
            s.person_id.clone(),
            s.sample_id.clone(),
        )
    });
    Ok(out)
}

/// What is wrong with `print` as its meeting stands; `None` when naming would
/// learn it today.
fn examine(
    meeting: Option<(&Meeting, &[SegmentAttribution])>,
    (person, name, kept): &Profile,
    print: &Voiceprint,
) -> Result<Option<SavedVoice>> {
    let source = &print.source;
    let mut found = SavedVoice {
        person_id: person.clone(),
        person_name: name.to_string(),
        sample_id: print.id.clone(),
        revision: None,
        meeting_id: source.meeting_id.clone(),
        doubt: SavedVoiceDoubt::Unchecked,
        stretch: None,
        kept: false,
    };
    let Some((meeting, lines)) = meeting else {
        return Ok(Some(found));
    };
    // The recording by its digest or that of the file it was made from.
    let same_recording = source.sha256.is_none()
        || meeting.recording.as_ref().is_some_and(|r| {
            source.sha256.as_ref() == Some(&r.sha256) || source.sha256 == r.source_sha256
        });
    // The track by its mark, its speaker, or because there is only one.
    let recorded = source.speaker_id.and_then(|id| meeting.speaker(id));
    let recorded = recorded.filter(|_| source.speaker_namespace == meeting.speaker_namespace);
    let track = source.speaker_track.as_ref().or(recorded.map(|s| &s.track));
    let on_track = |t: &String| track.is_none_or(|track| track == t);
    let speakers = || meeting.speakers.iter().filter(|s| on_track(&s.track));
    let owner = speakers().find(|s| sample_of_speaker(print, meeting, s.id, None));
    let audio: Vec<_> = source.audio_ranges().map(|r| r.map(f64::from)).collect();
    let length = seconds(&ranges::subtract_ranges(&audio, &[]));
    // A manifest hint names no speaker: only names the user gave refute it.
    if !same_recording
        || (track.is_none() && meeting.tracks.len() > 1)
        || (owner.is_none() && source.kind != VoiceprintKind::Hint)
        || length <= 0.0
    {
        return Ok(Some(found));
    }

    // Only stretches that naming would refuse today, by its own check.
    let evidence = UserSpeakerEvidence::of_with_attribution(meeting, lines);
    let mut refused: Vec<_> = source.audio_ranges().collect();
    refused.retain(|&range| {
        let [start, end] = range.map(f64::from);
        owner.is_none_or(|s| {
            !holds_own_speech(meeting, s.id, iter::once(range))
                || !evidence.allows_sample(s.id, person, start, end)
        })
    });
    if refused.is_empty() {
        return Ok(None);
    }
    let shown = owner.map(|s| effective_speaker(meeting, s.id));
    // `None` for a voice of this person, else whom the user named it.
    let other = |id: SpeakerId| {
        let speaker = meeting.speaker(effective_speaker(meeting, id))?;
        match speaker.named_person() {
            Some(name) if name == person => None,
            Some(name) if speaker.assignment == Assignment::Confirmed => Some(Some(name)),
            _ => shown.is_some_and(|s| s != speaker.id).then_some(None),
        }
    };
    let (mut own, mut given, mut others) = (Vec::new(), Vec::new(), Vec::new());
    for s in speakers() {
        match other(s.id) {
            Some(who) => others.extend(s.clean_speech.iter().map(|&[a, b]| ((a, b), who))),
            None => own.extend(learnable_speech(meeting, s.id)),
        }
    }
    for (segment, line) in meeting.segments.iter().zip(lines) {
        let range = (segment.start, segment.end);
        match line.line_person() {
            _ if !on_track(&segment.track) => {}
            Some(name) if name == person => given.push(range),
            Some(name) => others.push((range, Some(name))),
            None => {
                others.extend(segment.speaker.and_then(other).map(|who| (range, who)));
                // Two voices at once are no clear speech of either.
                let both = segment.speech_overlap.iter().filter(|_| owner.is_some());
                others.extend(both.map(|&[a, b]| ((a, b), None)));
            }
        }
    }
    let voices: Vec<_> = others.iter().map(|&(range, _)| range).collect();
    own.extend(&voices);
    let (mut heard, mut quiet) = (Vec::new(), Vec::new());
    for stretch in refused {
        let rest = ranges::subtract_ranges(&[stretch.map(f64::from)], &given);
        let part = ranges::intersect_ranges(&rest, &voices);
        if !continues_turn(0.0, seconds(&part)) {
            heard.extend(part);
        } else if owner.is_some_and(|s| has_saved_speech(meeting, &s.track)) {
            quiet.extend(ranges::subtract_ranges(&rest, &own));
        }
    }
    let parts = if !heard.is_empty() {
        found.doubt = SavedVoiceDoubt::OtherVoice;
        heard
    } else if !quiet.is_empty() && seconds(&quiet) >= MIN_PAUSE_SHARE * length {
        found.doubt = SavedVoiceDoubt::Pause;
        quiet
    } else {
        return Ok(None);
    };
    // Who the voices are is part of what a Keep accepts, but never shown.
    others.retain(|&((a, b), _)| parts.iter().any(|&[from, to]| a < to && from < b));
    let revision = review_revision(&(&print.id, track, &audio, &parts, others))?;
    let revision = format!("{REVISION}{revision}");
    let (key, value) = checks::saved_voice_entry(print, &revision);
    found.kept = kept.get(&key) == Some(&value);
    found.revision = Some(revision);
    let longest = |x: &[f64; 2], y: &[f64; 2]| (x[1] - x[0]).total_cmp(&(y[1] - y[0]));
    found.stretch = parts.into_iter().max_by(longest);
    Ok(Some(found))
}

fn seconds(ranges: &[[f64; 2]]) -> f64 {
    ranges.iter().map(|[a, b]| b - a).sum()
}

/// Keeps a sample with the doubt `decision` was shown. Reads only that sample
/// and its meeting.
pub(super) fn keep(
    tx: &mut WriteTx<'_>,
    decision: &SampleOutlierDecision,
    model: &str,
) -> Result<()> {
    let lib = tx.library().clone();
    let person = &decision.person_id;
    let (mut profile, prints) = load(&lib, person, model)?;
    let print = prints.iter().find(|p| p.id == decision.sample_id);
    let print = print.ok_or_else(checks::sample_changed)?;
    let id = print.source.meeting_id.as_ref();
    let meeting = id.and_then(|id| lib.load_meeting(id).ok());
    let lines = meeting.as_ref().map(effective_attribution);
    let found = examine(meeting.as_ref().zip(lines.as_deref()), &profile, print)?;
    let shown = |f: &SavedVoice| f.revision.as_ref() == Some(&decision.revision);
    let found = found.filter(shown).ok_or_else(checks::sample_changed)?;
    if found.kept {
        return Ok(());
    }
    if let Some(edit) = &mut tx.review_edit {
        edit.person(&lib, person)?;
    }
    let (key, value) = checks::saved_voice_entry(print, &decision.revision);
    profile.2.insert(key, value);
    checks::write_kept(tx, person, &profile.2)
}
