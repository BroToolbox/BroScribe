//! Bounded library reads and display data for Today.

use std::collections::{BTreeMap, HashMap};

use broscribe_core::config::Config;
use broscribe_core::index::{
    ActionItem, CursorRequest, Index, IndexDatabase, MeetingHit, SearchQuery,
};
use broscribe_core::render::PeopleLookup;
use broscribe_core::schema::{Meeting, Person};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, fold, ops};
use broscribe_integrations::calendar::Attendee;

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::ui::format::voice_words_in;
use crate::views::actions::data::meeting_title;
use crate::views::meeting::{PersonLabel, summary_line_in};
use crate::views::review::ReviewNames;

pub(super) const RECENT_LIMIT: usize = 6;
pub(super) const NEEDS_LIMIT: usize = 4;
const PREVIEW_CHARS: usize = 220;
const ACTION_PREVIEW_LIMIT: usize = 5;

#[derive(Default)]
pub(super) struct LibraryRows {
    pub recent: Vec<Recent>,
    pub missing_summaries_today: usize,
    pub speakers_to_check: usize,
    pub recorded_today: bool,
    pub actions: ActionPreview,
    pub action_error: bool,
    pub review: Vec<ReviewNeed>,
    pub names: ReviewNames,
    /// Whose each e-mail address is. One in several profiles is nobody's.
    pub addresses: HashMap<String, Invitee>,
}

#[derive(Default)]
pub(super) struct ActionPreview {
    pub items: Vec<ActionItem>,
    pub total: usize,
    pub today: Vec<ActionItem>,
    pub due_count: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum IndexProblem {
    Missing,
    NeedsRepair,
    Unreadable,
}

impl IndexProblem {
    fn unreadable(error: Error) -> Self {
        tracing::warn!(code = error.code(), "reading the Today library index");
        Self::Unreadable
    }
}

pub(super) struct Recent {
    pub hit: MeetingHit,
    pub preview: Option<Preview>,
    pub recording_session: Option<String>,
    pub calendar_occurrence: Option<String>,
}

pub(super) enum Preview {
    Summary(HashMap<Locale, String>),
    Transcript(String),
}

impl Preview {
    fn read(meeting: &Meeting, people: &PeopleLookup) -> Option<Self> {
        if let Some(enrichment) = &meeting.enrichment
            && let Some(first) = enrichment
                .summary
                .lines()
                .find(|line| !line.trim().is_empty())
        {
            // Cache at most six short excerpts per language. Never retain the
            // meeting or people directory just to relabel speaker references.
            let lines = Locale::ALL.map(|locale| {
                let text = summary_line_in(locale, meeting, people, enrichment, first);
                (locale, preview(&text))
            });
            return Some(Self::Summary(HashMap::from(lines)));
        }
        meeting
            .segments
            .iter()
            .find(|line| !line.text.trim().is_empty())
            .map(|line| Self::Transcript(preview(&line.text)))
    }

    pub fn text_in(&self, locale: Locale) -> String {
        let (key, text) = match self {
            Self::Summary(lines) => (Key::TodayRecentSummary, &lines[&locale]),
            Self::Transcript(text) => (Key::LibraryRowQuote, text),
        };
        i18n::fmt_in(locale, key, &[("text", text)])
    }
}

pub(super) enum ReviewNeed {
    Suggestion {
        id: MeetingId,
        title: Option<String>,
        name: PersonLabel,
    },
    Speakers {
        id: MeetingId,
        title: Option<String>,
        count: usize,
    },
    Conflicts(usize),
    Live,
    Identity {
        name: PersonLabel,
        meetings: usize,
        samples: usize,
    },
    Duplicates {
        names: [PersonLabel; 2],
        meetings: usize,
    },
}

pub(super) enum ReviewDestination {
    Identify(MeetingId),
    Review,
    Duplicates,
}

impl ReviewNeed {
    pub fn display_in(&self, locale: Locale) -> (String, Option<String>, ReviewDestination) {
        use ReviewDestination::{Duplicates, Identify, Review};
        let count = |key, n: usize| i18n::plural_in(locale, key, n as u64);
        let meetings = |n| count(PluralKey::LibraryListMeetingCount, n);
        match self {
            Self::Suggestion { id, title, name } => (
                match name {
                    PersonLabel::Me => i18n::t_in(locale, Key::ReviewIsSelf).to_owned(),
                    PersonLabel::Name(name) => {
                        i18n::fmt_in(locale, Key::ReviewIsName, &[("name", name)])
                    }
                },
                Some(meeting_title(title.as_deref(), locale).to_owned()),
                Identify(id.clone()),
            ),
            Self::Speakers {
                id,
                title,
                count: n,
            } => (
                count(PluralKey::LibraryListSpeakersToCheck, *n),
                Some(meeting_title(title.as_deref(), locale).to_owned()),
                Identify(id.clone()),
            ),
            Self::Conflicts(n) => (count(PluralKey::TodayNeedsConflicts, *n), None, Review),
            Self::Live => (
                i18n::t_in(locale, Key::TodayNeedsLive).to_owned(),
                None,
                Review,
            ),
            Self::Identity {
                name,
                meetings: m,
                samples: s,
            } => {
                let samples = |n| count(PluralKey::ForgetSamples, n);
                let detail = match (*m, *s) {
                    (m, 0) => meetings(m),
                    (0, s) => samples(s),
                    (m, s) => format!("{} · {}", meetings(m), samples(s)),
                };
                let label = match name {
                    PersonLabel::Me => i18n::t_in(locale, Key::ReviewMyProfile),
                    PersonLabel::Name(name) => name,
                };
                (
                    i18n::fmt_in(locale, Key::TodayNeedsIdentity, &[("name", label)]),
                    Some(detail),
                    Review,
                )
            }
            Self::Duplicates {
                names: [first, second],
                meetings: n,
            } => (
                i18n::fmt_in(
                    locale,
                    Key::TodayNeedsDuplicates,
                    &[
                        ("first", first.text_in(locale)),
                        ("second", second.text_in(locale)),
                    ],
                ),
                Some(meetings(*n)),
                Duplicates,
            ),
        }
    }
}

impl LibraryRows {
    pub fn read(
        lib: &Library,
        config: &Config,
        include_review: bool,
        locale: Locale,
    ) -> std::result::Result<Self, IndexProblem> {
        let health = Index::health_for(lib).map_err(IndexProblem::unreadable)?;
        if health.database == IndexDatabase::Missing {
            return Err(IndexProblem::Missing);
        }
        if !health.meetings_and_people_current() {
            return Err(IndexProblem::NeedsRepair);
        }
        if health.database == IndexDatabase::NotNeeded {
            return Ok(Self::default());
        }
        // An interrupted manual write can be repaired on this read. If it
        // can't, leave recent meetings and review work available.
        let opened = Index::open_for_actions(lib);
        // One read of the profiles says who "Me" is and names people below.
        let profiles = lib.list_people();
        let (index, actions) = match opened {
            Ok(index) => {
                let index = index.with_voice_words(voice_words_in(locale));
                let actions = profiles.as_ref().ok().and_then(|people| {
                    let read = || read_actions(&index, people);
                    index.read_snapshot_without_vectors(read).ok()
                });
                (index, actions)
            }
            Err(_) => (
                Index::open_unmigrated(lib.root()).map_err(IndexProblem::unreadable)?,
                None,
            ),
        };
        let index = index.with_review_config(config);
        let day = crate::views::library::LibraryFilters {
            date: Some(crate::views::library::DateFilter::Today),
            ..Default::default()
        }
        .query();
        let missing_summaries_today = match (day.since, day.until) {
            (Some(start), Some(end)) => index
                .count_meetings_without_summary_between(start, end)
                .map_err(IndexProblem::unreadable)?,
            _ => 0,
        };
        // The entire local date is displayed. Prepare the naming queue just
        // once for that date instead of once for every 64 meetings.
        let mut today = index
            .search_meetings(&day)
            .map_err(IndexProblem::unreadable)?;
        today.retain(|hit| hit.provisional_session_id.is_none());
        let recorded_today = !today.is_empty();
        let hits = if recorded_today {
            today
        } else {
            recent_hits(&index).map_err(IndexProblem::unreadable)?
        };
        let profiles = profiles.unwrap_or_default();
        let names = ReviewNames {
            unnamed_self: profiles
                .iter()
                .find(|p| p.is_self && p.name.trim().is_empty())
                .map(|p| p.id.clone()),
        };
        let mut addresses = HashMap::new();
        for person in &profiles {
            let who = match person.is_self {
                true => Invitee::Me,
                false => Invitee::Known(person.id.clone()),
            };
            for email in &person.emails {
                let owner = addresses.entry(fold(email)).or_insert(who.clone());
                if *owner != who {
                    *owner = Invitee::Unknown;
                }
            }
        }
        let people = PeopleLookup::new(profiles);
        // Resolve every card from one folder scan. A missing or unreadable
        // meeting still gets its indexed row, just without a preview.
        let lookup = (!hits.is_empty())
            .then(|| lib.meeting_lookup_tolerant().ok())
            .flatten();
        let recent = hits
            .into_iter()
            .map(|hit| {
                let loaded = lookup
                    .as_ref()
                    .and_then(|lookup| lookup.load_without_words(&hit.meeting_id).ok());
                let recording_session = loaded
                    .as_ref()
                    .and_then(broscribe_core::lifecycle::recording_session)
                    .map(str::to_owned);
                let preview = loaded
                    .as_ref()
                    .and_then(|meeting| Preview::read(meeting, &people));
                Recent {
                    hit,
                    preview,
                    recording_session,
                    calendar_occurrence: loaded.and_then(|m| m.calendar_occurrence),
                }
            })
            .collect();
        let action_error = actions.is_none();
        let (review, speakers_to_check) = if include_review {
            ops::review_work(lib, config)
                .map(|work| {
                    let count = work
                        .queue
                        .entries
                        .iter()
                        .filter(|entry| entry.needs_name())
                        .count();
                    (review_needs(work, &names), count)
                })
                .unwrap_or_default()
        } else {
            Default::default()
        };
        Ok(Self {
            recent,
            recorded_today,
            speakers_to_check,
            missing_summaries_today,
            actions: actions.unwrap_or_default(),
            action_error,
            review,
            names,
            addresses,
        })
    }

    /// Only the guest's address counts: the agent's match may rest on a name alone.
    pub fn invitee(rows: Option<&Self>, invitee: &Attendee) -> Invitee {
        if invitee.is_self {
            return Invitee::Me;
        }
        let known = rows.zip(invitee.email.as_deref());
        let known = known
            .map(|(rows, email)| (rows, fold(email)))
            .filter(|key| !key.1.is_empty());
        let known = known.and_then(|(rows, address)| rows.addresses.get(&address).cloned());
        known.unwrap_or(Invitee::Unknown)
    }
}

fn recent_hits(index: &Index) -> Result<Vec<MeetingHit>> {
    let query = SearchQuery::default();
    let mut request = CursorRequest::first(RECENT_LIMIT);
    let mut hits = Vec::with_capacity(RECENT_LIMIT);
    loop {
        let page = index.search_meetings_page(&query, &request)?;
        hits.extend(
            page.items
                .into_iter()
                .filter(|hit| hit.provisional_session_id.is_none())
                .take(RECENT_LIMIT - hits.len()),
        );
        match page.next_cursor {
            Some(cursor) if hits.len() < RECENT_LIMIT => {
                request = CursorRequest::after(cursor, RECENT_LIMIT);
            }
            _ => return Ok(hits),
        }
    }
}

fn preview(text: &str) -> String {
    let text = text.trim();
    text.char_indices().nth(PREVIEW_CHARS).map_or_else(
        || text.to_owned(),
        |(byte, _)| format!("{}…", text[..byte].trim_end()),
    )
}

fn read_actions(index: &Index, people: &[Person]) -> Result<ActionPreview> {
    let day = chrono::Local::now().date_naive();
    let today = index.open_actions_due_between(day, day)?;
    let (total, items) = match people.iter().find(|person| person.is_self) {
        Some(me) => index.open_action_preview(me.id.clone(), ACTION_PREVIEW_LIMIT)?,
        None => (0, Vec::new()),
    };
    Ok(ActionPreview {
        total,
        items,
        due_count: today.len(),
        today,
    })
}

/// Who an invitee is to the open library.
#[derive(Clone, PartialEq)]
pub(super) enum Invitee {
    Me,
    Known(PersonId),
    Unknown,
}

fn review_needs(work: ops::ReviewWork, names: &ReviewNames) -> Vec<ReviewNeed> {
    let mut rows = Vec::new();
    let mut conflicts = 0;
    let mut voices = BTreeMap::<MeetingId, (&Option<String>, usize)>::new();
    for entry in &work.queue.entries {
        if !entry.is_actionable() {
            continue;
        }
        let item = &entry.item;
        if entry.identity_conflict.is_some() {
            conflicts += 1;
        } else if rows.is_empty()
            && let (Some(id), Some(name)) = (&item.suggested_person_id, &item.suggested_name)
        {
            rows.push(ReviewNeed::Suggestion {
                id: item.meeting_id.clone(),
                title: item.meeting_title.clone(),
                name: names.label(id, name),
            });
        }
        if entry.needs_name() {
            voices
                .entry(item.meeting_id.clone())
                .or_insert((&item.meeting_title, 0))
                .1 += 1;
        }
    }
    if let Some((id, (title, count))) = voices.into_iter().next() {
        rows.push(ReviewNeed::Speakers {
            id,
            title: title.clone(),
            count,
        });
    }
    if conflicts > 0 {
        rows.push(ReviewNeed::Conflicts(conflicts));
    }
    if !work.live.is_empty() {
        rows.push(ReviewNeed::Live);
    }
    if let Ok(checks) = work.identity_checks
        && let Some(check) = checks.groups.first()
    {
        rows.push(ReviewNeed::Identity {
            name: names.label(&check.person_id, &check.person_name),
            meetings: check.meeting_count,
            samples: check.sample_outlier_indices.len(),
        });
    }
    if let Ok(duplicates) = work.duplicates
        && let Some(duplicate) = duplicates.first()
    {
        rows.push(ReviewNeed::Duplicates {
            names: [
                names.label(&duplicate.pair.0, &duplicate.names[0]),
                names.label(&duplicate.pair.1, &duplicate.names[1]),
            ],
            meetings: duplicate.meeting_count,
        });
    }
    rows
}

pub(super) fn attendee_hue(id: Option<&PersonId>) -> u8 {
    id.map_or(1, broscribe_core::schema::derived_hue)
}
