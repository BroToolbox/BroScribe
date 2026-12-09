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
    DISMISS_FOREIGN, DISMISS_LEGACY, DiscardReview, cleanup_feedback, cleanup_result_details,
    confirm_cleanup_dismissal, dismissal_details, dismissal_title,
};
#[cfg(test)]
pub(crate) use model::{failed_job_text, job_label};
pub(crate) use render::{cleanup_dismiss_label, pending_removal_title, pending_removal_words};

pub struct Surface(Entity<ActivityToolbar>);

impl Surface {
    pub fn new(
        state: &Entity<AppState>,
        _window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) -> Self {
        Self(cx.new(|cx| ActivityToolbar::new(state.clone(), cx)))
    }

    pub fn sync(&mut self, route: &Route, window: &mut Window, cx: &mut Context<MainWindow>) {
        self.0.update(cx, |toolbar, cx| {
            if &toolbar.route != route {
                toolbar.route = route.clone();
                toolbar.popover.dismiss(window, cx);
            }
        });
    }

    pub fn render_toolbar(&self, _window: &Window, _cx: &Context<MainWindow>) -> AnyElement {
        self.0.clone().into_any_element()
    }

    pub(crate) fn track_content(&self, content: Div, cx: &App) -> Div {
        let toolbar = self.0.read(cx);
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
        self.0.read(cx).opener.clone()
    }

    #[cfg(test)]
    pub(crate) fn close_focus(&self, cx: &gpui::App) -> FocusHandle {
        self.0.read(cx).close_focus.clone()
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self, cx: &gpui::App) -> bool {
        self.0.read(cx).popover.is_open(cx)
    }

    #[cfg(test)]
    pub(crate) fn toggle_for_test(&self, window: &mut Window, cx: &mut gpui::App) {
        self.0.update(cx, |toolbar, cx| toolbar.toggle(window, cx));
    }

    #[cfg(test)]
    pub(crate) fn render_for_test(&self, window: &mut Window, cx: &mut gpui::App) {
        self.0.update(cx, |toolbar, cx| {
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
    fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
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
            close_focus: cx.focus_handle(),
            dismissal_focus: BTreeMap::new(),
            discard_review_focus: BTreeMap::new(),
            feedback: None,
            feedback_details: None,
            keep_open_for_removal: false,
        }
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.feedback = None;
        self.feedback_details = None;
        self.keep_open_for_removal = false;
        self.popover.toggle(window, cx);
        cx.notify();
    }

    fn hide(&self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.popover.is_open(cx);
        if open || self.opener.is_focused(window) {
            self.popover.dismiss(window, cx);
            let opener = self.opener.clone();
            window.on_next_frame(move |window, cx| {
                if opener.is_focused(window) || window.focused(cx).is_none() {
                    // The opener has left the toolbar. GPUI advances from
                    // a missing focus handle to the first installed tab stop.
                    window.focus_next(cx);
                }
            });
        }
    }
}

impl Render for ActivityToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = model::rows(self, cx);
        self.dismissal_focus
            .retain(|id, _| rows.iter().any(|row| row.item.id == *id));
        self.discard_review_focus
            .retain(|id, _| rows.iter().any(|row| row.item.id == *id));
        if self.popover.is_open(cx) {
            for row in &rows {
                if row.item.label == broscribe_core::activity::DISCARD_NEEDS_CONFIRMATION {
                    self.discard_review_focus
                        .entry(row.item.id.clone())
                        .or_insert_with(|| cx.focus_handle());
                }
                if row
                    .item
                    .actions
                    .iter()
                    .any(|action| action.dismisses_foreign_cleanup() || action.keeps_discard())
                {
                    self.dismissal_focus
                        .entry(row.item.id.clone())
                        .or_insert_with(|| cx.focus_handle());
                }
            }
        }
        if !rows.is_empty() || (self.keep_open_for_removal && self.popover.is_open(cx)) {
            render::toolbar(self, &rows, window, cx)
        } else {
            self.hide(window, cx);
            div().hidden().into_any_element()
        }
    }
}
