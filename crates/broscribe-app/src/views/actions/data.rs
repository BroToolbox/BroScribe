//! Index reads, date grouping and canonical action writes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use broscribe_core::index::{
    ActionItem, ActionQuery, ActionSource, DecisionItem, DecisionQuery, Index, IndexDatabase,
    PersonSummary,
};
use broscribe_core::library::Library;
use broscribe_core::schema::{Action, ActionStatus, StatusSource};
use broscribe_core::{Error, MeetingId, PersonId, Result, ops};
use chrono::{DateTime, Datelike as _, Days, FixedOffset, Local, NaiveDate, TimeZone as _};

use crate::ui::select::OptionItem;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Status {
    #[default]
    Open,
    Done,
    Dropped,
    All,
}

impl Status {
    pub(super) const OPTIONS: [(Self, &'static str); 4] = [
        (Self::Open, "Open"),
        (Self::Done, "Done"),
        (Self::Dropped, "Dropped"),
        (Self::All, "All"),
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
    Overdue,
    Week,
    None,
}

impl Due {
    pub(super) const OPTIONS: [(Self, &'static str); 4] = [
        (Self::Any, "Any due date"),
        (Self::Overdue, "Overdue"),
        (Self::Week, "Due this week"),
        (Self::None, "No due date"),
    ];

    pub(super) fn label(self) -> &'static str {
        Self::OPTIONS
            .iter()
            .find(|(due, _)| *due == self)
            .unwrap()
            .1
    }

    fn matches(self, item: &ActionItem, today: NaiveDate) -> bool {
        match self {
            Self::Any => true,
            Self::Overdue => group(item, today) == Group::Overdue,
            Self::Week => group(item, today) == Group::ThisWeek,
            Self::None => item.due.is_none(),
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
    pub topic: Option<String>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Group {
    Overdue,
    ThisWeek,
    Later,
    NoDueDate,
    Done,
    Dropped,
}

impl Group {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Overdue => "Overdue",
            Self::ThisWeek => "Due this week",
            Self::Later => "Later",
            Self::NoDueDate => "No due date",
            Self::Done => "Done",
            Self::Dropped => "Dropped",
        }
    }
}

pub(super) fn group(item: &ActionItem, today: NaiveDate) -> Group {
    let week_end = today + Days::new(6 - u64::from(today.weekday().num_days_from_monday()));
    match (item.status, item.due) {
        (ActionStatus::Done, _) => Group::Done,
        (ActionStatus::Dropped, _) => Group::Dropped,
        (ActionStatus::Open, Some(due)) if due < today => Group::Overdue,
        (ActionStatus::Open, Some(due)) if due <= week_end => Group::ThisWeek,
        (ActionStatus::Open, Some(_)) => Group::Later,
        (ActionStatus::Open, None) => Group::NoDueDate,
    }
}

pub(super) fn meeting_title(title: Option<&str>) -> &str {
    title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Untitled meeting")
}

/// Unfiltered data supplies stable filter options, even after a choice
/// returns no rows. Refresh it when the library changes, not on every keystroke.
#[derive(Default)]
pub(super) struct Catalog {
    actions: Vec<ActionItem>,
    decisions: Vec<DecisionItem>,
    pub manual_actions: usize,
    pub summary_meetings: usize,
    pub people: Vec<PersonSummary>,
    pub by_person: HashMap<PersonId, usize>,
    pub owners: Arc<[OptionItem]>,
    pub meetings: Arc<[OptionItem]>,
    pub topics: Arc<[OptionItem]>,
}

impl Catalog {
    pub(super) fn is_empty(&self) -> bool {
        self.actions.is_empty() && self.decisions.is_empty()
    }

    fn read(index: &Index) -> Result<Self> {
        let actions = index.list_actions(&ActionQuery::default())?;
        let decisions = index.list_decisions(&DecisionQuery::default())?;
        let mut people = index.list_people()?;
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
        let owners = people
            .iter()
            .map(|person| {
                let name = if person.is_self { "Me" } else { &person.name };
                OptionItem::new(person.id.as_str(), name.to_owned())
                    .search_terms(person.aliases.iter().cloned())
            })
            .collect();
        let mut meetings = BTreeMap::new();
        for (id, title) in actions
            .iter()
            .filter(|item| item.source == ActionSource::Summary)
            .filter_map(|item| Some((item.meeting_id.as_ref()?, &item.meeting_title)))
            .chain(
                decisions
                    .iter()
                    .map(|item| (&item.meeting_id, &item.meeting_title)),
            )
        {
            meetings.entry(id).or_insert(title);
        }
        // A linked manual action adds a meeting to the filter, not a summary.
        let summary_meetings = meetings.len();
        let mut manual_actions = 0;
        for item in actions
            .iter()
            .filter(|item| item.source == ActionSource::Manual)
        {
            manual_actions += 1;
            if let Some(id) = &item.meeting_id {
                meetings.entry(id).or_insert(&item.meeting_title);
            }
        }
        let mut meetings: Vec<_> = meetings
            .into_iter()
            .map(|(id, title)| (id.clone(), meeting_title(title.as_deref()).to_owned()))
            .collect();
        meetings.sort_by_key(|(id, title)| (title.to_lowercase(), id.clone()));
        let meetings = meetings
            .into_iter()
            .map(|(id, title)| OptionItem::new(id.as_str(), title))
            .collect();
        let topics = decisions
            .iter()
            .flat_map(|decision| decision.topics.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|topic| OptionItem::new(topic.clone(), topic))
            .collect();
        Ok(Self {
            actions,
            decisions,
            manual_actions,
            summary_meetings,
            people,
            by_person,
            owners,
            meetings,
            topics,
        })
    }
}

pub(super) struct Results {
    pub catalog: Arc<Catalog>,
    pub actions: Vec<ActionItem>,
    pub decisions: Vec<DecisionItem>,
    pub today: NaiveDate,
}

pub(super) fn read(
    lib: &Library,
    filter: &Filters,
    catalog: Option<Arc<Catalog>>,
) -> Result<Results> {
    let today = Local::now().date_naive();
    let index = match Index::open_for_actions(lib) {
        Ok(index) => index,
        Err(Error::NotFound(_)) => {
            let health = Index::health(lib.root())?;
            if health.database == IndexDatabase::NotNeeded && health.is_current() {
                return Ok(Results {
                    catalog: Arc::new(Catalog::default()),
                    actions: Vec::new(),
                    decisions: Vec::new(),
                    today,
                });
            }
            return Err(Error::Service {
                code: "actions_index_missing",
                message: "The library index is missing or incomplete.".into(),
            });
        }
        Err(error) => return Err(error),
    };
    let catalog = match catalog {
        Some(catalog) => catalog,
        None => Arc::new(Catalog::read(&index)?),
    };
    let (since, until) = filter.dates.map_or((None, None), |(start, end)| {
        (day_start(start), end.succ_opt().and_then(day_start))
    });
    let text = (!filter.words.trim().is_empty()).then(|| filter.words.trim().to_owned());
    let meeting = &filter.meeting;
    let shared = filter.dates.is_some() || meeting.is_some() || text.is_some();
    let mut actions = if shared || filter.owner.is_some() {
        index.list_actions(&ActionQuery {
            owner: filter.owner.clone(),
            status: filter.status.query(),
            since,
            until,
            meeting: meeting.clone(),
            text: text.clone(),
            ..Default::default()
        })?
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
    actions.retain(|item| filter.due.matches(item, today));
    actions.sort_by_key(|item| (group(item, today), item.due));
    let mut decisions = if shared || filter.topic.is_some() {
        index.list_decisions(&DecisionQuery {
            topic: filter.topic.clone(),
            since,
            until,
            meeting: meeting.clone(),
            text,
            ..Default::default()
        })?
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
        catalog,
        actions,
        decisions,
        today,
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
    at: f64,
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
            at: action.at_s,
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
        let meeting = lib.load_meeting(meeting)?;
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
pub(super) struct Edit {
    pub key: Key,
    pub text: String,
    pub shown: StatusVersion,
    revision: Option<String>,
    next: StatusChange,
}

#[derive(Clone, Copy)]
enum StatusChange {
    Set(ActionStatus),
    Restore(StatusVersion),
}

impl Edit {
    pub(super) fn toggle(item: &ActionItem) -> Self {
        let next = if item.status == ActionStatus::Open {
            ActionStatus::Done
        } else {
            ActionStatus::Open
        };
        Self {
            key: Key::from(item),
            text: item.text.clone(),
            shown: item.into(),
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

pub(super) fn write(lib: &Library, edit: Edit) -> Result<Edit> {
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
        |tx, index| match edit.next {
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
        },
    )?;
    Ok(Edit {
        key: edit.key,
        text: edit.text,
        shown: (&updated).into(),
        revision: None,
        next: StatusChange::Restore(edit.shown),
    })
}

#[derive(Clone)]
pub(super) struct Source {
    pub meeting: MeetingId,
    pub action: bool,
    pub id: String,
    pub at: f64,
    pub stale: bool,
}

impl Source {
    pub(super) fn segment(&self, lib: &Library) -> Option<u32> {
        if self.stale || !self.at.is_finite() || self.at < 0. {
            return None;
        }
        let meeting = lib.load_meeting(&self.meeting).ok()?;
        let enrichment = meeting.enrichment.as_ref().filter(|e| !e.stale)?;
        let current = if self.action {
            enrichment
                .actions
                .iter()
                .any(|item| item.id == self.id && item.at_s == self.at && !item.stale)
        } else {
            enrichment
                .decisions
                .iter()
                .any(|item| item.id == self.id && item.at_s == self.at)
        };
        if !current {
            return None;
        }
        // In a gap or an overlap the timestamp does not identify one line.
        let mut covering = meeting
            .segments
            .iter()
            .filter(|line| line.start <= self.at && self.at < line.end);
        let line = covering.next()?;
        covering.next().is_none().then_some(line.id)
    }
}

pub(super) fn error_text(error: &Error) -> &str {
    match error {
        Error::Service {
            code: "action_changed" | "actions_index_missing",
            message,
        } => message,
        Error::LibraryBusy(_) => {
            "Another process is writing to the library. Try again in a moment."
        }
        Error::NotFound(_) => "The meeting or action item is no longer in the library.",
        _ => "Check the library and try again.",
    }
}
