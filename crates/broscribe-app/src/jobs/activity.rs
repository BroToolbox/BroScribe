//! The observable Activity data consumed by the shell.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use broscribe_core::activity::{
    self, ActivityAction, ActivityCopyMeta, ActivityItem, ActivityKind, ActivityProgress,
    ActivitySnapshot, ActivityState, ActivityVerb, CleanupDetails, JobFailureDetails,
    RecordingSessionLookup, UNREADABLE_CLEANUP_LIST_ROW,
};
use broscribe_core::cleanup::LeftItem;
use broscribe_core::queue::{JobId, RECORD_FINAL_KIND};
use broscribe_core::schema::now;
use broscribe_core::{Library, MeetingId};
use broscribe_ipc::Event;
use broscribe_ipc::protocol::{
    DiscardReceipt, JournalIssue, RecordingStatus, StoppedRecordingState,
};
use broscribe_ipc::recording_words;
use broscribe_platform_native::NativePlatform;
use chrono::{DateTime, FixedOffset, Utc};
use gpui::{App, Context, Entity, Subscription, Task, WeakEntity};

use crate::daemon::{DaemonClient, DaemonEvent};
use crate::i18n::{self, Key, Locale, PluralKey};
use crate::state::AppState;

/// Implemented by state that belongs to the app, such as download progress
/// received over a child process's pipes.
pub trait ActivityProvider {
    fn activity_items(&self) -> Vec<ActivityItem>;
}

type DownloadAction = Rc<dyn Fn(&mut App) -> bool>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct DaemonRecordingSessions {
    library: String,
    sessions: HashMap<String, RecordingSessionLookup>,
}

/// Active capture snapshot stored beside [`ActivityFeed::shown`] (no 1 Hz elapsed clock).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActiveRecordingSnapshot {
    pub session_id: String,
    pub title: Option<String>,
    pub paused: bool,
    pub started_at: DateTime<FixedOffset>,
}

/// Coarse stopped-recording phase (no 1 Hz countdown or progress fraction churn).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StoppedSessionPhase {
    Queued {
        ahead: usize,
    },
    Running,
    Retrying {
        attempts: u32,
        error: Option<String>,
    },
    Failed {
        error: Option<String>,
    },
    Discarding {
        inspection_error: Option<String>,
    },
}

impl StoppedSessionPhase {
    pub(crate) fn is_recovery_placeholder(&self) -> bool {
        matches!(
            self,
            Self::Retrying {
                attempts: 0,
                error: None
            }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoppedSessionSnapshot {
    pub session_id: String,
    pub title: Option<String>,
    pub phase: StoppedSessionPhase,
    pub stopped_at: DateTime<Utc>,
    pub stop_reason: Option<String>,
    pub conflict_paths: Option<String>,
    pub frozen_journal_folder: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedSessionSnapshot {
    pub meeting_id: String,
    pub title: Option<String>,
    pub saved_at: DateTime<Utc>,
}

/// Value-compared, library-authorized daemon snapshot stored beside
/// [`ActivityFeed::shown`]. Never merged into `ActivityFeed::items()`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DaemonActivitySnapshot {
    pub active: Option<ActiveRecordingSnapshot>,
    pub stopped: Vec<StoppedSessionSnapshot>,
    pub saved_sessions: HashMap<String, SavedSessionSnapshot>,
    pub journal_issues: Vec<JournalIssue>,
    pub running_job_id: Option<String>,
}

impl DaemonActivitySnapshot {
    pub(crate) fn from_state(state: &broscribe_ipc::DaemonState) -> Self {
        let active = state.recording.as_ref().map(|r| ActiveRecordingSnapshot {
            session_id: r.session_id.clone(),
            title: r.title.clone(),
            paused: r.status == RecordingStatus::Paused,
            started_at: r.started_at,
        });
        let stopped = state
            .stopped
            .iter()
            .map(|s| {
                let (phase, conflict_paths) = match &s.state {
                    StoppedRecordingState::Queued { ahead } => {
                        (StoppedSessionPhase::Queued { ahead: *ahead }, None)
                    }
                    StoppedRecordingState::Running { .. } => (StoppedSessionPhase::Running, None),
                    StoppedRecordingState::Retrying {
                        attempts, error, ..
                    } => (
                        StoppedSessionPhase::Retrying {
                            attempts: *attempts,
                            error: error.clone(),
                        },
                        recording_words::conflicting_folders(error.as_deref()).map(str::to_owned),
                    ),
                    StoppedRecordingState::Failed { error } => (
                        StoppedSessionPhase::Failed {
                            error: error.clone(),
                        },
                        recording_words::conflicting_folders(error.as_deref()).map(str::to_owned),
                    ),
                    StoppedRecordingState::Discarding { inspection_error } => (
                        StoppedSessionPhase::Discarding {
                            inspection_error: inspection_error.clone(),
                        },
                        None,
                    ),
                };
                StoppedSessionSnapshot {
                    session_id: s.session_id.clone(),
                    title: s.title.clone(),
                    phase,
                    stopped_at: s.stopped_at,
                    stop_reason: s.stop_reason.clone(),
                    conflict_paths,
                    frozen_journal_folder: s.frozen_journal_folder.clone(),
                }
            })
            .collect();
        let saved_sessions = state
            .saved
            .iter()
            .map(|s| {
                (
                    s.session_id.clone(),
                    SavedSessionSnapshot {
                        meeting_id: s.meeting_id.clone(),
                        title: s.title.clone(),
                        saved_at: s.saved_at,
                    },
                )
            })
            .collect();
        Self {
            active,
            stopped,
            saved_sessions,
            journal_issues: state.journal_issues.clone(),
            running_job_id: state.jobs.running.as_ref().map(|p| p.job_id.clone()),
        }
    }

    pub(crate) fn any_job_running(&self) -> bool {
        self.running_job_id.is_some()
    }
}

/// Authoritative readiness of the on-disk queue snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum QueueSnapshotState {
    #[default]
    Unloaded,
    Loaded {
        queue_unreadable: bool,
        unreadable_job_ids: HashSet<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PublishedReadiness {
    queue_snapshot_state: QueueSnapshotState,
    daemon_activity: Option<DaemonActivitySnapshot>,
    suppressed_failures: HashMap<String, Option<String>>,
    session_meetings: HashMap<String, MeetingId>,
}

const OPEN_CANONICAL_RETRY_INITIAL: Duration = Duration::from_millis(250);
const OPEN_CANONICAL_RETRY_MAX: Duration = Duration::from_secs(10);

fn open_canonical_retry_delay(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(6);
    OPEN_CANONICAL_RETRY_INITIAL
        .saturating_mul(1u32 << shift)
        .min(OPEN_CANONICAL_RETRY_MAX)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum OpenCanonical {
    #[default]
    Pending,
    /// Open-library root could not be canonicalized on the last attempt;
    /// keep daemon authority unresolved (no grants) and retry off-UI with
    /// capped exponential backoff.
    Retry {
        attempts: u32,
        next_retry_at: Option<std::time::Instant>,
    },
    Resolved(PathBuf),
}

/// Off-UI canonical library comparison cached across daemon state events.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum CachedLibraryAuthority {
    #[default]
    Unresolved,
    Resolved {
        reported: String,
        matches_open: bool,
    },
}

struct PendingDaemonState {
    library: String,
    discard_receipts: BTreeMap<String, DiscardReceipt>,
    discard_left_in_place: BTreeMap<String, Vec<LeftItem>>,
    daemon_snapshot: DaemonActivitySnapshot,
    recording_sessions: Option<DaemonRecordingSessions>,
}

/// Compact iterative range-max segment tree over `started_at` for O(log K)
/// first-index lookup of `rows` sharing an `import_path`.
struct PathRowIndex {
    row_indices: Vec<usize>,
    size: usize,
    tree: Vec<Option<DateTime<FixedOffset>>>,
}

impl PathRowIndex {
    fn new() -> Self {
        Self {
            row_indices: Vec::new(),
            size: 1,
            tree: vec![None; 2],
        }
    }

    fn push(&mut self, row_idx: usize, started_at: DateTime<FixedOffset>) {
        let k = self.row_indices.len();
        self.row_indices.push(row_idx);
        if k >= self.size {
            let new_size = (k + 1).next_power_of_two();
            let mut new_tree = vec![None; new_size * 2];
            for i in 0..k {
                new_tree[new_size + i] = self.tree[self.size + i];
            }
            new_tree[new_size + k] = Some(started_at);
            for i in (1..new_size).rev() {
                new_tree[i] = new_tree[i * 2].max(new_tree[i * 2 + 1]);
            }
            self.size = new_size;
            self.tree = new_tree;
        } else {
            self.update(k, started_at);
        }
    }

    fn update(&mut self, k: usize, started_at: DateTime<FixedOffset>) {
        let mut pos = self.size + k;
        self.tree[pos] = Some(started_at);
        pos >>= 1;
        while pos > 0 {
            self.tree[pos] = self.tree[pos * 2].max(self.tree[pos * 2 + 1]);
            pos >>= 1;
        }
    }

    fn first_at_least(&self, threshold: DateTime<FixedOffset>) -> Option<(usize, usize)> {
        if self.row_indices.is_empty() || self.tree[1].is_none_or(|max| max < threshold) {
            return None;
        }
        let mut node = 1;
        while node < self.size {
            if self.tree[node * 2].is_some_and(|max| max >= threshold) {
                node *= 2;
            } else {
                node = node * 2 + 1;
            }
        }
        let k = node - self.size;
        self.row_indices.get(k).copied().map(|idx| (k, idx))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DownloadName {
    Registry(String),
    Label(Key),
}

impl DownloadName {
    fn text_in(&self, locale: Locale) -> &str {
        match self {
            Self::Registry(name) => name,
            Self::Label(key) => i18n::t_in(locale, *key),
        }
    }

    pub(crate) fn running_in(&self, locale: Locale) -> String {
        i18n::fmt_in(
            locale,
            Key::ActivityDownloadRunning,
            &[("model", self.text_in(locale))],
        )
    }
}

/// Keep progress as data so a locale change never needs another download
/// event or a lookup in a possibly different model catalog.
pub(crate) struct DownloadRow {
    pub id: String,
    pub name: DownloadName,
    pub started_at: DateTime<FixedOffset>,
    // Keep the deadline chosen at completion, even after a time zone change.
    pub expires_at: Option<DateTime<FixedOffset>>,
    pub status: DownloadActivity,
}

const COMMAND_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandStatus {
    Sending,
    AwaitingRefresh,
}

struct CommandReceipt {
    action: ActivityAction,
    state: ActivityState,
    started_at: DateTime<FixedOffset>,
    /// The raw `item.failure_attempt` used by [`Self::matches`].
    failure_attempt: Option<String>,
    /// The resolved attempt token sent to `dismiss_failed` (action `--attempt`
    /// or `model::failure_attempt(item)`), preserved across unreadable refreshes
    /// so Case (b) can retire it if the job moved on.
    dismiss_attempt: Option<String>,
    timeout: Option<Task<()>>,
}

impl CommandReceipt {
    fn matches(&self, item: &ActivityItem) -> bool {
        if self.action.verb == ActivityVerb::Cancel {
            // The cancel arguments already carry the generation run token.
            // Queued can become Running while the same run is being cancelled.
            item.actions.contains(&self.action)
        } else {
            item.state == self.state
                && item.started_at == self.started_at
                && item.failure_attempt == self.failure_attempt
        }
    }
}

// Only the label and progress text depend on the UI language. Keep the
// original actions, timestamps and support details when redrawing a receipt.
type ActivityText = Box<dyn Fn(Locale) -> (String, String)>;

struct RemovalResult {
    item: ActivityItem,
    details: String,
    folder: Option<PathBuf>,
    text: ActivityText,
}

pub struct ActivityFeed {
    queue: Vec<ActivityItem>,
    queue_ids: HashSet<String>,
    cleanup_details: HashMap<String, CleanupDetails>,
    extra_cleanup_details: HashMap<String, String>,
    extra_cleanup_folders: HashMap<String, PathBuf>,
    job_details: HashMap<String, JobFailureDetails>,
    // Raw queue data is never interpolated into desktop text. Retain the
    // cause for live relabeling independently of the English diagnostic.
    generation_failures: HashMap<String, String>,
    suppressed_failures: HashMap<String, Option<String>>,
    suppressed_import_paths: HashMap<PathBuf, DateTime<FixedOffset>>,
    session_meetings: HashMap<String, MeetingId>,
    removal_results: Vec<RemovalResult>,
    local: BTreeMap<&'static str, LocalActivity>,
    setup_download: Option<DownloadRow>,
    downloads: BTreeMap<String, DownloadRow>,
    shown: Vec<ActivityItem>,
    pending_removal_ids: HashSet<String>,
    queue_snapshot_state: QueueSnapshotState,
    daemon_activity: Option<DaemonActivitySnapshot>,
    published_readiness: PublishedReadiness,
    commands: BTreeMap<String, CommandReceipt>,
    download_actions: BTreeMap<String, (DownloadAction, Option<DownloadAction>)>,
    recording_sessions: Option<DaemonRecordingSessions>,
    queue_recording_sessions: Option<DaemonRecordingSessions>,
    open_canonical: OpenCanonical,
    open_canonical_gen: u64,
    authority: CachedLibraryAuthority,
    reported_authority_gen: u64,
    pending_daemon_state: Option<PendingDaemonState>,
    open_canonical_task: Option<Task<()>>,
    authority_task: Option<Task<()>>,
    daemon_subscription: Option<Subscription>,
    state: Option<WeakEntity<AppState>>,
    failure_seq: Arc<AtomicU64>,
    refresh_generation: u64,
    next_id: u64,
    loading: bool,
    refresh_again: bool,
    expiry: Option<(DateTime<FixedOffset>, Task<()>)>,
    lease_check: Option<Task<()>>,
}

impl Default for ActivityFeed {
    fn default() -> Self {
        Self::new(Arc::new(AtomicU64::new(0)))
    }
}

struct LocalActivity {
    items: Vec<ActivityItem>,
    text: Option<ActivityText>,
    details: Option<String>,
}

impl ActivityFeed {
    pub(crate) fn new(failure_seq: Arc<AtomicU64>) -> Self {
        Self {
            queue: Vec::new(),
            queue_ids: HashSet::new(),
            cleanup_details: HashMap::new(),
            extra_cleanup_details: HashMap::new(),
            extra_cleanup_folders: HashMap::new(),
            job_details: HashMap::new(),
            generation_failures: HashMap::new(),
            suppressed_failures: HashMap::new(),
            suppressed_import_paths: HashMap::new(),
            session_meetings: HashMap::new(),
            removal_results: Vec::new(),
            local: BTreeMap::new(),
            setup_download: None,
            downloads: BTreeMap::new(),
            shown: Vec::new(),
            pending_removal_ids: HashSet::new(),
            queue_snapshot_state: QueueSnapshotState::Unloaded,
            daemon_activity: None,
            published_readiness: PublishedReadiness::default(),
            commands: BTreeMap::new(),
            download_actions: BTreeMap::new(),
            recording_sessions: None,
            queue_recording_sessions: None,
            open_canonical: OpenCanonical::Pending,
            open_canonical_gen: 0,
            authority: CachedLibraryAuthority::Unresolved,
            reported_authority_gen: 0,
            pending_daemon_state: None,
            open_canonical_task: None,
            authority_task: None,
            daemon_subscription: None,
            state: None,
            failure_seq,
            refresh_generation: 0,
            next_id: 0,
            loading: false,
            refresh_again: false,
            expiry: None,
            lease_check: None,
        }
    }

    pub(crate) fn attach_state(&mut self, state: WeakEntity<AppState>) {
        self.state = Some(state);
    }

    /// Observe this entity for changes, then read the current rows.
    pub fn items(&self) -> &[ActivityItem] {
        &self.shown
    }

    pub(crate) fn daemon_activity(&self) -> Option<&DaemonActivitySnapshot> {
        self.daemon_activity.as_ref()
    }

    pub fn queue_snapshot_state(&self) -> &QueueSnapshotState {
        &self.queue_snapshot_state
    }

    pub(crate) fn queue_is_idle(&self) -> bool {
        matches!(&self.queue_snapshot_state, QueueSnapshotState::Loaded {
            queue_unreadable: false, unreadable_job_ids
        } if unreadable_job_ids.is_empty())
            && !self
                .shown
                .iter()
                .any(|item| matches!(item.state, ActivityState::Running | ActivityState::Queued))
    }

    pub fn session_meeting(&self, session_id: &str) -> Option<&MeetingId> {
        self.session_meetings.get(session_id)
    }

    pub(crate) fn is_pending_removal(&self, row_id: &str) -> bool {
        self.pending_removal_ids.contains(row_id)
    }

    /// Whether a daemon-only failure or daemon-sourced worker failure for
    /// `job_id` may be projected (requires a readable queue snapshot that did
    /// not fail to parse `job_id`).
    pub(crate) fn can_project_daemon_failure(&self, job_id: &str) -> bool {
        matches!(
            &self.queue_snapshot_state,
            QueueSnapshotState::Loaded {
                queue_unreadable: false,
                unreadable_job_ids,
            } if !unreadable_job_ids.contains(job_id)
        )
    }

    pub(crate) fn pending_dismiss_attempt(&self, job_id: &str) -> Option<&str> {
        let receipt = self.commands.get(job_id)?;
        (receipt.action.verb == ActivityVerb::Dismiss)
            .then_some(receipt.dismiss_attempt.as_deref())
            .flatten()
    }

    /// Discards any in-flight queue snapshot and schedules a follow-up read
    /// once it finishes; does nothing when idle.
    pub(crate) fn invalidate_in_flight(&mut self) {
        if self.loading {
            self.refresh_generation = self.refresh_generation.wrapping_add(1);
            self.refresh_again = true;
        }
    }

    /// Discards any in-flight queue snapshot and ensures a fresh read runs.
    pub(crate) fn invalidate_and_refresh(&mut self, lib: &Library, cx: &mut Context<Self>) {
        self.refresh_generation = self.refresh_generation.wrapping_add(1);
        self.refresh(lib, cx);
    }

    #[cfg(test)]
    pub(crate) fn authorize_daemon_for_tests(
        &mut self,
        snapshot: DaemonActivitySnapshot,
        cx: &mut Context<Self>,
    ) {
        self.daemon_activity = Some(snapshot);
        self.publish(cx);
    }

    #[cfg(test)]
    pub(crate) fn set_queue_snapshot_state_for_tests(
        &mut self,
        state: QueueSnapshotState,
        cx: &mut Context<Self>,
    ) {
        self.queue_snapshot_state = state;
        self.publish(cx);
    }

    pub(crate) fn is_queue_item(&self, id: &str) -> bool {
        self.queue_ids.contains(id)
    }

    pub(crate) fn generation_failure(&self, id: &str) -> Option<&str> {
        self.generation_failures.get(id).map(String::as_str)
    }

    fn set_queue(&mut self, mut queue: Vec<ActivityItem>) {
        // Core only has an English placeholder when no cause is known.
        // Consume it once at this boundary. The UI uses ActivityState::Failed
        // for its badge and leaves the detail available for a worker event.
        for item in &mut queue {
            if item.state == ActivityState::Failed
                && item.progress.words == broscribe_core::activity::FAILED_PLACEHOLDER
            {
                item.progress.words.clear();
            }
        }
        self.queue_ids = queue.iter().map(|item| item.id.clone()).collect();
        self.queue = queue;
    }

    pub(crate) fn job_failure_details(&self, id: &str) -> Option<&JobFailureDetails> {
        self.job_details.get(id)
    }

    /// Whether the latest queue snapshot intentionally hid `job_id` (durably
    /// dismissed or a superseded mid-recording draft) so transient worker
    /// events must not resurrect it.
    pub(crate) fn is_suppressed_failure(&self, job_id: &str, attempt: Option<&str>) -> bool {
        let Some(suppressed_attempt) = self.suppressed_failures.get(job_id) else {
            return false;
        };
        match (attempt, suppressed_attempt.as_deref()) {
            (Some(attempt), Some(suppressed)) if attempt.starts_with("queue:") => {
                attempt == suppressed
            }
            _ => true,
        }
    }

    /// The items behind a pending removal's row, with their paths: what
    /// Copy details puts on the clipboard.
    pub(crate) fn cleanup_details(&self, id: &str) -> Option<&str> {
        self.cleanup_details
            .get(id)
            .map(|details| details.text.as_str())
            .filter(|text| !text.is_empty())
            .or_else(|| self.extra_cleanup_details.get(id).map(String::as_str))
    }

    pub(crate) fn cleanup_folder(&self, id: &str) -> Option<&std::path::Path> {
        self.cleanup_details
            .get(id)
            .and_then(|details| details.folder.as_deref())
            .or_else(|| self.extra_cleanup_folders.get(id).map(PathBuf::as_path))
    }

    fn next_removal_id(&mut self) -> String {
        self.next_id += 1;
        format!("removal-result:{}", self.next_id)
    }

    pub(crate) fn deletion_completed(
        &mut self,
        receipt: Rc<crate::state::MeetingDeletion>,
        result: crate::views::removal_result::LeftInPlace,
        cx: &mut Context<Self>,
    ) {
        self.maintenance_removal_completed(
            result.details,
            result.folder,
            move |locale| (receipt.heading_in(locale), receipt.left_in(locale)),
            cx,
        );
    }

    pub(crate) fn maintenance_removal_completed(
        &mut self,
        details: String,
        folder: Option<std::path::PathBuf>,
        text: impl Fn(Locale) -> (String, String) + 'static,
        cx: &mut Context<Self>,
    ) {
        let id = self.next_removal_id();
        self.removal_completed_at(id, details, folder, now(), None, Box::new(text), cx);
    }

    pub(crate) fn relabel_receipts(&mut self, cx: &mut Context<Self>) {
        let locale = i18n::locale(cx);
        let mut changed = self.setup_download.is_some() || !self.downloads.is_empty();
        for result in &mut self.removal_results {
            (result.item.label, result.item.progress.words) = (result.text)(locale);
            changed = true;
        }
        for local in self.local.values_mut() {
            if let (Some(text), [item]) = (&local.text, local.items.as_mut_slice()) {
                (item.label, item.progress.words) = text(locale);
                changed = true;
            }
        }
        if changed {
            self.publish(cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn removal_completed_at(
        &mut self,
        id: String,
        details: String,
        folder: Option<PathBuf>,
        at: DateTime<FixedOffset>,
        discard: Option<(String, bool)>,
        text: ActivityText,
        cx: &mut Context<Self>,
    ) {
        let (label, words) = text(i18n::locale(cx));
        let copy_meta = discard
            .as_ref()
            .map(|(_, recording_remains)| ActivityCopyMeta {
                recording_remains: *recording_remains,
                ..Default::default()
            });
        self.removal_results.retain(|r| r.item.id != id);
        self.removal_results.push(RemovalResult {
            item: ActivityItem {
                id,
                kind: ActivityKind::Other,
                label,
                meeting: None,
                target: None,
                state: ActivityState::DoneRecently,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words,
                },
                started_at: at,
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                actions: Vec::new(),
                expires_at: Some(activity::done_today_expiry(at)),
                related_meetings: Vec::new(),
                import_path: None,
                session_id: discard.map(|(session, _)| session),
                missing_model_id: None,
                copy_meta,
            },
            details,
            folder,
            text,
        });
        self.publish(cx);
    }

    fn show_discard(
        &mut self,
        session: &str,
        receipt: &DiscardReceipt,
        items: &[LeftItem],
        cx: &mut Context<Self>,
    ) {
        let id = format!("discard-result:{session}");
        let at = receipt.completed_at;
        if activity::done_today_expiry(at) <= now()
            || items.is_empty()
            || self
                .removal_results
                .iter()
                .any(|r| r.item.id == id && r.item.started_at == at)
        {
            return;
        }
        let title = receipt
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let started_at = receipt.started_at.map(|at| at.fixed_offset());
        let outcome = if receipt.recording_remains {
            Key::ActivityResultKept
        } else {
            Key::ActivityResultDiscarded
        };
        let has_legacy = items
            .iter()
            .any(|item| item.reason == broscribe_core::cleanup::Left::LegacyAudio);
        let count = items.len() as u64;
        let folder = has_legacy
            .then(|| crate::views::removal_result::legacy_folder(items))
            .flatten();
        let details = LeftItem::details(items);
        self.removal_completed_at(
            id,
            format!("Recording session: {session}\n{details}"),
            folder,
            at,
            Some((session.to_owned(), receipt.recording_remains)),
            Box::new(move |locale| {
                let name = title.clone().unwrap_or_else(|| {
                    started_at.map_or_else(
                        || i18n::t_in(locale, Key::CommonUntitledMeeting).to_owned(),
                        |at| crate::ui::format::recording_from_in(locale, &at),
                    )
                });
                let words = if has_legacy {
                    i18n::t_in(locale, Key::ActivityFeedbackLegacyLeftInPlace).into()
                } else {
                    i18n::plural_in(locale, PluralKey::ActivityResultLeft, count)
                };
                (format!("{} · {name}", i18n::t_in(locale, outcome)), words)
            }),
            cx,
        );
    }

    pub(crate) fn cleanup_target_name(&self, id: &str) -> Option<&str> {
        self.cleanup_details.get(id)?.target_name.as_deref()
    }

    pub(crate) fn cleanup_interruption_warning(&self, id: &str) -> Option<&'static str> {
        self.cleanup_details.get(id)?.interruption_warning
    }

    pub(crate) fn cleanup_target(&self, id: &str) -> Option<&broscribe_core::cleanup::Target> {
        self.cleanup_details.get(id)?.target.as_ref()
    }

    pub(crate) fn pending_removals(&self) -> impl Iterator<Item = &ActivityItem> {
        self.shown
            .iter()
            .filter(|item| self.cleanup_target(&item.id).is_some())
    }

    pub(crate) fn pending_removals_problem_in(&self, locale: Locale) -> Option<String> {
        self.shown
            .iter()
            .find(|item| item.id == UNREADABLE_CLEANUP_LIST_ROW)
            .map(|item| crate::views::activity::pending_list_problem_in(item, locale))
    }

    pub(crate) fn command_status(&self, item: &ActivityItem) -> Option<CommandStatus> {
        let receipt = self.commands.get(&item.id)?;
        if receipt.timeout.is_none() {
            Some(CommandStatus::Sending)
        } else {
            receipt
                .matches(item)
                .then_some(CommandStatus::AwaitingRefresh)
        }
    }

    pub(crate) fn begin_command(
        &mut self,
        item: &ActivityItem,
        action: &ActivityAction,
        cx: &mut Context<Self>,
    ) -> bool {
        self.begin_command_with_dismiss_attempt(item, action, None, cx)
    }

    pub(crate) fn begin_command_with_dismiss_attempt(
        &mut self,
        item: &ActivityItem,
        action: &ActivityAction,
        dismiss_attempt: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        use std::collections::btree_map::Entry;

        let Entry::Vacant(slot) = self.commands.entry(item.id.clone()) else {
            return false;
        };
        slot.insert(CommandReceipt {
            action: action.clone(),
            state: item.state,
            started_at: item.started_at,
            failure_attempt: item.failure_attempt.clone(),
            dismiss_attempt,
            timeout: None,
        });
        cx.notify();
        true
    }

    pub(crate) fn finish_command(&mut self, id: &str, succeeded: bool, cx: &mut Context<Self>) {
        let Some(receipt) = self.commands.get_mut(id) else {
            return;
        };
        if succeeded
            && self
                .queue
                .iter()
                .any(|item| item.id == id && receipt.matches(item))
        {
            let id = id.to_owned();
            receipt.timeout = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(COMMAND_REFRESH_TIMEOUT)
                    .await;
                let _ = this.update(cx, |feed, cx| {
                    feed.commands.remove(&id);
                    cx.notify();
                });
            }));
        } else {
            self.commands.remove(id);
        }
        cx.notify();
    }

    pub(crate) fn observe_daemon(
        &mut self,
        daemon: &Entity<DaemonClient>,
        library: Library,
        cx: &mut Context<Self>,
    ) {
        self.open_canonical_gen = self.open_canonical_gen.wrapping_add(1);
        self.reported_authority_gen = self.reported_authority_gen.wrapping_add(1);
        self.open_canonical = OpenCanonical::Pending;
        self.authority = CachedLibraryAuthority::Unresolved;
        self.pending_daemon_state = None;
        self.authority_task = None;
        self.daemon_activity = None;
        self.set_recording_sessions(None, &library, cx);

        self.start_open_canonical_lookup(library.clone(), 0, None, cx);

        self.daemon_subscription =
            Some(cx.subscribe(daemon, move |feed, _, event, cx| match event {
                DaemonEvent::Received(Event::State(state)) => {
                    if state.startup_pending {
                        feed.invalidate_reported_authority(&library, cx);
                        return;
                    }
                    let recording_sessions =
                        state
                            .recording_session_lookups()
                            .map(|sessions| DaemonRecordingSessions {
                                library: state.library.clone(),
                                sessions,
                            });
                    let pending = PendingDaemonState {
                        library: state.library.clone(),
                        discard_receipts: state.discard_receipts.clone(),
                        discard_left_in_place: state.discard_left_in_place.clone(),
                        daemon_snapshot: DaemonActivitySnapshot::from_state(state),
                        recording_sessions,
                    };
                    feed.resolve_daemon_authority(pending, &library, cx);
                }
                DaemonEvent::Disconnected | DaemonEvent::Received(Event::Lagged { .. }) => {
                    feed.invalidate_reported_authority(&library, cx);
                }
                _ => {}
            }));
    }

    fn start_open_canonical_lookup(
        &mut self,
        library: Library,
        attempts: u32,
        delay: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        self.open_canonical_gen = self.open_canonical_gen.wrapping_add(1);
        let open_gen = self.open_canonical_gen;
        let root = library.root().to_path_buf();
        self.open_canonical_task = Some(cx.spawn(async move |this, cx| {
            if let Some(delay) = delay
                && !delay.is_zero()
            {
                cx.background_executor().timer(delay).await;
            }
            let canonical = cx
                .background_executor()
                .spawn(async move { root.canonicalize().ok() })
                .await;
            let _ = this.update(cx, |feed, cx| {
                if feed.open_canonical_gen != open_gen {
                    return;
                }
                feed.open_canonical_task = None;
                match canonical {
                    Some(path) => {
                        feed.open_canonical = OpenCanonical::Resolved(path);
                        if let Some(pending) = feed.pending_daemon_state.take() {
                            feed.resolve_daemon_authority(pending, &library, cx);
                        }
                    }
                    None => {
                        let next_attempts = attempts.saturating_add(1);
                        let backoff = open_canonical_retry_delay(next_attempts);
                        feed.open_canonical = OpenCanonical::Retry {
                            attempts: next_attempts,
                            next_retry_at: Some(std::time::Instant::now() + backoff),
                        };
                        feed.authority = CachedLibraryAuthority::Unresolved;
                        let had_daemon = feed.daemon_activity.take().is_some();
                        if feed.recording_sessions.is_some() {
                            feed.set_recording_sessions(None, &library, cx);
                        } else if had_daemon {
                            feed.publish(cx);
                        }
                        if feed.pending_daemon_state.is_some() {
                            feed.start_open_canonical_lookup(
                                library,
                                next_attempts,
                                Some(backoff),
                                cx,
                            );
                        }
                    }
                }
            });
        }));
    }

    fn invalidate_reported_authority(&mut self, library: &Library, cx: &mut Context<Self>) {
        self.reported_authority_gen = self.reported_authority_gen.wrapping_add(1);
        self.authority = CachedLibraryAuthority::Unresolved;
        self.pending_daemon_state = None;
        self.authority_task = None;
        if matches!(self.open_canonical, OpenCanonical::Retry { .. }) {
            self.open_canonical_gen = self.open_canonical_gen.wrapping_add(1);
            self.open_canonical_task = None;
            self.open_canonical = OpenCanonical::Retry {
                attempts: 0,
                next_retry_at: None,
            };
        }
        let had_daemon = self.daemon_activity.take().is_some();
        let had_sessions = self.recording_sessions.is_some();
        if had_sessions {
            self.set_recording_sessions(None, library, cx);
        } else if had_daemon {
            self.publish(cx);
        }
    }

    fn resolve_authority_sync(
        &mut self,
        pending: PendingDaemonState,
        matches_open: bool,
        library: &Library,
        cx: &mut Context<Self>,
    ) {
        self.reported_authority_gen = self.reported_authority_gen.wrapping_add(1);
        self.authority_task = None;
        self.pending_daemon_state = None;
        self.authority = CachedLibraryAuthority::Resolved {
            reported: pending.library.clone(),
            matches_open,
        };
        self.apply_authorized_daemon_state(pending, matches_open, library, cx);
    }

    fn resolve_daemon_authority(
        &mut self,
        pending: PendingDaemonState,
        library: &Library,
        cx: &mut Context<Self>,
    ) {
        if let CachedLibraryAuthority::Resolved {
            reported,
            matches_open,
        } = &self.authority
            && reported == &pending.library
        {
            let matches_open = *matches_open;
            if self.authority_task.is_some() || self.pending_daemon_state.is_some() {
                self.reported_authority_gen = self.reported_authority_gen.wrapping_add(1);
                self.authority_task = None;
                self.pending_daemon_state = None;
            }
            self.apply_authorized_daemon_state(pending, matches_open, library, cx);
            return;
        }
        match &self.open_canonical {
            OpenCanonical::Pending => {
                self.pending_daemon_state = Some(pending);
            }
            OpenCanonical::Retry {
                attempts,
                next_retry_at,
            } => {
                let attempts = *attempts;
                let delay = next_retry_at
                    .and_then(|at| at.checked_duration_since(std::time::Instant::now()));
                self.pending_daemon_state = Some(pending);
                if self.open_canonical_task.is_none() {
                    self.start_open_canonical_lookup(library.clone(), attempts, delay, cx);
                }
            }
            OpenCanonical::Resolved(open_canon) => {
                let open_canon = open_canon.clone();
                let reported_path = Path::new(&pending.library);
                if !reported_path.is_absolute()
                    || pending.library.contains(char::REPLACEMENT_CHARACTER)
                {
                    self.resolve_authority_sync(pending, false, library, cx);
                    return;
                }
                if reported_path == open_canon.as_path() {
                    // Fast path: zero async hop, zero UI-thread filesystem I/O (K36).
                    self.resolve_authority_sync(pending, true, library, cx);
                    return;
                }
                if self.authority_task.is_some()
                    && self
                        .pending_daemon_state
                        .as_ref()
                        .is_some_and(|p| p.library == pending.library)
                {
                    // Reuse the in-flight canonicalization for the same path
                    // while refreshing the buffered snapshot so rapid daemon
                    // updates cannot starve resolution.
                    self.pending_daemon_state = Some(pending);
                    return;
                }
                self.reported_authority_gen = self.reported_authority_gen.wrapping_add(1);
                let auth_gen = self.reported_authority_gen;
                self.authority = CachedLibraryAuthority::Unresolved;
                let had_daemon = self.daemon_activity.take().is_some();
                if self.recording_sessions.is_some() {
                    self.set_recording_sessions(None, library, cx);
                } else if had_daemon {
                    self.publish(cx);
                }
                let reported_str = pending.library.clone();
                let lib_clone = library.clone();
                self.pending_daemon_state = Some(pending);
                self.authority_task = Some(cx.spawn(async move |this, cx| {
                    let reported_for_bg = reported_str.clone();
                    let resolved = cx
                        .background_executor()
                        .spawn(async move {
                            Path::new(&reported_for_bg)
                                .canonicalize()
                                .ok()
                                .map(|agent| agent == open_canon)
                        })
                        .await;
                    let _ = this.update(cx, |feed, cx| {
                        if feed.reported_authority_gen != auth_gen {
                            return;
                        }
                        feed.authority_task = None;
                        if feed
                            .pending_daemon_state
                            .as_ref()
                            .is_some_and(|p| p.library == reported_str)
                        {
                            let pending = feed.pending_daemon_state.take().unwrap();
                            let matches_open = match resolved {
                                Some(matches) => {
                                    feed.authority = CachedLibraryAuthority::Resolved {
                                        reported: pending.library.clone(),
                                        matches_open: matches,
                                    };
                                    matches
                                }
                                None => {
                                    // Keep authority unresolved on transient I/O errors so a later
                                    // State event retries canonicalization rather than caching a
                                    // permanent mismatch.
                                    feed.authority = CachedLibraryAuthority::Unresolved;
                                    false
                                }
                            };
                            feed.apply_authorized_daemon_state(
                                pending,
                                matches_open,
                                &lib_clone,
                                cx,
                            );
                        }
                    });
                }));
            }
        }
    }

    /// Applies an authority-checked daemon snapshot. Runs ONLY from the daemon
    /// subscription or off-UI authority completion — never inside
    /// `AppState::update`, `set_recording_sessions`, or `publish`.
    fn apply_authorized_daemon_state(
        &mut self,
        pending: PendingDaemonState,
        matches_open: bool,
        library: &Library,
        cx: &mut Context<Self>,
    ) {
        if !matches_open {
            let had_daemon = self.daemon_activity.take().is_some();
            if self.recording_sessions.is_some() {
                self.set_recording_sessions(None, library, cx);
            } else if had_daemon {
                self.publish(cx);
            }
            return;
        }
        for (id, receipt) in &pending.discard_receipts {
            if let Some(items) = pending.discard_left_in_place.get(id) {
                self.show_discard(id, receipt, items, cx);
            }
        }
        let next_daemon = pending.daemon_snapshot;
        let accepted_retry_jobs = self
            .daemon_activity
            .as_ref()
            .map(|prev| accepted_retry_transitions(prev, &next_daemon))
            .unwrap_or_default();
        let new_saved =
            self.daemon_activity
                .as_ref()
                .map_or(!next_daemon.saved_sessions.is_empty(), |prev| {
                    next_daemon
                        .saved_sessions
                        .iter()
                        .any(|(k, v)| prev.saved_sessions.get(k) != Some(v))
                });
        let daemon_changed = self.daemon_activity.as_ref() != Some(&next_daemon);
        self.daemon_activity = Some(next_daemon);
        let sessions_changed = pending.recording_sessions != self.recording_sessions;
        if sessions_changed {
            self.recording_sessions = pending.recording_sessions;
        }
        if daemon_changed || sessions_changed {
            self.publish(cx);
        }
        if !accepted_retry_jobs.is_empty() {
            // Case (a): StoppedRecordingState::Failed carries no attempt token on
            // the wire, so never retire durable tokens here. Always discard any
            // stale in-flight read and refresh against disk truth (Case (b)).
            // Only when zero durable tokens exist across all 4 live stores,
            // retire untokened failures for this job.
            self.invalidate_and_refresh(library, cx);
            if let Some(weak_state) = self.state.clone()
                && let Some(state) = weak_state.upgrade()
            {
                let mut untokened_candidates = Vec::new();
                for job_id in accepted_retry_jobs {
                    let has_queue_token = self.queue.iter().any(|item| {
                        item.id == job_id
                            && item.state == ActivityState::Failed
                            && item.failure_attempt.is_some()
                    });
                    let has_pending_dismiss = self.pending_dismiss_attempt(&job_id).is_some();
                    let has_suppressed = self.suppressed_failures.contains_key(&job_id);
                    if !has_queue_token && !has_pending_dismiss && !has_suppressed {
                        untokened_candidates.push(job_id);
                    }
                }
                if !untokened_candidates.is_empty() {
                    let changed = state.update(cx, |state, _| {
                        let mut changed = false;
                        for job_id in &untokened_candidates {
                            changed |= state.apply_case_a_untokened_retry(job_id);
                        }
                        changed
                    });
                    if changed {
                        cx.defer(move |cx| {
                            let _ = weak_state.update(cx, |_, cx| cx.notify());
                        });
                    }
                }
            }
        } else if sessions_changed || new_saved {
            self.refresh(library, cx);
        }
    }

    fn set_recording_sessions(
        &mut self,
        sessions: Option<DaemonRecordingSessions>,
        library: &Library,
        cx: &mut Context<Self>,
    ) {
        if sessions != self.recording_sessions {
            self.recording_sessions = sessions;
            self.publish(cx);
            self.refresh(library, cx);
        }
    }

    pub(crate) fn register_download_actions(
        &mut self,
        id: String,
        cancel: DownloadAction,
        retry: Option<DownloadAction>,
    ) {
        self.download_actions.insert(id, (cancel, retry));
    }

    pub(crate) fn download_action(&self, id: &str, verb: ActivityVerb) -> Option<DownloadAction> {
        let (cancel, retry) = self.download_actions.get(id)?;
        match verb {
            ActivityVerb::Cancel => Some(cancel.clone()),
            ActivityVerb::Retry => retry.clone(),
            ActivityVerb::Open | ActivityVerb::Discard | ActivityVerb::Dismiss => None,
        }
    }

    pub(crate) fn set_local_items(
        &mut self,
        key: &'static str,
        items: Vec<ActivityItem>,
        cx: &mut Context<Self>,
    ) {
        self.local.insert(
            key,
            LocalActivity {
                items,
                details: None,
                text: None,
            },
        );
        self.publish(cx);
    }

    pub(crate) fn set_maintenance_item(
        &mut self,
        key: &'static str,
        mut item: ActivityItem,
        details: Option<String>,
        text: impl Fn(Locale) -> (ActivityState, String, String) + 'static,
        cx: &mut Context<Self>,
    ) {
        (item.state, item.label, item.progress.words) = text(i18n::locale(cx));
        self.local.insert(
            key,
            LocalActivity {
                items: vec![item],
                details,
                // A language change only updates the wording of this run.
                text: Some(Box::new(move |locale| {
                    let (_, label, words) = text(locale);
                    (label, words)
                })),
            },
        );
        self.publish(cx);
    }

    pub(crate) fn refresh(&mut self, lib: &Library, cx: &mut Context<Self>) {
        if self.loading {
            self.refresh_again = true;
            return;
        }
        self.loading = true;
        let refresh_gen = self.refresh_generation;
        // Lock-free capture: NEVER read AppState inside refresh().
        let read_start_seq = self.failure_seq.load(Ordering::Acquire);
        let library = lib.clone();
        // `self.recording_sessions` is populated ONLY when `CachedLibraryAuthority`
        // confirmed the daemon runs on the open library.
        let sessions = self.recording_sessions.clone();
        let read = cx.background_executor().spawn(async move {
            let snapshot = activity::snapshot_with_recording_sessions(
                &library,
                &*NativePlatform::process_probe(),
                now(),
                |session| {
                    let Some(daemon) = sessions.as_ref() else {
                        return RecordingSessionLookup::Unavailable;
                    };
                    daemon
                        .sessions
                        .get(session)
                        .cloned()
                        .unwrap_or(RecordingSessionLookup::Gone)
                },
            )
            .map(|mut snapshot| {
                apply_generation_failures(&mut snapshot);
                snapshot
            });
            (snapshot, sessions)
        });
        let lib = lib.clone();
        cx.spawn(async move |this, cx| {
            let (result, sessions) = read.await;
            // Steps 1–4 execute synchronously with ZERO `.await` between them
            // and zero nested `state.update` <-> `feed.update`.
            let step1 = this
                .read_with(cx, |feed, _| {
                    if refresh_gen != feed.refresh_generation {
                        return None;
                    }
                    let Ok(snapshot) = result.as_ref() else {
                        return None;
                    };
                    if snapshot.queue_unreadable {
                        return None;
                    }
                    let state = feed.state.as_ref().and_then(WeakEntity::upgrade)?;
                    let prior_queue_failed: HashMap<String, Option<String>> = feed
                        .queue
                        .iter()
                        .filter(|item| item.state == ActivityState::Failed)
                        .map(|item| (item.id.clone(), item.failure_attempt.clone()))
                        .collect();
                    let pending_dismiss_attempts: HashMap<String, String> = feed
                        .commands
                        .iter()
                        .filter_map(|(id, receipt)| {
                            (receipt.action.verb == ActivityVerb::Dismiss)
                                .then_some(receipt.dismiss_attempt.as_ref())
                                .flatten()
                                .map(|attempt| (id.clone(), attempt.clone()))
                        })
                        .collect();
                    let prior_suppressed = feed.suppressed_failures.clone();
                    Some((
                        state,
                        prior_queue_failed,
                        pending_dismiss_attempts,
                        prior_suppressed,
                    ))
                })
                .ok()
                .flatten();

            let state_notify = if let Some((
                state,
                prior_queue_failed,
                pending_dismiss_attempts,
                prior_suppressed,
            )) = step1
            {
                let Ok(snapshot) = result.as_ref() else {
                    unreachable!("checked in Step 1");
                };
                let changed = state.update(cx, |state, _| {
                    state.reconcile_queue_snapshot(
                        snapshot,
                        &prior_queue_failed,
                        &pending_dismiss_attempts,
                        &prior_suppressed,
                        read_start_seq,
                    )
                });
                changed.then_some(state)
            } else {
                None
            };

            let _ = this.update(cx, |feed, cx| {
                feed.loading = false;
                if refresh_gen == feed.refresh_generation {
                    match result {
                        Ok(snapshot) => {
                            let queue_unreadable = snapshot.queue_unreadable;
                            let unreadable_job_ids = snapshot.unreadable_job_ids;
                            feed.queue_snapshot_state = QueueSnapshotState::Loaded {
                                queue_unreadable,
                                unreadable_job_ids: unreadable_job_ids.clone(),
                            };
                            let queue_by_id: HashMap<&str, &ActivityItem> = snapshot
                                .items
                                .iter()
                                .map(|item| (item.id.as_str(), item))
                                .collect();
                            if !queue_unreadable {
                                feed.suppressed_failures.retain(|id, _| {
                                    !queue_by_id.contains_key(id.as_str())
                                        || unreadable_job_ids.contains(id)
                                });
                                feed.suppressed_failures
                                    .extend(snapshot.suppressed_failures);
                                if unreadable_job_ids.is_empty() {
                                    feed.session_meetings = snapshot.session_meetings;
                                } else {
                                    feed.session_meetings.extend(snapshot.session_meetings);
                                }
                            }
                            for (path, started_at) in snapshot.suppressed_import_paths {
                                feed.suppressed_import_paths
                                    .entry(path)
                                    .and_modify(|existing| *existing = (*existing).max(started_at))
                                    .or_insert(started_at);
                            }
                            feed.commands.retain(|id, receipt| {
                                receipt.timeout.is_none()
                                    || queue_unreadable
                                    || unreadable_job_ids.contains(id)
                                    || queue_by_id
                                        .get(id.as_str())
                                        .is_some_and(|item| receipt.matches(item))
                            });
                            feed.set_queue(snapshot.items);
                            feed.cleanup_details = snapshot.cleanup_details;
                            feed.job_details = snapshot.job_details;
                            feed.generation_failures = snapshot.generation_failures;
                            feed.queue_recording_sessions = sessions;
                            feed.lease_check = snapshot.next_lease_check.map(|at| {
                                let lib = lib.clone();
                                let delay =
                                    at.signed_duration_since(now()).to_std().unwrap_or_default();
                                cx.spawn(async move |this, cx| {
                                    cx.background_executor().timer(delay).await;
                                    let _ = this.update(cx, |feed, cx| feed.refresh(&lib, cx));
                                })
                            });
                            feed.publish(cx);
                        }
                        Err(e) => {
                            tracing::debug!(code = e.code(), "reading activity");
                            feed.queue_snapshot_state = QueueSnapshotState::Loaded {
                                queue_unreadable: true,
                                unreadable_job_ids: HashSet::new(),
                            };
                            feed.publish(cx);
                        }
                    }
                }
                if std::mem::take(&mut feed.refresh_again) {
                    feed.refresh(&lib, cx);
                }
            });

            if let Some(state) = state_notify {
                state.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    pub(crate) fn set_setup_download(&mut self, row: Option<DownloadRow>, cx: &mut Context<Self>) {
        self.setup_download = row;
        self.publish(cx);
    }

    pub(crate) fn start_download(
        &mut self,
        model: &str,
        name: Option<&str>,
        cx: &mut Context<Self>,
    ) -> String {
        self.next_id += 1;
        let prefix = format!("settings-download:{model}:");
        let id = format!("{prefix}{}", self.next_id);
        self.downloads
            .retain(|id, row| !id.starts_with(&prefix) || row.running());
        self.downloads.insert(
            id.clone(),
            DownloadRow {
                id: id.clone(),
                name: name.map_or(DownloadName::Label(Key::SetupUnnamedModel), |s| {
                    DownloadName::Registry(s.to_owned())
                }),
                started_at: now(),
                expires_at: None,
                status: DownloadActivity::Running(None),
            },
        );
        self.publish(cx);
        id
    }

    pub(crate) fn download(&self, id: &str) -> Option<&DownloadRow> {
        self.downloads
            .get(id)
            .or_else(|| self.setup_download.as_ref().filter(|row| row.id == id))
    }

    pub(crate) fn update_download(
        &mut self,
        id: &str,
        status: DownloadActivity,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.downloads.get_mut(id) {
            // Progress received while a cancel is in flight cannot re-enable it.
            if !matches!(row.status, DownloadActivity::Running(_))
                && matches!(status, DownloadActivity::Running(_))
            {
                return;
            }
            row.expires_at = matches!(status, DownloadActivity::Done | DownloadActivity::Cancelled)
                .then(|| activity::done_today_expiry(now()));
            row.status = status;
            self.publish(cx);
        }
    }

    pub(crate) fn publish(&mut self, cx: &mut Context<Self>) {
        let at = now();
        self.removal_results.retain(|r| visible(&r.item, at));
        self.downloads
            .retain(|_, row| row.expires_at.is_none_or(|end| end > at));
        self.download_actions.retain(|id, _| {
            self.downloads.get(id).is_some_and(|row| {
                row.running() || matches!(row.status, DownloadActivity::Failed(_))
            })
        });
        self.extra_cleanup_details.clear();
        for local in self.local.values() {
            if let Some(details) = local.details.as_deref() {
                for row in &local.items {
                    self.extra_cleanup_details
                        .entry(row.id.clone())
                        .or_insert_with(|| details.to_owned());
                }
            }
        }
        self.extra_cleanup_folders.clear();
        for RemovalResult {
            item,
            details,
            folder,
            ..
        } in &self.removal_results
        {
            self.extra_cleanup_details
                .entry(item.id.clone())
                .or_insert_with(|| details.clone());
            if let Some(folder) = folder {
                self.extra_cleanup_folders
                    .entry(item.id.clone())
                    .or_insert_with(|| folder.clone());
            }
        }
        self.queue_ids = self.queue.iter().map(|item| item.id.clone()).collect();
        let mut rows: Vec<_> = self
            .queue
            .iter()
            .filter(|item| visible(item, at))
            .cloned()
            .collect();
        let mut by_path: HashMap<PathBuf, PathRowIndex> = HashMap::new();
        for (idx, row) in rows.iter().enumerate() {
            if let Some(path) = &row.import_path {
                by_path
                    .entry(path.clone())
                    .or_insert_with(PathRowIndex::new)
                    .push(idx, row.started_at);
            }
        }
        for item in self
            .local
            .values()
            .flat_map(|local| &local.items)
            .filter(|item| visible(item, at))
        {
            // The import sheet can finish before a queue refresh lands.
            // While a matching job is pending, its progress is authoritative.
            // When both are terminal failures, keep the durable queue row's ID,
            // attempt, dismissal eligibility and details while merging the
            // sheet's retry button and failure text (unless the queue holds the
            // only copy).
            if item.state != ActivityState::Queued
                && let Some(path) = &item.import_path
            {
                if item.state == ActivityState::Failed
                    && self
                        .suppressed_import_paths
                        .get(path)
                        .is_some_and(|started_at| *started_at >= item.started_at)
                {
                    continue;
                }
                if let Some(index) = by_path.get_mut(path)
                    && let Some((leaf, row_idx)) = index.first_at_least(item.started_at)
                {
                    let row = &mut rows[row_idx];
                    if item.state != ActivityState::Running
                        && !matches!(row.state, ActivityState::Running | ActivityState::Queued)
                    {
                        if row.state == ActivityState::Failed && item.state == ActivityState::Failed
                        {
                            if !row.holds_only_copy && !item.progress.words.is_empty() {
                                row.progress.words = item.progress.words.clone();
                                row.copy_meta.get_or_insert_default().import_failure_run =
                                    item.copy_meta.as_ref().and_then(|m| m.import_failure_run);
                            }
                            if !row.actions.iter().any(|a| a.verb == ActivityVerb::Retry)
                                && let Some(retry) =
                                    item.actions.iter().find(|a| a.verb == ActivityVerb::Retry)
                            {
                                row.actions.insert(0, retry.clone());
                            }
                        } else {
                            *row = item.clone();
                            index.update(leaf, row.started_at);
                        }
                    }
                    continue;
                }
            }
            let new_idx = rows.len();
            if let Some(path) = &item.import_path {
                by_path
                    .entry(path.clone())
                    .or_insert_with(PathRowIndex::new)
                    .push(new_idx, item.started_at);
            }
            rows.push(item.clone());
        }
        let locale = i18n::locale(cx);
        if let Some(row) = &self.setup_download
            && row.expires_at.is_none_or(|end| end > at)
        {
            rows.push(row.item(locale));
        }
        rows.extend(self.downloads.values().map(|row| row.item(locale)));
        rows.extend(self.removal_results.iter().map(|r| r.item.clone()));
        // An in-flight queue read cannot restore Retry or Discard after
        // disconnect or a newer agent state. Only publish grants proved for
        // the current state.
        if self.recording_sessions.is_none()
            || self.recording_sessions != self.queue_recording_sessions
        {
            for item in &mut rows {
                item.actions.retain(|action| {
                    action.verb != ActivityVerb::Discard
                        && !matches!(action.command.as_deref(),
                            Some([record, retry, flag, _])
                                if record == "record" && retry == "retry" && flag == "--session")
                });
            }
        }
        activity::sort(&mut rows);
        let expiry = rows.iter().filter_map(|item| item.expires_at).min();
        if expiry != self.expiry.as_ref().map(|(time, _)| *time) {
            self.expiry = expiry.map(|time| {
                let delay = time.signed_duration_since(at).to_std().unwrap_or_default();
                let task = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |feed, cx| {
                        feed.expiry = None;
                        feed.publish(cx);
                    });
                });
                (time, task)
            });
        }
        self.pending_removal_ids = rows
            .iter()
            .filter(|row| self.cleanup_target(&row.id).is_some())
            .map(|row| row.id.clone())
            .collect();
        let next_readiness = PublishedReadiness {
            queue_snapshot_state: self.queue_snapshot_state.clone(),
            daemon_activity: self.daemon_activity.clone(),
            suppressed_failures: self.suppressed_failures.clone(),
            session_meetings: self.session_meetings.clone(),
        };
        let rows_changed = rows != self.shown;
        let readiness_changed = next_readiness != self.published_readiness;
        if rows_changed || readiness_changed {
            self.shown = rows;
            self.published_readiness = next_readiness;
            cx.notify();
        }
    }
}

/// Returns the `RECORD_FINAL_KIND` job IDs whose daemon state transitioned out
/// of an un-overlaid `Failed` into an accepted retry (`Queued`, `Running`, or
/// `Retrying { attempts: 1.., .. }`), excluding `Discarding`, `attempts == 0`
/// placeholders, and any session with a `journal_issues` entry before or after.
fn accepted_retry_transitions(
    prev: &DaemonActivitySnapshot,
    next: &DaemonActivitySnapshot,
) -> Vec<String> {
    let prev_issues: HashSet<&str> = prev
        .journal_issues
        .iter()
        .map(|i| i.session_id.as_str())
        .collect();
    let next_issues: HashSet<&str> = next
        .journal_issues
        .iter()
        .map(|i| i.session_id.as_str())
        .collect();
    let prev_failed: HashSet<&str> = prev
        .stopped
        .iter()
        .filter(|s| {
            matches!(s.phase, StoppedSessionPhase::Failed { .. })
                && !prev_issues.contains(s.session_id.as_str())
        })
        .map(|s| s.session_id.as_str())
        .collect();
    if prev_failed.is_empty() {
        return Vec::new();
    }
    next.stopped
        .iter()
        .filter(|s| {
            prev_failed.contains(s.session_id.as_str())
                && !next_issues.contains(s.session_id.as_str())
                && matches!(
                    s.phase,
                    StoppedSessionPhase::Queued { .. }
                        | StoppedSessionPhase::Running
                        | StoppedSessionPhase::Retrying { attempts: 1.., .. }
                )
        })
        .map(|s| JobId::for_key(RECORD_FINAL_KIND, &s.session_id).to_string())
        .collect()
}

fn visible(item: &ActivityItem, at: DateTime<FixedOffset>) -> bool {
    item.expires_at.is_none_or(|expires| expires > at)
}

pub(crate) enum DownloadActivity {
    Running(Option<u8>),
    /// Download finished and completion is being confirmed/saved (not cancellable).
    Finalizing,
    Cancelling,
    Done,
    Cancelled,
    Failed(crate::model_catalog::DownloadFailure),
}

impl DownloadRow {
    fn running(&self) -> bool {
        matches!(
            self.status,
            DownloadActivity::Running(_)
                | DownloadActivity::Finalizing
                | DownloadActivity::Cancelling
        )
    }

    pub(crate) fn item(&self, locale: Locale) -> ActivityItem {
        let text = |key| i18n::t_in(locale, key);
        let (state, fraction, words, action) = match &self.status {
            DownloadActivity::Running(pct) => (
                ActivityState::Running,
                pct.map(|p| f64::from(p) / 100.0),
                pct.map_or_else(
                    || text(Key::ActivityDownloadStarting).into(),
                    |p| {
                        i18n::fmt_in(
                            locale,
                            Key::ActivityDownloadProgress,
                            &[("percent", &crate::ui::format::percent_in(locale, p))],
                        )
                    },
                ),
                Some(ActivityVerb::Cancel),
            ),
            DownloadActivity::Finalizing => (
                ActivityState::Running,
                Some(1.0),
                text(Key::ActivityDownloadFinalizing).into(),
                None,
            ),
            DownloadActivity::Cancelling => (
                ActivityState::Running,
                None,
                text(Key::ActivityDownloadStopping).into(),
                None,
            ),
            DownloadActivity::Done => (
                ActivityState::DoneRecently,
                Some(1.0),
                text(Key::ActivityDownloadDone).into(),
                None,
            ),
            DownloadActivity::Cancelled => (
                ActivityState::Stopped,
                None,
                text(Key::ActivityDownloadStopped).into(),
                None,
            ),
            DownloadActivity::Failed(failure) => (
                ActivityState::Failed,
                None,
                failure.words_in(locale),
                Some(ActivityVerb::Retry),
            ),
        };
        let name = self.name.text_in(locale);
        let label = match state {
            ActivityState::DoneRecently | ActivityState::Stopped => format!("{words} · {name}"),
            ActivityState::Failed => format!("{} · {name}", text(Key::FeedbackModelDownloadFailed)),
            _ => self.name.running_in(locale),
        };
        ActivityItem {
            id: self.id.clone(),
            kind: ActivityKind::ModelDownload,
            label,
            meeting: None,
            target: None,
            state,
            confirmation: None,
            progress: ActivityProgress { fraction, words },
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            started_at: self.started_at,
            actions: action.map(ActivityAction::app).into_iter().collect(),
            expires_at: self.expires_at,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        }
    }
}

fn apply_generation_failures(snapshot: &mut ActivitySnapshot) {
    for item in &mut snapshot.items {
        if let Some(error) = snapshot.generation_failures.get(&item.id) {
            let cause = crate::generation::generation_cause(error);
            let cause = crate::generation::generation_recovery(&cause, item.kind);
            if !cause.is_empty() {
                set_failure_words(item, format!("{}. {cause}", item.label));
            }
        }
    }
}

pub(crate) fn set_failure_words(item: &mut ActivityItem, mut words: String) {
    if let Some(explanation) = item
        .copy_meta
        .as_ref()
        .and_then(|meta| meta.profile_explanation)
    {
        if !words.ends_with(['.', '!', '?']) {
            words.push('.');
        }
        words.push(' ');
        words.push_str(explanation);
    }
    item.progress.words = words;
}

#[cfg(test)]
mod tests {
    use gpui::AppContext as _;

    use super::*;

    #[gpui::test]
    fn af_library_discard_receipts_keep_identity_and_expiry_through_an_alias(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::daemon::SocketTransport;

        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path().join("library")).unwrap();
        let alias = temp.path().join("other");
        std::fs::create_dir(&alias).unwrap();
        let alternate_spelling = alias.join("..").join("library");
        assert_eq!(
            alternate_spelling.canonicalize().unwrap(),
            library.root().canonicalize().unwrap()
        );
        let transport = SocketTransport::new(temp.path().join("data"));
        let daemon = cx.update(|cx| DaemonClient::detached(std::sync::Arc::new(transport), cx));
        let items =
            serde_json::json!([{"path": "/synthetic/.queue/j-synthetic", "reason": "changed"}]);
        let completed = now() - activity::RECENT_FOR / 2;
        let old_completed = completed - chrono::Duration::days(1);
        let state: broscribe_ipc::DaemonState = serde_json::from_value(serde_json::json!({
            "pid": 123, "version": "synthetic", "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": alternate_spelling, "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" },
            "discard_left_in_place": {"s-recent": items, "s-old": items},
            "discard_receipts": {
                "s-recent": {"title": "Lunar planning", "completed_at": completed},
                "s-old": {"started_at": old_completed, "completed_at": old_completed},
            },
        }))
        .unwrap();
        // A fresh Activity feed receives the same daemon snapshot on relaunch.
        for _ in 0..2 {
            let feed = cx.new(|_| ActivityFeed::default());
            feed.update(cx, |feed, cx| {
                feed.observe_daemon(&daemon, library.clone(), cx)
            });
            for _ in 0..2 {
                daemon.update(cx, |daemon, cx| {
                    daemon.received(Event::State(Box::new(state.clone())), cx)
                });
                cx.run_until_parked();
                feed.read_with(cx, |feed, _| {
                    let [row] = feed.items() else {
                        panic!("expected only the recent receipt")
                    };
                    assert_eq!(row.label, "Discarded · Lunar planning");
                    assert_eq!(row.started_at, completed);
                    assert_eq!(row.expires_at, Some(activity::done_today_expiry(completed)));
                    assert!(!row.progress.words.contains("j-synthetic"));
                    assert!(
                        feed.cleanup_details(&row.id)
                            .unwrap()
                            .contains("/synthetic/.queue/j-synthetic")
                    );
                });
            }
        }
    }

    #[gpui::test]
    fn discard_result_relabels_while_keeping_details_and_expiry(cx: &mut gpui::TestAppContext) {
        let feed = cx.new(|_| ActivityFeed::default());
        let at = now();
        let receipt = serde_json::from_value(serde_json::json!({
            "started_at": at, "completed_at": at, "recording_remains": true
        }))
        .unwrap();
        let items: Vec<LeftItem> = serde_json::from_value(serde_json::json!([
            {"path": "/synthetic/journal", "reason": "changed"}
        ]))
        .unwrap();
        feed.update(cx, |feed, cx| {
            feed.show_discard("s-synthetic", &receipt, &items, cx);
            let id = "discard-result:s-synthetic";
            let details = feed.cleanup_details(id).unwrap().to_owned();
            for (locale, outcome, left) in [
                (
                    Locale::EnUs,
                    "Recording left in place",
                    "One file or folder was left in place.",
                ),
                (
                    Locale::PtBr,
                    "Gravação mantida",
                    "Um arquivo ou uma pasta ficou no local.",
                ),
                (
                    Locale::FrFr,
                    "Enregistrement conservé",
                    "1 fichier ou dossier a été laissé en place.",
                ),
            ] {
                i18n::apply_locale(locale, cx);
                feed.relabel_receipts(cx);
                let [row] = feed.items() else {
                    panic!("expected one receipt")
                };
                let stamp = crate::ui::format::recording_from_in(locale, &at);
                assert_eq!(row.label, format!("{outcome} · {stamp}"));
                assert_eq!(row.progress.words, left);
                assert_eq!(row.expires_at, Some(activity::done_today_expiry(at)));
                assert_eq!(feed.cleanup_details(id), Some(details.as_str()));
            }
        });
    }

    #[test]
    fn download_activity_titles_follow_running_done_and_failed() {
        for (status, state, title) in [
            (
                DownloadActivity::Running(Some(30)),
                ActivityState::Running,
                "Downloading Synthetic model",
            ),
            (
                DownloadActivity::Done,
                ActivityState::DoneRecently,
                "Downloaded · Synthetic model",
            ),
            (
                DownloadActivity::Failed(crate::model_catalog::DownloadFailure::new(
                    "Synthetic model",
                    crate::jobs::CliError::new("io", "Synthetic failure"),
                )),
                ActivityState::Failed,
                "Download failed · Synthetic model",
            ),
        ] {
            let item = DownloadRow {
                id: "synthetic".into(),
                name: DownloadName::Registry("Synthetic model".into()),
                started_at: now(),
                expires_at: None,
                status,
            }
            .item(Locale::EnUs);
            assert_eq!((item.state, item.label.as_str()), (state, title));
        }
    }

    #[gpui::test]
    fn downloads_keep_their_id_and_fence_late_progress_during_cancel(
        cx: &mut gpui::TestAppContext,
    ) {
        let feed = cx.new(|_| ActivityFeed::default());
        feed.update(cx, |feed, cx| {
            let done = feed.start_download("synthetic-done", Some("Second model"), cx);
            feed.update_download(&done, DownloadActivity::Done, cx);
            assert_eq!(feed.items()[0].label, "Downloaded · Second model");
            assert!(feed.items()[0].expires_at.is_some());

            let id = feed.start_download("synthetic-model", Some("Synthetic model"), cx);
            assert_eq!(feed.items()[0].kind, ActivityKind::ModelDownload);
            assert_eq!(feed.items()[0].progress.fraction, None);
            assert_eq!(feed.items()[0].actions[0].verb, ActivityVerb::Cancel);
            feed.update_download(&id, DownloadActivity::Running(Some(45)), cx);
            assert_eq!(feed.items()[0].progress.fraction, Some(0.45));
            feed.update_download(&id, DownloadActivity::Cancelling, cx);
            feed.update_download(&id, DownloadActivity::Running(Some(55)), cx);
            assert_eq!(feed.items()[0].progress.words, "Stopping");
            assert!(feed.items()[0].actions.is_empty());
            feed.update_download(&id, DownloadActivity::Cancelled, cx);
            let stopped = feed.items().iter().find(|item| item.id == id).unwrap();
            assert_eq!(stopped.state, ActivityState::Stopped);
            assert_eq!(stopped.label, "Download stopped · Synthetic model");
            assert!(stopped.expires_at.is_some());
        });
    }

    #[gpui::test]
    fn recording_retry_requires_the_matching_agents_failed_session(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;

        use broscribe_core::queue::{Queue, RECORD_FINAL_KIND};
        use broscribe_ipc::{
            Call, DaemonState, IpcError, JournalIssue, StoppedRecording, StoppedRecordingState,
        };
        use serde_json::{Value, json};

        use crate::daemon::{EventStream, Transport};

        struct Detached;
        impl Transport for Detached {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("the detached client does not subscribe")
            }

            fn call(&self, _: Call) -> Result<Value, IpcError> {
                Err(IpcError::new("offline", "Synthetic agent is offline"))
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let queue = Queue::open(library.root()).unwrap();
        let session = "synthetic-session";
        let id = library
            .write(|tx| {
                let id = queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    json!({"session_id": session}),
                )?;
                assert!(queue.keep_file(
                    tx,
                    &id,
                    queue.job_dir(&id).join("synthetic"),
                    "failed".into(),
                    &*NativePlatform::process_probe(),
                )?);
                Ok(id)
            })
            .unwrap();

        let daemon = cx.update(|cx| DaemonClient::detached(Arc::new(Detached), cx));
        let feed = cx.new(|_| ActivityFeed::default());
        feed.update(cx, |feed, cx| {
            feed.observe_daemon(&daemon, library.clone(), cx);
            feed.refresh(&library, cx);
        });
        let state: DaemonState = serde_json::from_value(json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            // Report the canonical spelling, which can differ from temp.path().
            "library": library.root().canonicalize().unwrap(),
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        let failed = StoppedRecording {
            session_id: session.into(),
            title: None,
            tags: Vec::new(),
            stopped_at: chrono::Utc::now(),
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Failed { error: None },
        };
        let attempt = queue.get(&id).unwrap().failure_attempt().unwrap();
        let dismiss = ActivityAction::cli(
            ActivityVerb::Dismiss,
            ["queue", "dismiss", id.as_str(), "--attempt", &attempt],
        );
        let retry = ActivityAction::cli(
            ActivityVerb::Retry,
            ["record", "retry", "--session", session],
        );
        let discard = ActivityAction::cli(
            ActivityVerb::Discard,
            ["record", "discard", "--session", session],
        );
        let dismiss_only = [dismiss.clone()];
        let full_actions = [retry, discard, dismiss];
        let assert_rows = |cx: &mut gpui::TestAppContext, actions: &[ActivityAction]| {
            cx.run_until_parked();
            feed.read_with(cx, |feed, _| {
                assert_eq!(feed.items().len(), 1);
                assert_eq!(feed.items()[0].id, id.as_str());
                assert_eq!(feed.items()[0].state, ActivityState::Failed);
                assert_eq!(feed.items()[0].actions, actions);
            });
        };
        let send = |cx: &mut gpui::TestAppContext, state| {
            daemon.update(cx, |daemon, cx| {
                daemon.received(Event::State(Box::new(state)), cx)
            });
        };

        assert_rows(cx, &dismiss_only);
        // While startup recovery is pending, absent stopped sessions must stay
        // Unavailable rather than claiming the capture is gone.
        let mut starting = state.clone();
        starting.startup_pending = true;
        send(cx, starting);
        assert_rows(cx, &dismiss_only);
        feed.read_with(cx, |feed, _| {
            assert!(
                !feed.items()[0]
                    .progress
                    .words
                    .contains("no longer available"),
                "{:?}",
                feed.items()[0].progress.words
            );
        });
        let mut reported = state.clone();
        reported.stopped = vec![StoppedRecording {
            session_id: "synthetic-other".into(),
            ..failed.clone()
        }];
        send(cx, reported.clone());
        assert_rows(cx, &dismiss_only);
        reported.stopped = vec![failed.clone()];
        let other = tempfile::tempdir().unwrap();
        reported.library = other.path().to_string_lossy().into_owned();
        send(cx, reported);
        assert_rows(cx, &dismiss_only);

        let mut reported = state;
        reported.stopped.push(failed);
        reported.journal_issues.push(JournalIssue {
            session_id: session.into(),
            code: "synthetic-corrupt".into(),
            corrupt: true,
        });
        send(cx, reported.clone());
        assert_rows(cx, &dismiss_only);
        reported.journal_issues.clear();
        send(cx, reported.clone());
        assert_rows(cx, &full_actions);
        reported.stopped[0].state = StoppedRecordingState::Discarding {
            inspection_error: None,
        };
        send(cx, reported.clone());
        assert_rows(cx, &dismiss_only);
        reported.stopped[0].state = StoppedRecordingState::Failed { error: None };
        send(cx, reported.clone());
        assert_rows(cx, &full_actions);
        daemon.update(cx, |daemon, cx| {
            daemon.received(Event::Lagged { dropped: 1 }, cx)
        });
        assert_rows(cx, &dismiss_only);
        send(cx, reported);
        assert_rows(cx, &full_actions);
        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        // The previous queue projection is still cached at disconnect, but
        // daemon-backed Retry and Discard are revoked immediately.
        feed.read_with(cx, |feed, _| {
            assert_eq!(feed.items()[0].actions, dismiss_only);
        });
        assert_rows(cx, &dismiss_only);
    }

    #[gpui::test]
    fn the_app_merges_local_providers_with_the_queue_without_duplicating_running_imports(
        cx: &mut gpui::TestAppContext,
    ) {
        let feed = cx.new(|_| ActivityFeed::default());
        feed.update(cx, |feed, cx| {
            let at = now();
            let mut local = ActivityItem {
                id: "import-sheet:1".into(),
                kind: ActivityKind::Import,
                label: "Importing synthetic.wav".into(),
                meeting: None,
                target: None,
                state: ActivityState::Running,
                confirmation: None,
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                started_at: at,
                progress: ActivityProgress {
                    fraction: None,
                    words: "Importing".into(),
                },
                actions: Vec::new(),
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: Some("synthetic.wav".into()),
                session_id: None,
                missing_model_id: None,
                copy_meta: None,
            };
            feed.set_local_items("imports", vec![local.clone()], cx);
            assert_eq!(feed.items()[0].id, "import-sheet:1");
            let queue = ActivityItem {
                id: "queue-import".into(),
                progress: ActivityProgress {
                    fraction: Some(0.4),
                    words: "40% complete".into(),
                },
                ..local.clone()
            };
            feed.set_queue(vec![queue]);
            let _ = feed.start_download("synthetic", Some("Synthetic model"), cx);
            assert_eq!(feed.items().len(), 2);
            assert!(feed.items().iter().any(|row| row.id == "queue-import"));
            local.state = ActivityState::DoneRecently;
            local.expires_at = Some(at);
            feed.set_queue(Vec::new());
            feed.set_local_items("imports", vec![local], cx);
            assert_eq!(feed.items().len(), 1, "only the model download remains");
        });
    }

    #[gpui::test]
    fn failed_import_sheet_row_preserves_durable_queue_identity_and_only_copy_guard(
        cx: &mut gpui::TestAppContext,
    ) {
        let feed = cx.new(|_| ActivityFeed::default());
        feed.update(cx, |feed, cx| {
            let at = now();
            let path = PathBuf::from("synthetic-failed.wav");
            let sheet_failed = ActivityItem {
                id: "import-sheet:7".into(),
                kind: ActivityKind::Import,
                label: "Import failed".into(),
                meeting: None,
                target: None,
                state: ActivityState::Failed,
                confirmation: None,
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                started_at: at,
                progress: ActivityProgress {
                    fraction: None,
                    words: "Couldn't import the recording.".into(),
                },
                actions: vec![ActivityAction::app(ActivityVerb::Retry)],
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: Some(path.clone()),
                session_id: None,
                missing_model_id: None,
                copy_meta: None,
            };
            let queue_failed = ActivityItem {
                id: "j-0123456789abcdef".into(),
                failure_attempt: Some("queue:3:2026-01-01T00:00:00+00:00".into()),
                holds_only_copy: true,
                progress: ActivityProgress {
                    fraction: None,
                    words: "BroScribe kept the moved file in the queue folder so nothing was lost. Move it out of the queue folder to clear this item.".into(),
                },
                actions: Vec::new(),
                ..sheet_failed.clone()
            };
            let mut sheet_failed = sheet_failed;
            sheet_failed.copy_meta = Some(broscribe_core::activity::ActivityCopyMeta {
                import_failure_run: Some(7),
                ..Default::default()
            });
            feed.set_queue(vec![queue_failed.clone()]);
            feed.set_local_items("imports", vec![sheet_failed.clone()], cx);
            assert_eq!(feed.items().len(), 1);
            let merged = &feed.items()[0];
            assert_eq!(merged.id, "j-0123456789abcdef");
            assert!(merged.holds_only_copy);
            assert!(merged.progress.words.contains("kept the moved file"));
            assert!(merged.actions.iter().any(|a| a.verb == ActivityVerb::Retry));
            assert!(!merged.actions.iter().any(|a| a.verb == ActivityVerb::Dismiss));
            assert!(merged.copy_meta.as_ref().and_then(|m| m.import_failure_run).is_none());

            feed.set_queue(vec![ActivityItem { holds_only_copy: false, ..queue_failed }]);
            feed.publish(cx);
            let merged = &feed.items()[0];
            assert_eq!(merged.id, "j-0123456789abcdef");
            assert_eq!(merged.progress.words, sheet_failed.progress.words);
            assert_eq!(merged.copy_meta.as_ref().unwrap().import_failure_run, Some(7));

            // Once the queue job is durably dismissed and suppressed, the
            // matching import-sheet failure stays hidden too.
            feed.set_queue(Vec::new());
            feed.suppressed_import_paths.insert(path, at);
            feed.publish(cx);
            assert!(feed.items().is_empty());
        });
    }

    #[test]
    fn p3a_path_row_index_three_ordering_and_update_cases() {
        let base = DateTime::parse_from_rfc3339("2026-11-10T10:00:00+00:00").unwrap();
        let t = |secs: i64| base + chrono::Duration::seconds(secs);

        // (a1) queue rows at t=10, t=20; query t=5 finds first (idx 0, t=10).
        let mut idx = PathRowIndex::new();
        idx.push(0, t(10));
        idx.push(1, t(20));
        assert_eq!(idx.first_at_least(t(5)), Some((0, 0)));

        // (a2) query t=8 also finds idx 0 (t=10); after replacing idx 0 with t=5,
        // query t=8 skips idx 0 and finds idx 1 (t=20).
        assert_eq!(idx.first_at_least(t(8)), Some((0, 0)));
        idx.update(0, t(5));
        assert_eq!(idx.first_at_least(t(8)), Some((1, 1)));
        assert_eq!(idx.first_at_least(t(25)), None);

        // (b) two local rows t=5, t=8 pushed after initial entries.
        let mut local = PathRowIndex::new();
        local.push(10, t(5));
        local.push(11, t(8));
        assert_eq!(local.first_at_least(t(5)), Some((0, 10)));
        assert_eq!(local.first_at_least(t(6)), Some((1, 11)));
        assert_eq!(local.first_at_least(t(9)), None);
    }

    #[gpui::test]
    fn p3a_suppression_case_a_case_b_and_queue_first_reverse_ordering_20c(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::jobs::{ApplyOutcome, FailedJob, JobSource, ProgressEvent, ProgressEventKind};
        use crate::state::{AppState, AppStateInit};
        use broscribe_core::config::Config;
        use broscribe_core::maintenance::ModeLease;
        use broscribe_core::queue::{MAX_ATTEMPTS, Queue, RECORD_FINAL_KIND};
        use broscribe_platform::ResolvedPaths;
        use broscribe_platform::fakes::FakeProcessProbe;

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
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
            lib.clone(),
            PathBuf::from("/bin/true"),
            Arc::new(ModeLease::acquire(&data_dir, ModeLease::DEFAULT_WAIT).unwrap()),
        )
        .unwrap();
        let state = cx.new(|cx| AppState::new(init, cx));
        let feed = state.read_with(cx, |s, _| s.activity().clone());

        // Enqueue a RECORD_FINAL_KIND job and fail it to attempt 4 on disk, then dismiss it.
        let queue = Queue::open(lib.root()).unwrap();
        let session = "s-20c";
        let job_id = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({ "session_id": session }),
                )
            })
            .unwrap();
        let probe = FakeProcessProbe::new(1);
        for _ in 0..MAX_ATTEMPTS {
            let lease = queue.claim(&lib, &job_id, &probe).unwrap().unwrap();
            lease.fail(&lib, "synthetic failure").unwrap();
            lease.release(&lib).unwrap();
        }
        let attempt_4 = queue.get(&job_id).unwrap().failure_attempt().unwrap();
        lib.write(|tx| queue.dismiss_failed(tx, &job_id, Some(&attempt_4), &probe))
            .unwrap();

        // Queue-first read sees attempt 4 durably dismissed (`suppressed_failures`).
        feed.update(cx, |feed, cx| feed.refresh(&lib, cx));
        cx.run_until_parked();
        feed.read_with(cx, |feed, _| {
            assert!(feed.is_suppressed_failure(job_id.as_str(), Some(&attempt_4)));
            assert!(feed.can_project_daemon_failure(job_id.as_str()));
        });

        // Regression 20c: delayed daemon Failed(3) -> delayed daemon Queued arrives
        // AFTER queue already saw attempt 4 dismissed. Case (a) must NOT retire
        // attempt 4 or clear suppression!
        let daemon = cx.update(|cx| {
            DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(dir.path().join("data"))),
                cx,
            )
        });
        feed.update(cx, |feed, cx| {
            feed.observe_daemon(&daemon, lib.clone(), cx);
        });
        cx.run_until_parked();

        let make_state = |phase: StoppedRecordingState| {
            let mut st: broscribe_ipc::DaemonState = serde_json::from_value(serde_json::json!({
                "pid": 1,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": lib.root(),
                "recording": null,
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" },
            }))
            .unwrap();
            st.stopped = vec![broscribe_ipc::StoppedRecording {
                session_id: session.into(),
                title: Some("Synthetic 20c".into()),
                tags: Vec::new(),
                stopped_at: Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: phase,
            }];
            st
        };
        daemon.update(cx, |d, cx| {
            d.received(
                Event::State(Box::new(make_state(StoppedRecordingState::Failed {
                    error: Some("old attempt 3".into()),
                }))),
                cx,
            );
        });
        cx.run_until_parked();
        daemon.update(cx, |d, cx| {
            d.received(
                Event::State(Box::new(make_state(StoppedRecordingState::Queued {
                    ahead: 0,
                }))),
                cx,
            );
        });
        cx.run_until_parked();

        // Attempt 4 is NOT retired and stays durably suppressed.
        state.read_with(cx, |s, _| {
            assert!(
                !s.jobs()
                    .is_retired_failure_attempt(job_id.as_str(), &attempt_4)
            );
        });
        feed.read_with(cx, |feed, _| {
            assert!(feed.is_suppressed_failure(job_id.as_str(), Some(&attempt_4)));
        });

        // Regression 21 & 7a/7b: external retry runs attempt 5 on disk -> Case (b)
        // retires attempt 4; late replay of attempt 4 is Ignored without touching active!
        lib.write(|tx| {
            queue.restart_finished(
                tx,
                RECORD_FINAL_KIND,
                session,
                serde_json::json!({ "session_id": session }),
            )
        })
        .unwrap();
        feed.update(cx, |feed, cx| feed.refresh(&lib, cx));
        cx.run_until_parked();
        state.update(cx, |s, _| {
            assert!(
                s.jobs()
                    .is_retired_failure_attempt(job_id.as_str(), &attempt_4)
            );
            let mut jobs = s.jobs().clone();
            assert_eq!(
                jobs.apply(
                    ProgressEvent {
                        event: ProgressEventKind::JobStarted,
                        job_id: Some(job_id.to_string()),
                        kind: Some(RECORD_FINAL_KIND.into()),
                        meeting_id: None,
                        fraction: None,
                        failure_attempt: None,
                        message: None,
                    },
                    JobSource::Daemon,
                ),
                ApplyOutcome::Changed
            );
            // Late replay of retired attempt 4 -> Ignored, active job untouched!
            assert_eq!(
                jobs.apply(
                    ProgressEvent {
                        event: ProgressEventKind::JobFailed,
                        job_id: Some(job_id.to_string()),
                        kind: Some(RECORD_FINAL_KIND.into()),
                        meeting_id: None,
                        fraction: None,
                        failure_attempt: Some(attempt_4.clone()),
                        message: Some("late replay".into()),
                    },
                    JobSource::Daemon,
                ),
                ApplyOutcome::Ignored
            );
            assert_eq!(jobs.active.len(), 1);
            // Untokened failure record_exhausted_failure is rejected.
            assert!(!jobs.record_exhausted_failure(FailedJob {
                job_id: job_id.to_string(),
                kind: Some(RECORD_FINAL_KIND.into()),
                meeting_id: None,
                failure_attempt: None,
                message: Some("untokened".into()),
                source: JobSource::LocalWorker,
                seq: 0,
                untokened: true,
            }));
        });

        // Regression 22d: calling state.update(refresh_all) with an attached feed
        // never triggers a GPUI entity-lease panic.
        state.update(cx, |s, cx| {
            s.refresh_all(cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn p3a_authority_sync_fast_path_cancels_stale_async_canonicalization(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::state::{AppState, AppStateInit};
        use broscribe_core::config::Config;
        use broscribe_core::maintenance::ModeLease;
        use broscribe_ipc::Event;
        use broscribe_platform::ResolvedPaths;
        use gpui::AppContext as _;

        let dir = tempfile::tempdir().unwrap();
        let lib_dir = dir.path().join("lib");
        let foreign_dir = dir.path().join("other-lib");
        std::fs::create_dir_all(&foreign_dir).unwrap();
        let lib = Library::open(&lib_dir).unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let paths = ResolvedPaths {
            data_dir: data_dir.clone(),
            cache_dir: dir.path().join("cache"),
            default_library_dir: lib_dir.clone(),
            data_dir_overridden: true,
            data_dir_from_env: None,
            library_from_env: None,
        };
        let init = AppStateInit::new(
            paths,
            Config::default(),
            lib.clone(),
            PathBuf::from("/bin/true"),
            Arc::new(ModeLease::acquire(&data_dir, ModeLease::DEFAULT_WAIT).unwrap()),
        )
        .unwrap();
        let state = cx.new(|cx| AppState::new(init, cx));
        let feed = state.read_with(cx, |s, _| s.activity().clone());
        let daemon = cx.update(|cx| {
            DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data_dir.clone())),
                cx,
            )
        });
        feed.update(cx, |feed, cx| {
            feed.observe_daemon(&daemon, lib.clone(), cx);
        });
        cx.run_until_parked();

        let open_canon = lib.root().canonicalize().unwrap();
        let make_state = |reported: &Path| -> broscribe_ipc::DaemonState {
            serde_json::from_value(serde_json::json!({
                "pid": 1,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": reported,
                "recording": null,
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" },
            }))
            .unwrap()
        };

        // First: trigger async canonicalization path with a non-matching foreign path.
        // Deliver a second snapshot for the SAME unresolved path before background
        // canonicalize completes: must reuse the in-flight lookup without bumping gen!
        daemon.update(cx, |d, cx| {
            d.received(Event::State(Box::new(make_state(&foreign_dir))), cx);
        });
        let gen_after_first = feed.read_with(cx, |feed, _| feed.reported_authority_gen);
        daemon.update(cx, |d, cx| {
            d.received(Event::State(Box::new(make_state(&foreign_dir))), cx);
        });
        let gen_after_repeat = feed.read_with(cx, |feed, _| feed.reported_authority_gen);
        assert_eq!(
            gen_after_first, gen_after_repeat,
            "repeated snapshots for the same unresolved path must reuse the in-flight lookup"
        );
        // Immediately before background canonicalize completes, deliver a newer snapshot
        // matching open_canon synchronously via the fast path.
        daemon.update(cx, |d, cx| {
            d.received(Event::State(Box::new(make_state(&open_canon))), cx);
        });
        cx.run_until_parked();

        // The older async canonicalization must NOT overwrite the newer fast-path authority.
        feed.read_with(cx, |feed, _| {
            assert!(
                feed.daemon_activity().is_some(),
                "newer synchronous canonical authority must survive older async canonicalize"
            );
        });
    }

    #[gpui::test]
    fn p3a_open_canonical_retries_after_io_failure_and_disconnect_reset(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::state::{AppState, AppStateInit};
        use broscribe_core::config::Config;
        use broscribe_core::maintenance::ModeLease;
        use broscribe_ipc::Event;
        use broscribe_platform::ResolvedPaths;
        use gpui::AppContext as _;

        let dir = tempfile::tempdir().unwrap();
        let lib_dir = dir.path().join("lib");
        let lib = Library::open(&lib_dir).unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let paths = ResolvedPaths {
            data_dir: data_dir.clone(),
            cache_dir: dir.path().join("cache"),
            default_library_dir: lib_dir.clone(),
            data_dir_overridden: true,
            data_dir_from_env: None,
            library_from_env: None,
        };
        let init = AppStateInit::new(
            paths,
            Config::default(),
            lib.clone(),
            PathBuf::from("/bin/true"),
            Arc::new(ModeLease::acquire(&data_dir, ModeLease::DEFAULT_WAIT).unwrap()),
        )
        .unwrap();
        let state = cx.new(|cx| AppState::new(init, cx));
        let feed = state.read_with(cx, |s, _| s.activity().clone());
        let daemon = cx.update(|cx| {
            DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data_dir.clone())),
                cx,
            )
        });

        let make_state = |reported: &Path| -> broscribe_ipc::DaemonState {
            serde_json::from_value(serde_json::json!({
                "pid": 1,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": reported,
                "recording": null,
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" },
            }))
            .unwrap()
        };

        // 1. Make the library root temporarily inaccessible during initial canonicalization.
        std::fs::remove_dir_all(&lib_dir).unwrap();
        feed.update(cx, |feed, cx| {
            feed.observe_daemon(&daemon, lib.clone(), cx);
        });
        cx.run_until_parked();

        // While inaccessible, State events keep daemon authority withheld (no Retry/Discard grants).
        daemon.update(cx, |d, cx| {
            d.received(Event::State(Box::new(make_state(&lib_dir))), cx);
        });
        cx.run_until_parked();
        feed.read_with(cx, |feed, _| {
            assert!(
                feed.daemon_activity().is_none(),
                "authority must remain withheld while open library cannot be canonicalized"
            );
        });

        // Restore access and advance past backoff -> retry succeeds and authorizes the buffered state.
        std::fs::create_dir_all(&lib_dir).unwrap();
        cx.background_executor
            .advance_clock(OPEN_CANONICAL_RETRY_INITIAL);
        cx.run_until_parked();
        feed.read_with(cx, |feed, _| {
            assert!(
                feed.daemon_activity().is_some(),
                "open-library canonicalization retry must authorize daemon once access returns"
            );
        });

        // 2. Disconnect resets retry backoff so a fresh State after reconnect retries immediately.
        std::fs::remove_dir_all(&lib_dir).unwrap();
        feed.update(cx, |feed, cx| {
            feed.observe_daemon(&daemon, lib.clone(), cx);
        });
        cx.run_until_parked();
        daemon.update(cx, |d, cx| {
            d.received(Event::State(Box::new(make_state(&lib_dir))), cx);
            cx.emit(DaemonEvent::Disconnected);
        });
        cx.run_until_parked();

        std::fs::create_dir_all(&lib_dir).unwrap();
        daemon.update(cx, |d, cx| {
            d.received(Event::State(Box::new(make_state(&lib_dir))), cx);
        });
        cx.run_until_parked();
        feed.read_with(cx, |feed, _| {
            assert!(
                feed.daemon_activity().is_some(),
                "disconnect reset must allow immediate open-library canonicalization on reconnect"
            );
        });
    }

    #[gpui::test]
    fn p3a_reconcile_branch1_preserves_untokened_and_in_flight_seq_fence(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::jobs::{JobSource, ProgressEvent, ProgressEventKind};
        use crate::state::{AppState, AppStateInit};
        use broscribe_core::activity::{
            ActivityItem, ActivityKind, ActivityProgress, ActivitySnapshot, ActivityState,
        };
        use broscribe_core::config::Config;
        use broscribe_core::maintenance::ModeLease;
        use broscribe_platform::ResolvedPaths;
        use gpui::AppContext as _;

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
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

        state.update(cx, |s, _| {
            // 1. Untokened failure arrives and is recorded in recent_failures.
            s.jobs_mut().apply(
                ProgressEvent {
                    event: ProgressEventKind::JobFailed,
                    job_id: Some("j-branch1".into()),
                    kind: Some("enrich".into()),
                    meeting_id: None,
                    failure_attempt: None,
                    fraction: None,
                    message: Some("transient".into()),
                },
                JobSource::LocalWorker,
            );
            let read_start_seq = s.jobs().latest_failure_seq();

            // 2. A newer tokenized failure for another job arrives AFTER read_start_seq
            // (in-flight during snapshot read).
            s.jobs_mut().apply(
                ProgressEvent {
                    event: ProgressEventKind::JobFailed,
                    job_id: Some("j-inflight".into()),
                    kind: Some("enrich".into()),
                    meeting_id: None,
                    failure_attempt: Some("queue:9".into()),
                    fraction: None,
                    message: Some("newer failure".into()),
                },
                JobSource::LocalWorker,
            );

            // Snapshot shows j-branch1 as Failed(queue:1) and j-inflight as Queued (stale).
            let snap = ActivitySnapshot {
                items: vec![
                    ActivityItem {
                        id: "j-branch1".into(),
                        kind: ActivityKind::Summary,
                        label: "Summary failed".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::Failed,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Failed".into(),
                        },
                        started_at: broscribe_core::schema::now(),
                        failure_attempt: Some("queue:1".into()),
                        needs_model: false,
                        holds_only_copy: false,
                        actions: Vec::new(),
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    },
                    ActivityItem {
                        id: "j-inflight".into(),
                        kind: ActivityKind::Summary,
                        label: "Summarizing".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::Queued,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Waiting".into(),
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
                    },
                ],
                next_lease_check: None,
                cleanup_details: Default::default(),
                generation_failures: Default::default(),
                job_details: Default::default(),
                suppressed_failures: Default::default(),
                suppressed_import_paths: Default::default(),
                queue_unreadable: false,
                unreadable_job_ids: Default::default(),
                session_meetings: Default::default(),
            };

            s.reconcile_queue_snapshot(
                &snap,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                read_start_seq,
            );

            // Opus L1: Branch 1 (Failed) must NOT re-retire the untokened failure in the same pass!
            // Clearing recent_failures lets us verify directly that retired_untokened_failures
            // does NOT reject a subsequent identical untokened failure with ReconcileOnly.
            s.jobs_mut()
                .recent_failures
                .retain(|f| f.job_id != "j-branch1");
            assert_eq!(
                s.jobs_mut().apply(
                    ProgressEvent {
                        event: ProgressEventKind::JobFailed,
                        job_id: Some("j-branch1".into()),
                        kind: Some("enrich".into()),
                        meeting_id: None,
                        failure_attempt: None,
                        fraction: None,
                        message: Some("transient".into()),
                    },
                    JobSource::LocalWorker,
                ),
                crate::jobs::ApplyOutcome::Changed,
                "untokened failure must not be re-retired while Branch 1 sees Failed"
            );

            // In-flight seq fence: j-inflight arrived AFTER read_start_seq, so stale Queued
            // snapshot must NOT retire or remove queue:9!
            assert!(
                !s.jobs().is_retired_failure_attempt("j-inflight", "queue:9"),
                "in-flight failure newer than read_start_seq must not be retired"
            );
            assert!(s.jobs().recent_failures.iter().any(
                |f| f.job_id == "j-inflight" && f.failure_attempt.as_deref() == Some("queue:9")
            ));

            // Opus L1 (both parts): also verify when Branch 1 has_superseded == true
            // (older durable token queue:0 superseded by queue:1), retire_untokened: false
            // removes the untokened failure from recent_failures WITHOUT inserting it
            // into retired_untokened_failures!
            let mut prior_failed = HashMap::new();
            prior_failed.insert("j-branch1".to_owned(), Some("queue:0".to_owned()));
            let read_start_seq_2 = s.jobs().latest_failure_seq();
            s.reconcile_queue_snapshot(
                &snap,
                &prior_failed,
                &HashMap::new(),
                &HashMap::new(),
                read_start_seq_2,
            );
            assert!(
                s.jobs().is_retired_failure_attempt("j-branch1", "queue:0"),
                "superseded durable token queue:0 must be retired"
            );
            assert_eq!(
                s.jobs_mut().apply(
                    ProgressEvent {
                        event: ProgressEventKind::JobFailed,
                        job_id: Some("j-branch1".into()),
                        kind: Some("enrich".into()),
                        meeting_id: None,
                        failure_attempt: None,
                        fraction: None,
                        message: Some("transient".into()),
                    },
                    JobSource::LocalWorker,
                ),
                crate::jobs::ApplyOutcome::Changed,
                "retire_untokened: false must keep untokened failure unretired in Branch 1"
            );
        });
    }

    #[test]
    fn translation_generation_failures_use_translation_recovery_text() {
        let stale_id = "translate-stale".to_owned();
        let inference_id = "translate-inference".to_owned();
        let foreign_id = "translate-foreign".to_owned();
        let profile_explanation = "This job belongs to another or unconfirmed BroScribe profile.";
        let item = |id: &str| ActivityItem {
            id: id.into(),
            kind: ActivityKind::Translation,
            label: "Translation failed".into(),
            meeting: None,
            target: None,
            state: ActivityState::Failed,
            confirmation: None,
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            started_at: now(),
            progress: ActivityProgress {
                fraction: None,
                words: "Failed".into(),
            },
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        };
        let mut foreign = item(&foreign_id);
        foreign.copy_meta = Some(ActivityCopyMeta {
            profile_explanation: Some(profile_explanation),
            ..Default::default()
        });
        let mut snapshot = ActivitySnapshot {
            items: vec![item(&stale_id), item(&inference_id), foreign],
            generation_failures: HashMap::from([
                (
                    stale_id,
                    broscribe_core::publication::TRANSCRIPT_CHANGED.to_owned(),
                ),
                (
                    inference_id,
                    "inference error: synthetic returned /private/path".to_owned(),
                ),
                (
                    foreign_id,
                    broscribe_core::publication::TRANSLATION_TRANSCRIPT_CHANGED.to_owned(),
                ),
            ]),
            ..ActivitySnapshot::default()
        };
        apply_generation_failures(&mut snapshot);
        assert_eq!(
            snapshot.items[0].progress.words,
            "Translation failed. The transcript changed. Translate again."
        );
        assert_eq!(
            snapshot.items[1].progress.words,
            format!("Translation failed. {}", crate::generation::AI_UNUSABLE)
        );
        let foreign = &mut snapshot.items[2];
        assert_eq!(
            foreign.progress.words,
            format!(
                "Translation failed. The transcript changed. Translate again. {profile_explanation}"
            )
        );
        let error = broscribe_core::publication::stale_translation();
        let live_cause =
            crate::generation::generation_cause(&format!("{error} ({})", error.code()));
        set_failure_words(foreign, live_cause);
        assert_eq!(
            foreign.progress.words,
            format!("The transcript changed. Translate again. {profile_explanation}")
        );
    }
}
