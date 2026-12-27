//! Checks saved voice samples against what their meetings say now. A sample
//! from an earlier version, or from before a line was corrected, can hold
//! someone else's speech or a long pause. Reads files, never audio.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use serde::Serialize;

use super::{
    SampleOutlierDecision, SegmentAttribution, UserSpeakerEvidence, attribution::continues_turn,
    effective_attribution, effective_rejections, effective_speaker, has_saved_speech,
    identity_checks as checks, identity_review::review_revision, is_own_speech, learnable_speech,
    review_voice_files::read_person_name, sample_of_speaker, transcript_edits as ranges,
};
use crate::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId,
    schema::{
        Assignment, Meeting, Speaker, Strength, Voiceprint, VoiceprintKind, VoiceprintSource,
    },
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
    /// Profiles behind the totals, including those with only clean comparisons.
    /// Used to invalidate the running app's snapshot after a merge or forget.
    #[serde(skip)]
    pub contributors: BTreeSet<PersonId>,
    /// Samples compared with their meeting, those without a doubt included.
    pub checked: usize,
    /// Meetings of samples that are there but cannot be read.
    pub unreadable_meetings: usize,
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
    check_saved_voices_while(lib, person, model, || Ok(()))
}

/// [`check_saved_voices`], ended by an error of `go_on` before the next
/// profile or meeting.
pub fn check_saved_voices_while(
    lib: &Library,
    person: Option<&PersonId>,
    model: &str,
    go_on: impl Fn() -> Result<()>,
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
        go_on()?;
        match load(lib, &id, model) {
            Ok((profile, prints)) => {
                if !prints.is_empty() {
                    out.contributors.insert(id);
                }
                for print in prints {
                    let slot = by_meeting.entry(print.source.meeting_id.clone());
                    slot.or_default().push((people.len(), print));
                }
                people.push(profile);
            }
            Err(error) if person.is_some() => return Err(error),
            Err(_) => {
                out.contributors.insert(id);
                out.unreadable_profiles += 1;
            }
        }
    }
    if by_meeting.is_empty() {
        return Ok(out);
    }
    let lookup = lib.meeting_lookup_tolerant()?;
    for (id, prints) in by_meeting {
        go_on()?;
        let meeting = match id.map(|id| lookup.load_without_words(&id)) {
            Some(Ok(meeting)) => Some(scene(meeting)),
            None | Some(Err(Error::NotFound(_))) => None,
            Some(Err(_)) => {
                out.unreadable_meetings += 1;
                None
            }
        };
        for (ix, print) in prints {
            let found = examine(meeting.as_ref(), &people[ix], &print)?;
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

/// The track of a sample by its mark, else its speaker's or the only one of its
/// meeting. Before tracks were listed there was one.
pub(super) fn track_of<'a>(
    meeting: Option<&'a Meeting>,
    source: &'a VoiceprintSource,
) -> Option<&'a str> {
    if source.speaker_track.is_some() {
        return source.speaker_track.as_deref();
    }
    let meeting = meeting?;
    let current = source.speaker_namespace == meeting.speaker_namespace;
    let speaker = source.speaker_id.filter(|_| current);
    let speaker = speaker.and_then(|id| meeting.speaker(id));
    let only = meeting.tracks.first().map_or("t0", |t| &t.id);
    let only = (meeting.tracks.len() <= 1).then_some(only);
    speaker.map(|s| s.track.as_str()).or(only)
}

/// A meeting with its lines, the user's names and each speaker's learnable
/// speech, computed once for all of its samples.
type Scene = (
    Meeting,
    Vec<SegmentAttribution>,
    UserSpeakerEvidence,
    BTreeMap<SpeakerId, Vec<(f64, f64)>>,
);

fn scene(meeting: Meeting) -> Scene {
    let lines = effective_attribution(&meeting);
    let evidence = UserSpeakerEvidence::of_with_attribution(&meeting, &lines);
    let speech = |s: &Speaker| (s.id, learnable_speech(&meeting, s.id));
    let speech = meeting.speakers.iter().map(speech).collect();
    (meeting, lines, evidence, speech)
}

/// What is wrong with `print` today; `None` when naming would learn it.
fn examine(
    scene: Option<&Scene>,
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
    let track = scene.and_then(|s| track_of(Some(&s.0), source));
    let Some(((meeting, lines, evidence, speech), track)) = scene.zip(track) else {
        return Ok(Some(found));
    };
    // The recording by its digest or that of the file it was made from.
    let same_recording = source.sha256.is_none()
        || meeting.recording.as_ref().is_some_and(|r| {
            source.sha256.as_ref() == Some(&r.sha256) || source.sha256 == r.source_sha256
        });
    let speakers = || meeting.speakers.iter().filter(|s| s.track == track);
    let owner = speakers().find(|s| sample_of_speaker(print, meeting, s.id, None));
    let audio: Vec<_> = source.audio_ranges().map(|r| r.map(f64::from)).collect();
    let length = seconds(&ranges::subtract_ranges(&audio, &[]));
    // A manifest hint names no speaker: only names the user gave refute it.
    if !same_recording || (owner.is_none() && source.kind != VoiceprintKind::Hint) || length <= 0.0
    {
        return Ok(Some(found));
    }

    let shown = owner.map(|s| effective_speaker(meeting, s.id));
    let rejected = shown.is_some_and(|s| effective_rejections(meeting, s).contains(person));
    // Whether a voice is someone else's, and the name the user gave it.
    let voice = |id: SpeakerId| {
        let speaker = meeting.speaker(effective_speaker(meeting, id));
        let name = speaker.and_then(Speaker::named_person);
        let named = speaker.is_some_and(|s| s.assignment == Assignment::Confirmed);
        let stranger = rejected || shown.is_some_and(|s| speaker.is_none_or(|v| v.id != s));
        let other = name != Some(person) && (named || stranger);
        (other, name.filter(|_| named))
    };
    let analysed = has_saved_speech(meeting, track);
    // What naming would refuse. An older analysis has only lines to go by.
    let mut refused: Vec<_> = source.audio_ranges().collect();
    refused.retain(|&range| {
        let [start, end] = range.map(f64::from);
        owner.is_none_or(|s| {
            voice(s.id).0
                || !(analysed && is_own_speech(&speech[&s.id], range))
                || !evidence.allows_sample(s.id, person, start, end)
        })
    });
    if refused.is_empty() {
        return Ok(None);
    }
    // Whose each stretch is: someone else's or not, or a line given to this
    // person. With the user's name, and apart from two voices at once.
    let (mut own, mut said, mut both) = (Vec::new(), Vec::new(), Vec::new());
    for s in speakers() {
        let (other, name) = voice(s.id);
        for &[a, b] in &s.clean_speech {
            said.push(((a, b), Some(other), name));
        }
        own.extend(speech[&s.id].iter().filter(|_| !other));
    }
    for (segment, line) in meeting.segments.iter().zip(lines) {
        if segment.track == track {
            let (other, name) = segment.speaker.map_or((false, None), voice);
            let given = line.line_person();
            let other = given.map_or(Some(other), |name| (name != person).then_some(true));
            said.push(((segment.start, segment.end), other, given.or(name)));
            if owner.is_some() {
                both.extend(segment.speech_overlap.iter().map(|&[a, b]| (a, b)));
            }
        }
    }
    let of = |other| -> Vec<_> {
        let said = said.iter().filter(|s| s.1 == other);
        said.map(|s| s.0).collect()
    };
    let (given, voices) = (of(None), of(Some(true)));
    own.extend(voices.iter().chain(&both));
    let (mut heard, mut quiet) = (Vec::new(), Vec::new());
    for stretch in refused {
        let stretch = [stretch.map(f64::from)];
        let rest = ranges::subtract_ranges(&stretch, &given);
        let mut part = ranges::intersect_ranges(&rest, &voices);
        part.extend(ranges::intersect_ranges(&stretch, &both));
        part = ranges::subtract_ranges(&part, &[]);
        if !continues_turn(0.0, seconds(&part)) {
            heard.extend(part);
        } else if owner.is_some() && analysed {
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
    // A Keep accepts every name the user gave to a voice in the sample.
    said.retain(|&((a, b), _, name)| {
        name.is_some() && audio.iter().any(|&[from, to]| a < to && from < b)
    });
    let revision = review_revision(&(&print.id, track, &audio, &parts, said))?;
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

/// How keeping the doubt of `decision` is saved and whether it is kept
/// already. Reads only that sample and its meeting.
pub(super) fn kept_entry(
    lib: &Library,
    decision: &SampleOutlierDecision,
    model: &str,
) -> Result<(String, checks::KeptValue, bool)> {
    let (profile, prints) = load(lib, &decision.person_id, model)?;
    let print = prints.iter().find(|p| p.id == decision.sample_id);
    let print = print.ok_or_else(checks::sample_changed)?;
    let id = print.source.meeting_id.as_ref();
    let meeting = id.and_then(|id| lib.load_meeting_without_words(id).ok());
    let found = examine(meeting.map(scene).as_ref(), &profile, print)?;
    let shown = |f: &SavedVoice| f.revision.as_ref() == Some(&decision.revision);
    let found = found.filter(shown).ok_or_else(checks::sample_changed)?;
    let (key, value) = checks::saved_voice_entry(print, &decision.revision);
    Ok((key, value, found.kept))
}
