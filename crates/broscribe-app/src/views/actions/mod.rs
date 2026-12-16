//! The Actions route owns cross-meeting reads, selection and status Undo.

pub(super) mod data;
mod filter_picker;
mod render;
#[cfg(test)]
mod tests;

use std::time::Duration;

use broscribe_core::MeetingId;
use broscribe_core::schema::ActionStatus;
use gpui::component::input::{InputEvent, InputState};

use crate::ui::kit::{DateField, DateFieldEvent};
use gpui::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, IntoElement as _, KeyDownEvent,
    ListAlignment, ListState, Subscription, Task, Window,
};

use self::data::{Due, Edit, Filters, Group, Key, Results, Source, Status};
use crate::state::{AppEvent, AppState, Route, SummarySettingsSection};
use crate::ui::{MainWindow, kit};

const DEBOUNCE: Duration = Duration::from_millis(250);

pub(crate) struct Surface {
    view: Entity<ActionsView>,
    search_words: Option<String>,
    _menu: Subscription,
}

impl Surface {
    #[cfg(test)]
    fn view(&self) -> &Entity<ActionsView> {
        &self.view
    }

    pub(crate) fn new(
        state: &Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) -> Self {
        let view = cx.new(|cx| ActionsView::new(state.clone(), window, cx));
        let menu = cx.observe_in(&view, window, |main, _, window, cx| {
            main.publish_menu(window, cx);
        });
        Self {
            view,
            search_words: None,
            _menu: menu,
        }
    }

    pub(crate) fn focus_words(&self, window: &mut Window, cx: &mut Context<MainWindow>) {
        self.view
            .update(cx, |view, cx| view.focus_words(window, cx));
    }

    pub(crate) fn undo_generation(&self, cx: &gpui::App) -> Option<u64> {
        self.view
            .read(cx)
            .undo_offer(cx)
            .map(|offer| offer.generation)
    }

    pub(crate) fn undo_shown(
        &self,
        generation: u64,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> bool {
        self.view
            .update(cx, |view, cx| view.undo_shown(generation, window, cx))
    }

    pub(crate) fn sync(
        &mut self,
        route: &Route,
        keep_focus: bool,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) {
        let next_search = match route {
            Route::Search { query } => Some(query.clone()),
            _ => None,
        };
        let from_search = std::mem::replace(&mut self.search_words, next_search);
        self.view.update(cx, |view, cx| {
            let active = matches!(route, Route::Actions);
            if active && let Some(words) = from_search {
                view.words
                    .update(cx, |input, cx| input.set_value(words, window, cx));
                view.words_changed(false, cx);
            }
            view.show(active, keep_focus, window, cx);
        });
    }

    // The shell's content seam renders entities without borrowing the Window.
    pub(crate) fn render(&self, _cx: &Context<MainWindow>) -> AnyElement {
        self.view.clone().into_any_element()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Combined,
    Actions,
    Decisions,
}

impl Pane {
    fn slot(self) -> usize {
        match self {
            Self::Combined => 0,
            Self::Actions => 1,
            Self::Decisions => 2,
        }
    }

    fn in_layout(self, window: &Window) -> Self {
        match (render::wide(window), self) {
            (false, _) => Self::Combined,
            (true, Self::Combined) => Self::Actions,
            (true, pane) => pane,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Actions,
    ActionGroup(Group),
    Action(usize),
    Decisions,
    DecisionMeeting(usize),
    Decision(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Selection {
    Action(Key),
    Decision(MeetingId, String),
}

struct ListPane {
    list: ListState,
    focus: FocusHandle,
    selected: Option<Selection>,
}

struct UndoOffer {
    generation: u64,
    library: std::path::PathBuf,
    edit: Edit,
}

struct ActionsView {
    state: Entity<AppState>,
    words: Entity<InputState>,
    dates: Entity<DateField>,
    filters: Filters,
    results: Option<Results>,
    rows: [Vec<Row>; 3],
    panes: [ListPane; 3],
    resume_focus: Option<Pane>,
    active: bool,
    revisions: (u64, u64),
    results_revision: Option<(u64, u64)>,
    read: Option<Task<()>>,
    read_error: Option<String>,
    write: Option<Task<()>>,
    undo: Option<UndoOffer>,
    undo_generation: u64,
    outcome: Option<(kit::StatusKind, String)>,
    edit_pane: Option<Pane>,
    source: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ActionsView {
    fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let words = cx.new(|cx| InputState::new(window, cx).placeholder("Filter by words"));
        let dates = cx.new(|cx| {
            DateField::range("actions-dates", "Meeting date range", "When", window, cx).presets(
                |today| {
                    vec![
                        ("Today".into(), today, today),
                        ("Last 7 days".into(), today - chrono::Days::new(6), today),
                        ("Last 30 days".into(), today - chrono::Days::new(29), today),
                    ]
                },
            )
        });
        let revisions = Self::revisions(state.read(cx));
        let subscriptions = vec![
            cx.observe(&state, |this, state, cx| {
                let revisions = Self::revisions(state.read(cx));
                if revisions != this.revisions {
                    this.revisions = revisions;
                    if this.active {
                        this.read(true, false, cx);
                    }
                }
            }),
            cx.subscribe(&words, |this, _, event, cx| match event {
                InputEvent::Change => this.words_changed(true, cx),
                InputEvent::PressEnter { .. } if this.read.is_some() => this.read(false, false, cx),
                _ => {}
            }),
            cx.subscribe(&dates, |this, dates, _: &DateFieldEvent, cx| {
                let date = dates.read(cx).date(cx);
                let next = date.start().zip(date.end());
                if next != this.filters.dates {
                    this.filters.dates = next;
                    this.filter_changed(false, cx);
                }
            }),
        ];
        let mut view = Self {
            state,
            words,
            dates,
            filters: Filters::default(),
            results: None,
            rows: Default::default(),
            panes: std::array::from_fn(|_| ListPane {
                list: kit::list_state(
                    ListAlignment::Top,
                    kit::SPACE_8.to_pixels(window.rem_size()),
                ),
                focus: cx.focus_handle(),
                selected: None,
            }),
            resume_focus: None,
            active: false,
            revisions,
            results_revision: None,
            read: None,
            read_error: None,
            write: None,
            undo: None,
            undo_generation: 0,
            outcome: None,
            edit_pane: None,
            source: None,
            _subscriptions: subscriptions,
        };
        // A list that takes focus shows its selected row: Enter and Space
        // act on it, which must not happen out of view.
        for pane in [Pane::Combined, Pane::Actions, Pane::Decisions] {
            let focus = view.panes[pane.slot()].focus.clone();
            let shown = crate::ui::kit::on_keyboard_focus(
                &focus,
                window,
                cx,
                move |this: &mut Self, _, cx| {
                    this.show_selection(pane, cx);
                },
            );
            view._subscriptions.push(shown);
        }
        view
    }

    /// Bring a list's selected row into its view; the selection stays.
    fn show_selection(&mut self, pane: Pane, cx: &mut Context<Self>) {
        let slot = pane.slot();
        let Some(selected) = self.panes[slot].selected.as_ref() else {
            return;
        };
        let Some(index) = self.rows[slot]
            .iter()
            .position(|row| self.selection(row).as_ref() == Some(selected))
        else {
            return;
        };
        if kit::show_list_item(&self.panes[slot].list, index) {
            cx.notify();
        }
    }

    fn revisions(state: &AppState) -> (u64, u64) {
        (state.meetings_revision(), state.people_revision())
    }

    fn show(
        &mut self,
        active: bool,
        keep_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            self.read(true, false, cx);
            if !keep_focus {
                if let Some(pane) = self.resume_focus.take() {
                    let pane = pane.in_layout(window);
                    self.panes[pane.slot()].focus.focus(window, cx);
                } else {
                    self.focus_words(window, cx);
                }
            }
        } else {
            self.read = None;
            self.source = None;
        }
    }

    fn focus_words(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.words.update(cx, |input, cx| input.focus(window, cx));
    }

    fn words_changed(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let words = self.words.read(cx).value().to_string();
        if self.filters.words != words {
            self.filters.words = words;
            self.filter_changed(debounce, cx);
        }
    }

    fn filter_changed(&mut self, debounce: bool, cx: &mut Context<Self>) {
        for pane in &mut self.panes {
            pane.selected = None;
            pane.list.scroll_to(gpui::ListOffset::default());
        }
        if self.active {
            self.read(false, debounce, cx);
        }
        cx.notify();
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filters = Filters::default();
        self.dates.update(cx, |date, cx| {
            date.set_date(
                gpui::component::calendar::Date::Range(None, None),
                window,
                cx,
            )
        });
        self.words.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        self.filter_changed(false, cx);
    }

    fn read(&mut self, refresh: bool, debounce: bool, cx: &mut Context<Self>) {
        self.read_error = None;
        let library = self.state.read(cx).library().clone();
        let filters = self.filters.clone();
        let revision = self.revisions;
        let catalog = if refresh || self.results_revision != Some(revision) {
            None
        } else {
            self.results.as_ref().map(|results| results.catalog.clone())
        };
        let executor = cx.background_executor().clone();
        self.read = Some(cx.spawn(async move |weak, cx| {
            if debounce {
                executor.timer(DEBOUNCE).await;
            }
            let results = executor
                .spawn(async move { data::read(&library, &filters, catalog) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.read = None;
                match results {
                    Ok(results) => {
                        this.results = Some(results);
                        this.results_revision = Some(revision);
                        this.rebuild();
                    }
                    Err(error) => this.read_error = Some(data::error_text(&error).to_owned()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn rebuild(&mut self) {
        let Some(results) = &self.results else { return };
        let mut actions = vec![Row::Actions];
        let mut previous = None;
        for (index, item) in results.actions.iter().enumerate() {
            let group = data::group(item, results.today);
            if previous != Some(group) {
                actions.push(Row::ActionGroup(group));
                previous = Some(group);
            }
            actions.push(Row::Action(index));
        }
        let mut decisions = vec![Row::Decisions];
        let mut previous = None;
        for (index, item) in results.decisions.iter().enumerate() {
            if previous != Some(&item.meeting_id) {
                decisions.push(Row::DecisionMeeting(index));
                previous = Some(&item.meeting_id);
            }
            decisions.push(Row::Decision(index));
        }
        let combined = actions.iter().chain(&decisions).cloned().collect();
        self.rows = [combined, actions, decisions];
        for (pane, rows) in self.panes.iter_mut().zip(&self.rows) {
            let top = pane.list.logical_scroll_top();
            pane.list.reset(rows.len());
            if top.item_ix < rows.len() {
                pane.list.scroll_to(top);
            }
        }
    }

    fn selection(&self, row: &Row) -> Option<Selection> {
        let results = self.results.as_ref()?;
        match *row {
            Row::Action(i) => Some(Selection::Action(Key::from(&results.actions[i]))),
            Row::Decision(i) => {
                let item = &results.decisions[i];
                Some(Selection::Decision(
                    item.meeting_id.clone(),
                    item.decision_id.clone(),
                ))
            }
            _ => None,
        }
    }

    fn key(
        &mut self,
        pane: Pane,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let slot = pane.slot();
        if !self.panes[slot].focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        let rows = &self.rows[slot];
        let selected = self.panes[slot].selected.as_ref();
        let current = rows
            .iter()
            .position(|row| selected.is_some() && self.selection(row).as_ref() == selected);
        let selectable = |row: &Row| matches!(row, Row::Action(_) | Row::Decision(_));
        let first = || rows.iter().position(selectable);
        let last = || rows.iter().rposition(selectable);
        let target = match event.keystroke.key.as_str() {
            "home" => first(),
            "end" => last(),
            "down" => current
                .and_then(|index| {
                    rows.iter()
                        .enumerate()
                        .skip(index + 1)
                        .find(|(_, row)| selectable(row))
                        .map(|(i, _)| i)
                })
                .or(current)
                .or_else(first),
            "up" => current
                .and_then(|index| rows[..index].iter().rposition(selectable))
                .or(current)
                .or_else(last),
            "enter" | "space" => {
                if let Some(row) = current.or_else(first).map(|index| rows[index].clone()) {
                    if event.keystroke.key == "space" {
                        if let Row::Action(index) = row {
                            self.toggle(index, pane, window, cx);
                        }
                    } else if let Some(source) = self.row_source(&row) {
                        self.open_source(source, pane, cx);
                    }
                }
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        if let Some(index) = target {
            let selection = self.selection(&rows[index]);
            let list = &mut self.panes[slot];
            list.selected = selection;
            if event.keystroke.key == "home" {
                list.list.scroll_to(gpui::ListOffset::default());
            } else {
                list.list.scroll_to_reveal_item(index);
            }
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn row_source(&self, row: &Row) -> Option<Source> {
        let results = self.results.as_ref()?;
        match *row {
            Row::Action(i) => {
                let item = &results.actions[i];
                Some(Source {
                    meeting: item.meeting_id.clone()?,
                    action: true,
                    id: item.action_id.clone(),
                    at: item.at_s,
                    stale: item.revision.is_some() || item.stale || item.enrichment_stale,
                })
            }
            Row::Decision(i) => {
                let item = &results.decisions[i];
                Some(Source {
                    meeting: item.meeting_id.clone(),
                    action: false,
                    id: item.decision_id.clone(),
                    at: item.at_s,
                    stale: item.enrichment_stale,
                })
            }
            _ => None,
        }
    }

    fn open_source(&mut self, source: Source, pane: Pane, cx: &mut Context<Self>) {
        // Remember the source row even if it was opened by pointer or AT.
        self.panes[pane.slot()].selected = Some(if source.action {
            Selection::Action(Key {
                meeting: Some(source.meeting.clone()),
                id: source.id.clone(),
            })
        } else {
            Selection::Decision(source.meeting.clone(), source.id.clone())
        });
        let library = self.state.read(cx).library().clone();
        let job = cx.background_spawn(async move {
            let line = source.segment(&library);
            (source.meeting, line)
        });
        self.source = Some(cx.spawn(async move |weak, cx| {
            let (meeting, line) = job.await;
            let _ = weak.update(cx, |this, cx| {
                this.source = None;
                if this.active && matches!(this.state.read(cx).route(), Route::Actions) {
                    this.resume_focus = Some(pane);
                    this.state.update(cx, |state, cx| match line {
                        Some(line) => state.open_meeting_at_line(meeting, line, cx),
                        None => state.open_meeting(meeting, cx),
                    });
                }
            });
        }));
    }

    fn toggle(&mut self, index: usize, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.results.as_ref().and_then(|r| r.actions.get(index)) else {
            return;
        };
        self.toggle_shown(Edit::toggle(item), pane, window, cx);
    }

    fn toggle_shown(
        &mut self,
        edit: Edit,
        pane: Pane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.write.is_some() {
            return;
        }
        self.panes[pane.slot()].selected = Some(Selection::Action(edit.key.clone()));
        self.edit_pane = Some(pane);
        self.panes[pane.slot()].focus.focus(window, cx);
        self.save(edit, false, cx);
    }

    fn undo_offer(&self, cx: &gpui::App) -> Option<&UndoOffer> {
        self.undo.as_ref().filter(|offer| {
            self.active
                && self.write.is_none()
                && offer.library == self.state.read(cx).library().root()
        })
    }

    fn undo_shown(&mut self, generation: u64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(offer) = self
            .undo_offer(cx)
            .filter(|offer| offer.generation == generation)
        else {
            return false;
        };
        let edit = offer.edit.clone();
        if let Some(pane) = self.edit_pane {
            let pane = pane.in_layout(window);
            self.panes[pane.slot()].focus.focus(window, cx);
        }
        self.save(edit, true, cx);
        true
    }

    fn save(&mut self, edit: Edit, undoing: bool, cx: &mut Context<Self>) {
        if self.write.is_some() {
            return;
        }
        let library = self.state.read(cx).library().clone();
        let root = library.root().to_path_buf();
        let next = edit.next_status();
        self.outcome = Some((kit::StatusKind::Pending, "Saving action item…".into()));
        let job = cx.background_spawn(async move { data::write(&library, edit) });
        self.write = Some(cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |this, cx| {
                this.write = None;
                match result {
                    Ok(reverse) => {
                        this.undo_generation += 1;
                        this.undo = (!undoing).then_some(UndoOffer {
                            generation: this.undo_generation,
                            library: root,
                            edit: reverse,
                        });
                        let status = match next {
                            ActionStatus::Done => "marked done",
                            ActionStatus::Open => "reopened",
                            ActionStatus::Dropped => "dropped",
                        };
                        this.outcome =
                            Some((kit::StatusKind::Done, format!("Action item {status}.")));
                        this.state.update(cx, |state, cx| {
                            state.library_changed(
                                &crate::watch::Changes {
                                    index: true,
                                    ..Default::default()
                                },
                                cx,
                            );
                        });
                    }
                    Err(error)
                        if matches!(
                            error.code(),
                            "action_saved_index_pending" | "action_sync_uncertain"
                        ) =>
                    {
                        // The file changed, so the previous Undo and visible rows are stale.
                        this.undo = None;
                        this.results = None;
                        let key = if error.code() == "action_saved_index_pending" {
                            crate::i18n::Key::ActionsSavedPending
                        } else {
                            crate::i18n::Key::ActionsSyncUncertain
                        };
                        this.outcome =
                            Some((kit::StatusKind::Attention, crate::i18n::t(key, cx).into()));
                        if this.active {
                            this.read(true, false, cx);
                        }
                    }
                    Err(error) => {
                        if error.code() == "action_changed" && undoing {
                            this.undo = None;
                        }
                        let words = crate::jobs::failure_text(
                            "Couldn't update the action item.",
                            data::error_text(&error),
                            "",
                        );
                        this.outcome = Some((kit::StatusKind::Failed, words));
                        if this.active {
                            this.read(true, false, cx);
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn summary_settings(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, |_, cx| {
            cx.emit(AppEvent::OpenSummarySettings(
                SummarySettingsSection::AutomaticSummaries,
            ))
        });
    }

    fn open_meetings(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.navigate(Route::Meetings, cx));
    }
}
