//! Today owns its reads and actions. The shell only mounts the route.

mod data;
mod render;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use broscribe_core::PersonId;
use broscribe_core::calendar::EventRecordingPolicy;
use broscribe_integrations::calendar::upcoming::UpcomingCalendar;
use broscribe_ipc::{
    AutoStopStatus, Call, CaptureAccess, Event, IpcError, RecordingStatus, RequestId,
};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, IntoElement as _, ScrollHandle,
    Subscription, Task, Window,
};

use self::data::{IndexProblem, LibraryRows};
use crate::daemon::{DaemonClient, DaemonEvent, agent_error_text_in};
use crate::i18n::{self, Key, Locale};
use crate::launch::{AgentStartStatus, AgentStarter};
use crate::menu::UpdateMenu;
use crate::notify::NotificationHost;
use crate::state::{AppEvent, AppState, Route};
use crate::ui::MainWindow;
use crate::ui::kit::{KitPopover, StatusKind};
use crate::views::{panel, update::UpdateNotices};

const CALENDAR_LIMIT: usize = broscribe_integrations::calendar::upcoming::UPCOMING_MAX;
const CALENDAR_REFRESH: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq)]
struct Live {
    id: String,
    title: Option<String>,
    status: RecordingStatus,
    auto_stop: Option<AutoStopStatus>,
}

#[derive(Default, PartialEq, Eq)]
struct Capture {
    connected: bool,
    start_pending: bool,
    access: CaptureAccess,
    unavailable: Option<AgentStartStatus>,
    live: Option<Live>,
    saving: Vec<Saving>,
    saved_session_actions: bool,
}

#[derive(PartialEq, Eq)]
struct Saving {
    id: String,
    phase: SavingPhase,
    title: String,
    status: String,
    detail: Option<String>,
    conflict_paths: Option<String>,
    meeting: Option<broscribe_core::MeetingId>,
}

#[derive(PartialEq, Eq)]
enum SavingPhase {
    Queued,
    Transcribing,
    Retrying,
    LibraryBlocked { unknown: bool },
    Failed { retry: bool },
    Saved,
}

fn capture_title(locale: Locale, title: Option<&str>) -> &str {
    title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting))
}

impl Capture {
    fn read(
        daemon: &DaemonClient,
        agent: &AgentStartStatus,
        authorized: bool,
        pending_recordings: Option<&[crate::views::activity::PendingRecordingRow]>,
        local_worker_job_running: bool,
        locale: Locale,
    ) -> Self {
        use crate::i18n::PluralKey;
        use crate::views::activity::PendingPhase;
        use SavingPhase as Phase;
        use broscribe_ipc::StoppedRecordingState;
        use broscribe_ipc::recording_words::{JOURNAL_LIBRARY_UNKNOWN, journal_library_issue};

        let model = &daemon.panel;
        let live = model.recording.as_ref().map(|recording| Live {
            id: recording.session_id.clone(),
            title: recording.title.clone(),
            status: recording.status,
            auto_stop: recording.auto_stop.clone(),
        });
        let mut saving: Vec<Saving> = if authorized && let Some(rows) = pending_recordings {
            // Authorized path consumes the shared 7-tier reconciled
            // `PendingRecordingRow` projection directly (zero `fraction` churn,
            // includes queue-only pending recordings, and excludes daemon rows
            // superseded by cleanup/Done).
            rows.iter()
                .filter_map(|row| {
                    let (phase, status, detail, conflict_paths) = match &row.phase {
                        PendingPhase::Queued { tasks_ahead } => {
                            let status = match tasks_ahead {
                                Some(0) => i18n::t_in(locale, Key::ActivityQueuedNext).to_owned(),
                                Some(n) => i18n::plural_in(
                                    locale,
                                    PluralKey::ActivityQueuedAhead,
                                    *n as u64,
                                ),
                                None => i18n::t_in(locale, Key::RecordSavingQueued).to_owned(),
                            };
                            (Phase::Queued, status, None, None)
                        }
                        PendingPhase::Transcribing => (
                            Phase::Transcribing,
                            i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis).to_owned(),
                            None,
                            None,
                        ),
                        PendingPhase::Retrying {
                            cause,
                            conflict_paths,
                        } => (
                            Phase::Retrying,
                            i18n::t_in(locale, Key::RecordSavingRetryingEllipsis).to_owned(),
                            cause.clone(),
                            conflict_paths.clone(),
                        ),
                        PendingPhase::LibraryBlocked { unknown } => (
                            Phase::LibraryBlocked { unknown: *unknown },
                            i18n::t_in(locale, Key::ActivityBadgeAttention).to_owned(),
                            Some(panel::library_blocked_text_in(*unknown, locale).to_owned()),
                            None,
                        ),
                        PendingPhase::Failed {
                            retryable,
                            save_failed,
                            cause,
                            ..
                        } => {
                            let status = if *save_failed {
                                i18n::t_in(locale, Key::RecordSavingFailed).to_owned()
                            } else {
                                i18n::t_in(locale, Key::RecordSavingCouldntTranscribe).to_owned()
                            };
                            (
                                Phase::Failed { retry: *retryable },
                                status,
                                cause.clone(),
                                row.conflict_paths.clone(),
                            )
                        }
                        PendingPhase::Discarding { .. } => return None,
                    };
                    Some(Saving {
                        id: row.session_id.clone(),
                        title: row.title.clone(),
                        phase,
                        status,
                        detail,
                        conflict_paths,
                        meeting: None,
                    })
                })
                .collect()
        } else {
            // Unauthorized read-only fallback (e.g., Lagged, foreign library, or
            // before initial Event::State resolves authority): read daemon.panel
            // directly with coarse progress-free transcribing status.
            let issues_by_session: HashMap<&str, &broscribe_ipc::JournalIssue> = model
                .journal_issues
                .iter()
                .map(|issue| (issue.session_id.as_str(), issue))
                .collect();
            let job_running = model.job_running || (authorized && local_worker_job_running);
            let capture_active = model.recording.is_some();
            let mut covered_sessions: HashSet<&str> = HashSet::new();
            let mut rows: Vec<_> = model
                .stopped
                .iter()
                .filter_map(|recording| {
                    covered_sessions.insert(recording.session_id.as_str());
                    let issue = issues_by_session
                        .get(recording.session_id.as_str())
                        .copied();
                    let (phase, detail, conflict_paths) =
                        match panel::save_failure(&recording.state, issue) {
                            Some(failure) => {
                                let error = match &recording.state {
                                    StoppedRecordingState::Failed { error }
                                    | StoppedRecordingState::Retrying { error, .. } => {
                                        error.as_deref()
                                    }
                                    _ => None,
                                };
                                let phase = match failure {
                                    panel::SaveFailure::Automatic { .. } => Phase::Retrying,
                                    panel::SaveFailure::Manual => Phase::Failed { retry: true },
                                    panel::SaveFailure::Repair => Phase::Failed { retry: false },
                                    panel::SaveFailure::LibraryBlocked { unknown } => {
                                        Phase::LibraryBlocked { unknown }
                                    }
                                };
                                (
                                    phase,
                                    Some(panel::save_failure_text_in(failure, error, locale)),
                                    panel::conflicting_folders(error).map(str::to_owned),
                                )
                            }
                            None => (
                                match recording.state {
                                    StoppedRecordingState::Queued { .. } => Phase::Queued,
                                    StoppedRecordingState::Running { .. } => Phase::Transcribing,
                                    StoppedRecordingState::Retrying {
                                        attempts: 0,
                                        error: None,
                                        ..
                                    } => Phase::Queued,
                                    _ => return None,
                                },
                                None,
                                None,
                            ),
                        };
                    let status = match phase {
                        Phase::Retrying => {
                            i18n::t_in(locale, Key::RecordSavingRetryingEllipsis).to_owned()
                        }
                        Phase::Transcribing => {
                            i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis).to_owned()
                        }
                        Phase::LibraryBlocked { .. } => {
                            i18n::t_in(locale, Key::ActivityBadgeAttention).to_owned()
                        }
                        Phase::Failed { retry: true } => panel::stopped_summary_in(
                            &recording.state,
                            job_running,
                            capture_active,
                            locale,
                        ),
                        Phase::Failed { retry: false } => {
                            i18n::t_in(locale, Key::RecordSavingFailed).to_owned()
                        }
                        _ => panel::stopped_summary_in(
                            &recording.state,
                            job_running,
                            capture_active,
                            locale,
                        ),
                    };
                    Some(Saving {
                        id: recording.session_id.clone(),
                        title: capture_title(locale, recording.title.as_deref()).to_owned(),
                        phase,
                        status,
                        detail,
                        conflict_paths,
                        meeting: None,
                    })
                })
                .collect();
            let saved_sessions: HashSet<&str> = model
                .saved
                .iter()
                .map(|recording| recording.session_id.as_str())
                .collect();
            // Standalone Tier B journal_issues (not already listed in stopped/saved).
            for issue in &model.journal_issues {
                if issue.corrupt
                    || covered_sessions.contains(issue.session_id.as_str())
                    || saved_sessions.contains(issue.session_id.as_str())
                    || journal_library_issue(&issue.code).is_none()
                {
                    continue;
                }
                let unknown = issue.code == JOURNAL_LIBRARY_UNKNOWN;
                rows.push(Saving {
                    id: issue.session_id.clone(),
                    title: i18n::t_in(locale, Key::CommonUntitledMeeting).to_owned(),
                    phase: Phase::LibraryBlocked { unknown },
                    status: i18n::t_in(locale, Key::ActivityBadgeAttention).to_owned(),
                    detail: Some(panel::library_blocked_text_in(unknown, locale).to_owned()),
                    conflict_paths: None,
                    meeting: None,
                });
            }
            rows
        };
        saving.extend(model.saved.iter().filter_map(|recording| {
            let meeting = broscribe_core::MeetingId::parse(&recording.meeting_id).ok()?;
            let age = chrono::Utc::now().signed_duration_since(recording.saved_at);
            if age >= broscribe_core::activity::RECENT_FOR {
                return None;
            }
            Some(Saving {
                id: recording.session_id.clone(),
                title: capture_title(locale, recording.title.as_deref()).to_owned(),
                phase: Phase::Saved,
                status: i18n::t_in(locale, Key::PanelLiveSaved).to_owned(),
                detail: None,
                conflict_paths: None,
                meeting: Some(meeting),
            })
        }));
        let saved_session_actions = authorized
            && daemon.connected
            && daemon.panel.missed_updates.is_none()
            && saving.iter().any(|row| {
                matches!(
                    row.phase,
                    Phase::Failed { retry: true } | Phase::Saved | Phase::LibraryBlocked { .. }
                )
            });
        Self {
            connected: daemon.connected,
            start_pending: daemon.record_start_pending(),
            access: model.access,
            unavailable: AgentStartStatus::unavailable(daemon, agent),
            live,
            saving,
            saved_session_actions,
        }
    }
}

fn confirms_recording_library(daemon: &DaemonClient, open: &Path) -> bool {
    daemon.panel.missed_updates.is_none()
        && crate::state::verified_daemon_library(daemon, open).is_some()
}

#[derive(Default)]
enum Calendar {
    #[default]
    Loading,
    Current(UpcomingCalendar),
    Unavailable(Key),
    Failed(IpcError),
}

// The agenda and command results can outlive a language change. Keep the
// outcome with its target, and format only when its status line is drawn.
enum Feedback {
    Pending(Key),
    Done(Key),
    AgentFailed(Key, IpcError),
    RepairFailed(crate::jobs::CliError),
}

impl Feedback {
    fn pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    fn line(&self, id: impl Into<gpui::ElementId>, cx: &App) -> gpui::Stateful<gpui::Div> {
        let locale = i18n::locale(cx);
        let (kind, words) = match self {
            Self::Pending(key) => (StatusKind::Pending, i18n::t_in(locale, *key).to_owned()),
            Self::Done(key) => (StatusKind::Done, i18n::t_in(locale, *key).to_owned()),
            Self::AgentFailed(action, error) => {
                let cause = match (*action, error.code.as_str()) {
                    (Key::FeedbackTodayPolicy, "not_found") => {
                        i18n::t_in(locale, Key::TodayPolicyMissing).to_owned()
                    }
                    (Key::FeedbackTodayPolicy, "already_detected") => {
                        i18n::t_in(locale, Key::TodayPolicyDetected).to_owned()
                    }
                    (_, "stale_session" | "stale_binding" | "not_retryable") => {
                        panel::control_error_in(locale, error)
                    }
                    _ => agent_error_text_in(locale, error),
                };
                (
                    StatusKind::Failed,
                    crate::jobs::failure_text(i18n::t_in(locale, *action), &cause, ""),
                )
            }
            Self::RepairFailed(error) => (
                StatusKind::Failed,
                crate::jobs::failure_text(
                    i18n::t_in(locale, Key::FeedbackTodayIndex),
                    &error.user_text_in(locale),
                    "",
                ),
            ),
        };
        crate::ui::kit::status_line(id, kind, words, cx)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct LibraryVersion {
    root: PathBuf,
    day: chrono::NaiveDate,
    meetings: u64,
    people: u64,
    config: u64,
    include_review: bool,
    indexing: bool,
}

/// Main-window seam. State and rendering stay in the Today module.
pub struct Surface {
    view: Entity<TodayView>,
}

impl Surface {
    pub fn new(
        state: &Entity<AppState>,
        _window: &mut Window,
        cx: &mut Context<MainWindow>,
    ) -> Self {
        let view = cx.new(|cx| TodayView::new(state.clone(), cx));
        Self { view }
    }

    pub fn sync(&mut self, route: &Route, window: &mut Window, cx: &mut Context<MainWindow>) {
        self.view.update(cx, |view, cx| {
            view.set_active(*route == Route::Today, window, cx)
        });
    }

    // The shell's content slot only needs an element. GPUI supplies the
    // window to TodayView when it renders the mounted entity.
    pub fn render(&self, _cx: &Context<MainWindow>) -> AnyElement {
        self.view.clone().into_any_element()
    }
}

pub(crate) struct TodayView {
    state: Entity<AppState>,
    daemon: Option<Entity<DaemonClient>>,
    agent: Option<Entity<AgentStarter>>,
    notifications: Option<Entity<NotificationHost>>,
    updates: Entity<UpdateNotices>,
    capture: Capture,
    today_activity: crate::views::activity::TodayActivitySnapshot,
    local_worker_job_running: bool,
    update: UpdateMenu,
    review_count: Option<usize>,
    review_error: Option<crate::state::ReviewFailure>,
    rows: Option<LibraryRows>,
    action_write: Option<Task<()>>,
    action_undo: Option<super::actions::data::Edit>,
    action_feedback: Option<(StatusKind, Key)>,
    library_version: Option<LibraryVersion>,
    library_read: Option<Task<()>>,
    library_reads: usize,
    index_problem: Option<IndexProblem>,
    index_repair: Option<Feedback>,
    calendar: Calendar,
    calendar_read: Option<Task<()>>,
    calendar_tick: Option<Task<()>>,
    policy_target: Option<String>,
    next_focus: FocusHandle,
    /// Each Join and guest button by what it opens, so focus never passes to another.
    agenda_focus: HashMap<String, FocusHandle>,
    /// The answer to `last_time_for`: the read of the library, and the known guests of how many.
    last_time: Option<broscribe_core::index::SharedMeeting>,
    last_time_for: Option<(usize, (BTreeSet<PersonId>, usize))>,
    last_time_read: Option<Task<()>>,
    /// The Join button whose link the browser could not open.
    join_failed: Option<String>,
    policy_feedback: Option<(String, Feedback)>,
    policy_opener: FocusHandle,
    policy_popover: KitPopover,
    recording_pending: HashSet<String>,
    recording_feedback: HashMap<String, Feedback>,
    scroll: ScrollHandle,
    active: bool,
    layout: render::Layout,
    grace_tick: Option<Task<()>>,
    last_grace: Option<u64>,
    _subscriptions: Vec<Subscription>,
}

impl TodayView {
    pub(crate) fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let activity = state.read(cx).activity().clone();
        let daemon = state.read(cx).daemon().cloned();
        let agent = state.read(cx).agent_starter();
        let notifications = state.read(cx).notifications();
        let updates = UpdateNotices::global(cx);
        let today_activity = crate::views::activity::today_activity_snapshot(state.read(cx), cx);
        let local_worker_job_running = Self::local_worker_running(state.read(cx));
        let mut subscriptions = vec![
            // Recompute the localized cached saving rows from the same
            // snapshots. A language change never polls or writes the agenda.
            cx.observe_global::<i18n::ActiveLocale>(|view: &mut Self, cx| view.sync_activity(cx)),
            cx.observe(&activity, |view: &mut Self, _, cx| {
                view.sync_activity(cx);
            }),
            cx.observe(&state, |view: &mut Self, _, cx| {
                view.sync_local_worker(cx);
                view.sync_activity(cx);
                view.sync_library(false, cx);
            }),
            cx.observe(&updates, |view: &mut Self, _, cx| view.sync_capture(cx)),
            cx.subscribe(&state, |view: &mut Self, _, event, cx| {
                if let AppEvent::MeetingDeleted(id) = event {
                    view.last_time.take_if(|last| last.meeting_id == *id);
                    // Its answer can still be about the deleted meeting.
                    view.last_time_read = None;
                    cx.notify();
                }
            }),
        ];
        if let Some(daemon) = &daemon {
            let mut updates = daemon.read(cx).activity_updates();
            subscriptions.push(cx.observe(daemon, move |view: &mut Self, daemon, cx| {
                if updates.changed(daemon.read(cx)) {
                    view.sync_activity(cx);
                }
            }));
            // A state that changes only the reported library doesn't change the panel.
            subscriptions.push(cx.subscribe(daemon, |view: &mut Self, _, event, cx| {
                if matches!(event, DaemonEvent::Received(Event::State(_))) {
                    view.sync_activity(cx);
                }
            }));
        }
        if let Some(agent) = &agent {
            subscriptions.push(cx.observe(agent, |view: &mut Self, _, cx| view.sync_capture(cx)));
        }
        if let Some(notifications) = &notifications {
            subscriptions.push(cx.observe(notifications, |view: &mut Self, _, cx| {
                if view.active {
                    cx.notify();
                }
            }));
        }
        let policy_opener = cx.focus_handle();
        let policy_popover = KitPopover::new(policy_opener.clone(), cx);
        Self {
            state,
            daemon,
            agent,
            notifications,
            updates,
            capture: Capture::default(),
            today_activity,
            local_worker_job_running,
            update: UpdateMenu::default(),
            review_count: None,
            review_error: None,
            rows: None,
            action_write: None,
            action_undo: None,
            action_feedback: None,
            library_version: None,
            library_read: None,
            library_reads: 0,
            index_problem: None,
            index_repair: None,
            calendar: Calendar::default(),
            calendar_read: None,
            calendar_tick: None,
            policy_target: None,
            next_focus: cx.focus_handle(),
            agenda_focus: HashMap::new(),
            last_time: None,
            last_time_for: None,
            last_time_read: None,
            join_failed: None,
            policy_feedback: None,
            policy_opener,
            policy_popover,
            recording_pending: HashSet::new(),
            recording_feedback: HashMap::new(),
            scroll: ScrollHandle::new(),
            active: false,
            layout: render::Layout::Stacked,
            grace_tick: None,
            last_grace: None,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn set_active(
        &mut self,
        active: bool,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if self.active == active {
            return;
        }
        self.active = active;
        if !active {
            if self.policy_popover.is_open(cx) {
                self.policy_popover.dismiss(window, cx);
            }
            self.policy_target = None;
            self.join_failed = None;
            if matches!(self.policy_feedback, Some((_, Feedback::AgentFailed(..)))) {
                self.policy_feedback = None;
            }
            self.grace_tick = None;
            self.calendar_tick = None;
            self.calendar_read = None;
            return;
        }
        self.sync_local_worker(cx);
        self.sync_activity(cx);
        self.sync_library(true, cx);
        self.sync_capture(cx);
        self.sync_grace(cx);
        self.refresh_calendar(cx);
        self.calendar_tick = Some(cx.spawn(async move |view, cx| {
            loop {
                cx.background_executor().timer(CALENDAR_REFRESH).await;
                if view
                    .update(cx, |view, cx| {
                        view.sync_capture(cx);
                        if view
                            .library_version
                            .as_ref()
                            .is_some_and(|v| v.day != chrono::Local::now().date_naive())
                        {
                            view.sync_library(false, cx);
                        }
                        view.refresh_calendar(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn sync_grace(&mut self, cx: &mut Context<Self>) {
        let remaining = self.grace_remaining(cx);
        self.last_grace = remaining;
        if remaining.is_none() {
            self.grace_tick = None;
        } else if self.grace_tick.is_none() {
            self.grace_tick = Some(cx.spawn(async move |view, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if view
                        .update(cx, |view, cx| {
                            let remaining = view.grace_remaining(cx);
                            if view.last_grace != remaining {
                                view.last_grace = remaining;
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    fn grace_remaining(&self, cx: &App) -> Option<u64> {
        let pending = self
            .capture
            .live
            .as_ref()?
            .auto_stop
            .as_ref()?
            .pending
            .as_ref()?;
        let model = &self.daemon.as_ref()?.read(cx).panel;
        Some(panel::auto_stop_remaining(
            pending.remaining_s,
            model.since_state(Instant::now()),
        ))
    }

    fn local_worker_running(state: &AppState) -> bool {
        state
            .jobs()
            .active
            .iter()
            .any(|job| job.source == crate::jobs::JobSource::LocalWorker)
    }

    fn sync_local_worker(&mut self, cx: &mut Context<Self>) {
        let running = Self::local_worker_running(self.state.read(cx));
        if self.local_worker_job_running != running {
            self.local_worker_job_running = running;
            self.sync_capture(cx);
        }
    }

    fn sync_activity(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        let next = crate::views::activity::today_activity_snapshot(self.state.read(cx), cx);
        if next != self.today_activity {
            self.today_activity = next;
            cx.notify();
        }
        self.sync_capture(cx);
    }

    fn sync_capture(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        let agent = self
            .agent
            .as_ref()
            .map_or(&AgentStartStatus::Idle, |agent| agent.read(cx).status());
        let authorized = self
            .state
            .read(cx)
            .activity()
            .read(cx)
            .daemon_activity()
            .is_some();
        let locale = i18n::locale(cx);
        let pending = authorized.then_some(self.today_activity.pending_recordings.as_slice());
        let capture = self
            .daemon
            .as_ref()
            .map_or_else(Capture::default, |daemon| {
                Capture::read(
                    daemon.read(cx),
                    agent,
                    authorized,
                    pending,
                    self.local_worker_job_running,
                    locale,
                )
            });
        let reconnected = capture.connected && !self.capture.connected;
        if !capture.connected && self.capture.connected {
            self.calendar_read = None;
            self.calendar = Calendar::Unavailable(Key::TodayCalendarAgent);
        }
        let update = self.updates.read(cx).menu_state(capture.live.is_some());
        if self.capture != capture || self.update != update {
            let saving_ids: std::collections::HashSet<&str> =
                capture.saving.iter().map(|row| row.id.as_str()).collect();
            self.recording_feedback.retain(|id, _| {
                capture.live.as_ref().is_some_and(|live| live.id == *id)
                    || saving_ids.contains(id.as_str())
            });
            self.capture = capture;
            self.update = update;
            self.sync_grace(cx);
            cx.notify();
        }
        if reconnected {
            self.refresh_calendar(cx);
        }
    }

    fn has_action_warning(&self) -> bool {
        matches!(
            self.action_feedback,
            Some((_, Key::ActionsSavedPending | Key::ActionsSyncUncertain))
        )
    }

    fn reset_action_day(&mut self) {
        self.action_undo = None;
        // A write that crossed midnight can still need index repair.
        if !self.has_action_warning() {
            self.action_feedback = None;
        }
    }

    fn sync_library(&mut self, retry_failed: bool, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        let state = self.state.read(cx);
        let count = state.review_count();
        let error = state.review_count_error().cloned();
        let version = LibraryVersion {
            root: state.library().root().to_path_buf(),
            day: chrono::Local::now().date_naive(),
            meetings: state.meetings_revision(),
            people: state.people_revision(),
            config: state.config().revision(),
            include_review: count.is_some_and(|count| count > 0),
            indexing: state.index_upgrade().blocks_review(),
        };
        if let Some(prior) = &self.library_version
            && (prior.day != version.day || prior.root != version.root)
        {
            if prior.root != version.root {
                self.action_feedback = None;
            }
            // The new version describes the pending read, not the previous day's checkboxes.
            self.rows = None;
            self.reset_action_day();
            cx.notify();
        }
        if self.review_count != count || self.review_error != error {
            self.review_count = count;
            self.review_error = error;
            cx.notify();
        }
        if self.library_version.as_ref() == Some(&version) {
            // A temporary fault can clear without a library revision. Retry
            // on an explicit request or a return visit, never on every notification.
            let failed = self.index_problem.is_some()
                || self.rows.as_ref().is_some_and(|rows| rows.action_error);
            if !retry_failed || !failed || self.library_read.is_some() {
                return;
            }
        }
        let (lib, config) = {
            let state = self.state.read(cx);
            (state.library().clone(), state.config().clone())
        };
        self.library_version = Some(version.clone());
        let read = cx
            .background_executor()
            .spawn(async move { LibraryRows::read(&lib, &config, version.include_review) });
        self.library_read = Some(cx.spawn(async move |view, cx| {
            let result = read.await;
            let _ = view.update(cx, |view, cx| {
                if view.library_version.as_ref() != Some(&version) {
                    return;
                }
                view.library_read = None;
                view.library_reads += 1;
                match result {
                    Ok(rows) => {
                        // Opening the index can itself repair pending manual actions.
                        if !rows.action_error
                            && matches!(view.action_feedback, Some((_, Key::ActionsSavedPending)))
                        {
                            view.action_feedback = None;
                        }
                        view.rows = Some(rows);
                        view.index_problem = None;
                    }
                    Err(problem) => {
                        view.rows = None;
                        view.index_problem = Some(problem);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn save_action(
        &mut self,
        shown: Option<&LibraryVersion>,
        edit: super::actions::data::Edit,
        undo: bool,
        cx: &mut Context<Self>,
    ) {
        use super::actions::data;
        if !self.active || self.action_write.is_some() {
            return;
        }
        let lib = self.state.read(cx).library().clone();
        let root = lib.root().to_path_buf();
        let day = chrono::Local::now().date_naive();
        // An input event from the previous frame can outlive a complete refresh.
        if shown != self.library_version.as_ref()
            || shown.is_none_or(|v| v.root != root || v.day != day)
        {
            self.sync_library(false, cx);
            if !self.has_action_warning() {
                self.action_feedback = Some((StatusKind::Attention, Key::ActionsListRefreshed));
            }
            cx.notify();
            return;
        }
        if (undo && self.action_undo.is_none()) || (!undo && self.rows.is_none()) {
            return;
        }
        let previous = self.action_undo.take();
        self.action_feedback = Some((StatusKind::Pending, Key::CommonSaving));
        let job = cx.background_spawn(async move { data::write(&lib, edit) });
        self.action_write = Some(cx.spawn(async move |weak, cx| {
            let result = job.await;
            let _ = weak.update(cx, |view, cx| {
                view.action_write = None;
                if view.state.read(cx).library().root() != root {
                    view.action_feedback = None;
                    cx.notify();
                    return;
                }
                // Discard any pre-write read even if Today is now hidden. The
                // revision bump below schedules a fresh read on the next visit.
                view.library_read = None;
                view.action_feedback = Some(match result {
                    Ok(reverse) => {
                        view.action_undo = (!undo).then_some(reverse);
                        (
                            StatusKind::Done,
                            if undo {
                                Key::ActionsReopened
                            } else {
                                Key::ActionsMarkedDone
                            },
                        )
                    }
                    Err(error) => {
                        if let Some(key) = data::published_warning(&error) {
                            (StatusKind::Attention, key)
                        } else {
                            // Failed attempts don't replace the last successful
                            // toggle. Retry Undo only if the writer was busy.
                            if !undo || matches!(error, broscribe_core::Error::LibraryBusy(_)) {
                                view.action_undo = previous;
                            }
                            (StatusKind::Failed, data::failure_key(&error))
                        }
                    }
                });
                if chrono::Local::now().date_naive() != day {
                    view.reset_action_day();
                }
                view.state.update(cx, |state, cx| {
                    state.library_changed(
                        &crate::watch::Changes {
                            index: true,
                            ..Default::default()
                        },
                        cx,
                    )
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn repair_index(&mut self, cx: &mut Context<Self>) {
        let Some(problem) = self.index_problem else {
            return;
        };
        if self.index_repair.as_ref().is_some_and(Feedback::pending) {
            return;
        }
        let args = match problem {
            IndexProblem::Missing | IndexProblem::NeedsRepair => {
                crate::views::settings::args(["library", "repair", "--only", "index", "--yes"])
            }
            IndexProblem::Unreadable => crate::views::settings::args(["index", "rebuild"]),
        };
        self.index_repair = Some(Feedback::Pending(Key::TodayRepairing));
        let task = self
            .state
            .read(cx)
            .run_cli(args, crate::jobs::ChildKind::Command, cx);
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |view, cx| {
                view.index_repair = match result {
                    Ok(_) => {
                        view.state.update(cx, |state, cx| state.refresh_all(cx));
                        None
                    }
                    Err(error) => Some(Feedback::RepairFailed(error)),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn policy_pending(&self) -> bool {
        self.policy_feedback
            .as_ref()
            .is_some_and(|(_, status)| status.pending())
    }

    fn refresh_calendar(&mut self, cx: &mut Context<Self>) {
        if self.calendar_read.is_some() || self.policy_pending() {
            return;
        }
        let Some(daemon) = self
            .daemon
            .as_ref()
            .map(|daemon| daemon.read(cx))
            .filter(|d| d.connected)
        else {
            if matches!(self.calendar, Calendar::Loading) {
                self.calendar = Calendar::Unavailable(Key::TodayCalendarAgent);
                cx.notify();
            }
            return;
        };
        let root = self.state.read(cx).library().root().to_owned();
        let read = daemon.request(
            Call::CalendarUpcoming {
                include_active: false,
                include_today: true,
                limit: CALENDAR_LIMIT,
                library: Some(root),
            },
            cx,
        );
        self.calendar_read = Some(cx.spawn(async move |view, cx| {
            let value = read.await;
            let _ = view.update(cx, |view, cx| {
                view.calendar_read = None;
                view.calendar = match value {
                    Ok(value) => serde_json::from_value::<UpcomingCalendar>(value)
                        .map(Calendar::Current)
                        .unwrap_or_else(|_| Calendar::Unavailable(Key::TodayCalendarFailed)),
                    Err(error) if error.code == "library_changed" => {
                        Calendar::Unavailable(Key::TodayCalendarOtherLibrary)
                    }
                    Err(error) => Calendar::Failed(error),
                };
                cx.notify();
            });
        }));
    }

    /// Opens an agenda link in the browser, off the UI thread. A link can hold the meeting's
    /// password and a launcher's error can quote it, so neither is shown or logged.
    fn join(&mut self, button: String, link: String, cx: &mut Context<Self>) {
        cx.notify();
        // The meeting can leave the calendar after this button was drawn.
        let now = self.state.read(cx).now();
        if !matches!(&self.calendar, Calendar::Current(calendar) if calendar
            .events
            .iter()
            .any(|event| event.end > now && event.join_link() == Some(&*link)))
        {
            return;
        }
        self.join_failed = None;
        let browser = self.state.read(cx).browser();
        let opened = cx.background_spawn(async move { browser.map(|b| b.open(&link)) });
        cx.spawn(async move |view, cx| {
            let error = match opened.await {
                Some(Ok(())) => return,
                failed => failed.and_then(Result::err),
            };
            let code = error.as_ref().map(|error| error.code());
            tracing::warn!(code, "a meeting link could not be opened");
            let _ = view.update(cx, |view, cx| {
                view.join_failed = Some(button);
                cx.notify();
            });
        })
        .detach();
    }

    fn set_policy(&mut self, id: String, policy: EventRecordingPolicy, cx: &mut Context<Self>) {
        let Calendar::Current(calendar) = &self.calendar else {
            return;
        };
        if self.policy_pending()
            || !calendar.events.iter().any(|event| {
                event.event_id.as_deref() == Some(&id)
                    && event.start > chrono::Utc::now()
                    && event.allows_policy(policy)
            })
        {
            return;
        }
        let Some(daemon) = self.daemon.as_ref().filter(|d| d.read(cx).connected) else {
            return;
        };
        self.calendar_read = None;
        self.policy_feedback = Some((id.clone(), Feedback::Pending(Key::TodayPolicySaving)));
        let write = daemon.read(cx).request(
            Call::CalendarPolicyOverride {
                event_id: id.clone(),
                policy,
            },
            cx,
        );
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = write.await;
            let _ = view.update(cx, |view, cx| {
                // Only the refreshed agenda can describe the current mic hold.
                let feedback = match result {
                    Ok(_) => Feedback::Done(Key::TodayPolicySaved),
                    Err(error) => Feedback::AgentFailed(Key::FeedbackTodayPolicy, error),
                };
                view.policy_feedback = Some((id, feedback));
                if view.active {
                    view.refresh_calendar(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn recording_command(&mut self, id: String, command: RecordingCommand, cx: &mut Context<Self>) {
        if self.recording_pending.contains(&id) {
            return;
        }
        let Some(daemon) = self
            .daemon
            .as_ref()
            .map(|d| d.read(cx))
            .filter(|d| d.connected)
        else {
            return;
        };
        let live = daemon
            .panel
            .recording
            .as_ref()
            .filter(|recording| recording.session_id == id);
        let call = match command {
            RecordingCommand::Stop if live.is_some() => Call::RecordStop {
                session_id: id.clone(),
            },
            RecordingCommand::Keep(generation) => {
                let Some(stop) = live
                    .and_then(|live| live.auto_stop.as_ref())
                    .filter(|stop| stop.generation == generation && stop.pending.is_some())
                else {
                    return;
                };
                panel::auto_stop_call(&id, stop, false, None)
            }
            RecordingCommand::Retry => {
                // Action-time authorization always re-verifies freshly via
                // `confirms_recording_library` (whereas display-time uses the
                // off-UI cached `feed.daemon_activity().is_some()`), then
                // validates against the freshly reconciled pending recordings
                // so queue-only Retry buttons work identically to daemon rows.
                let authorized =
                    confirms_recording_library(daemon, self.state.read(cx).library().root());
                let snapshot =
                    crate::views::activity::today_activity_snapshot(self.state.read(cx), cx);
                let pending = authorized.then_some(snapshot.pending_recordings.as_slice());
                let capture = Capture::read(
                    daemon,
                    &AgentStartStatus::Idle,
                    authorized,
                    pending,
                    self.local_worker_job_running,
                    i18n::locale(cx),
                );
                if !capture.saved_session_actions
                    || !capture.saving.iter().any(|row| {
                        row.id == id && matches!(row.phase, SavingPhase::Failed { retry: true })
                    })
                {
                    return;
                }
                Call::RecordRetry {
                    session_id: id.clone(),
                    request_id: RequestId::random(),
                }
            }
            _ => return,
        };
        let request = daemon.request(call, cx);
        self.recording_pending.insert(id.clone());
        self.recording_feedback.remove(&id);
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = request.await;
            let _ = view.update(cx, |view, cx| {
                view.recording_pending.remove(&id);
                if let Err(error) = result {
                    let action = match command {
                        RecordingCommand::Stop => Key::FeedbackTodayStop,
                        RecordingCommand::Keep(_) => Key::FeedbackTodayKeep,
                        RecordingCommand::Retry => Key::FeedbackTodayRetry,
                    };
                    view.recording_feedback
                        .insert(id, Feedback::AgentFailed(action, error));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_saved_meeting(
        &self,
        session: &str,
        meeting: &broscribe_core::MeetingId,
        cx: &mut Context<Self>,
    ) {
        let Some(daemon) = self.daemon.as_ref().map(|daemon| daemon.read(cx)) else {
            return;
        };
        // Action-time guard re-verifies freshly via `confirms_recording_library`
        // (same-turn library changes reject immediately before a redraw).
        let authorized = confirms_recording_library(daemon, self.state.read(cx).library().root());
        let capture = Capture::read(
            daemon,
            &AgentStartStatus::Idle,
            authorized,
            None,
            self.local_worker_job_running,
            i18n::locale(cx),
        );
        if capture.saved_session_actions
            && capture
                .saving
                .iter()
                .any(|row| row.id == session && row.meeting.as_ref() == Some(meeting))
        {
            self.state
                .update(cx, |state, cx| state.open_meeting(meeting.clone(), cx));
        }
    }

    fn emit(&self, event: AppEvent, cx: &mut Context<Self>) {
        self.state.update(cx, |_, cx| cx.emit(event));
    }

    fn navigate(&self, route: Route, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| state.navigate(route, cx));
    }
}

#[derive(Clone, Copy)]
enum RecordingCommand {
    Stop,
    Keep(u64),
    Retry,
}
