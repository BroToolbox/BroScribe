//! The Actions route owns cross-meeting reads, selection and status Undo.

pub(crate) mod data;
mod editor;
mod render;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;
use std::time::Duration;

use broscribe_core::schema::ActionStatus;
use broscribe_core::{MeetingId, PersonId};
use gpui::component::input::{InputEvent, InputState};

use crate::ui::kit::{DateField, DateFieldEvent};
use gpui::{
    AnyElement, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, IntoElement as _,
    KeyDownEvent, ListAlignment, ListState, Subscription, Task, Window,
};

use self::data::{Catalog, Due, Edit, Filters, Key, Results, Source, Status};
use crate::i18n::{self, Key as CopyKey, PluralKey};
use crate::state::{AppEvent, AppState, Route, SpokenLine, SummarySettingsSection};
use crate::ui::{MainWindow, kit};
use editor::Editor;

const DEBOUNCE: Duration = Duration::from_millis(250);

pub(crate) struct Surface {
    view: Entity<ActionsView>,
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
        Self { view, _menu: menu }
    }

    pub(crate) fn new_action_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.view.read(cx).new_action_focus.clone()
    }

    pub(crate) fn begin(
        &self,
        meeting: Option<MeetingId>,
        line: Option<SpokenLine>,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) {
        self.view
            .update(cx, |view, cx| view.begin(None, meeting, line, window, cx));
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

    pub(crate) fn show_search(
        &self,
        words: String,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) {
        let filters = Filters {
            words,
            ..Default::default()
        };
        self.view
            .update(cx, |view, cx| view.arrive(filters, false, window, cx));
    }

    pub(crate) fn follow_day(&self, cx: &mut Context<MainWindow>) {
        self.view.update(cx, |view, cx| {
            if view.active {
                view.read(false, cx);
            }
        });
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
        self.view.update(cx, |view, cx| {
            view.show(matches!(route, Route::Actions), keep_focus, window, cx);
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
    read_error: Option<CopyKey>,
    write: Option<Task<()>>,
    undo: Option<UndoOffer>,
    undo_generation: u64,
    outcome: Option<(kit::StatusKind, CopyKey)>,
    copy_notice: Option<(Pane, usize)>,
    reveal_after_edit: bool,
    edit_pane: Option<Pane>,
    /// Kept while other filters arrive: it is checked at every read.
    catalog: Option<Arc<Catalog>>,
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
                    this.read(false, cx);
                }
            }),
            cx.observe(&state, |this, state, cx| {
                let revisions = Self::revisions(state.read(cx));
                if revisions != this.revisions {
                    this.revisions = revisions;
                    if this.active {
                        this.read(false, cx);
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
                InputEvent::PressEnter { .. } if this.read.is_some() => this.read(false, cx),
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
            read_error: None,
            write: None,
            undo: None,
            undo_generation: 0,
            outcome: None,
            copy_notice: None,
            reveal_after_edit: false,
            edit_pane: None,
            catalog: None,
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
            self.read(false, cx);
            if !keep_focus {
                if let Some(pane) = self.resume_focus.take() {
                    self.set_pane(pane);
                    self.panes[pane.slot()].focus.focus(window, cx);
                } else {
                    self.focus_words(window, cx);
                }
            }
        } else {
            self.read = None;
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
        self.copy_notice = None;
        for pane in &mut self.panes {
            pane.selected = None;
            pane.list.scroll_to(gpui::ListOffset::default());
        }
        if self.active {
            self.read(debounce, cx);
        }
        cx.notify();
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_filters(Filters::default(), window, cx);
        self.focus_words(window, cx);
    }

    fn set_filters(&mut self, filters: Filters, window: &mut Window, cx: &mut Context<Self>) {
        let dates = filters.dates;
        let words = filters.words.clone();
        self.filters = filters;
        self.dates.update(cx, |date, cx| {
            date.set_date(kit::DateSelection::Range(dates), window, cx)
        });
        self.words
            .update(cx, |input, cx| input.set_value(words, window, cx));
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
        self.set_pane(Pane::Actions);
        self.advanced = advanced;
        self.copy_notice = None;
        self.resume_focus = None;
        self.results = None;
        self.rows = Default::default();
        for pane in &self.panes {
            pane.list.reset(0);
        }
        self.set_filters(filters, window, cx);
    }

    fn read(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.read_error = None;
        let library = self.state.read(cx).library().clone();
        let filters = self.filters.clone();
        let revision = self.revisions;
        let pending = Some((kit::StatusKind::Attention, CopyKey::ActionsSavedPending));
        let check_repair = *self.last_write_notice() == pending;
        let catalog = self.catalog.clone();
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
                        this.catalog = Some(results.catalog.clone());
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
                    Err(error) => {
                        this.copy_notice = None;
                        this.read_error = Some(data::failure_key(&error));
                    }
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
            Row::Action(i) => Source::action(&results.actions[i]),
            Row::Decision(i) => {
                let item = &results.decisions[i];
                Some(Source {
                    meeting: item.meeting_id.clone(),
                    action: false,
                    id: item.decision_id.clone(),
                    at: Some(item.at_s),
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
        self.resume_focus = Some(pane);
        self.state
            .update(cx, |state, cx| state.open_source(source, cx));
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
            self.set_pane(pane);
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
                self.read(false, cx);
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

    pub(super) fn set_pane(&mut self, pane: Pane) {
        if self.pane != pane {
            self.pane = pane;
            self.copy_notice = None;
        }
    }

    pub(super) fn can_copy_list(&self) -> bool {
        if self.read.is_some() || self.read_error.is_some() {
            return false;
        }
        self.results
            .as_ref()
            .is_some_and(|results| match self.pane {
                Pane::Actions => !results.actions.is_empty(),
                Pane::Decisions => !results.decisions.is_empty(),
            })
    }

    fn copy_list(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.can_copy_list() {
            return;
        }
        let Some(results) = self.results.as_ref() else {
            return;
        };
        let (count, text) = match self.pane {
            Pane::Actions => (
                results.actions.len(),
                format_visible_actions(self.locale, &results.actions, &results.catalog),
            ),
            Pane::Decisions => (
                results.decisions.len(),
                format_visible_decisions(self.locale, &results.decisions, &results.catalog),
            ),
        };
        if count == 0 || text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copy_notice = Some((self.pane, count));
        cx.notify();
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn person_label(
    locale: i18n::Locale,
    catalog: &Catalog,
    person_id: Option<&PersonId>,
    fallback: Option<&str>,
) -> Option<String> {
    person_id
        .and_then(|id| catalog.by_person.get(id))
        .and_then(|&index| {
            let person = &catalog.people[index];
            let name = one_line(&person.name);
            if !name.is_empty() {
                Some(name)
            } else if person.is_self {
                Some(i18n::t_in(locale, CopyKey::ActionsMe).to_owned())
            } else {
                None
            }
        })
        .or_else(|| fallback.map(one_line).filter(|name| !name.is_empty()))
}

fn format_visible_actions(
    locale: i18n::Locale,
    actions: &[Arc<broscribe_core::index::ActionItem>],
    catalog: &Catalog,
) -> String {
    use broscribe_core::follow_up::{TaskDraft, format_task_list_with};

    if actions.is_empty() {
        return String::new();
    }
    let drafts: Vec<TaskDraft> = actions
        .iter()
        .map(|item| TaskDraft {
            title: item.text.clone(),
            owner: person_label(
                locale,
                catalog,
                item.owner_person_id.as_ref(),
                item.owner.as_deref(),
            ),
            due: item.due.map(|date| date.to_string()),
        })
        .collect();
    let formatted = format_task_list_with(&drafts, |due| {
        let date = due
            .parse()
            .map(|day| crate::ui::format::month_day_year(locale, day))
            .unwrap_or_else(|_| due.to_owned());
        i18n::fmt_in(locale, CopyKey::FormatDueOn, &[("date", &date)])
    });
    actions
        .iter()
        .zip(formatted.lines())
        .map(|(item, base)| {
            let mut line = match item.status {
                ActionStatus::Open => base.to_owned(),
                ActionStatus::Done => base
                    .strip_prefix("- [ ] ")
                    .map_or_else(|| base.to_owned(), |rest| format!("- [x] {rest}")),
                ActionStatus::Dropped => base.strip_prefix("- [ ] ").map_or_else(
                    || base.to_owned(),
                    |rest| {
                        format!(
                            "- [ ] [{}] {rest}",
                            i18n::t_in(locale, CopyKey::ActionsDropped)
                        )
                    },
                ),
            };
            if item.meeting_id.is_some() {
                let meeting = one_line(data::meeting_title(item.meeting_title.as_deref(), locale));
                if !meeting.is_empty() {
                    line.push_str(" — ");
                    line.push_str(&meeting);
                }
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_visible_decisions(
    locale: i18n::Locale,
    decisions: &[Arc<broscribe_core::index::DecisionItem>],
    catalog: &Catalog,
) -> String {
    if decisions.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut previous: Option<&MeetingId> = None;
    for item in decisions {
        if previous != Some(&item.meeting_id) {
            if previous.is_some() {
                out.push('\n');
            }
            let title = one_line(data::meeting_title(item.meeting_title.as_deref(), locale));
            let date = crate::ui::format::local_date_in(locale, &item.started_at);
            out.push_str(&format!("{title} ({date})\n"));
            previous = Some(&item.meeting_id);
        }
        let text = one_line(&item.text);
        match person_label(
            locale,
            catalog,
            item.by_person_id.as_ref(),
            item.by.as_deref(),
        ) {
            Some(who) => out.push_str(&format!("- {text} ({who})\n")),
            None => out.push_str(&format!("- {text}\n")),
        }
    }
    out.trim_end_matches('\n').to_owned()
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
