//! Connect global Search to the existing main-window toolbar and history.

use gpui::component::input::InputEvent;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _,
    IntoElement as _, Subscription, Task, Window,
};

use crate::state::{AppEvent, AppState, Route};
use crate::ui::{HistoryEntry, MainWindow};
use crate::views::library::LibraryPlace;
use crate::views::search::{DEBOUNCE, SearchEvent, SearchView};

pub struct Surface {
    view: Entity<SearchView>,
    pending: Option<Task<()>>,
    subscriptions: Vec<Subscription>,
}

impl Surface {
    pub fn new(
        state: &Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) -> Self {
        let view = cx.new(|cx| SearchView::new(state.clone(), window, cx));
        let shell = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            let _ = shell.update(cx, |shell, cx| Self::attach_toolbar(shell, window, cx));
        });
        let subscriptions = vec![
            cx.subscribe_in(&view, window, |shell, _, event, window, cx| match event {
                SearchEvent::FocusToolbar => shell.focus_toolbar_search(window, cx),
                SearchEvent::Clear => shell.clear_toolbar_search(window, cx),
                SearchEvent::OpenTag(tag) => {
                    shell.go(Route::Meetings, cx);
                    shell.sync_route(window, cx);
                    shell.library.update(cx, |view, cx| {
                        view.show_tag_meetings(tag.clone(), window, cx);
                    });
                }
                SearchEvent::OpenActions(words) => {
                    // Filters first: showing the page then reads once.
                    shell.actions.show_search(words.clone(), window, cx);
                    shell.go(Route::Actions, cx);
                    shell.sync_route(window, cx);
                }
                SearchEvent::OpenGenerated(id, tab) => {
                    // The section, not the usual page entry, takes the focus.
                    shell.list_selection = true;
                    shell.go(Route::meeting(id.clone()), cx);
                    shell.sync_route(window, cx);
                    if let Some((shown, meeting)) = &shell.meeting
                        && shown == id
                    {
                        meeting.update(cx, |view, cx| view.open_generated(*tab, window, cx));
                    }
                }
            }),
            cx.subscribe_in(state, window, |shell, _, event: &AppEvent, window, cx| {
                if let AppEvent::ForgetSearches = event {
                    Self::forget_searches(shell, window, cx);
                }
                if let AppEvent::OpenMatchedMeetingLine {
                    id,
                    segment,
                    snippet,
                } = event
                {
                    // The transcript jump, rather than the usual page entry,
                    // will set the focus as soon as the line is available.
                    if shell.last_route.as_ref() != Some(shell.state.read(cx).route()) {
                        shell.list_selection = true;
                    }
                    shell.sync_route(window, cx);
                    if let Some((shown, meeting)) = &shell.meeting
                        && shown == id
                    {
                        meeting.update(cx, |view, cx| {
                            view.open_library_match(*segment, snippet, true, window, cx);
                        });
                    }
                }
            }),
        ];
        Self {
            view,
            pending: None,
            subscriptions,
        }
    }

    pub fn sync(&mut self, route: &Route, window: &mut Window, cx: &mut Context<MainWindow>) {
        self.pending = None;
        if let Route::Search { query } = route {
            self.view
                .update(cx, |view, cx| view.show(query.clone(), window, cx));
            if !self.view.read(cx).toolbar_focused(window) {
                self.view.read(cx).focus_handle().focus(window, cx);
            }
        }
    }

    /// The choice is turned off last: until then, any read is by keywords.
    fn forget_searches(shell: &mut MainWindow, window: &mut Window, cx: &mut Context<MainWindow>) {
        // An input method may still deliver a word begun under the lock.
        if shell.toolbar_search.read(cx).is_composing() || shell.library.read(cx).is_composing(cx) {
            return;
        }
        shell.cancel_history_nav();
        shell.history_target = None;
        shell.search.pending = None;
        shell
            .library
            .update(cx, |view, cx| view.clear_text(window, cx));
        if matches!(shell.state.read(cx).route(), Route::Search { query } if !query.is_empty()) {
            // The same page without its words, not a new visit.
            let route = Route::Search {
                query: String::new(),
            };
            shell.history_target = Some(HistoryEntry {
                route: route.clone(),
                review_tab: None,
                list: None,
                meeting_dir: None,
            });
            shell.go(route, cx);
            shell.sync_route(window, cx);
        }
        shell
            .toolbar_search
            .update(cx, |input, cx| input.set_value("", window, cx));
        shell
            .search
            .view
            .update(cx, |view, cx| view.show(String::new(), window, cx));
        for history in [&mut shell.back, &mut shell.forward] {
            history.retain(|entry| !matches!(entry.route, Route::Search { .. }));
        }
        let entries = shell.back.iter_mut().chain(&mut shell.forward);
        entries
            .filter_map(|entry| entry.list.as_mut())
            .chain(&mut shell.last_meetings_place)
            .for_each(LibraryPlace::forget_text);
        shell
            .state
            .update(cx, |state, cx| state.set_keywords_only(false, cx));
    }

    pub(crate) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.view.read(cx).focus_handle()
    }

    pub fn render(&self, _: &App) -> AnyElement {
        self.view.clone().into_any_element()
    }

    pub fn open_screen(&self, window: &mut Window, cx: &mut App) {
        self.view
            .update(cx, |view, cx| view.toggle_screen(window, cx));
    }

    fn attach_toolbar(shell: &mut MainWindow, window: &mut Window, cx: &mut Context<MainWindow>) {
        let input = shell.toolbar_search.clone();
        let focus = input.read(cx).focus_handle(cx);
        shell
            .search
            .view
            .update(cx, |view, _| view.set_toolbar_focus(focus.clone()));
        let changes = cx.subscribe_in(
            &input,
            window,
            |shell, input, event: &InputEvent, window, cx| {
                let value = input.read(cx).value();
                let query = value.trim();
                match event {
                    InputEvent::Change => {
                        shell.search.pending = None;
                        if input.read(cx).focus_handle(cx).is_focused(window) {
                            Self::schedule(shell, query, cx);
                        }
                    }
                    InputEvent::PressEnter { .. } if !query.is_empty() => {
                        shell.search.pending = None;
                        shell.sync_route(window, cx);
                        shell
                            .search
                            .view
                            .update(cx, |view, cx| view.focus_first(window, cx));
                    }
                    _ => {}
                }
            },
        );
        let weak = cx.weak_entity();
        let window_id = window.window_handle().window_id();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            let enter = event.keystroke.key == "enter";
            if window.window_handle().window_id() != window_id
                || !focus.is_focused(window)
                || event.keystroke.modifiers.modified()
                || !(enter || event.keystroke.key == "down")
            {
                return;
            }
            let _ = weak.update(cx, |shell, cx| {
                let value = input.read(cx).value();
                let query = value.trim();
                if query.is_empty() {
                    if !enter {
                        return;
                    }
                    shell.clear_toolbar_search(window, cx);
                } else {
                    shell.go(
                        Route::Search {
                            query: query.to_owned(),
                        },
                        cx,
                    );
                    shell.sync_route(window, cx);
                    shell
                        .search
                        .view
                        .update(cx, |view, cx| view.focus_first(window, cx));
                }
                // Return submits even with the whole query selected. Do not
                // let the text input process it as a replacement newline.
                cx.stop_propagation();
                window.prevent_default();
            });
        });
        shell.search.subscriptions.extend([changes, keys]);
    }

    fn schedule(shell: &mut MainWindow, query: &str, cx: &mut Context<MainWindow>) {
        let current = shell.state.read(cx).route().clone();
        if query.is_empty()
            || matches!(&current, Route::Search { query: previous } if previous == query)
        {
            return;
        }
        let query = query.to_owned();
        shell.search.pending = Some(cx.spawn(async move |shell, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = shell.update(cx, |shell, cx| {
                if shell.state.read(cx).route() == &current
                    && shell.toolbar_search.read(cx).value().trim() == query
                {
                    shell.go(Route::Search { query }, cx);
                }
            });
        }));
    }

    #[cfg(test)]
    pub(crate) fn test_view(&self) -> &Entity<SearchView> {
        &self.view
    }
}
