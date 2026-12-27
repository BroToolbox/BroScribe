//! Index reads, date grouping and canonical action writes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use broscribe_core::index::{
    self, ActionItem, ActionQuery, ActionSource, DecisionItem, DecisionQuery, Index, IndexDatabase,
    IndexRevision, PersonProfile,
};
use broscribe_core::library::Library;
use broscribe_core::schema::{Action, ActionStatus, StatusSource};
use broscribe_core::{Error, MeetingId, PersonId, Result, ops};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, TimeZone as _};

use crate::i18n::{self, Key as CopyKey, Locale};
use crate::ui::format::{LocalDay, local_day};
use crate::ui::select::OptionItem;
use broscribe_core::manual_actions::{self, Create};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Status {
    Open,
    Done,
    Dropped,
    #[default]
    All,
}

impl Status {
    pub(super) const OPTIONS: [(Self, CopyKey); 4] = [
        (Self::Open, CopyKey::ActionsOpen),
        (Self::Done, CopyKey::ActionsDone),
        (Self::Dropped, CopyKey::ActionsDropped),
        (Self::All, CopyKey::ActionsAll),
    ];

    fn query(self) -> Option<ActionStatus> {
        match self {
            Self::Open => Some(ActionStatus::Open),
            Self::Done => Some(ActionStatus::Done),
            Self::Dropped => Some(ActionStatus::Dropped),
            Self::All => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Due {
    #[default]
    Any,
    Today,
    Overdue,
    Week,
    None,
}

impl Due {
    pub(super) const OPTIONS: [(Self, CopyKey); 5] = [
        (Self::Any, CopyKey::ActionsAnyDue),
        (Self::Today, CopyKey::FormatToday),
        (Self::Overdue, CopyKey::ActionsOverdue),
        (Self::Week, CopyKey::ActionsDueWeek),
        (Self::None, CopyKey::ActionsNoDue),
    ];

    fn query(self, today: NaiveDate) -> Option<index::Due> {
        match self {
            Self::Any => None,
            Self::Today => Some(index::Due::Between(today, today)),
            Self::Overdue => Some(index::Due::OverdueOn(today)),
            Self::Week => Some(index::Due::Between(today, index::week_end(today))),
            Self::None => Some(index::Due::Unset),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Filters {
    pub words: String,
    pub owner: Option<PersonId>,
    pub status: Status,
    pub meeting: Option<MeetingId>,
    pub dates: Option<(NaiveDate, NaiveDate)>,
    pub due: Due,
    pub sort: Sort,
    pub topic: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Sort {
    #[default]
    Due,
    Owner,
}

fn day_start(day: NaiveDate) -> Option<DateTime<FixedOffset>> {
    // Some time zones change the offset at midnight.
    (0..24)
        .find_map(|hour| {
            Local
                .from_local_datetime(&day.and_hms_opt(hour, 0, 0)?)
                .earliest()
        })
        .map(|date| date.fixed_offset())
}

pub(in crate::views) fn meeting_title(title: Option<&str>, locale: Locale) -> &str {
    title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| i18n::t_in(locale, CopyKey::CommonUntitledMeeting))
}

/// Unfiltered data supplies stable filter options, even after a choice
/// returns no rows. Refresh it when the library changes, not on every keystroke
/// or visit.
#[derive(Default)]
pub(super) struct Catalog {
    /// The index state, language and local day it was read in: labels say
    /// Today, and local times.
    pub(super) version: Option<(IndexRevision, Locale, LocalDay)>,
    actions: Vec<Arc<ActionItem>>,
    decisions: Vec<Arc<DecisionItem>>,
    pub manual_actions: usize,
    pub summary_meetings: usize,
    pub people: Vec<PersonProfile>,
    pub by_person: HashMap<PersonId, usize>,
    pub owners: Arc<[OptionItem]>,
    pub meetings: Arc<[OptionItem]>,
    pub without_summary: usize,
    pub topics: Arc<[OptionItem]>,
}

impl Catalog {
    pub(super) fn is_empty(&self) -> bool {
        self.actions.is_empty() && self.decisions.is_empty()
    }

    fn read(index: &Index, locale: Locale) -> Result<Self> {
        let actions = index.list_actions(&ActionQuery::default())?;
        let decisions = index.list_decisions(&DecisionQuery::default())?;
        let mut people = index.list_person_profiles()?;
        people.sort_by_key(|person| {
            (
                !person.is_self,
                person.name.to_lowercase(),
                person.id.clone(),
            )
        });
        let by_person = people
            .iter()
            .enumerate()
            .map(|(i, person)| (person.id.clone(), i))
            .collect();
        let mut names = HashMap::new();
        for person in &people {
            *names.entry(&person.name).or_insert(0) += 1;
        }
        let owners = people
            .iter()
            .map(|person| {
                let name = if person.is_self {
                    i18n::t_in(locale, CopyKey::ActionsMe).to_owned()
                } else if names[&person.name] > 1 {
                    match person.emails.first() {
                        Some(email) => format!("{} · {email} · {}", person.name, person.id),
                        None => format!("{} · {}", person.name, person.id),
                    }
                } else {
                    person.name.clone()
                };
                OptionItem::new(person.id.as_str(), name).search_terms(
                    person
                        .aliases
                        .iter()
                        .chain(&person.emails)
                        .chain([&person.name])
                        .cloned(),
                )
            })
            .collect();
        let summary_meetings = actions
            .iter()
            .filter(|item| item.source == ActionSource::Summary)
            .filter_map(|item| item.meeting_id.as_ref())
            .chain(decisions.iter().map(|item| &item.meeting_id))
            .collect::<HashSet<_>>()
            .len();
        let manual_actions = actions
            .iter()
            .filter(|item| item.source == ActionSource::Manual)
            .count();
        // New actions may belong to a meeting with no summary or actions yet.
        let hits = index.action_meetings(false)?;
        let mut titles = HashMap::new();
        for hit in &hits {
            *titles
                .entry(meeting_title(hit.title.as_deref(), locale))
                .or_insert(0) += 1;
        }
        let meetings = hits
            .iter()
            .map(|hit| {
                let title = meeting_title(hit.title.as_deref(), locale);
                let label = if titles[title] > 1 {
                    format!(
                        "{title} · {} · {}",
                        crate::ui::format::local_date_time_in(locale, &hit.started_at),
                        hit.meeting_id
                    )
                } else {
                    title.into()
                };
                OptionItem::new(hit.meeting_id.as_str(), label)
            })
            .collect();
        let topics = decisions
            .iter()
            .flat_map(|decision| decision.topics.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|topic| OptionItem::new(topic.clone(), topic))
            .collect();
        Ok(Self {
            version: None,
            actions: actions.into_iter().map(Arc::new).collect(),
            decisions: decisions.into_iter().map(Arc::new).collect(),
            manual_actions,
            summary_meetings,
            people,
            by_person,
            owners,
            meetings,
            without_summary: index.count_meetings_without_summary()?,
            topics,
        })
    }
}

pub(super) struct Results {
    pub catalog: Arc<Catalog>,
    pub actions: Vec<Arc<ActionItem>>,
    pub decisions: Vec<Arc<DecisionItem>>,
    pub today: NaiveDate,
    pub open_count: usize,
}

#[cfg(test)]
pub(super) fn read(
    lib: &Library,
    filter: &Filters,
    catalog: Option<Arc<Catalog>>,
) -> Result<Results> {
    read_in(lib, filter, catalog, Locale::EnUs)
}

pub(super) fn read_in(
    lib: &Library,
    filter: &Filters,
    catalog: Option<Arc<Catalog>>,
    locale: Locale,
) -> Result<Results> {
    let today = Local::now().date_naive();
    let index = match Index::open_for_actions(lib) {
        Ok(index) => index.with_voice_words(crate::ui::format::voice_words_in(locale)),
        Err(Error::NotFound(_)) => {
            let health = Index::health(lib.root())?;
            if health.database == IndexDatabase::NotNeeded && health.is_current() {
                return Ok(Results {
                    catalog: Arc::new(Catalog::default()),
                    actions: Vec::new(),
                    decisions: Vec::new(),
                    today,
                    open_count: 0,
                });
            }
            return Err(Error::Service {
                code: "actions_index_missing",
                message: "The library index is missing or incomplete.".into(),
            });
        }
        Err(error) => return Err(error),
    };
    index.read_snapshot_without_vectors(|| {
        let version = Some((index.read_revision()?, locale, local_day()));
        let catalog = match catalog.filter(|catalog| catalog.version == version) {
            Some(catalog) => catalog,
            None => Arc::new(Catalog {
                version,
                ..Catalog::read(&index, locale)?
            }),
        };
        let (since, until) = filter.dates.map_or((None, None), |(start, end)| {
            (day_start(start), end.succ_opt().and_then(day_start))
        });
        let text = (!filter.words.trim().is_empty()).then(|| filter.words.trim().to_owned());
        let meeting = &filter.meeting;
        let shared = filter.dates.is_some() || meeting.is_some() || text.is_some();
        let due = filter.due.query(today);
        let mut actions = if shared || filter.owner.is_some() || due.is_some() {
            index
                .list_actions(&ActionQuery {
                    owner: filter.owner.clone(),
                    status: filter.status.query(),
                    due,
                    since,
                    until,
                    meeting: meeting.clone(),
                    text: text.clone(),
                    prefix: true,
                    ..Default::default()
                })?
                .into_iter()
                .map(Arc::new)
                .collect::<Vec<_>>()
        } else {
            catalog
                .actions
                .iter()
                .filter(|item| {
                    filter
                        .status
                        .query()
                        .is_none_or(|status| item.status == status)
                })
                .cloned()
                .collect()
        };
        let rank = |item: &ActionItem| match item.status {
            ActionStatus::Open => 0,
            ActionStatus::Done => 1,
            ActionStatus::Dropped => 2,
        };
        match filter.sort {
            Sort::Due => actions.sort_by_key(|item| (rank(item), item.due.is_none(), item.due)),
            Sort::Owner => actions.sort_by_cached_key(|item| {
                (
                    rank(item),
                    item.owner.is_none(),
                    item.owner
                        .as_deref()
                        .map(broscribe_core::names::folded_name),
                )
            }),
        }
        let mut decisions = if shared || filter.topic.is_some() {
            index
                .list_decisions(&DecisionQuery {
                    topic: filter.topic.clone(),
                    since,
                    until,
                    meeting: meeting.clone(),
                    text,
                    prefix: true,
                    ..Default::default()
                })?
                .into_iter()
                .map(Arc::new)
                .collect::<Vec<_>>()
        } else {
            catalog.decisions.clone()
        };
        decisions.sort_by(|left, right| {
            right
                .started_at
                .cmp(&left.started_at)
                .then_with(|| left.meeting_id.cmp(&right.meeting_id))
                .then_with(|| left.at_s.total_cmp(&right.at_s))
        });
        Ok(Results {
            open_count: actions
                .iter()
                .filter(|item| item.status == ActionStatus::Open)
                .count(),
            catalog,
            actions,
            decisions,
            today,
        })
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub meeting: Option<MeetingId>,
    pub id: String,
}

impl From<&ActionItem> for Key {
    fn from(item: &ActionItem) -> Self {
        Self {
            meeting: item.meeting_id.clone(),
            id: item.action_id.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::views) struct StatusVersion {
    status: ActionStatus,
    source: StatusSource,
    updated: Option<DateTime<FixedOffset>>,
    at: Option<f64>,
}

impl From<&ActionItem> for StatusVersion {
    fn from(item: &ActionItem) -> Self {
        Self {
            status: item.status,
            source: item.status_source,
            updated: item.status_updated_at,
            at: item.at_s,
        }
    }
}

impl From<&Action> for StatusVersion {
    fn from(action: &Action) -> Self {
        Self {
            status: action.status,
            source: action.status_source,
            updated: action.status_updated_at,
            at: Some(action.at_s),
        }
    }
}

impl StatusVersion {
    pub(in crate::views) fn check(
        self,
        lib: &Library,
        meeting: &MeetingId,
        id: &str,
    ) -> Result<()> {
        let meeting = lib.load_meeting_without_words(meeting)?;
        let current = meeting.enrichment.as_ref().and_then(|e| {
            e.actions
                .iter()
                .find(|action| action.id.eq_ignore_ascii_case(id))
        });
        if current.map(Self::from) == Some(self) {
            Ok(())
        } else {
            Err(Error::Service {
                code: "action_changed",
                message: "This action item changed. Check its current status and try again.".into(),
            })
        }
    }
}

#[derive(Clone)]
pub(in crate::views) struct Edit {
    pub(super) key: Key,
    pub text: String,
    pub shown: StatusVersion,
    /// Set on a profile: a summary action must still belong to this person.
    pub owner: Option<PersonId>,
    revision: Option<String>,
    next: StatusChange,
}

#[derive(Clone, Copy)]
enum StatusChange {
    Set(ActionStatus),
    Restore(StatusVersion),
}

impl Edit {
    pub(in crate::views) fn toggle(item: &ActionItem) -> Self {
        let next = if item.status == ActionStatus::Open {
            ActionStatus::Done
        } else {
            ActionStatus::Open
        };
        Self::set(item, next)
    }

    pub(super) fn set(item: &ActionItem, next: ActionStatus) -> Self {
        Self {
            key: Key::from(item),
            text: item.text.clone(),
            shown: item.into(),
            owner: None,
            revision: item.revision.clone(),
            next: StatusChange::Set(next),
        }
    }

    pub(super) fn next_status(&self) -> ActionStatus {
        match self.next {
            StatusChange::Set(status) => status,
            StatusChange::Restore(previous) => previous.status,
        }
    }
}

pub(in crate::views) fn write(lib: &Library, edit: Edit) -> Result<Edit> {
    let key = &edit.key;
    if let Some(revision) = &edit.revision {
        let updated = ops::with_index(lib, |tx, index| {
            use broscribe_core::manual_actions;
            match edit.next {
                StatusChange::Set(status) => {
                    manual_actions::set_status(tx, index, &key.id, status, Some(revision))
                }
                StatusChange::Restore(previous) => manual_actions::restore_status(
                    tx,
                    index,
                    &key.id,
                    previous.status,
                    revision,
                    previous.updated,
                ),
            }
        })?;
        return Ok(Edit {
            next: StatusChange::Restore(edit.shown),
            revision: Some(updated.revision()),
            shown: StatusVersion {
                status: updated.status,
                updated: updated.status_updated_at,
                ..edit.shown
            },
            ..edit
        });
    }
    let meeting = key
        .meeting
        .as_ref()
        .ok_or_else(|| Error::InvalidInput("Missing action meeting.".into()))?;
    // Check the status the person actually saw under the same writer lock
    // as the canonical write. Applies to Undo as well as the original edit.
    let updated = ops::with_index_checked(
        lib,
        || edit.shown.check(lib, meeting, &key.id),
        |tx, index| {
            // The owner comes from the index: a stale one proves nothing.
            if edit.owner.is_some()
                && (!Index::health(lib.root())?.meetings_and_people_current()
                    || !index
                        .list_actions(&ActionQuery {
                            owner: edit.owner.clone(),
                            meeting: Some(meeting.clone()),
                            source: Some(ActionSource::Summary),
                            ..Default::default()
                        })?
                        .iter()
                        .any(|item| item.action_id == key.id))
            {
                return Err(changed());
            }
            match edit.next {
                StatusChange::Set(status) => {
                    ops::set_action_status(tx, index, meeting, &key.id, status)
                }
                StatusChange::Restore(previous) => ops::restore_action_status(
                    tx,
                    index,
                    meeting,
                    &key.id,
                    previous.status,
                    previous.source,
                    previous.updated,
                ),
            }
        },
    )?;
    Ok(Edit {
        key: edit.key,
        text: edit.text,
        shown: (&updated).into(),
        owner: edit.owner,
        revision: None,
        next: StatusChange::Restore(edit.shown),
    })
}

/// Where a meeting page opens for an action or decision.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Place {
    Line(u32),
    /// The transcript at this second, where no single line is known.
    Time(f64),
}

#[derive(Clone)]
pub(crate) struct Source {
    pub(super) meeting: MeetingId,
    pub(super) action: bool,
    pub(super) id: String,
    /// `None` for a manual action: its file knows.
    pub(super) at: Option<f64>,
    pub(super) stale: bool,
}

impl Source {
    pub(in crate::views) fn action(item: &ActionItem) -> Option<Self> {
        Some(Self {
            meeting: item.meeting_id.clone()?,
            action: true,
            id: item.action_id.clone(),
            at: item.at_s,
            stale: item.stale || item.enrichment_stale,
        })
    }

    pub(crate) fn meeting(&self) -> &MeetingId {
        &self.meeting
    }

    /// `None` opens the meeting itself.
    pub(crate) fn place(&self, lib: &Library) -> Option<Place> {
        if self.stale || self.at.is_some_and(|at| !at.is_finite() || at < 0.) {
            return None;
        }
        let meeting = lib.load_meeting_without_words(&self.meeting).ok()?;
        let Some(at) = self.at else {
            let action = manual_actions::get(lib, &self.id).ok()?;
            let linked = action.meeting_id.as_ref() == Some(&self.meeting);
            let at = action.at_s.filter(|_| linked)?;
            let mut lines = manual_actions::lines_from(&meeting, at);
            return Some(match (lines.next(), lines.next()) {
                (Some(line), None) => Place::Line(line.id),
                _ => Place::Time(at),
            });
        };
        let enrichment = meeting.enrichment.as_ref().filter(|e| !e.stale)?;
        let current = if self.action {
            enrichment
                .actions
                .iter()
                .any(|item| item.id == self.id && item.at_s == at && !item.stale)
        } else {
            enrichment
                .decisions
                .iter()
                .any(|item| item.id == self.id && item.at_s == at)
        };
        if !current {
            return None;
        }
        // In a gap or an overlap the timestamp does not identify one line.
        let mut covering = meeting
            .segments
            .iter()
            .filter(|line| line.start <= at && at < line.end && !line.text.trim().is_empty());
        let line = covering.next()?;
        covering.next().is_none().then_some(Place::Line(line.id))
    }
}

/// These writes changed the source file. Do not offer to repeat them.
pub(in crate::views) fn published_warning(error: &Error) -> Option<CopyKey> {
    match error.code() {
        "action_saved_index_pending" => Some(CopyKey::ActionsSavedPending),
        "action_sync_uncertain" => Some(CopyKey::ActionsSyncUncertain),
        _ => None,
    }
}

pub(in crate::views) fn failure_key(error: &Error) -> CopyKey {
    match error.code() {
        "action_changed" | "action_owner_changed" | "action_due_changed" => CopyKey::ActionsChanged,
        "actions_index_missing" => CopyKey::ActionsMissingIndex,
        "deletion_pending" => CopyKey::ActionsDeleting,
        _ => match error {
            Error::LibraryBusy(_) => CopyKey::ActionsBusy,
            Error::NotFound(_) => CopyKey::ActionsMissing,
            Error::InvalidInput(_) => CopyKey::ActionsCheckLinks,
            _ => CopyKey::ActionsCheckLibrary,
        },
    }
}

/// Keep omitted fields untouched. In particular a resolved owner can be a
/// redirect and a temporarily missing meeting is deliberately absent in the index.
pub(super) fn save_fields(
    lib: &Library,
    shown: Option<&ActionItem>,
    fields: Create,
    clear_unlinked: bool,
) -> Result<()> {
    ops::with_index(lib, |tx, index| {
        let Some(item) = shown else {
            manual_actions::create(tx, index, fields)?;
            return Ok(());
        };
        let owner_changed = item.owner_person_id != fields.owner
            || (clear_unlinked && item.owner_person_id.is_none() && item.owner.is_some());
        let due_changed = item.due != fields.due;
        let link_changed = item.meeting_id != fields.meeting_id;
        let id = &item.action_id;
        if item.source == ActionSource::Manual {
            let expected = item.revision.clone().ok_or_else(changed)?;
            manual_actions::edit(
                tx,
                index,
                id,
                manual_actions::Edit {
                    expected: Some(expected),
                    text: (fields.text != item.text).then_some(fields.text),
                    clear_owner: owner_changed && fields.owner.is_none(),
                    owner: fields.owner.filter(|_| owner_changed),
                    clear_due: due_changed && fields.due.is_none(),
                    due: fields.due.filter(|_| due_changed),
                    clear_meeting: link_changed && fields.meeting_id.is_none(),
                    meeting_id: fields.meeting_id.filter(|_| link_changed),
                },
            )?;
        } else {
            // Summary actions have no manual revision. Compare the displayed
            // indexed row and the canonical fields while holding the writer.
            let meeting = item.meeting_id.as_ref().ok_or_else(changed)?;
            let current = index.list_actions(&ActionQuery {
                meeting: Some(meeting.clone()),
                source: Some(ActionSource::Summary),
                ..Default::default()
            })?;
            let shown = unwritten(item);
            if !current.iter().any(|row| unwritten(row) == shown)
                || !Index::health(lib.root())?.meetings_and_people_current()
            {
                return Err(changed());
            }
            let saved = tx.load_meeting(meeting)?;
            let action = saved
                .enrichment
                .as_ref()
                .and_then(|e| e.actions.iter().find(|a| a.id == *id))
                .ok_or_else(changed)?;
            if StatusVersion::from(action) != StatusVersion::from(item) {
                return Err(changed());
            }
            ops::edit_action(
                tx,
                index,
                meeting,
                id,
                ops::ActionEdit {
                    expected_due: Some(item.due),
                    expected_owner: Some(ops::ActionOwnerExpectation::capture(&saved, action)),
                    clear_owner: owner_changed && fields.owner.is_none(),
                    owner: fields.owner.filter(|_| owner_changed),
                    clear_due: due_changed && fields.due.is_none(),
                    due: fields.due.filter(|_| due_changed),
                },
            )?;
        }
        Ok(())
    })
}

/// The row without its words, which name a voice in the reader's language.
/// The ID stands for the text, and a linked owner has an ID; only a written
/// name has nothing else.
fn unwritten(item: &ActionItem) -> ActionItem {
    let linked = item.owner_speaker.is_some() || item.owner_person_id.is_some();
    ActionItem {
        text: String::new(),
        owner: item.owner.clone().filter(|_| !linked),
        ..item.clone()
    }
}

fn changed() -> Error {
    Error::Service {
        code: "action_changed",
        message: "The action changed.".into(),
    }
}
