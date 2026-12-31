//! Read-only explanation of a current meeting-app suggestion. The reader
//! and the publisher share alignment and the checks for forgotten identities.
//! No names from the journal, raw events or identity scores leave this view.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use broscribe_core::ledger::Store;
use broscribe_core::schema::{self, Assignment, AutoNameSource, Meeting, Person};
use broscribe_core::{Error, Library, Result, SpeakerId, ops};
use serde::Serialize;

use crate::alignment::{Candidate, Setup};
use crate::captions::folded_name;
use crate::{
    ActivityAligner, ActivityAlignment, ActivityMethod, ActivitySignal, ActivitySource,
    RosterEvent, RosterMember, SpeakerTurn,
};

/// Self display names and aliases gathered from People and the session roster,
/// for behavioural and label-based self exclusion during UI activity alignment.
pub fn self_names_for(people: &[schema::Person], roster: &[RosterMember]) -> Vec<String> {
    let mut names = Vec::new();
    for person in people.iter().filter(|p| p.is_self) {
        names.push(person.name.clone());
        names.extend(person.aliases.iter().cloned());
    }
    for member in roster.iter().filter(|m| m.is_self) {
        names.push(member.name.clone());
    }
    names
}

/// Aligns verified `captions.jsonl` bytes (speaker-activity and legacy
/// active-speaker events) against `meeting`'s diarized speaker turns.
pub fn align_activity(
    captions: Option<&[u8]>,
    meeting: &Meeting,
    setup: Setup,
    self_names: &[String],
) -> Result<ActivityAlignment> {
    align_grouped_activity(captions, meeting, setup, self_names, &[])
}

fn automatic_members(groups: &[schema::SpeakerGroup]) -> BTreeMap<SpeakerId, SpeakerId> {
    groups
        .iter()
        .filter(|g| matches!(g.origin, schema::GroupOrigin::Auto { .. }))
        .flat_map(|g| g.members.iter().map(|&id| (id, g.kept)))
        .collect()
}

/// A combined vote borrows the other speakers' audio. Check their current
/// identities, not the folded copy made before caption names were applied.
pub fn members_allow_activity(
    meeting: &Meeting,
    kept: SpeakerId,
    person: &broscribe_core::PersonId,
) -> bool {
    meeting.speaker_groups.iter().any(|g| {
        g.kept == kept
            && matches!(g.origin, schema::GroupOrigin::Auto { .. })
            && g.members.iter().all(|&id| {
                meeting.speaker(id).is_some_and(|s| {
                    !matches!(s.assignment, Assignment::Auto | Assignment::Confirmed)
                        && !s.has_caption_hold()
                        && s.identity_conflict.is_none()
                        && !s.rejected_person_ids.contains(person)
                })
            })
    })
}

/// Replay against the original diarized turns, even when testing the
/// combined evidence for a provisional automatic group.
pub fn align_grouped_activity(
    captions: Option<&[u8]>,
    meeting: &Meeting,
    setup: Setup,
    self_names: &[String],
    groups: &[schema::SpeakerGroup],
) -> Result<ActivityAlignment> {
    let Some(captions) = captions else {
        return Ok(ActivityAlignment::default());
    };
    let (aligner, turns) = activity_input(captions, meeting)?;
    Ok(aligner.align_grouped(&turns, setup, self_names, &automatic_members(groups)))
}

fn activity_input(
    captions: &[u8],
    meeting: &Meeting,
) -> Result<(ActivityAligner, Vec<SpeakerTurn>)> {
    use crate::{ReaderEvent, alignment::Track as ReaderTrack};
    let mut aligner = ActivityAligner::default();
    let mut saw_activity = false;
    let mut legacy_active = Vec::new();
    use std::io::BufRead;
    for line in captions.lines() {
        let line = line.map_err(|e| Error::Schema(format!("captions: {e}")))?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<ReaderEvent>(&line) else {
            continue;
        };
        match event {
            ReaderEvent::SpeakerActivity(activity) if activity.start_s <= meeting.duration_s => {
                saw_activity = true;
                aligner.ingest(activity);
            }
            ReaderEvent::ActiveSpeaker(active) if active.observed_s <= meeting.duration_s => {
                legacy_active.push(active);
            }
            _ => {}
        }
    }
    // Use legacy `ActiveSpeaker` events only for older journals that lack
    // `SpeakerActivity` intervals; otherwise a multi-speaker banner such as
    // "Ana, Marco" would be counted alongside the split per-speaker intervals.
    if !saw_activity {
        for active in &legacy_active {
            aligner.ingest_legacy_active(active);
        }
    }
    if aligner.is_empty() {
        return Ok((aligner, Vec::new()));
    }
    let turns: Vec<SpeakerTurn> = meeting
        .segments
        .iter()
        .filter_map(|s| {
            // A line without an identified voice still occupies the audio.
            // Treat a marked line as a whole, just as transcript attribution does.
            if s.speaker.is_none() || !s.speech_overlap.is_empty() {
                aligner.exclude_speech(s.start, s.end);
            }
            s.speaker.map(|speaker_id| SpeakerTurn {
                speaker_id,
                track: if s.track == "mic" {
                    ReaderTrack::Mic
                } else {
                    ReaderTrack::System
                },
                start_s: s.start,
                end_s: s.end,
            })
        })
        .collect();
    Ok((aligner, turns))
}

/// The meeting's own participant that an earlier naming from `evidence`
/// (`captions` or `ui_activity`) linked under `name`. Its `person_id` is
/// cleared when that person was forgotten.
pub fn reader_participant<'a>(
    meeting: &'a Meeting,
    name: &str,
    evidence: &str,
) -> Option<&'a schema::Participant> {
    prior_link(meeting, name, evidence)
        .unique()
        .filter(|row| row.evidence.iter().any(|e| e == evidence))
}

/// Only a merge marks a row created by naming alone as self. A calendar
/// or attendance row could already have been self when it gained the tag.
pub fn merged_into_self(link: &schema::Participant) -> bool {
    link.is_self
        && !link.evidence.is_empty()
        && link
            .evidence
            .iter()
            .all(|e| e == "captions" || e == "ui_activity")
}

/// Repeated observations of one link are harmless. Never select by row
/// order when a link was cleared, points elsewhere or has different proof.
fn prior_link<'a>(
    meeting: &'a Meeting,
    name: &str,
    evidence: &str,
) -> Candidate<&'a schema::Participant> {
    let name = folded_name(name);
    if name.is_empty() {
        return Candidate::Ambiguous;
    }
    let mut prior: Option<&schema::Participant> = None;
    let mut own = None;
    for row in &meeting.participants {
        let same_source = row.evidence.iter().any(|e| e == evidence);
        // A conflict blocks both readers. Otherwise only the source
        // that made the link can reuse it after a rename.
        if !same_source
            && !row
                .evidence
                .iter()
                .any(|e| e == "captions" || e == "ui_activity")
        {
            continue;
        }
        if !row.name.as_deref().is_some_and(|n| folded_name(n) == name) {
            continue;
        }
        if let Some(first) = prior
            && (row.person_id != first.person_id
                || merged_into_self(row) != merged_into_self(first))
        {
            return Candidate::Ambiguous;
        }
        prior = Some(row);
        if same_source {
            own = Some(row);
        }
    }
    own.or(prior).map_or(Candidate::Unknown, Candidate::One)
}

/// Return the reader's own link for forget checks and the identity it can
/// support. Explicit self captions bypass remote labels.
pub fn reader_match<'m, 'p>(
    meeting: &'m Meeting,
    remote_name: Option<&str>,
    evidence: &str,
    people: &'p [Person],
    lookup: impl FnOnce() -> Candidate<&'p Person>,
) -> (Candidate<&'m schema::Participant>, Candidate<&'p Person>) {
    use Candidate::{Ambiguous, One, Unknown};
    let prior = remote_name.map_or(Unknown, |name| prior_link(meeting, name, evidence));
    match prior {
        Unknown => (Unknown, lookup()),
        Ambiguous => (Ambiguous, Ambiguous),
        One(row) if row.evidence.iter().any(|e| e == evidence) => {
            let person = row
                .person_id
                .as_ref()
                .and_then(|id| people.iter().find(|p| p.id == *id));
            (prior, person.map_or(Ambiguous, One))
        }
        // The other reader can veto a conflicting lookup, but cannot
        // supply a match. Require independent agreement, even on replay.
        One(other) => match lookup() {
            One(p) if other.person_id.as_ref() == Some(&p.id) => (Unknown, One(p)),
            _ => (Ambiguous, Ambiguous),
        },
    }
}

pub fn activity_participant<'a>(
    meeting: &'a Meeting,
    naming: &crate::ActivityNaming,
) -> Option<&'a schema::Participant> {
    reader_participant(meeting, &naming.name, "ui_activity")
}

/// A prior participant link takes precedence over a fresh name match. For
/// unlinked names also check the original label and matching roster emails.
pub fn identity_is_current(
    lib: &Library,
    meeting: &Meeting,
    roster: &[RosterMember],
    unlinked: Option<(&str, bool)>,
    person: Option<&Person>,
) -> Result<bool> {
    let mut keys = Vec::new();
    let mut names = Vec::new();
    if let Some((raw, is_self)) = unlinked {
        let name = folded_name(raw);
        names.push(raw);
        keys.extend(is_self.then_some("self"));
        keys.extend(
            roster
                .iter()
                .filter(|r| folded_name(&r.name) == name)
                .filter_map(|r| r.email.as_deref()),
        );
    }
    if let Some(p) = person {
        keys.push(p.id.as_str());
        keys.extend(p.emails.iter().map(String::as_str));
        names.extend(
            std::iter::once(&p.name)
                .chain(&p.aliases)
                .map(String::as_str),
        );
    }
    for key in keys {
        if ops::forgotten_since(lib, key)?.is_some_and(|at| at >= meeting.started_at) {
            return Ok(false);
        }
    }
    for name in names {
        if ops::name_forgotten_since(lib, name)?.is_some_and(|at| at >= meeting.started_at) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Coincident speech on the recording clock, not a probability of identity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ActivityEvidence {
    pub cues: BTreeMap<ActivitySignal, BTreeSet<ActivityMethod>>,
    pub overlap_s: f64,
    pub ranges: Vec<[f64; 2]>,
    /// Presence is never lag-adjusted.
    pub applied_lag_s: f64,
}

/// Reuse the people list only within one off-thread load of Review or a meeting.
pub struct EvidenceReader<'a> {
    lib: &'a Library,
    people: Option<Vec<Person>>,
}

impl<'a> EvidenceReader<'a> {
    pub fn new(lib: &'a Library) -> Self {
        Self { lib, people: None }
    }

    /// The caller supplies the directory and canonical meeting from the same
    /// read. Missing or unverified inputs must never expose an older identity.
    pub fn for_meeting(
        &mut self,
        dir: &Path,
        meeting: &Meeting,
    ) -> Result<BTreeMap<SpeakerId, ActivityEvidence>> {
        let mut evidence = BTreeMap::new();
        let candidates: BTreeMap<_, _> = ops::effective_speakers(meeting)
            .filter_map(|s| {
                if s.auto_source != Some(AutoNameSource::UiActivity) {
                    return None;
                }
                let person = match s.assignment {
                    Assignment::Suggested => &s.suggestion.as_ref()?.person_id,
                    Assignment::Auto => s.person_id.as_ref()?,
                    _ => return None,
                };
                (!ops::effective_rejections(meeting, s.id).contains(person))
                    .then_some((s.id, (person, s.assignment)))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(evidence);
        }
        let store = Store::library(self.lib.root());
        let Some(bytes) = store.read_meeting_sidecar(&meeting.id, dir, "captions.jsonl") else {
            return Ok(evidence);
        };
        let roster = match store.read_meeting_sidecar(&meeting.id, dir, "roster.json") {
            Some(data) => match serde_json::from_slice::<RosterEvent>(&data) {
                Ok(roster) => roster.members,
                Err(_) => return Ok(evidence),
            },
            None if broscribe_core::cleanup::present_or_unknown(&dir.join("roster.json")) => {
                return Ok(evidence);
            }
            None => Vec::new(),
        };
        let people = match &self.people {
            Some(people) => people,
            None => self.people.insert(self.lib.list_people()?),
        };
        let setup = match meeting.setup.as_deref() {
            Some("hybrid_room") => Setup::HybridRoom,
            Some("in_person") => Setup::InPerson,
            Some("headphones" | "bluetooth_call") => Setup::Headphones,
            _ => Setup::Speakerphone,
        };
        let (aligner, turns) = activity_input(&bytes, meeting)?;
        let self_names = self_names_for(people, &roster);
        // Replay ignores forgotten votes before testing whether an automatic
        // group can win as a whole. User merges never introduce a new vote.
        let kept = automatic_members(&meeting.speaker_groups);
        let mut fallback: BTreeSet<_> = kept
            .values()
            .copied()
            .filter(|id| candidates.contains_key(id))
            .collect();
        for folded in [false, true] {
            let alignment = if !folded {
                aligner.align(&turns, setup, &self_names)
            } else if fallback.is_empty() {
                break;
            } else {
                aligner.align_grouped(&turns, setup, &self_names, &kept)
            };
            for naming in alignment.namings {
                let id = naming.speaker_id;
                let root = kept.get(&id).copied().unwrap_or(id);
                if (folded && !fallback.contains(&id)) || !candidates.contains_key(&root) {
                    continue;
                }
                let (link, matched) =
                    reader_match(meeting, Some(&naming.name), "ui_activity", people, || {
                        crate::activity::activity_candidate(
                            &naming.name,
                            people,
                            &roster,
                            &meeting.participants,
                        )
                    });
                let linked = link.unique();
                let person = matched.unique();
                let unlinked =
                    matches!(link, Candidate::Unknown).then_some((naming.name.as_str(), false));
                if (linked.is_some() && person.is_none())
                    || !identity_is_current(self.lib, meeting, &roster, unlinked, person)?
                {
                    continue;
                }
                if !folded {
                    fallback.remove(&root);
                }
                let Some(&(expected, assignment)) = candidates.get(&id) else {
                    continue;
                };
                if !person.is_some_and(|p| &p.id == expected && !p.is_self)
                    || (folded && !members_allow_activity(meeting, id, expected))
                    || (assignment == Assignment::Auto
                        && naming.source == ActivitySource::SoleVisiblePresence)
                {
                    continue;
                }
                let applied_lag_s = match naming.source {
                    ActivitySource::SpeakingIndicator => alignment.calibrated_lag_s,
                    ActivitySource::SoleVisiblePresence => 0.,
                };
                evidence.insert(
                    naming.speaker_id,
                    ActivityEvidence {
                        cues: naming.cues,
                        ranges: naming.ranges,
                        overlap_s: naming.overlap_s,
                        applied_lag_s,
                    },
                );
            }
        }
        Ok(evidence)
    }
}
