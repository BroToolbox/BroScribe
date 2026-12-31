//! Session history for explicit identity decisions. Receipts stay in memory
//! and carry only changed identity fields, never transcript text or audio.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::Path,
};

use crate::{
    live_identity::{self, LiveAttribution, LiveSidecar},
    queue::{self, Queue},
    schema::{Participant, SpeakerGroup, UtterancePerson},
};

use super::{
    person_merge::{self, MergePeople, PersonPair},
    transcript_edits::{emptied_line_segments, text_position},
    *,
};

type LineMaps = Vec<(String, BTreeMap<String, PersonId>)>;

#[derive(Clone)]
struct Change<T> {
    before: T,
    after: T,
}

impl Change<Option<Segment>> {
    fn moves_speech(&self) -> bool {
        match (&self.before, &self.after) {
            (Some(a), Some(b)) => {
                a.speaker != b.speaker || a.track != b.track || a.start != b.start || a.end != b.end
            }
            _ => true,
        }
    }
}

impl<T: Clone + PartialEq> Change<T> {
    fn between(before: T, after: T) -> Option<Self> {
        (before != after).then_some(Self { before, after })
    }

    fn sides(&self, redo: bool) -> (&T, &T) {
        if redo {
            (&self.before, &self.after)
        } else {
            (&self.after, &self.before)
        }
    }

    fn replace(&self, current: &mut T, redo: bool, retry: bool) -> Result<()> {
        let (expected, desired) = self.sides(redo);
        if current != expected && !(retry && current == desired) {
            return Err(changed());
        }
        current.clone_from(desired);
        Ok(())
    }
}

fn replace<T: Clone + PartialEq>(
    change: &Option<Change<T>>,
    value: &mut T,
    redo: bool,
    retry: bool,
) -> Result<()> {
    if let Some(change) = change {
        change.replace(value, redo, retry)?;
    }
    Ok(())
}

fn changed() -> Error {
    Error::Service {
        code: "identity_edit_changed",
        message: "The identity data changed after this decision.".into(),
    }
}

fn missing_as_changed(error: Error) -> Error {
    match error {
        Error::NotFound(_) => changed(),
        error => error,
    }
}

fn optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

fn speaker_identity(speaker: &Speaker) -> Speaker {
    let mut identity = speaker.clone();
    identity.centroid = None;
    identity.clean_speech.clear();
    identity
}

/// A recheck can create, replace or clear a conflict as caption votes move.
/// Both versions must follow from the same lines and prior rejections. The
/// caller compares the speaker's own decisions separately.
fn derived_match_conflict(
    meeting: &Meeting,
    expected: &Speaker,
    prior_rejections: &[PersonId],
) -> bool {
    let id = expected.id;
    let Some(speaker) = meeting.speaker(id) else {
        return false;
    };
    let evidence = UserSpeakerEvidence::of(meeting);
    let derived = |conflict: &IdentityConflict| {
        if conflict.unlinked_caption.is_some() {
            return conflict.candidate.is_none()
                && !conflict.rejected
                && !conflict.lines.is_empty()
                && evidence.lines(id) == conflict.lines;
        }
        let candidate = conflict.candidate.as_ref();
        (!conflict.rejected || candidate.is_some_and(|p| prior_rejections.contains(p)))
            && evidence.conflict(meeting, id, candidate).as_ref() == Some(conflict)
    };
    expected.identity_conflict.as_ref().is_none_or(derived)
        && speaker.identity_conflict.as_ref().is_none_or(derived)
}

fn clear_match_for_comparison(speaker: &mut Speaker) {
    speaker.assignment = Assignment::None;
    speaker.caption_review = None;
    speaker.person_id = None;
    speaker.auto_source = None;
    speaker.suggestion = None;
    speaker.live_suggestion_lines = None;
}

// Reidentification can replay saved captions and speaker activity after
// matching voices. The microphone assignment is fixed during recording.
fn reidentified_source(source: schema::AutoNameSource) -> bool {
    use schema::AutoNameSource::{Captions, UiActivity, Voice};
    matches!(source, Voice | Captions | UiActivity)
}

// A recheck can replace the match left by unconfirm, rejection or
// grouping. Compare all user decisions even when the readers disagree.
fn replayed_replacement(meeting: &Meeting, expected: &Speaker, restoring: &Speaker) -> bool {
    use schema::AutoNameSource::{Captions, UiActivity, Voice};
    let Some(current) = meeting.speaker(expected.id) else {
        return false;
    };
    if expected.live_suggestion_lines.is_some() || current.live_suggestion_lines.is_some() {
        return false;
    }
    let suggested =
        expected.assignment == Assignment::Suggested && expected.auto_source == Some(Voice);
    let reader_result = match current.assignment {
        Assignment::Auto => matches!(current.auto_source, Some(Captions | UiActivity)),
        Assignment::Suggested => current.auto_source == Some(UiActivity),
        Assignment::None => current.has_caption_dispute(),
        Assignment::Confirmed => false,
    };
    if reader_result
        && (expected.assignment == Assignment::None || (suggested && !expected.has_caption_hold()))
    {
        // A reader can supply a name, suggest one or leave the speaker
        // unnamed after the user withdrew a previous identification.
        let rejected = restoring
            .named_person()
            .or_else(|| restoring.suggestion.as_ref().map(|s| &s.person_id));
        if rejected.is_some_and(|id| effective_rejections(meeting, expected.id).contains(id)) {
            return true;
        }
    }
    current.assignment == Assignment::Auto
        && suggested
        && (current.auto_source == Some(Captions)
            || (!expected.has_caption_dispute() && current.auto_source == Some(Voice)))
        && expected
            .suggestion
            .as_ref()
            .is_some_and(|s| current.named_person() == Some(&s.person_id))
}

/// Ignore background scores and matches on an unnamed speaker. When
/// restoring a live name, the surviving lines can also suggest that person.
/// Manual decisions and the underlying line evidence must still match.
fn speaker_matches_allowing_reidentify(
    current: &Speaker,
    expected: &Speaker,
    restoring_live: Option<&PersonId>,
    checked_speech: bool,
) -> bool {
    let mut cur_id = speaker_identity(current);
    let mut exp_id = speaker_identity(expected);
    // The reference may have disappeared, or the preceding split may still
    // be waiting for identification. Compare only the user's decisions.
    if checked_speech
        && exp_id.auto_source.is_some_and(reidentified_source)
        && cur_id.auto_source.is_none_or(reidentified_source)
        && matches!(exp_id.assignment, Assignment::Auto | Assignment::Suggested)
        && exp_id.live_suggestion_lines.is_none()
    {
        clear_match_for_comparison(&mut exp_id);
    }
    if exp_id.assignment != Assignment::None {
        return cur_id == exp_id;
    }
    // Reidentification can score a restored voice without suggesting a name.
    cur_id.score = exp_id.score;
    if cur_id.assignment == Assignment::None {
        cur_id.caption_review = exp_id.caption_review;
        return cur_id == exp_id;
    }
    let is_bg_reidentify = (cur_id.assignment == Assignment::Auto
        && (cur_id.auto_source == Some(schema::AutoNameSource::Voice)
            || (checked_speech && cur_id.auto_source.is_some_and(reidentified_source))))
        || (cur_id.assignment == Assignment::Suggested
            && (cur_id.live_suggestion_lines.is_none()
                || cur_id
                    .suggestion
                    .as_ref()
                    .is_some_and(|s| Some(&s.person_id) == restoring_live && s.score == 0.0)));
    if !is_bg_reidentify {
        return false;
    }
    clear_match_for_comparison(&mut cur_id);
    cur_id == exp_id
}

fn requires_current_attribution(print: &Voiceprint) -> bool {
    // Confirming a name promotes existing samples without changing their
    // source. A removable weak Auto sample is already detached from its name.
    match print.source.kind {
        VoiceprintKind::Confirmation
        | VoiceprintKind::LiveConfirmation
        | VoiceprintKind::Captions
        | VoiceprintKind::UiActivity => true,
        VoiceprintKind::Auto => print.strength == Strength::Confirmed,
        VoiceprintKind::Enrollment | VoiceprintKind::Hint => false,
    }
}

/// Reader agreement can outlive an automatic name. Remember the decisions
/// behind a removed sample separately from a changing voice score or suggestion.
#[derive(Clone, PartialEq)]
struct ReaderOwner {
    speaker: ReaderDecision,
    shown: Option<ReaderDecision>,
    group: Option<SpeakerGroup>,
    rejections: Vec<PersonId>,
}

#[derive(Clone, PartialEq)]
struct ReaderDecision {
    id: SpeakerId,
    dismissed: Option<DateTime<FixedOffset>>,
    live_override: bool,
    forget_revision: Option<String>,
}

impl ReaderOwner {
    fn at_removal(meeting: &Meeting, person: &PersonId, print: &Voiceprint) -> Option<Self> {
        meeting.speakers.iter().find_map(|sp| {
            if !sample_of_speaker(print, meeting, sp.id, None) {
                return None;
            }
            let shown = meeting.speaker(effective_speaker(meeting, sp.id))?;
            // A weak sample still needs a matching name. A frozen member
            // can supply it only while the group's decisions stay intact.
            if print.strength != Strength::Confirmed
                && (shown.id == sp.id || sp.named_person() != Some(person))
            {
                return None;
            }
            [sp, shown]
                .into_iter()
                .all(|s| {
                    s.assignment != Assignment::Confirmed
                        && s.named_person().is_none_or(|p| p == person)
                })
                .then(|| Self::of(meeting, sp, shown))
        })
    }

    fn of(meeting: &Meeting, speaker: &Speaker, shown: &Speaker) -> Self {
        let decision = |s: &Speaker| ReaderDecision {
            id: s.id,
            dismissed: s.review_dismissed_at,
            live_override: s.live_speaker_override,
            forget_revision: meeting.speaker_forget_revisions.get(&s.id).cloned(),
        };
        Self {
            speaker: decision(speaker),
            shown: (shown.id != speaker.id).then(|| decision(shown)),
            group: group_of(meeting, speaker.id).cloned(),
            rejections: effective_rejections(meeting, shown.id),
        }
    }

    fn supports(
        meeting: &Meeting,
        speaker: &Speaker,
        person: &PersonId,
        saved: Option<&Self>,
    ) -> bool {
        // A grouped member keeps its old automatic name even when the
        // user confirms the displayed group as someone else.
        let Some(shown) = meeting.speaker(effective_speaker(meeting, speaker.id)) else {
            return false;
        };
        if [speaker, shown]
            .into_iter()
            .any(|s| s.named_person().is_some_and(|p| p != person))
            || (shown.id != speaker.id && effective_rejections(meeting, shown.id).contains(person))
        {
            return false;
        }
        shown.named_person() == Some(person)
            || saved.is_some_and(|owner| *owner == Self::of(meeting, speaker, shown))
    }
}

fn speaker_sample_supported(
    meeting: &Meeting,
    print: &Voiceprint,
    person: &PersonId,
    removed_reader: Option<&ReaderOwner>,
) -> bool {
    meeting.speakers.iter().any(|sp| {
        if !sample_of_speaker(print, meeting, sp.id, None) {
            return false;
        }
        let reader = matches!(
            print.source.kind,
            VoiceprintKind::Captions | VoiceprintKind::UiActivity
        );
        if reader {
            if !ReaderOwner::supports(meeting, sp, person, removed_reader) {
                return false;
            }
        } else if sp.named_person() != Some(person)
            || sp.assignment != Assignment::Confirmed
            || (print.source.kind == VoiceprintKind::LiveConfirmation
                && sp
                    .live_promotion
                    .as_ref()
                    .is_none_or(|p| &p.person_id != person))
        {
            return false;
        }
        sample_matches_speech(meeting, sp, print)
    })
}

/// Everything the user decided about who speaks in `meeting`: names,
/// rejections, groups, line corrections, forgotten voices and whose voice each
/// segment is. Never the text, nor what the recheck that follows a naming
/// changes by itself: automatic names, suggestions and groups, and the names
/// and lines it derives from decisions made while recording. Of those
/// decisions, only the ones the user has settled since count, with the lines
/// a recheck would leave them.
fn identity_decisions(meeting: &Meeting) -> Result<String> {
    let speakers: Vec<_> = meeting
        .speakers
        .iter()
        .map(|s| {
            let confirmed = s.assignment == Assignment::Confirmed && s.live_promotion.is_none();
            (
                s.id,
                confirmed.then_some(&s.person_id),
                &s.rejected_person_ids,
                s.review_dismissed_at,
            )
        })
        .collect();
    let segments = meeting.segments.iter();
    let turns: Vec<_> = segments.map(|s| (s.speaker, s.start, s.end)).collect();
    let settled = meeting.live_attributions.iter();
    let settled: BTreeSet<_> = settled
        .filter(|a| a.user_override)
        .map(|a| a.decision)
        .collect();
    let mut checked = meeting.clone();
    let records = std::mem::take(&mut checked.live_attributions);
    let people = records.iter().filter_map(|r| r.person_id.clone());
    let names = people.map(|p| (p, String::new())).collect();
    live_identity::reconcile(&mut checked, records, &names);
    // `attribution_revision` would also change with the text of a line.
    let lines = checked.utterance_people.iter();
    let lines: Vec<_> = lines
        .filter(|l| l.live_decision.is_none_or(|d| settled.contains(&d)))
        .map(|l| (&l.track, l.start, l.end, &l.person_id, l.live_decision))
        .collect();
    let groups = meeting.speaker_groups.iter();
    let groups: Vec<_> = groups
        .filter(|g| g.origin == schema::GroupOrigin::User)
        .map(|g| (g.kept, &g.members))
        .collect();
    super::identity_review::review_revision(&(
        speakers,
        turns,
        lines,
        settled,
        groups,
        &meeting.not_same,
        &meeting.speaker_forget_revisions,
    ))
}

/// A line correction leaves the speaker's earlier samples in place, so an edit
/// can withdraw one that its meeting already contradicts. Remember under which
/// decisions, and watch the people on its lines for a later forget. A sample
/// without a known speaker is left to the usual check, which refuses it.
fn note_contradicted(
    meeting: &Meeting,
    people: &mut BTreeMap<PersonId, ProfileChange>,
    affected: &mut BTreeSet<PersonId>,
) -> Result<()> {
    let evidence = UserSpeakerEvidence::of(meeting);
    for (person, change) in people {
        let withdrawn = change.prints.values().filter(|c| c.after.is_none());
        let contradicted: Vec<_> = withdrawn
            .filter_map(|c| c.before.as_ref())
            .filter(|print| {
                let mut speakers = meeting.speakers.iter();
                print.source.meeting_id.as_ref() == Some(&meeting.id)
                    && speakers.any(|s| sample_of_speaker(print, meeting, s.id, None))
                    && !change.allows_sample(meeting, &evidence, print, person)
            })
            .map(|print| print.id.clone())
            .collect();
        if contradicted.is_empty() {
            continue;
        }
        let decisions = identity_decisions(meeting)?;
        let noted = contradicted.into_iter().map(|id| (id, decisions.clone()));
        change.contradicted.extend(noted);
        affected.extend(meeting.utterance_people.iter().map(|l| l.person_id.clone()));
    }
    Ok(())
}

fn attachment_pairs(meeting: &Meeting) -> impl Iterator<Item = (u32, u32)> {
    crate::transcript::emptied_edit_attachments(meeting)
        .into_iter()
        .flat_map(|(visible, cleared)| cleared.into_iter().map(move |id| (visible, id)))
}

fn line_maps(meeting: &Meeting) -> LineMaps {
    meeting
        .generated()
        .map(|item| (item.revision().to_owned(), item.line_people().clone()))
        .collect()
}

type Title = (
    Option<String>,
    Option<schema::TitleSource>,
    Option<DateTime<FixedOffset>>,
);
type Tags = (Vec<String>, Vec<String>);

fn saved_title(meeting: &Meeting) -> Title {
    (
        meeting.title.clone(),
        meeting.title_source,
        meeting.title_set_at,
    )
}

fn saved_tags(meeting: &Meeting) -> Tags {
    (meeting.tags.clone(), meeting.tags_removed.clone())
}

#[derive(Clone)]
struct MeetingState {
    title: Title,
    tags: Tags,
    notes_body: Option<String>,
    actions: Option<(DateTime<FixedOffset>, Vec<schema::Action>)>,
    namespace: String,
    speaker_forget_revisions: BTreeMap<SpeakerId, String>,
    speakers: Vec<Speaker>,
    groups: Vec<SpeakerGroup>,
    separated: Vec<[SpeakerId; 2]>,
    participants: Vec<Participant>,
    segments: Vec<Segment>,
    lines: Vec<UtterancePerson>,
    live: Vec<LiveAttribution>,
    generated: LineMaps,
}

impl MeetingState {
    fn of(meeting: &Meeting) -> Self {
        Self {
            title: saved_title(meeting),
            tags: saved_tags(meeting),
            notes_body: meeting.notes_body.clone(),
            actions: meeting
                .enrichment
                .as_ref()
                .map(|e| (e.created_at, e.actions.clone())),
            namespace: meeting.speaker_namespace.clone(),
            speaker_forget_revisions: meeting.speaker_forget_revisions.clone(),
            speakers: meeting.speakers.clone(),
            groups: meeting.speaker_groups.clone(),
            separated: meeting.not_same.clone(),
            participants: meeting.participants.clone(),
            segments: meeting.segments.clone(),
            lines: meeting.utterance_people.clone(),
            live: meeting.live_attributions.clone(),
            generated: line_maps(meeting),
        }
    }
}

#[derive(Clone)]
struct MeetingChange {
    title: Option<Change<Title>>,
    tags: Option<Change<Tags>>,
    notes_body: Option<Change<Option<String>>>,
    actions: Vec<Change<schema::Action>>,
    actions_revision: Option<DateTime<FixedOffset>>,
    namespace: String,
    speaker_forget_revisions: Change<BTreeMap<SpeakerId, String>>,
    speakers: Vec<Change<Speaker>>,
    speakers_added: Vec<Speaker>,
    speakers_removed: Vec<Speaker>,
    speaker_clean_speech: BTreeMap<SpeakerId, Change<Vec<[f64; 2]>>>,
    speaker_centroids: BTreeMap<SpeakerId, Change<Option<schema::Centroid>>>,
    groups: Option<Change<Vec<SpeakerGroup>>>,
    separated: Option<Change<Vec<[SpeakerId; 2]>>>,
    participants: Option<Change<Vec<Participant>>>,
    segments: BTreeMap<u32, Change<Option<Segment>>>,
    // Only the first structural edit of a partial recording can lift the recovery guard.
    original_structure: Option<String>,
    // (visible neighbour, cleared segment) before Restore split a named line.
    restore_attachments: BTreeSet<(u32, u32)>,
    lines: Option<Change<Vec<UtterancePerson>>>,
    unchanged_lines: Vec<UtterancePerson>,
    group_rejections: Change<BTreeMap<SpeakerId, Vec<PersonId>>>,
    line_recording: Option<String>,
    pending_before: Vec<UtterancePerson>,
    pending_promotions: BTreeMap<SpeakerId, String>,
    renewal_speech: BTreeMap<SpeakerId, schema::RemovedSpeech>,
    live: Option<Change<Vec<LiveAttribution>>>,
    generated: Option<Change<LineMaps>>,
}

fn transcript_structure(meeting: &Meeting) -> Result<String> {
    let turns: Vec<_> = meeting
        .segments
        .iter()
        .map(|s| (s.id, &s.track, s.start, s.end, s.speaker))
        .collect();
    super::identity_review::review_revision(&turns)
}

impl MeetingChange {
    fn split_or_merge(&self, line_merge: bool) -> bool {
        line_merge || self.segments.values().any(Change::moves_speech)
    }

    fn between(before: MeetingState, after: MeetingState) -> Option<Self> {
        let (actions, actions_revision) = match (before.actions, after.actions) {
            (Some((old_at, old)), Some((new_at, new))) if old_at == new_at => {
                let actions = old
                    .into_iter()
                    .zip(new)
                    .filter(|(old, new)| old.id == new.id)
                    .filter_map(|(old, new)| Change::between(old, new))
                    .collect::<Vec<_>>();
                let revision = (!actions.is_empty()).then_some(old_at);
                (actions, revision)
            }
            _ => (Vec::new(), None),
        };
        let mut after_speakers: BTreeMap<SpeakerId, Speaker> =
            after.speakers.into_iter().map(|s| (s.id, s)).collect();
        let mut speakers = Vec::new();
        let mut speakers_removed = Vec::new();
        let mut speaker_clean_speech = BTreeMap::new();
        let mut speaker_centroids = BTreeMap::new();
        let speaker_segments_changed = |id: SpeakerId| {
            before
                .segments
                .iter()
                .filter(|s| s.speaker == Some(id))
                .map(|s| s.id)
                .ne(after
                    .segments
                    .iter()
                    .filter(|s| s.speaker == Some(id))
                    .map(|s| s.id))
        };
        for old in before.speakers {
            match after_speakers.remove(&old.id) {
                Some(new) => {
                    let identity = Change {
                        before: speaker_identity(&old),
                        after: speaker_identity(&new),
                    };
                    if identity.before != identity.after
                        || before.speaker_forget_revisions.get(&old.id)
                            != after.speaker_forget_revisions.get(&old.id)
                    {
                        speakers.push(identity);
                    }
                    let clean_changed =
                        if let Some(c) = Change::between(old.clean_speech, new.clean_speech) {
                            speaker_clean_speech.insert(old.id, c);
                            true
                        } else {
                            false
                        };
                    // A previous split may still be waiting for identification
                    // on Redo. Keep the centroid that was valid on both sides
                    // of a move, even when it belonged to the kept speaker.
                    if old.centroid != new.centroid
                        || clean_changed
                        || old.talk_s.to_bits() != new.talk_s.to_bits()
                        || (old.centroid.is_none() && speaker_segments_changed(old.id))
                    {
                        speaker_centroids.insert(
                            old.id,
                            Change {
                                before: old.centroid,
                                after: new.centroid,
                            },
                        );
                    }
                }
                None => speakers_removed.push(old),
            }
        }
        let speakers_added: Vec<Speaker> = after_speakers.into_values().collect();

        let segments = if before.segments == after.segments {
            BTreeMap::new()
        } else {
            let mut after_segs: BTreeMap<u32, Segment> =
                after.segments.into_iter().map(|s| (s.id, s)).collect();
            let mut diff = BTreeMap::new();
            for old in before.segments {
                let id = old.id;
                if let Some(c) = Change::between(Some(old), after_segs.remove(&id)) {
                    diff.insert(id, c);
                }
            }
            for (id, new) in after_segs {
                diff.insert(
                    id,
                    Change {
                        before: None,
                        after: Some(new),
                    },
                );
            }
            diff
        };

        let change = Self {
            title: Change::between(before.title, after.title),
            tags: Change::between(before.tags, after.tags),
            notes_body: Change::between(before.notes_body, after.notes_body),
            actions,
            actions_revision,
            namespace: before.namespace,
            speaker_forget_revisions: Change {
                before: before.speaker_forget_revisions,
                after: after.speaker_forget_revisions,
            },
            speakers,
            speakers_added,
            speakers_removed,
            speaker_clean_speech,
            speaker_centroids,
            groups: Change::between(before.groups, after.groups),
            separated: Change::between(before.separated, after.separated),
            participants: Change::between(before.participants, after.participants),
            segments,
            original_structure: None,
            restore_attachments: BTreeSet::new(),
            lines: Change::between(before.lines, after.lines),
            unchanged_lines: Vec::new(),
            group_rejections: Change {
                before: BTreeMap::new(),
                after: BTreeMap::new(),
            },
            line_recording: None,
            pending_before: Vec::new(),
            pending_promotions: BTreeMap::new(),
            renewal_speech: BTreeMap::new(),
            live: Change::between(before.live, after.live),
            generated: Change::between(before.generated, after.generated),
        };
        (change.notes_body.is_some() || change.has_non_notes_changes()).then_some(change)
    }

    fn has_non_notes_changes(&self) -> bool {
        self.affects_identity()
            || self.title.is_some()
            || self.tags.is_some()
            || !self.actions.is_empty()
            || !self.speaker_centroids.is_empty()
            || !self.segments.is_empty()
            || self.generated.is_some()
    }

    fn previous_spelling(
        &self,
        redo: bool,
        line: &UtterancePerson,
        before: &[UtterancePerson],
    ) -> Option<SegmentFingerprint> {
        if self.segments.is_empty() {
            return None;
        }
        // Two lines at one span can share the same naming decision. Follow
        // the segment ID even if another segment used to have this text.
        let current = SegmentFingerprint::from(line);
        self.segments.values().find_map(|delta| {
            let (from, to) = delta.sides(redo);
            let (from, to) = (from.as_ref()?, to.as_ref()?);
            if delta.moves_speech() || from.text == to.text || !current.matches_segment(to) {
                return None;
            }
            let old = segment_fingerprint(from);
            let mut previous = line.clone();
            previous.text_sha256.clone_from(&old.text_sha256);
            before.contains(&previous).then_some(old)
        })
    }

    // Capacity preflight runs before any profile writes. Check the same
    // fingerprint the spelling replay will give this sample and its Keep.
    fn supports_rekeyed_sample(
        &self,
        redo: bool,
        meeting: &Meeting,
        print: &Voiceprint,
        person: &PersonId,
    ) -> bool {
        let Some(lines) = &self.lines else {
            return false;
        };
        let (before, after) = lines.sides(redo);
        after.iter().any(|line| {
            &line.person_id == person
                && line.live_decision.is_none()
                && self.previous_spelling(redo, line, before) == print.source.line
                && super::attribution::line_sample_supported_at(
                    meeting,
                    print,
                    person,
                    &SegmentFingerprint::from(line),
                )
        })
    }

    // A refresh after naming can combine a newly authorized turn with
    // earlier speech. Check the exclusions Undo will actually publish,
    // including the remaining intervals of a partially renewed removal.
    fn withdraw_excluded_centroids(
        &self,
        meeting: &mut Meeting,
        person: &PersonId,
        prints: &Voiceprints,
    ) -> Result<()> {
        for delta in &self.speakers {
            let named = &delta.after;
            if named.assignment != Assignment::Confirmed || named.named_person() != Some(person) {
                continue;
            }
            let excluded = prints.removed_speaker_ranges(meeting, named.id);
            let speaker = meeting.speaker_mut(named.id).ok_or_else(changed)?;
            if super::transcript_edits::centroid_is_contaminated(
                speaker.centroid.as_ref(),
                &excluded,
            ) {
                speaker.centroid = None;
            }
        }
        Ok(())
    }

    /// Whether replay can withdraw samples of people outside the edit: those
    /// of a line, or of a live name that comes or goes.
    fn withdraws_samples(&self) -> bool {
        let live = |speaker: &Speaker| speaker.live_promotion.is_some();
        self.lines.is_some()
            || self
                .speakers
                .iter()
                .any(|s| s.before.live_promotion != s.after.live_promotion)
            || self.speakers_added.iter().any(live)
            || self.speakers_removed.iter().any(live)
    }

    fn affects_identity(&self) -> bool {
        !self.speakers.is_empty()
            || !self.speakers_added.is_empty()
            || !self.speakers_removed.is_empty()
            || !self.speaker_clean_speech.is_empty()
            || self.groups.is_some()
            || self.separated.is_some()
            || self.participants.is_some()
            || self.lines.is_some()
            || self.live.is_some()
    }

    fn emptied_segments(&self, meeting: &Meeting, redo: bool, retry: bool) -> BTreeSet<u32> {
        let spellings = self
            .segments
            .iter()
            .filter_map(|(&id, change)| {
                let (from, to) = change.sides(redo);
                let (from, to) = (from.as_ref()?, to.as_ref()?);
                if change.moves_speech()
                    || from.text == to.text
                    || (retry && meeting.segments.iter().find(|s| s.id == id) == Some(to))
                {
                    return None;
                }
                Some((id, to.text.as_str()))
            })
            .collect();
        emptied_line_segments(meeting, &spellings)
    }

    fn apply(
        &self,
        meeting: &mut Meeting,
        redo: bool,
        retry: bool,
        speech_before: Option<&Meeting>,
    ) -> Result<()> {
        if self.namespace != meeting.speaker_namespace && self.has_non_notes_changes() {
            return Err(changed());
        }
        if let Some(change) = &self.title {
            let mut title = saved_title(meeting);
            change.replace(&mut title, redo, retry)?;
            (meeting.title, meeting.title_source, meeting.title_set_at) = title;
        }
        if let Some(change) = &self.tags {
            let mut tags = saved_tags(meeting);
            change.replace(&mut tags, redo, retry)?;
            (meeting.tags, meeting.tags_removed) = tags;
        }
        replace(&self.notes_body, &mut meeting.notes_body, redo, retry)?;
        if let Some(revision) = self.actions_revision {
            let e = meeting
                .enrichment
                .as_mut()
                .filter(|e| e.created_at == revision)
                .ok_or_else(changed)?;
            for change in &self.actions {
                let action = e
                    .actions
                    .iter_mut()
                    .find(|a| a.id == change.before.id)
                    .ok_or_else(changed)?;
                change.replace(action, redo, retry)?;
            }
        }
        let mut emptied = self.emptied_segments(meeting, redo, retry);
        if !emptied.is_empty() && (redo || self.restore_attachments.is_empty()) {
            return Err(changed());
        }
        let mut destinations = HashMap::new();
        for (seg_id, change) in &self.segments {
            let pos = meeting.segments.iter().position(|s| s.id == *seg_id);
            let mut current = pos.map(|i| meeting.segments[i].clone());
            change.replace(&mut current, redo, retry)?;
            let (from, to) = change.sides(redo);
            if let Some(to) = to {
                let key = text_position(to, &to.text);
                if from
                    .as_ref()
                    .is_none_or(|s| text_position(s, &s.text) != key)
                {
                    destinations.insert(key, *seg_id);
                }
            }
            // A split or spelling edit with no line decisions in its receipt
            // must not orphan a correction made later on either piece.
            if self.lines.is_none()
                && !meeting.utterance_people.is_empty()
                && let Some(i) = pos
            {
                let old = segment_fingerprint(&meeting.segments[i]);
                if current
                    .as_ref()
                    .is_none_or(|s| segment_fingerprint(s) != old)
                    && meeting
                        .utterance_people
                        .iter()
                        .any(|line| SegmentFingerprint::from(line) == old)
                {
                    return Err(changed());
                }
            }
            match (pos, current) {
                (Some(i), Some(seg)) => meeting.segments[i] = seg,
                (Some(i), None) => {
                    meeting.segments.remove(i);
                }
                (None, Some(seg)) => {
                    let at = meeting.segments.partition_point(|other| {
                        other
                            .start
                            .total_cmp(&seg.start)
                            .then(other.id.cmp(&seg.id))
                            .is_le()
                    });
                    meeting.segments.insert(at, seg);
                }
                (None, None) => {}
            }
        }
        if !emptied.is_empty() {
            for (visible, id) in attachment_pairs(meeting) {
                if self.restore_attachments.contains(&(visible, id)) {
                    emptied.remove(&id);
                }
            }
            if !emptied.is_empty() {
                return Err(changed());
            }
        }
        // Another edit may have claimed a restored line's name and samples.
        // Check the final batch so a swap at the same timestamps stays valid.
        if !destinations.is_empty()
            && meeting.segments.iter().any(|s| {
                destinations
                    .get(&text_position(s, &s.text))
                    .is_some_and(|&id| id != s.id)
            })
        {
            return Err(changed());
        }
        if let Some(original) = &self.original_structure {
            // Another window may have split a different line since this edit.
            meeting.processing.transcript_structure_edited =
                redo || transcript_structure(meeting)? != *original;
        }
        let allow_reidentify = speech_before.is_some() || !self.segments.is_empty();
        // A split or merge can move speech without changing the corrections.
        // In that case check the saved labels here. Changed labels are checked
        // by replace below before any writes.
        let checked_speech = speech_before
            .filter(|m| self.lines.is_some() || self.unchanged_lines == m.utterance_people);
        let (to_add, to_remove) = if redo {
            (&self.speakers_added, &self.speakers_removed)
        } else {
            (&self.speakers_removed, &self.speakers_added)
        };
        for removed in to_remove {
            if let Some(pos) = meeting.speakers.iter().position(|s| s.id == removed.id) {
                let current = &meeting.speakers[pos];
                let mut expected_removed = removed.clone();
                // Undoing a later confirmation preserves `live_speaker_override`;
                // allow removing an unnamed split speaker when only that flag changed.
                if current.live_speaker_override
                    && current.live_promotion.is_none()
                    && expected_removed.live_promotion.is_none()
                {
                    expected_removed.live_speaker_override = true;
                }
                let identity_ok = if allow_reidentify {
                    speaker_matches_allowing_reidentify(
                        current,
                        &expected_removed,
                        None,
                        checked_speech.is_some()
                            && current.live_speaker_override == removed.live_speaker_override,
                    )
                } else {
                    speaker_identity(current) == speaker_identity(&expected_removed)
                };
                if !identity_ok
                    || current.clean_speech != removed.clean_speech
                    || super::transcript_edits::speaker_referenced_in_generated(meeting, removed.id)
                {
                    return Err(changed());
                }
                meeting.speakers.remove(pos);
            } else if !retry {
                return Err(changed());
            }
        }
        for added in to_add {
            if let Some(existing) = meeting.speaker(added.id) {
                if !retry
                    || speaker_identity(existing) != speaker_identity(added)
                    || existing.clean_speech != added.clean_speech
                {
                    return Err(changed());
                }
            } else {
                let at = meeting
                    .speakers
                    .partition_point(|other| other.id < added.id);
                meeting.speakers.insert(at, added.clone());
            }
        }
        for change in &self.speakers {
            let (expected, desired) = change.sides(redo);
            let replayed = replayed_replacement(meeting, expected, desired);
            let prior = self
                .group_rejections
                .sides(redo)
                .0
                .get(&expected.id)
                .unwrap_or(&expected.rejected_person_ids);
            // Replay can repeat the rejected name or replace its warning
            // with a new match. Only a rejection without line evidence can
            // come and go here. Compare all explicit decisions below.
            let replayed_rejection = (expected.assignment == Assignment::None
                || (expected.assignment == Assignment::Suggested
                    && expected.auto_source == Some(schema::AutoNameSource::Voice)
                    && expected.live_suggestion_lines.is_none()))
                && meeting.speaker(expected.id).is_some_and(|s| {
                    let conflict = match (&expected.identity_conflict, &s.identity_conflict) {
                        (None, Some(c)) if s.assignment == Assignment::None => c,
                        (Some(c), None) if replayed => c,
                        _ => return false,
                    };
                    conflict.rejected && conflict.lines.is_empty()
                })
                && effective_rejections(meeting, expected.id) == *prior
                && derived_match_conflict(meeting, expected, prior);
            let speaker = meeting.speaker_mut(change.before.id).ok_or_else(changed)?;
            let mut identity = speaker_identity(speaker);
            // A later override cannot turn a recording-time name into a
            // manual confirmation or let replay erase a manual decision.
            let keep_override = identity.live_speaker_override;
            if keep_override
                && !expected.live_speaker_override
                && !desired.live_speaker_override
                && (super::live_speaker::live_name(expected).is_some()
                    || super::live_speaker::live_name(desired).is_some())
            {
                return Err(changed());
            }
            let preserve_explicit_edit = |mut state: Speaker| {
                // Undoing the explicit decision itself restores the live name
                // or suggestion it replaced. Unnamed speakers keep the override.
                if keep_override && super::live_speaker::live_name(&state).is_none() {
                    state.live_speaker_override = true;
                }
                state
            };
            let same_override = expected.live_speaker_override == keep_override;
            let expected = preserve_explicit_edit(expected.clone());
            let desired = preserve_explicit_edit(desired.clone());
            let restoring_live = super::live_speaker::live_name(&desired);
            if replayed_rejection
                || (identity.identity_conflict != expected.identity_conflict
                    && checked_speech.is_some_and(|m| derived_match_conflict(m, &expected, prior)))
            {
                identity
                    .identity_conflict
                    .clone_from(&expected.identity_conflict);
            }
            // A recheck can rescore an unnamed speaker or find disagreeing
            // readers. Neither changes an attribution or a user decision.
            if identity.assignment == Assignment::None && expected.assignment == Assignment::None {
                identity.score = expected.score;
                identity.caption_review = expected.caption_review;
            }
            if replayed || replayed_rejection {
                identity.assignment = expected.assignment;
                identity.auto_source = expected.auto_source;
                identity.caption_review = expected.caption_review;
                identity.person_id = None;
                identity.suggestion.clone_from(&expected.suggestion);
                identity.score = expected.score;
            } else if identity.has_caption_dispute()
                && expected.caption_review == Some(schema::CaptionReview::Pending)
            {
                // A conflicting caption can leave the pending voice in
                // review. The suggestion and decisions must still match.
                identity.caption_review = expected.caption_review;
            }
            let identity_ok = identity == expected
                || (retry && identity == desired)
                || ((allow_reidentify || restoring_live.is_some())
                    && speaker_matches_allowing_reidentify(
                        &identity,
                        &expected,
                        restoring_live,
                        checked_speech.is_some() && same_override,
                    ));
            if !identity_ok {
                return Err(changed());
            }
            identity = desired;
            identity.centroid = speaker.centroid.take();
            identity.clean_speech = std::mem::take(&mut speaker.clean_speech);
            *speaker = identity;
        }
        for (id, change) in &self.speaker_clean_speech {
            let speaker = meeting.speaker_mut(*id).ok_or_else(changed)?;
            change.replace(&mut speaker.clean_speech, redo, retry)?;
        }
        for (id, change) in &self.speaker_centroids {
            let speaker = meeting.speaker_mut(*id).ok_or_else(changed)?;
            let (_, desired) = change.sides(redo);
            if speaker.centroid.is_some() && desired.is_some() && change.before == change.after {
                continue;
            }
            // Background centroid refresh may have populated a cleared centroid;
            // restore the exact saved centroid when segments & clean_speech matched.
            speaker.centroid.clone_from(desired);
        }
        replace(&self.groups, &mut meeting.speaker_groups, redo, retry)?;
        replace(&self.separated, &mut meeting.not_same, redo, retry)?;
        replace(&self.participants, &mut meeting.participants, redo, retry)?;
        // A correction-only merge may have changed no segment at all. Never
        // restore a label whose segment was independently edited or removed.
        if let Some(lines) = &self.lines {
            let (before, after) = lines.sides(redo);
            let added: Vec<_> = after.iter().filter(|line| !before.contains(line)).collect();
            let lookup = super::transcript_edits::SegmentLookup::for_count(meeting, added.len());
            for line in added {
                if lookup.find(&SegmentFingerprint::from(line)).is_none() {
                    return Err(changed());
                }
            }
        }
        replace(&self.lines, &mut meeting.utterance_people, redo, retry)?;
        replace(&self.live, &mut meeting.live_attributions, redo, retry)?;
        if let Some(before) = speech_before {
            // A first automatic match can arrive after a correction-only merge
            // that recorded no speaker change. Resolve it before the replay
            // compares old and new names to withdraw weak samples.
            super::guard_automatic_names_after(meeting, Some(&UserSpeakerEvidence::of(before)));
        }
        if let Some(change) = &self.generated {
            let mut maps = line_maps(meeting);
            change.replace(&mut maps, redo, retry)?;
            for (generated, (_, map)) in meeting.generated_mut().zip(maps) {
                *generated.line_people_mut() = map;
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct ProfileState {
    details: Option<(Person, String)>,
    prints: Voiceprints,
    kept_checks: identity_checks::Kept,
}

impl ProfileState {
    fn load_with_kept(
        lib: &Library,
        id: &PersonId,
        kept_checks: identity_checks::Kept,
    ) -> Result<Self> {
        let details = match lib.load_person_with_notes(id) {
            Ok((mut person, notes)) => {
                person.hue = Some(person.hue());
                Some((person, notes))
            }
            Err(Error::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        let prints = lib.load_own_voiceprints(id)?;
        Ok(Self {
            details,
            prints,
            kept_checks,
        })
    }

    fn load_capture(lib: &Library, id: &PersonId) -> Result<Self> {
        let kept_checks = identity_checks::read_kept_or_warn(lib, id).unwrap_or_default();
        Self::load_with_kept(lib, id, kept_checks)
    }

    fn load_for_replay(lib: &Library, id: &PersonId, needs_kept: bool) -> Result<Self> {
        let kept_checks = if needs_kept {
            identity_checks::read_kept(lib, id)?
        } else {
            identity_checks::Kept::new()
        };
        Self::load_with_kept(lib, id, kept_checks)
    }

    fn print_order(&self) -> Vec<String> {
        self.prints
            .embeddings
            .iter()
            .map(|p| p.id.clone())
            .collect()
    }
}

#[derive(Clone)]
struct ProfileChange {
    details: Option<Change<Option<(Person, String)>>>,
    prints: BTreeMap<String, Change<Option<Voiceprint>>>,
    print_order: Change<Vec<String>>,
    known_prints: BTreeMap<String, Voiceprint>,
    known_removals: BTreeMap<String, schema::ConfirmationRemoval>,
    removed_readers: BTreeMap<String, ReaderOwner>,
    /// Withdrawn samples that their meeting already contradicted, with its
    /// [`identity_decisions`] before the edit.
    contradicted: BTreeMap<String, String>,
    removed_confirmations: BTreeMap<String, Change<Option<schema::RemovalDecision>>>,
    kept_checks: BTreeMap<String, Change<Option<identity_checks::KeptValue>>>,
}

fn profile_changes<T: Clone + PartialEq>(
    before: BTreeMap<String, T>,
    mut after: BTreeMap<String, T>,
) -> BTreeMap<String, Change<Option<T>>> {
    let mut changes: BTreeMap<_, _> = before
        .into_iter()
        .filter_map(|(id, old)| {
            let change = Change::between(Some(old), after.remove(&id))?;
            Some((id, change))
        })
        .collect();
    changes.extend(after.into_iter().map(|(id, value)| {
        (
            id,
            Change {
                before: None,
                after: Some(value),
            },
        )
    }));
    changes
}

impl ProfileChange {
    fn between(before: ProfileState, after: ProfileState, merge: bool) -> Self {
        let old_keys = &before.prints.removed_confirmations;
        let new_keys = &after.prints.removed_confirmations;
        let removed_confirmations = old_keys
            .keys()
            .chain(new_keys.keys())
            .filter_map(|key| {
                Change::between(
                    old_keys.get(key).map(|r| r.decision.clone()),
                    new_keys.get(key).map(|r| r.decision.clone()),
                )
                .map(|change| (key.clone(), change))
            })
            .collect();
        let print_order = Change {
            before: before.print_order(),
            after: after.print_order(),
        };
        let old: BTreeMap<_, _> = before
            .prints
            .embeddings
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect();
        let new: BTreeMap<_, _> = after
            .prints
            .embeddings
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect();
        let known_prints = new.clone();
        let prints = profile_changes(old, new);
        let kept_checks = profile_changes(before.kept_checks, after.kept_checks);
        Self {
            // An identification can create a profile. Keep the name in People,
            // where later independent decisions might already refer to it.
            details: if merge || before.details.is_some() {
                Change::between(before.details, after.details)
            } else {
                None
            },
            prints,
            print_order,
            known_prints,
            known_removals: after.prints.removed_confirmations,
            removed_readers: BTreeMap::new(),
            contradicted: BTreeMap::new(),
            removed_confirmations,
            kept_checks,
        }
    }

    fn learned(&mut self, print: Voiceprint) {
        self.prints.insert(
            print.id.clone(),
            Change {
                before: None,
                after: Some(print),
            },
        );
    }

    fn request_lines(
        request: &queue::ConfirmationRequest,
        meeting: &Meeting,
    ) -> Result<Vec<SegmentFingerprint>> {
        let input = &request.input;
        let mut lines = Vec::new();
        if input.get("lines").is_some() {
            let confirmation: super::LineConfirmationInput =
                serde_json::from_value(input.clone()).map_err(|_| changed())?;
            for line in confirmation.lines {
                if let Some(current) = line.matching_attribution(&meeting.utterance_people) {
                    lines.push(SegmentFingerprint::from(current));
                }
            }
        }
        Ok(lines)
    }

    fn request_samples<'a>(
        request: &'a queue::ConfirmationRequest,
        meeting: &Meeting,
    ) -> Result<impl Fn(&Voiceprint) -> bool + 'a> {
        let input = &request.input;
        let lines = Self::request_lines(request, meeting)?;
        Ok(move |print: &Voiceprint| {
            print.source.kind == VoiceprintKind::Confirmation
                && print.source.meeting_id.as_ref() == Some(request.revision.meeting())
                && match &print.source.line {
                    // Re-embedding a line copies its source into another model.
                    Some(fp) => lines.contains(fp),
                    None => {
                        input["model"] == print.model
                            && print
                                .source
                                .speaker_id
                                .is_some_and(|id| input["speaker_id"] == id.to_string())
                    }
                }
        })
    }

    // A repeated line name changes the decision time but keeps the
    // fingerprint. Ordinary withdrawal therefore leaves its samples alone.
    fn capture_line_samples(
        &mut self,
        current: &Voiceprints,
        requests: &Change<Vec<queue::ConfirmationRequest>>,
        originals: &BTreeMap<MeetingId, Meeting>,
        restored: &BTreeMap<MeetingId, Meeting>,
    ) -> Result<()> {
        for request in &requests.after {
            if request.input["person_id"] != current.person_id.as_str()
                || request.input.get("lines").is_none()
            {
                continue;
            }
            let id = request.revision.meeting();
            let Some(meeting) = restored.get(id) else {
                continue;
            };
            self.reconcile_renewals(current, &originals[id], meeting, None, None, requests)?;
            let matches = Self::request_samples(request, &originals[id])?;
            for print in &current.embeddings {
                if !matches(print)
                    || self.known_prints.contains_key(&print.id)
                    || self.prints.contains_key(&print.id)
                {
                    continue;
                }
                // Ordinary withdrawal handles other models when the line
                // changes owner. A repeat keeps the owner, so take back its
                // copies too, unless the same audio was already authorized.
                // Restoring a removal also requires withdrawing its copies.
                if request.input["model"] != print.model
                    && print.removals(&self.known_removals).next().is_none()
                    && (!line_sample_supported(meeting, print, &current.person_id)
                        || self.known_prints.values().any(|p| p.source == print.source))
                {
                    continue;
                }
                self.learned(print.clone());
            }
        }
        Ok(())
    }

    // A manual request can renew an earlier removal even if this model
    // already has the sample. Record permission separately from insertion.
    // If both requests authorized it, the earlier name keeps the renewal.
    fn reconcile_renewals(
        &mut self,
        current: &Voiceprints,
        original: &Meeting,
        restored: &Meeting,
        speaker: Option<SpeakerId>,
        speech: Option<&schema::RemovedSpeech>,
        requests: &Change<Vec<queue::ConfirmationRequest>>,
    ) -> Result<bool> {
        if self.known_removals.is_empty() {
            return Ok(false);
        }
        let mut shared = BTreeSet::new();
        let mut shared_keys = BTreeSet::new();
        // Compare decisions even if the profile cap evicted the sample.
        // Speaker grants release intervals. Line grants release individual
        // removal keys belonging to a particular recording and line.
        let mut released = speech.cloned();
        if let Some(released) = &mut released {
            current.exclude_removals(released);
        }
        let speaker = speaker.map(|s| s.to_string());
        for (request, meeting, earlier) in requests
            .before
            .iter()
            .map(|r| (r, restored, true))
            .chain(requests.after.iter().map(|r| (r, original, false)))
        {
            let input = &request.input;
            let Some(stamps) = input["removal_stamps"].as_array() else {
                continue;
            };
            // Only a still-valid earlier request can keep the renewal.
            // Undo must account for samples this edit already renewed even
            // when a later line correction would prevent a new extraction.
            if request.revision.meeting() != &meeting.id
                || input["speaker_id"].as_str() != speaker.as_deref()
                || input["person_id"] != current.person_id.as_str()
                || (earlier && !request.is_current(meeting)?)
            {
                continue;
            }
            let recording = meeting.recording.as_ref().map(|r| r.sha256.as_str());
            let lines: BTreeSet<_> = Self::request_lines(request, meeting)?
                .iter()
                .map(|line| line.removal_scope(&meeting.id, recording))
                .collect();
            for (key, removal) in &self.known_removals {
                if shared_keys.contains(key) {
                    continue;
                }
                let decision = &removal.decision;
                let remaining = if let Some(audio) = &released {
                    if !decision.covers_speech_in(audio) {
                        continue;
                    }
                    decision.remaining_after_speech(audio)
                } else if decision
                    .line_scope
                    .as_ref()
                    .is_some_and(|s| lines.contains(s))
                    && !current.removed_confirmations.contains_key(key)
                {
                    None
                } else {
                    continue;
                };
                if !removal.stamps(None).all(|s| stamps.iter().any(|v| v == s)) {
                    continue;
                }
                if earlier {
                    shared_keys.insert(key);
                } else {
                    self.removed_confirmations
                        .entry(key.clone())
                        .or_insert_with(|| Change {
                            before: Some(decision.clone()),
                            after: None,
                        })
                        .after = remaining;
                }
            }
            if !earlier && released.is_some() {
                continue;
            }
            let matches = Self::request_samples(request, meeting)?;
            for sample in current.embeddings.iter().filter(|p| matches(p)) {
                if shared.contains(&sample.id) || current.explicitly_removed(sample) {
                    continue;
                }
                let removals: Vec<_> = sample.removals(&self.known_removals).collect();
                if removals.is_empty()
                    || !removals
                        .iter()
                        .flat_map(|(_, r)| r.stamps(Some(sample)))
                        .all(|stamp| stamps.iter().any(|s| s == stamp))
                {
                    continue;
                }
                if earlier {
                    self.known_prints.insert(sample.id.clone(), sample.clone());
                    shared.insert(sample.id.clone());
                    continue;
                }
                for (key, r) in removals {
                    let change = self
                        .removed_confirmations
                        .entry(key.clone())
                        .or_insert_with(|| Change {
                            before: Some(r.decision.clone()),
                            after: Some(r.decision.clone()),
                        });
                    change.after = change
                        .after
                        .as_ref()
                        .and_then(|d| d.remaining_after(sample));
                }
            }
        }
        Ok(!shared.is_empty())
    }

    // A missing centroid alone could also mean eviction. Only reverse a
    // replacement if this Undo is taking back a newly learned turn.
    fn can_restore_centroid(
        &self,
        current: &Voiceprints,
        saved: &Voiceprint,
        meeting: &Meeting,
        speaker: SpeakerId,
    ) -> bool {
        if !self.print_order.before.contains(&saved.id) || current.explicitly_removed(saved) {
            return false;
        }
        current.embeddings.iter().any(|turn| {
            turn.source.kind == VoiceprintKind::Confirmation
                && turn.strength == Strength::Confirmed
                && turn.model == saved.model
                && !self.known_prints.contains_key(&turn.id)
                && sample_of_speaker(turn, meeting, speaker, None)
        })
    }

    // Work resumed by Undo belongs to the earlier name. Redo of a
    // repeat keeps it, but a change of owner must withdraw it again.
    fn reconcile_resumed_samples(
        &mut self,
        current: &ProfileState,
        request: &queue::ConfirmationRequest,
        original: &Meeting,
        restored: &Meeting,
    ) -> Result<()> {
        let input = &request.input;
        if input["person_id"] != current.prints.person_id.as_str() {
            return Ok(());
        }
        let matches = Self::request_samples(request, original)?;
        let speaker_kept = restored.speakers.iter().any(|sp| {
            input["speaker_id"] == sp.id.to_string()
                && sp.assignment == Assignment::Confirmed
                && sp.named_person() == Some(&current.prints.person_id)
        });
        self.print_order.before = current.print_order();
        if !speaker_kept && input.get("speaker_id").is_some() {
            // The worker may have replaced a temporary centroid while undone.
            self.prints
                .retain(|_, c| c.after.is_some() || !c.before.as_ref().is_some_and(&matches));
        }
        for print in current.prints.embeddings.iter().filter(|p| matches(p)) {
            if !speaker_kept
                && !super::attribution::line_sample_supported(
                    restored,
                    print,
                    &current.prints.person_id,
                )
            {
                self.prints.insert(
                    print.id.clone(),
                    Change {
                        before: Some(print.clone()),
                        after: None,
                    },
                );
                continue;
            }
            if self.prints.get(&print.id).is_some_and(|change| {
                change.before.is_none()
                    && change.after.as_ref().is_some_and(|p| {
                        p.source == print.source && p.vector_b64 == print.vector_b64
                    })
            }) {
                self.prints.remove(&print.id);
            }
            self.known_prints.insert(print.id.clone(), print.clone());
        }
        Ok(())
    }

    // A correction can withdraw a speaker's sample without changing that
    // speaker in the receipt. Check the owner and audio in the meeting
    // being evaluated, even when it has no groups or line corrections.
    fn allows_sample(
        &self,
        meeting: &Meeting,
        evidence: &UserSpeakerEvidence,
        print: &Voiceprint,
        person: &PersonId,
    ) -> bool {
        evidence.allows_voiceprint(meeting, print, person)
            && (print.source.line.is_some()
                || !requires_current_attribution(print)
                || speaker_sample_supported(
                    meeting,
                    print,
                    person,
                    self.removed_readers.get(&print.id),
                ))
    }

    // A sample its meeting already contradicted returns only to exactly the
    // same decisions, even if a later one would now support it.
    fn may_return(
        &self,
        meeting: &Meeting,
        evidence: &UserSpeakerEvidence,
        print: &Voiceprint,
        person: &PersonId,
    ) -> bool {
        match self.contradicted.get(&print.id) {
            Some(before) => identity_decisions(meeting).is_ok_and(|now| now == *before),
            None => self.allows_sample(meeting, evidence, print, person),
        }
    }

    // A line merge withdraws a sample because it is incompatible. That one
    // stays out, along with its Keep decision, even on immediate Undo.
    fn retire_conflicting_samples(
        &mut self,
        meeting: &Meeting,
        evidence: &UserSpeakerEvidence,
        person: &PersonId,
    ) {
        let mut retired = BTreeSet::new();
        for (key, delta) in &self.prints {
            if delta.after.is_none()
                && let Some(print) = &delta.before
                && print.source.meeting_id.as_ref() == Some(&meeting.id)
                && print.source.line.is_none()
                && !self.allows_sample(meeting, evidence, print, person)
            {
                retired.insert(key.clone());
            }
        }
        if retired.is_empty() {
            return;
        }
        for key in &retired {
            self.prints.remove(key);
            self.removed_readers.remove(key);
        }
        self.kept_checks
            .retain(|key, _| !identity_checks::sample_key_matches(key, &retired));
    }

    // Reidentification or Undo of a previous split can drop a weak sample
    // that survived this edit. Recover it only with its original voice.
    fn restore_lost_matches(
        &self,
        current: &Meeting,
        restored: &Meeting,
        prints: &mut Voiceprints,
    ) -> bool {
        let count = prints.embeddings.len();
        // The worker can replace the post-edit order. Look for samples
        // common to both snapshots in their original order.
        for sample in self
            .print_order
            .before
            .iter()
            .filter_map(|id| self.known_prints.get(id))
        {
            if sample.strength != Strength::Weak
                || sample.source.meeting_id.as_ref() != Some(&restored.id)
                || sample.source.speaker_namespace != restored.speaker_namespace
                || self.prints.contains_key(&sample.id)
                || prints.explicitly_removed(sample)
            {
                continue;
            }
            let Some(id) = sample.source.speaker_id else {
                continue;
            };
            let matched = |meeting: &Meeting| {
                meeting.speaker(id).is_some_and(|s| {
                    s.auto_source.is_some_and(reidentified_source)
                        && auto_person(s) == Some(&prints.person_id)
                })
            };
            if matched(current) || !matched(restored) {
                continue;
            }
            let supported = match sample.source.kind {
                VoiceprintKind::Auto => restored
                    .speaker(id)
                    .and_then(|s| s.centroid.as_ref())
                    .is_some_and(|c| {
                        c.model == sample.model
                            && c.vector_b64 == sample.vector_b64
                            && (c.ranges.is_empty() || c.ranges == sample.source.ranges)
                    }),
                // Reader samples cover only the intervals that agreed with
                // the meeting app, not necessarily the whole centroid.
                VoiceprintKind::Captions | VoiceprintKind::UiActivity => {
                    speaker_sample_supported(restored, sample, &prints.person_id, None)
                }
                _ => false,
            };
            if supported
                && !prints.embeddings.iter().any(|e| e.id == sample.id)
                && prints
                    .embeddings
                    .iter()
                    .filter(|e| e.model == sample.model && e.strength == Strength::Weak)
                    .count()
                    < MAX_WEAK
                && UserSpeakerEvidence::of(restored).allows_voiceprint(
                    restored,
                    sample,
                    &prints.person_id,
                )
            {
                prints.embeddings.push(sample.clone());
            }
        }
        prints.embeddings.len() != count
    }

    fn restores_removal(&self, redo: bool) -> bool {
        self.removed_confirmations
            .values()
            .any(|change| change.sides(redo).1.is_some())
    }

    fn apply(&self, state: &mut ProfileState, redo: bool, edit: &ReviewEdit) -> Result<()> {
        let retry = edit.retrying;
        let exists = state.details.is_some();
        replace(&self.details, &mut state.details, redo, retry)?;
        if !exists && self.details.is_none() {
            return Err(changed());
        }
        let (_, order) = self.print_order.sides(redo);
        for (key, change) in &self.removed_confirmations {
            if let (Some(before), Some(after)) = (&change.before, &change.after)
                && let Some(part) = before.renewed_part(after)
            {
                if !state.prints.replay_partial_renewal(key, part, redo, retry) {
                    return Err(changed());
                }
                continue;
            }
            let mut decision = state
                .prints
                .removed_confirmations
                .get(key)
                .map(|r| r.decision.clone());
            if retry && &decision == change.sides(redo).1 {
                continue;
            }
            change.replace(&mut decision, redo, retry)?;
            if let Some(decision) = decision {
                state.prints.restore_removal(key.clone(), decision);
            } else {
                state.prints.removed_confirmations.remove(key);
            }
        }
        // A removal can coexist with a copy saved under a different model.
        // Allow that pair only on the side where both were recorded. Compare
        // the decision, since replay issues fresh stamps for queued work.
        let conflicts_with_removal = |sample: &Voiceprint| {
            sample
                .removals(&state.prints.removed_confirmations)
                .any(|(key, removal)| {
                    let saved = match self.prints.get(&sample.id) {
                        Some(change) => change.sides(redo).1.as_ref(),
                        None => self.known_prints.get(&sample.id),
                    };
                    let decision = match self.removed_confirmations.get(key) {
                        Some(change) => change.sides(redo).1.as_ref(),
                        None => self.known_removals.get(key).map(|r| &r.decision),
                    };
                    saved != Some(sample) || decision != Some(&removal.decision)
                })
        };
        let edited_meeting = |sample: &Voiceprint| {
            if edit.merge.is_some() {
                return None;
            }
            edit.meetings.get(sample.source.meeting_id.as_ref()?)
        };
        let mut removed_samples = BTreeSet::new();
        for (id, change) in &self.prints {
            let at = state
                .prints
                .embeddings
                .iter()
                .position(|print| &print.id == id);
            let mut value = at.map(|at| state.prints.embeddings[at].clone());
            // A sample deleted independently in People is not pending.
            // Replaying the meeting edit must leave it absent in both directions.
            if value.is_none()
                && change.before.iter().chain(&change.after).any(|sample| {
                    edited_meeting(sample).is_some() && conflicts_with_removal(sample)
                })
            {
                removed_samples.insert(id.clone());
                continue;
            }
            // After redoing a split the automatic match may not have run
            // yet. If it has, require the same weak sample except for time.
            if redo
                && change.after.is_none()
                && let Some(original) = &change.before
                && original.source.kind == VoiceprintKind::Auto
                && original.strength == Strength::Weak
                && edited_meeting(original).is_some_and(|m| {
                    m.namespace == original.source.speaker_namespace
                        && m.split_or_merge(edit.line_merge)
                })
            {
                let Some(current) = &mut value else {
                    continue;
                };
                current.created_at = original.created_at;
            }
            // After redoing an earlier merge, its confirmation may still be
            // queued or have a fresh timestamp. Only tolerate this for a
            // meeting whose edit passed preflight, or a manual removal with
            // its own key. Profile merges and unrelated samples stay strict.
            if redo
                && change.after.is_none()
                && let Some(original) = &change.before
                && let Some(key) = original.confirmation_key()
                && (edited_meeting(original).is_some()
                    || self
                        .removed_confirmations
                        .get(&key)
                        .is_some_and(|c| c.after.is_some()))
            {
                let Some(current) = &mut value else {
                    // An independent spelling change can move this sample to
                    // a different ID. It is still present, not pending work.
                    if self.removed_confirmations.contains_key(&key)
                        && state
                            .prints
                            .embeddings
                            .iter()
                            .any(|sample| sample.confirmation_key().as_ref() == Some(&key))
                    {
                        return Err(changed());
                    }
                    continue;
                };
                current.created_at = original.created_at;
            }
            change.replace(&mut value, redo, retry)?;
            match (at, value) {
                (Some(at), Some(print)) => state.prints.embeddings[at] = print,
                (Some(at), None) => {
                    state.prints.embeddings.remove(at);
                }
                (None, Some(print)) => {
                    // Insert after the last surviving predecessor to preserve independent samples.
                    let position = order
                        .iter()
                        .position(|id| id == &print.id)
                        .ok_or_else(changed)?;
                    let at = state
                        .prints
                        .embeddings
                        .iter()
                        .rposition(|sample| order[..position].contains(&sample.id))
                        .map_or(0, |previous| previous + 1);
                    state.prints.embeddings.insert(at, print);
                }
                (None, None) => {}
            }
        }
        for (key, change) in &self.kept_checks {
            // Removing a sample also retires its Keep decision.
            if identity_checks::sample_key_matches(key, &removed_samples) {
                continue;
            }
            let mut value = state.kept_checks.get(key).cloned();
            change.replace(&mut value, redo, retry)?;
            match value {
                Some(rev) => {
                    state.kept_checks.insert(key.clone(), rev);
                }
                None => {
                    state.kept_checks.remove(key);
                }
            }
        }
        // Neither a profile merge nor Undo of a People removal can reinsert
        // a combined sample over a later removal of one of its turns.
        let prints = &state.prints;
        if state.details.is_none()
            && (!prints.embeddings.is_empty() || !prints.removed_confirmations.is_empty())
        {
            return Err(changed());
        }
        // A removal leaves separately stored turns alone, but it cannot
        // silently succeed if the worker has since replaced the removed
        // centroid with new turns. A merge can affect either profile.
        let restoring_removal = self.restores_removal(redo);
        if prints.embeddings.iter().any(|p| {
            (edit.merge.is_some()
                || self.prints.contains_key(&p.id)
                || (restoring_removal && self.known_prints.get(&p.id) != Some(p)))
                && conflicts_with_removal(p)
        }) {
            return Err(changed());
        }
        Ok(())
    }
}

#[derive(Clone)]
struct EnrollmentCopy {
    name: std::ffi::OsString,
    hash: String,
    mark: crate::ledger::Mark,
    already_in_keep: bool,
}

type EnrollmentReplay = (std::path::PathBuf, Vec<u8>, bool);

#[derive(Clone)]
struct MergeFiles {
    keep: PersonId,
    source: PersonId,
    enrollment: Vec<EnrollmentCopy>,
}

impl MergeFiles {
    fn load(lib: &Library, request: &MergePeople) -> Result<Self> {
        let store = person_merge::enrollment_store(lib)?;
        let keep = lib.person_dir(&request.keep).join(super::ENROLLMENT_DIR);
        let prints = lib.load_voiceprints(&request.source)?;
        if prints.person_id != request.source {
            return Err(changed());
        }
        let mut enrollment = Vec::new();
        for file in super::person_merge::verified_enrollment_files(lib, &prints)? {
            enrollment.push(EnrollmentCopy {
                already_in_keep: store.read_marked_bytes(&keep.join(&file.name))?.is_some(),
                name: file.name.into(),
                hash: file.sha256,
                mark: file.mark,
            });
        }
        Ok(Self {
            keep: request.keep.clone(),
            source: request.source.clone(),
            enrollment,
        })
    }

    fn stage(
        &self,
        lib: &Library,
        store: &crate::cleanup::StoreRoot,
        redo: bool,
        retry: bool,
    ) -> Result<Vec<EnrollmentReplay>> {
        let keep = lib.person_dir(&self.keep).join("enrollment");
        let source = lib.person_dir(&self.source).join("enrollment");
        let mut copies = Vec::new();
        for file in &self.enrollment {
            let kept = keep.join(&file.name);
            let original = source.join(&file.name);
            let kept_bytes = store.read_marked_bytes(&kept)?.map(|(bytes, _)| bytes);
            let source_bytes = store.read_marked_bytes(&original)?.map(|(bytes, _)| bytes);
            let expected_keep = !redo || file.already_in_keep;
            if (kept_bytes.is_some() != expected_keep || source_bytes.is_some() != redo) && !retry {
                return Err(changed());
            }
            if kept_bytes
                .iter()
                .chain(&source_bytes)
                .any(|bytes| schema::sha256_hex(bytes) != file.hash)
            {
                return Err(changed());
            }
            let present = if redo {
                kept_bytes.is_some()
            } else {
                source_bytes.is_some()
            };
            let bytes = kept_bytes.or(source_bytes).ok_or_else(changed)?;
            copies.push((if redo { kept } else { original }, bytes, present));
        }
        Ok(copies)
    }

    fn clean_keep(&self, lib: &Library) -> Result<()> {
        let keep = lib.person_dir(&self.keep).join("enrollment");
        let store = person_merge::enrollment_store(lib)?;
        for file in self.enrollment.iter().filter(|file| !file.already_in_keep) {
            match store.remove_file(&keep.join(&file.name), &file.mark) {
                Ok(_) => {}
                Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let Some(folder) = store
            .check(&keep, fs::Metadata::is_dir)
            .map_err(|(path, doubt)| crate::cleanup::unproven(&path, doubt.words()))?
        else {
            return Ok(());
        };
        match fs::remove_dir(&folder) {
            Ok(()) => Ok(()),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => {
                Ok(())
            }
            Err(e) => Err(Error::io_at(&keep, e)),
        }
    }
}

#[derive(Default)]
pub(crate) struct ReviewCapture {
    pub(crate) manual_confirmations: Vec<queue::ConfirmationRequest>,
    pub(super) fallbacks: BTreeMap<(MeetingId, SpeakerId), String>,
    pub(super) forgotten_before_naming: BTreeSet<(MeetingId, SpeakerId)>,
    pub(super) line_merge: bool,
    pub(super) refresh_centroids: BTreeSet<SpeakerId>,
    pub(super) refresh_confirmations:
        BTreeMap<SpeakerId, (PersonId, Option<DateTime<FixedOffset>>)>,
    pub(super) incomplete_baseline: bool,
    explicit_line_consent: BTreeMap<PersonId, String>,
    meetings: BTreeMap<MeetingId, Meeting>,
    people: BTreeMap<PersonId, ProfileState>,
    merge: Option<MergeFiles>,
    sidecars: BTreeMap<String, LiveSidecar>,
    exclusions: Option<BTreeSet<PersonPair>>,
}

impl ReviewCapture {
    pub(super) fn mark_explicit_line_consent(
        &mut self,
        lib: &Library,
        person: &PersonId,
    ) -> Result<()> {
        let fence = live_identity::forget_fence(lib, person.as_str())?;
        self.explicit_line_consent.insert(person.clone(), fence);
        Ok(())
    }

    pub(super) fn enrollment_preflight(&mut self, name: &str, present: bool) {
        if let Some(merge) = &mut self.merge {
            if let Some(copy) = merge.enrollment.iter_mut().find(|copy| copy.name == name) {
                copy.already_in_keep |= present;
            } else {
                self.incomplete_baseline = true;
            }
        }
    }

    pub(crate) fn meeting(&mut self, lib: &Library, id: &MeetingId, dir: &Path) -> Result<()> {
        if !self.meetings.contains_key(id) {
            self.meetings.insert(id.clone(), lib.load_meeting_at(dir)?);
        }
        Ok(())
    }

    pub(crate) fn person(&mut self, lib: &Library, id: &PersonId) -> Result<()> {
        if !self.people.contains_key(id) {
            self.people
                .insert(id.clone(), ProfileState::load_capture(lib, id)?);
        }
        Ok(())
    }

    // A spelling change moves existing evidence to a new fingerprint. Replay
    // does that on the current profile, so don't also record a removal and an
    // insertion that would require the original sample to still exist.
    pub(super) fn rekey_line_samples(
        &mut self,
        person: &PersonId,
        rekey: impl FnOnce(&mut Voiceprints) -> Vec<(String, String)>,
    ) {
        if let Some(profile) = self.people.get_mut(person) {
            let renames = rekey(&mut profile.prints);
            identity_checks::rename_kept_keys(&mut profile.kept_checks, &renames);
        }
    }

    pub(super) fn exclusions(&mut self, lib: &Library) -> Result<()> {
        self.exclusions = Some(load_exclusions(lib)?);
        Ok(())
    }

    pub(super) fn merge(&mut self, lib: &Library, request: &MergePeople) -> Result<()> {
        self.merge = Some(MergeFiles::load(lib, request)?);
        self.exclusions(lib)?;
        for session in live_identity::list_sidecars(lib.root())? {
            if let Some(sidecar) =
                live_identity::read_person_sidecar(lib.root(), &session, &request.source)?
            {
                self.sidecars.insert(session, sidecar);
            }
        }
        Ok(())
    }

    fn finish(self, lib: &Library, model: &str) -> Result<Option<ReviewEdit>> {
        if self.incomplete_baseline {
            return Ok(None);
        }
        let mut meetings = BTreeMap::new();
        let mut people = BTreeMap::new();
        let mut affected = BTreeSet::new();
        let mut sidecars = BTreeMap::new();
        let mut pending_names = Vec::new();
        let mut confirmations: Option<queue::ConfirmationSnapshot> = None;
        let lookup = lib.meeting_lookup()?;
        for (id, before) in &self.meetings {
            let after = lookup.load(id)?;
            if let Some(mut change) =
                MeetingChange::between(MeetingState::of(before), MeetingState::of(&after))
            {
                if !before.processing.transcript_structure_edited
                    && after.processing.transcript_structure_edited
                {
                    change.original_structure = Some(transcript_structure(before)?);
                }
                // Restore can give a previously cleared sentence its own unnamed
                // line. Only allow Undo to remove that line with its original support.
                if before.import_kind.is_meeting() && !change.segments.is_empty() {
                    let emptied = change.emptied_segments(&after, false, false);
                    if !emptied.is_empty() {
                        change.restore_attachments = attachment_pairs(before)
                            .filter(|(_, id)| emptied.contains(id))
                            .collect();
                    }
                }
                for request in &self.manual_confirmations {
                    if request.revision.meeting() == id
                        && request.input["removal_stamps"].is_array()
                        && let Some(speaker) = request.input["speaker_id"].as_str()
                        && let Some(named) = after.speaker(SpeakerId::parse(speaker)?)
                        && let Some(person) = named.named_person()
                    {
                        let speaker = named.id;
                        let evidence = UserSpeakerEvidence::of(&after);
                        let turns = learnable_speech(&after, speaker)
                            .into_iter()
                            .filter(|&(a, b)| evidence.allows_sample(speaker, person, a, b));
                        if let Some(speech) =
                            schema::RemovedSpeech::from_turns(&after, &named.track, turns)
                        {
                            change.renewal_speech.insert(speaker, speech);
                        }
                    }
                }
                if self.merge.is_none()
                    && (change.split_or_merge(self.line_merge)
                        || change.lines.is_some()
                        || !change.speakers.is_empty()
                        || change.groups.is_some())
                    && before.speakers.iter().any(|sp| {
                        sp.assignment == Assignment::Confirmed && sp.live_promotion.is_none()
                    })
                {
                    let snap = match &confirmations {
                        Some(snap) => snap,
                        None => confirmations.insert(queue::ConfirmationSnapshot::load(lib)?),
                    };
                    pending_names.extend(queue::displaced_manual_names_in(
                        lib,
                        before,
                        &after,
                        model,
                        Some(snap),
                    )?);
                }
                if change.split_or_merge(self.line_merge) && change.lines.is_none() {
                    change.unchanged_lines.clone_from(&before.utterance_people);
                }
                // A caption can replay a member's rejection after grouping.
                // Record both sides so later decisions cannot authorize Undo.
                for (m, stored) in [
                    (before, &mut change.group_rejections.before),
                    (&after, &mut change.group_rejections.after),
                ] {
                    for group in &m.speaker_groups {
                        if change.speakers.iter().any(|s| s.before.id == group.kept) {
                            stored.insert(group.kept, effective_rejections(m, group.kept));
                        }
                    }
                }
                affected.extend(
                    change
                        .speakers
                        .iter()
                        .flat_map(|change| [&change.before, &change.after])
                        .chain(&change.speakers_removed)
                        .chain(&change.speakers_added)
                        .flat_map(|speaker| {
                            speaker
                                .person_id
                                .iter()
                                .chain(speaker.suggestion.iter().map(|s| &s.person_id))
                                .chain(&speaker.rejected_person_ids)
                                .chain(
                                    speaker
                                        .identity_conflict
                                        .iter()
                                        .flat_map(IdentityConflict::people),
                                )
                                .cloned()
                        }),
                );
                if let Some(lines) = &change.lines {
                    affected.extend(
                        lines
                            .before
                            .iter()
                            .chain(&lines.after)
                            .map(|line| line.person_id.clone()),
                    );
                }
                meetings.insert(id.clone(), change);
            }
        }
        for (id, before) in self.people {
            let change = ProfileChange::between(
                before,
                ProfileState::load_capture(lib, &id)?,
                self.merge.is_some(),
            );
            affected.insert(id.clone());
            people.insert(id, change);
        }
        for (session, before) in self.sidecars {
            let after = live_identity::read_sidecar(lib.root(), &session)?.ok_or_else(changed)?;
            if let Some(change) = Change::between(before, after) {
                sidecars.insert(session, change);
            }
        }
        let exclusions = self
            .exclusions
            .map(|before| -> Result<_> { Ok(Change::between(before, load_exclusions(lib)?)) })
            .transpose()?
            .flatten();
        if let Some(exclusions) = &exclusions {
            affected.extend(
                exclusions
                    .before
                    .symmetric_difference(&exclusions.after)
                    .flat_map(|pair| [pair.0.clone(), pair.1.clone()]),
            );
        }
        // A speech edit can withdraw exactly the same sample as People.
        // Capture its owner before the edit in either case. Load each
        // source outside the meeting delta only once.
        let mut dependencies = BTreeMap::<_, Vec<_>>::new();
        for (person, profile) in &people {
            for delta in profile.prints.values() {
                for print in delta.before.iter().chain(&delta.after) {
                    let Some(id) = &print.source.meeting_id else {
                        continue;
                    };
                    let edited = meetings.contains_key(id);
                    let removed_reader = delta.after.is_none()
                        && matches!(
                            print.source.kind,
                            VoiceprintKind::Captions | VoiceprintKind::UiActivity
                        )
                        && (edited
                            || print.removal_key().is_some_and(|key| {
                                profile.removed_confirmations.contains_key(&key)
                            }));
                    if !edited || removed_reader {
                        let readers = dependencies.entry(id.clone()).or_default();
                        if removed_reader {
                            readers.push((person.clone(), print.id.clone()));
                        }
                    }
                }
            }
        }
        let mut sample_meetings = BTreeMap::new();
        for (id, readers) in dependencies {
            let loaded;
            let source = if meetings.contains_key(&id) {
                &self.meetings[&id]
            } else {
                loaded = match lookup.load(&id) {
                    Ok(m) => m,
                    Err(Error::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                };
                sample_meetings.insert(id, loaded.speaker_namespace.clone());
                &loaded
            };
            for (person, key) in readers {
                let profile = people.get_mut(&person).ok_or_else(changed)?;
                if let Some(print) = &profile.prints[&key].before
                    && let Some(owner) = ReaderOwner::at_removal(source, &person, print)
                {
                    profile.removed_readers.insert(key, owner);
                }
            }
            if !(self.line_merge || self.merge.is_some()) && !self.meetings.contains_key(&source.id)
            {
                note_contradicted(source, &mut people, &mut affected)?;
            }
        }
        // Check the original meeting with the same owner snapshots Undo uses.
        if self.merge.is_none() && people.values().any(|change| !change.prints.is_empty()) {
            for meeting in self.meetings.values() {
                if !self.line_merge {
                    note_contradicted(meeting, &mut people, &mut affected)?;
                    continue;
                }
                let evidence = UserSpeakerEvidence::of(meeting);
                for (person, change) in &mut people {
                    change.retire_conflicting_samples(meeting, &evidence, person);
                }
            }
        }
        if meetings.is_empty()
            && people.values().all(|p| {
                p.details.is_none()
                    && p.prints.is_empty()
                    && p.removed_confirmations.is_empty()
                    && p.kept_checks.is_empty()
            })
            && exclusions.is_none()
            && sidecars.is_empty()
        {
            return Ok(None);
        }
        if self.merge.is_none() {
            for (id, change) in &mut meetings {
                let before = &self.meetings[id];
                for delta in &change.speakers {
                    let Some(promotion) = &delta.before.live_promotion else {
                        continue;
                    };
                    if delta.after.live_promotion == delta.before.live_promotion {
                        continue;
                    }
                    let speaker = delta.before.id;
                    let person = &promotion.person_id;
                    let forget = live_identity::forget_fence(lib, person.as_str())?;
                    let snap = match &confirmations {
                        Some(snap) => snap,
                        None => confirmations.insert(queue::ConfirmationSnapshot::load(lib)?),
                    };
                    if queue::pending_reconfirmation_in(
                        lib,
                        before,
                        speaker,
                        person,
                        &forget,
                        model,
                        Some(snap),
                    )? {
                        change
                            .pending_promotions
                            .insert(speaker, queue::naming_revision(before, speaker)?);
                    }
                }
                let Some(lines) = &change.lines else { continue };
                if lines.before.iter().any(|line| !lines.after.contains(line)) {
                    let snap = match &confirmations {
                        Some(snap) => snap,
                        None => confirmations.insert(queue::ConfirmationSnapshot::load(lib)?),
                    };
                    queue::visit_pending_lines_in(
                        lib,
                        before,
                        model,
                        Some(snap),
                        |line, key, input| {
                            if lines.after.contains(line) {
                                return;
                            }
                            // Undo must resume the original explicit request even
                            // when a merge or split displaced the line. An automatic
                            // refresh cannot renew the removed sample.
                            if let Some(request) =
                                queue::pending_line_request(lib, before, key, input, line)
                            {
                                if !pending_names.contains(&request) {
                                    pending_names.push(request);
                                }
                            } else {
                                change.pending_before.push(line.clone());
                            }
                        },
                    )?;
                }
                if !change.pending_before.is_empty() || !self.explicit_line_consent.is_empty() {
                    change.line_recording =
                        Some(queue::MergeVoiceFence::recording_revision(before)?);
                }
            }
        }
        // A pending speaker or line name may have no samples yet.
        // Include its profile so Redo can withdraw work completed after Undo.
        for request in &pending_names {
            let person = PersonId::parse(request.input["person_id"].as_str().ok_or_else(changed)?)?;
            affected.insert(person.clone());
            if let std::collections::btree_map::Entry::Vacant(slot) = people.entry(person) {
                let profile = ProfileState::load_capture(lib, slot.key())?;
                slot.insert(ProfileChange::between(profile.clone(), profile, false));
            }
        }
        let tombstones: BTreeMap<_, _> = affected
            .into_iter()
            .map(|id| {
                Ok((
                    id.clone(),
                    optional_bytes(&tombstone_path(lib.root(), id.as_str()))?,
                ))
            })
            .collect::<Result<_>>()?;
        Ok(Some(ReviewEdit {
            fallbacks: self.fallbacks,
            forgotten_before_naming: self.forgotten_before_naming,
            manual_confirmations: Change {
                before: pending_names,
                after: self.manual_confirmations,
            },
            meetings,
            people,
            sidecars,
            exclusions,
            tombstones,
            sample_meetings,
            merge: self.merge,
            line_merge: self.line_merge,
            refresh_centroids: self.refresh_centroids,
            refresh_confirmations: self.refresh_confirmations,
            explicit_line_consent: self.explicit_line_consent,
            model: model.to_owned(),
            pending_sample_withdrawals: BTreeMap::new(),
            pending_weak_replacements: BTreeMap::new(),
            retrying: false,
        }))
    }
}

fn load_exclusions(lib: &Library) -> Result<BTreeSet<PersonPair>> {
    Ok(person_merge::read_optional(lib, person_merge::SEPARATE)?.unwrap_or_default())
}

/// A later confirmation can accept a caption profile whose flag was already
/// clear. Only scan the library if Undo would send a profile back to review.
fn preserve_accepted_profiles(
    lib: &Library,
    meetings: &BTreeMap<MeetingId, Meeting>,
    people: &mut BTreeMap<PersonId, ProfileChange>,
) -> Result<()> {
    let mut pending = BTreeMap::new();
    for (id, change) in people {
        if let Some(details) = &mut change.details
            && let (Some((before, _)), Some((after, _))) = (&mut details.before, &details.after)
            && before.needs_review
            && !after.needs_review
        {
            pending.insert(id.clone(), &mut before.needs_review);
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    let confirmed = lib.pick_meeting_homes(|original| {
        let meeting = meetings.get(&original.id).unwrap_or(&original);
        let people: Vec<_> = meeting
            .speakers
            .iter()
            .filter(|speaker| speaker.assignment == Assignment::Confirmed)
            .filter_map(|speaker| speaker.named_person())
            .filter(|id| pending.contains_key(*id))
            .cloned()
            .collect();
        (!people.is_empty()).then_some(people)
    })?;
    for people in confirmed {
        for id in people? {
            if let Some(flag) = pending.remove(&id) {
                *flag = false;
            }
        }
        if pending.is_empty() {
            break;
        }
    }
    Ok(())
}

/// A completed decision that can be reversed under the library writer lock.
#[derive(Clone)]
pub struct ReviewEdit {
    fallbacks: BTreeMap<(MeetingId, SpeakerId), String>,
    forgotten_before_naming: BTreeSet<(MeetingId, SpeakerId)>,
    manual_confirmations: Change<Vec<queue::ConfirmationRequest>>,
    meetings: BTreeMap<MeetingId, MeetingChange>,
    people: BTreeMap<PersonId, ProfileChange>,
    sidecars: BTreeMap<String, Change<LiveSidecar>>,
    exclusions: Option<Change<BTreeSet<PersonPair>>>,
    tombstones: BTreeMap<PersonId, Option<Vec<u8>>>,
    sample_meetings: BTreeMap<MeetingId, String>,
    merge: Option<MergeFiles>,
    line_merge: bool,
    refresh_centroids: BTreeSet<SpeakerId>,
    refresh_confirmations: BTreeMap<SpeakerId, (PersonId, Option<DateTime<FixedOffset>>)>,
    explicit_line_consent: BTreeMap<PersonId, String>,
    model: String,
    pending_sample_withdrawals: BTreeMap<PersonId, BTreeSet<String>>,
    pending_weak_replacements: BTreeMap<PersonId, Vec<Voiceprint>>,
    retrying: bool,
}

/// Capture the effects of a decision in the same writer lock as its writes.
/// An applied decision still succeeds if its undo receipt cannot be built.
pub fn record_review_edit<T>(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    model: &str,
    work: impl FnOnce(&mut WriteTx<'_>, &mut Index) -> Result<T>,
) -> Result<(T, Option<ReviewEdit>)> {
    debug_assert!(tx.review_edit.is_none());
    tx.review_edit = Some(ReviewCapture::default());
    let result = work(tx, index);
    let capture = tx
        .review_edit
        .take()
        .expect("the decision owns its capture");
    let outcome = result?;
    let edit = match capture.finish(tx.library(), model) {
        Ok(edit) => edit,
        Err(e) => {
            tracing::warn!(code = e.code(), "review decision applied; undo unavailable");
            None
        }
    };
    Ok((outcome, edit))
}

impl ReviewEdit {
    /// Replay a decision once its complete preflight has passed. If an I/O
    /// error interrupts publication, the receipt can finish that same write.
    pub fn replay(&mut self, lib: &Library, redo: bool) -> Result<()> {
        if let Some(err) = self.replay_with_followup(lib, redo)? {
            tracing::warn!(
                code = err.code(),
                "replay saved; a follow-up could not be queued"
            );
        }
        Ok(())
    }

    /// Replay a decision and return any non-fatal follow-up error (such as
    /// failing to enqueue the meeting's search-vector refresh) separately from
    /// replay failure so callers keep their Undo/Redo stacks aligned with disk.
    pub fn replay_with_followup(&mut self, lib: &Library, redo: bool) -> Result<Option<Error>> {
        self.replay_checked(lib, redo, || Ok(()))
            .map(|warning| warning.map(|(_, error)| error))
    }

    fn single_meeting_recovery_target(&self) -> Option<MeetingId> {
        (self.meetings.len() == 1
            && self.merge.is_none()
            && self.exclusions.is_none()
            && self.sidecars.is_empty())
        .then(|| self.meetings.keys().next().cloned())
        .flatten()
    }

    /// Check cancellation after acquiring the writer and keep the warning
    /// code separate from a refusal to apply the edit.
    pub fn replay_checked(
        &mut self,
        lib: &Library,
        redo: bool,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<Option<(&'static str, Error)>> {
        with_index_checked(lib, check, |tx, index| {
            if let Some(meeting) = self.single_meeting_recovery_target() {
                // Only a missing target invalidates this receipt. Other
                // failures opening the recovery record remain retryable.
                tx.begin_transcript_merge(&meeting)
                    .map_err(missing_as_changed)?;
                let mut next = self.clone();
                let mut published_meeting = false;
                let result = next.replay_locked(tx, index, redo, true, &mut published_meeting);
                match tx.finish_transcript_merge(result) {
                    Ok(warning) => {
                        *self = next;
                        Ok(warning)
                    }
                    Err(error) => {
                        if published_meeting {
                            *self = next;
                        }
                        Err(error)
                    }
                }
            } else {
                let mut published_meeting = false;
                self.replay_locked(tx, index, redo, false, &mut published_meeting)
            }
        })
    }

    /// Reclaim slots filled by delayed reconfirmation in either direction.
    /// Never evict independent evidence to make room for a restored sample.
    fn restore_confirmation_capacity(
        &self,
        redo: bool,
        change: &ProfileChange,
        prints: &mut Voiceprints,
        meetings: &BTreeMap<MeetingId, Meeting>,
        withdrawals: &mut BTreeSet<String>,
    ) -> Result<()> {
        let models: BTreeSet<_> = change
            .prints
            .values()
            .filter_map(|delta| delta.sides(redo).1.as_ref())
            .filter(|print| print.strength == Strength::Confirmed)
            .map(|print| &print.model)
            .collect();
        for model in models {
            let mut count = 0;
            let mut replacements = Vec::new();
            for print in &prints.embeddings {
                if &print.model != model
                    || print.strength != Strength::Confirmed
                    || withdrawals.contains(&print.id)
                {
                    continue;
                }
                let meeting = print
                    .source
                    .meeting_id
                    .as_ref()
                    .and_then(|id| meetings.get(id));
                if print.source.line.is_some()
                    && let Some(m) = meeting
                    && !line_sample_supported(m, print, &prints.person_id)
                    && !self.meetings[&m.id].supports_rekeyed_sample(
                        redo,
                        m,
                        print,
                        &prints.person_id,
                    )
                {
                    withdrawals.insert(print.id.clone());
                    continue;
                }
                count += 1;
                if !change.known_prints.contains_key(&print.id)
                    && !change.prints.contains_key(&print.id)
                    && matches!(
                        print.source.kind,
                        VoiceprintKind::Confirmation | VoiceprintKind::LiveConfirmation
                    )
                    && let Some(meeting) = meeting
                    && self
                        .refresh_confirmations
                        .iter()
                        .any(|(&speaker, (person, _))| {
                            person == &prints.person_id
                                && sample_of_speaker(print, meeting, speaker, None)
                        })
                {
                    replacements.push(&print.id);
                }
            }
            while count > MAX_CONFIRMED {
                withdrawals.insert(replacements.pop().ok_or_else(changed)?.clone());
                count -= 1;
            }
        }
        // Persist removals with the restored samples, even if a later
        // write fails. The normal withdrawal pass also clears kept checks.
        prints.embeddings.retain(|p| !withdrawals.contains(&p.id));
        Ok(())
    }

    fn replay_locked(
        &mut self,
        tx: &mut WriteTx<'_>,
        index: &mut Index,
        redo: bool,
        use_merge_publish: bool,
        published_meeting: &mut bool,
    ) -> Result<Option<(&'static str, Error)>> {
        let lib = tx.library().clone();
        if person_merge::pending_person_merge(&lib)?.is_some() {
            return Err(Error::LibraryBusy(
                "a profile merge is waiting to finish".into(),
            ));
        }
        for (person, stamp) in &self.tombstones {
            if optional_bytes(&tombstone_path(lib.root(), person.as_str()))? != *stamp {
                return Err(changed());
            }
        }
        let lookup = lib.meeting_lookup()?;
        let mut grouped_sources = Vec::new();
        for (id, namespace) in &self.sample_meetings {
            let source = lookup.load(id).map_err(missing_as_changed)?;
            if &source.speaker_namespace != namespace {
                return Err(changed());
            }
            // A profile-only edit has no meeting delta to validate. Moving a
            // turn or clearing a correction leaves the namespace unchanged.
            if self.merge.is_none() {
                let evidence = UserSpeakerEvidence::of(&source);
                for (person, profile) in &self.people {
                    for delta in profile.prints.values() {
                        if let Some(print) = delta.sides(redo).1
                            && print.source.meeting_id.as_ref() == Some(id)
                            && (requires_current_attribution(print)
                                || profile.contradicted.contains_key(&print.id))
                            && !profile.may_return(&source, &evidence, print, person)
                        {
                            return Err(changed());
                        }
                    }
                }
                if !source.speaker_groups.is_empty() {
                    grouped_sources.push(source);
                }
            }
        }
        // One reading of the queue serves every meeting. Loading them takes a
        // while, so they are checked again just before the first change.
        const IGNORED_JOBS: &[&str] = &[
            queue::CONFIRM_KIND,
            queue::VECTORS_KIND,
            queue::PLAYBACK_KIND,
        ];
        let queue = Queue::open(tx.root())?;
        let active_jobs = queue.active_jobs()?;
        let mut originals = BTreeMap::new();
        let mut meetings = BTreeMap::new();
        for (id, change) in &self.meetings {
            let mut meeting = tx.load_meeting(id).map_err(missing_as_changed)?;
            let (expected, restored) = change.speaker_forget_revisions.sides(redo);
            // An unnamed speaker can be named and then forgotten between the
            // edit and replay. No person tombstone was known at capture time.
            if change
                .speaker_centroids
                .keys()
                .chain(change.speaker_clean_speech.keys())
                .chain(
                    change
                        .speakers_added
                        .iter()
                        .chain(&change.speakers_removed)
                        .map(|s| &s.id),
                )
                .chain(change.speakers.iter().map(|s| &s.before.id))
                .chain(&self.refresh_centroids)
                .chain(self.refresh_confirmations.keys())
                .any(|id| {
                    let current = meeting.speaker_forget_revisions.get(id);
                    current != expected.get(id) && !(self.retrying && current == restored.get(id))
                })
            {
                return Err(changed());
            }
            active_jobs.check_meeting_idle_except(&meeting, IGNORED_JOBS)?;
            originals.insert(id.clone(), meeting.clone());
            // Replay only the affected decisions, including an explicit
            // renewal of the same name or a legacy forget moved by a merge.
            if expected != restored {
                for id in change.speakers.iter().map(|s| s.before.id) {
                    if let Some(revision) = restored.get(&id) {
                        meeting
                            .speaker_forget_revisions
                            .insert(id, revision.clone());
                    } else {
                        meeting.speaker_forget_revisions.remove(&id);
                    }
                }
            }
            change.apply(
                &mut meeting,
                redo,
                self.retrying,
                change
                    .split_or_merge(self.line_merge)
                    .then(|| &originals[id]),
            )?;
            if !redo {
                for (mid, speaker) in &self.forgotten_before_naming {
                    if mid == id {
                        meeting.speaker_mut(*speaker).ok_or_else(changed)?.centroid = None;
                    }
                }
            }
            check_overlay(&meeting, None).map_err(|_| changed())?;
            meetings.insert(id.clone(), meeting);
        }
        // The confirmation worker may have learned from a fresh sample of
        // the exact speaker this edit named or gave new clean speech to (split).
        // Likewise, background `reidentify` after a split may have auto-named
        // a split speaker and written a weak `Auto` sample. Include those in Undo.
        let mut people = self.people.clone();
        let mut replaced_weak = self.pending_weak_replacements.clone();
        let mut extra_sample_withdrawals = if self.retrying {
            self.pending_sample_withdrawals.clone()
        } else {
            BTreeMap::new()
        };
        if self.merge.is_none() && !self.retrying {
            for (id, change) in &self.meetings {
                let meeting = &originals[id];
                let after_replay = &meetings[id];
                let mut lost_ranges: BTreeMap<SpeakerId, Vec<_>> = BTreeMap::new();
                let mut segment_speakers = BTreeSet::new();
                for seg_change in change.segments.values() {
                    // Text-only edits leave independently confirmed audio in place.
                    if !seg_change.moves_speech() {
                        continue;
                    }
                    for seg in [&seg_change.before, &seg_change.after]
                        .into_iter()
                        .flatten()
                    {
                        if let Some(sp_id) = seg.speaker {
                            segment_speakers.insert(sp_id);
                            segment_speakers.insert(super::effective_speaker(meeting, sp_id));
                            segment_speakers.insert(super::effective_speaker(after_replay, sp_id));
                        }
                    }
                    let (from, to) = seg_change.sides(redo);
                    let Some(from) = from else { continue };
                    let Some(raw) = from.speaker else { continue };
                    let shown = super::effective_speaker(meeting, raw);
                    // A split shortens the original segment and creates a
                    // right half. Undo removes that half under its own ID.
                    let start = match to {
                        Some(to)
                            if to.speaker.is_some_and(|s| {
                                super::effective_speaker(after_replay, s) == shown
                            }) =>
                        {
                            to.end
                        }
                        _ => from.start,
                    };
                    if start < from.end {
                        lost_ranges
                            .entry(shown)
                            .or_default()
                            .push((start, from.end));
                        if raw != shown {
                            lost_ranges.entry(raw).or_default().push((start, from.end));
                        }
                    }
                }
                let is_split = !segment_speakers.is_empty();
                let mut reconciled_speakers = BTreeSet::new();
                let mut reconcile_confirmed_samples =
                    |sp_id: SpeakerId, person: &PersonId, check_evicted: bool| -> Result<()> {
                        let Some(profile) = people.get_mut(person) else {
                            return Ok(());
                        };
                        let current = lib.load_voiceprints(person)?;
                        let current_ids: BTreeSet<String> =
                            current.embeddings.iter().map(|p| p.id.clone()).collect();
                        let shared_renewal = !check_evicted
                            && profile.reconcile_renewals(
                                &current,
                                meeting,
                                after_replay,
                                Some(sp_id),
                                change.renewal_speech.get(&sp_id),
                                &self.manual_confirmations,
                            )?;
                        // The worker can replace a temporary centroid with
                        // separate turn samples. Replay the completed result.
                        if !check_evicted
                            && let Some(id) = self.fallbacks.get(&(meeting.id.clone(), sp_id))
                            && !current_ids.contains(id)
                            && let Some(saved) = profile.known_prints.get(id)
                        {
                            // A repeat may have kept the first confirmation's
                            // fallback unchanged. Only restore it if it was
                            // already there before this particular decision.
                            if !shared_renewal
                                && profile.can_restore_centroid(&current, saved, meeting, sp_id)
                            {
                                profile
                                    .prints
                                    .entry(id.clone())
                                    .and_modify(|change| change.after = None)
                                    .or_insert_with(|| Change {
                                        before: Some(saved.clone()),
                                        after: None,
                                    });
                            } else {
                                profile.prints.remove(id);
                            }
                        }
                        let mut added_replacement_sample = false;
                        for print in current.embeddings {
                            if print.strength == Strength::Confirmed
                                && matches!(
                                    print.source.kind,
                                    VoiceprintKind::Confirmation | VoiceprintKind::LiveConfirmation
                                )
                                && sample_of_speaker(&print, meeting, sp_id, None)
                            {
                                // Only the transferred audio belongs to the split.
                                // Learning from an unchanged turn must survive
                                // Undo without becoming an insertion on Redo.
                                if check_evicted
                                    && !lost_ranges.get(&sp_id).is_some_and(|spans| {
                                        super::transcript_edits::sample_overlaps_merge_lines(
                                            &print, spans,
                                        )
                                    })
                                {
                                    continue;
                                }
                                if let Some(sample) = profile.prints.get_mut(&print.id) {
                                    sample.after = Some(print);
                                } else if !profile.known_prints.contains_key(&print.id) {
                                    added_replacement_sample = true;
                                    profile.learned(print);
                                }
                            }
                        }
                        if check_evicted && added_replacement_sample {
                            let evicted: Vec<(String, Voiceprint)> = profile
                                .known_prints
                                .iter()
                                .filter(|(vp_id, orig)| {
                                    orig.strength == Strength::Confirmed
                                        && matches!(
                                            orig.source.kind,
                                            VoiceprintKind::Confirmation
                                                | VoiceprintKind::LiveConfirmation
                                        )
                                        && sample_of_speaker(orig, meeting, sp_id, None)
                                        && !current_ids.contains(vp_id.as_str())
                                        && !profile.prints.contains_key(vp_id.as_str())
                                })
                                .map(|(vp_id, orig)| (vp_id.clone(), orig.clone()))
                                .collect();
                            for (vp_id, orig) in evicted {
                                profile.prints.insert(
                                    vp_id,
                                    Change {
                                        before: Some(orig),
                                        after: None,
                                    },
                                );
                            }
                        }
                        Ok(())
                    };
                if !redo && !self.line_merge {
                    for sp_change in &change.speakers {
                        let Some(person) = sp_change.after.named_person() else {
                            continue;
                        };
                        // Renewals and manual confirmations of recording-time
                        // names can teach a voice without changing the name.
                        let revisions = &change.speaker_forget_revisions;
                        let speaker = &sp_change.after.id;
                        let newly_confirmed = sp_change.after.assignment == Assignment::Confirmed
                            && (sp_change.before.assignment != Assignment::Confirmed
                                || sp_change.before.person_id != sp_change.after.person_id
                                || revisions.before.get(speaker) != revisions.after.get(speaker)
                                || (sp_change.before.live_promotion.is_some()
                                    && sp_change.after.live_promotion.is_none()));
                        let segment_confirmed = is_split
                            && sp_change.after.assignment == Assignment::Confirmed
                            && (change
                                .speaker_clean_speech
                                .contains_key(&sp_change.after.id)
                                || segment_speakers.contains(&sp_change.after.id));
                        if !newly_confirmed && !segment_confirmed {
                            continue;
                        }
                        reconciled_speakers.insert(sp_change.after.id);
                        reconcile_confirmed_samples(sp_change.after.id, person, segment_confirmed)?;
                    }
                    // Also reconcile already-Confirmed speakers whose identity did not change
                    // on edits that moved segments (e.g. merging into a legacy meeting without
                    // stored `clean_speech`).
                    for sp in &meeting.speakers {
                        if is_split
                            && sp.assignment == Assignment::Confirmed
                            && segment_speakers.contains(&sp.id)
                            && reconciled_speakers.insert(sp.id)
                            && let Some(person) = sp.named_person()
                        {
                            reconcile_confirmed_samples(sp.id, person, true)?;
                        }
                    }
                }
                // Voice and caption matches can add a weak Auto centroid
                // even on correction-only edits. Older activity matches did too.
                let can_reidentify = self.line_merge || is_split;
                let replacements = change
                    .speakers
                    .iter()
                    .filter_map(|s| {
                        let (expected, desired) = s.sides(redo);
                        replayed_replacement(meeting, expected, desired).then_some(expected.id)
                    })
                    .collect::<BTreeSet<_>>();
                if can_reidentify
                    || !replacements.is_empty()
                    || change
                        .speakers
                        .iter()
                        .any(|s| super::live_speaker::live_name(s.sides(redo).1).is_some())
                {
                    for orig_sp in &meeting.speakers {
                        if orig_sp.assignment != Assignment::Auto
                            || !orig_sp.auto_source.is_some_and(reidentified_source)
                        {
                            continue;
                        }
                        let Some(person) = orig_sp.named_person() else {
                            continue;
                        };
                        let restored = after_replay.speaker(orig_sp.id);
                        let restores_live =
                            restored.and_then(super::live_speaker::live_name).is_some();
                        let still_same_auto = restored.is_some_and(|s| {
                            s.assignment == Assignment::Auto
                                && s.auto_source.is_some_and(reidentified_source)
                                && s.named_person() == Some(person)
                                && s.centroid == orig_sp.centroid
                        });
                        if still_same_auto
                            || (!can_reidentify
                                && !restores_live
                                && !replacements.contains(&orig_sp.id))
                        {
                            continue;
                        }
                        let auto_id = super::unique_weak_sample_id(meeting, orig_sp.id, person)?;
                        let vps = lib.load_own_voiceprints(person)?;
                        for print in vps.embeddings {
                            if print.source.kind == VoiceprintKind::Auto
                                && print.strength == Strength::Weak
                                && sample_of_speaker(&print, meeting, orig_sp.id, auto_id.as_ref())
                            {
                                // Moving an interior turn can preserve the sample
                                // ID (same start and end) but change its ranges.
                                // Replace the intervening match during preflight
                                // so the later cleanup leaves the original intact.
                                if let Some((None, Some(old))) = people
                                    .get(person)
                                    .and_then(|profile| profile.prints.get(&print.id))
                                    .map(|delta| delta.sides(redo))
                                    && old.source.kind == VoiceprintKind::Auto
                                    && old.strength == Strength::Weak
                                    && sample_of_speaker(
                                        old,
                                        after_replay,
                                        orig_sp.id,
                                        auto_id.as_ref(),
                                    )
                                {
                                    replaced_weak.entry(person.clone()).or_default().push(print);
                                    continue;
                                }
                                // An intervening match is not part of the edit.
                                // Redo must not restore its weak sample.
                                extra_sample_withdrawals
                                    .entry(person.clone())
                                    .or_default()
                                    .insert(print.id);
                            }
                        }
                    }
                }
                if !can_reidentify {
                    continue;
                }
                // Split Undo already captured explicit confirmations above.
                // Reader evidence can also arrive under an old name between
                // edits, even when the speaker is no longer named.
                let owners = super::transcript_edits::speech_sample_owners(
                    &lib,
                    meeting,
                    &lost_ranges.keys().copied().collect(),
                    self.line_merge.then_some(after_replay),
                )?;
                for owner in &owners {
                    let speaker = owner.speaker;
                    let person = &owner.person;
                    let mut profile = people.get_mut(person);
                    let auto_id = super::unique_weak_sample_id(meeting, speaker, person)?;
                    let prints = lib.load_own_voiceprints(person)?;
                    for print in prints.embeddings {
                        let confirmation = (self.line_merge || redo)
                            && profile.is_some()
                            && print.strength == Strength::Confirmed
                            && matches!(
                                print.source.kind,
                                VoiceprintKind::Confirmation | VoiceprintKind::LiveConfirmation
                            );
                        let reader = matches!(
                            print.source.kind,
                            VoiceprintKind::Captions | VoiceprintKind::UiActivity
                        );
                        let moved_audio = (confirmation || reader)
                            && lost_ranges.get(&speaker).is_some_and(|spans| {
                                super::transcript_edits::sample_overlaps_merge_lines(&print, spans)
                            });
                        let conflicting_line = super::transcript_edits::sample_overlaps_merge_lines(
                            &print,
                            &owner.conflicting_lines,
                        );
                        if !(moved_audio || conflicting_line)
                            || !sample_of_speaker(&print, meeting, speaker, auto_id.as_ref())
                        {
                            continue;
                        }
                        if let Some(sample) =
                            profile.as_mut().and_then(|p| p.prints.get_mut(&print.id))
                        {
                            if redo {
                                sample.before = Some(print);
                            } else {
                                sample.after = Some(print);
                            }
                        } else {
                            extra_sample_withdrawals
                                .entry(person.clone())
                                .or_default()
                                .insert(print.id);
                        }
                    }
                }
            }
        }
        if self.line_merge && !redo {
            preserve_accepted_profiles(&lib, &meetings, &mut people)?;
        }
        let mut profiles = BTreeMap::new();
        let mut restored_weak = BTreeSet::new();
        let mut models = BTreeSet::new();
        for (id, change) in &mut people {
            let mut profile =
                ProfileState::load_for_replay(&lib, id, !change.kept_checks.is_empty())?;
            if !self.retrying {
                if redo {
                    for request in &self.manual_confirmations.before {
                        if request.is_current(&originals[request.revision.meeting()])? {
                            change.reconcile_resumed_samples(
                                &profile,
                                request,
                                &originals[request.revision.meeting()],
                                &meetings[request.revision.meeting()],
                            )?;
                        }
                    }
                } else {
                    change.capture_line_samples(
                        &profile.prints,
                        &self.manual_confirmations,
                        &originals,
                        &meetings,
                    )?;
                }
            }
            // Undo cannot move a name back to the source while leaving
            // independently learned speech on the surviving profile.
            if !redo && self.merge.as_ref().is_some_and(|merge| &merge.keep == id) {
                for print in &profile.prints.embeddings {
                    if change.known_prints.contains_key(&print.id)
                        || !requires_current_attribution(print)
                    {
                        continue;
                    }
                    let Some(mid) = &print.source.meeting_id else {
                        continue;
                    };
                    // A correction can exclude a speaker's turn from new
                    // learning without removing its existing confirmation.
                    // Only line samples take their owner from the correction.
                    let owns = |m: &Meeting| {
                        if print.source.line.is_some() {
                            super::attribution::line_sample_supported(m, print, id)
                        } else {
                            speaker_sample_supported(m, print, id, None)
                        }
                    };
                    if let Some(restored) = meetings.get(mid)
                        && !owns(restored)
                        && owns(&originals[mid])
                    {
                        return Err(changed());
                    }
                }
            }
            if !redo && !self.retrying {
                // Redo must also restore samples the confirmation worker added after the edit.
                change.print_order.after = profile.print_order();
            }
            for change in change.prints.values() {
                models.extend(
                    change
                        .before
                        .iter()
                        .chain(&change.after)
                        .map(|print| print.model.clone()),
                );
            }
            if let Some(replaced) = replaced_weak.get(id) {
                profile.prints.embeddings.retain(|p| !replaced.contains(p));
            }
            change.apply(&mut profile, redo, self)?;
            if self.merge.is_none() {
                for (meeting_id, restored) in &mut meetings {
                    if !redo && change.restores_removal(redo) {
                        self.meetings[meeting_id].withdraw_excluded_centroids(
                            restored,
                            id,
                            &profile.prints,
                        )?;
                    }
                    if self.meetings[meeting_id].split_or_merge(self.line_merge)
                        && change.restore_lost_matches(
                            &originals[meeting_id],
                            restored,
                            &mut profile.prints,
                        )
                    {
                        restored_weak.insert(id.clone());
                    }
                }
            }
            // Validate against the replayed meeting before writing either
            // the transcript or the profile. A later rename may be absent
            // from the original edit's speaker changes.
            if self.merge.is_none() && !change.prints.is_empty() {
                for meeting in meetings.values() {
                    let evidence = UserSpeakerEvidence::of(meeting);
                    if profile.prints.embeddings.iter().any(|print| {
                        print.source.meeting_id.as_ref() == Some(&meeting.id)
                            && print.source.line.is_none()
                            && change.prints.contains_key(&print.id)
                            && !extra_sample_withdrawals
                                .get(id)
                                .is_some_and(|ids| ids.contains(&print.id))
                            && !change.may_return(meeting, &evidence, print, id)
                    }) {
                        return Err(changed());
                    }
                }
                self.restore_confirmation_capacity(
                    redo,
                    change,
                    &mut profile.prints,
                    &meetings,
                    extra_sample_withdrawals.entry(id.clone()).or_default(),
                )?;
            }
            profiles.insert(id.clone(), profile);
        }
        for (id, change) in &self.meetings {
            if self.merge.is_none() && change.withdraws_samples() {
                super::check_sample_owners(&lib, &originals[id])?;
            }
        }
        // A merge can give the kept profile its first e-mail, which meetings
        // outside the edit show too.
        let changes = self.people.values().filter_map(|change| {
            let (before, after) = change.details.as_ref()?.sides(redo);
            Some((&before.as_ref()?.0, &after.as_ref()?.0))
        });
        let mut refresh = super::person_edit::meetings_to_refresh(tx, changes)?;
        refresh.retain(|id| !self.meetings.contains_key(id));
        // A restored caption can make a group member count as confirmed.
        // Validate the profiles replay will publish, including withdrawals,
        // before writing any of them.
        for meeting in meetings
            .values()
            .chain(&grouped_sources)
            .filter(|m| !m.speaker_groups.is_empty())
        {
            let proven = grouping::caption_proven_with(meeting, |id| {
                let mut prints = match profiles.get(id) {
                    Some(p) if p.details.is_none() => Voiceprints::empty(id.clone()),
                    Some(p) => p.prints.clone(),
                    None => lib.load_voiceprints(id)?,
                };
                if let Some(drop_ids) = extra_sample_withdrawals.get(id) {
                    prints.embeddings.retain(|p| !drop_ids.contains(&p.id));
                }
                Ok(prints)
            })?;
            check_overlay(meeting, Some(&proven)).map_err(|_| changed())?;
        }
        let store = self
            .merge
            .as_ref()
            .map(|_| person_merge::enrollment_store(&lib))
            .transpose()?;
        let copies = self
            .merge
            .as_ref()
            .zip(store.as_ref())
            .map(|(merge, store)| merge.stage(&lib, store, redo, self.retrying))
            .transpose()?
            .unwrap_or_default();
        let mut sidecars = Vec::new();
        for (session, change) in &self.sidecars {
            let mut current =
                live_identity::read_sidecar(lib.root(), session)?.ok_or_else(changed)?;
            change.replace(&mut current, redo, self.retrying)?;
            sidecars.push(current);
        }
        let exclusions = if let Some(change) = &self.exclusions {
            let mut current = load_exclusions(&lib)?;
            change.replace(&mut current, redo, self.retrying)?;
            Some(current)
        } else {
            None
        };
        // Redo removes a profile again. Refuse when a newer action linked
        // it to a meeting or live turn outside the original merge.
        if let Some(merge) = &self.merge
            && redo
        {
            let linked = lib.pick_meeting_homes(|original| {
                let meeting = meetings.get(&original.id).unwrap_or(&original);
                (meeting_references_person(meeting, &merge.source)
                    || meeting
                        .live_attributions
                        .iter()
                        .any(|turn| turn.person_id.as_ref() == Some(&merge.source)))
                .then_some(())
            })?;
            if let Some(found) = linked.into_iter().next() {
                found?;
                return Err(changed());
            }
            for session in live_identity::list_sidecars(lib.root())? {
                if !self.sidecars.contains_key(&session)
                    && live_identity::read_person_sidecar(lib.root(), &session, &merge.source)?
                        .is_some()
                {
                    return Err(changed());
                }
            }
        }

        // Held until this replay returns: no job starts between this check and
        // its last write. Undoing a failed line merge comes after that.
        let _fence = crate::cleanup::claim_fence(tx.root())?;
        let active_jobs = queue.active_jobs()?;
        for meeting in originals.values() {
            active_jobs.check_meeting_idle_except(meeting, IGNORED_JOBS)?;
        }

        // A completed confirmation is already represented by its samples.
        // In either direction only resume work that was still pending
        // when this side of the edit was superseded.
        if !self.retrying {
            let displaced = if redo {
                &mut self.manual_confirmations.before
            } else {
                &mut self.manual_confirmations.after
            };
            let mut pending = Vec::new();
            for request in displaced.iter() {
                if let Some(meeting) = originals.get(request.revision.meeting())
                    && request.still_pending(&queue, meeting)?
                {
                    pending.push(request.clone());
                }
            }
            *displaced = pending;
        }
        // One repair list write for all of them, before the first change.
        tx.mark_meetings(originals.keys().chain(&refresh))?;
        self.people = people;
        self.pending_sample_withdrawals = extra_sample_withdrawals;
        self.pending_weak_replacements = replaced_weak;
        let refresh_actions =
            self.merge.is_some() && crate::manual_actions::before_owner_change(tx)?;
        self.retrying = true;
        let mut deferred_people_upserts = Vec::new();
        for profile in profiles.values().filter(|p| p.details.is_some()) {
            let (person, notes) = profile.details.as_ref().expect("existing profile");
            let change = &self.people[&person.id];
            if change.details.is_some() {
                tx.save_person_with_notes(person, notes)?;
                if use_merge_publish {
                    deferred_people_upserts.push(person.clone());
                } else {
                    index.upsert_person(tx, person)?;
                }
            }
            if !change.prints.is_empty()
                || !change.removed_confirmations.is_empty()
                || restored_weak.contains(&person.id)
            {
                tx.save_voiceprints(&profile.prints)?;
            }
            if !change.kept_checks.is_empty() {
                identity_checks::write_kept(tx, &person.id, &profile.kept_checks)?;
            }
        }
        for (person_id, drop_ids) in &self.pending_sample_withdrawals {
            let mut vps = lib.load_own_voiceprints(person_id)?;
            for vp in &vps.embeddings {
                if drop_ids.contains(&vp.id) {
                    models.insert(vp.model.clone());
                }
            }
            let before = vps.embeddings.len();
            vps.embeddings.retain(|vp| !drop_ids.contains(&vp.id));
            if vps.embeddings.len() != before {
                tx.save_voiceprints(&vps)?;
            }
            // Clear kept checks even if a prior interrupted attempt already removed the print.
            identity_checks::clear_sample_kept_checks(tx, person_id, drop_ids)?;
        }
        if self.meetings.values().any(MeetingChange::affects_identity) || !models.is_empty() {
            models.insert(self.model.clone());
            learning::request_all(tx, models)?;
        }
        if let Some(store) = &store {
            for (path, bytes, present) in &copies {
                person_merge::copy_enrollment(store, path, bytes, *present)?;
            }
        }
        let needs_live_notes =
            self.merge.is_some() || self.meetings.values().any(|c| c.live.is_some());
        let names = needs_live_notes.then(|| person_names(&lib)).transpose()?;
        let mut followup_error = None;
        for mut meeting in meetings.into_values() {
            let change = &self.meetings[&meeting.id];
            if let Some(names) = &names
                && (self.merge.is_some() || change.live.is_some())
            {
                live_identity::refresh_review_notes(&mut meeting, names);
            }
            if change.affects_identity() || !change.segments.is_empty() {
                meeting.set_generated_stale();
            }
            if self.merge.is_none() {
                // A promotion covers every turn, including samples learned
                // after Undo. A line correction can revoke it without moving audio.
                super::retract_live_samples(tx, &originals[&meeting.id], &meeting)?;
            }
            // Revision inputs are settled here; reuse one capture across line
            // withdrawal, speaker reconfirmation, and centroid refresh below.
            let mut meeting_revision: Option<crate::publication::TranscriptRevision> = None;
            if change.lines.is_some() && self.merge.is_none() {
                let before = &originals[&meeting.id].utterance_people;
                let same_recording = match &change.line_recording {
                    Some(audio) => *audio == queue::MergeVoiceFence::recording_revision(&meeting)?,
                    None => false,
                };
                let mut rekeyed = Vec::new();
                let mut lines_to_confirm = Vec::new();
                let already_applied = before == &meeting.utterance_people;
                for line in &meeting.utterance_people {
                    let person = &line.person_id;
                    // Pending confirmations already follow the same attribution.
                    // Move any completed evidence in place without learning again.
                    if !already_applied
                        && let Some(previous) = change.previous_spelling(redo, line, before)
                    {
                        if line.live_decision.is_none() {
                            rekeyed.push((
                                person.clone(),
                                previous,
                                SegmentFingerprint::from(line),
                            ));
                        }
                        continue;
                    }
                    if already_applied || before.contains(line) {
                        continue;
                    }
                    let fence = live_identity::forget_fence(&lib, person.as_str())?;
                    let had_withdrawn_line_sample = !redo
                        && self.people.get(person).is_some_and(|p| {
                            let fp = SegmentFingerprint::from(line);
                            p.prints.values().any(|c| {
                                c.before.as_ref().is_some_and(|vp| {
                                    vp.source.meeting_id.as_ref() == Some(&meeting.id)
                                        && vp.source.line.as_ref() == Some(&fp)
                                })
                            })
                        });
                    let renewed = if redo {
                        self.explicit_line_consent.get(person) == Some(&fence)
                    } else {
                        change.pending_before.contains(line)
                    };
                    // A correction may have changed profiles since Forget.
                    // Only resume learning that the edit actually displaced.
                    if (same_recording && renewed) || had_withdrawn_line_sample {
                        lines_to_confirm.push(line);
                    }
                }
                super::transcript_edits::rekey_line_samples(tx, &meeting, rekeyed)?;
                if self.line_merge {
                    let requests = super::attribution::line_confirmation_requests(
                        tx,
                        &meeting,
                        &self.model,
                        lines_to_confirm.into_iter(),
                        true,
                    )?;
                    meeting.pending_confirmations.extend(requests);
                } else {
                    // Replaying attribution is not fresh permission to
                    // recreate a sample independently removed in People.
                    super::attribution::queue_line_confirmations(
                        tx,
                        &meeting,
                        &self.model,
                        lines_to_confirm.into_iter(),
                        true,
                    )?;
                }
                let revision = meeting_revision
                    .insert(crate::publication::TranscriptRevision::capture(&meeting)?);
                let _ = super::withdraw_line_samples(tx, before, &meeting, Some(revision))?;
            }
            let mut dispatch_confirmations = self.line_merge;
            let audio_available = meeting
                .recording
                .as_ref()
                .is_some_and(|r| r.state == RecordingState::Available);
            if audio_available {
                for request in self.manual_confirmations.sides(redo).1 {
                    if request.revision.meeting() == &meeting.id {
                        if !meeting.pending_confirmations.contains(request) {
                            meeting.pending_confirmations.push(request.clone());
                        }
                        dispatch_confirmations = true;
                    }
                }
            }
            // Undo of a split or merge can withdraw the only new sample
            // after the previous edit's confirmation has already expired.
            let mut authorized_reconfirm = BTreeSet::new();
            let mut refresh = self.refresh_confirmations.clone();
            if audio_available && !redo {
                // The original job may have expired while the name was absent,
                // even if the speaker kept every turn and its centroid.
                for (&id, revision) in &change.pending_promotions {
                    if let Some(promotion) =
                        meeting.speaker(id).and_then(|s| s.live_promotion.as_ref())
                        && *revision == queue::naming_revision(&meeting, id)?
                    {
                        refresh.insert(id, (promotion.person_id.clone(), Some(promotion.at)));
                    }
                }
            }
            if audio_available && !refresh.is_empty() {
                let revision = match &meeting_revision {
                    Some(rev) => rev,
                    None => meeting_revision
                        .insert(crate::publication::TranscriptRevision::capture(&meeting)?),
                };
                for (&id, (person, promotion_at)) in &refresh {
                    if let Some(sp) = meeting.speaker(id)
                        && sp.assignment == Assignment::Confirmed
                        && sp.named_person() == Some(person)
                        && sp.live_promotion.as_ref().map(|promo| promo.at) == *promotion_at
                        && super::effective_speaker(&meeting, id) == id
                        && meeting.segments.iter().any(|s| s.speaker == Some(id))
                    {
                        authorized_reconfirm.insert(id);
                        if sp.centroid.is_some()
                            || (sp.live_promotion.is_some()
                                && !self.refresh_centroids.contains(&id))
                        {
                            let request = super::transcript_edits::reconfirm_request(
                                tx,
                                &meeting,
                                id,
                                person,
                                &self.model,
                                revision,
                            )?;
                            meeting.pending_confirmations.push(request);
                            dispatch_confirmations = true;
                        }
                    }
                }
            }
            // Re-embed any newly added, restored or cleared-centroid speakers when audio is
            // available. A speaker an edit emptied and removed comes back on Undo through
            // `speakers_removed` and may have no centroid to restore.
            if audio_available {
                let mut needs_centroid = Vec::new();
                for id in change
                    .speakers_added
                    .iter()
                    .chain(&change.speakers_removed)
                    .map(|s| s.id)
                    .chain(change.speaker_centroids.keys().copied())
                    .chain(self.refresh_centroids.iter().copied())
                    .collect::<BTreeSet<_>>()
                {
                    let Some(sp) = meeting.speaker(id) else {
                        continue;
                    };
                    // Replay can withdraw the only sample and clear the centroid
                    // together. Use the same evidence as the forward edit, after
                    // checking that no subsequent forget changed the receipt.
                    if sp.centroid.is_some()
                        || !super::transcript_edits::has_eligible_turn(&meeting, id)
                        || (!authorized_reconfirm.contains(&id)
                            && super::transcript_edits::speaker_voice_is_forgotten(
                                &lib,
                                &meeting,
                                sp,
                                &self.model,
                            )?)
                    {
                        continue;
                    }
                    needs_centroid.push(id);
                }
                if !needs_centroid.is_empty() {
                    let revision = match meeting_revision {
                        Some(rev) => rev,
                        None => crate::publication::TranscriptRevision::capture(&meeting)?,
                    };
                    let mut forget_fences = BTreeMap::new();
                    let mut reconfirm_speakers = BTreeMap::new();
                    let mut reconfirm_live_promotions = BTreeMap::new();
                    for &sp_id in &needs_centroid {
                        if let Some(sp) = meeting.speaker(sp_id)
                            && let Some(pid) = sp.named_person()
                        {
                            let fence = live_identity::forget_fence(&lib, pid.as_str())?;
                            forget_fences.insert(sp_id, (pid.clone(), fence.clone()));
                            if sp.assignment == Assignment::Confirmed
                                && (!self.line_merge
                                    || !redo
                                    || authorized_reconfirm.contains(&sp_id))
                                && super::effective_speaker(&meeting, sp_id) == sp_id
                            {
                                reconfirm_speakers.insert(sp_id, (pid.clone(), fence));
                                if let Some(promo) = &sp.live_promotion {
                                    reconfirm_live_promotions.insert(sp_id, promo.at);
                                }
                            }
                        }
                    }
                    let input = super::SpeakerCentroidsInput {
                        meeting_id: meeting.id.clone(),
                        model: self.model.clone(),
                        speaker_namespace: meeting.speaker_namespace.clone(),
                        speakers: needs_centroid,
                        speaker_forget_revisions: meeting.speaker_forget_revisions.clone(),
                        forget_fences,
                        person_forget_fences: live_identity::forget_fences(&lib)?,
                        reconfirm_speakers,
                        reconfirm_live_promotions,
                    };
                    let value = serde_json::to_value(&input).map_err(|error| {
                        Error::Internal(format!("speaker centroids input: {error}"))
                    })?;
                    let key = format!("{}/centroids/{:032x}", meeting.id, rand::random::<u128>());
                    // A replayed centroid can itself spawn a confirmation.
                    // Keep the same removal and capacity rules on that job.
                    let request = queue::ConfirmationRequest::new(tx, key, value, revision)
                        .bind_speakers(&meeting, input.speakers)?;
                    meeting.pending_confirmations.push(request);
                    dispatch_confirmations = true;
                }
            }
            if use_merge_publish {
                meeting.updated_at = schema::now();
                let publish_err = tx.publish_meeting_edit(&meeting)?;
                *published_meeting = true;
                if let Some(error) = publish_err {
                    followup_error.get_or_insert(("meeting_save_incomplete", error));
                }
                if let Err(error) = index.upsert_meeting(tx, &meeting) {
                    followup_error.get_or_insert(("index_refresh_failed", error));
                }
            } else {
                save_and_index(tx, index, &mut meeting)?;
            }
            if (change.groups.is_some() || change.lines.is_some() || !change.segments.is_empty())
                && let Err(error) = queue::request_vectors(tx, &meeting.id, None)
            {
                followup_error.get_or_insert(("search_refresh_failed", error));
            }
            if dispatch_confirmations
                && let Err(error) = queue::dispatch_confirmations(tx, &mut meeting)
            {
                followup_error.get_or_insert(("voice_refresh_pending", error));
            }
        }
        for person in deferred_people_upserts {
            if let Err(error) = index.upsert_person(tx, &person) {
                followup_error.get_or_insert(("index_refresh_failed", error));
            }
        }
        for sidecar in sidecars {
            live_identity::write_sidecar(tx.root(), &sidecar)?;
        }
        super::person_edit::rerender_meetings(tx, index, &refresh)?;
        if let Some(exclusions) = exclusions {
            fsutil::write_json_atomic(
                &person_merge::file(&lib, person_merge::SEPARATE),
                &exclusions,
            )?;
        }
        if let Some((merge, store)) = self.merge.as_ref().zip(store.as_ref()) {
            for (path, bytes, _) in &copies {
                person_merge::copy_enrollment(store, path, bytes, true)?;
            }
            if redo {
                person_merge::save_merge_redirect(tx, &merge.source, &merge.keep)?;
            } else {
                person_merge::remove_merge_redirect(tx, &merge.source)?;
            }
        }
        for profile in profiles.into_values().filter(|p| p.details.is_none()) {
            let id = profile.prints.person_id;
            let listed: Vec<_> = self
                .merge
                .as_ref()
                .filter(|m| redo && m.source == id)
                .map(|m| {
                    m.enrollment
                        .iter()
                        .map(|f| (f.name.clone(), f.mark.clone()))
                        .collect()
                })
                .unwrap_or_default();
            match tx.delete_person_dir_listed(&id, &listed) {
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            if use_merge_publish {
                if let Err(error) = index.remove_person(tx, &id) {
                    followup_error.get_or_insert(("index_refresh_failed", error));
                }
            } else {
                index.remove_person(tx, &id)?;
            }
        }
        if refresh_actions {
            crate::manual_actions::after_owner_change(tx, index);
        }
        if let Some(merge) = &self.merge
            && !redo
        {
            merge.clean_keep(&lib)?;
        }
        self.pending_sample_withdrawals.clear();
        self.pending_weak_replacements.clear();
        self.retrying = false;
        Ok(followup_error)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Cleanup class (merge undo): a kept enrollment file that cannot be
    /// looked at is not "absent". Read as absent it would be recorded as a
    /// copy the merge made, and undoing the merge would delete the kept
    /// profile's own reading; the capture fails instead (the merge is
    /// refused before anything changes).
    #[test]
    #[cfg(unix)]
    fn a_kept_reading_that_cannot_be_checked_fails_the_merge_capture() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let keep = PersonId::parse("p-a1a1a1").unwrap();
        let source = PersonId::parse("p-b2b2b2").unwrap();
        let to = lib.person_dir(&keep).join("enrollment");
        let name = crate::ops::tests::kept_enrollment(&lib, &source, b"synthetic");
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join(name), b"synthetic").unwrap();
        let request = MergePeople {
            keep: keep.clone(),
            source,
            revision: "manual-synthetic".into(),
        };
        // Listable, but nothing in it can be looked at.
        fs::set_permissions(&to, fs::Permissions::from_mode(0o600)).unwrap();
        let unknown = MergeFiles::load(&lib, &request);
        fs::set_permissions(&to, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(unknown.err().map(|e| e.code()), Some("io"));
        let known = MergeFiles::load(&lib, &request).unwrap();
        assert!(known.enrollment[0].already_in_keep);
    }

    /// Cleanup class (receipt coverage): a speaker an edit removes or adds is
    /// part of the decision, so the people it names or suggests are captured
    /// for forget fences, not only people on speakers the edit changed.
    #[test]
    fn removed_and_added_speakers_contribute_their_people_to_the_receipt() {
        use crate::schema::{ProcessingStatus, Source, Suggestion, Track, TrackRole};
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let carl = PersonId::parse("p-c3c3c3").unwrap();
        let mut m = Meeting::new(
            MeetingId::parse("m-445566").unwrap(),
            Source::Import,
            schema::now(),
        );
        m.processing.status = ProcessingStatus::Done;
        m.tracks = vec![Track {
            id: "t0".into(),
            role: TrackRole::Mixed,
        }];
        let mut s1 = Speaker::new(SpeakerId::new(1).unwrap(), "t0");
        s1.talk_s = 4.0;
        let mut s2 = Speaker::new(SpeakerId::new(2).unwrap(), "t0");
        s2.talk_s = 3.0;
        s2.assignment = Assignment::Suggested;
        s2.suggestion = Some(Suggestion {
            person_id: carl.clone(),
            score: 0.7,
        });
        m.speakers = vec![s1, s2];
        for (id, speaker, start, end, text) in [
            (0, 1, 0.0, 4.0, "Synthetic first line."),
            (1, 2, 5.0, 8.0, "Synthetic second line."),
        ] {
            m.segments.push(Segment {
                id,
                track: "t0".into(),
                speaker: Some(SpeakerId::new(speaker).unwrap()),
                start,
                end,
                text: text.into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            });
        }
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)
        })
        .unwrap();
        let spec = crate::ops::plan_line_merge(&m, &[0], crate::ops::MergeKeep::First).unwrap();
        let (outcome, edit) = crate::ops::with_index(&lib, |tx, index| {
            record_review_edit(tx, index, "model", |tx, index| {
                crate::ops::merge_transcript_lines(
                    tx,
                    index,
                    &m.id,
                    &spec,
                    "model",
                    &Default::default(),
                )
            })
        })
        .unwrap();
        assert!(outcome.speaker_removed);
        let edit = edit.unwrap();
        assert!(
            edit.tombstones.contains_key(&carl),
            "the removed speaker's suggestion must be fenced for Undo"
        );
        assert_eq!(edit.meetings[&m.id].speakers_removed.len(), 1);
    }
}
