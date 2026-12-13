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
    model_names_revision: u64,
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
        let model_names_revision = app.model_display_names_revision();
        Self {
            _subscriptions: [
                cx.observe(&state, |toolbar, state, cx| {
                    let app = state.read(cx);
                    let include_daemon = app.activity().read(cx).daemon_activity().is_some();
                    let next = model::JobEvents::of(app, include_daemon);
                    let next_rev = app.model_display_names_revision();
                    if next != toolbar.events || next_rev != toolbar.model_names_revision {
                        toolbar.events = next;
                        toolbar.model_names_revision = next_rev;
                        cx.notify();
                    }
                    toolbar.prefetch_missing_model_names(cx);
                }),
                cx.observe(&feed, |toolbar, feed, cx| {
                    let include_daemon = feed.read(cx).daemon_activity().is_some();
                    let app = toolbar.state.read(cx);
                    let next = model::JobEvents::of(app, include_daemon);
                    toolbar.events = next;
                    toolbar.model_names_revision = app.model_display_names_revision();
                    toolbar.prefetch_missing_model_names(cx);
                    cx.notify();
                }),
                cx.observe(&imports, |_, _, cx| cx.notify()),
            ],
            state,
            imports,
            route,
            events,
            model_names_revision,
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
            if let Some(daemon) = feed.daemon_activity() {
                for stopped in &daemon.stopped {
                    let err = match &stopped.phase {
                        crate::jobs::activity::StoppedSessionPhase::Failed { error }
                        | crate::jobs::activity::StoppedSessionPhase::Retrying { error, .. } => {
                            error.as_deref()
                        }
                        _ => None,
                    };
                    if let Some(id) = err.and_then(broscribe_core::activity::model_missing_id)
                        && state.model_display_name(id).is_none()
                    {
                        ids.push(id.to_owned());
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::activity::{
        DaemonActivitySnapshot, QueueSnapshotState, StoppedSessionPhase, StoppedSessionSnapshot,
    };
    use crate::state::{AppState, AppStateInit};
    use broscribe_core::activity::{
        ActivityAction, ActivityCopyMeta, ActivityItem, ActivityKind, ActivityProgress,
        ActivityState, ActivityVerb,
    };
    use broscribe_core::config::Config;
    use broscribe_core::maintenance::ModeLease;
    use broscribe_platform::ResolvedPaths;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[gpui::test]
    fn p3a_model_display_names_revision_notifies_toolbar_and_stale_dismiss_rejected(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let paths = ResolvedPaths {
            data_dir: data_dir.clone(),
            cache_dir: dir.path().join("cache"),
            default_library_dir: dir.path().join("lib"),
            data_dir_overridden: true,
            data_dir_from_env: None,
            library_from_env: None,
        };
        let init = AppStateInit::new(
            paths,
            Config::default(),
            lib,
            PathBuf::from("/bin/true"),
            Arc::new(ModeLease::acquire(&data_dir, ModeLease::DEFAULT_WAIT).unwrap()),
        )
        .unwrap();
        let state = cx.new(|cx| AppState::new(init, cx));
        let feed = state.read_with(cx, |s, _| s.activity().clone());
        let toolbar = cx.new(|cx| ActivityToolbar::new(state.clone(), cx));

        let notifies = Arc::new(AtomicUsize::new(0));
        let notifies_ref = Arc::clone(&notifies);
        let _sub = cx.update(|cx| {
            cx.observe(&toolbar, move |_, _| {
                notifies_ref.fetch_add(1, Ordering::AcqRel);
            })
        });

        // Authorize a daemon-only stopped failure referencing a missing model.
        let sid = "s-missing-model";
        let final_id =
            broscribe_core::queue::JobId::for_key(broscribe_core::queue::RECORD_FINAL_KIND, sid)
                .to_string();
        feed.update(cx, |feed, cx| {
            feed.set_queue_snapshot_state_for_tests(
                QueueSnapshotState::Loaded {
                    queue_unreadable: false,
                    unreadable_job_ids: HashSet::new(),
                },
                cx,
            );
            feed.authorize_daemon_for_tests(
                DaemonActivitySnapshot {
                    stopped: vec![StoppedSessionSnapshot {
                        session_id: sid.into(),
                        title: Some("Model test".into()),
                        phase: StoppedSessionPhase::Failed {
                            error: Some("model missing: whisper-large-v3".into()),
                        },
                        stopped_at: chrono::Utc::now(),
                        stop_reason: None,
                        conflict_paths: None,
                        frozen_journal_folder: None,
                    }],
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        let before = notifies.load(Ordering::Acquire);

        // Updating model display names bumps revision and MUST notify ActivityToolbar
        // even though JobEvents did not change.
        state.update(cx, |s, cx| {
            s.set_model_display_name_for_tests("whisper-large-v3", "Whisper Large v3", cx);
        });
        cx.run_until_parked();
        assert!(
            notifies.load(Ordering::Acquire) > before,
            "ActivityToolbar must repaint when ModelDisplayNames resolves"
        );
        cx.update(|cx| {
            let rows = model::rows(toolbar.read(cx), cx);
            let row = rows.iter().find(|r| r.item.id == final_id).unwrap();
            assert!(
                row.item
                    .progress
                    .words
                    .contains("Whisper Large v3 isn't installed."),
                "resolved model display name should appear in daemon stopped row: {}",
                row.item.progress.words
            );
        });

        // Stale Operation::Dismiss and Operation::Item(ActivityVerb::Dismiss) on a
        // daemon-managed row must be rejected without mutating dismissed_job_failures.
        let daemon_item = ActivityItem {
            id: "j-daemon-managed".into(),
            kind: ActivityKind::Transcription,
            label: "Blocked recording".into(),
            meeting: None,
            target: None,
            state: ActivityState::Failed,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: "Recording couldn't be recovered automatically.".into(),
            },
            started_at: broscribe_core::schema::now(),
            failure_attempt: Some("queue:1".into()),
            needs_model: false,
            holds_only_copy: false,
            actions: vec![ActivityAction::app(ActivityVerb::Dismiss)],
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: Some("s-managed".into()),
            missing_model_id: None,
            copy_meta: Some(ActivityCopyMeta {
                daemon_managed_non_dismissible: true,
                ..Default::default()
            }),
        };
        feed.update(cx, |feed, cx| {
            feed.set_local_items("test-managed", vec![daemon_item], cx);
        });
        cx.run_until_parked();
        // Verify neither dismissible() nor has_durable_dismiss allows dismissal
        // even if an unstripped Dismiss action existed on a daemon-managed row.
        cx.update(|cx| {
            let rows = model::rows(toolbar.read(cx), cx);
            let row = rows
                .iter()
                .find(|r| r.item.id == "j-daemon-managed")
                .unwrap();
            assert!(!row.dismissible());
            assert!(!row.has_durable_dismiss);
        });
        // Verify state.dismiss_job_failure was never called.
        state.read_with(cx, |s, _| {
            assert!(!s.has_dismissed_job_failure("j-daemon-managed"));
        });
    }
}
