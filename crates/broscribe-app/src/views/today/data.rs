//! Bounded library reads and display data for Today.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use broscribe_core::config::Config;
use broscribe_core::index::{
    ActionItem, ActionQuery, CursorRequest, Index, IndexDatabase, MeetingHit, SearchQuery,
};
use broscribe_core::render::{PeopleLookup, substitute_speakers};
use broscribe_core::schema::ActionStatus;
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, ops};

pub(super) const RECENT_LIMIT: usize = 6;
pub(super) const NEEDS_LIMIT: usize = 4;
const PREVIEW_CHARS: usize = 220;
const ACTION_PREVIEW_LIMIT: usize = 5;
const ACTION_PAGE_SIZE: usize = 64;

#[derive(Default)]
pub(super) struct LibraryRows {
    pub recent: Vec<Recent>,
    pub actions: ActionPreview,
    pub action_error: bool,
    pub review: Vec<ReviewNeed>,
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
    pub preview: Option<(bool, String)>,
    pub recording_session: Option<String>,
}

pub(super) struct ReviewNeed {
    pub title: String,
    pub detail: Option<String>,
    pub destination: ReviewDestination,
}

#[derive(Clone)]
pub(super) enum ReviewDestination {
    Identify(MeetingId),
    Review,
    Duplicates,
}

impl ReviewDestination {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Identify(_) => "Name voices",
            Self::Review => "Open Review",
            Self::Duplicates => "Review duplicates",
        }
    }
}

pub(super) fn meeting_title(title: Option<&str>) -> &str {
    title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Untitled meeting")
}

pub(super) fn plural(count: usize, singular: &str) -> String {
    format!("{count} {singular}{}", if count == 1 { "" } else { "s" })
}

impl LibraryRows {
    pub fn read(
        lib: &Library,
        config: &Config,
        include_review: bool,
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
        let (index, actions) = match Index::open_for_actions(lib) {
            Ok(index) => {
                let actions = index.read_snapshot(|| read_actions(lib, &index));
                (index, actions)
            }
            Err(error) => (
                Index::open_unmigrated(lib.root()).map_err(IndexProblem::unreadable)?,
                Err(error),
            ),
        };
        let index = index.with_review_config(config);
        let hits = recent_hits(&index).map_err(IndexProblem::unreadable)?;
        let people = PeopleLookup::new(lib.list_people().unwrap_or_default());
        let recent = hits
            .into_iter()
            .map(|hit| {
                let loaded = lib.load_meeting(&hit.meeting_id).ok();
                let recording_session = loaded
                    .as_ref()
                    .and_then(broscribe_core::lifecycle::recording_session)
                    .map(str::to_owned);
                let preview = loaded.and_then(|meeting| {
                    let summary = meeting.enrichment.as_ref().and_then(|enrichment| {
                        let first = enrichment
                            .summary
                            .lines()
                            .find(|line| !line.trim().is_empty())?;
                        Some(substitute_speakers(
                            &meeting,
                            &enrichment.line_people,
                            first,
                            &people,
                        ))
                    });
                    summary.map(|text| (true, preview(&text))).or_else(|| {
                        meeting
                            .segments
                            .iter()
                            .find(|line| !line.text.trim().is_empty())
                            .map(|line| (false, preview(&line.text)))
                    })
                });
                Recent {
                    hit,
                    preview,
                    recording_session,
                }
            })
            .collect();
        let action_error = actions.is_err();
        let review = if include_review {
            ops::review_work(lib, config).map_or_else(|_| Vec::new(), review_needs)
        } else {
            Vec::new()
        };
        Ok(Self {
            recent,
            actions: actions.unwrap_or_default(),
            action_error,
            review,
        })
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

fn read_actions(lib: &Library, index: &Index) -> Result<ActionPreview> {
    let today = chrono::Local::now().date_naive();
    let mut preview = ActionPreview::default();
    // Due today includes people other than Me and unassigned manual actions.
    // Keep the existing personal preview independent, including name/alias matches.
    let all = ActionQuery {
        status: Some(ActionStatus::Open),
        ..Default::default()
    };
    let mut request = CursorRequest::first(ACTION_PAGE_SIZE);
    loop {
        let page = index.list_actions_page(&all, &request)?;
        for item in page
            .items
            .into_iter()
            .filter(|item| item.due == Some(today))
        {
            preview.due_count += 1;
            if preview.today.len() < ACTION_PREVIEW_LIMIT {
                preview.today.push(item);
            }
        }
        let Some(cursor) = page.next_cursor else {
            break;
        };
        request = CursorRequest::after(cursor, ACTION_PAGE_SIZE);
    }
    let Some(me) = lib.self_person()? else {
        return Ok(preview);
    };
    let query = ActionQuery {
        owner: Some(me.id),
        status: Some(ActionStatus::Open),
        ..ActionQuery::default()
    };
    let mut request = CursorRequest::first(ACTION_PAGE_SIZE);
    // The index pages newest meetings first. Keep the earliest due items
    // seen on any page and count every match from the same index revision.
    let order = |item: &ActionItem| (item.due.is_none(), item.due, Reverse(item.started_at));
    loop {
        let page = index.list_actions_page(&query, &request)?;
        preview.total += page.items.len();
        for item in page.items {
            let key = order(&item);
            let position = preview.items.partition_point(|other| order(other) <= key);
            if position < ACTION_PREVIEW_LIMIT {
                if preview.items.len() == ACTION_PREVIEW_LIMIT {
                    preview.items.pop();
                }
                preview.items.insert(position, item);
            }
        }
        match page.next_cursor {
            Some(cursor) => request = CursorRequest::after(cursor, ACTION_PAGE_SIZE),
            None => return Ok(preview),
        }
    }
}

fn review_needs(work: ops::ReviewWork) -> Vec<ReviewNeed> {
    let mut suggestions = Vec::new();
    let mut conflicts = 0;
    let mut voices = BTreeMap::<MeetingId, (&str, usize)>::new();
    for entry in &work.queue.entries {
        if !entry.is_actionable() {
            continue;
        }
        let item = &entry.item;
        let title = meeting_title(item.meeting_title.as_deref());
        if entry.identity_conflict.is_some() {
            conflicts += 1;
        } else if let Some(name) = &item.suggested_name {
            suggestions.push(ReviewNeed {
                title: format!("Is this {name}?"),
                detail: Some(title.to_owned()),
                destination: ReviewDestination::Identify(item.meeting_id.clone()),
            });
        }
        if entry.needs_name() {
            voices
                .entry(item.meeting_id.clone())
                .or_insert((title, 0))
                .1 += 1;
        }
    }
    let mut rows = Vec::new();
    rows.extend(suggestions.into_iter().take(1));
    rows.extend(
        voices
            .into_iter()
            .take(1)
            .map(|(id, (title, count))| ReviewNeed {
                title: broscribe_core::ops::speakers_to_check(count),
                detail: Some(title.to_owned()),
                destination: ReviewDestination::Identify(id),
            }),
    );
    if conflicts > 0 {
        rows.push(ReviewNeed {
            title: format!("Conflicting names for {}", plural(conflicts, "speaker")),
            detail: None,
            destination: ReviewDestination::Review,
        });
    }
    if !work.live.is_empty() {
        rows.push(ReviewNeed {
            title: "Names from recordings need a check".into(),
            detail: None,
            destination: ReviewDestination::Review,
        });
    }
    if let Ok(checks) = work.identity_checks
        && let Some(check) = checks.groups.first()
    {
        let detail = match (check.meeting_count, check.sample_outlier_indices.len()) {
            (0, s) if s > 0 => plural(s, "voice sample"),
            (m, 0) => plural(m, "meeting"),
            (m, s) => format!("{} · {}", plural(m, "meeting"), plural(s, "voice sample")),
        };
        rows.push(ReviewNeed {
            title: format!("Double-check {}", check.person_name),
            detail: Some(detail),
            destination: ReviewDestination::Review,
        });
    }
    if let Ok(duplicates) = work.duplicates
        && let Some(duplicate) = duplicates.first()
    {
        let [first, second] = &duplicate.names;
        rows.push(ReviewNeed {
            title: format!("{first} and {second} may be one person"),
            detail: Some(plural(duplicate.meeting_count, "meeting")),
            destination: ReviewDestination::Duplicates,
        });
    }
    rows
}

pub(super) fn attendee_hue(id: Option<&PersonId>) -> u8 {
    id.map_or(1, broscribe_core::schema::derived_hue)
}
