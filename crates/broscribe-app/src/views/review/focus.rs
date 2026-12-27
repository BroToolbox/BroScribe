//! The focused "Identify voices" mode of the review queue (redesign spec
//! §5.5): the waiting voices one at a time, then the possible duplicate
//! profiles, with the keyboard.
//!
//! The mode is a state of [`ReviewView`], not a second queue: it shows the
//! queue's current row (the first waiting voice in scope that was not
//! skipped) and every answer goes through the queue's own decisions, so the
//! fences, the speaker recheck, Undo and Redo work as in the list.
//!
//! One voice: "Who is Voice 2?" (or "Is this Ana Example?" when there is
//! a suggestion), its samples and two quotes, up to three people to choose
//! with `1`–`3` (the suggestion first, then the closest voices), the person
//! picker to search or add someone, and Can't tell (`D`), Not this person
//! (`R`, with a suggestion) and Skip (`S`). `Enter` confirms the suggestion
//! or the open "Link … in N meetings" preview; `Space` plays; `←` / `→`
//! step through samples; `Escape` leaves the search field, then the mode.
//! A voice heard in several meetings opens the queue's preview with one
//! checkbox per meeting before anything is written.
//!
//! After the voices (global mode only): "Is Ana the same person as Ana
//! S.?" for each possible duplicate, with the queue's merge (Review merge,
//! Merge profiles) or Different people, and Skip. The finish state lists
//! what was answered and offers the skipped voices again.

mod decisions;
mod render;
mod waveform;
pub(super) use decisions::{RestoreOccurrence, reject_occurrence};
pub(super) use waveform::Waveform;

use std::collections::{BTreeSet, HashMap, HashSet};

use broscribe_core::ops::PersonDuplicate;
use broscribe_core::render::PeopleLookup;
use gpui::Div;
use gpui::component::kbd::Kbd;

use super::*;

/// Most people offered as one-key choices.
pub const OPTION_KEYS: usize = 3;
const REFERENCE_PREFIX: &str = "identify-reference/";

/// How a voice left the queue while the mode was open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub key: RowKey,
    /// Keep the source title so the voice and untitled fallback follow the UI language.
    pub meeting_title: Option<String>,
    pub outcome: Outcome,
}

/// A decision can outlive both the displayed row and the current language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Named(PersonLabel),
    CantTell,
    NoLonger,
    Linked {
        person: PersonLabel,
        meetings: usize,
        skipped: usize,
    },
}

impl Outcome {
    pub(super) fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Named(person) => i18n::fmt_in(
                locale,
                Key::ReviewNamed,
                &[("person", person.text_in(locale))],
            ),
            Self::CantTell => i18n::t_in(locale, Key::ReviewCantOutcome).into(),
            Self::NoLonger => i18n::t_in(locale, Key::ReviewNoLonger).into(),
            Self::Linked {
                person,
                meetings,
                skipped,
            } => {
                let meetings = i18n::plural_in(locale, PluralKey::ReviewMeetings, *meetings as u64);
                let mut message = i18n::fmt_in(
                    locale,
                    Key::ReviewLinked,
                    &[("name", person.text_in(locale)), ("meetings", &meetings)],
                );
                if *skipped > 0 {
                    let skipped = i18n::plural_in(locale, PluralKey::ReviewVoices, *skipped as u64);
                    message.push(' ');
                    message.push_str(&i18n::fmt_in(
                        locale,
                        Key::ReviewSkippedNames,
                        &[("skipped", &skipped)],
                    ));
                }
                message
            }
        }
    }
}

/// What the mode shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The queue is still being read.
    Loading,
    /// The row at this index of the queue.
    Voice(usize),
    /// The possible duplicate at this index of the snapshot.
    Duplicate(usize),
    Finished,
}

#[derive(Debug)]
struct NamingDecision {
    key: RowKey,
    outcome: Outcome,
    meetings: Vec<MeetingId>,
    applied: bool,
}

/// The focused mode's own state; everything else is the queue's.
#[derive(Debug, Default)]
pub struct FocusMode {
    /// Only voices heard in this meeting.
    pub scope: Option<MeetingId>,
    /// Every voice in scope seen while the mode was open, first seen first.
    seen: Vec<RowKey>,
    titles: HashMap<RowKey, Option<String>>,
    skipped: HashSet<RowKey>,
    /// What the last decision asked for each voice ("Named Ana Example").
    intents: HashMap<RowKey, Outcome>,
    answers: Vec<Answer>,
    selection: Option<(RowKey, Arc<identity::Group>, HashSet<MeetingId>)>,
    /// One representative can be named in several partial batches. Track
    /// each write by its history generation so undo affects only that batch.
    names: HashMap<u64, NamingDecision>,
    /// Possible duplicates skipped (by their pair's IDs).
    skipped_pairs: HashSet<(String, String)>,
    /// The voice last shown in this mode, to reset the card scroll on change.
    shown_voice: Option<RowKey>,
}

/// The pair's key in [`FocusMode::skipped_pairs`].
fn pair_key(duplicate: &PersonDuplicate) -> (String, String) {
    (
        duplicate.pair.0.as_str().to_owned(),
        duplicate.pair.1.as_str().to_owned(),
    )
}

impl FocusMode {
    pub fn new(scope: Option<MeetingId>) -> Self {
        Self {
            scope,
            ..Self::default()
        }
    }

    /// Follows a read of the queue: `rows` are the voices in scope (key and
    /// meeting title), in queue order. A voice seen before that is gone was
    /// answered (with its intent, or by a recheck); one that is back (an
    /// undo) is no longer.
    pub fn observe(&mut self, rows: &[(RowKey, Option<String>)]) {
        let present: HashSet<&RowKey> = rows.iter().map(|(k, _)| k).collect();
        self.answers.retain(|answer| !present.contains(&answer.key));
        for (key, title) in rows {
            if !self.titles.contains_key(key) {
                self.seen.push(key.clone());
            }
            self.titles.insert(key.clone(), title.clone());
        }
        let mut answered: HashSet<&RowKey> = self.answers.iter().map(|a| &a.key).collect();
        let mut added = Vec::new();
        for key in &self.seen {
            if present.contains(key) || !answered.insert(key) {
                continue;
            }
            let outcome = self.intents.remove(key).unwrap_or(Outcome::NoLonger);
            added.push(Answer {
                key: key.clone(),
                meeting_title: self.titles.get(key).cloned().flatten(),
                outcome,
            });
            self.skipped.remove(key);
        }
        self.answers.extend(added);
    }

    /// The decision just asked for `key` ("Named Ana Example").
    pub fn intend(&mut self, key: &RowKey, outcome: Outcome) {
        self.intents.insert(key.clone(), outcome);
    }

    pub fn skip(&mut self, key: &RowKey) {
        self.skipped.insert(key.clone());
    }

    pub fn skip_pair(&mut self, duplicate: &PersonDuplicate) {
        self.skipped_pairs.insert(pair_key(duplicate));
    }

    /// Offers the skipped voices again.
    pub fn revisit_skipped(&mut self) {
        self.skipped.clear();
    }

    pub fn answers(&self) -> &[Answer] {
        &self.answers
    }

    fn named_meeting_count(&self) -> usize {
        self.names
            .values()
            .filter(|decision| decision.applied)
            .flat_map(|decision| &decision.meetings)
            .collect::<HashSet<_>>()
            .len()
    }

    pub(super) fn replay_name(&mut self, generation: u64, redo: bool) {
        let Some(decision) = self.names.get_mut(&generation) else {
            return;
        };
        decision.applied = redo;
        if redo {
            self.intents
                .insert(decision.key.clone(), decision.outcome.clone());
        } else {
            if self.intents.get(&decision.key) == Some(&decision.outcome) {
                self.intents.remove(&decision.key);
            }
            self.answers
                .retain(|answer| answer.key != decision.key || answer.outcome != decision.outcome);
        }
    }

    /// The position of the voice shown among the voices seen ("2 of 7"), with
    /// `waiting` voices in scope: the answered and skipped voices come before
    /// it. [`Self::observe`] leaves only voices in scope among the skipped.
    pub fn progress(&self, waiting: usize) -> (usize, usize) {
        let total = self.seen.len().max(self.answers.len() + waiting);
        let done = self.answers.len() + self.skipped.len();
        ((done + 1).min(total.max(1)), total)
    }

    /// What to show: the first voice in scope not skipped (`rows` are
    /// `(index in the queue, key)` in queue order, read only up to it), else
    /// the first duplicate not skipped (global mode only), else the finish.
    pub fn phase(
        &self,
        loaded: bool,
        mut rows: impl Iterator<Item = (usize, RowKey)>,
        duplicates: &[PersonDuplicate],
    ) -> Phase {
        if !loaded {
            return Phase::Loading;
        }
        if let Some((ix, _)) = rows.find(|(_, k)| !self.skipped.contains(k)) {
            return Phase::Voice(ix);
        }
        if self.scope.is_none()
            && let Some(ix) = duplicates
                .iter()
                .position(|d| !self.skipped_pairs.contains(&pair_key(d)))
        {
            return Phase::Duplicate(ix);
        }
        Phase::Finished
    }
}

/// What a one-key choice offers.
#[derive(Clone, Debug, PartialEq)]
pub struct FocusOption {
    pub person: PersonId,
    name: ChoiceLabel,
    pub why: String,
    pub score: Option<f32>,
    /// The suggestion (or automatic name): choosing it accepts it.
    pub suggested: bool,
}

pub(super) fn proposed_person(item: &ReviewItem) -> Option<&PersonId> {
    proposal(item)?;
    accept_target(item)
}

/// The one-key choices: the row's suggestion first, then the closest voices
/// (`closest`, best first), nobody twice, at most [`OPTION_KEYS`].
fn options(
    names: &ReviewNames,
    item: &ReviewItem,
    live_suggestion_lines: Option<usize>,
    closest: &[(PersonId, String, f32)],
    locale: Locale,
) -> Vec<FocusOption> {
    let mut out = Vec::new();
    if let (Some(person), Some((kind, name, score))) = (accept_target(item), proposal(item)) {
        let origin = live_suggestion_lines
            .map(|n| i18n::plural_in(locale, PluralKey::ReviewNamedLive, n as u64));
        let score = score.filter(|_| origin.is_none());
        out.push(FocusOption {
            person: person.clone(),
            name: ChoiceLabel::Person(names.label(person, name)),
            why: origin.unwrap_or_else(|| i18n::t_in(locale, kind).to_owned()),
            score,
            suggested: true,
        });
    }
    for (person, name, score) in closest {
        if out.len() == OPTION_KEYS {
            break;
        }
        if out.iter().any(|o| &o.person == person) {
            continue;
        }
        out.push(FocusOption {
            person: person.clone(),
            name: ChoiceLabel::Person(names.label(person, name)),
            why: i18n::t_in(locale, Key::ReviewClose).into(),
            score: Some(*score),
            suggested: false,
        });
    }
    out
}

/// "Who is Voice 2?", or "Is this Ana Example?" with a suggestion.
fn question(names: &ReviewNames, item: &ReviewItem, locale: Locale) -> String {
    match proposal(item) {
        Some(_) if names.suggests_self(item) => i18n::t_in(locale, Key::ReviewIsSelf).to_owned(),
        Some((_, name, _)) if accept_target(item).is_some() => {
            i18n::fmt_in(locale, Key::ReviewIsName, &[("name", name)])
        }
        _ => i18n::fmt_in(
            locale,
            Key::ReviewWho,
            &[("voice", &voice_name_in(item.speaker_id, locale))],
        ),
    }
}

/// What a key does in the focused mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusKey {
    Option(usize),
    Confirm,
    Search,
    CantTell,
    NotThisPerson,
    Skip,
    Play,
    Previous,
    Next,
    Leave,
}

/// The focused mode's key; `None` for other keys and for Command, Control,
/// Option and Fn chords (so Undo and Redo reach their actions).
pub fn focus_key(keystroke: &Keystroke) -> Option<FocusKey> {
    let m = &keystroke.modifiers;
    if m.control || m.alt || m.platform || m.function {
        return None;
    }
    Some(match keystroke.key.as_str() {
        "1" => FocusKey::Option(0),
        "2" => FocusKey::Option(1),
        "3" => FocusKey::Option(2),
        "enter" => FocusKey::Confirm,
        "n" | "/" => FocusKey::Search,
        "d" => FocusKey::CantTell,
        "r" => FocusKey::NotThisPerson,
        "s" => FocusKey::Skip,
        "space" => FocusKey::Play,
        "left" if !m.shift => FocusKey::Previous,
        "right" if !m.shift => FocusKey::Next,
        "escape" => FocusKey::Leave,
        _ => return None,
    })
}

pub(super) struct StagedName {
    key: RowKey,
    action: Action,
    name: ChoiceLabel,
    fence: Arc<SpeakerFence>,
    revision: String,
}

pub(super) struct IdentifyList {
    state: gpui::ListState,
    focus: FocusHandle,
    row_focus: FocusHandle,
    target: Option<usize>,
}

impl IdentifyList {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            state: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            focus: cx.focus_handle(),
            row_focus: cx.focus_handle(),
            target: None,
        }
    }

    fn reset(&mut self) {
        self.state.reset(0);
        self.target = None;
    }
}

impl ReviewView {
    /// Opens the focused mode on every waiting voice, or (`Some`) on the
    /// voices heard in one meeting.
    pub(crate) fn enter_focus(&mut self, scope: Option<MeetingId>, cx: &mut Context<Self>) {
        self.focus_generation += 1;
        // A dismissed or duplicate sample can be playing even when the
        // first waiting row has the same index as the previous selection.
        self.playback.stop(&self.state, cx);
        self.snapshot_generation += 1;
        self.end_naming(cx);
        self.staged_name = None;
        self.clear_identity_preview(cx);
        self.tab = ReviewTab::Identify;
        self.row_popup = None;
        self.message = None;
        self.focus = Some(FocusMode::new(scope));
        self.heard_list.reset();
        self.finish_list.reset();
        self.heard_list_key = None;
        self.identify_scroll.set_offset(gpui::Point::default());
        self.focus_sync(cx);
        cx.notify();
    }

    /// Leaves the focused mode for the list, on the voice it showed.
    pub(crate) fn leave_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_focus(cx);
        if matches!(
            self.state.read(cx).route(),
            crate::state::Route::Identify { .. }
        ) {
            self.state.update(cx, |state, cx| state.open_review(cx));
        }
        self.focus_handle.focus(window, cx);
    }

    pub(super) fn clear_focus(&mut self, cx: &mut Context<Self>) {
        if self.focus.take().is_some() {
            self.snapshot_generation += 1;
            self.waveform = Waveform::default();
            self.staged_name = None;
            self.end_naming(cx);
            self.clear_identity_preview(cx);
            self.playback.stop(&self.state, cx);
            self.reveal_selection = true;
            cx.notify();
        }
    }

    /// Whether the focused mode is open.
    #[cfg(test)]
    pub(crate) fn focused_mode(&self) -> Option<&FocusMode> {
        self.focus.as_ref()
    }

    /// Voices in scope with their original queue indices.
    fn scoped_rows(&self) -> impl Iterator<Item = (usize, &ReviewRow)> {
        let scope = self.focus.as_ref().and_then(|focus| focus.scope.as_ref());
        self.rows[..self.primary_len]
            .iter()
            .enumerate()
            .filter(move |(_, row)| {
                scope.is_none_or(|scope| {
                    row.entry.item.meeting_id == *scope
                        || self
                            .identity
                            .snapshot
                            .groups
                            .get(&row.key())
                            .is_some_and(|g| g.has_meeting(scope))
                })
            })
    }

    pub(crate) fn focus_phase(&self) -> Phase {
        let Some(focus) = &self.focus else {
            return Phase::Finished;
        };
        let rows = self.scoped_rows().map(|(ix, row)| (ix, row.key()));
        focus.phase(self.loaded, rows, &self.identity.snapshot.duplicates)
    }

    /// After a read of the queue: records answered voices and selects the
    /// voice the mode shows.
    pub(super) fn focus_sync(&mut self, cx: &mut Context<Self>) {
        if self.focus.is_none() || !self.loaded {
            return;
        }
        let rows: Vec<_> = self
            .scoped_rows()
            .map(|(_, row)| (row.key(), row.entry.item.meeting_title.clone()))
            .collect();
        if let Some(focus) = self.focus.as_mut() {
            focus.observe(&rows);
        }
        let current = self.focus_row().map(ReviewRow::key);
        let stale = (self.identity.identify.is_some()
            && !current
                .as_ref()
                .is_some_and(|key| self.identification_for(key).is_some()))
            || self
                .staged_name
                .as_ref()
                .is_some_and(|staged| Some(&staged.key) != current.as_ref())
            || self
                .focus
                .as_ref()
                .and_then(|focus| focus.selection.as_ref())
                .is_some_and(|(key, _, _)| Some(key) != current.as_ref());
        if stale {
            self.staged_name = None;
            self.clear_identity_preview(cx);
            self.clear_focus_selection();
            self.report_stale_selection(cx);
        }
        let voice_changed = self.focus.as_mut().is_some_and(|focus| {
            let changed = focus.shown_voice != current;
            focus.shown_voice = current.clone();
            changed
        });
        if voice_changed {
            self.identify_scroll.set_offset(gpui::Point::default());
        }
        if let Phase::Voice(ix) = self.focus_phase()
            && ix != self.selected
        {
            self.selected = ix;
            self.end_naming(cx);
            self.playback.stop(&self.state, cx);
        }
        self.load_focus_references(cx);
    }

    /// Records what a decision on `key` asked for, for the finish list.
    pub(super) fn focus_intend(&mut self, session: u64, key: &RowKey, outcome: Outcome) {
        if self.focus_generation == session
            && let Some(focus) = &mut self.focus
        {
            focus.intend(key, outcome);
        }
    }

    pub(super) fn focus_row(&self) -> Option<&ReviewRow> {
        match self.focus_phase() {
            Phase::Voice(ix) => self.rows.get(ix),
            _ => None,
        }
    }

    /// The one-key choices of the current voice.
    fn focus_options(&self, row: &ReviewRow, cx: &App) -> Vec<FocusOption> {
        let naming = self.naming.as_ref().filter(|n| n.key == row.key());
        let closest: Vec<_> = naming
            .map(|n| {
                n.picker
                    .read(cx)
                    .closest_people(OPTION_KEYS)
                    .into_iter()
                    .map(|(p, score)| (p.id.clone(), p.name.clone(), score))
                    .collect()
            })
            .unwrap_or_default();
        let mut options = options(
            &self.names,
            &row.entry.item,
            row.entry.live_suggestion_lines,
            &closest,
            i18n::locale(cx),
        );
        // A batch preview outlives the picker. Keep just the displayed
        // candidates and their hints so the preview can resolve a new locale.
        if options.len() > 1 {
            let peers = Arc::new(
                options
                    .iter()
                    .map(|option| {
                        let id = &option.person;
                        let label =
                            self.names
                                .candidate(id, option.name.text_in(i18n::locale(cx)), naming);
                        (id.clone(), label)
                    })
                    .collect(),
            );
            for option in &mut options {
                option.name = ChoiceLabel::Profile {
                    id: option.person.clone(),
                    peers: Arc::clone(&peers),
                };
            }
        }
        options
    }

    fn focus_excluded_meetings(&self, row: &ReviewRow) -> Vec<MeetingId> {
        let mut meetings = BTreeSet::from([row.entry.item.meeting_id.clone()]);
        if let Some(group) = self.displayed_group(&row.key()) {
            meetings.extend(group.members.iter().map(|(o, _)| o.meeting_id.clone()));
        }
        meetings.into_iter().collect()
    }

    pub(super) fn load_focus_references(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let key = row.key();
        let excluded = self.focus_excluded_meetings(row);
        let people = self
            .focus_options(row, cx)
            .into_iter()
            .map(|option| option.person)
            .collect::<Vec<_>>();
        let (voices_loading, keep_cached, stop_excluded) = {
            let Some(naming) = self.naming.as_mut().filter(|naming| naming.key == key) else {
                return;
            };
            let mut excluded_dropped = false;
            naming.reference_voices.retain(|_, clip| {
                let is_excluded = matches!(
                    &clip.source,
                    crate::views::people::ClipSource::Meeting { meeting_id, .. }
                        if excluded.contains(meeting_id)
                );
                if is_excluded {
                    excluded_dropped = true;
                }
                !is_excluded
            });
            if naming.reference_request.3 != excluded {
                naming.reference_load = None;
            }
            let stop_excluded = excluded_dropped
                && self
                    .playback
                    .active()
                    .and_then(|key| key.strip_prefix(REFERENCE_PREFIX))
                    .is_some_and(|active| {
                        !naming
                            .reference_voices
                            .keys()
                            .any(|person| person.as_str() == active)
                    });
            (
                naming.picker.read(cx).voices_loading(),
                !naming.reference_voices.is_empty() || !naming.reference_labels.is_empty(),
                stop_excluded,
            )
        };
        if stop_excluded {
            self.stop_focus_reference(cx);
        }
        if voices_loading && keep_cached {
            return;
        }
        let Some(naming) = self.naming.as_mut().filter(|naming| naming.key == key) else {
            return;
        };
        let state = self.state.read(cx);
        let people_revision = state.people_revision();
        let request = (people_revision, state.meetings_revision(), people, excluded);
        if naming.reference_request == request {
            return;
        }
        naming
            .reference_voices
            .retain(|person, _| request.2.contains(person));
        naming
            .reference_labels
            .retain(|person, _| request.2.contains(person));
        let stop = self
            .playback
            .active()
            .and_then(|key| key.strip_prefix(REFERENCE_PREFIX))
            .is_some_and(|active| {
                !naming
                    .reference_voices
                    .keys()
                    .any(|person| person.as_str() == active)
            });
        let people = request.2.clone();
        let excluded = request.3.clone();
        naming.reference_request = request;
        if people.is_empty() {
            naming.reference_load = None;
            if stop {
                self.stop_focus_reference(cx);
            }
            return;
        }
        let lib = state.library().clone();
        let cache_dir = state.paths().cache_dir.clone();
        let task = cx.background_executor().spawn(async move {
            let profiles = PeopleLookup::new(
                people
                    .iter()
                    .filter_map(|person| lib.load_person(person).ok()),
            );
            let labels = ops::conflict_names(&people, &profiles);
            let voices: HashMap<_, _> = people
                .into_iter()
                .filter_map(|person| {
                    let clip = ops::reference_clip(&lib, &cache_dir, &person, &excluded)?;
                    Some((person, clip))
                })
                .collect();
            (labels, voices)
        });
        naming.reference_load = Some(cx.spawn(async move |this, cx| {
            let (labels, voices) = task.await;
            let _ = this.update(cx, |view, cx| {
                if let Some(naming) = &mut view.naming {
                    // A refresh can leave the playing clip unchanged.
                    let stop = view
                        .playback
                        .active()
                        .and_then(|key| key.strip_prefix(REFERENCE_PREFIX))
                        .and_then(|person| PersonId::parse(person).ok())
                        .is_some_and(|person| {
                            naming.reference_voices.get(&person) != voices.get(&person)
                        });
                    naming.reference_labels = labels;
                    naming.reference_voices = voices;
                    naming.reference_load = None;
                    if stop {
                        view.stop_focus_reference(cx);
                    }
                    cx.notify();
                }
            });
        }));
        if stop {
            self.stop_focus_reference(cx);
        }
    }

    pub(super) fn stop_focus_reference(&mut self, cx: &mut Context<Self>) {
        if self
            .playback
            .active()
            .is_some_and(|key| key.starts_with(REFERENCE_PREFIX))
        {
            self.playback.stop(&self.state, cx);
        }
    }

    pub(super) fn focus_includes(&self, key: &RowKey, meeting: &MeetingId) -> bool {
        self.focus
            .as_ref()
            .and_then(|focus| focus.selection.as_ref())
            .filter(|(selected, _, _)| selected == key)
            .is_none_or(|(_, _, excluded)| !excluded.contains(meeting))
    }

    pub(super) fn displayed_group(&self, key: &RowKey) -> Option<&Arc<identity::Group>> {
        self.identification_for(key)
            .map(|preview| &preview.group)
            .or_else(|| {
                self.focus
                    .as_ref()?
                    .selection
                    .as_ref()
                    .filter(|(selected, _, _)| selected == key)
                    .map(|(_, group, _)| group)
            })
            .or_else(|| self.identity.snapshot.groups.get(key))
    }

    pub(super) fn focus_include(
        &mut self,
        key: RowKey,
        meeting: MeetingId,
        include: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self.displayed_group(&key).cloned() else {
            return;
        };
        let Some(focus) = &mut self.focus else {
            return;
        };
        if focus
            .selection
            .as_ref()
            .is_none_or(|(selected, _, _)| selected != &key)
        {
            focus.selection = Some((key.clone(), group, HashSet::new()));
        }
        if let Some((_, _, excluded)) = &mut focus.selection {
            if include {
                excluded.remove(&meeting);
            } else {
                excluded.insert(meeting.clone());
            }
        }
        self.set_preview_meeting(&key, &meeting, include);
        self.snapshot_generation += 1;
        cx.notify();
    }

    pub(super) fn clear_focus_selection(&mut self) {
        if let Some(focus) = &mut self.focus
            && focus.selection.take().is_some()
        {
            self.snapshot_generation += 1;
        }
    }

    pub(super) fn focus_named(
        &mut self,
        session: u64,
        generation: u64,
        key: &RowKey,
        outcome: Outcome,
        meetings: Vec<MeetingId>,
    ) {
        if self.focus_generation == session
            && let Some(focus) = &mut self.focus
        {
            focus.intend(key, outcome.clone());
            // A new decision clears Redo, so inactive names cannot return.
            focus.names.retain(|_, decision| decision.applied);
            focus.names.insert(
                generation,
                NamingDecision {
                    key: key.clone(),
                    outcome,
                    meetings,
                    applied: true,
                },
            );
        }
    }

    pub(super) fn stage_focus_name(
        &mut self,
        key: RowKey,
        action: Action,
        name: ChoiceLabel,
        revision: String,
        cx: &mut Context<Self>,
    ) {
        self.staged_name = None;
        let Some(row) = self.focus_row().filter(|row| {
            row.key() == key && row.speaker_revision().as_deref() == Some(revision.as_str())
        }) else {
            self.report_stale_name(cx);
            return;
        };
        if self.displayed_group(&key).is_some() {
            self.run(key, action, cx);
            return;
        }
        let Some(fence) = row.fence.clone() else {
            return;
        };
        self.snapshot_generation += 1;
        self.staged_name = Some(StagedName {
            key,
            action,
            name,
            fence,
            revision,
        });
        cx.notify();
    }

    fn report_stale_name(&mut self, cx: &mut Context<Self>) {
        self.message_kind = StatusKind::Attention;
        self.message = Some(Key::ReviewStaleName.into());
        cx.notify();
    }

    fn take_staged_name(&mut self) -> Option<StagedName> {
        let staged = self.staged_name.take()?;
        self.snapshot_generation += 1;
        Some(staged)
    }

    fn confirm_focus_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
        } else if self.identity.identify.is_some() {
            self.save_identification(cx);
        } else if let Some(staged) = self.take_staged_name() {
            if let Some(row) = self.focus_row().filter(|row| {
                row.key() == staged.key
                    && self.displayed_group(&row.key()).is_none()
                    && row.fence.as_ref() == Some(&staged.fence)
                    && row.speaker_revision().as_deref() == Some(staged.revision.as_str())
            }) {
                self.run_with(
                    staged.key,
                    row.entry.item.meeting_title.clone(),
                    Some(staged.fence),
                    staged.action,
                    Some(staged.revision),
                    cx,
                );
            } else {
                self.report_stale_name(cx);
            }
        } else if let Some(row) = self.focus_row()
            && accept_target(&row.entry.item).is_some()
        {
            if self.displayed_group(&row.key()).is_some()
                && let Some(suggested) = self
                    .focus_options(row, cx)
                    .into_iter()
                    .find(|o| o.suggested)
            {
                self.focus_choose(suggested, cx);
            } else {
                self.accept_selected(window, cx);
            }
        } else {
            self.focus_search(window, cx);
        }
    }

    fn focus_choose(&mut self, option: FocusOption, cx: &mut Context<Self>) {
        let Some(row) = self.focus_row() else {
            return;
        };
        let key = row.key();
        let (Some(fence), Some(revision)) = (row.fence.clone(), row.speaker_revision()) else {
            return;
        };
        let action = if option.suggested && self.displayed_group(&key).is_none() {
            Action::Accept(option.person)
        } else {
            Action::Name {
                choice: PersonChoice::Existing(option.person),
                label: Some(option.name.clone()),
                fence,
                revision: Some(revision.clone()),
            }
        };
        self.end_naming(cx);
        self.stage_focus_name(key, action, option.name, revision, cx);
    }

    fn focus_skip(&mut self, cx: &mut Context<Self>) {
        self.playback.stop(&self.state, cx);
        self.snapshot_generation += 1;
        self.staged_name = None;
        self.clear_focus_selection();
        self.clear_identity_preview(cx);
        self.identify_scroll.set_offset(gpui::Point::default());
        match self.focus_phase() {
            Phase::Voice(ix) => {
                if let (Some(key), Some(focus)) =
                    (self.rows.get(ix).map(ReviewRow::key), self.focus.as_mut())
                {
                    focus.skip(&key);
                }
                self.focus_sync(cx);
            }
            Phase::Duplicate(ix) => {
                if let (Some(duplicate), Some(focus)) = (
                    self.identity.snapshot.duplicates.get(ix),
                    self.focus.as_mut(),
                ) {
                    focus.skip_pair(duplicate);
                }
                self.identity.merge = None;
            }
            Phase::Loading | Phase::Finished => {}
        }
        cx.notify();
    }

    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = self.naming.as_ref().map(|n| n.picker.clone()) {
            picker.update(cx, |picker, cx| picker.focus_search(window, cx));
        }
    }

    /// Opens the picker on the current voice once it is shown without one.
    fn ensure_focus_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.focus_row() else {
            return;
        };
        let current = self
            .naming
            .as_ref()
            .is_some_and(|n| n.key == row.key() && row.fence.as_deref() == Some(n.fence.as_ref()));
        if current
            || row.fence.is_none()
            || self.saving.is_some()
            || self.identity.saving
            || self.identity.identify.is_some()
        {
            return;
        }
        self.end_naming(cx);
        self.open_picker(false, window, cx);
    }

    pub(super) fn handle_focus_key(
        &mut self,
        snapshot: (u64, u64),
        options: &[FocusOption],
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let in_search = self
            .naming
            .as_ref()
            .is_some_and(|n| n.picker.read(cx).search_focused(window, cx));
        let Some(key) = focus_key(&ev.keystroke) else {
            return;
        };
        if key == FocusKey::Leave {
            cx.stop_propagation();
            if self.identity.identify.is_some() {
                if self.saving.is_none() && !self.identity.saving {
                    self.cancel_identification(window, cx);
                }
            } else if self.take_staged_name().is_some() {
                self.focus_handle.focus(window, cx);
                cx.notify();
            } else if in_search {
                self.focus_handle.focus(window, cx);
            } else {
                self.leave_focus(window, cx);
            }
            return;
        }
        if in_search {
            return;
        }
        // Buttons take Enter and Space themselves.
        if matches!(key, FocusKey::Confirm | FocusKey::Play)
            && !self.focus_handle.is_focused(window)
        {
            return;
        }
        cx.stop_propagation();
        if matches!(
            key,
            FocusKey::Confirm | FocusKey::Option(_) | FocusKey::CantTell | FocusKey::NotThisPerson
        ) && !self.require_displayed_snapshot(snapshot, cx)
        {
            return;
        }
        let writing = self.saving.is_some() || self.identity.saving;
        match (self.focus_phase(), key) {
            (Phase::Voice(_), FocusKey::Play) => self.play_selected(cx),
            (Phase::Voice(_), FocusKey::Previous | FocusKey::Next) => {
                self.step_selected(key == FocusKey::Next, cx)
            }
            (Phase::Voice(_), FocusKey::Search) => self.focus_search(window, cx),
            (_, FocusKey::Skip) if !writing => self.focus_skip(cx),
            (Phase::Voice(_) | Phase::Duplicate(_), _) if writing => self.wait_for_write(cx),
            (Phase::Voice(_), FocusKey::Option(ix)) => {
                if let Some(option) = options.get(ix) {
                    self.focus_choose(option.clone(), cx);
                }
            }
            (Phase::Voice(_), FocusKey::Confirm) => self.confirm_focus_name(window, cx),
            (Phase::Voice(_), FocusKey::CantTell) => self.focus_group_decision(false, cx),
            (Phase::Voice(_), FocusKey::NotThisPerson) => self.focus_group_decision(true, cx),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u32) -> RowKey {
        thread_local! {
            static MEETING: MeetingId = MeetingId::random();
        }
        (MEETING.with(Clone::clone), SpeakerId::new(n).unwrap())
    }

    fn rows(ns: &[u32]) -> Vec<(RowKey, Option<String>)> {
        ns.iter().map(|&n| (key(n), None)).collect()
    }

    fn indexed(ns: &[u32]) -> impl Iterator<Item = (usize, RowKey)> {
        ns.iter().enumerate().map(|(i, &n)| (i, key(n)))
    }

    #[test]
    fn answered_voices_are_recorded_with_their_intent_and_undo_brings_them_back() {
        let mut focus = FocusMode::new(None);
        focus.observe(&rows(&[1, 2, 3]));
        assert_eq!(focus.progress(3), (1, 3));
        focus.intend(
            &key(1),
            Outcome::Named(PersonLabel::Name("Ana Example".into())),
        );
        focus.observe(&rows(&[2, 3]));
        assert_eq!(focus.answers().len(), 1);
        assert_eq!(
            focus.answers()[0].outcome.text_in(Locale::PtBr),
            "Identificada como Ana Example"
        );
        assert_eq!(focus.progress(2), (2, 3));
        // A recheck named speaker 3 on its own.
        focus.observe(&rows(&[2]));
        assert_eq!(
            focus.answers()[1].outcome.text_in(Locale::FrFr),
            "Retirée de la révision"
        );
        // Undo: speaker 1 waits again.
        focus.observe(&rows(&[1, 2]));
        assert_eq!(focus.answers().len(), 1);
        assert_eq!(focus.progress(2), (2, 3));
    }

    #[test]
    fn identify_batch_answer_keeps_the_person_and_localizes_both_counts() {
        let outcome = Outcome::Linked {
            person: PersonLabel::Name("Ana Example".into()),
            meetings: 2,
            skipped: 1,
        };
        assert_eq!(
            outcome.text_in(Locale::PtBr),
            "Vínculo com Ana Example em 2 reuniões. Verificando outros falantes. Ignoradas por conflito de nomes · 1 voz."
        );
        assert_eq!(
            outcome.text_in(Locale::FrFr),
            "Association avec Ana Example dans 2 réunions. Vérification des autres intervenants. Voix ignorées pour conflit de noms · 1 voix."
        );
    }

    #[test]
    fn skipping_moves_to_the_next_voice_then_the_finish_and_can_be_revisited() {
        let mut focus = FocusMode::new(None);
        focus.observe(&rows(&[1, 2]));
        let first_only = indexed(&[1, 2]).inspect(|(ix, _)| assert_eq!(*ix, 0));
        assert_eq!(focus.phase(true, first_only, &[]), Phase::Voice(0));
        focus.skip(&key(1));
        assert_eq!(focus.phase(true, indexed(&[1, 2]), &[]), Phase::Voice(1));
        assert_eq!(focus.progress(2), (2, 2));
        focus.skip(&key(2));
        assert_eq!(focus.phase(true, indexed(&[1, 2]), &[]), Phase::Finished);
        focus.revisit_skipped();
        assert_eq!(focus.phase(true, indexed(&[1, 2]), &[]), Phase::Voice(0));
        assert_eq!(focus.phase(false, indexed(&[1, 2]), &[]), Phase::Loading);
    }

    fn item(assignment: Assignment, suggested: Option<(&PersonId, &str)>) -> ReviewItem {
        ReviewItem {
            meeting_id: MeetingId::random(),
            meeting_title: Some("Weekly sync".into()),
            started_at: chrono::DateTime::parse_from_rfc3339("2026-03-02T10:00:00+00:00").unwrap(),
            speaker_id: SpeakerId::new(2).unwrap(),
            talk_s: 30.0,
            assignment,
            person_id: None,
            person_name: None,
            score: None,
            suggested_person_id: suggested.map(|(id, _)| id.clone()),
            suggested_name: suggested.map(|(_, name)| name.to_owned()),
            suggested_score: suggested.map(|_| 0.81),
        }
    }

    #[test]
    fn the_suggestion_leads_the_options_and_nobody_appears_twice() {
        let ana = PersonId::random();
        let suggested = item(Assignment::Suggested, Some((&ana, "Ana Example")));
        assert_eq!(
            question(&ReviewNames::default(), &suggested, Locale::EnUs),
            "Is this Ana Example?"
        );
        let closest = vec![
            (ana.clone(), "Ana Example".to_owned(), 0.81),
            (PersonId::random(), "Ben Sample".to_owned(), 0.6),
            (PersonId::random(), "Cleo Test".to_owned(), 0.5),
            (PersonId::random(), "Dan Mock".to_owned(), 0.4),
        ];
        let options = options(
            &ReviewNames::default(),
            &suggested,
            None,
            &closest,
            Locale::EnUs,
        );
        let names: Vec<_> = options
            .iter()
            .map(|o| o.name.text_in(Locale::EnUs))
            .collect();
        assert_eq!(names, ["Ana Example", "Ben Sample", "Cleo Test"]);
        assert!(options[0].suggested && !options[1].suggested);
        assert_eq!(options[0].why, "Suggested");

        let unnamed = item(Assignment::None, None);
        assert_eq!(
            question(&ReviewNames::default(), &unnamed, Locale::EnUs),
            "Who is Voice 2?"
        );
        assert!(
            super::options(&ReviewNames::default(), &unnamed, None, &[], Locale::EnUs).is_empty()
        );
    }

    #[test]
    fn a_recording_line_suggestion_displays_its_origin_without_a_voice_score() {
        let ana = PersonId::random();
        let mut suggested = item(Assignment::Suggested, Some((&ana, "Ana Example")));
        suggested.suggested_score = Some(0.0);
        let options = options(
            &ReviewNames::default(),
            &suggested,
            Some(1),
            &[(ana, "Ana Example".into(), 0.91)],
            Locale::EnUs,
        );
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].why, "Named while recording on 1 line");
        assert_eq!(options[0].score, None);
        assert!(options[0].suggested);
    }

    #[test]
    fn keys_map_to_focus_actions_and_chords_pass_through() {
        let k = |s: &'static str| focus_key(&Keystroke::parse(s).unwrap());
        assert_eq!(k("1"), Some(FocusKey::Option(0)));
        assert_eq!(k("2"), Some(FocusKey::Option(1)));
        assert_eq!(k("3"), Some(FocusKey::Option(2)));
        assert_eq!(k("4"), None);
        assert_eq!(k("enter"), Some(FocusKey::Confirm));
        assert_eq!(k("d"), Some(FocusKey::CantTell));
        assert_eq!(k("r"), Some(FocusKey::NotThisPerson));
        assert_eq!(k("s"), Some(FocusKey::Skip));
        assert_eq!(k("escape"), Some(FocusKey::Leave));
        assert_eq!(k("cmd-z"), None);
        assert_eq!(k("ctrl-z"), None);
    }

    mod flow {
        use super::super::super::tests::{dismissed_at, named, open_review, with_audio};
        use super::*;
        use crate::views::person_picker::fixtures::{self, sid};
        use gpui::{TestAppContext, VisualTestContext};

        fn phase(window: &gpui::WindowHandle<ReviewView>, cx: &mut TestAppContext) -> Phase {
            window.update(cx, |view, _, _| view.focus_phase()).unwrap()
        }

        fn current(window: &gpui::WindowHandle<ReviewView>, cx: &mut TestAppContext) -> SpeakerId {
            window
                .update(cx, |view, _, _| match view.focus_phase() {
                    Phase::Voice(ix) => view.rows()[ix].entry.item.speaker_id,
                    other => panic!("no voice shown: {other:?}"),
                })
                .unwrap()
        }

        fn press(window: &gpui::WindowHandle<ReviewView>, cx: &mut TestAppContext, keys: &str) {
            window
                .update(cx, |view, window, cx| {
                    view.focus_handle.focus(window, cx);
                    view.ensure_focus_picker(window, cx);
                })
                .unwrap();
            cx.run_until_parked();
            let visual = &mut VisualTestContext::from_window((*window).into(), cx);
            visual.simulate_keystrokes(keys);
            visual.run_until_parked();
        }

        #[gpui::test]
        fn opening_identify_directly_offers_retry_after_the_first_read_fails(
            cx: &mut TestAppContext,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let (app, lib, _) = fixtures::state(cx, dir.path());
            let index = broscribe_core::index::Index::path(lib.root());
            let original = dir.path().join("saved-index");
            std::fs::rename(&index, &original).unwrap();
            std::fs::write(&index, "Not a database").unwrap();
            app.update(cx, |state, cx| state.open_identify(None, cx));
            let window = cx.add_window(|window, cx| ReviewView::new(app, window, cx));
            cx.run_until_parked();
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("identify-loading").is_empty());
                assert!(
                    tree.nodes[tree.find("identify-load-error")]
                        .name
                        .contains("Couldn't read the review queue.")
                );
                assert_eq!(
                    tree.nodes[tree.find("identify-load-error-retry")].role,
                    "Button"
                );
            });

            std::fs::rename(original, index).unwrap();
            crate::ui::kit::dialog_gate::click(
                &mut visual,
                "identify-load-error-retry",
                Role::Button,
            );
            assert!(matches!(phase(&window, cx), Phase::Voice(_)));
        }

        #[gpui::test]
        fn one_voice_at_a_time_with_the_keyboard(cx: &mut TestAppContext) {
            let (window, app, lib, s, _dir) = open_review(cx);
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            assert!(
                window
                    .update(cx, |view, _, _| view.focused_mode().is_some())
                    .unwrap()
            );
            assert_eq!(current(&window, cx), sid(1));

            // D: can't tell. (A meeting with a queued confirmation job
            // refuses it, so this comes before the confirmation below.)
            press(&window, cx, "d");
            assert!(dismissed_at(&lib, &s, 1));
            assert_eq!(current(&window, cx), sid(2));

            // Enter confirms speaker 2's suggestion.
            let suggested = window
                .update(cx, |view, _, _| {
                    let row = &view.rows()[view.selected];
                    accept_target(&row.entry.item).cloned()
                })
                .unwrap();
            assert!(suggested.is_some());
            press(&window, cx, "enter");
            assert_eq!(named(&lib, &s, 2), (Assignment::Confirmed, suggested));
            assert_eq!(current(&window, cx), sid(3));

            // Skip leaves speaker 3 waiting.
            press(&window, cx, "s");
            assert_eq!(named(&lib, &s, 3).0, Assignment::None);
            let answers = window
                .update(cx, |view, _, _| {
                    view.focused_mode()
                        .unwrap()
                        .answers()
                        .iter()
                        .map(|a| a.outcome.text_in(Locale::EnUs))
                        .collect::<Vec<_>>()
                })
                .unwrap();
            assert_eq!(answers.len(), 2, "{answers:?}");
            assert_eq!(answers[0], "Can’t tell");
            assert!(answers[1].starts_with("Named "), "{answers:?}");

            // Possible duplicates come next in the global mode; skip them.
            while let Phase::Duplicate(_) = phase(&window, cx) {
                press(&window, cx, "s");
            }
            assert_eq!(phase(&window, cx), Phase::Finished);

            press(&window, cx, "escape");
            assert!(
                window
                    .update(cx, |view, _, _| view.focused_mode().is_none())
                    .unwrap()
            );
        }

        #[gpui::test]
        fn identify_translates_only_the_unnamed_self_across_locale_changes(
            cx: &mut TestAppContext,
        ) {
            use super::super::super::tests::open_review_with;

            let (window, _app, _lib, s, _dir) = open_review_with(cx, |lib, s| {
                ops::with_index(lib, |tx, index| {
                    let mut meeting = tx.library().load_meeting(&s.meeting)?;
                    meeting.speakers[1].suggestion.as_mut().unwrap().person_id = s.me.clone();
                    tx.save_meeting(&meeting)?;
                    index.upsert_meeting(tx, &meeting)
                })
                .unwrap();
            });
            window
                .update(cx, |view, _, cx| {
                    let row = view
                        .rows()
                        .iter()
                        .find(|row| row.entry.item.speaker_id == sid(2))
                        .unwrap();
                    let option = &view.focus_options(row, cx)[0];
                    assert_eq!(option.person, s.me);
                    let pair = ops::PersonPair(s.me.clone(), s.ana.clone());
                    let names = ["Me".to_owned(), "Me".to_owned()];
                    for (locale, expected) in [
                        (Locale::FrFr, "Moi"),
                        (Locale::PtBr, "Eu"),
                        (Locale::EnUs, "Me"),
                    ] {
                        i18n::apply_locale(locale, cx);
                        let locale = i18n::locale(cx);
                        assert_eq!(option.name.text_in(locale), expected);
                        assert_eq!(
                            question(&view.names, &row.entry.item, locale),
                            i18n::t_in(locale, Key::ReviewIsSelf)
                        );
                        assert_eq!(
                            view.names.action_name(&row.entry.item, locale).unwrap(),
                            option
                                .name
                                .action_text_in(locale, &view.names, Some(&option.person))
                        );
                        assert_eq!(view.names.pair(&pair, &names, locale), [expected, "Me"]);
                    }
                })
                .unwrap();
        }

        #[gpui::test]
        fn a_number_key_names_the_voice_with_a_closest_person(cx: &mut TestAppContext) {
            let (window, app, lib, s, _dir) = open_review(cx);
            lib.write(|tx| {
                let mut m = tx.library().load_meeting(&s.meeting)?;
                fixtures::set_voice(&mut m, 1, &fixtures::voice(1.0));
                tx.save_meeting(&m)
            })
            .unwrap();
            fixtures::enroll(&lib, &s.jose, &fixtures::voice(1.0));
            fixtures::enroll(&lib, &s.ana, &fixtures::voice(0.6));
            app.update(cx, |st, cx| {
                st.library_changed(
                    &crate::watch::Changes {
                        index: true,
                        people: true,
                        ..Default::default()
                    },
                    cx,
                )
            });
            cx.run_until_parked();
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            assert_eq!(current(&window, cx), sid(1));
            press(&window, cx, "");
            let first = window
                .update(cx, |view, window, cx| {
                    let row = &view.rows()[view.selected];
                    let options = view.focus_options(row, cx);
                    let picker = view.picker().unwrap();
                    let browse = picker.read(cx);
                    assert_eq!(browse.closest_voices().count(), 0);
                    assert!(
                        browse
                            .candidates()
                            .all(|p| options.iter().all(|o| o.person != p.id))
                    );
                    assert!(browse.candidates().any(|p| p.id == s.me));
                    picker.update(cx, |picker, cx| {
                        picker.set_query("jose", window, cx);
                        assert_eq!(picker.candidates().next().unwrap().id, s.jose);
                        picker.set_query("", window, cx);
                    });
                    options.first().map(|o| o.person.clone())
                })
                .unwrap()
                .expect("the closest voices are offered");
            assert_eq!(first, s.jose);
            press(&window, cx, "1");
            assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
            press(&window, cx, "r");
            press(&window, cx, "enter");
            assert_eq!(named(&lib, &s, 1), (Assignment::Confirmed, Some(first)));
            for redo in [false, true] {
                window
                    .update(cx, |view, _, cx| view.replay_identity(redo, cx))
                    .unwrap();
                cx.run_until_parked();
                window
                    .update(cx, |view, _, _| {
                        let focus = view.focused_mode().unwrap();
                        assert_eq!(focus.named_meeting_count(), usize::from(redo));
                        assert_eq!(
                            focus.answers().iter().any(|answer| {
                                answer.key == (s.meeting.clone(), sid(1))
                                    && matches!(answer.outcome, Outcome::Named(_))
                            }),
                            redo
                        );
                    })
                    .unwrap();
            }
        }

        #[gpui::test]
        fn identify_plays_a_choices_known_voice_without_choosing_it(cx: &mut TestAppContext) {
            use crate::ui::{a11y_tree::draw_and_read, kit::dialog_gate::click};
            use broscribe_platform::{PlayerState, fakes::FakeAudioPlayer};

            let dir = tempfile::tempdir().unwrap();
            let (app, lib, s) = fixtures::state(cx, dir.path());
            with_audio(&lib, &s);
            lib.write(|tx| {
                let mut meeting = tx.library().load_meeting(&s.meeting)?;
                fixtures::set_voice(&mut meeting, 1, &fixtures::voice(1.0));
                tx.save_meeting(&meeting)
            })
            .unwrap();
            fixtures::enroll_replayable(&lib, &s.jose, &fixtures::voice(1.0));
            fixtures::enroll(&lib, &s.ana, &fixtures::voice(0.6));
            app.update(cx, |state, cx| {
                state.set_player(Box::new(FakeAudioPlayer::new(60.0)));
                state.open_identify(None, cx);
            });
            let (view, visual) = kit::root_window(cx, 1040., 900., |window, cx| {
                cx.new(|cx| ReviewView::new(app.clone(), window, cx))
            });
            let press = |visual: &mut VisualTestContext, key| {
                visual.update(|window, cx| {
                    view.update(cx, |view, cx| view.focus_handle.focus(window, cx));
                });
                visual.simulate_keystrokes(key);
            };
            press(visual, "space");
            let player = |cx: &mut VisualTestContext| {
                app.update(cx, |state, _| state.player_mut().unwrap().poll())
            };
            assert_eq!(player(visual), PlayerState::Playing { position_s: 20.0 });

            let play = format!("identify-reference/{}", s.jose);
            let silent = format!("identify-reference/{}", s.ana);
            let tree = visual.update(draw_and_read);
            assert_eq!(
                tree.read(tree.find(&play)),
                (
                    "Button",
                    "Play José Pereira's voice, a saved sample of their known voice"
                )
            );
            assert!(
                tree.nodes[tree.find("identify-option-1")]
                    .name
                    .starts_with("Ana Silva")
            );
            assert!(tree.all(&silent).is_empty());

            assert!(kit::tab_to(visual, "Play José Pereira's voice"));
            click(visual, &play, Role::Button);
            assert_eq!(player(visual), PlayerState::Playing { position_s: 1.0 });
            let tree = visual.update(draw_and_read);
            assert_eq!(
                tree.read(tree.find(&play)),
                ("Button", "Stop José Pereira's voice")
            );
            view.read_with(visual, |view, _| assert!(view.staged_name.is_none()));

            click(visual, &play, Role::Button);
            app.update(visual, |state, _| {
                assert!(!state.player_mut().unwrap().is_playing())
            });
            let sha = lib.load_voiceprints(&s.jose).unwrap().embeddings[0]
                .source
                .sha256
                .clone()
                .unwrap();
            std::fs::remove_file(
                lib.person_dir(&s.jose)
                    .join(ops::ENROLLMENT_DIR)
                    .join(format!("{sha}.wav")),
            )
            .unwrap();
            click(visual, &play, Role::Button);
            let tree = visual.update(draw_and_read);
            assert_eq!(
                tree.read(tree.find(&format!("{play}/status"))),
                ("Alert", "The voice reading was deleted.")
            );
            click(visual, "identify-option-0", Role::Button);
            assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
            press(visual, "enter");
            assert_eq!(named(&lib, &s, 1), (Assignment::Confirmed, Some(s.jose)));
        }

        #[gpui::test]
        fn identify_refreshes_a_known_voice_when_its_recording_is_removed(cx: &mut TestAppContext) {
            use crate::ui::kit::dialog_gate::click;
            use broscribe_core::schema::{Meeting, Source};
            use broscribe_platform::{PlayerState, fakes::FakeAudioPlayer};

            let dir = tempfile::tempdir().unwrap();
            let (app, lib, s) = fixtures::state(cx, dir.path());
            let mut reviewed = lib.load_meeting(&s.meeting).unwrap();
            let mut speaker = reviewed.speakers[0].clone();
            speaker.assignment = Assignment::Confirmed;
            speaker.person_id = Some(s.jose.clone());
            fixtures::set_voice(&mut reviewed, 1, &fixtures::voice(1.0));
            lib.write(|tx| tx.save_meeting(&reviewed)).unwrap();
            fixtures::enroll(&lib, &s.jose, &fixtures::voice(1.0));
            let source = |days, start| {
                let mut meeting = Meeting::new(
                    MeetingId::random(),
                    Source::Import,
                    reviewed.started_at + chrono::TimeDelta::days(days),
                );
                meeting.duration_s = 60.0;
                meeting.speakers = vec![speaker.clone()];
                let mut line = reviewed.segments[0].clone();
                line.start = start;
                line.end = start + 3.0;
                meeting.segments = vec![line];
                lib.write(|tx| {
                    tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)
                })
                .unwrap();
                fixtures::confirmed_in(&lib, &s.jose, &meeting.id);
                crate::views::retention_fixtures::due_recording(&lib, &meeting.id)
            };
            let older = source(1, 10.0);
            let newer = source(2, 20.0);
            let report_change = |audio, visual: &mut VisualTestContext| {
                let changes = crate::watch::LibraryPaths::new(lib.root()).classify(&[audio]);
                assert!(changes.affects_meetings());
                assert!(!changes.affects_people());
                app.update(visual, |state, cx| state.library_changed(&changes, cx));
                visual.run_until_parked();
            };

            app.update(cx, |state, cx| {
                state.set_player(Box::new(FakeAudioPlayer::new(60.0)));
                state.open_identify(None, cx);
            });
            let (_, visual) = kit::root_window(cx, 1040., 900., |window, cx| {
                cx.new(|cx| ReviewView::new(app.clone(), window, cx))
            });
            visual.run_until_parked();
            let play = format!("identify-reference/{}", s.jose);
            let player = |cx: &mut VisualTestContext| {
                app.update(cx, |state, _| state.player_mut().unwrap().poll())
            };
            click(visual, &play, Role::Button);
            assert_eq!(player(visual), PlayerState::Playing { position_s: 20.0 });
            report_change(older, visual);
            assert_eq!(player(visual), PlayerState::Playing { position_s: 20.0 });

            std::fs::remove_file(&newer).unwrap();
            report_change(newer, visual);
            app.update(visual, |state, _| {
                assert!(!state.player_mut().unwrap().is_playing())
            });
            click(visual, &play, Role::Button);
            assert_eq!(player(visual), PlayerState::Playing { position_s: 10.0 });
        }

        #[gpui::test]
        fn identify_distinguishes_same_name_play_options_and_confirmation(cx: &mut TestAppContext) {
            use crate::ui::{a11y_tree::draw_and_read, kit::dialog_gate::click};

            let dir = tempfile::tempdir().unwrap();
            let (app, lib, s) = fixtures::state(cx, dir.path());
            with_audio(&lib, &s);
            lib.write(|tx| {
                let mut meeting = tx.library().load_meeting(&s.meeting)?;
                fixtures::set_voice(&mut meeting, 1, &fixtures::voice(1.0));
                tx.save_meeting(&meeting)
            })
            .unwrap();
            fixtures::enroll_replayable(&lib, &s.ana, &fixtures::voice(1.0));
            fixtures::enroll_replayable(&lib, &s.ana_other, &fixtures::voice(0.6));
            app.update(cx, |state, cx| state.open_identify(None, cx));
            let (view, visual) = kit::root_window(cx, 1040., 900., |window, cx| {
                cx.new(|cx| ReviewView::new(app.clone(), window, cx))
            });
            visual.run_until_parked();

            let tree = visual.update(draw_and_read);
            let profiles = [
                (&s.ana, "ana@example.com"),
                (&s.ana_other, "ana.silva@other.example"),
            ];
            for (ix, (person, email)) in profiles.into_iter().enumerate() {
                let name = format!("Ana Silva ({email})");
                assert!(
                    tree.read(tree.find(&format!("identify-option-{ix}")))
                        .1
                        .starts_with(&name)
                );
                let play = format!("identify-reference/{person}");
                assert_eq!(
                    tree.read(tree.find(&play)),
                    (
                        "Button",
                        format!("Play {name}'s voice, a saved sample of their known voice")
                            .as_str()
                    )
                );
            }
            click(visual, "identify-option-0", Role::Button);
            let tree = visual.update(draw_and_read);
            assert!(
                tree.read(tree.find("identify-confirm-single"))
                    .1
                    .contains("Ana Silva (ana@example.com)")
            );

            // Search and the numbered options identify the same profiles.
            visual.run_until_parked();
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.picker().unwrap().clone().update(cx, |picker, cx| {
                        picker.set_query("Silva", window, cx);
                        let ix = picker
                            .candidates()
                            .position(|p| p.id == s.ana_other)
                            .unwrap();
                        picker.pick(ix, cx);
                    });
                });
            });
            visual.run_until_parked();
            let tree = visual.update(draw_and_read);
            let confirm = tree.read(tree.find("identify-confirm-single")).1;
            assert!(
                confirm.contains("Ana Silva (ana.silva@other.example)"),
                "{confirm}"
            );

            // A meeting refresh keeps same-name labels while loading, and an
            // unrelated profile change does not stop a playing reference voice.
            use broscribe_platform::{PlayerState, fakes::FakeAudioPlayer};
            app.update(visual, |state, _| {
                state.set_player(Box::new(FakeAudioPlayer::new(60.0)));
            });
            let play = format!("identify-reference/{}", s.ana);
            click(visual, &play, Role::Button);
            assert_eq!(
                app.update(visual, |state, _| state.player_mut().unwrap().poll()),
                PlayerState::Playing { position_s: 1.0 }
            );
            let other_meeting = crate::watch::LibraryPaths::new(lib.root()).classify(&[lib
                .root()
                .join("2026/11/2026-11-13-1405-other-000099/meeting.json")]);
            assert!(other_meeting.affects_meetings());
            assert!(!other_meeting.affects_people());
            app.update(visual, |state, cx| {
                state.library_changed(&other_meeting, cx)
            });
            view.update(visual, |view, cx| {
                assert!(view.naming.as_ref().unwrap().reference_load.is_none());
                view.load_focus_references(cx);
                assert!(view.naming.as_ref().unwrap().reference_load.is_some());
            });
            let while_loading = visual.update(draw_and_read);
            assert!(
                while_loading
                    .read(while_loading.find("identify-option-0"))
                    .1
                    .starts_with("Ana Silva (ana@example.com)")
            );
            visual.run_until_parked();
            let other_person = crate::watch::LibraryPaths::new(lib.root())
                .classify(&[lib.person_dir(&s.jose).join("person.md")]);
            assert!(other_person.affects_people());
            app.update(visual, |state, cx| state.library_changed(&other_person, cx));
            visual.run_until_parked();
            assert_eq!(
                app.update(visual, |state, _| state.player_mut().unwrap().poll()),
                PlayerState::Playing { position_s: 1.0 }
            );

            // Without a unique email, the short profile identifier disambiguates the name.
            let mut other = lib.load_person(&s.ana_other).unwrap();
            other.emails.clear();
            lib.write(|tx| tx.save_person(&other)).unwrap();
            let changed = crate::watch::LibraryPaths::new(lib.root())
                .classify(&[lib.person_dir(&s.ana_other).join("person.md")]);
            app.update(visual, |state, cx| state.library_changed(&changed, cx));
            visual.run_until_parked();
            click(visual, "identify-option-1", Role::Button);
            for (locale, profile) in [(Locale::PtBr, "perfil"), (Locale::FrFr, "profil")] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = draw_and_read(window, cx);
                    let label = format!("Ana Silva ({profile} {})", s.ana_other.short_hex());
                    let play = format!("identify-reference/{}", s.ana_other);
                    for id in ["identify-option-1", "identify-confirm-single", &play] {
                        assert!(tree.read(tree.find(id)).1.contains(&label), "{id}: {label}");
                    }
                });
            }
        }

        #[gpui::test]
        fn identify_disambiguates_profiles_that_collide_only_after_translation(
            cx: &mut TestAppContext,
        ) {
            use crate::ui::{a11y_tree::draw_and_read, kit::dialog_gate::click};

            let dir = tempfile::tempdir().unwrap();
            let (app, lib, s) = fixtures::state(cx, dir.path());
            with_audio(&lib, &s);
            ops::with_index(&lib, |tx, index| {
                let mut other = tx.library().load_person(&s.ana)?;
                other.name = "Moi".into();
                tx.save_person(&other)?;
                index.upsert_person(tx, &other)?;
                let mut from_search = tx.library().load_person(&s.jose)?;
                from_search.name = "Eu".into();
                tx.save_person(&from_search)?;
                index.upsert_person(tx, &from_search)?;
                let mut meeting = tx.library().load_meeting(&s.meeting)?;
                fixtures::set_voice(&mut meeting, 1, &fixtures::voice(1.0));
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
            fixtures::enroll_replayable(&lib, &s.me, &fixtures::voice(1.0));
            fixtures::enroll_replayable(&lib, &s.ana, &fixtures::voice(0.6));
            app.update(cx, |state, cx| state.open_identify(None, cx));
            let (view, visual) = kit::root_window(cx, 1040., 900., |window, cx| {
                cx.new(|cx| ReviewView::new(app.clone(), window, cx))
            });
            visual.run_until_parked();
            click(visual, "identify-option-1", Role::Button);
            visual.update(|window, cx| {
                i18n::apply_locale(Locale::FrFr, cx);
                let tree = draw_and_read(window, cx);
                for (ix, person) in [&s.me, &s.ana].into_iter().enumerate() {
                    let label = format!("Moi (profil {})", person.short_hex());
                    for id in [
                        format!("identify-option-{ix}"),
                        format!("identify-reference/{person}"),
                    ] {
                        assert!(
                            tree.read(tree.find(&id)).1.contains(&label),
                            "{id}: {label}"
                        );
                    }
                }
                let confirm = tree.read(tree.find("identify-confirm-single")).1;
                assert!(
                    confirm.contains(&format!("Moi (profil {})", s.ana.short_hex())),
                    "{confirm}"
                );
            });

            // Keep the choices made in French, then resolve their action
            // labels after the collision goes away in English.
            view.update(visual, |view, cx| {
                let options = view.focus_options(view.focus_row().unwrap(), cx);
                i18n::apply_locale(Locale::EnUs, cx);
                assert_eq!(options.len(), 2);
                for (option, expected) in options.iter().zip(["my profile", "Moi"]) {
                    assert_eq!(
                        option.name.action_text_in(
                            i18n::locale(cx),
                            &view.names,
                            Some(&option.person)
                        ),
                        expected
                    );
                }
            });
            // This saved name is available only through search, outside the voice options.
            visual.run_until_parked();
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.picker().unwrap().clone().update(cx, |picker, cx| {
                        picker.set_query("Eu", window, cx);
                        let ix = picker
                            .candidates()
                            .position(|person| person.id == s.jose)
                            .unwrap();
                        picker.pick(ix, cx);
                    });
                });
            });
            visual.run_until_parked();
            for (locale, expected) in [
                (Locale::PtBr, format!("Eu (perfil {})", s.jose.short_hex())),
                (Locale::EnUs, "Link Eu in".to_string()),
            ] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = draw_and_read(window, cx);
                    let confirm = tree.read(tree.find("identify-confirm-single")).1;
                    assert!(confirm.contains(&expected), "{confirm}");
                });
            }
        }

        #[gpui::test]
        fn identify_excludes_reference_voices_from_the_rows_meetings(cx: &mut TestAppContext) {
            use crate::ui::a11y_tree::draw_and_read;
            use broscribe_core::schema::{Meeting, Source};

            let dir = tempfile::tempdir().unwrap();
            let (app, lib, s) = fixtures::state(cx, dir.path());
            let other = MeetingId::random();
            let mut first = lib.load_meeting(&s.meeting).unwrap();
            fixtures::set_voice(&mut first, 1, &[1., 0.]);
            first.speakers[0].talk_s = 45.;
            let mut second = Meeting::new(other.clone(), Source::Import, first.started_at);
            second.title = Some("Another meeting".into());
            second.processing = first.processing.clone();
            second.speakers = vec![first.speakers[0].clone()];
            second.speakers[0].talk_s = 5.;
            second.segments = vec![first.segments[0].clone()];
            // José and Ana speak, confirmed, only in the row's meetings.
            first.speakers[2].assignment = Assignment::Confirmed;
            first.speakers[2].person_id = Some(s.jose.clone());
            let mut ana = first.speakers[2].clone();
            ana.person_id = Some(s.ana.clone());
            second.speakers.push(ana);
            second.segments.push(first.segments[2].clone());
            ops::with_index(&lib, |tx, index| {
                tx.save_meeting(&first)?;
                index.upsert_meeting(tx, &first)?;
                tx.create_meeting_dir(&second)?;
                tx.save_meeting(&second)?;
                index.upsert_meeting(tx, &second)
            })
            .unwrap();
            crate::views::retention_fixtures::due_recording(&lib, &s.meeting);
            crate::views::retention_fixtures::due_recording(&lib, &other);
            // Voice matches without replayable audio.
            fixtures::enroll(&lib, &s.jose, &[1., 0.]);
            fixtures::enroll(&lib, &s.ana, &[0.9, 0.4]);
            fixtures::enroll_replayable(&lib, &s.ana_other, &[0.8, 0.6]);
            fixtures::confirmed_in(&lib, &s.jose, &s.meeting);
            fixtures::confirmed_in(&lib, &s.ana, &other);
            assert!(ops::reference_clip(&lib, dir.path(), &s.jose, &[]).is_some());
            assert!(ops::reference_clip(&lib, dir.path(), &s.ana, &[]).is_some());

            app.update(cx, |state, cx| state.open_identify(None, cx));
            let (view, visual) = kit::root_window(cx, 1040., 900., |window, cx| {
                cx.new(|cx| ReviewView::new(app.clone(), window, cx))
            });
            visual.run_until_parked();

            let primary = (s.meeting.clone(), sid(1));
            view.read_with(visual, |view, _| {
                assert_eq!(view.displayed_group(&primary).unwrap().meeting_count(), 2);
            });
            let tree = visual.update(draw_and_read);
            for ix in 0..3 {
                tree.find(&format!("identify-option-{ix}"));
            }
            assert!(
                tree.all(&format!("identify-reference/{}", s.jose))
                    .is_empty()
            );
            assert!(
                tree.all(&format!("identify-reference/{}", s.ana))
                    .is_empty()
            );
            tree.find(&format!("identify-reference/{}", s.ana_other));
        }

        fn pick_silva(
            window: &gpui::WindowHandle<ReviewView>,
            cx: &mut TestAppContext,
            target: &PersonId,
        ) {
            press(window, cx, "");
            window
                .update(cx, |view, window, cx| {
                    let picker = view.picker().unwrap().clone();
                    picker.update(cx, |picker, cx| {
                        picker.set_query("silva", window, cx);
                        let index = picker
                            .candidates()
                            .position(|person| &person.id == target)
                            .unwrap();
                        picker.pick(index, cx);
                    });
                })
                .unwrap();
        }

        #[gpui::test]
        fn r21_neon_escape_cancels_the_choice_before_leaving_identify(cx: &mut TestAppContext) {
            let (window, app, lib, fixture, _dir) = open_review(cx);
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            pick_silva(&window, cx, &fixture.ana);
            window
                .update(cx, |view, _, _| assert!(view.staged_name.is_some()))
                .unwrap();

            press(&window, cx, "escape");
            assert_eq!(current(&window, cx), sid(1));
            window
                .update(cx, |view, _, _| assert!(view.staged_name.is_none()))
                .unwrap();
            assert_eq!(named(&lib, &fixture, 1), (Assignment::None, None));

            press(&window, cx, "escape");
            assert!(
                window
                    .update(cx, |view, _, _| view.focused_mode().is_none())
                    .unwrap()
            );
        }

        #[gpui::test]
        fn r21_neon_escape_cancels_a_batch_confirmation_before_leaving_identify(
            cx: &mut TestAppContext,
        ) {
            use super::super::super::tests::open_review_with;

            let other = MeetingId::random();
            let (window, app, lib, fixture, _dir) = open_review_with(cx, |lib, fixture| {
                suggested_in_two_meetings(lib, &fixture.meeting, &other);
            });
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            let initial = named(&lib, &fixture, 1);
            press(&window, cx, "1");
            let key = (fixture.meeting.clone(), sid(1));
            window
                .update(cx, |view, _, _| {
                    assert!(view.identification_for(&key).is_some())
                })
                .unwrap();

            press(&window, cx, "escape");
            assert_eq!(current(&window, cx), sid(1));
            window
                .update(cx, |view, _, _| {
                    assert!(view.identification_for(&key).is_none())
                })
                .unwrap();
            assert_eq!(named(&lib, &fixture, 1), initial);
        }

        #[gpui::test]
        fn a_staged_picker_choice_cannot_overwrite_an_intervening_name(cx: &mut TestAppContext) {
            use broscribe_core::queue::{CONFIRM_KIND, Queue};

            let (window, app, lib, s, _dir) = open_review(cx);
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            assert_eq!(current(&window, cx), sid(1));
            pick_silva(&window, cx, &s.ana);
            let before = lib.load_meeting(&s.meeting).unwrap();
            window
                .update(cx, |view, _, _| assert!(view.staged_name.is_some()))
                .unwrap();

            ops::with_index(&lib, |tx, index| {
                ops::name_speaker(
                    tx,
                    index,
                    &s.meeting,
                    sid(1),
                    s.jose.as_str(),
                    Vec::new(),
                    &Config::default().profile.speaker_embedding,
                )
            })
            .unwrap();
            let after = lib.load_meeting(&s.meeting).unwrap();
            assert_eq!(SpeakerFence::of(&before), SpeakerFence::of(&after));
            // Leave the view on the old snapshot so only the writer can see
            // the intervening name at the time the user presses Enter.
            press(&window, cx, "enter");
            assert_eq!(named(&lib, &s, 1), (Assignment::Confirmed, Some(s.jose)));
            assert!(
                Queue::open(lib.root())
                    .unwrap()
                    .list(CONFIRM_KIND)
                    .unwrap()
                    .is_empty()
            );
            window
                .update(cx, |view, _, _| {
                    assert!(
                        view.message()
                            .unwrap()
                            .contains("speaker or suggestion changed")
                    );
                })
                .unwrap();
        }

        /// The first voice, with a suggested name, in `meeting` and a new `other`.
        fn suggested_in_two_meetings(lib: &Library, meeting: &MeetingId, other: &MeetingId) {
            use broscribe_core::schema::{Meeting, Source};

            let mut first = lib.load_meeting(meeting).unwrap();
            fixtures::set_voice(&mut first, 1, &[1., 0.]);
            first.speakers[0].talk_s = 45.;
            first.speakers[0].assignment = first.speakers[1].assignment;
            first.speakers[0].suggestion = first.speakers[1].suggestion.clone();
            let mut second = Meeting::new(other.clone(), Source::Import, first.started_at);
            second.title = Some("Another meeting".into());
            second.processing = first.processing.clone();
            second.speakers = vec![first.speakers[0].clone()];
            second.speakers[0].talk_s = 5.;
            second.segments = vec![first.segments[0].clone()];
            ops::with_index(lib, |tx, index| {
                tx.save_meeting(&first)?;
                index.upsert_meeting(tx, &first)?;
                tx.create_meeting_dir(&second)?;
                tx.save_meeting(&second)?;
                index.upsert_meeting(tx, &second)
            })
            .unwrap();
        }

        #[gpui::test]
        fn late_decisions_keep_undo_across_identify_sessions(cx: &mut TestAppContext) {
            use super::super::super::tests::open_review_with;

            for batch in [false, true] {
                let other = MeetingId::random();
                let (window, app, lib, fixture, _dir) = open_review_with(cx, |lib, fixture| {
                    if batch {
                        suggested_in_two_meetings(lib, &fixture.meeting, &other);
                    }
                });
                app.update(cx, |state, cx| state.open_identify(None, cx));
                cx.run_until_parked();
                window
                    .update(cx, |view, window, cx| {
                        view.focus_group_decision(false, cx);
                        view.leave_focus(window, cx);
                    })
                    .unwrap();
                cx.run_until_parked();
                assert!(dismissed_at(&lib, &fixture, 1));
                window
                    .update(cx, |view, _, cx| {
                        assert_eq!(
                            view.undo.as_ref().expect("dismissal Undo").group.is_some(),
                            batch
                        );
                        view.undo_dismiss(cx);
                    })
                    .unwrap();
                cx.run_until_parked();
                assert!(!dismissed_at(&lib, &fixture, 1));

                app.update(cx, |state, cx| state.open_identify(None, cx));
                cx.run_until_parked();
                press(&window, cx, if batch { "1" } else { "s" });
                let speaker = if batch { 1 } else { 2 };
                assert_eq!(current(&window, cx), sid(speaker));
                window
                    .update(cx, |view, window, cx| {
                        view.confirm_focus_name(window, cx);
                        view.enter_focus(Some(fixture.meeting.clone()), cx);
                    })
                    .unwrap();
                cx.run_until_parked();
                assert_eq!(named(&lib, &fixture, speaker).0, Assignment::Confirmed);
                window
                    .update(cx, |view, _, _| {
                        assert!(view.replay_target(false).is_some());
                        assert_eq!(view.focused_mode().unwrap().named_meeting_count(), 0);
                    })
                    .unwrap();
            }
        }

        #[gpui::test]
        fn a_refreshed_voice_selection_never_acts_on_the_unchecked_meeting(
            cx: &mut TestAppContext,
        ) {
            use super::super::super::tests::open_review_with;

            for (identify, stage_name, action) in [
                (true, true, "d"),
                (true, true, "r"),
                (true, true, "enter"),
                (true, false, "d"),
                (false, true, "d"),
                (false, true, "r"),
            ] {
                let other = MeetingId::random();
                let (window, app, lib, fixture, _dir) = open_review_with(cx, |lib, fixture| {
                    suggested_in_two_meetings(lib, &fixture.meeting, &other);
                });
                let primary = (fixture.meeting.clone(), sid(1));
                if identify {
                    app.update(cx, |state, cx| state.open_identify(None, cx));
                    cx.run_until_parked();
                    if stage_name {
                        press(&window, cx, "1");
                    }
                } else {
                    window
                        .update(cx, |view, window, cx| view.accept_selected(window, cx))
                        .unwrap();
                }
                let before = lib.load_meeting(&fixture.meeting).unwrap();
                window
                    .update(cx, |view, _, cx| {
                        assert_eq!(view.rows[view.selected].key(), primary);
                        assert_eq!(view.displayed_group(&primary).unwrap().meeting_count(), 2);
                        assert_eq!(view.identification_for(&primary).is_some(), stage_name);
                        if identify {
                            view.focus_include(primary.clone(), fixture.meeting.clone(), false, cx);
                        } else {
                            view.set_preview_meeting(&primary, &fixture.meeting, false);
                        }
                        if let Some(preview) = view.identification_for(&primary) {
                            assert_eq!(
                                preview
                                    .selected()
                                    .map(|o| &o.meeting_id)
                                    .collect::<Vec<_>>(),
                                [&other]
                            );
                        }
                    })
                    .unwrap();
                // Another client resolves the checked occurrence and the screen
                // refreshes with the unchecked representative in the same slot.
                ops::with_index(&lib, |tx, index| {
                    let meeting = tx.load_meeting(&other)?;
                    ops::dismiss_review(tx, index, &other, sid(1), &SpeakerFence::of(&meeting))
                })
                .unwrap();
                let fresh = load_review(&lib).unwrap();
                window
                    .update(cx, |view, _, cx| {
                        view.apply_rows(view.generation, Ok(fresh), cx);
                        assert_eq!(view.rows[view.selected].key(), primary);
                        assert!(!view.identity.snapshot.groups.contains_key(&primary));
                        assert_eq!(view.displayed_group(&primary).unwrap().meeting_count(), 2);
                    })
                    .unwrap();
                press(&window, cx, action);
                let after = lib.load_meeting(&fixture.meeting).unwrap();
                assert_eq!(
                    ops::speaker_revision(&before, before.speaker(sid(1)).unwrap()),
                    ops::speaker_revision(&after, after.speaker(sid(1)).unwrap()),
                    "action {action} changed the unchecked meeting"
                );
                window
                    .update(cx, |view, _, _| {
                        assert!(
                            view.message()
                                .unwrap()
                                .contains("Review the selection again")
                        );
                        assert!(view.identification_for(&primary).is_none());
                    })
                    .unwrap();
                window
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
            }
        }

        /// The checklist goes once part of its group is named, whether the
        /// rest was unchecked or an error stopped the batch.
        #[gpui::test]
        fn naming_part_of_a_group_drops_its_old_checklist(cx: &mut TestAppContext) {
            use super::super::super::tests::open_review_with;

            for stopped in [false, true] {
                let other = MeetingId::random();
                let (window, app, lib, fixture, _dir) = open_review_with(cx, |lib, fixture| {
                    suggested_in_two_meetings(lib, &fixture.meeting, &other);
                });
                let primary = (fixture.meeting.clone(), sid(1));
                app.update(cx, |state, cx| state.open_identify(None, cx));
                cx.run_until_parked();
                press(&window, cx, "1");
                window
                    .update(cx, |view, _, _| {
                        assert!(view.identification_for(&primary).is_some())
                    })
                    .unwrap();
                if stopped {
                    let record = lib.meeting_dir(&other).unwrap().join("meeting.md");
                    std::fs::remove_file(&record).unwrap();
                    std::fs::create_dir(&record).unwrap();
                }
                window
                    .update(cx, |view, _, cx| {
                        assert_eq!(view.displayed_group(&primary).unwrap().meeting_count(), 2);
                        view.focus_include(primary.clone(), fixture.meeting.clone(), stopped, cx);
                    })
                    .unwrap();
                press(&window, cx, "enter");
                cx.run_until_parked();
                let named = |id| {
                    lib.load_meeting(id)
                        .unwrap()
                        .speaker(sid(1))
                        .unwrap()
                        .assignment
                        == Assignment::Confirmed
                };
                assert_eq!((named(&primary.0), named(&other)), (stopped, !stopped));
                window
                    .update(cx, |view, window, _| {
                        assert!(view.displayed_group(&primary).is_none());
                        assert!(view.replay_target(false).is_some());
                        let focus = view.focused_mode().unwrap();
                        assert_eq!(focus.named_meeting_count(), 1);
                        if !stopped {
                            assert!(!focus.answers().iter().any(|answer| answer.key == primary));
                        }
                        let message = view.message().unwrap();
                        assert!(message.contains("in 1 meeting"), "{message}");
                        assert_eq!(
                            message.contains("could not verify 1 voice as applied"),
                            stopped,
                            "{message}"
                        );
                        window.remove_window();
                    })
                    .unwrap();
            }
        }

        #[gpui::test]
        fn identify_undo_keeps_a_group_members_earlier_dismissal(cx: &mut TestAppContext) {
            use super::super::super::tests::open_review_with;
            use broscribe_core::schema::{GroupOrigin, SpeakerGroup};

            let earlier = broscribe_core::schema::now() - chrono::Duration::days(1);
            let (window, app, lib, fixture, _dir) = open_review_with(cx, |lib, fixture| {
                ops::with_index(lib, |tx, index| {
                    let mut meeting = tx.load_meeting(&fixture.meeting)?;
                    meeting.speaker_mut(sid(3)).unwrap().review_dismissed_at = Some(earlier);
                    meeting.speaker_groups.push(SpeakerGroup::new(
                        sid(1),
                        [sid(3)],
                        GroupOrigin::User,
                    ));
                    tx.save_meeting(&meeting)?;
                    index.upsert_meeting(tx, &meeting)
                })
                .unwrap();
            });
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            assert_eq!(current(&window, cx), sid(1));
            press(&window, cx, "d");
            assert!(ops::review_dismissed(
                &lib.load_meeting(&fixture.meeting).unwrap(),
                sid(1)
            ));
            window
                .update(cx, |view, _, cx| {
                    assert!(view.undo.as_ref().unwrap().group.is_none());
                    view.undo_dismiss(cx);
                })
                .unwrap();
            cx.run_until_parked();

            let meeting = lib.load_meeting(&fixture.meeting).unwrap();
            assert_eq!(meeting.speaker(sid(1)).unwrap().review_dismissed_at, None);
            assert_eq!(
                meeting.speaker(sid(3)).unwrap().review_dismissed_at,
                Some(earlier)
            );
        }

        #[gpui::test]
        fn identify_undo_restores_checked_meetings_after_a_writer_lock_failure(
            cx: &mut TestAppContext,
        ) {
            use super::super::super::tests::open_review_with;
            use broscribe_core::queue::{ENRICH_KIND, Queue};
            use broscribe_core::schema::{GroupOrigin, Source, SpeakerGroup};
            let extra: [MeetingId; 3] = std::array::from_fn(|_| MeetingId::random());
            let earlier = broscribe_core::schema::now() - chrono::Duration::days(1);
            let (window, app, lib, fixture, _dir) = open_review_with(cx, |lib, fixture| {
                let mut first = lib.load_meeting(&fixture.meeting).unwrap();
                fixtures::set_voice(&mut first, 1, &[1., 0.]);
                first.speakers[0].talk_s = 45.;
                first.speaker_mut(sid(3)).unwrap().review_dismissed_at = Some(earlier);
                first
                    .speaker_groups
                    .push(SpeakerGroup::new(sid(1), [sid(3)], GroupOrigin::User));
                ops::with_index(lib, |tx, index| {
                    tx.save_meeting(&first)?;
                    index.upsert_meeting(tx, &first)?;
                    for (ix, id) in extra.iter().enumerate() {
                        let mut meeting =
                            Meeting::new(id.clone(), Source::Import, first.started_at);
                        meeting.title = Some(format!("Another meeting {}", ix + 1));
                        meeting.processing = first.processing.clone();
                        meeting.speakers = vec![first.speakers[0].clone()];
                        meeting.segments = vec![first.segments[0].clone()];
                        tx.create_meeting_dir(&meeting)?;
                        tx.save_meeting(&meeting)?;
                        index.upsert_meeting(tx, &meeting)?;
                    }
                    Ok(())
                })
                .unwrap();
            });
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            window
                .update(cx, |view, _, cx| {
                    let key = view.focus_row().unwrap().key();
                    assert_eq!(view.identity.snapshot.groups[&key].meeting_count(), 4);
                    view.focus_include(key, extra[2].clone(), false, cx);
                })
                .unwrap();
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("identify-heard-heading")),
                    ("Heading", "Where it was heard")
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "CheckBox" && node.name == "Another meeting 3")
                );
                assert_eq!(
                    tree.read(tree.find("identify-cant-tell")).1,
                    "Can't tell · 3 meetings selected"
                );
            });
            press(&window, cx, "d");
            for id in [&fixture.meeting, &extra[0], &extra[1]] {
                assert!(ops::review_dismissed(
                    &lib.load_meeting(id).unwrap(),
                    sid(1)
                ));
            }
            assert!(!ops::review_dismissed(
                &lib.load_meeting(&extra[2]).unwrap(),
                sid(1)
            ));
            for (locale, expected) in [
                (Locale::PtBr, "Dispensa de 3 vozes."),
                (Locale::FrFr, "Mise à l’écart de 3 voix."),
                (Locale::EnUs, "Set aside 3 voices."),
            ] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert!(tree.read(tree.all("review-message")[0]).1 == expected);
                });
            }
            // A competing client holds the writer lock through the first Undo.
            lib.write(|_| {
                window
                    .update(cx, |view, _, cx| view.undo_dismiss(cx))
                    .unwrap();
                cx.run_until_parked();
                Ok(())
            })
            .unwrap();
            window
                .update(cx, |view, _, _| {
                    assert_eq!(view.undo.as_ref().unwrap().group.as_ref().unwrap().len(), 3);
                    assert!(view.message().unwrap().contains("Couldn't restore"));
                })
                .unwrap();
            for id in [&fixture.meeting, &extra[0], &extra[1]] {
                assert!(ops::review_dismissed(
                    &lib.load_meeting(id).unwrap(),
                    sid(1)
                ));
            }
            let queue = Queue::open(lib.root()).unwrap();
            let job = lib
                .write(|tx| {
                    let mut conflict = tx.load_meeting(&extra[0])?;
                    conflict
                        .speaker_mut(sid(1))
                        .unwrap()
                        .rejected_person_ids
                        .push(fixture.ana.clone());
                    tx.save_meeting(&conflict)?;
                    queue.enqueue(tx, ENRICH_KIND, extra[1].as_str(), serde_json::Value::Null)
                })
                .unwrap();
            window
                .update(cx, |view, _, cx| view.undo_dismiss(cx))
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |view, _, _| {
                    assert_eq!(view.undo.as_ref().unwrap().group.as_ref().unwrap().len(), 1);
                    let message = view.message().unwrap();
                    assert!(message.contains("Restored 1 voice."));
                    assert!(
                        message.contains("Skipped 1 voice because the meeting or speaker changed.")
                    );
                    assert!(message.contains("Couldn’t restore 1 voice."));
                })
                .unwrap();
            for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    let message = tree.read(tree.all("review-message")[0]).1;
                    let voice = i18n::plural(PluralKey::ReviewVoices, 1, cx);
                    for key in [
                        Key::ReviewBatchRestored,
                        Key::ReviewBatchSkipped,
                        Key::ReviewBatchFailed,
                    ] {
                        assert!(message.contains(&i18n::fmt(key, &[("count", &voice)], cx)));
                    }
                    assert!(message.ends_with(i18n::t(Key::ReviewBatchRetry, cx)));
                    let retry = i18n::fmt(Key::ReviewUndoReturn, &[("voice", &voice)], cx);
                    assert!(tree.read(tree.all("review-undo")[0]).1 == retry);
                });
            }
            let first = lib.load_meeting(&fixture.meeting).unwrap();
            assert!(!ops::review_dismissed(&first, sid(1)));
            assert_eq!(
                first.speaker(sid(3)).unwrap().review_dismissed_at,
                Some(earlier)
            );
            assert!(ops::review_dismissed(
                &lib.load_meeting(&extra[1]).unwrap(),
                sid(1)
            ));
            let run = queue.get(&job).unwrap().generation_run.unwrap();
            lib.write(|tx| queue.cancel_generation(tx, &job, &run))
                .unwrap();
            window
                .update(cx, |view, _, cx| view.undo_dismiss(cx))
                .unwrap();
            cx.run_until_parked();
            for id in [&fixture.meeting, &extra[1], &extra[2]] {
                assert!(!ops::review_dismissed(
                    &lib.load_meeting(id).unwrap(),
                    sid(1)
                ));
            }
            assert!(ops::review_dismissed(
                &lib.load_meeting(&extra[0]).unwrap(),
                sid(1)
            ));
            window
                .update(cx, |view, _, _| assert!(view.undo.is_none()))
                .unwrap();
        }

        #[gpui::test]
        fn identify_checks_and_counts_only_eligible_voices(cx: &mut TestAppContext) {
            use super::super::super::tests::open_review_with;
            use broscribe_core::schema::Source;
            use gpui::base::test_support::snapshots;

            let excluded = MeetingId::random();
            let (window, app, lib, s, _dir) = open_review_with(cx, |lib, s| {
                let mut first = lib.load_meeting(&s.meeting).unwrap();
                fixtures::set_voice(&mut first, 1, &[1., 0.]);
                fixtures::set_voice(&mut first, 2, &[1., 0.]);
                let speaker = first.speaker_mut(sid(2)).unwrap();
                speaker.assignment = Assignment::None;
                speaker.suggestion = None;
                speaker.rejected_person_ids.push(s.ana.clone());
                let mut second = Meeting::new(excluded.clone(), Source::Import, first.started_at);
                second.title = Some("Excluded meeting".into());
                second.processing = first.processing.clone();
                second.speakers = vec![first.speakers[0].clone()];
                second.speakers[0].rejected_person_ids.push(s.ana.clone());
                second.segments = vec![first.segments[0].clone()];
                ops::with_index(lib, |tx, index| {
                    let mut person = tx.library().load_person(&s.ana)?;
                    person.name = "Moi".into();
                    tx.save_person(&person)?;
                    index.upsert_person(tx, &person)?;
                    tx.save_meeting(&first)?;
                    index.upsert_meeting(tx, &first)?;
                    tx.create_meeting_dir(&second)?;
                    tx.save_meeting(&second)?;
                    index.upsert_meeting(tx, &second)
                })
                .unwrap();
            });
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            let (mixed, ineligible) = window
                .update(cx, |view, _, cx| {
                    let key = view.focus_row().unwrap().key();
                    assert_eq!(view.identity.snapshot.groups[&key].meeting_count(), 2);
                    view.preview_identification(
                        key.clone(),
                        view.identity.snapshot.groups[&key].clone(),
                        PersonChoice::Existing(s.ana.clone()),
                        Some(ChoiceLabel::Person(PersonLabel::Name("Moi".into()))),
                        cx,
                    );
                    let group = &view.identification_for(&key).unwrap().group;
                    let excluded_ix = group
                        .meeting_members
                        .iter()
                        .position(|indices| group.members[indices[0]].0.meeting_id == excluded)
                        .unwrap();
                    (1 - excluded_ix, excluded_ix)
                })
                .unwrap();
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.simulate_resize(gpui::size(px(900.), px(1100.)));
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let controls = snapshots(window);
                let checkbox = |ix| {
                    controls
                        .iter()
                        .find(|node| {
                            node.role() == Some(Role::CheckBox)
                                && node.path().last().is_some_and(|id| {
                                    id.to_string() == format!("identify-heard-include-{ix}")
                                })
                        })
                        .unwrap()
                };
                assert_eq!(checkbox(mixed).indeterminate(), Some(true));
                assert_eq!(checkbox(ineligible).checked(), Some(false));
                assert_eq!(checkbox(ineligible).indeterminate(), Some(false));
                assert!(
                    tree.nodes[tree.find(&format!("identify-heard-excluded-{ineligible}"))]
                        .name
                        .contains("Earlier speaker decisions")
                );
                assert_eq!(
                    tree.read(tree.find("identify-confirm")).1,
                    "Link Moi in 1 meeting"
                );
            });
            // The picker is already closed. Keep the saved "Moi" distinct
            // from the unnamed self when the batch preview changes language.
            visual.update(|window, cx| {
                i18n::apply_locale(Locale::FrFr, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("identify-confirm")).1,
                    format!("Associer Moi (profil {}) dans 1 réunion", s.ana.short_hex())
                );
                i18n::apply_locale(Locale::EnUs, cx);
            });
            let mixed_control = format!("identify-heard-include-{mixed}");
            crate::ui::kit::dialog_gate::click(&mut visual, &mixed_control, Role::CheckBox);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("identify-confirm")).1,
                    "Link Moi in 0 meetings"
                );
            });
            crate::ui::kit::dialog_gate::click(&mut visual, &mixed_control, Role::CheckBox);
            press(&window, cx, "enter");
            assert_eq!(
                named(&lib, &s, 1),
                (Assignment::Confirmed, Some(s.ana.clone()))
            );
            assert_eq!(named(&lib, &s, 2), (Assignment::None, None));
            assert_eq!(
                lib.load_meeting(&excluded)
                    .unwrap()
                    .speaker(sid(1))
                    .unwrap()
                    .assignment,
                Assignment::None
            );
        }

        #[gpui::test]
        fn identify_virtual_lists_reach_the_last_of_hundreds_of_rows_by_keyboard(
            cx: &mut TestAppContext,
        ) {
            use broscribe_core::ops::IdentityOccurrence;
            use gpui::base::test_support::snapshots;

            const COUNT: usize = 320;
            let (window, app, _, _, _dir) = open_review(cx);
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.simulate_resize(gpui::size(px(840.), px(640.)));
            let last_meeting = window
                .update(&mut visual, |view, _, cx| {
                    let key = view.focus_row().unwrap().key();
                    let members: Vec<_> = (0..COUNT)
                        .map(|ix| {
                            let meeting_id = if ix == 0 {
                                key.0.clone()
                            } else {
                                MeetingId::random()
                            };
                            (
                                IdentityOccurrence {
                                    meeting_id,
                                    speaker_id: key.1,
                                    meeting_title: Some(format!("Example meeting {}", ix + 1)),
                                    revision: String::new(),
                                    rejected: Vec::new(),
                                    named_on_lines: Vec::new(),
                                },
                                None,
                            )
                        })
                        .collect();
                    let last = members.last().unwrap().0.meeting_id.clone();
                    view.identity.snapshot.groups.insert(
                        key,
                        Arc::new(identity::Group {
                            members,
                            meeting_members: (0..COUNT).map(|ix| vec![ix]).collect(),
                        }),
                    );
                    // This meeting only appears as a folded member of the group.
                    view.enter_focus(Some(last.clone()), cx);
                    last
                })
                .unwrap();
            let last_link = format!("identify-heard-open-{}", COUNT - 1);
            for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    let title = tree.read(tree.all("identify-scope")[0]).1;
                    assert!(title == format!("Example meeting {COUNT}"));
                });
            }
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                tree.find("identify-heard-open-0");
                assert!(tree.all(&last_link).is_empty());
            });
            window
                .update(&mut visual, |view, window, cx| {
                    view.heard_list.focus.focus(window, cx)
                })
                .unwrap();
            visual.simulate_keystrokes("end");
            crate::ui::kit::dialog_gate::draw(&mut visual);
            window
                .update(&mut visual, |view, window, _| {
                    let link = snapshots(window)
                        .into_iter()
                        .find(|node| {
                            node.path()
                                .last()
                                .is_some_and(|id| id.to_string() == last_link)
                        })
                        .unwrap();
                    assert_eq!(link.focused(), Some(true));
                    assert!(
                        link.bounds()
                            .intersects(&view.heard_list.state.viewport_bounds())
                    );
                    assert!(link.bounds().intersects(&view.identify_scroll.bounds()));
                })
                .unwrap();
            visual.simulate_keystrokes("enter");
            visual.simulate_event(gpui::KeyUpEvent {
                keystroke: Keystroke::parse("enter").unwrap(),
            });
            visual.run_until_parked();
            visual.update(|_, cx| {
                assert_eq!(app.read(cx).route().selected_meeting(), Some(&last_meeting))
            });

            app.update(&mut visual, |state, cx| state.open_identify(None, cx));
            visual.run_until_parked();
            window
                .update(&mut visual, |view, _, cx| {
                    view.rows.clear();
                    view.primary_len = 0;
                    let focus = view.focus.as_mut().unwrap();
                    focus.answers = (0..COUNT)
                        .map(|ix| Answer {
                            key: (MeetingId::random(), sid(1)),
                            meeting_title: Some(format!("Meeting {}", ix + 1)),
                            outcome: Outcome::CantTell,
                        })
                        .collect();
                    cx.notify();
                })
                .unwrap();
            let last_answer = format!("identify-result-{}", COUNT - 1);
            for (locale, full) in [
                (Locale::EnUs, "Voice 1 · Meeting 1: Can’t tell"),
                (Locale::PtBr, "Voz 1 · Meeting 1: Não sei dizer"),
                (Locale::FrFr, "Voix 1 · Meeting 1\u{a0}: Je ne sais pas"),
            ] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find("identify-result-0")).1, full);
                    assert!(tree.all(&last_answer).is_empty());
                });
            }
            window
                .update(&mut visual, |view, window, cx| {
                    view.finish_list.focus.focus(window, cx)
                })
                .unwrap();
            visual.simulate_keystrokes("end");
            crate::ui::kit::dialog_gate::draw(&mut visual);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.nodes[tree.find(&last_answer)].role, "ListItem");
            });
            window
                .update(&mut visual, |view, window, cx| {
                    let list = &view.finish_list;
                    assert_eq!(list.target, Some(COUNT - 1));
                    assert!(list.focus.contains_focused(window, cx));
                    assert!(list.row_focus.is_focused(window));
                    let bounds = list.state.bounds_for_item(COUNT - 1).unwrap();
                    assert!(bounds.intersects(&list.state.viewport_bounds()));
                    assert!(bounds.intersects(&view.identify_scroll.bounds()));
                })
                .unwrap();
        }

        #[gpui::test]
        fn a_meeting_scope_shows_only_its_voices(cx: &mut TestAppContext) {
            let (window, app, _lib, s, _dir) = open_review(cx);
            app.update(cx, |state, cx| {
                state.open_identify(Some(MeetingId::random()), cx)
            });
            cx.run_until_parked();
            assert_eq!(phase(&window, cx), Phase::Finished);

            app.update(cx, |state, cx| {
                state.open_identify(Some(s.meeting.clone()), cx)
            });
            cx.run_until_parked();
            assert_eq!(current(&window, cx), sid(1));
            // Duplicates belong to the global mode only.
            press(&window, cx, "s s s");
            assert_eq!(phase(&window, cx), Phase::Finished);
        }

        #[gpui::test]
        fn identify_scroll_resets_on_same_index_voice_change_and_stays_on_refresh(
            cx: &mut TestAppContext,
        ) {
            let (window, app, _lib, _s, _dir) = open_review(cx);
            app.update(cx, |state, cx| state.open_identify(None, cx));
            cx.run_until_parked();
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.simulate_resize(gpui::size(px(720.), px(420.)));
            crate::ui::kit::dialog_gate::draw(&mut visual);
            assert_eq!(
                window
                    .read_with(&visual, |view, _| (view.selected(), view.focus_phase()))
                    .unwrap(),
                (0, Phase::Voice(0))
            );
            assert_eq!(
                window
                    .read_with(&visual, |view, _| view.focus_row().unwrap().key().1)
                    .unwrap(),
                sid(1)
            );

            // Scroll the card down while inspecting Voice 1.
            window
                .update(&mut visual, |view, _, _| {
                    view.identify_scroll
                        .set_offset(gpui::point(px(0.), px(-120.)));
                })
                .unwrap();
            crate::ui::kit::dialog_gate::draw(&mut visual);
            let scrolled_y = window
                .read_with(&visual, |view, _| view.identify_scroll.offset().y)
                .unwrap();
            assert!(
                scrolled_y < px(0.),
                "expected scrolled identify card, got {scrolled_y:?}"
            );

            // Refreshing while the same voice remains current preserves scroll.
            window
                .update(&mut visual, |view, _, cx| view.reload(cx))
                .unwrap();
            visual.run_until_parked();
            assert_eq!(
                window
                    .read_with(&visual, |view, _| view.focus_row().unwrap().key().1)
                    .unwrap(),
                sid(1)
            );
            assert!(
                window
                    .read_with(&visual, |view, _| view.identify_scroll.offset().y)
                    .unwrap()
                    < px(0.),
                "refresh of the same voice must preserve scroll"
            );

            // Answering Voice 1 removes it and shifts Voice 2 into index 0.
            // Even though selected stays 0, identify_scroll must reset to top.
            visual.simulate_keystrokes("d");
            visual.run_until_parked();
            window
                .read_with(&visual, |view, _| {
                    assert_eq!(view.selected(), 0);
                    assert_eq!(view.focus_phase(), Phase::Voice(0));
                    assert_eq!(view.focus_row().unwrap().key().1, sid(2));
                    assert_eq!(
                        view.identify_scroll.offset(),
                        gpui::Point::default(),
                        "next voice at same index must reset identify_scroll to top"
                    );
                })
                .unwrap();
        }
    }
}
