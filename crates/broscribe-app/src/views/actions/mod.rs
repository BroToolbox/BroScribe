//! The Actions route owns cross-meeting reads, selection and status Undo.

pub(super) mod data;
mod editor;
mod filter_picker;
mod render;
#[cfg(test)]
pub(crate) mod tests;

use std::time::Duration;

use broscribe_core::schema::ActionStatus;
use broscribe_core::{MeetingId, PersonId};
use gpui::component::input::{InputEvent, InputState};

use crate::ui::kit::{DateField, DateFieldEvent};
use gpui::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, IntoElement as _, KeyDownEvent,
    ListAlignment, ListState, Subscription, Task, Window,
};

use self::data::{Due, Edit, Filters, Key, Results, Source, Status};
use crate::i18n::{self, Key as CopyKey, PluralKey};
use crate::state::{AppEvent, AppState, Route, SummarySettingsSection};
use crate::ui::{MainWindow, kit};
use editor::Editor;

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
        let mut count = None;
        let menu = cx.observe_in(&view, window, move |main, view, window, cx| {
            main.publish_menu(window, cx);
            let next = view.read(cx).results.as_ref().map(|r| r.open_count);
            if next != count && matches!(view.read(cx).state.read(cx).route(), Route::Actions) {
                count = next;
                cx.notify();
            }
        });
        Self {
            view,
            search_words: None,
            _menu: menu,
        }
    }

    pub(crate) fn new_action_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.view.read(cx).new_action_focus.clone()
    }

    pub(crate) fn begin(
        &self,
        meeting: Option<MeetingId>,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) {
        self.view
            .update(cx, |view, cx| view.begin(None, meeting, window, cx));
    }

    pub(crate) fn show_today(
        &self,
        due_today: bool,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) {
        let mut filters = Filters::default();
        if due_today {
            filters.due = Due::Today;
            filters.status = Status::Open;
        }
        self.view
            .update(cx, |view, cx| view.arrive(filters, due_today, window, cx));
    }

    pub(crate) fn show_linked(
        &self,
        meeting: Option<MeetingId>,
        owner: Option<PersonId>,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) {
        // The meeting filter sits behind Filters.
        let advanced = meeting.is_some();
        let filters = Filters {
            meeting,
            owner,
            ..Default::default()
        };
        self.view
            .update(cx, |view, cx| view.arrive(filters, advanced, window, cx));
    }

    pub(crate) fn open_count(&self, cx: &gpui::App) -> Option<String> {
        let view = self.view.read(cx);
        view.results
            .as_ref()
            .map(|results| i18n::plural(PluralKey::ActionsOpenCount, results.open_count as u64, cx))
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
                view.resume_focus = None;
                view.pane = Pane::Actions;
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
    Actions,
    Decisions,
}

impl Pane {
    fn slot(self) -> usize {
        match self {
            Self::Actions => 0,
            Self::Decisions => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    ActionGroup(ActionStatus),
    Footer,
    Action(usize),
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
    new_action_focus: FocusHandle,
    words: Entity<InputState>,
    dates: Entity<DateField>,
    filters: Filters,
    results: Option<Results>,
    rows: [Vec<Row>; 2],
    panes: [ListPane; 2],
    pane: Pane,
    editor: Option<Editor>,
    advanced: bool,
    locale: i18n::Locale,
    resume_focus: Option<Pane>,
    active: bool,
    revisions: (u64, u64),
    /// Who receives summaries, as last drawn.
    receivers: String,
    results_revision: Option<(u64, u64)>,
    read: Option<Task<()>>,
    day_watch: Option<Task<()>>,
    read_error: Option<CopyKey>,
    write: Option<Task<()>>,
    undo: Option<UndoOffer>,
    undo_generation: u64,
    outcome: Option<(kit::StatusKind, CopyKey)>,
    reveal_after_edit: bool,
    edit_pane: Option<Pane>,
    source: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ActionsView {
    fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let locale = i18n::locale(cx);
        let words = cx
            .new(|cx| InputState::new(window, cx).placeholder(i18n::t(CopyKey::ActionsWords, cx)));
        let dates = cx.new(|cx| {
            DateField::range(
                "actions-dates",
                i18n::t(CopyKey::ActionsDateRange, cx),
                i18n::t(CopyKey::ActionsWhen, cx),
                window,
                cx,
            )
            .presets(move |today| date_presets(locale, today))
        });
        let revisions = Self::revisions(state.read(cx));
        let subscriptions = vec![
            cx.observe_global_in::<i18n::ActiveLocale>(window, |this, window, cx| {
                let locale = i18n::locale(cx);
                this.locale = locale;
                this.words.update(cx, |input, cx| {
                    input.set_placeholder(i18n::t(CopyKey::ActionsWords, cx), window, cx)
                });
                this.dates.update(cx, |dates, cx| {
                    dates.relabel_range(
                        i18n::t(CopyKey::ActionsDateRange, cx),
                        i18n::t(CopyKey::ActionsWhen, cx),
                        move |today| date_presets(locale, today),
                        cx,
                    )
                });
                if let Some(editor) = &this.editor {
                    editor.text.update(cx, |input, cx| {
                        input.set_placeholder(i18n::t(CopyKey::ActionsWhat, cx), window, cx)
                    });
                    editor.date.update(cx, |date, cx| {
                        date.relabel(
                            i18n::t(CopyKey::ActionsDue, cx),
                            i18n::t(CopyKey::MeetingActionChooseDate, cx),
                            cx,
                        )
                    });
                }
                this.results_revision = None;
                if this.active {
                    this.read(true, false, cx);
                }
            }),
            cx.observe(&state, |this, state, cx| {
                let revisions = Self::revisions(state.read(cx));
                if revisions != this.revisions {
                    this.revisions = revisions;
                    if this.active {
                        this.read(true, false, cx);
                    }
                }
                // The empty page names who receives summaries, which can
                // change in Settings, another window.
                let receivers = state.read(cx).summary_receiver_names(this.locale);
                if receivers != this.receivers {
                    this.receivers = receivers;
                    cx.notify();
                }
            }),
            cx.subscribe(&words, |this, _, event, cx| match event {
                InputEvent::Change => this.words_changed(true, cx),
                InputEvent::PressEnter { .. } if this.read.is_some() => this.read(false, false, cx),
                _ => {}
            }),
            cx.subscribe(&dates, |this, dates, _: &DateFieldEvent, cx| {
                let kit::DateSelection::Range(next) = dates.read(cx).date(cx) else {
                    return;
                };
                if next != this.filters.dates {
                    this.filters.dates = next;
                    this.filter_changed(false, cx);
                }
            }),
        ];
        let mut view = Self {
            state,
            new_action_focus: cx.focus_handle(),
            words,
            dates,
            filters: Filters::default(),
            results: None,
            rows: Default::default(),
            pane: Pane::Actions,
            editor: None,
            advanced: false,
            locale,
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
            receivers: String::new(),
            results_revision: None,
            read: None,
            day_watch: None,
            read_error: None,
            write: None,
            undo: None,
            undo_generation: 0,
            outcome: None,
            reveal_after_edit: false,
            edit_pane: None,
            source: None,
            _subscriptions: subscriptions,
        };
        // A list that takes focus shows its selected row: Enter and Space
        // act on it, which must not happen out of view.
        for pane in [Pane::Actions, Pane::Decisions] {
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
            // A window can stay on Actions overnight. Only refresh the
            // filters, labels and editor when the local date changes.
            let mut day = chrono::Local::now().date_naive();
            self.day_watch = Some(cx.spawn(async move |view, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    let now = chrono::Local::now().date_naive();
                    if day != now {
                        day = now;
                        if view
                            .update(cx, |view, cx| view.read(true, false, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }));
            if !keep_focus {
                if let Some(pane) = self.resume_focus.take() {
                    self.pane = pane;
                    self.panes[pane.slot()].focus.focus(window, cx);
                } else {
                    self.focus_words(window, cx);
                }
            }
        } else {
            self.day_watch = None;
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
        self.set_filters(Filters::default(), window, cx);
        self.focus_words(window, cx);
    }

    fn set_filters(&mut self, filters: Filters, window: &mut Window, cx: &mut Context<Self>) {
        self.filters = filters;
        self.dates.update(cx, |date, cx| {
            date.set_date(kit::DateSelection::Range(None), window, cx)
        });
        self.words
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.filter_changed(false, cx);
    }

    /// Another page opens Actions with these filters. The rows of the filters
    /// before go at once, so a slow or failed read never shows them.
    fn arrive(
        &mut self,
        filters: Filters,
        advanced: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pane = Pane::Actions;
        self.advanced = advanced;
        self.resume_focus = None;
        self.results = None;
        self.rows = Default::default();
        for pane in &self.panes {
            pane.list.reset(0);
        }
        self.set_filters(filters, window, cx);
    }

    fn read(&mut self, refresh: bool, debounce: bool, cx: &mut Context<Self>) {
        self.read_error = None;
        let library = self.state.read(cx).library().clone();
        let filters = self.filters.clone();
        let revision = self.revisions;
        let pending = Some((kit::StatusKind::Attention, CopyKey::ActionsSavedPending));
        let check_repair = *self.last_write_notice() == pending;
        let catalog = if refresh || check_repair || self.results_revision != Some(revision) {
            None
        } else {
            self.results.as_ref().map(|results| results.catalog.clone())
        };
        let executor = cx.background_executor().clone();
        let locale = self.locale;
        self.read = Some(cx.spawn(async move |weak, cx| {
            if debounce {
                executor.timer(DEBOUNCE).await;
            }
            let (results, repaired) = executor
                .spawn(async move {
                    let results = data::read_in(&library, &filters, catalog, locale);
                    // A read can repair manual actions but still return stale meeting rows.
                    let repaired = check_repair
                        && results.is_ok()
                        && broscribe_core::index::Index::health_for(&library)
                            .is_ok_and(|health| health.is_current());
                    (results, repaired)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.read = None;
                match results {
                    Ok(results) => {
                        if revision == Self::revisions(this.state.read(cx)) {
                            if repaired && *this.last_write_notice() == pending {
                                *this.last_write_notice() = None;
                            }
                            if let Some(editor) = this.editor.as_mut() {
                                editor.initial_owner(&results.catalog);
                            }
                        }
                        if results.catalog.is_empty() {
                            (this.state).update(cx, |state, cx| state.ask_summary_receivers(cx));
                        }
                        this.results = Some(results);
                        this.results_revision = Some(revision);
                        this.rebuild();
                        // An edit can move a row across groups or sort order while the
                        // list keeps keyboard focus. Reveal that move only once.
                        if std::mem::take(&mut this.reveal_after_edit) && this.pane == Pane::Actions
                        {
                            this.show_selection(Pane::Actions, cx);
                        }
                    }
                    Err(error) => this.read_error = Some(data::failure_key(&error)),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn rebuild(&mut self) {
        let Some(results) = &self.results else { return };
        let mut actions = Vec::new();
        let mut previous = None;
        for (index, item) in results.actions.iter().enumerate() {
            let group = item.status;
            if previous != Some(group) {
                actions.push(Row::ActionGroup(group));
                previous = Some(group);
            }
            actions.push(Row::Action(index));
        }
        actions.push(Row::Footer);
        let mut decisions = Vec::new();
        let mut previous = None;
        for (index, item) in results.decisions.iter().enumerate() {
            if previous != Some(&item.meeting_id) {
                decisions.push(Row::DecisionMeeting(index));
                previous = Some(&item.meeting_id);
            }
            decisions.push(Row::Decision(index));
        }
        self.rows = [actions, decisions];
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
            Row::Action(i) => Some(Selection::Action(Key::from(results.actions[i].as_ref()))),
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
            "space" => {
                // Refresh can remove the selection or move it to another
                // group. Reveal an offscreen target before accepting a toggle.
                if !event.is_held
                    && let Some(i) = current
                    && let Row::Action(index) = rows[i]
                {
                    if kit::show_list_item(&self.panes[slot].list, i) {
                        cx.notify();
                    } else {
                        self.toggle(index, pane, window, cx);
                    }
                }
                cx.stop_propagation();
                return;
            }
            "enter" => {
                if let Some(source) = current
                    .or_else(first)
                    .and_then(|i| self.row_source(&rows[i]))
                {
                    self.open_source(source, pane, cx);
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
        if self.write.is_some() || self.editor.is_some() {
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
                && self.editor.is_none()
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
            self.pane = pane;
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
        self.outcome = Some((kit::StatusKind::Pending, CopyKey::CommonSaving));
        let job = cx.background_spawn(async move { data::write(&library, edit) });
        self.write = Some(cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |this, cx| {
                this.write = None;
                match result {
                    Ok(reverse) => {
                        this.reveal_after_edit = this.active;
                        this.undo_generation += 1;
                        this.undo = (!undoing).then_some(UndoOffer {
                            generation: this.undo_generation,
                            library: root,
                            edit: reverse,
                        });
                        let status = match next {
                            ActionStatus::Done => CopyKey::ActionsMarkedDone,
                            ActionStatus::Open => CopyKey::ActionsReopened,
                            ActionStatus::Dropped => CopyKey::ActionsDroppedNotice,
                        };
                        this.outcome = Some((kit::StatusKind::Done, status));
                        this.library_changed(cx);
                    }
                    Err(error) => {
                        if undoing && !matches!(error, broscribe_core::Error::LibraryBusy(_)) {
                            this.undo = None;
                        }
                        this.failed(&error, cx);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn library_changed(&self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.library_changed(
                &crate::watch::Changes {
                    index: true,
                    ..Default::default()
                },
                cx,
            );
        });
    }

    fn failed(&mut self, error: &broscribe_core::Error, cx: &mut Context<Self>) {
        self.outcome = Some(if let Some(key) = data::published_warning(error) {
            // The file did change. Never leave a duplicate submit or stale Undo available.
            self.undo = None;
            self.editor = None;
            self.results = None;
            self.library_changed(cx);
            (kit::StatusKind::Attention, key)
        } else {
            if self.active {
                self.read(true, false, cx);
            }
            (kit::StatusKind::Failed, data::failure_key(error))
        });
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

/// A picker value for the option or sentinel that `key` labels.
fn key_id(key: CopyKey) -> String {
    (key as usize).to_string()
}

fn date_presets(
    locale: i18n::Locale,
    today: chrono::NaiveDate,
) -> Vec<(gpui::SharedString, chrono::NaiveDate, chrono::NaiveDate)> {
    [
        (CopyKey::FormatToday, 0),
        (CopyKey::ActionsLastWeek, 6),
        (CopyKey::ActionsLastMonth, 29),
    ]
    .map(|(key, n)| {
        (
            i18n::t_in(locale, key).into(),
            today - chrono::Days::new(n),
            today,
        )
    })
    .into()
}
