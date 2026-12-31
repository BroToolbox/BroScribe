//! User-supplied line names and speaker rejections constrain every automatic name.

use std::{borrow::Cow, collections::BTreeMap};

use serde::{Deserialize, Serialize};

use super::{
    effective_attribution, effective_rejections, effective_speaker, effective_speakers,
    is_grouped_member, review_dismissed,
};
use crate::schema::{Voiceprint, VoiceprintKind};
use crate::{
    PersonId, SpeakerId,
    render::{PeopleLookup, voice_label},
    schema::{Meeting, Person, ReviewNote, ReviewSource, Speaker},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NamedLine {
    pub segment_id: u32,
    pub person_id: PersonId,
    pub start: f64,
    pub end: f64,
    pub live_decision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IdentityConflict {
    pub candidate: Option<PersonId>,
    pub lines: Vec<NamedLine>,
    pub rejected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlinked_caption: Option<String>,
}

impl IdentityConflict {
    /// The distinct people this conflict names: the candidate first, then
    /// the people of its lines in order.
    pub fn people(&self) -> impl Iterator<Item = &PersonId> {
        let mut seen = std::collections::BTreeSet::new();
        self.candidate
            .iter()
            .chain(self.lines.iter().map(|line| &line.person_id))
            .filter(move |id| seen.insert(*id))
    }

    pub(super) fn message_with_people(&self, speaker: SpeakerId, people: &PeopleLookup) -> String {
        self.message(speaker, &identity_conflict_labels(self.people(), people))
    }

    pub fn message(&self, speaker: SpeakerId, names: &BTreeMap<PersonId, String>) -> String {
        let name = |id: &PersonId| names.get(id).map_or("someone", String::as_str);
        let lines = self
            .lines
            .iter()
            .map(|line| {
                format!(
                    "{} at {}",
                    name(&line.person_id),
                    crate::render::format_hms(line.start)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let speaker = voice_label(speaker.number());
        if let Some(caption) = &self.unlinked_caption {
            return format!(
                "Review {speaker}. The meeting app showed {caption} and you named these lines {lines}."
            );
        }
        match (&self.candidate, self.rejected, lines.is_empty()) {
            (Some(person), true, false) => format!(
                "Review {speaker}. You ruled out {} and named these lines {lines}.",
                name(person)
            ),
            (Some(person), true, true) => format!(
                "Review {speaker}. You ruled out {} for this speaker.",
                name(person)
            ),
            (Some(person), false, _) => format!(
                "Review {speaker}. BroScribe found {} and you named these lines {lines}.",
                name(person)
            ),
            (None, _, _) => format!(
                "{speaker} still needs a name. You gave different names to these lines. {lines}."
            ),
        }
    }
}

/// Parts of a conflict label. Keep profile details separate from the
/// words added by a renderer, so the app can follow a language change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictName {
    pub name: Option<String>,
    pub is_self: bool,
    pub hint: Option<ConflictHint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictHint {
    Detail(String),
    You,
    Caption,
    Profile,
}

impl ConflictName {
    fn label(&self, id: &PersonId) -> String {
        let name = self
            .name
            .as_deref()
            .unwrap_or(if self.is_self { "Me" } else { "someone" });
        match &self.hint {
            None => name.to_owned(),
            Some(ConflictHint::Detail(hint)) => format!("{name} ({hint})"),
            Some(ConflictHint::You) => format!("{name} (you)"),
            Some(ConflictHint::Caption) => format!("{name} (from captions)"),
            Some(ConflictHint::Profile) => format!("{name} (profile {})", id.short_hex()),
        }
    }
}

/// Labels the distinct people named in one conflict using recognizable
/// profile details when they share a display name.
pub fn identity_conflict_labels<'a>(
    ids: impl IntoIterator<Item = &'a PersonId>,
    people: &PeopleLookup,
) -> BTreeMap<PersonId, String> {
    labels(&conflict_names(ids, people))
}

pub(super) fn labels(names: &BTreeMap<PersonId, ConflictName>) -> BTreeMap<PersonId, String> {
    names
        .iter()
        .map(|(id, name)| (id.clone(), name.label(id)))
        .collect()
}

/// The same disambiguators as [`identity_conflict_labels`], kept separate for localized displays.
pub fn conflict_names<'a>(
    ids: impl IntoIterator<Item = &'a PersonId>,
    people: &PeopleLookup,
) -> BTreeMap<PersonId, ConflictName> {
    let names: BTreeMap<_, _> = ids
        .into_iter()
        .map(|id| (id, people.display_name(id).unwrap_or("someone")))
        .collect();
    names
        .iter()
        .map(|(&id, &name)| {
            let peers = names
                .iter()
                .filter(|&(&other, &other_name)| other != id && other_name == name)
                .map(|(&other, _)| other);
            let person = people.get(id);
            let mut label = ConflictName {
                name: person
                    .filter(|p| !p.name.trim().is_empty())
                    .map(|p| p.name.clone()),
                is_self: person.is_some_and(|p| p.is_self),
                hint: None,
            };
            if peers.clone().next().is_none() {
                return (id.clone(), label);
            }
            let peers = peers.filter_map(|other| people.get(other));
            let hint = person.and_then(|person| {
                let unshared = |details: fn(&Person) -> &[String]| {
                    details(person)
                        .iter()
                        .map(|detail| detail.trim())
                        .find(|detail| {
                            let folded = detail.to_lowercase();
                            !folded.is_empty()
                                && !peers.clone().any(|other| {
                                    details(other)
                                        .iter()
                                        .any(|shared| shared.trim().to_lowercase() == folded)
                                })
                        })
                };
                unshared(|p| &p.emails)
                    .or_else(|| unshared(|p| &p.aliases))
                    .map(|detail| ConflictHint::Detail(detail.to_owned()))
                    .or_else(|| {
                        (person.is_self && !peers.clone().any(|p| p.is_self))
                            .then_some(ConflictHint::You)
                    })
                    .or_else(|| {
                        (person.needs_review && !peers.clone().any(|p| p.needs_review))
                            .then_some(ConflictHint::Caption)
                    })
            });
            label.hint = Some(hint.unwrap_or(ConflictHint::Profile));
            (id.clone(), label)
        })
        .collect()
}

/// The stored conflict when the speaker is currently shown in review.
pub fn visible_identity_conflict<'a>(
    meeting: &Meeting,
    speaker: &'a Speaker,
) -> Option<&'a IdentityConflict> {
    speaker.identity_conflict.as_ref().filter(|_| {
        !is_grouped_member(meeting, speaker.id) && !review_dismissed(meeting, speaker.id)
    })
}

/// Display saved notes at their one-based positions and render current voice
/// conflicts as notes without a checkable position.
pub fn visible_review_notes<'a>(
    meeting: &'a Meeting,
    people: &'a PeopleLookup,
) -> impl Iterator<Item = (Option<usize>, Cow<'a, ReviewNote>)> {
    meeting
        .review_notes
        .iter()
        .enumerate()
        .filter(|(_, note)| note.source != ReviewSource::SpeakerIdentity)
        .map(|(i, note)| (Some(i + 1), Cow::Borrowed(note)))
        .chain(identity_conflicts(meeting).map(|(speaker, conflict)| {
            let note = ReviewNote {
                source: ReviewSource::SpeakerIdentity,
                text: conflict.message_with_people(speaker, people),
            };
            (None, Cow::Owned(note))
        }))
}

fn identity_conflicts(meeting: &Meeting) -> impl Iterator<Item = (SpeakerId, &IdentityConflict)> {
    effective_speakers(meeting)
        .filter_map(|speaker| Some((speaker.id, visible_identity_conflict(meeting, speaker)?)))
}

/// Indexes the user's line attributions once, by the raw and shown speakers.
/// Speaker grouping never bypasses another member's user evidence.
pub struct UserSpeakerEvidence {
    raw: BTreeMap<SpeakerId, Vec<NamedLine>>,
    shown: BTreeMap<SpeakerId, Vec<NamedLine>>,
}

impl UserSpeakerEvidence {
    pub fn of(meeting: &Meeting) -> Self {
        if meeting.utterance_people.is_empty() {
            return Self {
                raw: BTreeMap::new(),
                shown: BTreeMap::new(),
            };
        }
        let attribution = effective_attribution(meeting);
        Self::of_with_attribution(meeting, &attribution)
    }

    pub fn of_with_attribution(
        meeting: &Meeting,
        attribution: &[super::SegmentAttribution],
    ) -> Self {
        let mut raw = BTreeMap::<_, Vec<_>>::new();
        let mut shown = BTreeMap::<_, Vec<_>>::new();
        if !meeting.utterance_people.is_empty() {
            for (segment, attribution) in meeting.segments.iter().zip(attribution) {
                if !crate::transcript::has_text(&segment.text) {
                    continue;
                }
                let (Some(speaker), Some(person)) = (segment.speaker, attribution.line_person())
                else {
                    continue;
                };
                let line = NamedLine {
                    segment_id: segment.id,
                    person_id: person.clone(),
                    start: segment.start,
                    end: segment.end,
                    live_decision: attribution.live_decision,
                };
                shown
                    .entry(effective_speaker(meeting, speaker))
                    .or_default()
                    .push(line.clone());
                raw.entry(speaker).or_default().push(line);
            }
        }
        Self { raw, shown }
    }

    pub fn raw_lines(&self, speaker: SpeakerId) -> &[NamedLine] {
        self.raw.get(&speaker).map_or(&[], Vec::as_slice)
    }

    pub fn lines(&self, shown: SpeakerId) -> &[NamedLine] {
        self.shown.get(&shown).map_or(&[], Vec::as_slice)
    }

    pub fn has_live_line(&self, shown: SpeakerId) -> bool {
        self.lines(shown)
            .iter()
            .any(|line| line.live_decision.is_some())
    }

    /// Pass `None` to check whether the user's decisions disagree with each other.
    pub fn conflict(
        &self,
        meeting: &Meeting,
        speaker: SpeakerId,
        candidate: Option<&PersonId>,
    ) -> Option<IdentityConflict> {
        let shown = effective_speaker(meeting, speaker);
        let rejected = candidate.is_some_and(|p| effective_rejections(meeting, shown).contains(p));
        Self::conflict_for(self.lines(shown), candidate, rejected)
    }

    /// Whether user or live line evidence on `speaker`'s shown group
    /// contradicts `person` (excluding rejection-only conflicts, which
    /// withdraw weak samples only while [`Self::allows_voiceprint`] excludes
    /// rejected confirmed reader samples from matching).
    pub fn has_line_conflict(
        &self,
        meeting: &Meeting,
        speaker: SpeakerId,
        person: &PersonId,
    ) -> bool {
        let shown = effective_speaker(meeting, speaker);
        self.lines(shown)
            .iter()
            .any(|line| &line.person_id != person)
    }

    pub(super) fn raw_conflict(
        &self,
        speaker: &Speaker,
        candidate: Option<&PersonId>,
    ) -> Option<IdentityConflict> {
        let rejected = candidate.is_some_and(|p| speaker.rejected_person_ids.contains(p));
        Self::conflict_for(self.raw_lines(speaker.id), candidate, rejected)
    }

    fn conflict_for(
        lines: &[NamedLine],
        candidate: Option<&PersonId>,
        rejected: bool,
    ) -> Option<IdentityConflict> {
        let different_names = lines
            .first()
            .is_some_and(|first| lines.iter().any(|line| line.person_id != first.person_id));
        if different_names
            || rejected
            || candidate.is_some_and(|p| lines.iter().any(|line| &line.person_id != p))
        {
            return Some(IdentityConflict {
                candidate: candidate.cloned(),
                lines: lines.to_vec(),
                rejected,
                unlinked_caption: None,
            });
        }
        None
    }

    /// Explicit speaker naming is allowed, but its samples cannot include
    /// audio from lines the user attributed to another person.
    pub fn allows_sample(
        &self,
        speaker: SpeakerId,
        person: &PersonId,
        start: f64,
        end: f64,
    ) -> bool {
        self.raw_lines(speaker).iter().all(|line| {
            &line.person_id == person
                || line.end.min(end) - line.start.max(start) <= crate::live_identity::ROUNDING_S
        })
    }

    /// Re-embedding follows the original sample's source and rechecks it
    /// against current user evidence before also teaching the new model.
    pub fn allows_voiceprint(
        &self,
        meeting: &Meeting,
        print: &Voiceprint,
        person: &PersonId,
    ) -> bool {
        let kind = print.source.kind;
        if print.source.line.is_some() {
            return super::attribution::line_sample_supported(meeting, print, person);
        }
        if matches!(kind, VoiceprintKind::Hint | VoiceprintKind::Enrollment) {
            return true;
        }
        let reader = matches!(kind, VoiceprintKind::Captions | VoiceprintKind::UiActivity);
        let mut owns_audio = !reader;
        let speakers = meeting
            .speakers
            .iter()
            .filter(|s| super::sample_of_speaker(print, meeting, s.id, None));
        for speaker in speakers {
            // Even a restored reader sample must respect a dispute or
            // a subsequent explicit confirmation of a different person.
            if reader
                && (speaker.has_caption_hold()
                    || (speaker.assignment == crate::schema::Assignment::Confirmed
                        && speaker.named_person().is_some_and(|shown| shown != person)))
            {
                return false;
            }
            if reader && super::sample_matches_speech(meeting, speaker, print) {
                owns_audio = true;
            }
            // A member's own name is frozen. Even a suggested member can
            // hold a reader sample promoted by agreement across meetings.
            if reader
                && is_grouped_member(meeting, speaker.id)
                && meeting
                    .speaker(effective_speaker(meeting, speaker.id))
                    .is_some_and(|shown| {
                        shown.has_caption_hold()
                            || shown.named_person().is_some_and(|id| id != person)
                    })
            {
                return false;
            }
            if matches!(
                kind,
                VoiceprintKind::Auto
                    | VoiceprintKind::Captions
                    | VoiceprintKind::UiActivity
                    | VoiceprintKind::LiveConfirmation
            ) && speaker.assignment != crate::schema::Assignment::Confirmed
                && self.conflict(meeting, speaker.id, Some(person)).is_some()
            {
                return false;
            }
            // A reader sample on the kept speaker may include a member's
            // turns, even after the user confirms the group name.
            if !super::sample_speakers(meeting, speaker.id, kind).all(|id| {
                print
                    .source
                    .audio_ranges()
                    .all(|[a, b]| self.allows_sample(id, person, f64::from(a), f64::from(b)))
            }) {
                return false;
            }
        }
        owns_audio
    }
}
