//! The "Speaking now" dock of the recording window (direction B, CLI-F14,
//! REC-F44, REC-F45): the pure model, tested without a window.
//!
//! - **Target.** The dock names the turn being spoken: the live turn that
//!   started last. *Who's this?* on an older turn retargets it to that turn
//!   until *Back to speaking now*, or until that turn leaves the preview.
//! - **People in this call.** The meeting app's participant list and the
//!   calendar invitees (observed or expected names, never confirmations),
//!   the people you confirmed, the people named live and the people whose
//!   stored voice is suggested on a turn, merged by person ID, e-mail or
//!   folded name. Your own entries are left out: your microphone is you.
//! - **Order.** First seen, first listed, for the whole recording, so the
//!   number keys **1–4** keep pointing at the same person while someone
//!   speaks.
//! - **Chip state.** "tap to accept" when the target's suggestion is that
//!   person, else "named · N turns", "suggested · N turns", "known voice"
//!   (stored voice samples) or "not heard yet".
//! - **Tap.** Names the target turn, or confirms it when the target's
//!   suggestion is that person. Never a reject and never automatic: the
//!   only per-turn actions stay Name, Confirm and Clear (design.md, *Live
//!   speaker identity*).

use std::collections::{BTreeSet, HashMap, HashSet};

use broscribe_core::names::folded_name;
use broscribe_ipc::live::{
    LiveAction, LivePerson, LiveTurn, LiveTurnStatus, SuggestionSource, Track,
};
use broscribe_readers::RosterMember;

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::ui::format::{format_clock, spoken_position_in};

/// People reachable with a number key.
pub const DOCK_KEYS: usize = 4;

/// Where a person of the call comes from, in listing order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChipSource {
    /// The meeting app's participant list (observed).
    Call,
    /// The calendar event's invitees (expected).
    Calendar,
    /// A participant you confirmed.
    Attended,
    /// Named by you on a live turn.
    NamedLive,
    /// Their stored voice is suggested on a turn.
    KnownVoice,
}

impl ChipSource {
    pub(super) fn words_in(self, locale: Locale) -> &'static str {
        let key = match self {
            ChipSource::Call => Key::PanelDockSeen,
            ChipSource::Calendar => Key::PanelDockInvited,
            ChipSource::Attended => Key::PanelControlsAttended,
            ChipSource::NamedLive => Key::PanelDockNamedLive,
            ChipSource::KnownVoice => Key::PanelDockVoiceSuggested,
        };
        i18n::t_in(locale, key)
    }
}

/// A registered person, as the dock needs them.
#[derive(Clone, Debug, PartialEq)]
pub struct KnownPerson {
    pub id: String,
    pub name: String,
    /// `name` as names are compared, folded once per people revision.
    pub folded: String,
    pub emails: Vec<String>,
    pub is_self: bool,
    /// Has stored voice samples for the active speaker model.
    pub has_voice: bool,
    /// Their colour (1 to the number of person hues).
    pub hue: u8,
}

/// One immutable people revision. Keep library order for the first e-mail
/// match and index rows by number to avoid copying IDs and folded names.
#[derive(Debug, Default)]
pub struct KnownPeople {
    people: Vec<KnownPerson>,
    by_id: Vec<usize>,
    by_name: Vec<usize>,
    by_email: HashMap<String, usize>,
    /// An alias can make a guest name ambiguous, but cannot identify a speaker.
    folded_aliases: HashSet<String>,
}

impl KnownPeople {
    pub fn from_profiles(
        profiles: Vec<broscribe_core::index::PersonProfile>,
        voices: &BTreeSet<String>,
    ) -> Self {
        let folded_aliases = profiles
            .iter()
            .flat_map(|p| &p.aliases)
            .map(|alias| folded_name(alias))
            .collect();
        let people = profiles
            .into_iter()
            .map(|p| KnownPerson {
                has_voice: voices.contains(p.id.as_str()),
                id: p.id.as_str().to_owned(),
                folded: folded_name(&p.name),
                name: p.name,
                emails: p.emails,
                is_self: p.is_self,
                hue: p.hue,
            })
            .collect();
        Self {
            folded_aliases,
            ..Self::new(people)
        }
    }

    fn new(people: Vec<KnownPerson>) -> Self {
        let mut by_id: Vec<_> = (0..people.len()).collect();
        let mut by_name = by_id.clone();
        by_id.sort_by_key(|&i| &people[i].id);
        // An unmatched address can only fall back to a person without
        // addresses. Put those first so checking uniqueness takes two rows
        // even when a whole group shares the same name.
        by_name.sort_unstable_by_key(|&i| (&people[i].folded, !people[i].emails.is_empty()));
        let mut by_email = HashMap::with_capacity(people.iter().map(|p| p.emails.len()).sum());
        for (i, person) in people.iter().enumerate() {
            for email in &person.emails {
                by_email.entry(email.to_ascii_lowercase()).or_insert(i);
            }
        }
        Self {
            people,
            by_id,
            by_name,
            by_email,
            folded_aliases: HashSet::new(),
        }
    }

    pub fn get(&self, id: &str) -> Option<&KnownPerson> {
        let first = self
            .by_id
            .partition_point(|&i| self.people[i].id.as_str() < id);
        let person = &self.people[*self.by_id.get(first)?];
        (person.id == id).then_some(person)
    }

    fn named(&self, folded: &str) -> impl Iterator<Item = &KnownPerson> {
        let first = self
            .by_name
            .partition_point(|&i| self.people[i].folded.as_str() < folded);
        self.by_name[first..]
            .iter()
            .map(|&i| &self.people[i])
            .take_while(move |p| p.folded == folded)
    }
}

/// What the dock is built from.
#[derive(Clone, Copy, Debug, Default)]
pub struct DockInputs<'a> {
    pub observed: &'a [RosterMember],
    pub expected: &'a [RosterMember],
    /// Confirmed participants: (person ID, name).
    pub confirmed: &'a [(String, String)],
    pub turns: &'a [LiveTurn],
    pub known: Option<&'a KnownPeople>,
}

/// One person of the call.
#[derive(Clone, Debug, PartialEq)]
pub struct DockPerson {
    /// Stable identity for ordering and clicks: the person ID, else the
    /// e-mail, else the folded name.
    pub key: String,
    pub name: String,
    pub person_id: Option<String>,
    pub email: Option<String>,
    pub sources: BTreeSet<ChipSource>,
    pub has_voice: bool,
    /// The registered person's colour; `None` for a name nobody has yet.
    pub hue: Option<u8>,
    /// Not registered, and their name is someone else's too (another chip
    /// or a registered person): a chip can't tell which person it means,
    /// and the agent would take the name for the registered one
    /// (*Someone new…* can choose).
    pub ambiguous: bool,
    /// Their place in the recording's order ([`stable_order`]).
    pub slot: usize,
}

impl DockPerson {
    /// What `record.live_attribute` names: the ID, else the plain name (a
    /// name-only person when nobody has it). Never an e-mail: the agent
    /// names only registered people by e-mail. `None` for an ambiguous name.
    pub fn person_ref(&self) -> Option<String> {
        match &self.person_id {
            Some(id) => Some(id.clone()),
            None if self.ambiguous => None,
            None => Some(self.name.clone()),
        }
    }

    pub fn first_name(&self) -> &str {
        first_name(&self.name)
    }

    /// Who a click on this chip means: its key and the person it resolved
    /// to now. A press keeps it, so a chip that comes to mean someone else
    /// is another button.
    pub fn identity(&self) -> String {
        format!(
            "{}/{}",
            self.key,
            self.person_id.as_deref().unwrap_or_default()
        )
    }

    pub(super) fn is(&self, person: &LivePerson) -> bool {
        match &self.person_id {
            Some(id) => *id == person.person_id,
            // An ambiguous name may be the other namesake's.
            None => !self.ambiguous && same_name(&self.name, &person.name),
        }
    }
}

/// The first word of a name; the part before `@` of an e-mail.
pub fn first_name(name: &str) -> &str {
    let name = name.trim();
    let name = name.split('@').next().unwrap_or(name);
    name.split_whitespace().next().unwrap_or(name)
}

fn same_name(a: &str, b: &str) -> bool {
    let a = folded_name(a);
    !a.is_empty() && a == folded_name(b)
}

/// The registered person a roster entry stands for: the same e-mail, else
/// the only person with that (folded) name, unless both have e-mails and
/// they differ (a namesake).
fn resolve<'a>(member: &RosterMember, known: &'a KnownPeople) -> Option<&'a KnownPerson> {
    let email = member.email.as_deref().filter(|e| !e.is_empty());
    if let Some(email) = email
        && let Some(&i) = known.by_email.get(&email.to_ascii_lowercase())
    {
        return Some(&known.people[i]);
    }
    let name = folded_name(&member.name);
    if name.is_empty() {
        return None;
    }
    let mut named = known
        .named(&name)
        .take_while(|p| email.is_none() || p.emails.is_empty());
    match (named.next(), named.next()) {
        (Some(person), None) => Some(person),
        _ => None,
    }
}

struct Candidate {
    name: String,
    person_id: Option<String>,
    email: Option<String>,
    source: ChipSource,
    has_voice: bool,
    hue: Option<u8>,
}

fn merge(people: &mut Vec<DockPerson>, known: &KnownPeople, c: Candidate) {
    // A namesake listed under an address the registered person doesn't have
    // is someone else, whichever of the two was listed first.
    let namesake = |id: &Option<String>, email: &Option<String>| {
        id.as_deref().and_then(|id| known.get(id)).is_some_and(|k| {
            !k.emails.is_empty()
                && email
                    .as_deref()
                    .is_some_and(|e| !k.emails.iter().any(|a| a.eq_ignore_ascii_case(e)))
        })
    };
    let found = people.iter_mut().find(|p| {
        (p.person_id.is_some() && p.person_id == c.person_id)
            || (p.email.is_some()
                && c.email
                    .as_deref()
                    .zip(p.email.as_deref())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)))
            || ((p.person_id.is_none() || c.person_id.is_none())
                && (p.email.is_none() || c.email.is_none())
                && same_name(&p.name, &c.name)
                && !namesake(&c.person_id, &p.email)
                && !namesake(&p.person_id, &c.email))
    });
    match found {
        Some(p) => {
            p.sources.insert(c.source);
            p.has_voice |= c.has_voice;
            if p.person_id.is_none() {
                p.person_id = c.person_id;
                p.hue = c.hue;
            }
            if p.email.is_none() {
                p.email = c.email;
            }
        }
        None => {
            let key = c
                .person_id
                .clone()
                .or_else(|| c.email.as_deref().map(str::to_lowercase))
                .or_else(|| Some(folded_name(&c.name)).filter(|k| !k.is_empty()))
                .unwrap_or_default();
            if key.is_empty() {
                return;
            }
            people.push(DockPerson {
                key,
                name: c.name,
                person_id: c.person_id,
                email: c.email,
                sources: BTreeSet::from([c.source]),
                has_voice: c.has_voice,
                hue: c.hue,
                ambiguous: false,
                slot: 0,
            });
        }
    }
}

/// The turns in time order (the agent publishes the two tracks apart).
fn by_time(turns: &[LiveTurn]) -> Vec<&LiveTurn> {
    let mut sorted: Vec<&LiveTurn> = turns.iter().collect();
    sorted.sort_by(|a, b| a.start_s.total_cmp(&b.start_s));
    sorted
}

/// Everyone in the call, in source order, merged and without yourself.
pub fn people(inputs: DockInputs<'_>) -> Vec<DockPerson> {
    let empty = KnownPeople::default();
    let known = inputs.known.unwrap_or(&empty);
    let mut out = Vec::new();
    let roster = inputs
        .observed
        .iter()
        .map(|m| (m, ChipSource::Call))
        .chain(inputs.expected.iter().map(|m| (m, ChipSource::Calendar)));
    for (member, source) in roster {
        let person = resolve(member, known);
        // An e-mail nobody registered can't be named from a chip.
        let email_only = person.is_none() && member.name.contains('@');
        if member.is_self
            || person.is_some_and(|p| p.is_self)
            || member.name.trim().is_empty()
            || email_only
        {
            continue;
        }
        merge(
            &mut out,
            known,
            Candidate {
                name: person.map_or_else(|| member.name.trim().to_owned(), |p| p.name.clone()),
                person_id: person.map(|p| p.id.clone()),
                email: member.email.clone().filter(|e| !e.is_empty()),
                source,
                has_voice: person.is_some_and(|p| p.has_voice),
                hue: person.map(|p| p.hue),
            },
        );
    }
    for (id, name) in inputs.confirmed {
        let registered = known.get(id);
        if registered.is_some_and(|p| p.is_self) {
            continue;
        }
        merge(
            &mut out,
            known,
            Candidate {
                name: name.clone(),
                person_id: Some(id.clone()),
                email: None,
                source: ChipSource::Attended,
                has_voice: registered.is_some_and(|p| p.has_voice),
                hue: registered.map(|p| p.hue),
            },
        );
    }
    // Names on microphone turns are you (an unregistered self included).
    let turns: Vec<&LiveTurn> = by_time(inputs.turns)
        .into_iter()
        .filter(|t| t.track == Track::System)
        .collect();
    let live = turns
        .iter()
        .filter_map(|t| t.named.as_ref().map(|p| (p, ChipSource::NamedLive)))
        .chain(turns.iter().filter_map(|t| {
            t.suggestion
                .as_ref()
                .filter(|s| {
                    t.status == LiveTurnStatus::Suggested && s.source == SuggestionSource::Library
                })
                .map(|s| (&s.person, ChipSource::KnownVoice))
        }));
    for (person, source) in live {
        let registered = known.get(&person.person_id);
        if registered.is_some_and(|p| p.is_self) {
            continue;
        }
        merge(
            &mut out,
            known,
            Candidate {
                name: person.name.clone(),
                person_id: Some(person.person_id.clone()),
                email: None,
                source,
                has_voice: source == ChipSource::KnownVoice
                    || registered.is_some_and(|p| p.has_voice),
                hue: registered.map(|p| p.hue),
            },
        );
    }
    // A name the chips can't resolve to one person.
    let folded_out: Vec<String> = out.iter().map(|p| folded_name(&p.name)).collect();
    let mut name_counts: HashMap<&str, usize> = HashMap::with_capacity(folded_out.len());
    for folded in &folded_out {
        if !folded.is_empty() {
            *name_counts.entry(folded.as_str()).or_insert(0) += 1;
        }
    }
    for (person, folded) in out.iter_mut().zip(&folded_out) {
        person.ambiguous = person.person_id.is_none()
            && !folded.is_empty()
            && (name_counts.get(folded.as_str()).copied().unwrap_or(0) > 1
                || known.named(folded).next().is_some()
                || known.folded_aliases.contains(folded));
    }
    out
}

/// Someone listed earlier in this recording, by what identified them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DockSlot {
    person_id: Option<String>,
    email: Option<String>,
    name: String,
}

/// How strongly a slot holds someone, strongest first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    Id,
    Email,
    Name,
}

impl DockSlot {
    /// The same person by `how`: same ID, same e-mail or same name, never
    /// across two different IDs or e-mails.
    fn holds(&self, p: &DockPerson, how: Match) -> bool {
        let same = |a: &Option<String>, b: &Option<String>| match (a, b) {
            (Some(a), Some(b)) => Some(a.eq_ignore_ascii_case(b)),
            _ => None,
        };
        let id = same(&self.person_id, &p.person_id);
        let email = same(&self.email, &p.email);
        match how {
            Match::Id => id == Some(true),
            Match::Email => id != Some(false) && email == Some(true),
            Match::Name => {
                id.is_none()
                    && email.is_none()
                    && !self.name.is_empty()
                    && self.name == folded_name(&p.name)
            }
        }
    }
}

/// Puts `people` in first-seen order and sets their `slot`: `order`
/// remembers everyone listed so far in this recording, grows at the end
/// only, and keeps someone's slot when they become a registered person.
pub fn stable_order(order: &mut Vec<DockSlot>, mut people: Vec<DockPerson>) -> Vec<DockPerson> {
    // Exact IDs claim their slots first, then e-mails, then names.
    let mut taken = BTreeSet::new();
    let mut found: Vec<Option<usize>> = vec![None; people.len()];
    for how in [Match::Id, Match::Email, Match::Name] {
        for (person, found) in people.iter().zip(found.iter_mut()) {
            if found.is_none() {
                *found = (0..order.len())
                    .find(|ix| !taken.contains(ix) && order[*ix].holds(person, how));
                taken.extend(*found);
            }
        }
    }
    for (person, found) in people.iter_mut().zip(found) {
        let ix = found.unwrap_or_else(|| {
            order.push(DockSlot::default());
            order.len() - 1
        });
        let slot = &mut order[ix];
        if slot.person_id.is_none() {
            slot.person_id = person.person_id.clone();
        }
        if slot.email.is_none() {
            slot.email = person.email.clone();
        }
        slot.name = folded_name(&person.name);
        person.slot = ix;
    }
    people.sort_by_key(|p| p.slot);
    people
}

/// What the dock names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DockTarget {
    #[default]
    SpeakingNow,
    /// An older turn chosen with *Who's this?*.
    Turn(String),
}

/// The turn being spoken: the one that started last.
pub fn speaking_now(turns: &[LiveTurn]) -> Option<&LiveTurn> {
    turns
        .iter()
        .enumerate()
        .max_by(|(ia, a), (ib, b)| a.start_s.total_cmp(&b.start_s).then(ia.cmp(ib)))
        .map(|(_, t)| t)
}

/// The turn the dock acts on, and whether it is an older turn than the one
/// being spoken. A retarget whose turn left the preview, or that became the
/// turn being spoken, is the turn being spoken.
pub fn target_turn<'a>(target: &DockTarget, turns: &'a [LiveTurn]) -> (Option<&'a LiveTurn>, bool) {
    let now = speaking_now(turns);
    match target {
        DockTarget::Turn(id) => match turns.iter().find(|t| t.turn_id == *id) {
            Some(turn) if now.is_some_and(|n| n.turn_id != turn.turn_id) => (Some(turn), true),
            _ => (now, false),
        },
        DockTarget::SpeakingNow => (now, false),
    }
}

/// The title and its accessible name use the same position, in digits and in words.
pub fn target_titles_in(
    locale: Locale,
    turn: Option<&LiveTurn>,
    retargeted: bool,
) -> (String, String) {
    match turn {
        Some(turn) if retargeted => {
            let title =
                |time: String| i18n::fmt_in(locale, Key::PanelDockTurnAt, &[("time", &time)]);
            (
                title(format_clock(turn.start_s)),
                title(spoken_position_in(locale, turn.start_s)),
            )
        }
        _ => {
            let title = i18n::t_in(locale, Key::PanelDockNow);
            (title.to_owned(), title.to_owned())
        }
    }
}

/// Why the chips cannot name the target now, when they can't.
pub fn blocked_key(turn: Option<&LiveTurn>, paused: bool, connected: bool) -> Option<Key> {
    if !connected {
        return Some(Key::PanelDockDisconnected);
    }
    match turn {
        None if paused => Some(Key::PanelDockPausedEmpty),
        None => Some(Key::PanelDockNoTurn),
        Some(turn) if turn.track == Track::Mic => Some(Key::PanelDockMicrophone),
        Some(_) => None,
    }
}

/// A chip's state in words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipState {
    /// The target turn's suggestion is this person.
    TapToConfirm,
    Named(usize),
    Suggested(usize),
    KnownVoice,
    NotHeard,
}

impl ChipState {
    pub fn words_in(self, locale: Locale) -> String {
        match self {
            ChipState::TapToConfirm => i18n::t_in(locale, Key::PanelDockTapToConfirm).to_owned(),
            ChipState::Named(n) => i18n::plural_in(locale, PluralKey::PanelDockNamed, n as u64),
            ChipState::Suggested(n) => {
                i18n::plural_in(locale, PluralKey::PanelDockSuggested, n as u64)
            }
            ChipState::KnownVoice => i18n::t_in(locale, Key::PanelDockKnownVoice).to_owned(),
            ChipState::NotHeard => i18n::t_in(locale, Key::PanelDockNotHeard).to_owned(),
        }
    }
}

pub(super) fn suggested_person(turn: &LiveTurn) -> Option<&LivePerson> {
    turn.suggestion
        .as_ref()
        .filter(|_| turn.status == LiveTurnStatus::Suggested)
        .map(|s| &s.person)
}

pub fn chip_state(person: &DockPerson, turns: &[LiveTurn], target: Option<&LiveTurn>) -> ChipState {
    if target
        .and_then(suggested_person)
        .is_some_and(|p| person.is(p))
    {
        return ChipState::TapToConfirm;
    }
    let named = turns
        .iter()
        .filter(|t| t.named.as_ref().is_some_and(|p| person.is(p)))
        .count();
    if named > 0 {
        return ChipState::Named(named);
    }
    let suggested = turns
        .iter()
        .filter(|t| suggested_person(t).is_some_and(|p| person.is(p)))
        .count();
    if suggested > 0 {
        ChipState::Suggested(suggested)
    } else if person.has_voice {
        ChipState::KnownVoice
    } else {
        ChipState::NotHeard
    }
}

/// One chip of the row.
#[derive(Clone, Debug, PartialEq)]
pub struct Chip {
    pub person: DockPerson,
    pub state: ChipState,
    /// "1"–"4" for the first [`DOCK_KEYS`] people of the recording; a key
    /// whose person left stays unused rather than moving to someone else.
    pub key: Option<usize>,
}

impl Chip {
    /// The accessible name: the full name, its sources, its state, what a
    /// tap does and its key when those controls are available.
    pub fn spoken_in(
        &self,
        locale: Locale,
        target: Option<&LiveTurn>,
        key: Option<usize>,
    ) -> String {
        let sources: Vec<&str> = self
            .person
            .sources
            .iter()
            .map(|s| s.words_in(locale))
            .collect();
        let mut text = format!(
            "{}, {}, {}",
            self.person.name,
            sources.join(", "),
            self.state.words_in(locale)
        );
        if let Some(turn) = target {
            let action = if self.state == ChipState::TapToConfirm {
                Key::PanelDockAcceptAt
            } else {
                Key::PanelDockNameAt
            };
            let time = spoken_position_in(locale, turn.start_s);
            text.push_str(". ");
            text.push_str(&i18n::fmt_in(locale, action, &[("time", &time)]));
        }
        if let Some(key) = key {
            text.push_str(". ");
            text.push_str(&i18n::fmt_in(
                locale,
                Key::PanelDockKey,
                &[("key", &(key + 1).to_string())],
            ));
        }
        text
    }
}

/// Only consecutive shortcuts can be shown as a range. A missing key stays unused.
pub(super) fn key_hint_in(locale: Locale, keys: &[usize]) -> Option<String> {
    let digits = match keys {
        [] => return None,
        [key] => {
            return Some(i18n::fmt_in(
                locale,
                Key::PanelDockKeyHint,
                &[("key", &key.to_string())],
            ));
        }
        [first, .., last] if last - first + 1 == keys.len() => format!("{first}–{last}"),
        _ => keys
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    };
    Some(i18n::fmt_in(
        locale,
        Key::PanelDockKeysHint,
        &[("keys", &digits)],
    ))
}

/// The chips in order, with their keys: a person's slot (see
/// [`stable_order`]), so a key never moves to someone else.
pub fn chips(people: Vec<DockPerson>, turns: &[LiveTurn], target: Option<&LiveTurn>) -> Vec<Chip> {
    people
        .into_iter()
        .map(|person| Chip {
            state: chip_state(&person, turns, target),
            key: (person.slot < DOCK_KEYS).then_some(person.slot),
            person,
        })
        .collect()
}

/// The chip a key press picks: `1`–`4` without modifiers.
pub fn key_index(key: &str, modified: bool) -> Option<usize> {
    if modified {
        return None;
    }
    let digit: usize = key.parse().ok()?;
    (1..=DOCK_KEYS).contains(&digit).then(|| digit - 1)
}

/// What tapping `person` does to `turn`: Confirm its suggestion when it is
/// that person, nothing when the turn already carries their name, else
/// Name.
pub fn tap(person: &DockPerson, turn: &LiveTurn) -> Option<(LiveAction, String)> {
    if person.ambiguous {
        return None;
    }
    if let Some(suggested) = suggested_person(turn).filter(|p| person.is(p)) {
        return Some((LiveAction::Confirm, suggested.person_id.clone()));
    }
    if turn.status == LiveTurnStatus::Named && turn.named.as_ref().is_some_and(|p| person.is(p)) {
        return None;
    }
    Some((LiveAction::Name, person.person_ref()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_ipc::live::LiveSuggestion;

    fn member(name: &str, email: Option<&str>) -> RosterMember {
        RosterMember {
            name: name.into(),
            email: email.map(Into::into),
            is_self: false,
        }
    }

    fn known(id: &str, name: &str, email: &str, voice: bool) -> KnownPerson {
        KnownPerson {
            id: id.into(),
            name: name.into(),
            folded: folded_name(name),
            emails: vec![email.into()],
            is_self: false,
            has_voice: voice,
            hue: 1,
        }
    }

    fn lp(id: &str, name: &str) -> LivePerson {
        LivePerson {
            person_id: id.into(),
            name: name.into(),
        }
    }

    fn turn(id: &str, start: f64, track: Track) -> LiveTurn {
        LiveTurn {
            session_id: "s".into(),
            turn_id: id.into(),
            revision: 1,
            epoch: 1,
            track,
            from_sample: 0,
            to_sample: 0,
            start_s: start,
            end_s: start + 3.0,
            text: "words".into(),
            words: Vec::new(),
            status: LiveTurnStatus::Voice,
            unresolved: None,
            voice: Some(3),
            suggestion: None,
            named: None,
            evidence: "e".into(),
        }
    }

    fn named(mut t: LiveTurn, p: LivePerson) -> LiveTurn {
        t.status = LiveTurnStatus::Named;
        t.named = Some(p);
        t
    }

    fn suggested(mut t: LiveTurn, p: LivePerson, source: SuggestionSource) -> LiveTurn {
        t.status = LiveTurnStatus::Suggested;
        t.suggestion = Some(LiveSuggestion {
            person: p,
            source,
            uncalibrated: false,
        });
        t
    }

    fn keys(people: &[DockPerson]) -> Vec<String> {
        people.iter().map(|p| p.key.clone()).collect()
    }

    fn names(people: &[DockPerson]) -> Vec<&str> {
        people.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn people_merge_call_calendar_confirmed_and_live_without_yourself() {
        let observed = [
            member("Iris Vale", None),
            RosterMember {
                name: "Me Myself".into(),
                email: None,
                is_self: true,
            },
        ];
        let expected = [
            member("iris vale", Some("iris@example.test")),
            member("Noor Haddad", Some("noor@example.test")),
        ];
        let known = KnownPeople::new(vec![
            known("p-iris", "Iris Vale", "iris@example.test", false),
            known("p-ben", "Ben Okafor", "ben@example.test", true),
            KnownPerson {
                is_self: true,
                ..known("p-me", "Owner", "me@example.test", true)
            },
        ]);
        let confirmed = [("p-me".to_owned(), "Owner".to_owned())];
        let turns = [
            named(
                turn("m", 5.0, Track::Mic),
                lp("p-unregistered-me", "Synthetic Me"),
            ),
            named(
                turn("t2", 20.0, Track::System),
                lp("p-tomas", "Tomás Reyes"),
            ),
            suggested(
                turn("t1", 10.0, Track::System),
                lp("p-ben", "Ben Okafor"),
                SuggestionSource::Library,
            ),
        ];
        let people = people(DockInputs {
            observed: &observed,
            expected: &expected,
            confirmed: &confirmed,
            turns: &turns,
            known: Some(&known),
        });
        assert_eq!(
            names(&people),
            ["Iris Vale", "Noor Haddad", "Tomás Reyes", "Ben Okafor"]
        );
        let iris = &people[0];
        assert_eq!(iris.person_id.as_deref(), Some("p-iris"));
        assert_eq!(
            iris.sources,
            BTreeSet::from([ChipSource::Call, ChipSource::Calendar])
        );
        // Unregistered: the name is what names them, never the e-mail.
        assert_eq!(people[1].person_ref().as_deref(), Some("Noor Haddad"));
        assert!(people[3].has_voice);
    }

    #[test]
    fn a_shared_address_matches_the_first_person_even_on_a_secondary_email() {
        let mut first = known("p-z", "Owner", "primary@example.test", true);
        first.emails.push("Shared@example.test".into());
        first.is_self = true;
        let directory = KnownPeople::new(vec![
            first,
            known("p-a", "Guest", "shared@example.test", false),
        ]);
        let shared = member("Guest", Some("SHARED@example.test"));
        assert_eq!(resolve(&shared, &directory).unwrap().id, "p-z");
        assert!(
            people(DockInputs {
                expected: &[shared],
                known: Some(&directory),
                ..Default::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn unmatched_email_requires_one_namesake_without_any_address() {
        let unlisted = |id| KnownPerson {
            emails: vec![],
            ..known(id, "Tomás Reyes", "", false)
        };
        let mut rows = vec![
            known("p-a", "Tomas Reyes", "a@example.test", false),
            known("p-c", "Other", "other@example.test", false),
            unlisted("p-b"),
        ];
        let directory = KnownPeople::new(rows.clone());
        let guest = member("TOMAS REYES", Some("new@example.test"));
        assert_eq!(resolve(&guest, &directory).unwrap().id, "p-b");
        assert!(resolve(&member("TOMAS REYES", Some("")), &directory).is_none());
        rows.push(unlisted("p-d"));
        assert!(resolve(&guest, &KnownPeople::new(rows)).is_none());
    }

    #[test]
    fn an_ambiguous_name_stays_unresolved() {
        let known = KnownPeople::new(vec![
            known("p-1", "Sam Lee", "a@example.test", false),
            known("p-2", "Sam Lee", "b@example.test", false),
        ]);
        let observed = [member("Sam Lee", None)];
        let people = people(DockInputs {
            observed: &observed,
            known: Some(&known),
            ..Default::default()
        });
        assert_eq!(people[0].person_id, None);
        // Which Sam? A chip can't tell; Someone new… can.
        assert!(people[0].ambiguous);
        assert_eq!(people[0].person_ref(), None);
        assert_eq!(tap(&people[0], &turn("t", 1.0, Track::System)), None);
    }

    #[test]
    fn a_roster_name_named_live_is_one_chip() {
        let observed = [member("Noor Haddad", None)];
        let turns = [named(
            turn("t1", 1.0, Track::System),
            lp("p-new", "Noor Haddad"),
        )];
        let people = people(DockInputs {
            observed: &observed,
            turns: &turns,
            ..Default::default()
        });
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].person_id.as_deref(), Some("p-new"));
    }

    #[test]
    fn order_is_first_seen_for_the_whole_recording() {
        let p = |name: &str| DockPerson {
            key: folded_name(name),
            name: name.into(),
            person_id: None,
            email: None,
            sources: BTreeSet::new(),
            has_voice: false,
            hue: None,
            ambiguous: false,
            slot: 0,
        };
        let mut order = Vec::new();
        let first = stable_order(&mut order, vec![p("Iris"), p("Noor")]);
        assert_eq!(names(&first), ["Iris", "Noor"]);
        // A new source listing someone earlier never moves the others.
        let second = stable_order(&mut order, vec![p("Ben"), p("Noor"), p("Iris")]);
        assert_eq!(names(&second), ["Iris", "Noor", "Ben"]);
        // Someone who leaves and comes back keeps their place.
        let third = stable_order(&mut order, vec![p("Ben"), p("Iris")]);
        assert_eq!(names(&third), ["Iris", "Ben"]);
        let fourth = stable_order(&mut order, vec![p("Ben"), p("Noor"), p("Iris")]);
        assert_eq!(names(&fourth), ["Iris", "Noor", "Ben"]);
        // Noor becomes a registered person: same slot, same key.
        let noor = DockPerson {
            person_id: Some("p-noor".into()),
            ..p("Noor")
        };
        let fifth = stable_order(&mut order, vec![p("Ben"), noor, p("Iris")]);
        let slots: Vec<_> = fifth.iter().map(|p| (p.name.as_str(), p.slot)).collect();
        assert_eq!(slots, [("Iris", 0), ("Noor", 1), ("Ben", 2)]);
    }

    #[test]
    fn an_invitee_keeps_their_slot_when_their_e_mail_resolves() {
        let expected = [
            member("Noor Haddad", Some("noor@example.test")),
            member("Ben Okafor", None),
        ];
        let mut order = Vec::new();
        let before = stable_order(
            &mut order,
            people(DockInputs {
                expected: &expected,
                ..Default::default()
            }),
        );
        assert_eq!(before[0].person_id, None);
        // The people list arrives: Noor is registered under that e-mail.
        let known = KnownPeople::new(vec![known(
            "p-noor",
            "Noor Haddad",
            "noor@example.test",
            false,
        )]);
        let after = stable_order(
            &mut order,
            people(DockInputs {
                expected: &expected,
                known: Some(&known),
                ..Default::default()
            }),
        );
        assert_eq!(after[0].person_id.as_deref(), Some("p-noor"));
        let slots: Vec<_> = after.iter().map(|p| p.slot).collect();
        assert_eq!(slots, [0, 1]);
        assert_eq!(order.len(), 2);
    }

    #[test]
    fn chip_states_in_words() {
        let iris = lp("p-iris", "Iris Vale");
        let tomas = lp("p-tomas", "Tomás Reyes");
        let turns = [
            named(turn("a", 1.0, Track::System), iris.clone()),
            named(turn("b", 2.0, Track::System), iris.clone()),
            named(turn("c", 3.0, Track::System), iris.clone()),
            suggested(
                turn("d", 4.0, Track::System),
                tomas.clone(),
                SuggestionSource::Library,
            ),
            suggested(
                turn("e", 5.0, Track::System),
                tomas.clone(),
                SuggestionSource::Session,
            ),
        ];
        let known = KnownPeople::new(vec![
            known("p-iris", "Iris Vale", "i@example.test", false),
            known("p-ben", "Ben Okafor", "b@example.test", true),
        ]);
        let observed = [
            member("Iris Vale", None),
            member("Noor Haddad", None),
            member("Ben Okafor", None),
        ];
        let people = people(DockInputs {
            observed: &observed,
            turns: &turns,
            known: Some(&known),
            ..Default::default()
        });
        // No target: plain counts.
        let people = stable_order(&mut Vec::new(), people);
        let chips_without_target = chips(people.clone(), &turns, None);
        let names_and_states: Vec<_> = chips_without_target
            .iter()
            .map(|chip| (chip.person.first_name(), chip.state))
            .collect();
        assert_eq!(
            names_and_states,
            [
                ("Iris", ChipState::Named(3)),
                ("Noor", ChipState::NotHeard),
                ("Ben", ChipState::KnownVoice),
                ("Tomás", ChipState::Suggested(2)),
            ]
        );
        // The turn being spoken suggests Tomás: his chip asks to confirm.
        let chips = chips(people, &turns, speaking_now(&turns));
        assert_eq!(chips[3].state, ChipState::TapToConfirm);
        assert_eq!(chips[3].person.first_name(), "Tomás");
        assert_eq!(chips[3].state.words_in(Locale::EnUs), "tap to accept");
        assert_eq!(
            chips[3].spoken_in(Locale::EnUs, speaking_now(&turns), chips[3].key),
            "Tomás Reyes, voice suggested, tap to accept. Accepts the suggestion on the turn at 5 seconds. Key 4"
        );
        assert_eq!(
            chips[3].spoken_in(Locale::PtBr, speaking_now(&turns), chips[3].key),
            "Tomás Reyes, sugestão de voz, toque para aceitar. Aceita a sugestão para a fala em 5 segundos. Tecla 4"
        );
        assert_eq!(
            chips[3].spoken_in(Locale::FrFr, speaking_now(&turns), chips[3].key),
            "Tomás Reyes, voix suggérée, toucher pour accepter. Accepte la suggestion pour l’intervention à 5 secondes. Touche 4"
        );
    }

    #[test]
    fn localized_chips_preserve_literal_names_and_describe_the_supplied_action() {
        let observed = [member("Me", None), member("Speaker {key}", None)];
        let people = people(DockInputs {
            observed: &observed,
            ..Default::default()
        });
        let target = turn("t", 61.0, Track::System);
        let chips = chips(people, &[], Some(&target));
        assert_eq!(
            chips[0].spoken_in(Locale::PtBr, None, None),
            "Me, na lista da chamada, voz ainda não ouvida"
        );
        assert_eq!(
            chips[1].spoken_in(Locale::FrFr, Some(&target), None),
            "Speaker {key}, dans la liste des participants, voix pas encore entendue. Identifie la personne qui parle à 1 minute 1 seconde"
        );
        assert_eq!(chips[0].person.person_ref().as_deref(), Some("Me"));
        assert_eq!(
            chips[1].person.person_ref().as_deref(),
            Some("Speaker {key}")
        );
    }

    #[test]
    fn chip_counts_and_shortcut_hints_follow_the_locale() {
        assert_eq!(ChipState::Named(1).words_in(Locale::EnUs), "named · 1 turn");
        assert_eq!(
            ChipState::Named(2).words_in(Locale::PtBr),
            "nome atribuído · 2 falas"
        );
        assert_eq!(
            ChipState::Suggested(0).words_in(Locale::FrFr),
            "nom suggéré · 0 intervention"
        );
        assert_eq!(
            ChipState::Suggested(1234).words_in(Locale::PtBr),
            "nome sugerido · 1.234 falas"
        );
        assert_eq!(key_hint_in(Locale::FrFr, &[]), None);
        assert_eq!(
            key_hint_in(Locale::FrFr, &[2]).as_deref(),
            Some("La touche 2 attribue un nom à l’intervention en cours")
        );
        assert_eq!(
            key_hint_in(Locale::EnUs, &[2, 3, 4]).as_deref(),
            Some("2–4 name the line being spoken")
        );
        assert_eq!(
            key_hint_in(Locale::PtBr, &[1, 3]).as_deref(),
            Some("As teclas 1, 3 atribuem um nome à fala atual")
        );
    }

    #[test]
    fn only_the_first_four_have_keys() {
        let observed: Vec<_> = ["A a", "B b", "C c", "D d", "E e"]
            .iter()
            .map(|n| member(n, None))
            .collect();
        let people = people(DockInputs {
            observed: &observed,
            ..Default::default()
        });
        let mut order = Vec::new();
        let listed = stable_order(&mut order, people.clone());
        let first = chips(listed, &[], None);
        let shortcuts: Vec<_> = first.iter().map(|c| c.key).collect();
        assert_eq!(shortcuts, [Some(0), Some(1), Some(2), Some(3), None]);
        // B leaves the call: 2 stays unused, nobody else takes it.
        let without_b: Vec<_> = people.into_iter().filter(|p| p.name != "B b").collect();
        let listed = stable_order(&mut order, without_b);
        let shortcuts: Vec<_> = chips(listed, &[], None).iter().map(|c| c.key).collect();
        assert_eq!(shortcuts, [Some(0), Some(2), Some(3), None]);
    }

    #[test]
    fn an_unregistered_email_only_invitee_is_not_listed() {
        let expected = [member("noor@example.test", Some("noor@example.test"))];
        let known = KnownPeople::new(vec![known(
            "p-ben",
            "Ben Okafor",
            "ben@example.test",
            false,
        )]);
        let registered = [member("ben@example.test", Some("ben@example.test"))];
        let people = people(DockInputs {
            expected: &expected,
            observed: &registered,
            known: Some(&known),
            ..Default::default()
        });
        assert_eq!(names(&people), ["Ben Okafor"]);
        assert_eq!(people[0].person_ref().as_deref(), Some("p-ben"));
    }

    #[test]
    fn namesakes_stay_apart_with_their_own_keys() {
        let known = KnownPeople::new(vec![
            known("p-1", "Sam Lee", "a@example.test", false),
            known("p-2", "Sam Lee", "b@example.test", false),
        ]);
        let observed = [
            member("Sam Lee", Some("a@example.test")),
            member("Sam Lee", Some("b@example.test")),
            member("Kai Moe", Some("k1@example.test")),
            member("Kai Moe", Some("k2@example.test")),
        ];
        let people = people(DockInputs {
            observed: &observed,
            known: Some(&known),
            ..Default::default()
        });
        assert_eq!(
            keys(&people),
            ["p-1", "p-2", "k1@example.test", "k2@example.test"]
        );
        assert_eq!(people[1].person_ref().as_deref(), Some("p-2"));
        // Two unregistered Kais: neither chip can name one of them.
        assert!(people[2].ambiguous && people[3].ambiguous);
        assert_eq!(people[2].person_ref(), None);
        let slots: Vec<_> = stable_order(&mut Vec::new(), people)
            .iter()
            .map(|p| p.slot)
            .collect();
        assert_eq!(slots, [0, 1, 2, 3]);
    }

    #[test]
    fn an_unlisted_registered_namesake_makes_a_name_ambiguous() {
        // Only the invitee with e-mail b is in the call; the name alone
        // would name the registered Sam (a).
        let known = KnownPeople::new(vec![known("p-1", "Sam Lee", "a@example.test", false)]);
        let observed = [member("Sam Lee", Some("b@example.test"))];
        let people = people(DockInputs {
            observed: &observed,
            known: Some(&known),
            ..Default::default()
        });
        assert_eq!(people[0].person_id, None);
        assert!(people[0].ambiguous);
        // Even when the turn suggests the registered namesake, no key or
        // tap confirms or names through this chip.
        let sugg = suggested(
            turn("t", 1.0, Track::System),
            lp("p-1", "Sam Lee"),
            SuggestionSource::Session,
        );
        assert_eq!(tap(&people[0], &sugg), None);
    }

    #[test]
    fn a_registered_namesakes_voice_is_not_the_guests_chip() {
        // The guest Sam (b) is in the call; the library suggests the
        // registered Sam (a) on a turn.
        let known = KnownPeople::new(vec![known("p-1", "Sam Lee", "a@example.test", true)]);
        let observed = [member("Sam Lee", Some("b@example.test"))];
        let turns = [suggested(
            turn("t", 1.0, Track::System),
            lp("p-1", "Sam Lee"),
            SuggestionSource::Library,
        )];
        let people = people(DockInputs {
            observed: &observed,
            turns: &turns,
            known: Some(&known),
            ..Default::default()
        });
        assert_eq!(people.len(), 2);
        assert_eq!(people[0].person_id, None);
        assert_eq!(people[0].email.as_deref(), Some("b@example.test"));
        assert_eq!(tap(&people[0], &turns[0]), None);
        assert_eq!(people[1].person_id.as_deref(), Some("p-1"));
        assert_eq!(
            tap(&people[1], &turns[0]),
            Some((LiveAction::Confirm, "p-1".into()))
        );
        // Nor does the guest's chip show it, suggested, targeted or named.
        let state =
            |chip: usize, turns: &[LiveTurn], target| chip_state(&people[chip], turns, target);
        assert_eq!(state(0, &turns, None), ChipState::NotHeard);
        assert_eq!(state(1, &turns, None), ChipState::Suggested(1));
        assert_eq!(state(0, &turns, Some(&turns[0])), ChipState::NotHeard);
        assert_eq!(state(1, &turns, Some(&turns[0])), ChipState::TapToConfirm);
        let turns = [named(turn("n", 5.0, Track::System), lp("p-1", "Sam Lee"))];
        assert_eq!(state(0, &turns, None), ChipState::NotHeard);
        assert_eq!(state(1, &turns, None), ChipState::Named(1));
    }

    #[test]
    fn a_chip_that_comes_to_mean_someone_else_is_another_button() {
        let observed = [member("Sam Lee", None)];
        let as_of = |id: &str| {
            let turns = [named(turn("t", 1.0, Track::System), lp(id, "Sam Lee"))];
            people(DockInputs {
                observed: &observed,
                turns: &turns,
                ..Default::default()
            })[0]
                .identity()
        };
        assert_ne!(as_of("p-a"), as_of("p-b"));
    }

    #[test]
    fn an_exact_id_keeps_its_slot_before_a_name_takes_it() {
        let p = |id: Option<&str>, email: Option<&str>| DockPerson {
            key: "sam lee".into(),
            name: "Sam Lee".into(),
            person_id: id.map(Into::into),
            email: email.map(Into::into),
            sources: BTreeSet::new(),
            has_voice: false,
            hue: None,
            ambiguous: false,
            slot: 0,
        };
        let mut order = Vec::new();
        stable_order(
            &mut order,
            vec![
                p(None, Some("a@example.test")),
                p(Some("p-b"), Some("b@example.test")),
            ],
        );
        // Only the confirmed p-b remains, without an e-mail: slot 2 (key 2).
        let later = stable_order(&mut order, vec![p(Some("p-b"), None)]);
        assert_eq!(later[0].slot, 1);
    }

    #[test]
    fn a_namesake_with_another_e_mail_is_not_the_registered_one() {
        let known = KnownPeople::new(vec![known("p-1", "Sam Lee", "a@example.test", false)]);
        let observed = [
            member("Sam Lee", Some("a@example.test")),
            member("Sam Lee", Some("b@example.test")),
        ];
        let people = people(DockInputs {
            observed: &observed,
            known: Some(&known),
            ..Default::default()
        });
        assert_eq!(people.len(), 2);
        assert_eq!(people[0].person_id.as_deref(), Some("p-1"));
        assert_eq!(people[1].person_id, None);
        assert!(people[1].ambiguous);
    }

    #[test]
    fn a_guests_e_mail_never_goes_to_a_namesake_listed_first() {
        let known = KnownPeople::new(vec![known("p-1", "Sam Lee", "a@example.test", false)]);
        let observed = [member("Sam Lee", None)];
        let listed = |email: &str| {
            people(DockInputs {
                observed: &observed,
                expected: &[member("Sam Lee", Some(email))],
                known: Some(&known),
                ..Default::default()
            })
        };
        let guest = listed("b@example.test");
        assert_eq!(keys(&guest), ["p-1", "b@example.test"]);
        assert_eq!(guest[0].email, None);
        assert_eq!(guest[1].person_ref(), None);
        assert_eq!(keys(&listed("A@example.test")), ["p-1"]);
    }

    #[test]
    fn keys_one_to_four_without_modifiers() {
        assert_eq!(key_index("1", false), Some(0));
        assert_eq!(key_index("4", false), Some(3));
        assert_eq!(key_index("5", false), None);
        assert_eq!(key_index("0", false), None);
        assert_eq!(key_index("1", true), None);
        assert_eq!(key_index("n", false), None);
    }

    #[test]
    fn speaking_now_is_the_latest_turn_by_time() {
        // Published out of time order (two tracks).
        let turns = [
            turn("late", 30.0, Track::System),
            turn("early", 10.0, Track::Mic),
        ];
        assert_eq!(speaking_now(&turns).unwrap().turn_id, "late");
        assert!(speaking_now(&[]).is_none());
    }

    #[test]
    fn retargeting_and_back() {
        let turns = [
            turn("old", 721.0, Track::System),
            turn("now", 760.0, Track::System),
        ];
        let (t, older) = target_turn(&DockTarget::Turn("old".into()), &turns);
        assert_eq!((t.unwrap().turn_id.as_str(), older), ("old", true));
        assert_eq!(
            target_titles_in(Locale::EnUs, t, older).0,
            "Naming the turn at 12:01"
        );
        let (shown, spoken) = target_titles_in(Locale::FrFr, t, older);
        assert_eq!(shown, "Identification de la personne qui parle à 12:01");
        assert_eq!(
            spoken,
            "Identification de la personne qui parle à 12 minutes 1 seconde"
        );
        let (t, older) = target_turn(&DockTarget::SpeakingNow, &turns);
        assert_eq!((t.unwrap().turn_id.as_str(), older), ("now", false));
        assert_eq!(target_titles_in(Locale::EnUs, t, older).0, "Speaking now");
        assert_eq!(
            target_titles_in(Locale::PtBr, t, older).1,
            "Quem está falando"
        );
        // A turn that left the preview, or is the one being spoken, is
        // just the turn being spoken.
        let (t, older) = target_turn(&DockTarget::Turn("gone".into()), &turns);
        assert_eq!((t.unwrap().turn_id.as_str(), older), ("now", false));
        let (_, older) = target_turn(&DockTarget::Turn("now".into()), &turns);
        assert!(!older);
    }

    #[test]
    fn blocked_reasons() {
        let mic = turn("m", 1.0, Track::Mic);
        let other = turn("o", 1.0, Track::System);
        assert_eq!(blocked_key(Some(&other), false, true), None);
        assert_eq!(
            blocked_key(Some(&mic), false, true),
            Some(Key::PanelDockMicrophone)
        );
        assert_eq!(
            blocked_key(None, true, true),
            Some(Key::PanelDockPausedEmpty)
        );
        assert_eq!(blocked_key(None, false, true), Some(Key::PanelDockNoTurn));
        assert_eq!(
            blocked_key(Some(&other), false, false),
            Some(Key::PanelDockDisconnected)
        );
    }

    #[test]
    fn tap_names_confirms_or_does_nothing() {
        let person = |id: Option<&str>, name: &str| DockPerson {
            key: folded_name(name),
            name: name.into(),
            person_id: id.map(Into::into),
            email: None,
            sources: BTreeSet::new(),
            has_voice: false,
            hue: None,
            ambiguous: false,
            slot: 0,
        };
        let tomas = person(Some("p-tomas"), "Tomás Reyes");
        let noor = person(None, "Noor Haddad");
        let sugg = suggested(
            turn("t", 1.0, Track::System),
            lp("p-tomas", "Tomás Reyes"),
            SuggestionSource::Library,
        );
        assert_eq!(
            tap(&tomas, &sugg),
            Some((LiveAction::Confirm, "p-tomas".into()))
        );
        // Someone else on a suggested turn: name them (never a reject).
        assert_eq!(
            tap(&noor, &sugg),
            Some((LiveAction::Name, "Noor Haddad".into()))
        );
        let done = named(turn("t", 1.0, Track::System), lp("p-tomas", "Tomás Reyes"));
        assert_eq!(tap(&tomas, &done), None);
        assert_eq!(
            tap(&noor, &done),
            Some((LiveAction::Name, "Noor Haddad".into()))
        );
    }

    #[test]
    fn first_names() {
        assert_eq!(first_name("Tomás Reyes"), "Tomás");
        assert_eq!(first_name("noor@example.test"), "noor");
        assert_eq!(first_name("  Iris "), "Iris");
    }

    #[test]
    fn ambiguity_handles_accents_namesakes_known_contacts_and_empty_names() {
        let known_list =
            KnownPeople::new(vec![known("p-ana", "Ana Silva", "ana@known.test", false)]);
        let observed = [
            // Accent/case namesakes with distinct emails stay separate and ambiguous.
            member("Tomás Reyes", Some("tomas1@example.test")),
            member("Tomas reyes", Some("tomas2@example.test")),
            // Same name as a known contact with a different email: unregistered & ambiguous.
            member("Ana Silva", Some("ana@other.test")),
            // Registered known contact matched by email: never ambiguous.
            member("Ana Silva", Some("ana@known.test")),
            // Distinct unregistered attendee: unambiguous.
            member("Noor Haddad", Some("noor@example.test")),
            // Punctuation-only names have non-empty raw text but fold to empty and are never ambiguous.
            member("---", Some("blank1@example.test")),
            member("...", Some("blank2@example.test")),
        ];
        let got = people(DockInputs {
            observed: &observed,
            known: Some(&known_list),
            ..Default::default()
        });
        let by_email = |email: &str| {
            got.iter()
                .find(|p| p.email.as_deref() == Some(email))
                .unwrap()
        };
        assert!(by_email("tomas1@example.test").ambiguous);
        assert!(by_email("tomas2@example.test").ambiguous);
        assert!(by_email("ana@other.test").ambiguous);
        assert!(by_email("ana@other.test").person_id.is_none());
        assert!(!by_email("ana@known.test").ambiguous);
        assert_eq!(
            by_email("ana@known.test").person_id.as_deref(),
            Some("p-ana")
        );
        assert!(!by_email("noor@example.test").ambiguous);
        assert!(!by_email("blank1@example.test").ambiguous);
        assert!(!by_email("blank2@example.test").ambiguous);

        // Large distinct unregistered calendar roster preserves order with zero ambiguity.
        let large: Vec<_> = (0..100)
            .map(|i| member(&format!("Guest {i}"), Some(&format!("g{i}@example.test"))))
            .collect();
        let resolved = people(DockInputs {
            observed: &large,
            known: Some(&known_list),
            ..Default::default()
        });
        assert_eq!(resolved.len(), 100);
        assert!(resolved.iter().all(|p| !p.ambiguous));
    }
}
