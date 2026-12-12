//! The toolbar's background-activity surface.

use std::{cell::Cell, collections::BTreeMap, rc::Rc};

use gpui::base::ElementExt as _;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, Entity, FocusHandle, IntoElement,
    Pixels, Render, Styled as _, Subscription, Window, div,
};

use crate::state::{AppState, Route};
use crate::ui::{MainWindow, kit};
use crate::views::import_sheet::ImportRuns;

mod actions;
mod model;
mod render;

pub(crate) use actions::{
    CleanupDismissKind, DISMISS_FOREIGN, DISMISS_LEGACY, DiscardReview, cleanup_feedback,
    cleanup_result_details, confirm_cleanup_dismissal, dismissal_details, dismissal_title,
};
pub(crate) use model::counts_for;
#[cfg(test)]
pub(crate) use model::{failed_job_text, job_label};
pub(crate) use render::{
    ActivityCounts, cleanup_dismiss_kind, pending_removal_title, pending_removal_words,
    summary_text,
};

pub struct Surface {
    toolbar: Entity<ActivityToolbar>,
    page: Entity<ActivityPage>,
}

struct ActivityPage {
    toolbar: Entity<ActivityToolbar>,
    _watch: Subscription,
}

impl ActivityPage {
    fn new(toolbar: &Entity<ActivityToolbar>, cx: &mut Context<Self>) -> Self {
        let _watch = cx.observe(toolbar, |_, _, cx| cx.notify());
        Self {
            toolbar: toolbar.clone(),
            _watch,
        }
    }
}

impl Render for ActivityPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.toolbar.update(cx, |toolbar, cx| {
            let rows = model::rows(toolbar, cx);
            toolbar.sync_row_focus_handles(&rows, cx);
            render::render_page(toolbar, &rows, cx)
        })
    }
}

impl Surface {
    pub fn new(
        state: &Entity<AppState>,
        toolbar_fallback: FocusHandle,
        cx: &mut Context<MainWindow>,
    ) -> Self {
        let toolbar = cx.new(|cx| ActivityToolbar::new(state.clone(), toolbar_fallback, cx));
        let page = cx.new(|cx| ActivityPage::new(&toolbar, cx));
        Self { toolbar, page }
    }

    pub fn sync(&mut self, route: &Route, window: &mut Window, cx: &mut Context<MainWindow>) {
        self.toolbar.update(cx, |toolbar, cx| {
            if &toolbar.route != route {
                toolbar.route = route.clone();
                toolbar.feedback = None;
                toolbar.feedback_details = None;
                toolbar.keep_open_for_removal = false;
                toolbar.popover.dismiss(window, cx);
                cx.notify();
            }
        });
    }

    pub fn render_toolbar(&self, _window: &Window, _cx: &Context<MainWindow>) -> AnyElement {
        self.toolbar.clone().into_any_element()
    }

    pub fn render_page(&self) -> AnyElement {
        self.page.clone().into_any_element()
    }

    pub(crate) fn page_focus(&self, cx: &App) -> FocusHandle {
        self.toolbar.read(cx).page_focus.clone()
    }

    pub fn counts(&self, cx: &App) -> ActivityCounts {
        let toolbar = self.toolbar.read(cx);
        let rows = model::rows(toolbar, cx);
        ActivityCounts::from_rows(&rows)
    }

    pub(crate) fn track_content(&self, content: Div, cx: &App) -> Div {
        let toolbar = self.toolbar.read(cx);
        let bounds = toolbar.content_bounds.clone();
        let open = toolbar.popover.is_open(cx);
        content.on_prepaint(move |area, window, cx| {
            if bounds.replace(Some(area)) != Some(area) && open {
                window.defer(cx, |window, _| window.refresh());
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn opener(&self, cx: &gpui::App) -> FocusHandle {
        self.toolbar.read(cx).opener.clone()
    }

    #[cfg(test)]
    pub(crate) fn close_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.toolbar.read(cx).close_focus.clone()
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self, cx: &gpui::App) -> bool {
        self.toolbar.read(cx).popover.is_open(cx)
    }

    #[cfg(test)]
    pub(crate) fn toggle_for_test(&self, window: &mut Window, cx: &mut gpui::App) {
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.toggle(window, cx));
    }

    #[cfg(test)]
    pub(crate) fn render_for_test(&self, window: &mut Window, cx: &mut gpui::App) {
        self.toolbar.update(cx, |toolbar, cx| {
            let _ = toolbar.render(window, cx);
        });
    }
}

struct ActivityToolbar {
    state: Entity<AppState>,
    imports: Entity<ImportRuns>,
    route: Route,
    events: model::JobEvents,
    opener: FocusHandle,
    page_focus: FocusHandle,
    toolbar_fallback: FocusHandle,
    close_focus: FocusHandle,
    dismissal_focus: BTreeMap<String, FocusHandle>,
    discard_review_focus: BTreeMap<String, FocusHandle>,
    content_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    popover: kit::KitPopover,
    feedback: Option<(kit::StatusKind, String)>,
    feedback_details: Option<String>,
    keep_open_for_removal: bool,
    _subscriptions: [Subscription; 3],
}

impl ActivityToolbar {
    fn new(state: Entity<AppState>, toolbar_fallback: FocusHandle, cx: &mut Context<Self>) -> Self {
        let imports = ImportRuns::global(cx);
        let app = state.read(cx);
        let route = app.route().clone();
        let events = model::JobEvents::of(app);
        let feed = app.activity().clone();
        let opener = cx.focus_handle();
        let content_bounds = Rc::new(Cell::new(None));
        Self {
            _subscriptions: [
                cx.observe(&state, |toolbar, state, cx| {
                    let next = model::JobEvents::of(state.read(cx));
                    if next != toolbar.events {
                        toolbar.events = next;
                        cx.notify();
                    }
                }),
                cx.observe(&feed, |_, _, cx| cx.notify()),
                cx.observe(&imports, |_, _, cx| cx.notify()),
            ],
            state,
            imports,
            route,
            events,
            popover: kit::KitPopover::new(opener.clone(), cx)
                .width(gpui::rems(26.))
                .align_end()
                .keyboard_scroll()
                .within_content(content_bounds.clone()),
            content_bounds,
            opener,
            page_focus: cx.focus_handle(),
            toolbar_fallback,
            close_focus: cx.focus_handle(),
            dismissal_focus: BTreeMap::new(),
            discard_review_focus: BTreeMap::new(),
            feedback: None,
            feedback_details: None,
            keep_open_for_removal: false,
        }
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.route, Route::Activity) {
            self.page_focus.focus(window, cx);
            return;
        }
        self.feedback = None;
        self.feedback_details = None;
        self.keep_open_for_removal = false;
        self.popover.toggle(window, cx);
        cx.notify();
    }

    fn sync_row_focus_handles(&mut self, rows: &[model::Row], cx: &mut Context<Self>) {
        self.dismissal_focus
            .retain(|id, _| rows.iter().any(|row| row.item.id == *id));
        self.discard_review_focus
            .retain(|id, _| rows.iter().any(|row| row.item.id == *id));
        if self.popover.is_open(cx) || matches!(self.route, Route::Activity) {
            for row in rows {
                if row.item.confirmation
                    == Some(broscribe_core::activity::ActivityConfirmation::Discard)
                {
                    self.discard_review_focus
                        .entry(row.item.id.clone())
                        .or_insert_with(|| cx.focus_handle());
                }
                if row.item.actions.iter().any(|action| {
                    action.verb == broscribe_core::activity::ActivityVerb::Discard
                        || action.dismisses_foreign_cleanup()
                        || action.keeps_discard()
                }) {
                    self.dismissal_focus
                        .entry(row.item.id.clone())
                        .or_insert_with(|| cx.focus_handle());
                }
            }
        }
    }

    fn hide(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.popover.is_open(cx) || self.opener.is_focused(window) {
            self.popover.dismiss_to(&self.toolbar_fallback, window, cx);
        }
    }
}

impl Render for ActivityToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = model::rows(self, cx);
        self.sync_row_focus_handles(&rows, cx);
        if !rows.is_empty() || (self.keep_open_for_removal && self.popover.is_open(cx)) {
            render::toolbar(self, &rows, window, cx)
        } else {
            self.hide(window, cx);
            div().hidden().into_any_element()
        }
    }
}
