//! Background-activity controller, page view, and accessible announcements leaf.

use std::collections::{BTreeMap, HashSet};

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, Styled as _, Subscription, Window, div,
};

use crate::state::{AppState, Route};
use crate::ui::{MainWindow, Spoken as _, kit};
use crate::views::import_sheet::ImportRuns;

mod actions;
mod model;
mod render;

pub(crate) use actions::{
    CleanupDismissKind, DISMISS_FOREIGN, DISMISS_LEGACY, DiscardReview, cleanup_feedback,
    cleanup_result_details, confirm_cleanup_dismissal, dismissal_details, dismissal_title,
};
pub(crate) use model::counts_for;
pub use model::{ActivityGroup, ActivitySummary, effective_core_ranks, summary};
#[cfg(test)]
pub(crate) use model::{failed_job_text, job_label};
pub(crate) use render::{
    ActivityCounts, cleanup_dismiss_kind, pending_removal_title, pending_removal_words,
    summary_text_in,
};

pub struct Surface {
    toolbar: Entity<ActivityToolbar>,
    page: Entity<ActivityPage>,
    announcements: Entity<ActivityAnnouncements>,
}

struct ActivityAnnouncements {
    last: Vec<(String, render::AnnouncementKind, String)>,
    _watch: Subscription,
}

impl ActivityAnnouncements {
    fn new(toolbar: &Entity<ActivityToolbar>, cx: &mut Context<Self>) -> Self {
        let last = render::announcement_rows(&model::rows(toolbar.read(cx), cx));
        let _watch = cx.observe(toolbar, |this, toolbar, cx| {
            let next = render::announcement_rows(&model::rows(toolbar.read(cx), cx));
            if next != this.last {
                this.last = next;
                cx.notify();
            }
        });
        Self { last, _watch }
    }
}

impl Render for ActivityAnnouncements {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let items = self.last.iter().map(|(id, kind, words)| {
            let role = match kind {
                render::AnnouncementKind::Alert => Role::Alert,
                render::AnnouncementKind::Status => Role::Status,
            };
            div()
                .id(format!("activity-announcement-{id}"))
                .absolute()
                .size_0()
                .spoken(role, words.clone())
        });
        div()
            .id("activity-announcements")
            .absolute()
            .size_0()
            .children(items)
    }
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
    pub fn new(state: &Entity<AppState>, cx: &mut Context<MainWindow>) -> Self {
        let toolbar = cx.new(|cx| ActivityToolbar::new(state.clone(), cx));
        let page = cx.new(|cx| ActivityPage::new(&toolbar, cx));
        let announcements = cx.new(|cx| ActivityAnnouncements::new(&toolbar, cx));
        Self {
            toolbar,
            page,
            announcements,
        }
    }

    pub fn sync(&mut self, route: &Route, _window: &mut Window, cx: &mut Context<MainWindow>) {
        self.toolbar.update(cx, |toolbar, cx| {
            if &toolbar.route != route {
                if matches!(toolbar.route, Route::Activity) && !matches!(route, Route::Activity) {
                    toolbar.feedback = None;
                    toolbar.feedback_details = None;
                }
                toolbar.route = route.clone();
                cx.notify();
            }
        });
    }

    pub fn render_announcements(&self) -> AnyElement {
        self.announcements.clone().into_any_element()
    }

    pub fn render_page(&self) -> AnyElement {
        self.page.clone().into_any_element()
    }

    pub(crate) fn page_focus(&self, cx: &App) -> FocusHandle {
        self.toolbar.read(cx).page_focus.clone()
    }

    #[cfg(test)]
    pub fn counts(&self, cx: &App) -> ActivityCounts {
        let toolbar = self.toolbar.read(cx);
        let rows = model::rows(toolbar, cx);
        ActivityCounts::from_rows(&rows)
    }

    #[cfg(test)]
    pub(crate) fn render_announcements_for_test(&self, window: &mut Window, cx: &mut gpui::App) {
        self.announcements.update(cx, |announcements, cx| {
            let _ = announcements.render(window, cx);
        });
    }

    #[cfg(test)]
    pub(crate) fn render_page_for_test(&self, window: &mut Window, cx: &mut gpui::App) {
        self.page.update(cx, |page, cx| {
            let _ = page.render(window, cx);
        });
    }
}

struct ActivityToolbar {
    state: Entity<AppState>,
    imports: Entity<ImportRuns>,
    route: Route,
    events: model::JobEvents,
    page_focus: FocusHandle,
    page_scroll: gpui::ScrollHandle,
    dismissal_focus: BTreeMap<String, FocusHandle>,
    discard_review_focus: BTreeMap<String, FocusHandle>,
    feedback: Option<(kit::StatusKind, String)>,
    feedback_details: Option<String>,
    _subscriptions: [Subscription; 3],
}

impl ActivityToolbar {
    fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let imports = ImportRuns::global(cx);
        let app = state.read(cx);
        let route = app.route().clone();
        let feed = app.activity().clone();
        let include_daemon = feed.read(cx).daemon_activity().is_some();
        let events = model::JobEvents::of(app, include_daemon);
        Self {
            _subscriptions: [
                cx.observe(&state, |toolbar, state, cx| {
                    let include_daemon = state
                        .read(cx)
                        .activity()
                        .read(cx)
                        .daemon_activity()
                        .is_some();
                    let next = model::JobEvents::of(state.read(cx), include_daemon);
                    if next != toolbar.events {
                        toolbar.events = next;
                        cx.notify();
                    }
                    toolbar.prefetch_missing_model_names(cx);
                }),
                cx.observe(&feed, |toolbar, feed, cx| {
                    let include_daemon = feed.read(cx).daemon_activity().is_some();
                    let next = model::JobEvents::of(toolbar.state.read(cx), include_daemon);
                    toolbar.events = next;
                    toolbar.prefetch_missing_model_names(cx);
                    cx.notify();
                }),
                cx.observe(&imports, |_, _, cx| cx.notify()),
            ],
            state,
            imports,
            route,
            events,
            page_focus: cx.focus_handle(),
            page_scroll: gpui::ScrollHandle::new(),
            dismissal_focus: BTreeMap::new(),
            discard_review_focus: BTreeMap::new(),
            feedback: None,
            feedback_details: None,
        }
    }

    fn prefetch_missing_model_names(&self, cx: &mut Context<Self>) {
        let missing_ids: Vec<String> = {
            let state = self.state.read(cx);
            let feed = state.activity().read(cx);
            let mut ids = Vec::new();
            for item in feed.items() {
                if let Some(id) = item.missing_model_id.as_deref()
                    && state.model_display_name(id).is_none()
                {
                    ids.push(id.to_owned());
                }
            }
            if let Some(failure) = self.events.job_failure_missing_model_id()
                && state.model_display_name(failure).is_none()
            {
                ids.push(failure.to_owned());
            }
            ids
        };
        if !missing_ids.is_empty() {
            self.state.update(cx, |state, cx| {
                for id in &missing_ids {
                    state.ensure_model_display_name(id, cx);
                }
            });
        }
    }

    fn sync_row_focus_handles(&mut self, rows: &[model::Row], cx: &mut Context<Self>) {
        let row_ids: HashSet<&str> = rows.iter().map(|row| row.item.id.as_str()).collect();
        self.dismissal_focus
            .retain(|id, _| row_ids.contains(id.as_str()));
        self.discard_review_focus
            .retain(|id, _| row_ids.contains(id.as_str()));
        if matches!(self.route, Route::Activity) {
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
}
