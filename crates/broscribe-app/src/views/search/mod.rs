//! Global search owns its query results and leaves the Meetings list intact.

mod read;
mod render;
mod screen;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use broscribe_core::index::{GeneratedHit, GeneratedKind, MeetingHit, PersonSearchHit};
use broscribe_core::{MeetingId, PersonId};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, KeyDownEvent, ListAlignment,
    ListState, Subscription, Task, Window,
};

use crate::i18n::{self, Key};
use crate::state::{AppState, Route};
pub(crate) use crate::ui::chrome::search::Surface;
use crate::views::library::pages::SearchCause;
use crate::views::meeting::MeetingTab;
use read::{Batch, Cursors, IndexFailure, MatchMode, Moment, PAGE_SIZE, Read, ReadError};
pub(crate) use render::keywords_only_toggle;

pub(crate) const DEBOUNCE: Duration = Duration::from_millis(250);
const PAGE_AHEAD: usize = 20;

pub(crate) enum SearchEvent {
    FocusToolbar,
    Clear,
    OpenTag(String),
    OpenActions(String),
    /// A summary (Overview), a template result (Templates), or a note.
    OpenGenerated(MeetingId, MeetingTab),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Meetings,
    People,
    Tags,
    Generated,
    Moments,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ResultKey {
    Meeting(MeetingId),
    Person(PersonId),
    Tag(String),
    /// A summary, template result, note or bookmark, by its [`GeneratedHit::key`].
    Generated(MeetingId, String),
    Moment(MeetingId, u32),
}

#[derive(Clone)]
enum Row {
    Heading(Section, usize),
    MeetingGroup(Key),
    MomentGroup(usize),
    /// Result row with its optional index into the corresponding `Results` vector.
    Result(ResultKey, Option<usize>),
}

#[derive(Default)]
struct Results {
    meetings: Vec<MeetingHit>,
    people: Vec<PersonSearchHit>,
    tags: Vec<(String, u32)>,
    generated: Vec<GeneratedHit>,
    groups: Vec<Vec<Moment>>,
    group_by_id: HashMap<MeetingId, usize>,
    line_by_id: HashMap<(MeetingId, u32), usize>,
}

impl Results {
    fn apply(&mut self, batch: &mut Batch) {
        if batch.replace {
            *self = Self::default();
        }
        self.meetings.append(&mut batch.meetings);
        self.people.append(&mut batch.people);
        self.tags.append(&mut batch.tags);
        self.generated.append(&mut batch.generated);
        for moment in batch.moments.drain(..) {
            let line = (moment.meeting_id.clone(), moment.segment_id);
            if self.line_by_id.contains_key(&line) {
                continue;
            }
            let group = *self.group_by_id.entry(line.0.clone()).or_insert_with(|| {
                self.groups.push(Vec::new());
                self.groups.len() - 1
            });
            let items = &mut self.groups[group];
            self.line_by_id.insert(line, items.len());
            items.push(moment);
        }
    }

    fn moment(&self, meeting: &MeetingId, segment: u32) -> &Moment {
        &self.groups[self.group_by_id[meeting]][self.line_by_id[&(meeting.clone(), segment)]]
    }

    fn rows(&self) -> Vec<Row> {
        let metadata: HashSet<_> = self.meetings.iter().map(|hit| &hit.meeting_id).collect();
        let transcript_only = self
            .groups
            .iter()
            .map(|group| &group[0].meeting_id)
            .filter(|id| !metadata.contains(id))
            .collect::<Vec<_>>();
        let mut rows = Vec::new();
        let meetings = self.meetings.len() + transcript_only.len();
        if meetings != 0 {
            rows.push(Row::Heading(Section::Meetings, meetings));
            if !self.meetings.is_empty() {
                rows.push(Row::MeetingGroup(Key::LibraryListMetadataMatches));
                rows.extend(self.meetings.iter().enumerate().map(|(ix, hit)| {
                    Row::Result(ResultKey::Meeting(hit.meeting_id.clone()), Some(ix))
                }));
            }
            if !transcript_only.is_empty() {
                rows.push(Row::MeetingGroup(Key::SearchInSpeech));
                rows.extend(
                    transcript_only
                        .into_iter()
                        .map(|id| Row::Result(ResultKey::Meeting(id.clone()), None)),
                );
            }
        }
        if !self.people.is_empty() {
            rows.push(Row::Heading(Section::People, self.people.len()));
            rows.extend(
                self.people.iter().enumerate().map(|(ix, person)| {
                    Row::Result(ResultKey::Person(person.id.clone()), Some(ix))
                }),
            );
        }
        if !self.tags.is_empty() {
            rows.push(Row::Heading(Section::Tags, self.tags.len()));
            rows.extend(
                self.tags
                    .iter()
                    .enumerate()
                    .map(|(ix, (tag, _))| Row::Result(ResultKey::Tag(tag.clone()), Some(ix))),
            );
        }
        if !self.generated.is_empty() {
            rows.push(Row::Heading(Section::Generated, self.generated.len()));
            rows.extend(self.generated.iter().enumerate().map(|(ix, hit)| {
                Row::Result(
                    ResultKey::Generated(hit.meeting_id.clone(), hit.key.clone()),
                    Some(ix),
                )
            }));
        }
        if !self.groups.is_empty() {
            rows.push(Row::Heading(Section::Moments, self.line_by_id.len()));
            for (index, group) in self.groups.iter().enumerate() {
                rows.push(Row::MomentGroup(index));
                rows.extend(group.iter().map(|moment| {
                    Row::Result(
                        ResultKey::Moment(moment.meeting_id.clone(), moment.segment_id),
                        None,
                    )
                }));
            }
        }
        rows
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Load {
    First,
    Refresh,
    More,
    /// The transcript page that failed, alone.
    Retry,
}

struct Running {
    kind: Load,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

type Revisions = (u64, u64, u64, bool);

fn revisions(state: &AppState, cx: &App) -> Revisions {
    (
        state.meetings_revision(),
        state.people_revision(),
        state.config().revision(),
        state.keywords_only(cx),
    )
}

pub(crate) struct SearchView {
    state: Entity<AppState>,
    screen: Option<screen::Panel>,
    query: String,
    visible: bool,
    revisions: Revisions,
    dirty: bool,
    results: Results,
    rows: Vec<Row>,
    mode: Option<MatchMode>,
    error: Option<(Load, IndexFailure)>,
    transcript_error: Option<SearchCause>,
    incomplete: bool,
    cursors: Cursors,
    /// Pages of every list but Moments presented.
    depth: usize,
    /// Pages of Moments a refresh reads: the most presented for this query,
    /// so neither a failed page nor a failed refresh changes it.
    moment_pages: usize,
    running: Option<Running>,
    generation: u64,
    focus: FocusHandle,
    toolbar: Option<FocusHandle>,
    active: Option<ResultKey>,
    row_focus: HashMap<ResultKey, FocusHandle>,
    list: ListState,
    results_height: Option<gpui::Pixels>,
    focus_results: bool,
    _observe: [Subscription; 2],
    _shown: Subscription,
}

impl EventEmitter<SearchEvent> for SearchView {}

impl SearchView {
    pub(crate) fn new(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let list = crate::ui::kit::list_state(
            ListAlignment::Top,
            crate::ui::kit::SPACE_8.to_pixels(window.rem_size()),
        );
        let weak = cx.weak_entity();
        list.set_scroll_handler(move |event, window, cx| {
            if event.is_scrolled
                && event.visible_range.end.saturating_add(PAGE_AHEAD) >= event.count
            {
                let weak = weak.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |view, cx| view.load_more(window, cx));
                });
            }
        });
        let observe = cx.observe_in(&state, window, |view, state, window, cx| {
            let next = revisions(state.read(cx), cx);
            if !matches!(state.read(cx).route(), Route::Search { .. }) {
                view.hide();
            }
            if let Some(panel) = &mut view.screen {
                if !state.read(cx).config().visual_context.meetings {
                    view.screen = None;
                    cx.notify();
                } else if next.2 != view.revisions.2 {
                    panel.invalidate(window, cx);
                    cx.notify();
                } else if next.0 != view.revisions.0 {
                    panel.library_changed(window, cx);
                    cx.notify();
                }
            }
            let changed = view.revisions != next;
            view.revisions = next;
            view.dirty |= changed;
            // Also when leaving cut the refresh after an edit short.
            if !view.visible && view.dirty {
                view.forget_results(cx);
            } else if changed && !view.query.is_empty() {
                view.read(Load::Refresh, window, cx);
            }
        });
        // The index writes voices without a name in the reader's language.
        let language = cx.observe_global_in::<i18n::ActiveLocale>(window, |view, window, cx| {
            view.dirty = true;
            if view.visible && !view.query.is_empty() {
                view.read(Load::Refresh, window, cx);
            }
        });
        let focus = cx.focus_handle();
        // The results list takes focus showing its selected result: Enter
        // acts on it, which must not happen out of view (round 14, council
        // R14B-1).
        let shown =
            crate::ui::kit::on_keyboard_focus(&focus, window, cx, |this: &mut Self, _, cx| {
                if let Some(index) = this.active_row()
                    && crate::ui::kit::show_list_item(&this.list, index)
                {
                    cx.notify();
                }
            });
        Self {
            revisions: revisions(state.read(cx), cx),
            state,
            screen: None,
            query: String::new(),
            visible: false,
            dirty: false,
            results: Results::default(),
            rows: Vec::new(),
            mode: None,
            error: None,
            transcript_error: None,
            incomplete: false,
            cursors: Cursors::default(),
            depth: 0,
            moment_pages: 0,
            running: None,
            generation: 0,
            focus,
            toolbar: None,
            active: None,
            row_focus: HashMap::new(),
            list,
            results_height: None,
            focus_results: false,
            _observe: [observe, language],
            _shown: shown,
        }
    }

    pub(crate) fn show(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = true;
        if query != self.query {
            self.screen = None;
            self.query = query;
            self.results = Results::default();
            self.active = None;
            self.mode = None;
            self.error = None;
            self.transcript_error = None;
            self.incomplete = false;
            self.focus_results = false;
            self.cursors = Cursors::default();
            self.depth = 0;
            self.moment_pages = 0;
            self.running = None;
            self.dirty = false;
            self.list.reset(0);
            self.rows.clear();
            self.row_focus.clear();
            if !self.query.is_empty() {
                self.read(Load::First, window, cx);
            }
            cx.notify();
        } else if self.dirty && !self.query.is_empty() {
            self.read(Load::Refresh, window, cx);
        }
    }

    pub(crate) fn hide(&mut self) {
        self.screen = None;
        self.visible = false;
        self.focus_results = false;
        self.dirty |= self
            .running
            .take()
            .is_some_and(|job| job.kind != Load::More);
    }

    pub(crate) fn set_toolbar_focus(&mut self, focus: FocusHandle) {
        self.toolbar = Some(focus);
    }

    pub(crate) fn toolbar_focused(&self, window: &Window) -> bool {
        self.toolbar
            .as_ref()
            .is_some_and(|focus| focus.is_focused(window))
    }

    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.active
            .as_ref()
            .and_then(|active| self.row_focus.get(active).cloned())
            .unwrap_or_else(|| self.focus.clone())
    }

    pub(crate) fn focus_first(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(first) = self.first_row() {
            self.focus_row(first, window, cx);
        } else if self.running.is_some() {
            self.focus_results = true;
        } else {
            self.focus.focus(window, cx);
        }
    }

    fn first_row(&self) -> Option<ResultKey> {
        self.rows.iter().find_map(Row::key).cloned()
    }

    fn focus_row(&mut self, key: ResultKey, window: &mut Window, cx: &mut Context<Self>) {
        // The kit's list reveals the focused row, measured or not (GPUI's
        // own reveal cannot reach a row it has not measured).
        self.row_focus[&key].focus(window, cx);
        self.active = Some(key);
        cx.notify();
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible
            && self.running.is_none()
            && self.error.is_none()
            && self.cursors.has_more(self.transcript_error.is_none())
            && self.depth > 0
        {
            self.read(Load::More, window, cx);
        }
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle().focus(window, cx);
        let kind = self.error.as_ref().map_or(Load::Retry, |(load, _)| *load);
        self.read(kind, window, cx);
    }

    fn read(&mut self, kind: Load, window: &mut Window, cx: &mut Context<Self>) {
        self.running = None;
        self.dirty = false;
        self.error = None;
        let skip_moments = kind == Load::More && self.transcript_error.is_some();
        if kind != Load::More {
            self.transcript_error = None;
        }
        self.generation += 1;
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let state = self.state.read(cx);
        let library = state.library().clone();
        let cli = state.cli().clone();
        let replace = matches!(kind, Load::First | Load::Refresh);
        let shown = self.results.line_by_id.len();
        let known = self.moment_pages.max(1) * PAGE_SIZE;
        let (pages, moments) = match kind {
            Load::First | Load::Refresh => (self.depth.max(1), known),
            Load::More if skip_moments => (1, 0),
            Load::More => (1, PAGE_SIZE),
            // After a failed refresh this also reads the pages it dropped.
            Load::Retry => (0, known.saturating_sub(shown).max(PAGE_SIZE)),
        };
        let depth = if replace { pages } else { self.depth + pages };
        let read = Read {
            query: self.query.clone(),
            cursors: if replace {
                Cursors::default()
            } else {
                self.cursors.clone()
            },
            replace,
            pages,
            moments,
            listed_pages: self.depth,
            listed_moments: shown,
            keywords_only: state.keywords_only(cx),
            locale: i18n::locale(cx),
            cancel: cancel.clone(),
        };
        let task = cx.spawn_in(window, async move |view, cx| {
            if kind == Load::Refresh {
                let (read, library) = (read.clone(), library.clone());
                let local = cx.background_spawn(async move { read.local(&library) });
                if let Some(batch) = local.await {
                    let _ = view.update_in(cx, |view, window, cx| {
                        if view.generation == generation && view.running.is_some() {
                            view.show_local(batch, window, cx);
                        }
                    });
                }
            }
            let work = cx.background_spawn(async move { read.run(&library, &cli) });
            let result = work.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.generation != generation || view.running.is_none() {
                    return;
                }
                view.running = None;
                let focused = view.focus_handle().is_focused(window);
                match result {
                    Ok(mut batch) => {
                        if batch.replace || batch.mode.is_some() {
                            view.mode = batch.mode.take();
                        }
                        view.incomplete = batch.incomplete || (!batch.replace && view.incomplete);
                        view.depth = depth;
                        if !skip_moments || batch.replace {
                            view.transcript_error = batch.transcript_error.take();
                        }
                        view.cursors = batch.cursors.clone();
                        view.results.apply(&mut batch);
                        let shown = view.results.line_by_id.len().div_ceil(PAGE_SIZE);
                        view.moment_pages = view.moment_pages.max(shown);
                        view.rebuild_rows(cx);
                        if view.active_row().is_none() {
                            view.active = view.first_row();
                        }
                    }
                    Err(ReadError::Failed(error)) => {
                        view.error = Some((kind, error));
                        if kind == Load::Refresh {
                            view.forget_results(cx);
                        }
                    }
                    Err(ReadError::Cancelled) => return,
                    Err(ReadError::Stale) => {
                        unreachable!("stale cursors are retried by the reader")
                    }
                }
                if std::mem::take(&mut view.focus_results)
                    && view
                        .toolbar
                        .as_ref()
                        .is_some_and(|focus| focus.is_focused(window))
                {
                    view.focus_first(window, cx);
                } else if focused {
                    view.focus_handle().focus(window, cx);
                }
                cx.notify();
            });
        });
        self.running = Some(Running {
            kind,
            cancel,
            _task: task,
        });
        if kind != Load::Refresh {
            cx.notify();
        }
    }

    /// Drops every row: after an edit they may name someone who was
    /// forgotten or renamed. The next read goes as deep and finds the
    /// selected row again.
    fn forget_results(&mut self, cx: &mut Context<Self>) {
        self.results = Results::default();
        self.mode = None;
        self.rebuild_rows(cx);
    }

    /// Lists what a refresh found in the library, beside the shown Moments
    /// until the transcript search answers.
    fn show_local(&mut self, mut batch: Batch, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.focus_handle().is_focused(window);
        let old = std::mem::take(&mut self.results);
        self.results.apply(&mut batch);
        self.results.groups = old.groups;
        self.results.group_by_id = old.group_by_id;
        self.results.line_by_id = old.line_by_id;
        self.rebuild_rows(cx);
        if focused {
            self.focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    fn rebuild_rows(&mut self, cx: &mut Context<Self>) {
        let mut offset = self.list.logical_scroll_top();
        let anchored = self.rows.get(offset.item_ix).and_then(Row::key).cloned();
        let rows = self.results.rows();
        if let Some(anchored) = anchored
            && let Some(index) = rows.iter().position(|row| row.key() == Some(&anchored))
        {
            offset.item_ix = index;
        }
        let mut previous = std::mem::take(&mut self.row_focus);
        self.row_focus = rows
            .iter()
            .filter_map(Row::key)
            .map(|key| {
                let handle = previous.remove(key).unwrap_or_else(|| cx.focus_handle());
                (key.clone(), handle)
            })
            .collect();
        self.list.splice_focusable(
            0..self.rows.len(),
            rows.iter()
                .map(|row| row.key().and_then(|key| self.row_focus.get(key).cloned())),
        );
        if offset.item_ix < rows.len() {
            self.list.scroll_to(offset);
        }
        self.rows = rows;
        self.results_height = None;
    }

    /// Where the selected row is; `None` while its results are read again.
    fn active_row(&self) -> Option<usize> {
        let active = self.active.as_ref()?;
        self.rows.iter().position(|row| row.key() == Some(active))
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let index = self.active_row();
        let list_focused = self.focus.is_focused(window) || self.focus_handle().is_focused(window);
        match event.keystroke.key.as_str() {
            "enter" if self.screen.as_ref().is_some_and(|p| p.focused(window, cx)) => {
                self.find_screen(window, cx);
            }
            "escape" if self.screen.as_ref().is_some_and(|p| p.composing(cx)) => return,
            "escape"
                if self
                    .screen
                    .as_mut()
                    .is_some_and(|p| p.cancel_edit(window, cx)) => {}
            "escape" => {
                self.screen = None;
                cx.notify();
                cx.emit(SearchEvent::FocusToolbar);
            }
            _ if !list_focused => return,
            "enter" | "space" => {
                if let Some(active) = self.active.clone() {
                    self.activate(active, cx);
                }
            }
            "up" | "down" | "home" | "end" | "pageup" | "pagedown" => {
                let direction = event.keystroke.key.as_str();
                let step = if matches!(direction, "pageup" | "pagedown") {
                    self.visible_result_count().saturating_sub(1)
                } else {
                    0
                };
                let next = match (direction, index) {
                    ("end", _) => self.rows.iter().rev().find_map(Row::key),
                    ("home", _) | (_, None) => self.rows.iter().find_map(Row::key),
                    ("up" | "pageup", Some(index)) => {
                        let mut rows = self.rows[..index].iter().rev().filter_map(Row::key);
                        advance(&mut rows, step)
                    }
                    (_, Some(index)) => {
                        let mut rows = self.rows[index + 1..].iter().filter_map(Row::key);
                        advance(&mut rows, step)
                    }
                };
                if let Some(next) = next.cloned() {
                    self.focus_row(next, window, cx);
                    if direction == "home" {
                        // Show the list's top, the first heading too.
                        self.list.scroll_to(gpui::ListOffset {
                            item_ix: 0,
                            offset_in_item: gpui::Pixels::ZERO,
                        });
                    }
                } else if matches!(event.keystroke.key.as_str(), "down" | "pagedown") {
                    self.load_more(window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        window.prevent_default();
    }

    fn visible_result_count(&self) -> usize {
        let viewport = self.list.viewport_bounds();
        let first = self.list.logical_scroll_top().item_ix;
        (first..self.rows.len())
            .map_while(|index| {
                self.list
                    .bounds_for_item(index)
                    .map(|bounds| (index, bounds))
            })
            .take_while(|(_, bounds)| bounds.bottom() <= viewport.bottom())
            .filter(|(index, bounds)| {
                bounds.top() >= viewport.top() && self.rows[*index].key().is_some()
            })
            .count()
    }

    fn activate(&mut self, key: ResultKey, cx: &mut Context<Self>) {
        // Settled results survive navigation so Back can restore them.
        if !self.visible || !matches!(self.state.read(cx).route(), Route::Search { .. }) {
            return;
        }
        // A click can land on a row of the last frame that is gone by now.
        let Some(source) = self.rows.iter().find_map(|row| match row {
            Row::Result(row_key, source) if row_key == &key => Some(*source),
            _ => None,
        }) else {
            return;
        };
        self.active = Some(key.clone());
        match key {
            ResultKey::Meeting(id) if source.is_some() => {
                self.state
                    .update(cx, |state, cx| state.open_meeting(id, cx));
            }
            ResultKey::Meeting(id) => {
                let first = &self.results.groups[self.results.group_by_id[&id]][0];
                self.open_moment(first, cx);
            }
            ResultKey::Person(id) => self.state.update(cx, |state, cx| state.open_person(id, cx)),
            ResultKey::Tag(tag) => cx.emit(SearchEvent::OpenTag(tag)),
            ResultKey::Generated(id, _) => {
                let hit = &self.results.generated[source.expect("projected text")];
                let tab = match (hit.kind, hit.segment_id) {
                    (GeneratedKind::Note | GeneratedKind::Bookmark, Some(line)) => {
                        return self.state.update(cx, |state, cx| {
                            state.open_meeting_at_line(id, line, cx);
                        });
                    }
                    (GeneratedKind::Summary, _) => MeetingTab::Overview,
                    (GeneratedKind::Template, _) => MeetingTab::Templates,
                    (GeneratedKind::SavedNote, _) => MeetingTab::Notes,
                    _ => MeetingTab::Transcript,
                };
                cx.emit(SearchEvent::OpenGenerated(id, tab));
            }
            ResultKey::Moment(id, segment) => {
                self.open_moment(self.results.moment(&id, segment), cx)
            }
        }
    }

    fn open_moment(&self, moment: &Moment, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.open_meeting_at_line_with_snippet(
                moment.meeting_id.clone(),
                moment.segment_id,
                moment.snippet.clone(),
                cx,
            );
        });
    }

    #[cfg(test)]
    pub(crate) fn test_meeting_ids(&self) -> Vec<&MeetingId> {
        self.rows
            .iter()
            .filter_map(|row| match row.key() {
                Some(ResultKey::Meeting(id)) => Some(id),
                _ => None,
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn test_query(&self) -> &str {
        &self.query
    }
}

impl Row {
    fn key(&self) -> Option<&ResultKey> {
        match self {
            Self::Result(key, _) => Some(key),
            _ => None,
        }
    }
}

// When a page step would go beyond an edge, keep the last reachable row.
fn advance<'a>(
    rows: &mut impl Iterator<Item = &'a ResultKey>,
    step: usize,
) -> Option<&'a ResultKey> {
    rows.take(step + 1).last()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;

    use super::*;
    use crate::jobs::CliError;

    #[derive(Default)]
    struct FakeSearch {
        /// The first row and the page size of each transcript search.
        calls: Vec<(usize, usize)>,
        /// How many of the next ones fail.
        failures: usize,
    }

    /// Global Search over 5,000 matching lines and no matching title, person
    /// or tag.
    fn search_view<'a>(
        dir: &std::path::Path,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<SearchView>,
        Arc<Mutex<FakeSearch>>,
        &'a mut VisualTestContext,
    ) {
        let fake = Arc::new(Mutex::new(FakeSearch::default()));
        let cli = fake.clone();
        let run = move |req: &crate::jobs::FakeCliRequest<'_>, _: &mut dyn FnMut(&[u8])| {
            let words = req.words();
            if words.first().is_none_or(|word| word != "search") {
                return Ok(json!({}));
            }
            let number = |flag: &str| {
                let at = words.iter().position(|word| word == flag)? + 1;
                words[at].trim_start_matches('c').parse::<usize>().ok()
            };
            let (from, size) = (number("--cursor"), number("--page-size").unwrap());
            let from = from.unwrap_or(0);
            let mut fake = cli.lock().unwrap();
            fake.calls.push((from, size));
            if fake.failures > 0 {
                fake.failures -= 1;
                return Err(CliError::answered("internal", "synthetic failure"));
            }
            let line = |line| {
                json!({"meeting_id": "m-00000a", "segment_id": line, "start": 1.0,
                    "started_at": "2026-11-10T10:00:00Z", "speaker_name": "Voice 1",
                    "snippet": "**orbit**"})
            };
            let results: Vec<_> = (from..from + size).map(line).collect();
            let next = (from + size < 5_000).then(|| format!("c{}", from + size));
            Ok(json!({"mode": "hybrid", "results": results, "next_cursor": next}))
        };
        let paths = crate::test_support::test_paths(dir);
        let library = broscribe_core::Library::open(dir.join("lib")).unwrap();
        let id = MeetingId::parse("m-00000a").unwrap();
        let source = broscribe_core::schema::Source::Import;
        let started = broscribe_core::schema::now();
        let meeting = broscribe_core::schema::Meeting::new(id, source, started);
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let init = crate::test_support::app_init_fake(paths, Default::default(), library, run);
        cx.update(crate::ui::theme::init);
        let state = cx.new(|cx| AppState::new(init, cx));
        let query = String::from("orbit");
        let route = Route::Search {
            query: query.clone(),
        };
        state.update(cx, |state, cx| state.navigate(route, cx));
        let (view, cx) = cx.add_window_view(|window, cx| SearchView::new(state, window, cx));
        view.update_in(cx, |view, window, cx| view.show(query, window, cx));
        cx.run_until_parked();
        (view, fake, cx)
    }

    /// Starts a read and returns the Moments listed after it, with the
    /// transcript searches it made.
    fn read(
        view: &Entity<SearchView>,
        fake: &Mutex<FakeSearch>,
        cx: &mut VisualTestContext,
        start: impl FnOnce(&mut SearchView, &mut Window, &mut Context<SearchView>),
    ) -> (usize, Vec<(usize, usize)>) {
        fake.lock().unwrap().calls.clear();
        view.update_in(cx, start);
        cx.run_until_parked();
        let listed = view.read_with(cx, |view, _| view.results.line_by_id.len());
        (listed, std::mem::take(&mut fake.lock().unwrap().calls))
    }

    #[gpui::test]
    fn a_refresh_reads_the_shown_moments_in_as_few_searches_as_fit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, fake, cx) = search_view(dir.path(), cx);
        for page in 1..12 {
            let more = read(&view, &fake, cx, |view, window, cx| {
                view.load_more(window, cx)
            });
            assert_eq!(more, (50 * (page + 1), vec![(50 * page, 50)]));
        }
        let refresh = |view: &mut SearchView, window: &mut Window, cx: &mut Context<SearchView>| {
            view.read(Load::Refresh, window, cx);
        };
        let shown = (600, vec![(0, 500), (500, 100)]);
        assert_eq!(read(&view, &fake, cx, refresh), shown);
        assert_eq!(read(&view, &fake, cx, refresh), shown);
    }

    #[gpui::test]
    fn a_second_click_after_leaving_during_a_refresh_opens_nothing(cx: &mut TestAppContext) {
        check_second_click_after_leaving(cx, true);
    }

    #[gpui::test]
    fn a_second_click_after_leaving_settled_results_opens_nothing(cx: &mut TestAppContext) {
        check_second_click_after_leaving(cx, false);
    }

    fn check_second_click_after_leaving(cx: &mut TestAppContext, refreshing: bool) {
        use crate::state::AppEvent;

        let dir = tempfile::tempdir().unwrap();
        let (view, _, cx) = search_view(dir.path(), cx);
        let opened = Arc::new(Mutex::new(0));
        let count = opened.clone();
        let state = view.read_with(cx, |view, _| view.state.clone());
        let _opened = cx.update(|_, cx| {
            cx.subscribe(&state, move |_, event: &AppEvent, _| {
                if matches!(event, AppEvent::OpenMatchedMeetingLine { .. }) {
                    *count.lock().unwrap() += 1;
                }
            })
        });
        let id = MeetingId::parse("m-00000a").unwrap();
        if refreshing {
            view.update_in(cx, |view, window, cx| {
                view.read(Load::Refresh, window, cx);
            });
        }
        for key in [
            ResultKey::Moment(id.clone(), 0),
            ResultKey::Moment(id.clone(), 1),
            ResultKey::Meeting(id),
        ] {
            view.update(cx, |view, cx| view.activate(key, cx));
        }
        assert_eq!(*opened.lock().unwrap(), 1);
    }

    #[gpui::test]
    fn retrying_a_failed_transcript_page_reads_it_alone_and_adds_nothing_to_refreshes(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (view, fake, cx) = search_view(dir.path(), cx);
        let more = |view: &mut SearchView, window: &mut Window, cx: &mut Context<SearchView>| {
            view.load_more(window, cx);
        };
        let refresh = |view: &mut SearchView, window: &mut Window, cx: &mut Context<SearchView>| {
            view.read(Load::Refresh, window, cx);
            // Its Try again would go on after a page that is read again.
            assert!(view.transcript_error.is_none());
        };
        fake.lock().unwrap().failures = 4;
        assert_eq!(read(&view, &fake, cx, more), (50, vec![(50, 50)]));
        for _ in 0..3 {
            let retry = read(&view, &fake, cx, SearchView::retry);
            assert_eq!(retry, (50, vec![(50, 50)]));
        }
        let depth = view.read_with(cx, |view, _| view.depth);
        assert_eq!(depth, 2, "one Load more of the other lists");
        assert_eq!(read(&view, &fake, cx, refresh), (50, vec![(0, 50)]));
        assert_eq!(read(&view, &fake, cx, more), (100, vec![(50, 50)]));

        // A refresh that fails drops the Moments; trying again brings back
        // every page that was shown.
        fake.lock().unwrap().failures = 1;
        assert_eq!(read(&view, &fake, cx, refresh), (0, vec![(0, 100)]));
        let retry = read(&view, &fake, cx, SearchView::retry);
        assert_eq!(retry, (100, vec![(0, 100)]));
    }

    /// The next page of lines does not bring the note that the first left out.
    #[gpui::test]
    fn loading_more_keeps_the_notice_until_a_refresh_finds_the_note(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, fake, cx) = search_view(dir.path(), cx);
        let library = view.read_with(cx, |view, cx| view.state.read(cx).library().clone());
        library
            .write(|tx| {
                let mut meeting = tx.load_meeting(&MeetingId::parse("m-00000a").unwrap())?;
                meeting.notes_body = Some("Ask about the orbit".into());
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let refresh = |view: &mut SearchView, window: &mut Window, cx: &mut Context<SearchView>| {
            view.read(Load::Refresh, window, cx);
        };
        let shown = |cx: &VisualTestContext| {
            view.read_with(cx, |view, _| {
                (view.incomplete, view.results.generated.len())
            })
        };
        assert_eq!(read(&view, &fake, cx, refresh).0, 50);
        assert_eq!(shown(cx), (true, 0));
        library
            .write(broscribe_core::index::Index::repair_pending)
            .unwrap();
        let more = read(&view, &fake, cx, |view, window, cx| {
            view.load_more(window, cx)
        });
        assert_eq!(more, (100, vec![(50, 50)]));
        assert_eq!(shown(cx), (true, 0));
        assert_eq!(read(&view, &fake, cx, refresh).0, 100);
        assert_eq!(shown(cx), (false, 1));
    }
}
