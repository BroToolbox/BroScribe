//! Background-activity controller, page view, and accessible announcements leaf.

use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ListAlignment, ListState, ParentElement as _, Render, Role, Styled as _,
    Subscription, Task, Window, div, px,
};

use crate::i18n;
use crate::state::{AppState, Route};
use crate::ui::{MainWindow, Spoken as _};
use crate::views::import_sheet::ImportRuns;

mod actions;
mod cleanup;
mod model;
mod receipts;
mod render;

pub(crate) use actions::{
    ActionFeedback, CleanupDismissKind, DiscardReview, cleanup_feedback_in, cleanup_result_details,
    confirm_cleanup_dismissal, dismissal_details,
};
pub(crate) use cleanup::{pending_list_problem_in, pending_removal_label_in, removal_words_in};
pub use model::{ActivityGroup, ActivitySummary, effective_core_ranks, summary};
pub(crate) use model::{
    PendingPhase, PendingRecordingRow, TodayActivitySnapshot, generated_title, generated_title_in,
    is_active_recording, pending_recordings, shown_items, stopped_tasks_ahead,
    today_activity_snapshot,
};
#[cfg(test)]
pub(crate) use model::{failed_job_text, job_label};
#[cfg(test)]
pub use render::ActivityCounts;
pub(crate) use render::{
    cleanup_dismiss_kind, pending_removal_title_in, pending_removal_words_in, summary_text_in,
};

pub struct Surface {
    reconcile: Option<Task<()>>,
    controller: Entity<ActivityController>,
    page: Entity<ActivityPage>,
    announcements: Entity<ActivityAnnouncements>,
}

struct ActivityAnnouncements {
    seen_revision: u64,
    last: Vec<(String, render::AnnouncementKind, render::AnnouncementKey)>,
    _watch: Subscription,
}

impl ActivityAnnouncements {
    fn new(controller: &Entity<ActivityController>, cx: &mut Context<Self>) -> Self {
        let seen_revision = controller.read(cx).announcement_revision;
        // The page shows the same rows: whoever reads them first builds them.
        let last = render::announcement_keys(&controller.update(cx, |c, cx| c.ensure_rows(cx)));
        let _watch = cx.observe(controller, |this, controller, cx| {
            let rev = controller.read(cx).announcement_revision;
            if rev == this.seen_revision {
                return;
            }
            this.seen_revision = rev;
            let next = render::announcement_keys(&controller.update(cx, |c, cx| c.ensure_rows(cx)));
            if next != this.last {
                this.last = next;
                cx.notify();
            }
        });
        Self {
            seen_revision,
            last,
            _watch,
        }
    }
}

impl Render for ActivityAnnouncements {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let items = self.last.iter().map(|(id, kind, key)| {
            let role = match kind {
                render::AnnouncementKind::Alert => Role::Alert,
                render::AnnouncementKind::Status => Role::Status,
            };
            div()
                .id(format!("activity-announcement-{id}"))
                .absolute()
                .size_0()
                .spoken(role, render::format_announcement(key, locale))
        });
        div()
            .id("activity-announcements")
            .absolute()
            .size_0()
            .children(items)
    }
}

struct ActivityPage {
    controller: Entity<ActivityController>,
    _watch: Subscription,
}

impl ActivityPage {
    fn new(controller: &Entity<ActivityController>, cx: &mut Context<Self>) -> Self {
        let _watch = cx.observe(controller, |_, _, cx| cx.notify());
        Self {
            controller: controller.clone(),
            _watch,
        }
    }
}

impl Render for ActivityPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.controller.update(cx, |controller, cx| {
            let rows = controller.ensure_rows(cx);
            controller.sync_row_focus_handles(&rows, cx);
            render::render_page(controller, &rows, cx)
        })
    }
}

impl Surface {
    pub fn new(state: &Entity<AppState>, cx: &mut Context<MainWindow>) -> Self {
        let controller = cx.new(|cx| ActivityController::new(state.clone(), cx));
        let page = cx.new(|cx| ActivityPage::new(&controller, cx));
        let announcements = cx.new(|cx| ActivityAnnouncements::new(&controller, cx));
        Self {
            reconcile: None,
            controller,
            page,
            announcements,
        }
    }

    pub(crate) fn suspend(&mut self) {
        self.reconcile = None;
    }

    pub fn sync(&mut self, route: &Route, window: &mut Window, cx: &mut Context<MainWindow>) {
        // A native watcher can start successfully but deliver no changes. Only
        // reconcile while a queue-backed surface is in front. ActivityFeed
        // coalesces overlapping reads and publishes only changed snapshots.
        if !matches!(
            route,
            Route::Activity | Route::Today | Route::Meetings | Route::LibraryPerson { .. }
        ) {
            self.reconcile = None;
        } else if self.reconcile.is_none() || self.controller.read(cx).route != *route {
            let state = self.controller.read(cx).state.clone();
            self.reconcile = Some(cx.spawn_in(window, async move |main, cx| {
                // Keep checking the index every 15s. With no active work, back
                // off only the full queue scan, up to 2 minutes. Watcher events,
                // lease deadlines and row expiry run independently.
                let mut queue_stamp = None;
                let mut interval = 1u8;
                let mut remaining = 0;
                loop {
                    let Ok(active_root) = main.update_in(cx, |_, window, cx| {
                        if !window.is_window_active() {
                            interval = 1;
                            remaining = 0;
                            return None;
                        }
                        Some(state.read(cx).library().root().to_path_buf())
                    }) else {
                        break;
                    };
                    if let Some(root) = active_root {
                        let path = root.clone();
                        let (revision, stamp) = cx
                            .background_executor()
                            .spawn(async move {
                                // New jobs create a directory, so a missed enqueue
                                // still wakes the next 15-second check.
                                let stamp = std::fs::symlink_metadata(
                                    path.join(broscribe_core::paths::QUEUE_DIR),
                                )
                                .and_then(|meta| meta.modified())
                                .ok();
                                let revision = broscribe_core::index::Index::open_unmigrated(&path)
                                    .and_then(|index| index.read_revision())
                                    .ok();
                                (revision, stamp)
                            })
                            .await;
                        if main
                            .update_in(cx, |_, window, cx| {
                                if !window.is_window_active()
                                    || state.read(cx).library().root() != root
                                {
                                    return;
                                }
                                state.update(cx, |app, cx| {
                                    if stamp != queue_stamp
                                        || !app.activity().read(cx).queue_is_idle()
                                    {
                                        queue_stamp = stamp;
                                        interval = 1;
                                        remaining = 0;
                                    }
                                    let refreshed = app.reconcile_index(root, revision, cx);
                                    if remaining == 0 {
                                        if !refreshed {
                                            app.refresh_activity(cx);
                                        }
                                        remaining = interval;
                                        interval = (interval * 2).min(8);
                                    }
                                    remaining -= 1;
                                });
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    cx.background_executor()
                        .timer(Duration::from_secs(15))
                        .await;
                }
            }));
        }
        self.controller.update(cx, |controller, cx| {
            if &controller.route != route {
                if matches!(controller.route, Route::Activity) && !matches!(route, Route::Activity)
                {
                    controller.feedback = None;
                    controller.feedback_details = None;
                    controller.copied_target = None;
                    controller.copied_gen = controller.copied_gen.wrapping_add(1);
                    controller.copied_reset = None;
                }
                controller.route = route.clone();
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
        self.controller.read(cx).page_focus.clone()
    }

    #[cfg(test)]
    pub fn counts(&self, cx: &App) -> ActivityCounts {
        let controller = self.controller.read(cx);
        let rows = model::rows(controller, cx);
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
        self.controller.update(cx, |controller, cx| {
            let locale = i18n::locale(cx);
            for ix in 0..controller.list_items.len() {
                let _ = render::render_list_item(controller, ix, locale, cx);
            }
        });
    }
}

const COPIED_RESET_DELAY: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CopiedTarget {
    Feedback,
    Worker,
    Row(String),
}

type RowsCacheKey = (u64, u64, u64, u64, i18n::Locale, model::JobEvents);

struct ActivityController {
    state: Entity<AppState>,
    imports: Entity<ImportRuns>,
    route: Route,
    events: model::JobEvents,
    model_names_revision: u64,
    /// Bumped whenever anything that could change accessible Activity
    /// announcements changes (skips pure running-job percentage ticks).
    announcement_revision: u64,
    page_focus: FocusHandle,
    list_state: ListState,
    cached_rows: Rc<Vec<model::Row>>,
    cached_rows_key: Option<RowsCacheKey>,
    list_items: Vec<render::ActivityListItem>,
    list_item_keys: Vec<render::ActivityListKey>,
    list_rows: Rc<Vec<model::Row>>,
    list_locale: i18n::Locale,
    list_copied_target: Option<CopiedTarget>,
    dismissal_focus: BTreeMap<String, FocusHandle>,
    discard_review_focus: BTreeMap<String, FocusHandle>,
    feedback: Option<ActionFeedback>,
    feedback_details: Option<String>,
    copied_target: Option<CopiedTarget>,
    copied_gen: u64,
    copied_reset: Option<Task<()>>,
    _subscriptions: [Subscription; 3],
}

impl ActivityController {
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
                cx.observe(&state, |controller, state, cx| {
                    let app = state.read(cx);
                    let include_daemon = app.activity().read(cx).daemon_activity().is_some();
                    let next = model::JobEvents::of(app, include_daemon);
                    let next_rev = app.model_display_names_revision();
                    if next != controller.events || next_rev != controller.model_names_revision {
                        if !next.same_announcements(&controller.events)
                            || next_rev != controller.model_names_revision
                        {
                            controller.announcement_revision =
                                controller.announcement_revision.wrapping_add(1);
                        }
                        controller.events = next;
                        controller.model_names_revision = next_rev;
                        cx.notify();
                    }
                    controller.prefetch_missing_model_names(cx);
                }),
                cx.observe(&feed, |controller, feed, cx| {
                    let include_daemon = feed.read(cx).daemon_activity().is_some();
                    let app = controller.state.read(cx);
                    let next = model::JobEvents::of(app, include_daemon);
                    controller.events = next;
                    controller.model_names_revision = app.model_display_names_revision();
                    controller.announcement_revision =
                        controller.announcement_revision.wrapping_add(1);
                    controller.prefetch_missing_model_names(cx);
                    cx.notify();
                }),
                cx.observe(&imports, |controller, _, cx| {
                    controller.announcement_revision =
                        controller.announcement_revision.wrapping_add(1);
                    cx.notify();
                }),
            ],
            state,
            imports,
            route,
            events,
            model_names_revision,
            announcement_revision: 0,
            page_focus: cx.focus_handle(),
            list_state: crate::ui::kit::list_state(ListAlignment::Top, px(260.))
                .with_uniform_item_height(px(76.)),
            cached_rows: Rc::new(Vec::new()),
            cached_rows_key: None,
            list_items: Vec::new(),
            list_item_keys: Vec::new(),
            list_rows: Rc::new(Vec::new()),
            list_locale: i18n::locale(cx),
            list_copied_target: None,
            dismissal_focus: BTreeMap::new(),
            discard_review_focus: BTreeMap::new(),
            feedback: None,
            feedback_details: None,
            copied_target: None,
            copied_gen: 0,
            copied_reset: None,
        }
    }

    fn ensure_rows(&mut self, cx: &App) -> Rc<Vec<model::Row>> {
        let app = self.state.read(cx);
        let key: RowsCacheKey = (
            app.activity().read(cx).revision(),
            self.imports.read(cx).revision(),
            app.dismissed_failures_revision(),
            self.model_names_revision,
            i18n::locale(cx),
            self.events.clone(),
        );
        if self.cached_rows_key.as_ref() != Some(&key) {
            self.cached_rows = Rc::new(model::rows(self, cx));
            self.cached_rows_key = Some(key);
        }
        Rc::clone(&self.cached_rows)
    }

    fn list_item_changed(
        old_item: &render::ActivityListItem,
        new_item: &render::ActivityListItem,
        prev_rows: &[model::Row],
        next_rows: &[model::Row],
        copied_changed: bool,
        prev_copied: Option<&CopiedTarget>,
        next_copied: Option<&CopiedTarget>,
    ) -> bool {
        if old_item != new_item {
            return true;
        }
        match new_item {
            render::ActivityListItem::Job { row_ix, .. } => {
                let row_diff = match old_item {
                    render::ActivityListItem::Job { row_ix: old_ix, .. } => {
                        prev_rows.get(*old_ix) != next_rows.get(*row_ix)
                    }
                    _ => true,
                };
                let copied_diff = copied_changed
                    && next_rows.get(*row_ix).is_some_and(|r| {
                        let target = CopiedTarget::Row(r.item.id.clone());
                        prev_copied == Some(&target) || next_copied == Some(&target)
                    });
                row_diff || copied_diff
            }
            render::ActivityListItem::WorkerUnavailable(_) => {
                copied_changed
                    && (prev_copied == Some(&CopiedTarget::Worker)
                        || next_copied == Some(&CopiedTarget::Worker))
            }
            _ => false,
        }
    }

    pub(super) fn sync_list_state(
        &mut self,
        rows: &Rc<Vec<model::Row>>,
        next_items: Vec<render::ActivityListItem>,
        next_keys: Vec<render::ActivityListKey>,
        locale: i18n::Locale,
    ) {
        let locale_changed = self.list_locale != locale;
        let copied_changed = self.list_copied_target != self.copied_target;
        let rows_changed = !Rc::ptr_eq(&self.list_rows, rows);
        let same_keys = self.list_item_keys == next_keys;
        if same_keys {
            if locale_changed {
                self.list_items = next_items;
                self.list_rows = Rc::clone(rows);
                self.list_locale = locale;
                self.list_copied_target = self.copied_target.clone();
                self.list_state.remeasure();
            } else if rows_changed || copied_changed || self.list_items != next_items {
                let prev_items = std::mem::replace(&mut self.list_items, next_items);
                let prev_rows = std::mem::replace(&mut self.list_rows, Rc::clone(rows));
                let prev_copied =
                    std::mem::replace(&mut self.list_copied_target, self.copied_target.clone());
                for (ix, (old_item, new_item)) in
                    prev_items.iter().zip(self.list_items.iter()).enumerate()
                {
                    if Self::list_item_changed(
                        old_item,
                        new_item,
                        &prev_rows,
                        &self.list_rows,
                        copied_changed,
                        prev_copied.as_ref(),
                        self.list_copied_target.as_ref(),
                    ) {
                        self.list_state.remeasure_items(ix..ix + 1);
                    }
                }
            }
            return;
        }
        // Structural splice by stable key so scrolling stays anchored when
        // jobs enter or leave other groups.
        let new_at: std::collections::HashMap<&render::ActivityListKey, usize> =
            next_keys.iter().enumerate().map(|(j, k)| (k, j)).collect();
        let mut kept: Vec<(usize, usize)> = Vec::new();
        for (i, key) in self.list_item_keys.iter().enumerate() {
            if let Some(&j) = new_at.get(key)
                && kept.last().is_none_or(|&(_, last)| j > last)
            {
                kept.push((i, j));
            }
        }
        let mut end = (self.list_item_keys.len(), next_keys.len());
        for &(i, j) in kept.iter().rev() {
            if (i + 1, j + 1) != end {
                self.list_state.splice((i + 1)..end.0, end.1 - (j + 1));
            }
            end = (i, j);
        }
        if (0, 0) != end {
            self.list_state.splice(0..end.0, end.1);
        }
        let prev_items = std::mem::replace(&mut self.list_items, next_items);
        let prev_rows = std::mem::replace(&mut self.list_rows, Rc::clone(rows));
        let prev_copied =
            std::mem::replace(&mut self.list_copied_target, self.copied_target.clone());
        self.list_item_keys = next_keys;
        self.list_locale = locale;
        if locale_changed {
            self.list_state.remeasure();
        } else {
            for &(i, j) in &kept {
                if let (Some(old_item), Some(new_item)) =
                    (prev_items.get(i), self.list_items.get(j))
                    && Self::list_item_changed(
                        old_item,
                        new_item,
                        &prev_rows,
                        &self.list_rows,
                        copied_changed,
                        prev_copied.as_ref(),
                        self.list_copied_target.as_ref(),
                    )
                {
                    self.list_state.remeasure_items(j..j + 1);
                }
            }
        }
    }

    pub(super) fn set_feedback_details(&mut self, details: Option<String>) {
        if self.feedback_details != details && self.copied_target == Some(CopiedTarget::Feedback) {
            self.copied_target = None;
            self.copied_gen = self.copied_gen.wrapping_add(1);
            self.copied_reset = None;
        }
        self.feedback_details = details;
    }

    pub(super) fn mark_copied(&mut self, target: CopiedTarget, cx: &mut Context<Self>) {
        self.copied_gen = self.copied_gen.wrapping_add(1);
        let generation = self.copied_gen;
        self.copied_target = Some(target);
        self.copied_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_RESET_DELAY).await;
            let _ = this.update(cx, |controller, cx| {
                if controller.copied_gen == generation {
                    controller.copied_target = None;
                    controller.copied_reset = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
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
    fn p3a_model_display_names_revision_notifies_controller_and_stale_dismiss_rejected(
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
        let controller = cx.new(|cx| ActivityController::new(state.clone(), cx));

        let notifies = Arc::new(AtomicUsize::new(0));
        let notifies_ref = Arc::clone(&notifies);
        let _sub = cx.update(|cx| {
            cx.observe(&controller, move |_, _| {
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

        // Updating model display names bumps revision and MUST notify ActivityController
        // even though JobEvents did not change.
        state.update(cx, |s, cx| {
            s.set_model_display_name_for_tests("whisper-large-v3", "Whisper Large v3", cx);
        });
        cx.run_until_parked();
        assert!(
            notifies.load(Ordering::Acquire) > before,
            "ActivityController must repaint when ModelDisplayNames resolves"
        );
        cx.update(|cx| {
            let rows = model::rows(controller.read(cx), cx);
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
            let rows = model::rows(controller.read(cx), cx);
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

    #[gpui::test]
    fn p3b_announcements_ignore_progress_ticks_and_model_name_resolution_and_localize_live(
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
        let controller = cx.new(|cx| ActivityController::new(state.clone(), cx));
        let announcements = cx.new(|cx| ActivityAnnouncements::new(&controller, cx));
        let announces = Arc::new(AtomicUsize::new(0));
        let announces_clone = announces.clone();
        let _sub = cx.update(|cx| {
            cx.observe(&announcements, move |_, _| {
                announces_clone.fetch_add(1, Ordering::Release);
            })
        });
        let feed = state.read_with(cx, |s, _| s.activity().clone());

        let running_item = |fraction: f64, words: &str| ActivityItem {
            id: "j-running".into(),
            kind: ActivityKind::ModelDownload,
            label: "Downloading speech models".into(),
            meeting: None,
            target: None,
            state: ActivityState::Running,
            confirmation: None,
            progress: ActivityProgress {
                fraction: Some(fraction),
                words: words.into(),
            },
            started_at: broscribe_core::schema::now(),
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        };
        let missing_model_item = ActivityItem {
            id: "j-missing-model".into(),
            kind: ActivityKind::Transcription,
            label: "Transcription failed".into(),
            meeting: None,
            target: Some("Weekly sync".into()),
            state: ActivityState::Failed,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: "A speech model it needs isn't installed.".into(),
            },
            started_at: broscribe_core::schema::now(),
            failure_attempt: Some("attempt:1".into()),
            needs_model: true,
            holds_only_copy: false,
            actions: vec![ActivityAction::app(ActivityVerb::Retry)],
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: Some("whisper-large-v3".into()),
            copy_meta: None,
        };
        let worker_starting_item = ActivityItem {
            id: model::WORKER_STARTING_ROW.into(),
            kind: ActivityKind::Other,
            label: i18n::t_in(i18n::Locale::EnUs, i18n::Key::ActivityStateWorkerStarting).into(),
            meeting: None,
            target: None,
            state: ActivityState::Running,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: String::new(),
            },
            started_at: broscribe_core::schema::now(),
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        };

        feed.update(cx, |feed, cx| {
            feed.set_local_items(
                "p3b-ann",
                vec![
                    running_item(0.2, "20% downloaded"),
                    missing_model_item.clone(),
                    worker_starting_item.clone(),
                ],
                cx,
            );
        });
        cx.run_until_parked();
        let after_initial = announces.load(Ordering::Acquire);
        assert!(after_initial > 0);

        // Progress percentage tick must NOT re-notify ActivityAnnouncements.
        let built = model::rows_built();
        feed.update(cx, |feed, cx| {
            feed.set_local_items(
                "p3b-ann",
                vec![
                    running_item(0.8, "80% downloaded"),
                    missing_model_item.clone(),
                    worker_starting_item.clone(),
                ],
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            announces.load(Ordering::Acquire),
            after_initial,
            "progress ticks must not re-announce"
        );
        controller.update(cx, |controller, cx| controller.ensure_rows(cx));
        assert_eq!(
            model::rows_built() - built,
            1,
            "the page and its announcements share one build"
        );

        // Lazy ModelDisplayNames resolution updates visible failure text WITHOUT
        // re-notifying ActivityAnnouncements.
        state.update(cx, |s, cx| {
            s.set_model_display_name_for_tests("whisper-large-v3", "Whisper Large v3", cx);
        });
        cx.run_until_parked();
        assert_eq!(
            announces.load(Ordering::Acquire),
            after_initial,
            "lazy model display name resolution must not re-announce"
        );
        cx.update(|cx| {
            let rows = model::rows(controller.read(cx), cx);
            let row = rows
                .iter()
                .find(|r| r.item.id == "j-missing-model")
                .unwrap();
            assert_eq!(row.item.progress.words, "Whisper Large v3 isn't installed.");
        });

        // Cached keys stay locale-independent and produce genuinely locale-specific
        // formatting across EN / PT-BR / FR-FR (both framing and app-authored copy).
        announcements.read_with(cx, |ann, _| {
            assert_eq!(ann.last.len(), 3);
            let (_, _, failed_key) = ann
                .last
                .iter()
                .find(|(id, _, _)| id == "j-missing-model")
                .unwrap();
            let en_failed = render::format_announcement(failed_key, i18n::Locale::EnUs);
            let fr_failed = render::format_announcement(failed_key, i18n::Locale::FrFr);
            assert_eq!(
                en_failed,
                "Transcription failed: Weekly sync. A speech model it needs isn't installed."
            );
            assert_eq!(
                fr_failed,
                "Transcription failed\u{00a0}: Weekly sync. A speech model it needs isn't installed."
            );
            assert_ne!(en_failed, fr_failed);

            let (_, _, starting_key) = ann
                .last
                .iter()
                .find(|(id, _, _)| id == model::WORKER_STARTING_ROW)
                .unwrap();
            let en_start = render::format_announcement(starting_key, i18n::Locale::EnUs);
            let pt_start = render::format_announcement(starting_key, i18n::Locale::PtBr);
            let fr_start = render::format_announcement(starting_key, i18n::Locale::FrFr);
            assert_eq!(en_start, "Starting background jobs…");
            assert_eq!(pt_start, "Iniciando tarefas em segundo plano…");
            assert_eq!(fr_start, "Démarrage des tâches en arrière-plan…");
        });

        // App-authored daemon discarding & stopped-fallback rows also cache
        // semantic keys so locale switches re-translate their announcements live.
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
                    stopped: vec![
                        StoppedSessionSnapshot {
                            session_id: "s-disc".into(),
                            title: Some("Design sync".into()),
                            stopped_at: chrono::Utc::now(),
                            stop_reason: None,
                            conflict_paths: None,
                            frozen_journal_folder: None,
                            phase: StoppedSessionPhase::Discarding {
                                inspection_error: None,
                            },
                        },
                        StoppedSessionSnapshot {
                            session_id: "s-save".into(),
                            title: Some("Retro".into()),
                            stopped_at: chrono::Utc::now(),
                            stop_reason: None,
                            conflict_paths: None,
                            frozen_journal_folder: None,
                            phase: StoppedSessionPhase::Running,
                        },
                        StoppedSessionSnapshot {
                            session_id: "s-disc-attn".into(),
                            title: Some("Budget".into()),
                            stopped_at: chrono::Utc::now(),
                            stop_reason: None,
                            conflict_paths: None,
                            frozen_journal_folder: None,
                            phase: StoppedSessionPhase::Discarding {
                                inspection_error: Some("in_use".into()),
                            },
                        },
                        StoppedSessionSnapshot {
                            session_id: "s-fail".into(),
                            title: Some("Roadmap".into()),
                            stopped_at: chrono::Utc::now(),
                            stop_reason: None,
                            conflict_paths: None,
                            frozen_journal_folder: None,
                            phase: StoppedSessionPhase::Failed { error: None },
                        },
                        StoppedSessionSnapshot {
                            session_id: "s-conflict".into(),
                            title: Some("Planning".into()),
                            stopped_at: chrono::Utc::now(),
                            stop_reason: None,
                            conflict_paths: Some("2026-12/planning".into()),
                            frozen_journal_folder: None,
                            phase: StoppedSessionPhase::Failed { error: None },
                        },
                    ],
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let rows = model::rows(controller.read(cx), cx);
            for id in ["daemon-discard:s-disc", "daemon-discard:s-disc-attn"] {
                let row = rows.iter().find(|r| r.item.id == id).unwrap();
                assert!(row.item.target.is_none(), "title already in heading");
            }
        });
        announcements.read_with(cx, |ann, _| {
            let (_, _, disc_key) = ann
                .last
                .iter()
                .find(|(id, _, _)| id == "daemon-discard:s-disc")
                .unwrap();
            assert_eq!(
                render::format_announcement(disc_key, i18n::Locale::EnUs),
                "Discarding · Design sync"
            );
            assert_eq!(
                render::format_announcement(disc_key, i18n::Locale::PtBr),
                "Descartando · Design sync"
            );
            assert_eq!(
                render::format_announcement(disc_key, i18n::Locale::FrFr),
                "Suppression · Design sync"
            );

            // DoneWithProblems announcement localizes live across EN / PT-BR / FR-FR.
            let (_, _, attn_key) = ann
                .last
                .iter()
                .find(|(id, _, _)| id == "daemon-discard:s-disc-attn")
                .unwrap();
            assert_eq!(
                render::format_announcement(attn_key, i18n::Locale::EnUs),
                "Discard needs attention · Budget"
            );
            assert_eq!(
                render::format_announcement(attn_key, i18n::Locale::PtBr),
                "Descarte precisa de atenção · Budget"
            );
            assert_eq!(
                render::format_announcement(attn_key, i18n::Locale::FrFr),
                "La suppression requiert votre attention · Budget"
            );

            let save_id = broscribe_core::queue::JobId::for_key(
                broscribe_core::queue::RECORD_FINAL_KIND,
                "s-save",
            )
            .to_string();
            let (_, _, save_key) = ann.last.iter().find(|(id, _, _)| id == &save_id).unwrap();
            assert_eq!(
                render::format_announcement(save_key, i18n::Locale::EnUs),
                "Saving · Retro"
            );
            assert_eq!(
                render::format_announcement(save_key, i18n::Locale::PtBr),
                "Salvando · Retro"
            );
            assert_eq!(
                render::format_announcement(save_key, i18n::Locale::FrFr),
                "Sauvegarde · Retro"
            );

            // Failed announcements re-translate BOTH semantic label and semantic detail live.
            let fail_id = broscribe_core::queue::JobId::for_key(
                broscribe_core::queue::RECORD_FINAL_KIND,
                "s-fail",
            )
            .to_string();
            let (_, _, fail_key) = ann.last.iter().find(|(id, _, _)| id == &fail_id).unwrap();
            assert_eq!(
                render::format_announcement(fail_key, i18n::Locale::EnUs),
                "Couldn't save the recording."
            );
            assert_eq!(
                render::format_announcement(fail_key, i18n::Locale::PtBr),
                "Não foi possível salvar a gravação."
            );
            assert_eq!(
                render::format_announcement(fail_key, i18n::Locale::FrFr),
                "Impossible de sauvegarder l’enregistrement."
            );

            let conflict_id = broscribe_core::queue::JobId::for_key(
                broscribe_core::queue::RECORD_FINAL_KIND,
                "s-conflict",
            )
            .to_string();
            let (_, _, conflict_key) = ann
                .last
                .iter()
                .find(|(id, _, _)| id == &conflict_id)
                .unwrap();
            assert!(
                render::format_announcement(conflict_key, i18n::Locale::EnUs)
                    .contains("A meeting folder already uses this recording's ID.")
            );
            assert!(
                render::format_announcement(conflict_key, i18n::Locale::PtBr)
                    .contains("Uma pasta de reunião já usa o ID desta gravação.")
            );
            assert!(
                render::format_announcement(conflict_key, i18n::Locale::FrFr).contains(
                    "Un dossier de réunion utilise déjà l’identifiant de cet enregistrement."
                )
            );
        });
    }
}
