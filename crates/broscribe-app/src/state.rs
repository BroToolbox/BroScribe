//! `AppState`: the one GPUI entity holding what the views show (plan §3,
//! §8 items 10, 14).
//!
//! Three execution paths: heavy processing runs in the CLI worker child
//! ([`crate::jobs`]); interactive reads (search, review count) open the index
//! read-only per request on GPUI's background executor and apply their result
//! through a foreground task, discarding results older than the latest
//! request (generation counters); UI and platform updates stay on the main
//! thread. Views observe the entity and repaint only when it notifies.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use broscribe_core::config::Config;
use broscribe_core::index::{Index, SearchQuery};
use broscribe_core::learning::{LearningRequest, REIDENTIFY_KIND};
use broscribe_core::ops::{self, PeopleSamples};
use broscribe_core::queue::JobId;
use broscribe_core::{Error, Library, MeetingId, PersonId, Result};
use broscribe_platform::{AudioPlayer, BrowserLauncher, ResolvedPaths};
use broscribe_platform_native::NativePlatform;
use chrono::{DateTime, FixedOffset};
use futures::FutureExt as _;
use futures::channel::oneshot;
use futures::future::Shared;
use gpui::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, EventEmitter, Task, WeakEntity,
};

use crate::generation::{
    GenerationFailure, GenerationNotice, GenerationSubmission, GenerationWatcher, JobRead,
    NotificationSink, Outcome, WatchedJob, finished_result,
};
use crate::i18n;
use crate::jobs::activity::ActivityFeed;
use crate::jobs::{
    self, ApplyOutcome, CRASH_RESTART_DELAY, ChildKind, CliError, CliRunner, DEFERRED_WAKEUP_MIN,
    JobSource, JobsStatus, MAX_CONSECUTIVE_CRASHES, WorkerBatch, WorkerControl, WorkerMsg,
    WorkerState,
};
use crate::learning::{Recheck, read_recheck_in};
use crate::views::actions::data::{Place, Source};
use crate::views::generate::{
    GenerationSelection, ModelCacheKey, ModelList, ModelLists, ProviderLookup, ReceiversAnswer,
    list_providers, read_summary_receivers,
};
use crate::views::library::pages::{MeetingSearch, PageJob, PageOutcome};
use crate::views::removal_result::LeftInPlace;
use crate::watch::{Changes, LibraryWatch};

/// A load of every person's voice samples ([`AppState::people_samples`]);
/// every clone awaits the same load. The error is its message.
pub type PeopleSamplesLoad = Shared<Task<std::result::Result<Arc<PeopleSamples>, String>>>;

/// The voice samples load of one people revision and speaker-embedding model.
struct SamplesCache {
    key: (u64, String),
    load: PeopleSamplesLoad,
}

enum JobMeetingTitle {
    Loading(u64),
    Loaded(String),
}

/// A mounted meeting view and its window ([`AppState::meeting_view_shown`]).
struct ShownMeeting {
    token: u64,
    covered_by_settings: bool,
    id: MeetingId,
    window: AnyWindowHandle,
}

#[derive(Clone)]
pub(crate) struct MeetingPlace {
    pub notes_draft: Option<crate::views::meeting::NotesDraft>,
    pub tab: crate::views::meeting::MeetingTab,
    pub playback_s: f64,
    pub transcript: gpui::ListOffset,
    pub overview: gpui::Point<gpui::Pixels>,
}

/// What one watched generation job read: the job, and the meeting's title
/// once it finished.
type GenerationRead = (JobId, u64, Result<JobRead>, Option<String>);

/// The wall clock the app's queue checks use (replaced in tests).
type Clock = Rc<dyn Fn() -> DateTime<FixedOffset>>;

/// The app's one timer that starts its worker again when a job waiting for
/// its `not_before` is due ([`jobs::QueueCheck::wake_at`]); dropping it
/// cancels it.
struct DeferredWakeup {
    at: DateTime<FixedOffset>,
    _timer: Task<()>,
}

/// The main area's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Today,
    Meetings,
    Meeting {
        id: MeetingId,
    },
    /// Meetings with a person filter applied from a person's page.
    LibraryPerson {
        person: PersonId,
    },
    People {
        person: Option<PersonId>,
    },
    Review,
    Identify {
        meeting: Option<MeetingId>,
    },
    Search {
        query: String,
    },
    Actions,
    Activity,
    Live,
    Import,
    Dictation,
}

impl Route {
    pub fn people() -> Self {
        Self::People { person: None }
    }

    pub fn meeting(id: MeetingId) -> Self {
        Self::Meeting { id }
    }

    pub fn selected_meeting(&self) -> Option<&MeetingId> {
        match self {
            Self::Meeting { id } => Some(id),
            _ => None,
        }
    }

    pub(crate) fn is_review(&self) -> bool {
        matches!(self, Self::Review | Self::Identify { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsPage {
    General,
    Recording,
    #[serde(alias = "transcription", alias = "voices")]
    SpeechAndVoices,
    #[serde(alias = "search")]
    SpeechModels,
    Dictation,
    Storage,
    #[serde(
        alias = "summaries_and_templates",
        alias = "ai_providers",
        alias = "summaries"
    )]
    SummariesAndAi,
    #[serde(alias = "templates")]
    SummaryTemplates,
    Calendars,
    Notifications,
    AiTools,
    Privacy,
    Updates,
    #[serde(alias = "help_and_diagnostics")]
    About,
}

impl SettingsPage {
    pub const ALL: [Self; 14] = [
        Self::General,
        Self::Recording,
        Self::SpeechAndVoices,
        Self::SpeechModels,
        Self::Dictation,
        Self::Storage,
        Self::SummariesAndAi,
        Self::SummaryTemplates,
        Self::Calendars,
        Self::Notifications,
        Self::AiTools,
        Self::Privacy,
        Self::Updates,
        Self::About,
    ];

    pub const GROUPS: [&'static [Self]; 3] = [
        &[
            Self::General,
            Self::Recording,
            Self::SpeechAndVoices,
            Self::SpeechModels,
            Self::Dictation,
        ],
        &[
            Self::Storage,
            Self::SummariesAndAi,
            Self::SummaryTemplates,
            Self::Calendars,
            Self::Notifications,
        ],
        &[Self::AiTools, Self::Privacy, Self::Updates, Self::About],
    ];

    pub fn title_in(self, locale: crate::i18n::Locale) -> &'static str {
        let key = match self {
            Self::General => crate::i18n::Key::SettingsPageGeneralTitle,
            Self::Recording => crate::i18n::Key::SettingsPageRecordingTitle,
            Self::SpeechAndVoices => crate::i18n::Key::SettingsPageSpeechAndVoicesTitle,
            Self::SpeechModels => crate::i18n::Key::SettingsPageSpeechModelsTitle,
            Self::Dictation => crate::i18n::Key::SettingsPageDictationTitle,
            Self::Storage => crate::i18n::Key::SettingsPageStorageTitle,
            Self::SummariesAndAi => crate::i18n::Key::SettingsPageSummariesAndAiTitle,
            Self::SummaryTemplates => crate::i18n::Key::SettingsPageSummaryTemplatesTitle,
            Self::Calendars => crate::i18n::Key::SettingsPageCalendarsTitle,
            Self::Notifications => crate::i18n::Key::SettingsPageNotificationsTitle,
            Self::AiTools => crate::i18n::Key::SettingsPageAiToolsTitle,
            Self::Privacy => crate::i18n::Key::SettingsPagePrivacyTitle,
            Self::Updates => crate::i18n::Key::SettingsPageUpdatesTitle,
            Self::About => crate::i18n::Key::SettingsPageAboutTitle,
        };
        crate::i18n::t_in(locale, key)
    }

    pub fn title(self) -> &'static str {
        self.title_in(crate::i18n::Locale::EnUs)
    }

    pub fn description_in(self, locale: crate::i18n::Locale) -> &'static str {
        let key = match self {
            Self::General => crate::i18n::Key::SettingsPageGeneralDescription,
            Self::Recording => crate::i18n::Key::SettingsPageRecordingDescription,
            Self::SpeechAndVoices => crate::i18n::Key::SettingsPageSpeechAndVoicesDescription,
            Self::SpeechModels => crate::i18n::Key::SettingsPageSpeechModelsDescription,
            Self::Dictation => crate::i18n::Key::SettingsPageDictationDescription,
            Self::Storage => crate::i18n::Key::SettingsPageStorageDescription,
            Self::SummariesAndAi => crate::i18n::Key::SettingsPageSummariesAndAiDescription,
            Self::SummaryTemplates => crate::i18n::Key::SettingsPageSummaryTemplatesDescription,
            Self::Calendars => crate::i18n::Key::SettingsPageCalendarsDescription,
            Self::Notifications => crate::i18n::Key::SettingsPageNotificationsDescription,
            Self::AiTools => crate::i18n::Key::SettingsPageAiToolsDescription,
            Self::Privacy => crate::i18n::Key::SettingsPagePrivacyDescription,
            Self::Updates => crate::i18n::Key::SettingsPageUpdatesDescription,
            Self::About => crate::i18n::Key::SettingsPageAboutDescription,
        };
        crate::i18n::t_in(locale, key)
    }

    pub fn description(self) -> &'static str {
        self.description_in(crate::i18n::Locale::EnUs)
    }
}

/// Explicit links can target a section of the combined settings pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummarySettingsSection {
    Providers,
    AutomaticSummaries,
    Templates,
    BulkSummaries,
}

/// Why the library the saved settings name is not the open one
/// ([`AppState::settings_library_mismatch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherLibrary {
    /// Another library was saved since launch: the app opens it when it
    /// restarts.
    SwitchPending,
    /// The app was started on another library than its settings name with
    /// `BROSCRIBE_LIBRARY`; a normal launch opens that one.
    LaunchEnv,
    /// The app was started on another library than its settings name with
    /// `--library`; a normal launch opens that one.
    LaunchFlag,
    /// The connected recording agent runs on another library than the open
    /// one (it started before the setting changed, or with its own
    /// `--library` or `BROSCRIBE_LIBRARY`): its retention passes apply the
    /// saved policy there.
    AgentElsewhere,
}

/// `dir` made absolute against the working directory, as launch opens a
/// library; no file-system access, so symbolic links stay as written.
fn absolute_dir(dir: &Path) -> PathBuf {
    std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned())
}

/// Whether an agent reporting `agent` as its library runs on another one
/// than `open` (absolute). The agent makes its library absolute when it
/// opens it (`Daemon::new`), so a relative report is malformed and counts as
/// another. The daemon client compares here when a state arrives
/// (`DaemonClient::agent_library`).
pub(crate) fn agent_runs_elsewhere(agent: &Path, open: &Path) -> bool {
    // `display()` text turns non-UTF-8 bytes into U+FFFD: never a match.
    let lossy = agent
        .to_string_lossy()
        .contains(char::REPLACEMENT_CHARACTER);
    lossy || !agent.is_absolute() || absolute_dir(agent) != open
}

/// Canonically verifies that an agent's `reported` library path refers to the
/// same directory as `open`, failing closed on relative/lossy paths or
/// unreadable/missing directories. Avoids a second `canonicalize()` when both
/// raw paths are identical.
pub(crate) fn verify_library_paths(open: &Path, reported: &Path) -> Option<PathBuf> {
    if agent_runs_elsewhere(reported, reported) {
        return None;
    }
    let open_canon = open.canonicalize().ok()?;
    if reported == open {
        return Some(open_canon);
    }
    (reported.canonicalize().ok()? == open_canon).then_some(open_canon)
}

/// Resolves `open` and the daemon's reported library canonically, failing
/// closed on disconnected daemons or relative/lossy reported paths and avoiding
/// a redundant second `canonicalize()` when both raw paths are equal.
pub(crate) fn verified_daemon_library(
    daemon: &crate::daemon::DaemonClient,
    open: &Path,
) -> Option<PathBuf> {
    if !daemon.connected {
        return None;
    }
    let reported = daemon.reported_library()?;
    verify_library_paths(open, reported)
}

/// The words of a transcript line and the second it starts at.
#[derive(Clone, Debug, PartialEq)]
pub struct SpokenLine {
    pub text: String,
    pub start: f64,
}

/// Emitted by [`AppState`] for listeners outside the view tree (the status item).
#[derive(Clone, Debug, PartialEq)]
pub enum AppEvent {
    OpenMeetingLine {
        id: MeetingId,
        segment: u32,
    },
    OpenMeetingTime {
        id: MeetingId,
        at: f64,
        speaker: Option<broscribe_core::SpeakerId>,
    },
    ConfirmRetriedDeletion {
        id: MeetingId,
        recording_plan: Option<serde_json::Value>,
        activity_visit: Option<u64>,
    },
    OpenMatchedMeetingLine {
        id: MeetingId,
        segment: u32,
        snippet: String,
    },
    /// Forget every search typed so far, then turn "Keywords only" off.
    ForgetSearches,
    PreviewPeopleMerge(broscribe_core::ops::PersonPair),
    ReviewCountChanged(usize),
    LibraryChanged(Changes),
    MeetingDeleted(MeetingId),
    OpenMainWindow,
    SetupFinished,
    OpenSettings(Option<SettingsPage>),
    OpenSummarySettings(SummarySettingsSection),
    /// A new action for a meeting, from one of its transcript lines or not.
    NewMeetingAction {
        meeting: MeetingId,
        line: Option<SpokenLine>,
    },
    OpenTodayActions {
        due_today: bool,
    },
    /// Actions, showing only this meeting's or this person's items.
    OpenLinkedActions {
        meeting: Option<MeetingId>,
        owner: Option<PersonId>,
    },
    MeetingsWithoutSummary,
    OpenTopicMeetings(String),
    OpenWordList,
    FocusImports(gpui::WindowId),
    OpenRecordingControls,
    OpenRecordingSession(String),
    OpenRecordingSetup,
    OpenLoginItems,
    OpenMicrophonePrivacy,
    OpenSystemAudioPrivacy,
    ShowSetup,
    DaemonAttached,
}

/// A review read can feed several windows. Keep the safe cause (never
/// the library path) and translate it when each window draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReviewFailure {
    heading: Option<crate::i18n::Key>,
    cause: ReviewCause,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReviewCause {
    File(crate::i18n::Key),
    Read(CliError),
}

impl ReviewFailure {
    pub(crate) fn read(error: &Error) -> Self {
        let cause = match error {
            Error::Io { source, .. } => ReviewCause::File(jobs::io_cause_key(source)),
            _ => ReviewCause::Read(CliError::from_core(error)),
        };
        Self {
            heading: None,
            cause,
        }
    }

    fn index(error: &Error) -> Self {
        Self {
            heading: Some(crate::i18n::Key::IdentityIndexFailed),
            ..Self::read(error)
        }
    }

    pub(crate) fn words_in(&self, locale: crate::i18n::Locale) -> String {
        let cause = match &self.cause {
            ReviewCause::File(key) => crate::i18n::t_in(locale, *key).to_owned(),
            ReviewCause::Read(error) => error.user_text_in(locale),
        };
        match self.heading {
            Some(key) => jobs::failure_text(crate::i18n::t_in(locale, key), &cause, ""),
            None => cause,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ReviewCount {
    generation: u64,
    request: u64,
    badge_only: bool,
    count: Option<usize>,
    error: Option<ReviewFailure>,
    view: Option<WeakEntity<crate::views::review::ReviewView>>,
    reader: Arc<ReviewReader>,
    requested_tab: std::cell::Cell<Option<crate::views::review::ReviewTab>>,
}

#[derive(Clone, Debug, Default)]
struct MeetingsCount {
    generation: u64,
    count: Option<usize>,
    reader: Arc<ReviewReader>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum IndexUpgrade {
    #[default]
    Idle,
    Checking,
    Updating,
    Ready,
    Failed(ReviewFailure),
}

impl IndexUpgrade {
    pub(crate) fn failure_in(&self, locale: crate::i18n::Locale) -> Option<String> {
        match self {
            Self::Failed(error) => Some(error.words_in(locale)),
            _ => None,
        }
    }

    pub(crate) fn progress_key(&self) -> Option<crate::i18n::Key> {
        match self {
            Self::Checking => Some(crate::i18n::Key::ShellIndexChecking),
            Self::Updating => Some(crate::i18n::Key::ShellIndexUpdating),
            _ => None,
        }
    }

    pub(crate) fn blocks_review(&self) -> bool {
        self.progress_key().is_some() || matches!(self, Self::Failed(_))
    }
}

/// A view reload and a background badge refresh share one reader. A newer
/// request invalidates queued work before it opens the library.
#[derive(Debug, Default)]
pub(crate) struct ReviewReader {
    gate: Mutex<()>,
    generation: AtomicU64,
}

impl ReviewReader {
    pub(crate) fn run<T>(&self, generation: u64, read: impl FnOnce() -> T) -> Option<T> {
        let _gate = self.gate.lock().unwrap_or_else(|error| error.into_inner());
        (self.generation.load(Ordering::Acquire) == generation).then(read)
    }
}

/// The background speaker recheck as last read ([`AppState::recheck`]).
#[derive(Clone, Debug, Default)]
struct RecheckRead {
    generation: u64,
    value: Recheck,
    error: Option<ReviewFailure>,
    /// The last agent progress event of the recheck job applied.
    seen_event: Option<(String, String, Option<String>, Option<u64>)>,
}

/// What [`AppState::new`] needs: the resolved folders, the config, the open
/// library and the CLI binary used for processing.
pub struct AppStateInit {
    pub(crate) paths: ResolvedPaths,
    pub(crate) config: Config,
    library: Library,
    pub(crate) cli: CliRunner,
    pub admission: Arc<broscribe_core::maintenance::ModeLease>,
}

impl AppStateInit {
    pub fn new(
        paths: ResolvedPaths,
        config: Config,
        library: Library,
        cli: PathBuf,
        admission: Arc<broscribe_core::maintenance::ModeLease>,
    ) -> Result<Self> {
        let cli = CliRunner::new(cli, library.root().into(), &paths, admission.clone())?;
        let library = library
            .with_mode_lease(admission.clone())?
            .with_playback_cache(&broscribe_platform::stable_path(&paths.cache_dir));
        Ok(Self {
            paths,
            config,
            library,
            cli,
            admission,
        })
    }
}

const MODEL_DISPLAY_FAILED_MAX: usize = 64;

/// Sanitized error returned by [`AppState::reload_config_checked`].
/// Preserves the typed core error code without exposing raw paths or TOML excerpts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfigReloadError {
    pub code: &'static str,
    pub user_text: String,
}

impl ConfigReloadError {
    pub(crate) fn from_core(error: &broscribe_core::Error) -> Self {
        Self {
            code: error.code(),
            user_text: crate::jobs::core_user_text(error),
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self {
            code: "cancelled",
            user_text: "Settings reload was cancelled.".into(),
        }
    }

    pub(crate) fn into_cli_error(self) -> crate::jobs::CliError {
        crate::jobs::CliError::new(self.code, self.user_text)
    }
}

/// Off-UI cache of model ID -> `display_name` backed by [`crate::model_catalog::ModelCatalog`].
/// Triggered lazily when a visible Activity row has `missing_model_id.is_some()`,
/// with a bounded failure cache so render never retries on failure (K43).
#[derive(Default)]
struct ModelDisplayNames {
    names: HashMap<String, String>,
    failed: HashSet<String>,
    failed_order: std::collections::VecDeque<String>,
    pending_ids: HashSet<String>,
    stale: bool,
    last_catalog_revision: u64,
    revision: u64,
}

impl ModelDisplayNames {
    fn record_failed(&mut self, id: String) {
        if self.failed.contains(&id) {
            return;
        }
        if self.failed.len() >= MODEL_DISPLAY_FAILED_MAX
            && let Some(oldest) = self.failed_order.pop_front()
        {
            self.failed.remove(&oldest);
        }
        self.failed_order.push_back(id.clone());
        self.failed.insert(id);
    }

    fn invalidate(&mut self) {
        // Keep existing `names` so visible labels don't flash back to raw IDs
        // while the refreshed catalog loads; clear negative cache so retries work.
        self.stale = true;
        self.failed.clear();
        self.failed_order.clear();
        self.pending_ids.clear();
    }
}

/// Only the inputs needed to relabel the receipt. The support details stay verbatim.
pub(crate) struct MeetingDeletion {
    title: Option<String>,
    cleanup: u64,
    save_failed: bool,
    left: Option<(Vec<broscribe_core::cleanup::LeftItem>, bool)>,
}

impl MeetingDeletion {
    pub(crate) fn heading_in(&self, locale: i18n::Locale) -> String {
        let title = self
            .title
            .as_deref()
            .unwrap_or_else(|| i18n::t_in(locale, i18n::Key::CommonUntitledMeeting));
        i18n::fmt_in(locale, i18n::Key::DeletionHeading, &[("title", title)])
    }

    pub(crate) fn left_in(&self, locale: i18n::Locale) -> String {
        self.left
            .as_ref()
            .map(|(items, legacy)| LeftInPlace::words_in(items, *legacy, locale))
            .unwrap_or_default()
    }

    fn words_in(&self, locale: i18n::Locale) -> String {
        let mut lines = vec![format!("{}.", self.heading_in(locale))];
        if self.cleanup > 0 {
            lines.push(i18n::plural_in(
                locale,
                i18n::PluralKey::DeletionCleanup,
                self.cleanup,
            ));
        }
        let left = self.left_in(locale);
        if !left.is_empty() {
            lines.push(left);
        }
        if self.save_failed {
            lines.push(i18n::t_in(locale, i18n::Key::DeleteManualSaveFailed).to_owned());
        }
        lines.join(" ")
    }
}

/// Who receives automatic summaries: the last answer, what the latest one was
/// asked for (the `providers_revision` and their order), and the read in
/// progress.
#[derive(Default)]
struct SummaryReceiversLookup {
    last: Option<ReceiversAnswer>,
    read_for: Option<(u64, Vec<String>)>,
    reading: Option<Task<()>>,
}

pub struct AppState {
    paths: ResolvedPaths,
    config: Config,
    library: Library,
    /// `config.library` when this app opened [`Self::library`]: tells a
    /// switch saved since launch from a launch on another library.
    launch_library_setting: Option<PathBuf>,
    /// The number of the newest Keep recordings choice made in any view
    /// (SET-01).
    retention_choices: Arc<AtomicU64>,
    /// Where the attached recording agent runs, compared with
    /// [`Self::library`] by the daemon client as its states arrive;
    /// [`crate::daemon::AgentLibrary::Unknown`] with no daemon client.
    agent_library: crate::daemon::AgentLibraryFlag,
    route: Route,
    route_visit: u64,
    search: MeetingSearch,
    /// Set when a text search needs refreshing after library changes while
    /// Meetings is not visible, so hidden text queries do not spawn cold
    /// `broscribe search` subprocesses off-route.
    search_refresh_pending: bool,
    /// Initial query captured when an embedded `LibraryView` mounts before any
    /// search has run, so deferred first-open searches keep `LibraryFilters`'s
    /// default query options.
    pending_initial_search: Option<SearchQuery>,
    /// Deduplicates the one-turn microtask that flushes deferred reopen
    /// searches after the caller finishes choosing the reopen destination.
    search_reopen_flush_pending: bool,
    /// Settings covers the Meetings list; the route stays.
    search_covered: bool,
    /// Once the shell or a `MainWindow` registers presence tracking, closed
    /// windows also suppress Meetings searches until a main window reopens.
    track_main_window: bool,
    /// Revision counter, active probe target `(meetings_revision, search_generation)`,
    /// and task for bounded off-route read-only `Index::health` probes.
    index_health_probe: u64,
    index_health_probe_active: Option<(u64, u64)>,
    index_health_probe_task: Option<Task<()>>,
    #[cfg(test)]
    index_health_probe_hold: Option<oneshot::Receiver<()>>,
    // Keep the baseline as long as the search it protects, across window closes.
    last_index: Option<(PathBuf, Option<broscribe_core::index::IndexRevision>)>,
    review: ReviewCount,
    meetings: MeetingsCount,
    index_upgrade: IndexUpgrade,
    meetings_revision: u64,
    people_revision: u64,
    jobs: JobsStatus,
    job_meeting_titles: HashMap<MeetingId, JobMeetingTitle>,
    job_title_batch: u64,
    dismissed_job_failures: HashMap<String, HashSet<String>>,
    dismissed_failures_revision: u64,
    dismissed_failure_watermark: HashMap<String, u64>,
    model_display_names: ModelDisplayNames,
    worker: WorkerControl,
    /// Set while a job waits for its `not_before` and this app's worker
    /// runs the queue (no agent).
    deferred_wakeup: Option<DeferredWakeup>,
    clock: Clock,
    cli: CliRunner,
    daemon: Option<Entity<crate::daemon::DaemonClient>>,
    _daemon_sub: Option<gpui::Subscription>,
    dictation: Option<Entity<crate::dictation::DictationController>>,
    agent_starter: Option<gpui::WeakEntity<crate::launch::AgentStarter>>,
    notifications: Option<gpui::WeakEntity<crate::notify::NotificationHost>>,
    local_jobs_allowed: bool,
    player: Option<Box<dyn AudioPlayer>>,
    pub(crate) playback_rate: f32,
    player_owner: u64,
    /// Opens web links (http and https only), such as a link in a template
    /// result; `None` until the app sets the platform's.
    browser: Option<Arc<dyn BrowserLauncher>>,
    /// Model lists fetched by `providers models`, for the app session.
    model_lists: ModelLists,
    /// Bumped whenever an HTTP provider API key changes or is deleted.
    provider_key_revision: u64,
    /// Providers currently undergoing a configuration, key, enable, disable,
    /// preference or default-model write in any window.
    provider_writes: BTreeSet<String>,
    generation_providers: Option<(u64, ProviderLookup)>,
    /// Counts changes of `config.providers`, so views need not compare them.
    providers_revision: u64,
    summary_receivers: SummaryReceiversLookup,
    pub(crate) last_generation: Option<GenerationSelection>,
    model_downloads: Entity<crate::views::setup::ModelDownloads>,
    model_catalog: Entity<crate::model_catalog::ModelCatalog>,
    activity: Entity<ActivityFeed>,
    watch: Option<LibraryWatch>,
    config_reload_gen: u64,
    config_reload_in_flight: bool,
    config_reload_again: bool,
    config_reload_waiters: Vec<(
        u64,
        futures::channel::oneshot::Sender<std::result::Result<Config, ConfigReloadError>>,
    )>,
    /// Voice samples for the pickers' closest voices.
    samples: Option<SamplesCache>,
    /// Live setup assistants; while any is alive its quit hook kills the
    /// setup children (after clearing the voice-session token).
    setup_assistants: usize,
    /// Generation jobs the user started; notifies when they finish.
    generation: GenerationWatcher,
    /// The speaker recheck of the active embedding model, read from its
    /// job (so it survives navigation, the agent's restarts and reconnects).
    recheck: RecheckRead,
    /// The newest recheck a naming or forget in this app requested.
    recheck_request: Option<LearningRequest>,
    /// Meeting views alive now (one per window at most).
    shown_meetings: Vec<ShownMeeting>,
    meeting_places: std::collections::VecDeque<(MeetingId, MeetingPlace)>,
    /// Transcript line text that was typed but not saved. In memory only,
    /// until it is saved or discarded.
    line_drafts: Vec<(MeetingId, crate::views::meeting::LineDraft)>,
    meeting_deletion: Option<(Rc<MeetingDeletion>, Option<LeftInPlace>)>,
    shown_token: u64,
    _worker_pump: Task<()>,
}

impl EventEmitter<AppEvent> for AppState {}

impl AppState {
    pub fn new(init: AppStateInit, cx: &mut Context<Self>) -> Self {
        let (tx, rx) = jobs::worker_channel();
        let failure_seq = Arc::new(AtomicU64::new(0));
        let activity = cx.new(|cx: &mut Context<ActivityFeed>| {
            cx.observe_global::<i18n::ActiveLocale>(|feed, cx| feed.relabel_receipts(cx))
                .detach();
            ActivityFeed::new(failure_seq.clone())
        });
        let weak_state = cx.weak_entity();
        activity.update(cx, |feed, _| feed.attach_state(weak_state.clone()));
        let model_downloads = cx.new(|_| crate::views::setup::ModelDownloads::default());
        let model_catalog = cx.new(|_| {
            crate::model_catalog::ModelCatalog::new(
                init.cli.clone(),
                model_downloads.clone(),
                activity.clone(),
                weak_state,
            )
        });
        cx.observe(&model_catalog, |state, catalog, cx| {
            let catalog = catalog.read(cx);
            if !catalog.loaded() || catalog.loading() {
                return;
            }
            if catalog.error().is_some() {
                // Preserve existing names on transient errors; fail pending IDs
                // into the bounded negative cache (K43).
                state.model_display_names.stale = false;
                let pending: Vec<String> = state.model_display_names.pending_ids.drain().collect();
                for id in pending {
                    state.model_display_names.record_failed(id);
                }
                return;
            }
            let catalog_rev = catalog.revision();
            if catalog_rev != state.model_display_names.last_catalog_revision
                || state.model_display_names.stale
                || !state.model_display_names.pending_ids.is_empty()
            {
                state.model_display_names.last_catalog_revision = catalog_rev;
                state.model_display_names.stale = false;
                let mut next_names = HashMap::new();
                for row in &catalog.list().rows {
                    if let Some(name) = row
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                    {
                        next_names.insert(row.id.clone(), name.to_owned());
                    }
                }
                let updated = next_names != state.model_display_names.names;
                state.model_display_names.names = next_names;
                let pending: Vec<String> = state.model_display_names.pending_ids.drain().collect();
                for id in pending {
                    if !state.model_display_names.names.contains_key(&id) {
                        state.model_display_names.record_failed(id);
                    }
                }
                if updated {
                    state.model_display_names.revision =
                        state.model_display_names.revision.wrapping_add(1);
                    cx.notify();
                }
            }
        })
        .detach();
        let mut was_running = false;
        cx.observe(&model_downloads, move |state, downloads, cx| {
            let (download, running) = {
                let d = downloads.read(cx);
                (d.activity_download(), d.running())
            };
            if was_running && !running {
                let already_refreshed = downloads.update(cx, |d, _| d.take_terminal_refresh_done());
                state.model_catalog.update(cx, |catalog, cx| {
                    catalog.invalidate_doctor(cx);
                    if !already_refreshed {
                        catalog.refresh(cx);
                    }
                });
            }
            was_running = running;
            state
                .activity
                .update(cx, |feed, cx| feed.set_setup_download(download, cx));
        })
        .detach();
        let imports = crate::views::import_sheet::ImportRuns::global(cx);
        let mut shown = imports.read(cx).revision();
        cx.observe(&imports, move |state, imports, cx| {
            let revision = imports.read(cx).revision();
            // Opening the file dialog notifies too, but changes no row.
            if std::mem::replace(&mut shown, revision) == revision {
                return;
            }
            let items = imports.read(cx).activity_items();
            state
                .activity
                .update(cx, |feed, cx| feed.set_local_items("imports", items, cx));
        })
        .detach();
        let main_window = crate::ui::main_window_presence(cx);
        cx.observe(&main_window, |state, _, cx| {
            state.sync_main_window_presence(cx);
        })
        .detach();
        Self {
            paths: init.paths,
            launch_library_setting: init.config.library.clone(),
            retention_choices: Arc::default(),
            agent_library: crate::daemon::AgentLibraryFlag::default(),
            config: init.config,
            route: Route::Today,
            route_visit: 0,
            search: MeetingSearch::default(),
            search_refresh_pending: false,
            pending_initial_search: None,
            search_reopen_flush_pending: false,
            search_covered: false,
            track_main_window: false,
            index_health_probe: 0,
            index_health_probe_active: None,
            index_health_probe_task: None,
            #[cfg(test)]
            index_health_probe_hold: None,
            last_index: None,
            review: ReviewCount::default(),
            meetings: MeetingsCount::default(),
            index_upgrade: IndexUpgrade::default(),
            meetings_revision: 0,
            people_revision: 0,
            jobs: JobsStatus::with_failure_seq(failure_seq),
            job_meeting_titles: HashMap::new(),
            job_title_batch: 0,
            dismissed_job_failures: Default::default(),
            dismissed_failures_revision: 0,
            dismissed_failure_watermark: Default::default(),
            model_display_names: ModelDisplayNames::default(),
            worker: WorkerControl::new(init.cli.clone(), tx),
            deferred_wakeup: None,
            clock: Rc::new(broscribe_core::schema::now),
            cli: init.cli,
            daemon: None,
            _daemon_sub: None,
            dictation: None,
            agent_starter: None,
            notifications: None,
            local_jobs_allowed: true,
            library: init.library,
            player: None,
            playback_rate: 1.0,
            player_owner: 0,
            browser: None,
            model_lists: ModelLists::default(),
            provider_key_revision: 0,
            provider_writes: BTreeSet::new(),
            generation_providers: None,
            providers_revision: 0,
            summary_receivers: SummaryReceiversLookup::default(),
            last_generation: None,
            model_downloads,
            model_catalog,
            activity,
            watch: None,
            config_reload_gen: 0,
            config_reload_in_flight: false,
            config_reload_again: false,
            config_reload_waiters: Vec::new(),
            samples: None,
            setup_assistants: 0,
            generation: GenerationWatcher::default(),
            recheck: RecheckRead::default(),
            recheck_request: None,
            shown_meetings: Vec::new(),
            meeting_places: std::collections::VecDeque::new(),
            line_drafts: Vec::new(),
            meeting_deletion: None,
            shown_token: 0,
            _worker_pump: jobs::spawn_worker_pump(rx, cx),
        }
    }

    // ---- read access ----

    pub(crate) fn model_downloads(&self) -> &Entity<crate::views::setup::ModelDownloads> {
        &self.model_downloads
    }

    pub(crate) fn model_catalog(&self) -> &Entity<crate::model_catalog::ModelCatalog> {
        &self.model_catalog
    }

    pub(crate) fn library_watched(&self) -> bool {
        self.watch.is_some()
    }

    pub(crate) fn data_dir_watched(&self) -> bool {
        self.watch
            .as_ref()
            .is_some_and(LibraryWatch::data_dir_watched)
    }

    pub fn activity(&self) -> &Entity<ActivityFeed> {
        &self.activity
    }

    pub(crate) fn refresh_activity(&self, cx: &mut App) {
        self.activity
            .update(cx, |feed, cx| feed.refresh(&self.library, cx));
    }

    pub(crate) fn refresh_activity_queue_records(&self, cx: &mut App) {
        self.activity
            .update(cx, |feed, cx| feed.refresh_queue_records(&self.library, cx));
    }

    pub fn paths(&self) -> &ResolvedPaths {
        &self.paths
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Applies a persisted config from an authoritative serialized reload
    /// (allowing equal-revision updates when `models.toml` overrides change,
    /// while avoiding clobbering in-memory non-profile fields with a synthesized
    /// default when `config.toml` does not exist on disk yet).
    fn apply_reloaded_config(
        &mut self,
        config: Config,
        config_file_exists: bool,
        cx: &mut Context<Self>,
    ) {
        if config.revision() > self.config.revision()
            || (config.revision() == self.config.revision()
                && (config_file_exists || config.profile != self.config.profile))
        {
            self.set_config(config, cx);
        }
    }

    /// Applies a persisted config returned by an async save completion.
    /// Rejects equal-revision snapshots that could otherwise roll back a newer
    /// `models.toml` override loaded by the serialized reloader, triggering a
    /// serialized reload instead when the snapshots differ.
    pub(crate) fn apply_saved_config(&mut self, config: Config, cx: &mut Context<Self>) {
        if config.revision() > self.config.revision() {
            self.set_config(config, cx);
        } else if config.revision() == self.config.revision() && config != self.config {
            self.schedule_config_reload(cx);
        }
    }

    /// Schedules a serialized `Config::load_effective` without notifying
    /// observers until `set_config` actually applies a changed config.
    pub(crate) fn schedule_config_reload(&mut self, cx: &mut Context<Self>) {
        self.config_reload_gen = self.config_reload_gen.wrapping_add(1);
        if self.config_reload_in_flight {
            self.config_reload_again = true;
            return;
        }
        self.spawn_config_reload(cx);
    }

    /// Return the accepted config even if a newer save overtook the disk read.
    pub(crate) fn reload_config_checked(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<std::result::Result<Config, ConfigReloadError>> {
        let load = self.reload_disk_config(cx);
        cx.spawn(async move |this, cx| {
            load.await?;
            this.read_with(cx, |state, _| state.config.clone())
                .map_err(|_| ConfigReloadError::cancelled())
        })
    }

    /// The updater must honor a file replacement that resets the revision,
    /// even when the app cannot adopt that older config wholesale.
    pub(crate) fn reload_disk_config(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<std::result::Result<Config, ConfigReloadError>> {
        self.config_reload_gen = self.config_reload_gen.wrapping_add(1);
        let target_gen = self.config_reload_gen;
        let (tx, rx) = futures::channel::oneshot::channel();
        self.config_reload_waiters.push((target_gen, tx));
        if self.config_reload_in_flight {
            self.config_reload_again = true;
        } else {
            self.spawn_config_reload(cx);
        }
        cx.spawn(async move |_, _| {
            rx.await
                .unwrap_or_else(|_| Err(ConfigReloadError::cancelled()))
        })
    }

    fn spawn_config_reload(&mut self, cx: &mut Context<Self>) {
        self.config_reload_in_flight = true;
        self.config_reload_again = false;
        let started_gen = self.config_reload_gen;
        let started_revision = self.config.revision();
        let data_dir = self.paths.data_dir.clone();
        let load = self.cli.spawn(cx.background_executor(), async move {
            let exists = data_dir.join(broscribe_core::config::CONFIG_FILE).exists();
            Config::load_effective(&data_dir).map(|(config, _)| (config, exists))
        });
        cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |state, cx| {
                state.config_reload_in_flight = false;
                let mut ready = Vec::new();
                let mut remaining = Vec::new();
                for (waiter_gen, tx) in state.config_reload_waiters.drain(..) {
                    if waiter_gen <= started_gen {
                        ready.push(tx);
                    } else {
                        remaining.push((waiter_gen, tx));
                    }
                }
                state.config_reload_waiters = remaining;
                match result {
                    Ok((config, exists)) => {
                        let overtaken = state.config.revision() > started_revision
                            && state.config.revision() > config.revision();
                        state.apply_reloaded_config(config.clone(), exists, cx);
                        let config = if overtaken { &state.config } else { &config };
                        for tx in ready {
                            let _ = tx.send(Ok(config.clone()));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(code = error.code(), "reloading config");
                        let reload_err = ConfigReloadError::from_core(&error);
                        for tx in ready {
                            let _ = tx.send(Err(reload_err.clone()));
                        }
                    }
                }
                if state.config_reload_again || !state.config_reload_waiters.is_empty() {
                    state.spawn_config_reload(cx);
                }
            });
        })
        .detach();
    }

    /// Applies a persisted config without letting a late save/reload undo a newer one.
    pub fn set_config(&mut self, config: Config, cx: &mut Context<Self>) {
        if config.revision() < self.config.revision() || config == self.config {
            return;
        }
        let old_profile = self.config.profile.clone();
        let speaker_model_changed =
            self.config.profile.speaker_embedding != config.profile.speaker_embedding;
        let review_changed = self.config.review_min_speech_s() != config.review_min_speech_s()
            || self.config.identity_checks != config.identity_checks
            || speaker_model_changed
            || self
                .config
                .thresholds(&self.config.profile.speaker_embedding)
                != config.thresholds(&config.profile.speaker_embedding);
        let retention_changed = self.config.retention != config.retention;
        let language_changed = self.config.app.language != config.app.language;
        let hide_titles = self.config.notifications.show_meeting_title
            && !config.notifications.show_meeting_title;
        if self.config.providers != config.providers {
            self.providers_revision += 1;
            fn custom_entries(
                c: &Config,
            ) -> impl Iterator<Item = (&String, Option<&str>, Option<&str>)> {
                c.providers
                    .iter()
                    .filter(|(id, pc)| {
                        pc.custom && broscribe_core::config::is_custom_http_provider_id(id)
                    })
                    .map(|(id, pc)| (id, pc.name.as_deref(), pc.base_url.as_deref()))
            }
            if custom_entries(&self.config).ne(custom_entries(&config)) {
                self.provider_key_revision += 1;
            }
        }
        self.config = config;
        if hide_titles && let Some(host) = self.notifications() {
            host.update(cx, |host, cx| host.hide_meeting_titles(cx));
        }
        let new_profile = self.config.profile.clone();
        if old_profile != new_profile {
            self.model_catalog.update(cx, |catalog, cx| {
                catalog.reconcile_profile_change(&old_profile, &new_profile, cx);
            });
        }
        if old_profile.speech_profile_fingerprint() != new_profile.speech_profile_fingerprint() {
            self.model_downloads.update(cx, |downloads, cx| {
                downloads.reset_terminal_for_profile_change(cx);
            });
        }
        if crate::views::setup::models_step_completed(&self.config) {
            self.model_downloads.update(cx, |downloads, cx| {
                downloads.clear_completion_save_error(cx);
            });
        }
        if retention_changed {
            self.refresh_activity(cx);
        }
        if speaker_model_changed {
            let old_jobs = [
                broscribe_core::learning::profile_job_id(
                    &self.library,
                    &old_profile.speaker_embedding,
                ),
                broscribe_core::learning::job_id(&old_profile.speaker_embedding),
            ];
            if self.recheck_request.as_ref().is_none_or(|request| {
                request.source_meeting.is_some() || old_jobs.contains(&request.job_id)
            }) {
                self.recheck_request = None;
                self.recheck.value = Recheck::default();
                self.recheck.error = None;
            }
        }
        if language_changed || speaker_model_changed {
            // The recheck keeps dated meeting labels from the background read
            // and follows the active speaker embedding model.
            self.refresh_recheck(cx);
        }
        if review_changed {
            self.refresh_review_count(cx);
            if self.search.generation() > 0 {
                self.rerun_search_if_visible(cx);
            }
        }
        if (self.summary_receivers.read_for.as_ref()).is_some_and(|(providers, order)| {
            *providers != self.providers_revision || *order != self.config.profile.llm
        }) {
            self.read_summary_receivers(cx);
        }
        cx.notify();
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    /// Whether the saved settings, or the connected recording agent, name
    /// another folder than the open library, and why: a switch saved since
    /// launch (here or from a terminal), a launch on another library, or an
    /// agent running on another one. What is checked in [`Self::library`]
    /// then says nothing about the library the saved policy applies to,
    /// at the next normal launch or at the agent's next retention pass.
    /// The settings are resolved as a normal launch resolves
    /// `config.library` (unset is the platform default, made absolute), so
    /// the default folder named explicitly is the same library. The agent's
    /// folder is compared as it reported it ([`agent_runs_elsewhere`]), by
    /// the daemon client when its state arrives. With no agent connected,
    /// the next agent normally opens the folder the settings name (a launch
    /// override can make it open another one).
    pub fn settings_library_mismatch(&self) -> Option<OtherLibrary> {
        let open = absolute_dir(self.library.root());
        let named = |setting: Option<&Path>| {
            absolute_dir(setting.unwrap_or(&self.paths.default_library_dir))
        };
        if named(self.config.library.as_deref()) != open {
            return Some(if named(self.launch_library_setting.as_deref()) == open {
                OtherLibrary::SwitchPending
            } else if self
                .paths
                .library_from_env
                .as_deref()
                .is_some_and(|env| absolute_dir(env) == open)
            {
                OtherLibrary::LaunchEnv
            } else {
                OtherLibrary::LaunchFlag
            });
        }
        self.agent_library
            .elsewhere()
            .then_some(OtherLibrary::AgentElsewhere)
    }

    /// The agent half of [`Self::settings_library_mismatch`], for a check
    /// that runs later, off the UI thread: an atomic value the daemon
    /// client publishes, so reading it takes no lock (a retention save
    /// reads it under the config lock, which must stay the last lock
    /// taken).
    pub(crate) fn agent_library(&self) -> &crate::daemon::AgentLibraryFlag {
        &self.agent_library
    }

    /// Numbers Keep recordings choices, in Settings and in Setup alike: a
    /// choice takes the next number, and a save writes only while its
    /// number is still the newest (SET-01).
    pub(crate) fn retention_choices(&self) -> &Arc<AtomicU64> {
        &self.retention_choices
    }

    pub fn route(&self) -> &Route {
        &self.route
    }

    pub(crate) fn route_visit(&self) -> u64 {
        self.route_visit
    }

    pub fn search(&self) -> &MeetingSearch {
        &self.search
    }

    /// Whether searching by meaning sends the words to another computer.
    pub fn searches_remotely(&self) -> bool {
        use broscribe_core::provider_address::{loopback_host, parse_provider_address};
        self.config
            .provider(self.config.profile.text_embedding.trim())
            .filter(|provider| provider.is_consented())
            .and_then(|provider| parse_provider_address(provider.base_url.as_deref()?).ok())
            .is_some_and(|address| !loopback_host(address.host))
    }

    /// The user chose to search by keywords only. While on, no search leaves
    /// this computer, whatever the settings read here say about the model.
    pub fn keywords_only(&self, cx: &App) -> bool {
        crate::ui_state::keywords_only(cx)
    }

    /// Turning it off is left to the window, which first forgets every word
    /// typed so far: they may have been meant to stay on this computer.
    pub fn toggle_keywords_only(&mut self, cx: &mut Context<Self>) {
        if self.keywords_only(cx) {
            cx.emit(AppEvent::ForgetSearches);
        } else {
            self.set_keywords_only(true, cx);
        }
    }

    /// Searches read the choice as they start, so turned on, they run again.
    pub(crate) fn set_keywords_only(&mut self, on: bool, cx: &mut Context<Self>) {
        crate::ui_state::remember_keywords_only(on, cx);
        if !on {
            self.search.forget_earlier_results();
        } else if self.search.query().text.is_some() {
            self.rerun_search_if_visible(cx);
        }
        cx.notify();
    }

    /// Speakers waiting for review; `None` until first counted.
    pub fn review_count(&self) -> Option<usize> {
        if self.index_upgrade.blocks_review() {
            None
        } else {
            self.review.count
        }
    }

    /// Indexed meetings; `None` when the index is missing, upgrading or failing.
    pub fn meetings_count(&self) -> Option<usize> {
        if self.index_upgrade.blocks_review() {
            None
        } else {
            self.meetings.count
        }
    }

    pub(crate) fn review_count_error(&self) -> Option<&ReviewFailure> {
        match &self.index_upgrade {
            IndexUpgrade::Failed(error) => Some(error),
            _ => self.review.error.as_ref(),
        }
    }

    pub(crate) fn index_upgrade(&self) -> &IndexUpgrade {
        &self.index_upgrade
    }

    /// Bumped whenever meetings may have changed on disk; views showing
    /// meetings reload when it moves.
    pub fn meetings_revision(&self) -> u64 {
        self.meetings_revision
    }

    /// Bumped whenever people may have changed on disk.
    pub fn people_revision(&self) -> u64 {
        self.people_revision
    }

    pub fn jobs(&self) -> &JobsStatus {
        &self.jobs
    }

    pub(crate) fn job_meeting_title(&self, id: &MeetingId) -> Option<&str> {
        match self.job_meeting_titles.get(id)? {
            JobMeetingTitle::Loaded(title) => Some(title),
            JobMeetingTitle::Loading(_) => None,
        }
    }

    pub(crate) fn shown_job_failure(&self, include_daemon: bool) -> Option<&jobs::FailedJob> {
        let mut seen = HashSet::new();
        self.jobs.recent_failures.iter().rev().find(|job| {
            if job.source == JobSource::Daemon && !include_daemon {
                return false;
            }
            if !seen.insert(job.job_id.as_str()) {
                return false;
            }
            if job.untokened
                && self
                    .dismissed_failure_watermark
                    .get(&job.job_id)
                    .is_some_and(|&wm| job.seq <= wm)
            {
                return false;
            }
            job.failure_attempt
                .as_deref()
                .is_some_and(|attempt| !self.job_failure_dismissed(&job.job_id, attempt))
        })
    }

    pub(crate) fn job_failure_dismissed(&self, id: &str, attempt: &str) -> bool {
        self.dismissed_job_failures
            .get(id)
            .is_some_and(|dismissed| dismissed.contains(attempt))
    }

    pub(crate) fn has_dismissed_job_failure(&self, id: &str) -> bool {
        self.dismissed_job_failures
            .get(id)
            .is_some_and(|dismissed| !dismissed.is_empty())
    }

    pub(crate) fn dismissed_failures_revision(&self) -> u64 {
        self.dismissed_failures_revision
    }

    pub(crate) fn dismiss_job_failure(
        &mut self,
        id: String,
        attempt: String,
        cx: &mut Context<Self>,
    ) {
        if self.jobs.is_retired_failure_attempt(&id, &attempt) {
            return;
        }
        let inserted = self
            .dismissed_job_failures
            .entry(id.clone())
            .or_default()
            .insert(attempt);
        let latest = self.jobs.latest_failure_seq();
        let wm_entry = self.dismissed_failure_watermark.entry(id).or_insert(0);
        let wm_advanced = latest > *wm_entry;
        if wm_advanced {
            *wm_entry = latest;
        }
        if inserted || wm_advanced {
            self.dismissed_failures_revision = self.dismissed_failures_revision.wrapping_add(1);
            self.activity.update(cx, |feed, cx| {
                feed.invalidate_in_flight();
                cx.notify();
            });
            cx.notify();
        }
    }

    /// Discards any in-flight Activity queue snapshot and starts a fresh read.
    pub(crate) fn invalidate_activity_refresh(&self, cx: &mut App) {
        let library = self.library.clone();
        self.activity
            .update(cx, |feed, cx| feed.invalidate_and_refresh(&library, cx));
    }

    /// Case (a) untokened-only retry retirement: called strictly when zero
    /// durable tokens exist across all 4 live stores (`feed.queue`,
    /// `feed.pending_dismiss_attempt`, `feed.suppressed_failures`,
    /// `state.dismissed_job_failures`). Never touches `self.activity` or
    /// `retired_failure_attempts`.
    pub(crate) fn apply_case_a_untokened_retry(&mut self, job_id: &str) -> bool {
        if self.has_dismissed_job_failure(job_id) {
            return false;
        }
        let cutoff_seq = self.jobs.latest_failure_seq();
        let mut removed = Vec::new();
        self.jobs.recent_failures.retain(|f| {
            if f.job_id == job_id && f.untokened && f.seq <= cutoff_seq {
                removed.push((f.kind.clone(), f.message.clone(), f.meeting_id.clone()));
                false
            } else {
                true
            }
        });
        let changed = !removed.is_empty();
        for (kind, message, meeting_id) in removed {
            self.jobs
                .retire_untokened_failure(job_id, kind, message, meeting_id);
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    fn retire_superseded_failure_history(
        &mut self,
        job_id: &str,
        feed_suppressed: Option<&str>,
        cached_queue_attempt: Option<&str>,
        pending_dismiss_attempt: Option<&str>,
        keep_attempt: Option<&str>,
        max_retire_seq: Option<u64>,
        retire_untokened: bool,
    ) -> bool {
        let mut tokens_to_retire: Vec<String> = Vec::new();
        if let Some(dismissed) = self.dismissed_job_failures.get(job_id) {
            for tok in dismissed {
                if Some(tok.as_str()) != keep_attempt {
                    tokens_to_retire.push(tok.clone());
                }
            }
        }
        for tok in [
            feed_suppressed,
            cached_queue_attempt,
            pending_dismiss_attempt,
        ]
        .into_iter()
        .flatten()
        {
            if Some(tok) != keep_attempt {
                tokens_to_retire.push(tok.to_owned());
            }
        }
        for tok in tokens_to_retire {
            self.jobs.retire_failure_attempt(job_id, &tok);
        }
        let mut retired_tokens: Vec<String> = Vec::new();
        let mut retired_untokened: Vec<(Option<String>, Option<String>, Option<MeetingId>)> =
            Vec::new();
        let before = self.jobs.recent_failures.len();
        self.jobs.recent_failures.retain(|f| {
            if f.job_id != job_id {
                return true;
            }
            if max_retire_seq.is_some_and(|max| f.seq > max) {
                return true;
            }
            if f.failure_attempt.as_deref() == keep_attempt && keep_attempt.is_some() {
                return true;
            }
            if f.untokened {
                if retire_untokened {
                    retired_untokened.push((
                        f.kind.clone(),
                        f.message.clone(),
                        f.meeting_id.clone(),
                    ));
                }
            } else if let Some(att) = f.failure_attempt.as_ref() {
                retired_tokens.push(att.clone());
            }
            false
        });
        for tok in retired_tokens {
            self.jobs.retire_failure_attempt(job_id, &tok);
        }
        for (kind, message, meeting_id) in retired_untokened {
            self.jobs
                .retire_untokened_failure(job_id, kind, message, meeting_id);
        }
        self.jobs.recent_failures.len() != before
    }

    fn retire_and_clear_dismissed(
        &mut self,
        job_id: &str,
        feed_sup: Option<&str>,
        cached_q: Option<&str>,
        pending_dis: Option<&str>,
        read_start_seq: u64,
    ) -> bool {
        let mut changed = self.retire_superseded_failure_history(
            job_id,
            feed_sup,
            cached_q,
            pending_dis,
            None,
            Some(read_start_seq),
            true,
        );
        if self.dismissed_job_failures.remove(job_id).is_some() {
            self.dismissed_failures_revision = self.dismissed_failures_revision.wrapping_add(1);
            changed = true;
        }
        if self.dismissed_failure_watermark.remove(job_id).is_some() {
            changed = true;
        }
        changed
    }

    /// Case (b) disk-authoritative queue snapshot reconciliation.
    /// Mutates ONLY `AppState` fields (never calls `cx.notify()`, never touches
    /// `self.activity`); returns whether visible state changed so the caller
    /// notifies after updating `ActivityFeed`.
    pub(crate) fn reconcile_queue_snapshot(
        &mut self,
        snapshot: &broscribe_core::activity::ActivitySnapshot,
        prior_queue_failed: &HashMap<String, Option<String>>,
        pending_dismiss_attempts: &HashMap<String, String>,
        prior_suppressed: &HashMap<String, Option<String>>,
        read_start_seq: u64,
    ) -> bool {
        use broscribe_core::activity::ActivityState;

        if snapshot.queue_unreadable {
            return false;
        }
        let items_by_id: HashMap<&str, &broscribe_core::activity::ActivityItem> = snapshot
            .items
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        let mut candidates: HashSet<String> = HashSet::new();
        candidates.extend(prior_queue_failed.keys().cloned());
        candidates.extend(pending_dismiss_attempts.keys().cloned());
        candidates.extend(prior_suppressed.keys().cloned());
        candidates.extend(self.dismissed_job_failures.keys().cloned());
        candidates.extend(self.jobs.recent_failures.iter().map(|f| f.job_id.clone()));
        candidates.extend(
            snapshot
                .items
                .iter()
                .filter(|item| item.state == ActivityState::Failed)
                .map(|item| item.id.clone()),
        );
        candidates.extend(snapshot.suppressed_failures.keys().cloned());

        let mut changed = false;
        for job_id in candidates {
            if snapshot.unreadable_job_ids.contains(&job_id) {
                continue;
            }
            let feed_sup = prior_suppressed.get(&job_id).and_then(|o| o.as_deref());
            let cached_q = prior_queue_failed.get(&job_id).and_then(|o| o.as_deref());
            let pending_dis = pending_dismiss_attempts.get(&job_id).map(String::as_str);

            if let Some(item) = items_by_id.get(job_id.as_str()) {
                // Branch 1: `snapshot.items` explicitly contains `job_id`.
                if item.state != ActivityState::Failed {
                    changed |= self.retire_and_clear_dismissed(
                        &job_id,
                        feed_sup,
                        cached_q,
                        pending_dis,
                        read_start_seq,
                    );
                } else {
                    self.jobs.clear_retired_untokened(&job_id);
                    let new_attempt = item.failure_attempt.as_deref();
                    let snap_sup_same = |tok: &str| {
                        snapshot
                            .suppressed_failures
                            .get(&job_id)
                            .and_then(|o| o.as_deref())
                            == Some(tok)
                    };
                    let has_superseded =
                        self.dismissed_job_failures.get(&job_id).is_some_and(|set| {
                            set.iter()
                                .any(|t| Some(t.as_str()) != new_attempt && !snap_sup_same(t))
                        }) || feed_sup.is_some_and(|t| Some(t) != new_attempt && !snap_sup_same(t))
                            || cached_q
                                .is_some_and(|t| Some(t) != new_attempt && !snap_sup_same(t))
                            || pending_dis
                                .is_some_and(|t| Some(t) != new_attempt && !snap_sup_same(t))
                            || self.jobs.recent_failures.iter().any(|f| {
                                f.job_id == job_id
                                    && f.seq <= read_start_seq
                                    && !f.untokened
                                    && f.failure_attempt.as_deref() != new_attempt
                            });
                    if has_superseded {
                        changed |= self.retire_superseded_failure_history(
                            &job_id,
                            feed_sup,
                            cached_q,
                            pending_dis,
                            new_attempt,
                            Some(read_start_seq),
                            false,
                        );
                        if let Some(dismissed) = self.dismissed_job_failures.get_mut(&job_id) {
                            let before = dismissed.len();
                            dismissed.retain(|t| Some(t.as_str()) == new_attempt);
                            if dismissed.len() != before {
                                self.dismissed_failures_revision =
                                    self.dismissed_failures_revision.wrapping_add(1);
                                changed = true;
                            }
                            if dismissed.is_empty() {
                                self.dismissed_job_failures.remove(&job_id);
                            }
                        }
                        if !new_attempt.is_some_and(|att| self.job_failure_dismissed(&job_id, att))
                            && self.dismissed_failure_watermark.remove(&job_id).is_some()
                        {
                            changed = true;
                        }
                    }
                }
            } else if let Some(sup_opt) = snapshot.suppressed_failures.get(&job_id) {
                // Branch 2: `snapshot.suppressed_failures` explicitly contains `job_id`.
                if let Some(sup_tok) = sup_opt.as_deref() {
                    if !self.jobs.is_retired_failure_attempt(&job_id, sup_tok) {
                        let has_older = self
                            .dismissed_job_failures
                            .get(&job_id)
                            .is_some_and(|set| set.iter().any(|t| t != sup_tok))
                            || feed_sup.is_some_and(|t| t != sup_tok)
                            || cached_q.is_some_and(|t| t != sup_tok)
                            || pending_dis.is_some_and(|t| t != sup_tok)
                            || self.jobs.recent_failures.iter().any(|f| {
                                f.job_id == job_id
                                    && f.seq <= read_start_seq
                                    && (f.untokened
                                        || f.failure_attempt.as_deref() != Some(sup_tok))
                            });
                        if has_older {
                            changed |= self.retire_superseded_failure_history(
                                &job_id,
                                feed_sup,
                                cached_q,
                                pending_dis,
                                Some(sup_tok),
                                Some(read_start_seq),
                                true,
                            );
                        }
                        if let Some(dismissed) = self.dismissed_job_failures.get_mut(&job_id) {
                            let before = dismissed.len();
                            dismissed.retain(|t| t == sup_tok);
                            if dismissed.len() != before {
                                self.dismissed_failures_revision =
                                    self.dismissed_failures_revision.wrapping_add(1);
                                changed = true;
                            }
                            if dismissed.is_empty() {
                                self.dismissed_job_failures.remove(&job_id);
                            }
                        }
                        let latest = self.jobs.latest_failure_seq();
                        let wm = self.dismissed_failure_watermark.entry(job_id).or_insert(0);
                        if latest > *wm {
                            *wm = latest;
                            changed = true;
                        }
                    }
                } else {
                    let latest = self.jobs.latest_failure_seq();
                    let wm = self.dismissed_failure_watermark.entry(job_id).or_insert(0);
                    if latest > *wm {
                        *wm = latest;
                        changed = true;
                    }
                }
            } else {
                // Branch 3: `job_id` is absent from both `snapshot.items` and
                // `snapshot.suppressed_failures` in a readable queue snapshot
                // (e.g. a superseded provisional draft deleted by
                // `remove_superseded_provisional` or a pruned dismissed job).
                // Clear failure history bounded by `read_start_seq` only when
                // we have positive evidence the job existed on disk before or
                // is a `RECORD_PROVISIONAL_KIND` failure (whose folder lives in
                // `.queue` until removed).
                let disappeared_from_disk = prior_suppressed.contains_key(&job_id)
                    || prior_queue_failed.contains_key(&job_id)
                    || self.jobs.recent_failures.iter().any(|f| {
                        f.job_id == job_id
                            && f.seq <= read_start_seq
                            && f.kind.as_deref()
                                == Some(broscribe_core::queue::RECORD_PROVISIONAL_KIND)
                    });
                if disappeared_from_disk {
                    changed |= self.retire_and_clear_dismissed(
                        &job_id,
                        feed_sup,
                        cached_q,
                        pending_dis,
                        read_start_seq,
                    );
                }
            }
        }
        changed
    }

    pub(crate) fn model_display_name(&self, model_id: &str) -> Option<&str> {
        self.model_display_names
            .names
            .get(model_id)
            .map(String::as_str)
    }

    pub(crate) fn model_display_names_revision(&self) -> u64 {
        self.model_display_names.revision
    }

    #[cfg(test)]
    pub(crate) fn jobs_mut(&mut self) -> &mut crate::jobs::JobsStatus {
        &mut self.jobs
    }

    #[cfg(test)]
    pub(crate) fn set_model_display_name_for_tests(
        &mut self,
        model_id: &str,
        display_name: &str,
        cx: &mut Context<Self>,
    ) {
        self.model_display_names
            .names
            .insert(model_id.to_owned(), display_name.to_owned());
        self.model_display_names.revision = self.model_display_names.revision.wrapping_add(1);
        cx.notify();
    }

    pub(crate) fn ensure_model_display_name(&mut self, model_id: &str, cx: &mut Context<Self>) {
        if !self.model_display_names.stale
            && (self.model_display_names.names.contains_key(model_id)
                || self.model_display_names.failed.contains(model_id))
        {
            return;
        }
        let (loaded, loading, found_name, has_error) = {
            let catalog = self.model_catalog.read(cx);
            let found = catalog
                .list()
                .rows
                .iter()
                .find(|row| row.id == model_id)
                .and_then(|row| row.display_name.as_deref())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            (
                catalog.loaded(),
                catalog.loading(),
                found,
                catalog.error().is_some(),
            )
        };
        if !self.model_display_names.stale && loaded && !loading {
            if let Some(name) = found_name {
                let prev = self
                    .model_display_names
                    .names
                    .insert(model_id.to_owned(), name.clone());
                if prev.as_deref() != Some(name.as_str()) {
                    self.model_display_names.revision =
                        self.model_display_names.revision.wrapping_add(1);
                    cx.notify();
                }
            } else if !has_error || !self.model_display_names.names.contains_key(model_id) {
                self.model_display_names.record_failed(model_id.to_owned());
            }
            return;
        }
        let first_pending = self.model_display_names.pending_ids.is_empty();
        self.model_display_names
            .pending_ids
            .insert(model_id.to_owned());
        // All pending names share the same list, including during progress updates.
        if !first_pending {
            return;
        }
        if self.model_display_names.stale {
            self.model_catalog.update(cx, |catalog, cx| {
                if !catalog.loading() {
                    catalog.refresh(cx);
                } else {
                    catalog.schedule_refresh(cx);
                }
            });
        } else {
            self.model_catalog
                .update(cx, |catalog, cx| catalog.ensure_loaded(cx));
        }
    }

    pub(crate) fn invalidate_model_display_names(&mut self) {
        self.model_display_names.invalidate();
    }

    /// Clears daemon-sourced active jobs and recent failures (e.g. on
    /// disconnect or daemon library change) while preserving local-worker state
    /// and retired-attempt history.
    pub fn daemon_disconnected(&mut self, cx: &mut Context<Self>) {
        if self.jobs.clear_daemon_all() {
            cx.notify();
        }
    }

    /// Clears daemon-sourced active jobs (e.g. on `Event::Lagged` or a state
    /// snapshot reporting `jobs.running == None`) while preserving local-worker
    /// jobs and failure history.
    pub fn daemon_clear_active(&mut self, cx: &mut Context<Self>) {
        if self.jobs.clear_daemon_active() {
            cx.notify();
        }
    }

    pub(crate) fn clear_playback_job_failure(&mut self, job: &JobId) {
        self.jobs.recent_failures.retain(|failure| {
            failure.job_id != job.as_str()
                || failure.kind.as_deref() != Some(broscribe_core::queue::PLAYBACK_KIND)
        });
    }

    fn resolve_job_meetings(&mut self, cx: &mut Context<Self>) {
        let ids: std::collections::HashSet<_> = self
            .jobs
            .active
            .iter()
            .filter_map(|job| job.meeting_id.clone())
            .chain(
                self.jobs
                    .recent_failures
                    .iter()
                    .filter_map(|job| job.meeting_id.clone()),
            )
            .collect();
        self.job_meeting_titles.retain(|id, _| ids.contains(id));
        let missing: Vec<_> = ids
            .into_iter()
            .filter(|id| !self.job_meeting_titles.contains_key(id))
            .collect();
        if missing.is_empty() {
            return;
        }
        self.job_title_batch = self.job_title_batch.wrapping_add(1);
        let batch = self.job_title_batch;
        self.job_meeting_titles.extend(
            missing
                .iter()
                .map(|id| (id.clone(), JobMeetingTitle::Loading(batch))),
        );
        let library = self.library.clone();
        let task = self.cli.spawn(cx.background_executor(), async move {
            let lookup = library.meeting_lookup_tolerant().ok();
            missing
                .into_iter()
                .map(|id| {
                    // A loaded, untitled meeting is distinct from a missing one.
                    let title = lookup
                        .as_ref()
                        .and_then(|lookup| lookup.load_without_segments(&id).ok())
                        .map(|meeting| meeting.title.unwrap_or_default());
                    (id, title)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let titles = task.await;
            let _ = this.update(cx, |state, cx| {
                for (id, title) in titles {
                    // A rename or a new job may already have scheduled a fresh read.
                    let entry = state.job_meeting_titles.get(&id);
                    if !matches!(entry, Some(JobMeetingTitle::Loading(current)) if *current == batch) {
                        continue;
                    }
                    if let Some(title) = title {
                        state
                            .job_meeting_titles
                            .insert(id, JobMeetingTitle::Loaded(title));
                        cx.notify();
                    } else {
                        // Failed reads should be retried on the next resolution.
                        state.job_meeting_titles.remove(&id);
                    }
                }
            });
        })
        .detach();
    }

    pub fn cli(&self) -> &CliRunner {
        &self.cli
    }

    /// The background speaker recheck as last read; refreshed when its job
    /// or the queue changes.
    pub fn recheck(&self) -> &Recheck {
        &self.recheck.value
    }

    pub fn recheck_error_in(&self, locale: crate::i18n::Locale) -> Option<String> {
        self.recheck
            .error
            .as_ref()
            .map(|error| error.words_in(locale))
    }

    /// The newest recheck requested from this app (its generation and the
    /// meeting named in).
    pub fn recheck_request(&self) -> Option<&LearningRequest> {
        self.recheck_request.as_ref()
    }

    /// The running recheck's own progress text (counts), when its worker
    /// reported one.
    pub fn recheck_progress(&self) -> Option<&str> {
        let id = self.recheck.value.status.as_ref()?.job_id.as_str();
        self.jobs
            .active
            .iter()
            .find(|j| j.kind.as_deref() == Some(REIDENTIFY_KIND) && j.job_id == id)
            .and_then(|j| j.message.as_deref())
    }

    /// A naming or forget written here requested the speaker recheck: keep
    /// the newest request, start the worker and read the job now.
    pub fn recheck_requested(&mut self, request: LearningRequest, cx: &mut Context<Self>) {
        let newer = self
            .recheck_request
            .as_ref()
            .is_none_or(|old| old.job_id != request.job_id || old.generation <= request.generation);
        if newer {
            self.recheck_request = Some(request);
        }
        self.kick_jobs(cx);
        self.refresh_recheck(cx);
    }

    /// Reads the active embedding model's recheck, or the job explicitly
    /// requested by a forget of evidence from an earlier model. Only the
    /// newest background read applies.
    pub fn refresh_recheck(&mut self, cx: &mut Context<Self>) {
        let locale = crate::i18n::resolve_app_language(&self.config.app.language, cx);
        self.recheck.generation += 1;
        let generation = self.recheck.generation;
        let lib = self.library.clone();
        let model = self.config.profile.speaker_embedding.clone();
        let current_jobs = [
            broscribe_core::learning::profile_job_id(&lib, &model),
            broscribe_core::learning::job_id(&model),
        ];
        let other_model_job = self
            .recheck_request
            .as_ref()
            .filter(|request| {
                request.source_meeting.is_none() && !current_jobs.contains(&request.job_id)
            })
            .map(|request| request.job_id.clone());
        let task = cx.background_executor().spawn(async move {
            let model = if let Some(id) = other_model_job
                && let Some(queue) = broscribe_core::queue::Queue::open_existing(lib.root())?
            {
                let job = queue.get(&id)?;
                broscribe_core::learning::ReidentifyInput::of(&job)
                    .map_or(model, |input| input.model)
            } else {
                model
            };
            read_recheck_in(locale, &lib, &model)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |state, cx| {
                if generation != state.recheck.generation {
                    return;
                }
                match result {
                    Ok(value) => {
                        state.recheck.value = value;
                        state.recheck.error = None;
                    }
                    Err(e) => {
                        tracing::warn!("reading the speaker recheck: {}", e.code());
                        state.recheck.error = Some(ReviewFailure::read(&e));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The recheck committed meeting writes (a progress or final event of
    /// its job): views showing meetings reload, the review count and the
    /// recheck's counts are read again.
    fn recheck_committed(&mut self, cx: &mut Context<Self>) {
        self.meetings_revision += 1;
        self.rerun_search_if_visible(cx);
        self.refresh_review_count(cx);
        self.refresh_meetings_count(cx);
        self.refresh_recheck(cx);
    }

    /// The complete provider catalog, including providers that are now off.
    pub(crate) fn generation_providers(&mut self, cx: &App) -> ProviderLookup {
        if let Some((cached, list)) = &self.generation_providers
            && *cached == self.providers_revision
        {
            return list.clone();
        }
        let list = list_providers(self, cx);
        self.generation_providers = Some((self.providers_revision, list.clone()));
        list
    }

    /// A rejected confirmation invalidates even a successful provider lookup.
    pub(crate) fn invalidate_generation_providers(&mut self) {
        self.generation_providers = None;
    }

    pub(crate) fn retry_generation_providers(&mut self) {
        if self
            .generation_providers
            .as_ref()
            .is_some_and(|(_, lookup)| lookup.peek().is_some_and(std::result::Result::is_err))
        {
            self.generation_providers = None;
        }
    }

    /// Reads again who receives automatic summaries, for every page that
    /// names them. The last answer stays until the new one is there.
    pub(crate) fn read_summary_receivers(&mut self, cx: &mut Context<Self>) {
        self.summary_receivers.read_for =
            Some((self.providers_revision, self.config.profile.llm.clone()));
        if !(self.config.providers.values()).any(|p| p.is_consented()) {
            self.summary_receivers.reading = None;
            self.answer_summary_receivers(Ok(None), cx);
            return;
        }
        let read = read_summary_receivers(self, cx);
        self.summary_receivers.reading = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let _ = this.update(cx, |this, cx| this.answer_summary_receivers(answer, cx));
        }));
    }

    pub(crate) fn answer_summary_receivers(
        &mut self,
        answer: ReceiversAnswer,
        cx: &mut Context<Self>,
    ) {
        self.summary_receivers.last = Some(answer);
        cx.notify();
    }

    /// The same for a page that only names them: once, since later changes of
    /// the settings and the registry read them again.
    pub(crate) fn ask_summary_receivers(&mut self, cx: &mut Context<Self>) {
        if self.summary_receivers.read_for.is_none() {
            self.read_summary_receivers(cx);
        }
    }

    /// The last answer, `None` before the first.
    pub(crate) fn known_summary_receivers(&self) -> Option<&ReceiversAnswer> {
        self.summary_receivers.last.as_ref()
    }

    /// Their names for a note, or "your AI provider" while none is known.
    pub(crate) fn summary_receiver_names(&self, locale: i18n::Locale) -> String {
        match self.known_summary_receivers() {
            Some(Ok(Some(receivers))) => receivers.names.clone(),
            _ => i18n::t_in(locale, i18n::Key::SettingsSummariesYourProvider).to_owned(),
        }
    }

    /// Whether recorded meetings are summarized on their own: approved, and
    /// for the providers that receive them now. While nobody can say who
    /// those are, whether they are approved at all.
    pub(crate) fn summarizes_recorded_meetings(&self) -> bool {
        (self.config.recorded_approval()).is_some_and(|(_, approved)| {
            match self.known_summary_receivers() {
                Some(Ok(now)) => now.as_ref().is_some_and(|now| now.recipients == approved),
                _ => true,
            }
        })
    }

    pub(crate) fn provider_name(&self, id: &str) -> Option<&str> {
        self.generation_providers
            .as_ref()?
            .1
            .peek()?
            .as_ref()
            .ok()?
            .iter()
            .find(|row| row.id == id)
            .filter(|row| row.name != row.id)
            .map(|row| row.name.as_str())
    }

    pub(crate) fn providers_revision(&self) -> u64 {
        self.providers_revision
    }

    /// The cached model list of a provider under one config.
    pub fn model_list(&self, key: &ModelCacheKey) -> Option<&ModelList> {
        self.model_lists.get(key)
    }

    pub fn cache_model_list(
        &mut self,
        key: ModelCacheKey,
        list: ModelList,
        cx: &mut Context<Self>,
    ) {
        if self.model_lists.insert(key, list) {
            cx.notify();
        }
    }

    pub fn forget_model_list(&mut self, key: &ModelCacheKey) {
        self.model_lists.remove(key);
    }

    pub fn model_list_revision(&self, provider: &str) -> u64 {
        self.model_lists.revision(provider)
    }

    pub fn model_list_cache_revision(&self, provider: &str) -> u64 {
        self.model_lists.cache_revision(provider)
    }

    pub fn provider_key_revision(&self) -> u64 {
        self.provider_key_revision
    }

    pub fn invalidate_model_lists_for_provider_if(
        &mut self,
        provider: &str,
        bump_key_revision: bool,
        cx: &mut Context<Self>,
    ) -> u64 {
        let rev = self.model_lists.invalidate_provider(provider);
        if bump_key_revision {
            self.provider_key_revision += 1;
        }
        cx.notify();
        rev
    }

    pub fn try_begin_provider_write(&mut self, provider: &str, cx: &mut Context<Self>) -> bool {
        if self.provider_writes.insert(provider.to_owned()) {
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn end_provider_write(&mut self, provider: &str, cx: &mut Context<Self>) {
        if self.provider_writes.remove(provider) {
            cx.notify();
        }
    }

    pub fn is_provider_writing(&self, provider: &str) -> bool {
        self.provider_writes.contains(provider)
    }

    pub fn writing_providers(&self) -> &BTreeSet<String> {
        &self.provider_writes
    }

    /// Every person's voice samples for the active speaker-embedding model,
    /// read on the background executor once per (people revision, model):
    /// pickers open at the same time share one load. A failed load is
    /// started again by the next caller.
    pub fn people_samples(&mut self, cx: &mut Context<Self>) -> PeopleSamplesLoad {
        let key = (
            self.people_revision,
            self.config.profile.speaker_embedding.clone(),
        );
        if let Some(cache) = &self.samples
            && cache.key == key
            && !matches!(cache.load.peek(), Some(Err(_)))
        {
            return cache.load.clone();
        }
        let lib = self.library.clone();
        let model = key.1.clone();
        let load = cx
            .background_executor()
            .spawn(async move {
                // The error's code only: its text can name a person's
                // folder, and nothing shows it.
                ops::load_person_samples(&lib, &model)
                    .map(Arc::new)
                    .map_err(|e| e.code().to_owned())
            })
            .shared();
        self.samples = Some(SamplesCache {
            key,
            load: load.clone(),
        });
        load
    }

    pub fn attach_daemon(
        &mut self,
        daemon: Entity<crate::daemon::DaemonClient>,
        cx: &mut Context<Self>,
    ) {
        // The open library is fixed for the app's life: the client compares
        // each library the agent reports with it as the state arrives.
        let open = absolute_dir(self.library.root());
        self.agent_library = daemon.update(cx, |daemon, _| {
            daemon.compare_agent_library_with(open);
            daemon.agent_library().clone()
        });
        self.activity.update(cx, |activity, cx| {
            activity.observe_daemon(&daemon, self.library.clone(), cx);
        });
        let daemon_sub = cx.subscribe(
            &daemon,
            |state, _, event: &crate::daemon::DaemonEvent, cx| {
                if matches!(event, crate::daemon::DaemonEvent::Received(_))
                    && (state.local_jobs_allowed
                        || state.deferred_wakeup.is_some()
                        || state.worker.has_pending_starts()
                        || matches!(state.jobs.worker, WorkerState::Restarting { .. }))
                {
                    state.set_local_jobs_allowed(false, cx);
                }
            },
        );
        self.daemon = Some(daemon);
        self._daemon_sub = Some(daemon_sub);
        // Installation is checked asynchronously. Fail closed until known.
        self.local_jobs_allowed = false;
        self.deferred_wakeup = None;
        self.worker.clear_pending_starts();
        cx.emit(AppEvent::DaemonAttached);
    }

    pub fn attach_dictation(&mut self, dictation: Entity<crate::dictation::DictationController>) {
        self.dictation = Some(dictation);
    }

    /// The desktop dictation controller, when this app runs one.
    pub fn dictation(&self) -> Option<&Entity<crate::dictation::DictationController>> {
        self.dictation.as_ref()
    }

    pub fn attach_agent_starter(&mut self, agent: &Entity<crate::launch::AgentStarter>) {
        self.agent_starter = Some(agent.downgrade());
    }

    pub(crate) fn agent_starter(&self) -> Option<Entity<crate::launch::AgentStarter>> {
        self.agent_starter.as_ref()?.upgrade()
    }

    pub fn attach_notifications(&mut self, host: &Entity<crate::notify::NotificationHost>) {
        self.notifications = Some(host.downgrade());
    }

    pub(crate) fn notifications(&self) -> Option<Entity<crate::notify::NotificationHost>> {
        self.notifications
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
    }

    pub fn daemon(&self) -> Option<&Entity<crate::daemon::DaemonClient>> {
        self.daemon.as_ref()
    }

    fn daemon_connected(&self, cx: &App) -> bool {
        self.daemon
            .as_ref()
            .is_some_and(|daemon| daemon.read(cx).connected)
    }

    fn can_run_local_worker(&self, cx: &App) -> bool {
        self.local_jobs_allowed && !self.daemon_connected(cx)
    }

    #[cfg(test)]
    pub(crate) fn local_jobs_allowed(&self) -> bool {
        self.local_jobs_allowed
    }

    pub fn set_local_jobs_allowed(&mut self, allowed: bool, cx: &mut Context<Self>) {
        let allowed = allowed && !self.daemon_connected(cx);
        self.local_jobs_allowed = allowed;
        if allowed {
            self.process_jobs(cx);
        } else {
            // The agent owns (or is taking over) the queue now.
            self.deferred_wakeup = None;
            self.worker.clear_pending_starts();
            if matches!(self.jobs.worker, WorkerState::Restarting { .. }) {
                self.jobs.worker = WorkerState::Idle;
                cx.notify();
            }
        }
    }

    /// Applies one job event of the agent (a `JobProgress`, or the running
    /// job a state snapshot repeats). Observers are notified, and watched
    /// generations read again, only when the jobs status it shows changed.
    pub fn daemon_progress(
        &mut self,
        progress: &broscribe_ipc::JobProgress,
        cx: &mut Context<Self>,
    ) {
        use crate::jobs::{ProgressEvent, ProgressEventKind};
        let is_failed = matches!(progress.phase.as_str(), "failed" | "crashed" | "gave_up");
        let outcome = if progress.phase == "waiting" {
            if self.jobs.left_waiting(&progress.job_id, JobSource::Daemon) {
                ApplyOutcome::Changed
            } else {
                ApplyOutcome::Ignored
            }
        } else {
            let event = match progress.phase.as_str() {
                "started" => ProgressEventKind::JobStarted,
                "done" => ProgressEventKind::JobDone,
                "failed" | "crashed" | "gave_up" => ProgressEventKind::JobFailed,
                _ => ProgressEventKind::Progress,
            };
            self.jobs.apply(
                ProgressEvent {
                    event,
                    job_id: Some(progress.job_id.clone()),
                    kind: Some(progress.kind.clone()),
                    meeting_id: progress
                        .meeting_id
                        .clone()
                        .or_else(|| self.generation.meeting_for(&progress.job_id).cloned()),
                    fraction: progress.fraction,
                    failure_attempt: progress.failure_attempt.clone(),
                    message: progress.message.clone(),
                    retention_stop: progress.retention_stop.clone(),
                },
                JobSource::Daemon,
            )
        };
        // State snapshots repeat the running job's last event: only a new
        // one means another committed write.
        let seen = (
            progress.job_id.clone(),
            progress.phase.clone(),
            progress.message.clone(),
            progress.fraction.map(f64::to_bits),
        );
        if progress.kind == REIDENTIFY_KIND
            && progress.phase != "started"
            && self.recheck.seen_event.as_ref() != Some(&seen)
        {
            self.recheck.seen_event = Some(seen);
            self.recheck_committed(cx);
        }
        match outcome {
            ApplyOutcome::Changed => {
                if is_failed {
                    self.invalidate_activity_refresh(cx);
                } else {
                    self.refresh_activity(cx);
                }
                self.resolve_job_meetings(cx);
                self.check_generations(cx);
                cx.notify();
            }
            // The percent shown is the stored one: look again.
            ApplyOutcome::ProgressOnly => self.refresh_activity_queue_records(cx),
            ApplyOutcome::ReconcileOnly => {
                self.refresh_activity(cx);
            }
            ApplyOutcome::Ignored => {}
        }
    }

    // ---- generations the user started ----

    /// Where finished generations are announced (the app wires
    /// [`crate::notify::NotificationHost::generation_sink`]).
    pub fn set_generation_sink(&mut self, sink: NotificationSink) {
        self.generation.set_sink(sink);
    }

    pub fn generations(&self) -> &GenerationWatcher {
        &self.generation
    }

    /// Remembers a generation job the user started, so its end is announced
    /// even after its meeting view is gone.
    #[cfg(test)]
    pub(crate) fn watch_generation(
        &mut self,
        job: JobId,
        watched: WatchedJob,
        cx: &mut Context<Self>,
    ) {
        self.generation.watch(job, watched);
        self.check_generations(cx);
    }

    /// Queues a generation the user asked for (`enrich --queue` or
    /// `templates run --queue`, `stdin` holding per-run instructions) in a
    /// task the app owns: the job is watched as soon as the CLI answers,
    /// whether or not the meeting view that asked still exists. The answer
    /// (the job, or why it was refused) arrives on the returned channel; a
    /// dropped receiver changes nothing.
    pub fn submit_generation(
        &mut self,
        args: Vec<OsString>,
        stdin: Option<Vec<u8>>,
        mut watched: WatchedJob,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<std::result::Result<GenerationSubmission, CliError>> {
        let expected_job = watched.target.job_id(&watched.meeting_id);
        let run_id = self.generation.reserve(expected_job.clone());
        watched.failures_before = self
            .jobs
            .recent_failures
            .iter()
            .filter(|failure| failure.job_id == expected_job.as_str())
            .count();
        let run = match stdin {
            Some(stdin) => {
                self.cli
                    .run_with_stdin(args, ChildKind::Command, stdin, cx.background_executor())
            }
            None => self.run_cli(args, ChildKind::Command, cx),
        };
        let (tx, rx) = oneshot::channel();
        cx.spawn(async move |this, cx| {
            let result = run.await.and_then(|value| {
                let bad_output = || {
                    CliError::new(
                        "bad_output",
                        "the CLI did not return the generation job and its baseline",
                    )
                };
                let job = value["job_id"]
                    .as_str()
                    .and_then(|id| JobId::parse(id).ok())
                    .filter(|job| job == &expected_job)
                    .ok_or_else(bad_output)?;
                // Read by the CLI under the same write lock as the enqueue:
                // another generation cannot publish between these two steps.
                let baseline =
                    serde_json::from_value(value.get("baseline").cloned().ok_or_else(bad_output)?)
                        .map_err(|_| bad_output())?;
                Ok(GenerationSubmission {
                    generation_run: value["run"].as_str().map(str::to_owned),
                    job_id: job,
                    run_id,
                    baseline,
                    failures_before: watched.failures_before,
                })
            });
            this.update(cx, |state, cx| match &result {
                Ok(receipt) => {
                    watched.baseline = receipt.baseline;
                    watched.generation_run.clone_from(&receipt.generation_run);
                    if state
                        .generation
                        .accept(receipt.job_id.clone(), run_id, watched)
                    {
                        state.check_generations(cx);
                    }
                    state.kick_jobs(cx);
                }
                Err(_) => state.generation.cancel_submission(run_id),
            })
            .ok();
            tx.send(result).ok();
        })
        .detach();
        rx
    }

    /// A meeting view was mounted in `window`; returns the token
    /// [`Self::meeting_view_hidden`] takes when it is dropped.
    pub fn meeting_view_shown(&mut self, id: MeetingId, window: AnyWindowHandle) -> u64 {
        self.shown_token += 1;
        let token = self.shown_token;
        self.shown_meetings.push(ShownMeeting {
            token,
            id,
            window,
            covered_by_settings: false,
        });
        token
    }

    pub(crate) fn meeting_view_active(&self, token: u64) -> bool {
        self.shown_meetings.iter().any(|shown| shown.token == token)
    }

    pub(crate) fn meeting_view_hidden(&mut self, token: u64, place: Option<MeetingPlace>) {
        // Deletion retires the token before navigation can release the view.
        // A late release must never put the deleted meeting back in history.
        if let Some(ix) = self
            .shown_meetings
            .iter()
            .position(|shown| shown.token == token)
        {
            let shown = self.shown_meetings.remove(ix);
            if let Some(place) = place {
                self.remember_meeting_place(shown.id, place);
            }
        }
    }

    pub(crate) fn meeting_deleted(
        &mut self,
        id: MeetingId,
        title: Option<&str>,
        cleanup: u64,
        report: &serde_json::Value,
        save_failed: bool,
        cx: &mut Context<Self>,
    ) {
        self.meeting_places.retain(|(meeting, _)| meeting != &id);
        self.line_drafts.retain(|(meeting, _)| meeting != &id);
        self.shown_meetings.retain(|shown| shown.id != id);
        let receipt = Rc::new(MeetingDeletion {
            title: title.filter(|t| !t.trim().is_empty()).map(str::to_owned),
            cleanup,
            save_failed,
            left: LeftInPlace::items(report),
        });
        let result = LeftInPlace::read_in(report, i18n::locale(cx));
        if let Some(result) = &result {
            self.activity.update(cx, |feed, cx| {
                feed.deletion_completed(receipt.clone(), result.clone(), cx);
            });
        }
        self.meeting_deletion = Some((receipt, result));
        cx.emit(AppEvent::MeetingDeleted(id));
        cx.notify();
    }

    pub(crate) fn meeting_deletion(
        &self,
        locale: i18n::Locale,
    ) -> Option<(String, bool, Option<&str>, Option<&Path>)> {
        let (receipt, result) = self.meeting_deletion.as_ref()?;
        Some((
            receipt.words_in(locale),
            receipt.cleanup > 0 || receipt.save_failed,
            result.as_ref().map(|r| r.details.as_str()),
            result.as_ref().and_then(|r| r.folder.as_deref()),
        ))
    }

    pub(crate) fn meeting_place(&self, id: &MeetingId) -> Option<MeetingPlace> {
        self.meeting_places
            .iter()
            .find(|(meeting, _)| meeting == id)
            .map(|(_, place)| place.clone())
    }

    pub(crate) fn remember_meeting_place(&mut self, id: MeetingId, place: MeetingPlace) {
        const MAX_RECENT_MEETINGS: usize = 20;
        self.meeting_places.retain(|(meeting, _)| meeting != &id);
        self.meeting_places.push_front((id, place));
        // Position history has a cap. Unsaved text must survive until an
        // explicit save/discard, even when many other meetings are opened.
        let mut clean = 0;
        self.meeting_places.retain(|(meeting, place)| {
            if place.notes_draft.is_some() || self.line_drafts.iter().any(|(id, _)| id == meeting) {
                return true;
            }
            clean += 1;
            clean <= MAX_RECENT_MEETINGS
        });
    }

    pub(crate) fn pending_notes(&self, active: Option<&MeetingId>) -> Option<MeetingId> {
        self.meeting_places
            .iter()
            .filter(|(_, place)| place.notes_draft.is_some())
            .map(|(id, _)| id)
            .chain(self.line_drafts.iter().map(|(id, _)| id))
            .find(|id| Some(*id) != active)
            .cloned()
    }

    pub(crate) fn review_notes(&mut self, id: &MeetingId) {
        let tab = if self.line_drafts(id).next().is_some() {
            crate::views::meeting::MeetingTab::Transcript
        } else {
            crate::views::meeting::MeetingTab::Notes
        };
        if let Some((_, place)) = self.meeting_places.iter_mut().find(|(m, _)| m == id) {
            place.tab = tab;
        }
    }

    pub(crate) fn discard_notes_draft(&mut self, id: &MeetingId) {
        if let Some((_, place)) = self.meeting_places.iter_mut().find(|(m, _)| m == id) {
            place.notes_draft = None;
        }
    }

    pub(crate) fn line_drafts(
        &self,
        id: &MeetingId,
    ) -> impl Iterator<Item = &crate::views::meeting::LineDraft> {
        self.line_drafts
            .iter()
            .filter(move |(meeting, _)| meeting == id)
            .map(|(_, draft)| draft)
    }

    pub(crate) fn keep_line_draft(
        &mut self,
        id: MeetingId,
        draft: crate::views::meeting::LineDraft,
    ) {
        self.line_drafts.push((id, draft));
    }

    /// Drops the meeting's line drafts that `keep` refuses.
    pub(crate) fn retain_line_drafts(
        &mut self,
        id: &MeetingId,
        keep: impl Fn(&crate::views::meeting::LineDraft) -> bool,
    ) {
        self.line_drafts
            .retain(|(meeting, draft)| meeting != id || keep(draft));
    }

    pub(crate) fn cover_meeting(&mut self, window: AnyWindowHandle, covered: bool) {
        for shown in self
            .shown_meetings
            .iter_mut()
            .filter(|s| s.window == window)
        {
            shown.covered_by_settings = covered;
        }
    }

    /// Whether the user sees meeting `id` now: it is the route, its view is
    /// mounted, and that view's window is the active window.
    pub fn meeting_in_view(&self, id: &MeetingId, cx: &App) -> bool {
        matches!(&self.route, Route::Meeting { id: shown } if shown == id)
            && self.shown_meetings.iter().any(|shown| {
                !shown.covered_by_settings
                    && &shown.id == id
                    && cx.active_window() == Some(shown.window)
            })
    }

    /// Reads the watched jobs on the background executor; finished ones are
    /// announced (see [`Self::apply_generation_reads`]).
    fn check_generations(&mut self, cx: &mut Context<Self>) {
        if self.generation.is_empty() {
            return;
        }
        if self.generation.checking {
            self.generation.recheck = true;
            return;
        }
        self.generation.checking = true;
        let lib = self.library.clone();
        let watched = self.generation.snapshot();
        let task = cx.background_executor().spawn(async move {
            let mut reader = crate::generation::GenerationBatchReader::new(&lib);
            watched
                .into_iter()
                .map(|(job, run, w)| {
                    let (read, title) = reader.read_for_notification(
                        &job,
                        &w.meeting_id,
                        &w.target,
                        w.generation_run.as_deref(),
                    );
                    (job, run, read, title)
                })
                .collect::<Vec<GenerationRead>>()
        });
        cx.spawn(async move |this, cx| {
            let reads = task.await;
            this.update(cx, |state, cx| state.apply_generation_reads(reads, cx))
                .ok();
        })
        .detach();
    }

    /// Ends the finished jobs among `reads` and posts their notification,
    /// unless the user is looking at that meeting (checked now, at delivery).
    fn apply_generation_reads(&mut self, reads: Vec<GenerationRead>, cx: &mut Context<Self>) {
        self.generation.checking = false;
        for (job, run, read, title) in reads {
            let Some(watched) = self.generation.get(&job, run) else {
                continue;
            };
            let outcome = match read {
                // Still queued, running, or retrying: the job is not over.
                Ok(JobRead::Pending(_) | JobRead::Retrying(_)) => continue,
                Ok(JobRead::Cancelled | JobRead::Superseded) => {
                    self.generation.finish(&job, run);
                    continue;
                }
                // A deleted meeting revokes its jobs; end the watch silently.
                Ok(JobRead::Failed(error))
                    if error.as_deref() == Some(broscribe_core::queue::REVOKED) =>
                {
                    self.generation.finish(&job, run);
                    continue;
                }
                // The stored error in words, never as stored (WRT-04).
                Ok(JobRead::Failed(error)) => {
                    Outcome::Failed(Some(GenerationFailure::from_stored(
                        error.as_deref().unwrap_or_default(),
                        watched.target.kind(),
                    )))
                }
                Ok(JobRead::Finished(created)) => {
                    let failures: Vec<_> = self
                        .jobs
                        .recent_failures
                        .iter()
                        .filter(|f| f.job_id == job.as_str())
                        .collect();
                    let failure = failures
                        .last()
                        .filter(|_| failures.len() > watched.failures_before)
                        .map(|f| {
                            GenerationFailure::from_stored(
                                f.message.as_deref().unwrap_or_default(),
                                watched.target.kind(),
                            )
                        });
                    finished_result(watched.baseline, created, || failure)
                }
                // The job and its meeting are both gone (deleted): stop watching silently.
                Err(Error::NotFound(_)) => {
                    self.generation.finish(&job, run);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(code = e.code(), "reading a generation job");
                    continue;
                }
            };
            let Some(watched) = self.generation.finish(&job, run) else {
                continue;
            };
            if self.meeting_in_view(&watched.meeting_id, cx) {
                continue;
            }
            let settings = self.config.notifications.clone();
            // "Summary ready" off silences results, never failures.
            if matches!(outcome, Outcome::Ready) && !settings.summary_ready {
                continue;
            }
            if let Some(sink) = self.generation.sink() {
                sink(
                    GenerationNotice {
                        watched,
                        title: title
                            .filter(|t| settings.show_meeting_title && !t.trim().is_empty()),
                        outcome,
                    },
                    &settings,
                    cx,
                );
            }
        }
        if std::mem::take(&mut self.generation.recheck) {
            self.check_generations(cx);
        }
    }

    // ---- navigation ----

    pub(crate) fn open_meeting(&mut self, id: MeetingId, cx: &mut Context<Self>) {
        self.navigate(Route::meeting(id), cx);
    }

    fn cleanup_retry_confirmation_target(
        reply: &serde_json::Value,
    ) -> Option<(MeetingId, Option<serde_json::Value>)> {
        use broscribe_core::cleanup::Target;
        let target = reply["target"]
            .as_str()
            .and_then(|key| Target::parse(key).ok());
        match (reply["state"].as_str(), target) {
            (Some("confirm_meeting"), Some(Target::Meeting(id))) => Some((id, None)),
            (Some("confirm_recording"), Some(Target::Recording(id)))
                if reply["recording_preview"]["recording_fence"].is_string() =>
            {
                Some((id, Some(reply["recording_preview"].clone())))
            }
            _ => None,
        }
    }

    pub(crate) fn is_cleanup_retry_confirmation(reply: &serde_json::Value) -> bool {
        Self::cleanup_retry_confirmation_target(reply).is_some()
    }

    pub(crate) fn open_cleanup_retry_confirmation(
        &mut self,
        reply: &serde_json::Value,
        cx: &mut Context<Self>,
    ) -> bool {
        self.open_cleanup_retry_confirmation_for_visit(reply, None, cx)
    }

    pub(crate) fn open_cleanup_retry_confirmation_for_visit(
        &mut self,
        reply: &serde_json::Value,
        activity_visit: Option<u64>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((id, recording_plan)) = Self::cleanup_retry_confirmation_target(reply) else {
            return false;
        };
        self.refresh_activity(cx);
        cx.emit(AppEvent::OpenMainWindow);
        let state = cx.weak_entity();
        // Opening the main window queues activation of its subscription.
        // Emit after OpenMainWindow so delivery is queued behind activation.
        cx.defer(move |cx| {
            let _ = state.update(cx, |_, cx| {
                cx.emit(AppEvent::ConfirmRetriedDeletion {
                    id,
                    recording_plan,
                    activity_visit,
                });
            });
        });
        true
    }

    /// Opens the transcript at the segment that contains the requested line.
    pub(crate) fn open_meeting_at_line(
        &mut self,
        id: MeetingId,
        segment: u32,
        cx: &mut Context<Self>,
    ) {
        self.open_meeting(id.clone(), cx);
        cx.emit(AppEvent::OpenMeetingLine { id, segment });
    }

    pub(crate) fn open_meeting_at_time(
        &mut self,
        id: MeetingId,
        at: f64,
        speaker: Option<broscribe_core::SpeakerId>,
        cx: &mut Context<Self>,
    ) {
        self.open_meeting(id.clone(), cx);
        cx.emit(AppEvent::OpenMeetingTime { id, at, speaker });
    }

    /// Opens the meeting an action or decision comes from, at its line or
    /// time, unless the user goes elsewhere while that is looked up.
    pub(crate) fn open_source(&mut self, source: Source, cx: &mut Context<Self>) {
        let (visit, library) = (self.route_visit(), self.library().clone());
        let job = cx.background_spawn(async move { (source.place(&library), source) });
        cx.spawn(async move |this, cx| {
            let (place, source) = job.await;
            let id = source.meeting().clone();
            let _ = this.update(cx, |this, cx| {
                if this.route_visit() != visit {
                    return;
                }
                match place {
                    Some(Place::Line(line)) => this.open_meeting_at_line(id, line, cx),
                    Some(Place::Time(at)) => this.open_meeting_at_time(id, at, None, cx),
                    None => this.open_meeting(id, cx),
                }
            });
        })
        .detach();
    }

    /// Opens a result whose highlighted excerpt is owned by another surface.
    pub(crate) fn open_meeting_at_line_with_snippet(
        &mut self,
        id: MeetingId,
        segment: u32,
        snippet: String,
        cx: &mut Context<Self>,
    ) {
        self.open_meeting(id.clone(), cx);
        cx.emit(AppEvent::OpenMatchedMeetingLine {
            id,
            segment,
            snippet,
        });
    }

    pub(crate) fn open_person(&mut self, person: PersonId, cx: &mut Context<Self>) {
        self.navigate(
            Route::People {
                person: Some(person),
            },
            cx,
        );
    }

    pub(crate) fn open_review(&mut self, cx: &mut Context<Self>) {
        self.open_review_tab(crate::views::review::ReviewTab::Identify, cx);
    }

    pub(crate) fn open_review_duplicates(&mut self, cx: &mut Context<Self>) {
        self.open_review_tab(crate::views::review::ReviewTab::Duplicates, cx);
    }

    // Only explicit destinations choose a tab. History navigation restores the
    // tab and selection we left, including when returning from a profile.
    pub(crate) fn open_review_tab(
        &mut self,
        tab: crate::views::review::ReviewTab,
        cx: &mut Context<Self>,
    ) {
        self.review.requested_tab.set(Some(tab));
        self.navigate(Route::Review, cx);
        cx.notify();
    }

    pub(crate) fn take_review_tab(&self) -> Option<crate::views::review::ReviewTab> {
        self.review.requested_tab.take()
    }

    pub(crate) fn open_people_merge(
        &mut self,
        pair: broscribe_core::ops::PersonPair,
        cx: &mut Context<Self>,
    ) {
        self.open_review_duplicates(cx);
        cx.emit(AppEvent::PreviewPeopleMerge(pair));
    }

    /// Opens the review queue in its focused "Identify voices" mode, for
    /// every waiting voice or (`Some`) the voices heard in one meeting.
    pub fn open_identify(&mut self, meeting: Option<MeetingId>, cx: &mut Context<Self>) {
        self.navigate(Route::Identify { meeting }, cx);
    }

    pub fn navigate(&mut self, route: Route, cx: &mut Context<Self>) {
        if self.route != route {
            if route != Route::Review {
                self.review.requested_tab.set(None);
            }
            self.route = route;
            self.route_visit = self.route_visit.wrapping_add(1);
            if self.search_refresh_pending && self.search_shown(cx) {
                self.flush_pending_search(cx);
                return;
            }
            cx.notify();
        }
    }

    // ---- search ----

    fn search_shown(&self, cx: &App) -> bool {
        !self.search_covered
            && (!self.track_main_window || crate::ui::main_window_is_open(cx))
            && matches!(self.route, Route::Meetings | Route::LibraryPerson { .. })
    }

    fn flush_pending_search(&mut self, cx: &mut Context<Self>) {
        if let Some(query) = self.pending_initial_search.take()
            && self.search.generation() == 0
        {
            self.search_meetings(query, cx);
        } else {
            self.rerun_search(cx);
        }
    }

    fn schedule_reopen_search_refresh(&mut self, cx: &mut Context<Self>) {
        if !self.search_refresh_pending || self.search_reopen_flush_pending {
            return;
        }
        self.search_reopen_flush_pending = true;
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |state, cx| {
                state.search_reopen_flush_pending = false;
                if state.search_refresh_pending && state.search_shown(cx) {
                    state.flush_pending_search(cx);
                }
            });
        })
        .detach();
    }

    /// Enables main-window visibility gating for Meetings searches (called by
    /// the desktop shell and `MainWindow::new`, leaving headless tests free to
    /// test search behavior without mounting a window).
    pub(crate) fn observe_main_window(&mut self, cx: &mut Context<Self>) {
        self.track_main_window = true;
        self.sync_main_window_presence(cx);
    }

    fn sync_main_window_presence(&mut self, cx: &mut Context<Self>) {
        if !self.track_main_window {
            if !crate::ui::main_window_is_open(cx) {
                return;
            }
            self.track_main_window = true;
        }
        if crate::ui::main_window_is_open(cx) {
            if self.search_refresh_pending && self.search_shown(cx) {
                self.schedule_reopen_search_refresh(cx);
            }
        } else {
            if self.search.generation() > 0 || self.search.loading().is_some() {
                self.search_refresh_pending = true;
            }
            self.search.cancel();
        }
    }

    /// Uncovers Meetings search when an embedded `LibraryView` mounts in a new
    /// main window and defers any pending or initial search by one foreground
    /// turn so reopening directly into Settings (`show_main_window` followed by
    /// `settings_window::show`) covers Meetings before any hidden search runs.
    pub(crate) fn uncover_search_for_window_open(
        &mut self,
        initial_query: Option<SearchQuery>,
        cx: &mut Context<Self>,
    ) {
        self.search_covered = false;
        if let Some(query) = initial_query
            && self.search.generation() == 0
        {
            self.pending_initial_search = Some(query);
            self.search_refresh_pending = true;
        }
        if self.search_refresh_pending && self.search_shown(cx) {
            self.schedule_reopen_search_refresh(cx);
        }
    }

    /// Settings covers or uncovers the Meetings list; a refresh that waited
    /// runs once it is shown again.
    pub(crate) fn cover_search(&mut self, covered: bool, cx: &mut Context<Self>) {
        self.search_covered = covered;
        if self.search_refresh_pending && self.search_shown(cx) {
            self.flush_pending_search(cx);
        }
    }

    /// Starts a bounded, cancellable read of the first search page.
    pub fn search_meetings(&mut self, query: SearchQuery, cx: &mut Context<Self>) {
        self.search_refresh_pending = false;
        self.pending_initial_search = None;
        let job = self.search.start(query);
        self.run_search(job, cx);
    }

    #[cfg(test)]
    pub(crate) fn hold_search_for_test(&mut self, cx: &mut Context<Self>) -> PageJob {
        self.hold_search_query_for_test(SearchQuery::default(), cx)
    }

    #[cfg(test)]
    pub(crate) fn hold_search_query_for_test(
        &mut self,
        query: SearchQuery,
        cx: &mut Context<Self>,
    ) -> PageJob {
        self.search_refresh_pending = false;
        self.pending_initial_search = None;
        let job = self.search.start(query);
        cx.notify();
        job
    }

    /// Refreshes at least as many meetings as are already listed.
    pub fn rerun_search(&mut self, cx: &mut Context<Self>) {
        self.search_refresh_pending = false;
        self.pending_initial_search = None;
        let job = self.search.refresh();
        self.run_search(job, cx);
    }

    pub(crate) fn search_refresh_pending(&self) -> bool {
        self.search_refresh_pending
    }

    pub(crate) fn index_health_probe_id(&self) -> u64 {
        self.index_health_probe
    }

    fn cancel_index_health_probe(&mut self) {
        if self.index_health_probe_task.take().is_some() {
            self.index_health_probe += 1;
            self.index_health_probe_active = None;
        }
    }

    /// Runs a bounded, revision-checked read-only `Index::health` probe while
    /// Meetings is hidden so confirmed index repairs retire stale shell banners
    /// without running off-route text searches. Returns the probe ID when a
    /// probe was scheduled (or a matching in-flight probe was kept).
    pub(crate) fn probe_index_health_if_hidden(
        &mut self,
        force: bool,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let current_target = (self.meetings_revision, self.search.generation());
        // Preserve an in-flight probe for the same revision and search
        // generation when an unforced hidden refresh runs (e.g. toggling
        // keywords-only or finishing a config reload) without an active
        // upgrade check.
        if !force
            && !self.search_shown(cx)
            && self.index_upgrade.progress_key().is_none()
            && !self.search.has_index_problem()
            && self.index_health_probe_active == Some(current_target)
        {
            return Some(self.index_health_probe);
        }
        // Any other probe decision supersedes an earlier in-flight probe even if
        // this call does not schedule a replacement (for example while an index
        // upgrade check is running).
        self.cancel_index_health_probe();
        if self.search_shown(cx)
            || (!force && !self.search.has_index_problem())
            || self.index_upgrade.progress_key().is_some()
        {
            return None;
        }
        self.index_health_probe += 1;
        let probe_gen = self.index_health_probe;
        let (meetings_rev, search_gen) = current_target;
        let root = self.library.root().to_path_buf();
        #[cfg(test)]
        let hold = self.index_health_probe_hold.take();
        let task = cx
            .background_executor()
            .spawn(async move { broscribe_core::index::Index::health(&root) });
        let expected_root = self.library.root().to_path_buf();
        self.index_health_probe_active = Some(current_target);
        self.index_health_probe_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.await;
            }
            let _ = this.update(cx, |state, cx| {
                state.apply_index_health_probe(
                    probe_gen,
                    &expected_root,
                    search_gen,
                    meetings_rev,
                    result,
                    cx,
                );
            });
        }));
        Some(probe_gen)
    }

    fn apply_index_health_probe(
        &mut self,
        probe_gen: u64,
        expected_root: &std::path::Path,
        search_gen: u64,
        meetings_rev: u64,
        result: broscribe_core::Result<broscribe_core::index::IndexHealth>,
        cx: &mut Context<Self>,
    ) {
        if self.index_health_probe != probe_gen {
            return;
        }
        self.index_health_probe_active = None;
        self.index_health_probe_task = None;
        if self.library.root() != expected_root
            || self.search.generation() != search_gen
            || self.meetings_revision != meetings_rev
        {
            return;
        }
        if let Ok(health) = result
            && health.database != broscribe_core::index::IndexDatabase::Missing
            && health.meetings_and_people_current()
        {
            self.search.apply_healthy_index_probe();
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn hold_next_index_health_probe(&mut self) -> oneshot::Sender<()> {
        let (release, hold) = oneshot::channel();
        self.index_health_probe_hold = Some(hold);
        release
    }

    #[cfg(test)]
    pub(crate) fn set_index_upgrade_for_test(
        &mut self,
        upgrade: IndexUpgrade,
        cx: &mut Context<Self>,
    ) {
        self.index_upgrade = upgrade;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn apply_index_health_probe_for_test(
        &mut self,
        meetings_rev: u64,
        health: broscribe_core::index::IndexHealth,
        cx: &mut Context<Self>,
    ) {
        let probe_gen = self.index_health_probe;
        let expected_root = self.library.root().to_path_buf();
        let search_gen = self.search.generation();
        self.apply_index_health_probe(
            probe_gen,
            &expected_root,
            search_gen,
            meetings_rev,
            Ok(health),
            cx,
        );
    }

    #[cfg(test)]
    pub(crate) fn set_library_changed_search_error_for_test(&mut self, cx: &mut Context<Self>) {
        self.search.set_library_changed_error_for_test();
        cx.notify();
    }

    /// Refreshes the Meetings search, deferring while Meetings is off-route or
    /// under Settings so startup and background library churn avoid off-route
    /// Meetings queries and hidden CLI `broscribe search` subprocesses.
    pub(crate) fn rerun_search_if_visible(&mut self, cx: &mut Context<Self>) {
        if !self.search_shown(cx) {
            self.search.cancel();
            self.search_refresh_pending = true;
            self.probe_index_health_if_hidden(false, cx);
        } else {
            self.rerun_search(cx);
        }
    }

    pub fn load_more_meetings(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(job) = self.search.more() else {
            return false;
        };
        self.run_search(job, cx);
        true
    }

    pub fn apply_search(
        &mut self,
        generation: u64,
        outcome: PageOutcome,
        cx: &mut Context<Self>,
    ) -> bool {
        let applied = self.search.apply(generation, outcome);
        if applied {
            cx.notify();
        }
        applied
    }

    fn run_search(&mut self, mut job: PageJob, cx: &mut Context<Self>) {
        self.cancel_index_health_probe();
        cx.notify();
        job.keywords_only = self.keywords_only(cx);
        if self.index_upgrade.progress_key().is_some() {
            return;
        }
        let generation = job.generation();
        let root = self.library.root().to_path_buf();
        let cli = self.cli.clone();
        let config = self.config.clone();
        let task = cx
            .background_executor()
            .spawn(async move { job.run(&root, &cli, &config) });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |state, cx| state.apply_search(generation, outcome, cx))
                .ok();
        })
        .detach();
    }

    // ---- review count ----

    /// Starts or retries the app's legacy index backfill without blocking GPUI.
    pub fn check_index_upgrade(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.index_upgrade,
            IndexUpgrade::Idle | IndexUpgrade::Failed(_)
        ) {
            return;
        }
        self.index_upgrade = IndexUpgrade::Checking;
        self.cancel_index_health_probe();
        self.next_review_read();
        self.next_meetings_read();
        cx.notify();
        let lib = self.library.clone();
        let root = lib.root().to_owned();
        let executor = cx.background_executor().clone();
        let probe = executor.spawn(async move { Index::review_upgrade_pending(&root) });
        cx.spawn(async move |this, cx| {
            let result = match probe.await {
                Ok(true) => {
                    if this
                        .update(cx, |state, cx| {
                            state.index_upgrade = IndexUpgrade::Updating;
                            cx.notify();
                        })
                        .is_err()
                    {
                        return;
                    }
                    executor
                        .spawn(async move { lib.write(|tx| Index::upgrade_review_evidence(tx)) })
                        .await
                }
                Ok(false) => Ok(()),
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |state, cx| {
                state.index_upgrade = match result {
                    Ok(()) => IndexUpgrade::Ready,
                    Err(error) => {
                        tracing::warn!(code = error.code(), "updating the library index");
                        IndexUpgrade::Failed(ReviewFailure::index(&error))
                    }
                };
                state.rerun_search_if_visible(cx);
                state.refresh_review_count(cx);
                state.refresh_meetings_count(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn next_review_read(&mut self) -> (u64, Arc<ReviewReader>) {
        self.review.generation += 1;
        let generation = self.review.generation;
        self.review
            .reader
            .generation
            .store(generation, Ordering::Release);
        (generation, Arc::clone(&self.review.reader))
    }

    pub(crate) fn review_read_request(&self) -> u64 {
        self.review.request
    }

    pub(crate) fn begin_review_snapshot(
        &mut self,
        view: WeakEntity<crate::views::review::ReviewView>,
    ) -> (u64, Arc<ReviewReader>) {
        self.review.view = Some(view);
        if std::mem::take(&mut self.review.badge_only) {
            self.next_review_read()
        } else {
            (self.review.generation, Arc::clone(&self.review.reader))
        }
    }

    /// An open Review view supplies the badge from its own snapshot. Other
    /// routes request only the lightweight count.
    pub fn refresh_review_count(&mut self, cx: &mut Context<Self>) {
        self.review.request += 1;
        let (generation, reader) = self.next_review_read();
        if self.index_upgrade.blocks_review() {
            cx.notify();
            return;
        }
        if self.route().is_review()
            && self
                .review
                .view
                .as_ref()
                .and_then(WeakEntity::upgrade)
                .is_some()
        {
            self.review.badge_only = false;
            cx.notify();
            return;
        }
        self.review.badge_only = true;
        let root = self.library.root().to_path_buf();
        let config = self.config.clone();
        let task = self.cli.spawn(cx.background_executor(), async move {
            reader.run(generation, || read_review_count(&root, &config))
        });
        cx.spawn(async move |this, cx| {
            if let Some(result) = task.await {
                this.update(cx, |state, cx| {
                    state.apply_review_count(generation, result, cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// Applies a review count; `false` when stale. Emits
    /// [`AppEvent::ReviewCountChanged`] when the number changes.
    pub fn apply_review_count(
        &mut self,
        generation: u64,
        result: Result<usize>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.apply_review_snapshot_count(generation, result.as_ref().copied(), cx)
    }

    pub(crate) fn apply_review_snapshot_count(
        &mut self,
        generation: u64,
        result: std::result::Result<usize, &Error>,
        cx: &mut Context<Self>,
    ) -> bool {
        if generation != self.review.generation || self.index_upgrade.blocks_review() {
            return false;
        }
        match result {
            Ok(n) => {
                self.review.error = None;
                if self.review.count != Some(n) {
                    self.review.count = Some(n);
                    cx.emit(AppEvent::ReviewCountChanged(n));
                }
            }
            Err(e) => {
                tracing::warn!(code = e.code(), "reading the review count");
                self.review.error = Some(ReviewFailure::read(e));
            }
        }
        cx.notify();
        true
    }

    fn next_meetings_read(&mut self) -> (u64, Arc<ReviewReader>) {
        self.meetings.generation += 1;
        let generation = self.meetings.generation;
        self.meetings
            .reader
            .generation
            .store(generation, Ordering::Release);
        (generation, Arc::clone(&self.meetings.reader))
    }

    /// Reads the indexed meeting count; hides the count (`None`) if the index
    /// is missing, blocked by an upgrade or unreadable.
    pub fn refresh_meetings_count(&mut self, cx: &mut Context<Self>) {
        let (generation, reader) = self.next_meetings_read();
        if self.index_upgrade.blocks_review() {
            cx.notify();
            return;
        }
        let root = self.library.root().to_path_buf();
        let task = self.cli.spawn(cx.background_executor(), async move {
            reader.run(generation, || read_meetings_count(&root))
        });
        cx.spawn(async move |this, cx| {
            if let Some(result) = task.await {
                this.update(cx, |state, cx| {
                    state.apply_meetings_count(generation, result, cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// Applies an indexed meetings count; `false` when stale or blocked.
    pub fn apply_meetings_count(
        &mut self,
        generation: u64,
        result: Result<Option<usize>>,
        cx: &mut Context<Self>,
    ) -> bool {
        if generation != self.meetings.generation || self.index_upgrade.blocks_review() {
            return false;
        }
        let next = match result {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(code = e.code(), "reading the meetings count");
                None
            }
        };
        if self.meetings.count != next {
            self.meetings.count = next;
            cx.notify();
        }
        true
    }

    // ---- refresh ----

    /// Recover from missed watcher events, including changes while the main
    /// window was closed. A failed read and its recovery are also transitions.
    /// Returns whether the change already scheduled an activity refresh.
    pub(crate) fn reconcile_index(
        &mut self,
        root: PathBuf,
        revision: Option<broscribe_core::index::IndexRevision>,
        cx: &mut Context<Self>,
    ) -> bool {
        let next = (root, revision);
        let changed = self
            .last_index
            .as_ref()
            // The first page may still be in flight from an older snapshot, or
            // deferred while Today/Review already read counts from it.
            .map_or_else(
                || self.search.generation() > 0 || self.search_refresh_pending,
                |last| *last != next,
            );
        self.last_index = Some(next);
        if changed {
            self.library_changed(
                &Changes {
                    index: true,
                    ..Default::default()
                },
                cx,
            );
        }
        changed
    }

    /// Applies external changes reported by the library watcher.
    pub fn library_changed(&mut self, changes: &Changes, cx: &mut Context<Self>) {
        if changes.is_empty() {
            return;
        }
        if changes.config {
            self.schedule_config_reload(cx);
        }
        if changes.models {
            self.invalidate_model_display_names();
            self.model_catalog.update(cx, |catalog, cx| {
                catalog.schedule_refresh_for_model_mutation(cx);
            });
            if self.summary_receivers.read_for.is_some() {
                self.read_summary_receivers(cx);
            }
        }
        if changes.is_queue_records_only() {
            self.refresh_activity_queue_records(cx);
        } else if changes.queue
            || changes.queue_records
            || changes.pending
            || changes.affects_meetings()
        {
            self.refresh_activity(cx);
        }
        // Job record changes include lease heartbeats. Activity observes them
        // without disturbing the rest of the app. A pending removal can also
        // change the open meeting's recording status. Config/model-only data_dir
        // updates do not need to reload library meetings or people.
        if !changes.queue && !changes.affects_meetings() && !changes.people {
            if changes.pending {
                cx.emit(AppEvent::LibraryChanged(changes.clone()));
            }
            return;
        }
        if changes.affects_meetings() {
            self.meetings_revision += 1;
            self.job_meeting_titles.clear();
            self.resolve_job_meetings(cx);
            self.rerun_search_if_visible(cx);
            self.refresh_meetings_count(cx);
        }
        if changes.affects_people() {
            self.people_revision += 1;
        }
        if changes.affects_meetings() || changes.affects_people() {
            self.refresh_review_count(cx);
        }
        if changes.queue || changes.all {
            self.process_jobs(cx);
            self.check_generations(cx);
            self.refresh_recheck(cx);
        }
        cx.emit(AppEvent::LibraryChanged(changes.clone()));
        cx.notify();
    }

    /// Reloads everything shown (window activation, launch) and starts the
    /// worker when jobs are pending. Never resets a crash circuit.
    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.check_index_upgrade(cx);
        self.refresh_activity(cx);
        self.meetings_revision += 1;
        self.job_meeting_titles.clear();
        self.resolve_job_meetings(cx);
        self.people_revision += 1;
        self.rerun_search_if_visible(cx);
        self.refresh_review_count(cx);
        self.refresh_meetings_count(cx);
        self.process_jobs(cx);
        self.check_generations(cx);
        self.refresh_recheck(cx);
        cx.notify();
    }

    /// The watcher keeps Library and People current while the window is in
    /// the background. Fall back to a read on activation if it failed to start.
    pub(crate) fn window_activated(&mut self, cx: &mut Context<Self>) {
        crate::ui::theme::wake_display_accessibility(cx);
        // Republish synchronously first so calendar-day "Done today" expiries
        // clear immediately on wake/activation even before the watcher check.
        self.activity.update(cx, |feed, cx| feed.publish(cx));
        if !self.data_dir_watched() {
            self.invalidate_model_display_names();
            self.model_catalog.update(cx, |catalog, cx| {
                if catalog.loaded() && !catalog.is_busy(cx) && !catalog.doctor_running() {
                    catalog.schedule_refresh(cx);
                }
            });
        }
        if self.watch.is_none() {
            self.refresh_all(cx);
        } else {
            self.refresh_activity(cx);
            self.process_jobs(cx);
            self.check_generations(cx);
            self.refresh_recheck(cx);
        }
    }

    pub(crate) fn set_watch(&mut self, watch: LibraryWatch) {
        self.watch = Some(watch);
    }

    // ---- background processing ----

    /// Makes sure pending queue jobs get processed: call after a user action
    /// enqueues work (import, naming, retry, playback). Being a user action,
    /// it also resets the crash circuit so the worker gets another try.
    pub fn kick_jobs(&mut self, cx: &mut Context<Self>) {
        self.refresh_activity(cx);
        self.worker.crashes = 0;
        self.process_jobs(cx);
    }

    /// Starts the worker when the queue has work, or asks the running one
    /// for another pass. Leaves the crash circuit as it is.
    fn process_jobs(&mut self, cx: &mut Context<Self>) {
        if let Some(daemon) = &self.daemon {
            if daemon.read(cx).connected {
                // The agent runs the queue and wakes its waiting jobs.
                self.local_jobs_allowed = false;
                self.deferred_wakeup = None;
                self.worker.clear_pending_starts();
                daemon.update(cx, |daemon, cx| {
                    daemon.send(broscribe_ipc::Call::KickQueue, cx)
                });
                return;
            }
            if !self.local_jobs_allowed {
                self.deferred_wakeup = None;
                return;
            }
        }
        if self.worker.is_running() {
            self.worker.request_rerun();
            return;
        }
        self.start_worker_if_pending(cx);
    }

    fn start_worker_if_pending(&mut self, cx: &mut Context<Self>) {
        self.check_queue(true, cx);
    }

    /// Reads the queue off the main thread: reports crashed jobs, keeps the
    /// wake-up for jobs waiting for their time and, when `start`, starts
    /// the worker if there is work. A `start` request arriving while a check
    /// is already in flight is tracked separately and runs one fresh pass if
    /// the older snapshot did not start a worker.
    fn check_queue(&mut self, start: bool, cx: &mut Context<Self>) {
        if !self.can_run_local_worker(cx)
            || self.worker.is_running()
            || (start && self.worker.crashes >= MAX_CONSECUTIVE_CRASHES)
        {
            return;
        }
        if self.worker.checking {
            self.worker.start_requested_during_check |= start;
            return;
        }
        self.worker.checking = true;
        self.worker.start_after_check = start;
        self.worker.start_requested_during_check = false;
        let now = (self.clock)();
        let library = self.library.clone();
        let task = self.cli.spawn(cx.background_executor(), async move {
            jobs::has_pending_jobs(&library, &*NativePlatform::process_probe(), now)
        });
        #[cfg(test)]
        let gate = self.worker.take_check_gate();
        cx.spawn(async move |this, cx| {
            let pending = task.await;
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            this.update(cx, |state, cx| {
                state.worker.checking = false;
                let start = std::mem::take(&mut state.worker.start_after_check);
                let retry_start = std::mem::take(&mut state.worker.start_requested_during_check);
                let mut tried_spawn = false;
                match pending {
                    Ok(check) => {
                        let mut recorded_crashed = false;
                        for failed in check.crashed {
                            // No worker reports these: show them as failed.
                            recorded_crashed |= state.jobs.record_exhausted_failure(failed);
                        }
                        if recorded_crashed {
                            state.invalidate_activity_refresh(cx);
                            state.resolve_job_meetings(cx);
                            cx.notify();
                        }
                        if check.pending && (start || retry_start) && state.can_run_local_worker(cx)
                        {
                            tried_spawn = true;
                            state.start_worker(cx);
                        }
                        if !state.worker.is_running()
                            && matches!(state.jobs.worker, WorkerState::Restarting { .. })
                        {
                            state.jobs.worker = WorkerState::Idle;
                            cx.notify();
                        }
                        state.schedule_wakeup(check.wake_at, cx);
                    }
                    Err(e) => tracing::warn!(code = e.code(), "checking the queue"),
                }
                if retry_start && !tried_spawn && !state.worker.is_running() {
                    state.process_jobs(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Keeps one timer for the earliest waiting job, `at`, while this app's
    /// worker runs the queue and is idle; cancels it otherwise (no waiting
    /// job, the worker running (it is checked again when it exits) or the
    /// agent owning the queue). A due job gets [`DEFERRED_WAKEUP_MIN`], so a
    /// job no worker takes is never retried in a tight loop.
    fn schedule_wakeup(&mut self, at: Option<DateTime<FixedOffset>>, cx: &mut Context<Self>) {
        let at = at.filter(|_| self.can_run_local_worker(cx) && !self.worker.is_running());
        let Some(at) = at else {
            self.deferred_wakeup = None;
            return;
        };
        if self.deferred_wakeup.as_ref().is_some_and(|w| w.at == at) {
            return;
        }
        let delay = (at - (self.clock)())
            .to_std()
            .unwrap_or_default()
            .max(DEFERRED_WAKEUP_MIN);
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |state, cx| {
                state.deferred_wakeup = None;
                state.process_jobs(cx);
            })
            .ok();
        });
        self.deferred_wakeup = Some(DeferredWakeup { at, _timer: timer });
    }

    fn start_worker(&mut self, cx: &mut Context<Self>) {
        if !self.can_run_local_worker(cx) || self.worker.is_running() {
            return;
        }
        self.worker.spawn();
        if self.worker.is_running() {
            self.jobs.worker = WorkerState::Running;
            cx.notify();
        }
    }

    /// When the app starts its worker again for a waiting job, if it will.
    #[cfg(test)]
    pub(crate) fn deferred_wakeup_at(&self) -> Option<DateTime<FixedOffset>> {
        self.deferred_wakeup.as_ref().map(|w| w.at)
    }

    pub(crate) fn now(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    #[cfg(test)]
    pub(crate) fn set_clock(&mut self, clock: impl Fn() -> DateTime<FixedOffset> + 'static) {
        self.clock = Rc::new(clock);
    }

    /// The worker handle, to start it with a test launcher and report its
    /// exit on the test thread.
    #[cfg(test)]
    pub(crate) fn worker_mut(&mut self) -> &mut WorkerControl {
        &mut self.worker
    }

    /// Shows the worker as `worker` (busy jobs hold a library switch back).
    #[cfg(test)]
    pub(crate) fn set_worker_state(&mut self, worker: WorkerState) {
        self.jobs.worker = worker;
    }

    /// Applies one coalesced batch of worker messages (one UI update).
    pub(crate) fn apply_worker_batch(&mut self, batch: WorkerBatch, cx: &mut Context<Self>) {
        let mut restart_after_crash = false;
        let mut check_again = false;
        let mut finished = false;
        let mut recheck_progress = false;
        let mut changed = false;
        let mut progress_only = false;
        let mut failed_changed = false;
        let mut reconcile_only = false;
        for msg in batch.into_msgs() {
            match msg {
                WorkerMsg::Progress(mut ev) => {
                    if ev.meeting_id.is_none() {
                        ev.meeting_id = ev
                            .job_id
                            .as_deref()
                            .and_then(|id| self.generation.meeting_for(id))
                            .cloned();
                    }
                    recheck_progress |= ev.kind.as_deref() == Some(REIDENTIFY_KIND)
                        && ev.event != crate::jobs::ProgressEventKind::JobStarted;
                    let is_failed = ev.event == crate::jobs::ProgressEventKind::JobFailed;
                    match self.jobs.apply(ev, JobSource::LocalWorker) {
                        ApplyOutcome::Changed => {
                            changed = true;
                            failed_changed |= is_failed;
                        }
                        ApplyOutcome::ProgressOnly => {
                            progress_only = true;
                        }
                        ApplyOutcome::ReconcileOnly => {
                            reconcile_only = true;
                        }
                        ApplyOutcome::Ignored => {}
                    }
                }
                WorkerMsg::Finished => {
                    changed |=
                        self.jobs.clear_local_active() || self.jobs.worker != WorkerState::Idle;
                    self.worker.exited();
                    self.worker.crashes = 0;
                    self.jobs.worker = WorkerState::Idle;
                    check_again = self.worker.take_rerun();
                    finished = true;
                }
                WorkerMsg::Crashed(detail) => {
                    changed = true;
                    self.worker.exited();
                    self.worker.take_rerun();
                    self.jobs.clear_local_active();
                    self.worker.crashes += 1;
                    let crashes = self.worker.crashes;
                    tracing::warn!(crashes, "queue worker crashed");
                    if crashes < MAX_CONSECUTIVE_CRASHES && self.can_run_local_worker(cx) {
                        self.jobs.worker = WorkerState::Restarting { crashes };
                        restart_after_crash = true;
                    } else if crashes < MAX_CONSECUTIVE_CRASHES {
                        self.jobs.worker = WorkerState::Idle;
                        if self.daemon_connected(cx) {
                            check_again = true;
                        }
                    } else {
                        self.jobs.worker = WorkerState::Unavailable {
                            detail: detail.clone(),
                            crashes: Some(crashes),
                        };
                    }
                    self.jobs.last_crash = Some(detail);
                }
                WorkerMsg::SpawnFailed(failure) => {
                    self.worker.exited();
                    self.worker.take_rerun();
                    changed |= self.jobs.clear_local_active();
                    tracing::error!(kind = ?failure.kind, "cannot start the queue worker");
                    let worker = WorkerState::Unavailable {
                        detail: failure.to_string(),
                        crashes: None,
                    };
                    changed |= self.jobs.worker != worker;
                    self.jobs.worker = worker;
                }
            }
        }
        self.jobs.ui_updates += 1;
        if restart_after_crash {
            // The dead worker's lease is reclaimed by the next claim; its job
            // is retried with one more attempt.
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(CRASH_RESTART_DELAY).await;
                this.update(cx, |state, cx| {
                    if matches!(state.jobs.worker, WorkerState::Restarting { .. }) {
                        if !state.can_run_local_worker(cx) {
                            state.jobs.worker = WorkerState::Idle;
                            cx.notify();
                        }
                        state.process_jobs(cx);
                    }
                })
                .ok();
            })
            .detach();
        } else if check_again {
            self.process_jobs(cx);
        } else if finished {
            // Jobs it left waiting for their time: wake it up then.
            self.check_queue(false, cx);
        }
        if recheck_progress {
            self.recheck_committed(cx);
        }
        self.check_generations(cx);
        if changed {
            if failed_changed {
                self.invalidate_activity_refresh(cx);
            } else {
                self.refresh_activity(cx);
            }
            self.resolve_job_meetings(cx);
            cx.notify();
        } else if reconcile_only {
            self.refresh_activity(cx);
        } else if progress_only {
            self.refresh_activity_queue_records(cx);
        }
    }

    /// Runs a one-shot `broscribe --json` command on the background executor
    /// (see [`CliRunner::run`]).
    pub fn run_cli(
        &self,
        args: Vec<OsString>,
        kind: ChildKind,
        cx: &App,
    ) -> Task<std::result::Result<serde_json::Value, CliError>> {
        self.cli.run(args, kind, cx.background_executor())
    }

    /// Runs a one-shot `broscribe --json` command with bytes delivered on stdin
    /// (see [`CliRunner::run_with_stdin`]).
    pub fn run_cli_with_stdin(
        &self,
        args: Vec<OsString>,
        kind: ChildKind,
        stdin: Vec<u8>,
        cx: &App,
    ) -> Task<std::result::Result<serde_json::Value, CliError>> {
        self.cli
            .run_with_stdin(args, kind, stdin, cx.background_executor())
    }

    /// Launch recovery: removes setup Try-it imports (job and staged audio)
    /// a killed or cancelled setup step left behind, whether or not another
    /// import follows (`broscribe queue discard-setup`). Skips spawning the
    /// CLI when the queue is proven to contain no setup import candidates, and
    /// falls back to the CLI on any unreadable queue or uncertainty.
    pub fn discard_abandoned_setup_imports(&self, cx: &App) {
        let lib = self.library.clone();
        let cli = self.cli.clone();
        let admission = cli.admission();
        let executor = cx.background_executor().clone();
        cx.background_executor()
            .spawn(async move {
                let _admission = admission;
                if !needs_setup_import_discard(&lib) {
                    return;
                }
                if let Err(e) = cli
                    .run(
                        crate::views::settings::args(["queue", "discard-setup"]),
                        ChildKind::Command,
                        &executor,
                    )
                    .await
                {
                    tracing::warn!(code = %e.code, "discarding abandoned setup imports");
                }
            })
            .detach();
    }

    // ---- media owned by the app ----

    /// The player used for playback, created on first use by the views.
    pub fn player_mut(&mut self) -> Option<&mut (dyn AudioPlayer + 'static)> {
        self.player.as_deref_mut()
    }

    /// Starting playback transfers exclusive ownership from the previous view.
    pub fn claim_player(&mut self) -> u64 {
        self.player_owner = self.player_owner.wrapping_add(1);
        self.player_owner
    }

    pub fn player_owned(&mut self, owner: u64) -> Option<&mut (dyn AudioPlayer + 'static)> {
        if self.player_owner != owner {
            return None;
        }
        self.player.as_deref_mut()
    }

    /// Releases only this view's current playback, including pending preparation.
    pub fn release_player(&mut self, owner: u64) -> bool {
        if self.player_owner != owner {
            return false;
        }
        self.player_owner = self.player_owner.wrapping_add(1);
        if let Some(player) = self.player.as_mut() {
            player.stop();
        }
        true
    }

    /// The launcher web links open through, once set.
    pub fn browser(&self) -> Option<Arc<dyn BrowserLauncher>> {
        self.browser.clone()
    }

    pub fn set_browser(&mut self, browser: Arc<dyn BrowserLauncher>) {
        self.browser = Some(browser);
    }

    pub fn set_player(&mut self, player: Box<dyn AudioPlayer>) {
        self.player_owner = self.player_owner.wrapping_add(1);
        if let Some(mut old) = self.player.replace(player) {
            old.stop();
        }
    }

    /// Called by [`crate::views::setup::SetupAssistant`] on creation / release.
    pub fn setup_assistant_opened(&mut self) {
        self.setup_assistants += 1;
    }

    pub fn setup_assistant_closed(&mut self) {
        self.setup_assistants = self.setup_assistants.saturating_sub(1);
    }

    /// Called from `cx.on_app_quit`: stops playback and the setup children
    /// this app started. Setup owns its capture shutdown; the queue worker
    /// is left to finish its current job under its own lease.
    ///
    /// Quit order (plan item 22): while a setup assistant is alive, its own
    /// quit hook clears the voice-session token under the library lock and
    /// only then kills the setup children, so they are not killed here
    /// (killing first could leave a token whose child is gone, or let a
    /// child commit after the app stopped tracking it).
    pub fn on_quit(&mut self) -> Option<jobs::ChildrenStopping> {
        if let Some(player) = self.player.as_mut() {
            player.stop();
        }
        self.search.cancel();
        let stopping =
            (self.setup_assistants == 0).then(|| self.cli.children().cancel_setup_children());
        self.watch = None;
        stopping
    }
}

/// Speakers waiting for review; 0 when the index does not exist yet.
fn read_review_count(root: &Path, config: &Config) -> Result<usize> {
    match Library::open_existing(root)
        .and_then(|lib| broscribe_core::ops::review_count(&lib, config))
    {
        Ok(count) => Ok(count),
        Err(Error::NotFound(_)) if !Index::path(root).exists() => Ok(0),
        Err(e) => Err(e),
    }
}

/// Indexed meetings; `None` when no index exists yet so callers keep the count hidden.
fn read_meetings_count(root: &Path) -> Result<Option<usize>> {
    match Index::open_readonly(root).and_then(|index| index.meeting_count()) {
        Ok(count) => Ok(Some(count)),
        Err(Error::NotFound(_)) if !Index::path(root).exists() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Returns `false` only when `.queue/` is proven absent or every readable
/// job record contains no unfinished setup import candidate. Any unreadable
/// directory or job falls back to `true` so `broscribe queue discard-setup`
/// handles it.
fn needs_setup_import_discard(lib: &Library) -> bool {
    let queue_dir = lib.root().join(broscribe_core::paths::QUEUE_DIR);
    match std::fs::symlink_metadata(&queue_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
        Ok(meta) if !meta.is_dir() => return true,
        Ok(_) => {}
    }
    let queue = match broscribe_core::queue::Queue::open_existing(lib.root()) {
        Ok(Some(queue)) => queue,
        Ok(None) => return false,
        Err(_) => return true,
    };
    let Ok(snapshot) = queue.snapshot() else {
        return true;
    };
    if !snapshot.invalid.is_empty() {
        return true;
    }
    snapshot.jobs.iter().any(|job| {
        broscribe_core::queue::is_import_kind(&job.kind)
            && job.state != broscribe_core::queue::JobState::Done
            && job
                .input
                .get("setup_session")
                .is_some_and(|session| !session.is_null())
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{Entity, TestAppContext};

    use super::*;
    use crate::jobs::{PROGRESS_INTERVAL, parse_progress_line};

    fn new_state(cx: &mut TestAppContext, dir: &Path) -> Entity<AppState> {
        let library = Library::open(dir.join("lib")).unwrap();
        let paths = crate::test_support::test_paths(dir);
        cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Config::default(),
                    library,
                    dir.join("no-such-cli"),
                ),
                cx,
            )
        })
    }

    #[gpui::test]
    fn a_parked_library_writer_retains_admission_after_app_state_is_released(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::PersonId;
        use broscribe_core::maintenance::ModeChange;
        use broscribe_core::schema::Person;
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let (library, data) = state.read_with(cx, |state, _| {
            (state.library().clone(), state.paths().data_dir.clone())
        });
        let root = library.root().to_path_buf();
        let person = Person::new(PersonId::random(), "Synthetic maintenance writer");
        let id = person.id.clone();
        let (release, parked) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            parked.recv().unwrap();
            library.write(|tx| tx.save_person(&person)).unwrap();
        });
        drop(state);
        // Entity destruction is committed by the next real app update, not
        // by merely draining the deterministic task dispatcher.
        cx.update(|_| {});
        cx.run_until_parked();
        assert!(
            ModeChange::acquire(&data).is_err(),
            "the parked writer still owns admission"
        );
        release.send(()).unwrap();
        writer.join().unwrap();
        assert!(
            ModeChange::acquire(&data).is_ok(),
            "actual writer completion releases admission"
        );
        assert_eq!(
            Library::open_existing(root)
                .unwrap()
                .load_person(&id)
                .unwrap()
                .name,
            "Synthetic maintenance writer"
        );
    }

    #[gpui::test]
    fn older_config_replies_never_replace_the_latest_persisted_edit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let (earlier, ()) = Config::update(&data, |config| {
            config.default_language = Some("en".into());
            Ok(())
        })
        .unwrap();
        let (latest, ()) = Config::update(&data, |config| {
            config.default_language = Some("pt-BR".into());
            Ok(())
        })
        .unwrap();
        let revision = latest.revision();
        state.update(cx, |s, cx| s.set_config(latest, cx));
        state.update(cx, |s, cx| s.set_config(earlier, cx));
        state.read_with(cx, |s, _| {
            assert_eq!(s.config().revision(), revision);
            assert_eq!(s.config().default_language.as_deref(), Some("pt-BR"));
        });
        assert_eq!(Config::load(&data).unwrap().revision(), revision);
    }

    fn line(json: &str) -> WorkerMsg {
        WorkerMsg::Progress(parse_progress_line(json).unwrap())
    }

    #[gpui::test]
    fn people_samples_load_once_per_people_revision_and_model(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let (first, second) =
            state.update(cx, |s, cx| (s.people_samples(cx), s.people_samples(cx)));
        assert!(first.ptr_eq(&second), "concurrent pickers share one load");
        // A picker awaits the load; the result is then kept.
        cx.executor().spawn(first.clone()).detach();
        cx.run_until_parked();
        assert!(matches!(first.peek(), Some(Ok(_))));
        let reused = state.update(cx, |s, cx| s.people_samples(cx));
        assert!(reused.ptr_eq(&first));
        let revised = state.update(cx, |s, cx| {
            s.refresh_all(cx);
            s.people_samples(cx)
        });
        assert!(!revised.ptr_eq(&first), "a new people revision reloads");
        let other_model = state.update(cx, |s, cx| {
            let mut config = s.config().clone();
            config.profile.speaker_embedding = "another-embedder".into();
            s.set_config(config, cx);
            s.people_samples(cx)
        });
        assert!(!other_model.ptr_eq(&revised), "a model change reloads");
    }

    #[gpui::test]
    fn playback_owner_prevents_stale_view_stop(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        state.update(cx, |state, _| {
            state.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                30.0,
            )));
            let first = state.claim_player();
            let second = state.claim_player();
            assert!(state.player_owned(first).is_none());
            assert!(state.player_owned(second).is_some());
        });
    }

    #[gpui::test]
    fn only_user_actions_reset_worker_crash_circuit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        state.update(cx, |state, cx| {
            state.worker.crashes = MAX_CONSECUTIVE_CRASHES;
            // Window activation and queue-folder changes leave it open.
            state.refresh_all(cx);
            state.library_changed(
                &Changes {
                    queue: true,
                    ..Changes::default()
                },
                cx,
            );
            assert_eq!(state.worker.crashes, MAX_CONSECUTIVE_CRASHES);
            assert!(!state.worker.checking);
            // A user action that enqueued work closes it and checks the queue.
            state.kick_jobs(cx);
            assert_eq!(state.worker.crashes, 0);
            assert!(state.worker.checking);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn index_reconciliation_refreshes_retained_search_only_when_changed(cx: &mut TestAppContext) {
        use broscribe_core::{
            index::Index,
            schema::{self, Meeting, Source},
        };
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        state.update(cx, |s, cx| s.navigate(Route::Meetings, cx));
        let lib = state.read_with(cx, |s, _| s.library().clone());
        let root = lib.root().to_owned();
        let mut meeting =
            Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, schema::now());
        meeting.title = Some("Before".into());
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let observe = |cx: &mut TestAppContext| {
            let revision = Index::open_unmigrated(&root)
                .unwrap()
                .read_revision()
                .unwrap();
            state.update(cx, |s, cx| {
                s.reconcile_index(root.clone(), Some(revision), cx)
            });
            cx.run_until_parked();
            state.read_with(cx, |s, _| s.search().generation())
        };
        let first = state.update(cx, |s, cx| s.hold_search_for_test(cx));
        let generation = observe(cx);
        assert!(generation > first.generation());
        state.read_with(cx, |s, _| {
            assert_eq!(s.search().results()[0].title.as_deref(), Some("Before"))
        });
        assert_eq!(observe(cx), generation);
        broscribe_core::ops::with_index(&lib, |tx, index| {
            broscribe_core::ops::set_title(tx, index, &meeting.id, "After")
        })
        .unwrap();
        assert!(observe(cx) > generation);
        state.read_with(cx, |s, _| {
            assert_eq!(s.search().results()[0].title.as_deref(), Some("After"))
        });

        // On Today with a deferred Meetings search (generation == 0), initial
        // reconcile_index must still refresh Today/Review counts without starting Meetings search.
        let today_dir = tempfile::tempdir().unwrap();
        let today_state = new_state(cx, today_dir.path());
        today_state.update(cx, |s, cx| s.refresh_all(cx));
        cx.run_until_parked();
        let today_lib = today_state.read_with(cx, |s, _| s.library().clone());
        let today_root = today_lib.root().to_owned();
        let m2 = Meeting::new(
            today_lib.new_meeting_id().unwrap(),
            Source::Import,
            schema::now(),
        );
        broscribe_core::ops::with_index(&today_lib, |tx, index| {
            tx.create_meeting_dir(&m2)?;
            tx.save_meeting(&m2)?;
            index.upsert_meeting(tx, &m2)
        })
        .unwrap();
        let rev = Index::open_unmigrated(&today_root)
            .unwrap()
            .read_revision()
            .unwrap();
        let before_rev = today_state.read_with(cx, |s, _| s.meetings_revision());
        let refreshed = today_state.update(cx, |s, cx| {
            s.reconcile_index(today_root.clone(), Some(rev), cx)
        });
        cx.run_until_parked();
        assert!(
            refreshed,
            "initial reconcile_index on Today must refresh when search is deferred"
        );
        today_state.read_with(cx, |s, _| {
            assert_eq!(s.search().generation(), 0);
            assert!(s.meetings_revision() > before_rev);
            assert_eq!(s.meetings_count(), Some(1));
        });
    }

    #[gpui::test]
    fn review_count_without_index_is_zero(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        state.update(cx, |s, cx| s.refresh_review_count(cx));
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(s.review_count(), Some(0)));
        state.update(cx, |s, cx| {
            assert!(!s.apply_review_count(0, Ok(7), cx));
            assert_eq!(s.review_count(), Some(0));
        });
    }

    #[gpui::test]
    fn review_count_error_uses_words_without_the_library_path(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        state.update(cx, |s, cx| {
            let generation = s.review.generation;
            assert!(s.apply_review_count(
                generation,
                Err(broscribe_core::Error::Schema(
                    "/synthetic/private/library".into()
                )),
                cx,
            ));
            assert_eq!(
                s.review_count_error()
                    .unwrap()
                    .words_in(crate::i18n::Locale::EnUs),
                "BroScribe couldn't read its library data."
            );
            for locale in [crate::i18n::Locale::FrFr, crate::i18n::Locale::PtBr] {
                assert_eq!(
                    s.review_count_error().unwrap().words_in(locale),
                    crate::i18n::t_in(locale, crate::i18n::Key::FeedbackCauseLibrary)
                );
            }
        });
    }

    #[gpui::test]
    fn meetings_count_hides_missing_blocked_stale_and_failing_indices(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib_dir = dir.path().join("lib");
        assert_eq!(read_meetings_count(&lib_dir).unwrap(), None);
        let state = new_state(cx, dir.path());
        state.update(cx, |s, cx| s.refresh_meetings_count(cx));
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(s.meetings_count(), None));

        state.update(cx, |s, cx| {
            let generation = s.meetings.generation;
            assert!(!s.apply_meetings_count(generation.saturating_sub(1), Ok(Some(7)), cx));
            assert!(s.apply_meetings_count(generation, Ok(Some(4)), cx));
            assert_eq!(s.meetings_count(), Some(4));

            s.index_upgrade = IndexUpgrade::Updating;
            assert_eq!(s.meetings_count(), None);
            assert!(!s.apply_meetings_count(generation, Ok(Some(9)), cx));

            s.index_upgrade = IndexUpgrade::Ready;
            assert_eq!(s.meetings_count(), Some(4));
            assert!(s.apply_meetings_count(
                generation,
                Err(broscribe_core::Error::Schema("corrupt".into())),
                cx,
            ));
            assert_eq!(s.meetings_count(), None);
        });
    }

    #[gpui::test]
    fn job_progress_is_coalesced(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let tx = state.read_with(cx, |s, _| s.worker.sender());

        // A burst arriving at once is one UI update.
        tx.send(line(
            r#"{"event":"job_started","job_id":"j-000001","kind":"import"}"#,
        ));
        for i in 1..=100 {
            let json = format!(
                r#"{{"event":"progress","job_id":"j-000001","fraction":{},"message":"step {i}"}}"#,
                f64::from(i) / 200.0
            );
            tx.send(line(&json));
        }
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            let jobs = s.jobs();
            assert_eq!(jobs.ui_updates, 1);
            assert_eq!(jobs.active.len(), 1);
            assert_eq!(jobs.active[0].fraction, Some(0.5));
            assert_eq!(jobs.active[0].message.as_deref(), Some("step 100"));
        });

        // More lines within the interval wait for it.
        for i in 101..=150 {
            let json = format!(
                r#"{{"event":"progress","job_id":"j-000001","fraction":{}}}"#,
                f64::from(i) / 200.0
            );
            tx.send(line(&json));
        }
        tx.send(line(r#"{"event":"job_done","job_id":"j-000001"}"#));
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(s.jobs().ui_updates, 1));

        cx.executor()
            .advance_clock(PROGRESS_INTERVAL - Duration::from_millis(1));
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(s.jobs().ui_updates, 1));

        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            let jobs = s.jobs();
            assert_eq!(jobs.ui_updates, 2);
            assert!(jobs.active.is_empty());
            assert_eq!(jobs.completed, 1);
        });
    }

    #[gpui::test]
    fn a_batch_of_job_titles_scans_the_folders_once(cx: &mut TestAppContext) {
        #[cfg(debug_assertions)]
        use broscribe_core::library::{reset_read_counters, scan_meeting_folders_count};
        use broscribe_core::schema::{self, Meeting, Source};

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let (lib, tx) = state.read_with(cx, |s, _| (s.library().clone(), s.worker.sender()));
        let id = |n: u32| MeetingId::parse(&format!("m-00000{n}")).unwrap();
        lib.write(|tx| {
            for (n, title) in [(1, Some("Synthetic plan")), (2, None)] {
                let mut meeting = Meeting::new(id(n), Source::Import, schema::now());
                meeting.title = title.map(str::to_owned);
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
            }
            Ok(())
        })
        .unwrap();
        #[cfg(debug_assertions)]
        reset_read_counters();
        // The third meeting does not exist.
        for n in 1..=3 {
            tx.send(line(&format!(
                r#"{{"event":"job_failed","job_id":"j-00000{n}","kind":"enrich","meeting_id":"{}","message":"Synthetic failure"}}"#,
                id(n)
            )));
        }
        cx.run_until_parked();
        #[cfg(debug_assertions)]
        assert_eq!(scan_meeting_folders_count(), 1);
        state.read_with(cx, |s, _| {
            let titles = [1, 2, 3].map(|n| s.job_meeting_title(&id(n)));
            assert_eq!(titles, [Some("Synthetic plan"), Some(""), None]);
        });
        lib.write(|tx| {
            tx.update_meeting(&id(1), |meeting| {
                meeting.title = Some("Renamed plan".into());
                Ok(())
            })?;
            let recovered = Meeting::new(id(3), Source::Import, schema::now());
            tx.create_meeting_dir(&recovered)?;
            tx.save_meeting(&recovered)?;
            Ok(())
        })
        .unwrap();
        state.update(cx, |s, cx| s.resolve_job_meetings(cx));
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(s.job_meeting_title(&id(3)), Some("")));
        state.update(cx, |s, cx| {
            s.library_changed(
                &Changes {
                    index: true,
                    ..Default::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(s.job_meeting_title(&id(1)), Some("Renamed plan"))
        });
    }

    #[gpui::test]
    fn crashed_worker_is_reported(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let tx = state.read_with(cx, |s, _| s.worker.sender());
        tx.send(line(
            r#"{"event":"job_started","job_id":"j-000001","kind":"import"}"#,
        ));
        tx.send(WorkerMsg::Crashed("signal: 9 (SIGKILL)".into()));
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            let jobs = s.jobs();
            assert_eq!(jobs.worker, WorkerState::Restarting { crashes: 1 });
            assert!(jobs.active.is_empty());
            assert_eq!(jobs.last_crash.as_deref(), Some("signal: 9 (SIGKILL)"));
        });
        // The restart finds an empty queue and spawns nothing.
        cx.executor().advance_clock(CRASH_RESTART_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert!(!s.worker.is_running());
            assert_eq!(s.jobs().worker, WorkerState::Idle);
        });
    }

    /// Without an agent, a speaker recheck the worker put back to wait for
    /// a busy meeting (its `not_before`) starts the app's worker again by
    /// itself once due: one timer, no worker before it, none while the agent
    /// owns the queue, and none again once the job is done (no loop).
    #[gpui::test]
    fn waiting_recheck_wakes_the_local_worker_once_due(cx: &mut TestAppContext) {
        use std::cell::{Cell, RefCell};

        use broscribe_core::fsutil;
        use broscribe_core::learning;
        use broscribe_core::queue::{JOB_JSON, JobState, Queue};
        use broscribe_core::schema::{self, Meeting, ProcessingStatus, Source};
        use broscribe_pipeline::reidentify;
        use broscribe_platform::fakes::FakeProcessProbe;
        use chrono::TimeDelta;

        let dir = tempfile::tempdir().unwrap();
        // The app's worker, started on the test thread: its launches are
        // recorded, and the test reports its exit through the same channel.
        let launches: Rc<RefCell<Vec<Vec<OsString>>>> = Rc::default();
        let count = || launches.borrow().len();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let paths = crate::test_support::test_paths(dir.path());
        let data = paths.data_dir.clone();
        let config = Config::default();
        let model = config.profile.speaker_embedding.clone();
        let init =
            crate::test_support::app_init(paths, config, library, dir.path().join("broscribe"));
        let lib = init.library.clone();

        // A `done` meeting another job works on, and a naming's recheck
        // that a worker runs and puts back to wait for it.
        let mut meeting =
            Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, schema::now());
        meeting.processing.status = ProcessingStatus::Done;
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let other = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    "reprocess",
                    meeting.id.as_str(),
                    serde_json::json!({ "meeting_id": meeting.id }),
                )
            })
            .unwrap();
        let job = lib
            .write(|tx| learning::request(tx, &model, Some(&meeting.id)))
            .unwrap()
            .job_id;
        let probe = FakeProcessProbe::new(std::process::id());
        let run = || {
            for _ in 0..5 {
                if !queue.get(&job).unwrap().is_claimable() {
                    return;
                }
                let lease = queue.claim(&lib, &job, &probe).unwrap().unwrap();
                reidentify::run(
                    &lib,
                    &lease,
                    &data,
                    reidentify::MEETINGS_PER_RUN,
                    &mut |_| {},
                )
                .unwrap();
                lease.release(&lib).unwrap();
            }
        };
        run();
        let waiting = queue.get(&job).unwrap();
        assert_eq!(waiting.state, JobState::Queued);
        let due = waiting
            .not_before
            .expect("the recheck waits for the meeting");
        // The other job ends; nothing else is queued.
        lib.write(|tx| queue.set_state(tx, &other, JobState::Done, None))
            .unwrap();

        let state = cx.new(|cx| AppState::new(init, cx));
        state.update(cx, |s, _| {
            let launches = launches.clone();
            s.worker.set_launcher(move |_, args, _| {
                launches.borrow_mut().push(args.to_vec());
                Ok(())
            });
        });
        // Anchor fake time to the persisted deadline: filesystem/setup time
        // must not consume the interval this test advances explicitly.
        let start = due - TimeDelta::seconds(60);
        let elapsed = Rc::new(Cell::new(0_i64));
        state.update(cx, |s, _| {
            let elapsed = elapsed.clone();
            s.set_clock(move || start + TimeDelta::seconds(elapsed.get()));
        });
        let advance = |cx: &mut TestAppContext, secs: u64| {
            elapsed.set(elapsed.get() + secs as i64);
            cx.executor().advance_clock(Duration::from_secs(secs));
            cx.run_until_parked();
        };
        let wakeup = |cx: &mut TestAppContext| state.read_with(cx, |s, _| s.deferred_wakeup_at());
        let running = |cx: &mut TestAppContext| state.read_with(cx, |s, _| s.worker.is_running());

        state.update(cx, |s, cx| s.kick_jobs(cx));
        cx.run_until_parked();
        assert_eq!(wakeup(cx), Some(due));
        assert!(!running(cx));

        // The agent takes the queue over: its scheduler wakes the job, the
        // app's timer is gone and starts nothing.
        state.update(cx, |s, cx| s.set_local_jobs_allowed(false, cx));
        assert_eq!(wakeup(cx), None);
        advance(cx, 30);
        // The app runs the queue again: one timer for the same job.
        state.update(cx, |s, cx| s.set_local_jobs_allowed(true, cx));
        cx.run_until_parked();
        assert_eq!(wakeup(cx), Some(due));
        advance(cx, 29);
        assert!(!running(cx));
        assert_eq!(count(), 0, "no worker before the job is due");

        // Due: the worker starts without any user action.
        advance(cx, 2);
        assert!(running(cx));
        assert_eq!(wakeup(cx), None);
        assert_eq!(count(), 1);
        let library_arg = OsString::from(lib.root().as_os_str());
        assert_eq!(
            launches.borrow()[0],
            [
                OsString::from("--library"),
                library_arg,
                "queue".into(),
                "work".into(),
                "--json-progress".into(),
            ]
        );
        // The worker takes the job (its wall clock has reached the time
        // too), finishes it and exits.
        let mut stored = queue.get(&job).unwrap();
        stored.not_before = Some(schema::now() - TimeDelta::seconds(1));
        fsutil::write_json_atomic(&queue.job_dir(&job).join(JOB_JSON), &stored).unwrap();
        run();
        assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
        let tx = state.read_with(cx, |s, _| s.worker.sender());
        tx.send(WorkerMsg::Finished);
        cx.run_until_parked();
        assert!(!running(cx));
        // Nothing waits: no timer, and no worker started again.
        advance(cx, 120);
        assert_eq!(wakeup(cx), None);
        assert!(!running(cx));
        assert_eq!(count(), 1);
    }

    /// A job the app's worker failed with attempts left, without an agent,
    /// runs again by itself once its retry delay passed: the worker exits,
    /// one timer waits for the delay, and the next worker starts without
    /// any user action.
    #[gpui::test]
    fn failed_job_with_attempts_left_restarts_the_local_worker_after_its_delay(
        cx: &mut TestAppContext,
    ) {
        use std::cell::Cell;

        use broscribe_core::queue::{JobState, Queue};
        use broscribe_core::schema;
        use broscribe_platform::fakes::FakeProcessProbe;
        use chrono::TimeDelta;

        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(dir.path()),
                    Config::default(),
                    library,
                    dir.path().join("broscribe"),
                ),
                cx,
            )
        });
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let launches = Rc::new(Cell::new(0_usize));
        state.update(cx, |s, _| {
            let launches = launches.clone();
            s.worker.set_launcher(move |_, _, _| {
                launches.set(launches.get() + 1);
                Ok(())
            });
        });
        let running = |cx: &mut TestAppContext| state.read_with(cx, |s, _| s.worker.is_running());
        let wakeup = |cx: &mut TestAppContext| state.read_with(cx, |s, _| s.deferred_wakeup_at());

        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| queue.enqueue(tx, "import", "transient", serde_json::json!({})))
            .unwrap();
        state.update(cx, |s, cx| s.kick_jobs(cx));
        cx.run_until_parked();
        assert!(running(cx));
        assert_eq!(launches.get(), 1);

        // The worker fails the job once, transiently, and exits.
        let lease = queue
            .claim(&lib, &job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        lease.fail(&lib, "synthetic transient failure").unwrap();
        lease.release(&lib).unwrap();
        let failed = queue.get(&job).unwrap();
        assert_eq!((failed.state, failed.attempts), (JobState::Failed, 1));
        let retry_at = failed.updated_at + TimeDelta::from_std(jobs::retry_delay(1)).unwrap();
        // The app's wall clock follows the test executor's fake time.
        let start = schema::now();
        let elapsed = Rc::new(Cell::new(0_i64));
        state.update(cx, |s, _| {
            let elapsed = elapsed.clone();
            s.set_clock(move || start + TimeDelta::seconds(elapsed.get()));
        });
        let advance = |cx: &mut TestAppContext, secs: u64| {
            elapsed.set(elapsed.get() + secs as i64);
            cx.executor().advance_clock(Duration::from_secs(secs));
            cx.run_until_parked();
        };
        let tx = state.read_with(cx, |s, _| s.worker.sender());
        tx.send(WorkerMsg::Finished);
        cx.run_until_parked();
        assert!(!running(cx));
        assert_eq!(wakeup(cx), Some(retry_at), "one timer for the retry");

        advance(cx, 9);
        assert!(!running(cx));
        assert_eq!(launches.get(), 1, "no worker before the retry delay");
        advance(cx, 2);
        assert!(running(cx), "the retry starts the worker by itself");
        assert_eq!(launches.get(), 2);
        assert_eq!(wakeup(cx), None);
    }

    /// The agent repeats the running job's last event in every state
    /// snapshot: observers hear only of changes to the jobs shown.
    #[gpui::test]
    fn repeated_agent_progress_notifies_only_on_change(cx: &mut TestAppContext) {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.run_until_parked();
        let notified = Rc::new(Cell::new(0_usize));
        let _observer = cx.update(|cx| {
            let notified = notified.clone();
            cx.observe(&state, move |_, _| notified.set(notified.get() + 1))
        });
        let event = |job_id: &str, phase: &str| broscribe_ipc::JobProgress {
            job_id: job_id.into(),
            kind: "import".into(),
            meeting_id: None,
            phase: phase.into(),
            fraction: Some(0.5),
            failure_attempt: None,
            message: Some("Transcribing".into()),
            retention_stop: None,
        };
        let deliver = |cx: &mut TestAppContext, progress: &broscribe_ipc::JobProgress| {
            state.update(cx, |s, cx| s.daemon_progress(progress, cx));
            cx.run_until_parked();
        };

        let running = event("j-1", "progress");
        for _ in 0..3 {
            deliver(cx, &running);
        }
        assert_eq!(notified.get(), 1, "a repeated event changes nothing");
        // A job the app never showed is left waiting: nothing to update.
        deliver(cx, &event("j-2", "waiting"));
        assert_eq!(notified.get(), 1);
        deliver(cx, &event("j-1", "waiting"));
        assert_eq!(notified.get(), 2);
        deliver(cx, &event("j-1", "waiting"));
        assert_eq!(notified.get(), 2);
        state.read_with(cx, |s, _| assert!(s.jobs().active.is_empty()));
    }

    /// The agent reports its library as `display()` text, so U+FFFD may
    /// stand for bytes that aren't UTF-8 in a different folder: such a
    /// report never names the open library, even when the text is equal.
    #[test]
    fn an_agent_library_with_a_replacement_character_never_matches() {
        let open = std::env::temp_dir().join("lib-\u{FFFD}");
        assert!(open.is_absolute());
        assert!(agent_runs_elsewhere(&open, &open));
        let plain = std::env::temp_dir().join("lib-plain");
        assert!(!agent_runs_elsewhere(&plain, &plain));
        assert!(agent_runs_elsewhere(Path::new("lib-plain"), &plain));
        assert!(agent_runs_elsewhere(&open, &plain));
    }

    #[gpui::test]
    fn serialized_config_reloads_preserve_equal_revision_models_toml_and_sanitize_errors(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        std::fs::create_dir_all(&data_dir).unwrap();

        // Save baseline config with retired model id that migrates unless user models.toml overrides it.
        let mut base = Config::default();
        base.profile.asr = "whisper-base".into();
        base.save(&data_dir).unwrap();
        let base_rev = base.revision();

        // Reload with no models.toml -> retired `whisper-base` migrates in memory to `whisper-small`.
        let t1 = state.update(cx, |s, cx| s.reload_config_checked(cx));
        cx.run_until_parked();
        let loaded1 = futures::executor::block_on(t1).unwrap();
        assert_eq!(loaded1.revision(), base_rev);
        assert_eq!(loaded1.profile.asr, "whisper-small");
        assert_eq!(
            state.read_with(cx, |s, _| s.config().profile.asr.clone()),
            "whisper-small"
        );

        // Now add a user `models.toml` overriding `whisper-base` WITHOUT bumping config.revision().
        std::fs::write(
            data_dir.join("models.toml"),
            r#"[[model]]
id = "whisper-base"
roles = ["asr"]
runtime = "whisper"
languages = ["*"]
license = "MIT"
"#,
        )
        .unwrap();
        // Serialized reload picks up the equal-revision `models.toml` override.
        let t2 = state.update(cx, |s, cx| s.reload_config_checked(cx));
        cx.run_until_parked();
        let loaded2 = futures::executor::block_on(t2).unwrap();
        assert_eq!(loaded2.revision(), base_rev);
        assert_eq!(loaded2.profile.asr, "whisper-base");
        assert_eq!(
            state.read_with(cx, |s, _| s.config().profile.asr.clone()),
            "whisper-base"
        );

        // Delayed save completion with the stale equal-revision snapshot MUST NOT roll back
        // the newer `models.toml` override; it schedules a serialized reload instead.
        state.update(cx, |s, cx| s.apply_saved_config(loaded1.clone(), cx));
        cx.run_until_parked();
        assert_eq!(
            state.read_with(cx, |s, _| s.config().profile.asr.clone()),
            "whisper-base",
            "delayed equal-revision save must never roll back newer models.toml state"
        );

        // Malformed config returns sanitized `ConfigReloadError` without raw path or TOML leaks.
        std::fs::write(data_dir.join("config.toml"), "[broken = \nsecret_token_xyz").unwrap();
        let t_err = state.update(cx, |s, cx| s.reload_config_checked(cx));
        cx.run_until_parked();
        let err = futures::executor::block_on(t_err).unwrap_err();
        assert!(!err.code.is_empty());
        assert!(
            !err.user_text
                .contains(&data_dir.to_string_lossy().to_string()),
            "error must not leak data_dir path: {}",
            err.user_text
        );
        assert!(
            !err.user_text.contains("secret_token_xyz"),
            "error must not leak raw TOML content: {}",
            err.user_text
        );
    }

    #[gpui::test]
    fn config_waiters_use_the_accepted_save_but_updater_honors_a_revision_reset(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let mut saved = Config::default();
        saved.save(&data).unwrap();
        let first = state.update(cx, |s, cx| s.reload_config_checked(cx));
        while cx.dispatcher.tick(true) {}
        saved.profile.asr = "whisper-small".into();
        saved.save(&data).unwrap();
        state.update(cx, |s, cx| s.apply_saved_config(saved.clone(), cx));
        cx.run_until_parked();
        assert_eq!(futures::executor::block_on(first).unwrap(), saved);

        std::fs::write(Config::path(&data), "[updates]\nenabled = false\n").unwrap();
        let current = state.update(cx, |s, cx| s.reload_config_checked(cx));
        let disk = state.update(cx, |s, cx| s.reload_disk_config(cx));
        cx.run_until_parked();
        assert_eq!(futures::executor::block_on(current).unwrap(), saved);
        assert!(!futures::executor::block_on(disk).unwrap().updates.enabled);
    }

    #[gpui::test]
    fn queued_config_waiter_is_not_failed_by_earlier_in_flight_failure(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        std::fs::create_dir_all(&data_dir).unwrap();

        // Start a first reload while config.toml is malformed.
        std::fs::write(data_dir.join("config.toml"), "[broken").unwrap();
        let first = state.update(cx, |s, cx| s.reload_config_checked(cx));
        // Finish the disk read but keep its foreground callback queued.
        while cx.dispatcher.tick(true) {}
        let second = state.update(cx, |s, cx| s.reload_config_checked(cx));
        std::fs::write(
            data_dir.join("config.toml"),
            "default_language = \"fr-FR\"\n",
        )
        .unwrap();
        cx.run_until_parked();
        assert!(futures::executor::block_on(first).is_err());
        let second_cfg = futures::executor::block_on(second)
            .expect("second waiter (waiter_gen > started_gen) must resolve from the second read");
        assert_eq!(second_cfg.default_language.as_deref(), Some("fr-FR"));
    }

    #[gpui::test]
    fn window_activated_skips_redundant_catalog_refresh_when_data_dir_is_watched(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeLibraryWatcher;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let list_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_cli = Arc::clone(&list_calls);
        let paths = crate::test_support::test_paths(dir.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let mut init = crate::test_support::app_init(
            paths,
            Config::default(),
            library,
            dir.path().join("broscribe"),
        );
        init.cli = crate::test_support::fake_runner(dir.path().join("lib"), move |req, _| {
            if req.full_joined().contains("models list") {
                calls_for_cli.fetch_add(1, Ordering::SeqCst);
            }
            Ok(serde_json::json!({
                "models": [{"id": "parakeet-tdt-0.6b-v3", "display_name": "Parakeet", "roles": ["asr"], "state": "installed"}],
                "profile_models": ["parakeet-tdt-0.6b-v3"]
            }))
        });
        let state = cx.new(|cx| AppState::new(init, cx));
        let watcher = FakeLibraryWatcher::default();
        state.update(cx, |s, cx| s.attach_watcher(&watcher, cx).unwrap());
        assert!(state.read_with(cx, |s, _| s.data_dir_watched()));

        // Progress ticks and multiple missing names share one stale-cache refresh.
        state.update(cx, |s, cx| {
            s.invalidate_model_display_names();
            for id in ["acorn", "clover", "acorn", "clover"] {
                s.ensure_model_display_name(id, cx);
            }
        });
        cx.run_until_parked();
        assert_eq!(list_calls.load(Ordering::SeqCst), 1);
        state.read_with(cx, |s, _| {
            assert!(!s.model_display_names.stale);
            assert!(s.model_display_names.pending_ids.is_empty());
            assert_eq!(s.model_display_names.failed.len(), 2);
        });

        // Activating the main window while data_dir is watched must NOT trigger
        // another `models list` refresh.
        state.update(cx, |s, cx| s.window_activated(cx));
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(list_calls.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn hidden_text_search_defers_off_route_and_reruns_on_enter_meetings(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let search_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_cli = Arc::clone(&search_calls);
        let paths = crate::test_support::test_paths(dir.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let meeting = broscribe_core::schema::Meeting::new(
            library.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let mut init = crate::test_support::app_init(
            paths,
            Config::default(),
            library,
            dir.path().join("broscribe"),
        );
        init.cli = crate::test_support::fake_runner(dir.path().join("lib"), move |req, _| {
            if req.full_joined().contains("search") {
                calls_for_cli.fetch_add(1, Ordering::SeqCst);
            }
            Ok(serde_json::json!({ "results": [], "next_cursor": null }))
        });
        let state = cx.new(|cx| AppState::new(init, cx));

        // Start a text search on Meetings.
        state.update(cx, |s, cx| {
            s.navigate(Route::Meetings, cx);
            s.search_meetings(
                SearchQuery {
                    text: Some("synthetic".into()),
                    ..SearchQuery::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(search_calls.load(Ordering::SeqCst), 1);

        // Navigate away to Today; library changes must defer the text search.
        state.update(cx, |s, cx| {
            s.navigate(Route::Today, cx);
            s.library_changed(
                &Changes {
                    index: true,
                    ..Changes::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            search_calls.load(Ordering::SeqCst),
            1,
            "off-route text search must not spawn a cold search subprocess"
        );
        assert!(state.read_with(cx, |s, _| s.search_refresh_pending));

        // Returning to Meetings runs the deferred refresh once.
        state.update(cx, |s, cx| s.navigate(Route::Meetings, cx));
        cx.run_until_parked();
        assert_eq!(search_calls.load(Ordering::SeqCst), 2);
        assert!(!state.read_with(cx, |s, _| s.search_refresh_pending));

        // Speaker rechecks, review settings and imports defer it too.
        let import = |s: &mut AppState, cx: &mut Context<AppState>| {
            let runs = crate::views::import_sheet::ImportRuns::global(cx);
            let request = crate::views::import_sheet::ImportRequest {
                kind: broscribe_core::schema::ImportKind::Meeting,
                path: "/synthetic/one.wav".into(),
                handling: broscribe_core::schema::Handling::Copy,
                language: None,
                title: None,
                date: None,
                participants: Vec::new(),
                manifest: false,
            };
            s.start_imports(vec![request], &runs, cx);
        };
        let review = |s: &mut AppState, cx: &mut Context<AppState>| {
            let mut config = s.config().clone();
            config.set_review_min_speech_s(9.0).unwrap();
            s.set_config(config, cx);
        };
        type Refresh<'a> = &'a dyn Fn(&mut AppState, &mut Context<AppState>);
        let refreshes: [(&str, Refresh<'_>); 3] = [
            ("recheck", &|s, cx| s.recheck_committed(cx)),
            ("review setting", &review),
            ("import", &import),
        ];
        for (index, (what, refresh)) in refreshes.into_iter().enumerate() {
            state.update(cx, |s, cx| s.navigate(Route::Today, cx));
            state.update(cx, refresh);
            cx.run_until_parked();
            assert_eq!(search_calls.load(Ordering::SeqCst), 2 + index, "{what}");
            state.update(cx, |s, cx| s.navigate(Route::Meetings, cx));
            cx.run_until_parked();
            assert_eq!(search_calls.load(Ordering::SeqCst), 3 + index, "{what}");
        }
    }

    #[gpui::test]
    fn off_route_default_meetings_query_defers_until_meetings_is_shown(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let lib = state.read_with(cx, |s, _| s.library().clone());
        let mut meeting = broscribe_core::schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.title = Some("Deferred meeting".into());
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();

        state.update(cx, |s, cx| s.refresh_all(cx));
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert!(
                s.search().results().is_empty(),
                "default Meetings query must defer while off-route"
            );
            assert!(s.search_refresh_pending);
        });

        state.update(cx, |s, cx| s.navigate(Route::Meetings, cx));
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(s.search().results().len(), 1);
            assert_eq!(
                s.search().results()[0].title.as_deref(),
                Some("Deferred meeting")
            );
            assert!(!s.search_refresh_pending);
        });
    }

    #[gpui::test]
    fn discard_abandoned_setup_imports_skips_cli_when_absent_and_falls_back_when_needed(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::queue::{IMPORT_KIND, JobId, Queue, RECORD_FINAL_KIND};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let run_case = |cx: &mut TestAppContext, setup: &dyn Fn(&Library)| -> usize {
            let dir = tempfile::tempdir().unwrap();
            let paths = crate::test_support::test_paths(dir.path());
            let lib = Library::open(dir.path().join("lib")).unwrap();
            setup(&lib);
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let init =
                crate::test_support::app_init_fake(paths, Config::default(), lib, move |req, _| {
                    if req.args.iter().any(|arg| arg == "discard-setup") {
                        seen.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(serde_json::json!({ "discarded": [] }))
                });
            let state = cx.new(|cx| AppState::new(init, cx));
            state.read_with(cx, |s, cx| s.discard_abandoned_setup_imports(cx));
            cx.run_until_parked();
            calls.load(Ordering::SeqCst)
        };

        // 1. No .queue directory at all -> skip CLI.
        assert_eq!(run_case(cx, &|_| {}), 0);

        // 2. .queue exists with only non-setup jobs -> skip CLI.
        assert_eq!(
            run_case(cx, &|lib| {
                let queue = Queue::open(lib.root()).unwrap();
                lib.write(|tx| {
                    queue.enqueue(tx, RECORD_FINAL_KIND, "k1", serde_json::json!({}))?;
                    queue.enqueue(
                        tx,
                        IMPORT_KIND,
                        "k2",
                        serde_json::json!({ "path": "/synthetic/a.wav" }),
                    )?;
                    Ok(())
                })
                .unwrap();
            }),
            0
        );

        // 3. Setup import candidate present -> run CLI.
        assert_eq!(
            run_case(cx, &|lib| {
                let queue = Queue::open(lib.root()).unwrap();
                lib.write(|tx| {
                    queue.enqueue(
                        tx,
                        IMPORT_KIND,
                        "k-setup",
                        serde_json::json!({
                            "path": "/synthetic/setup.wav",
                            "setup_session": ["/synthetic/data", "s1"]
                        }),
                    )?;
                    Ok(())
                })
                .unwrap();
            }),
            1
        );

        // 4. Corrupt/unreadable job record in .queue -> fall back to CLI.
        assert_eq!(
            run_case(cx, &|lib| {
                let bad_job = lib
                    .root()
                    .join(broscribe_core::paths::QUEUE_DIR)
                    .join(JobId::for_key(IMPORT_KIND, "corrupt").as_str());
                std::fs::create_dir_all(&bad_job).unwrap();
                std::fs::write(bad_job.join(broscribe_core::queue::JOB_JSON), b"{bad json")
                    .unwrap();
            }),
            1
        );
    }

    #[gpui::test]
    fn held_positive_queue_scan_and_installed_disconnect_never_start_local_worker(
        cx: &mut TestAppContext,
    ) {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use broscribe_core::queue::Queue;
        use broscribe_ipc::{Call, Event, IpcError};
        use broscribe_platform::AgentServiceStatus;
        use broscribe_platform::fakes::FakeAutostart;

        struct KickCounter(AtomicUsize);
        impl crate::daemon::Transport for KickCounter {
            fn subscribe(
                &self,
            ) -> std::result::Result<Box<dyn crate::daemon::EventStream>, IpcError> {
                Err(IpcError::new("unused", "unused"))
            }
            fn call(&self, call: Call) -> std::result::Result<serde_json::Value, IpcError> {
                if matches!(call, Call::KickQueue) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
                Ok(serde_json::Value::Null)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let lib = state.read_with(cx, |s, _| s.library().clone());
        let transport = Arc::new(KickCounter(AtomicUsize::new(0)));
        let daemon = cx.update(|cx| crate::daemon::DaemonClient::detached(transport.clone(), cx));
        let service = Arc::new(FakeAutostart::default());
        *service.agent_status.lock().unwrap() = Some(AgentServiceStatus::NotInstalled);
        let agent = cx.new(|cx| {
            let mut starter = crate::launch::AgentStarter::with_autostart(
                state.clone(),
                daemon.clone(),
                Some(service.clone()),
                cx,
            );
            starter.set_endpoint_probe(|_| false);
            starter
        });
        let launches = Rc::new(Cell::new(0_usize));
        state.update(cx, |s, cx| {
            let launches = launches.clone();
            s.worker.set_launcher(move |_, _, _| {
                launches.set(launches.get() + 1);
                Ok(())
            });
            s.attach_daemon(daemon.clone(), cx);
            s.attach_agent_starter(&agent);
        });

        // Initial probe sees NotInstalled -> local fallback allowed.
        agent.update(cx, |a, cx| a.refresh_service(cx));
        cx.run_until_parked();
        assert!(state.read_with(cx, |s, _| s.local_jobs_allowed()));

        // Enqueue a job and hold a positive queue scan across daemon connect.
        let queue = Queue::open(lib.root()).unwrap();
        lib.write(|tx| queue.enqueue(tx, "import", "pending-1", serde_json::json!({})))
            .unwrap();
        let (release_scan, scan_gate) = futures::channel::oneshot::channel();
        state.update(cx, |s, cx| {
            s.worker.push_check_gate(scan_gate);
            s.kick_jobs(cx);
        });
        while cx.dispatcher.tick(true) {}

        // Service is installed and daemon connects before the held scan finishes.
        *service.agent_status.lock().unwrap() = Some(AgentServiceStatus::Stopped);
        daemon.update(cx, |d, cx| d.received(Event::ShowMainWindow, cx));
        release_scan.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(
            launches.get(),
            0,
            "positive scan must not spawn after daemon connected"
        );
        assert!(!state.read_with(cx, |s, _| s.local_jobs_allowed()));

        // Daemon disconnects while service remains installed (Stopped): local worker stays forbidden.
        daemon.update(cx, |d, cx| d.lost(None, cx));
        cx.run_until_parked();
        assert!(!state.read_with(cx, |s, _| s.local_jobs_allowed()));
        assert_eq!(
            agent.read_with(cx, |a, _| a.status().clone()),
            crate::launch::AgentStartStatus::Stopped
        );
        state.update(cx, |s, cx| s.kick_jobs(cx));
        cx.run_until_parked();
        assert_eq!(
            launches.get(),
            0,
            "stopped installed service must not fall back to local worker"
        );

        // Service is uninstalled while app stays open; window activation refreshes ownership.
        *service.agent_status.lock().unwrap() = Some(AgentServiceStatus::NotInstalled);
        agent.update(cx, |a, cx| a.refresh_service(cx));
        cx.run_until_parked();
        assert!(state.read_with(cx, |s, _| s.local_jobs_allowed()));
        assert_eq!(
            launches.get(),
            1,
            "uninstalling service restores local fallback without restart"
        );

        // Crash retry timer routed through process_jobs kicks daemon instead of spawning locally
        // if the daemon takes over during CRASH_RESTART_DELAY.
        let tx = state.read_with(cx, |s, _| s.worker.sender());
        tx.send(WorkerMsg::Crashed("exit 1".into()));
        cx.run_until_parked();
        daemon.update(cx, |d, cx| d.received(Event::ShowMainWindow, cx));
        cx.executor().advance_clock(CRASH_RESTART_DELAY);
        cx.run_until_parked();
        assert_eq!(
            launches.get(),
            1,
            "crash retry must not spawn after daemon connects"
        );
        assert_eq!(
            state.read_with(cx, |s, _| s.jobs.worker.clone()),
            WorkerState::Idle
        );
        let kicks_before_rerun = transport.0.load(Ordering::SeqCst);

        // Post-worker rerun also routes through process_jobs.
        daemon.update(cx, |d, cx| d.lost(None, cx));
        cx.run_until_parked();
        assert_eq!(launches.get(), 2);
        state.update(cx, |s, cx| s.kick_jobs(cx)); // queues rerun on running worker
        // Daemon connects directly without emitting an event (exercises live ownership check).
        daemon.update(cx, |d, _| d.connected = true);
        tx.send(WorkerMsg::Finished);
        cx.run_until_parked();
        assert_eq!(
            launches.get(),
            2,
            "rerun must kick daemon instead of starting local worker"
        );
        assert!(transport.0.load(Ordering::SeqCst) > kicks_before_rerun);
    }

    #[gpui::test]
    fn kick_during_empty_or_failed_queue_scan_triggers_fresh_pass_and_starts_worker(
        cx: &mut TestAppContext,
    ) {
        use std::cell::Cell;

        use broscribe_core::queue::Queue;

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let lib = state.read_with(cx, |s, _| s.library().clone());
        let launches = Rc::new(Cell::new(0_usize));
        state.update(cx, |s, _| {
            let launches = launches.clone();
            s.worker.set_launcher(move |_, _, _| {
                launches.set(launches.get() + 1);
                Ok(())
            });
        });

        // 1. Held empty post-worker scan followed by enqueue + coalesced kicks.
        let (release_empty, empty_gate) = futures::channel::oneshot::channel();
        state.update(cx, |s, cx| {
            s.worker.push_check_gate(empty_gate);
            s.check_queue(false, cx);
        });
        // Complete the background empty-queue read before enqueueing new work.
        while cx.dispatcher.tick(true) {}
        let queue = Queue::open(lib.root()).unwrap();
        lib.write(|tx| queue.enqueue(tx, "import", "late-job", serde_json::json!({})))
            .unwrap();
        state.update(cx, |s, cx| {
            s.kick_jobs(cx);
            s.kick_jobs(cx);
        });
        release_empty.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(
            launches.get(),
            1,
            "kick arriving during an empty scan must trigger one fresh pass"
        );

        // Finish the worker and test the scan-error variant.
        let tx = state.read_with(cx, |s, _| s.worker.sender());
        tx.send(WorkerMsg::Finished);
        cx.run_until_parked();
        assert_eq!(launches.get(), 1);

        // 2. Held failing queue scan followed by queue recovery + kick.
        let queue_dir = lib.root().join(broscribe_core::paths::QUEUE_DIR);
        std::fs::remove_dir_all(&queue_dir).unwrap();
        std::fs::write(&queue_dir, b"not a directory").unwrap();
        let (release_err, err_gate) = futures::channel::oneshot::channel();
        state.update(cx, |s, cx| {
            s.worker.push_check_gate(err_gate);
            s.check_queue(false, cx);
        });
        while cx.dispatcher.tick(true) {}
        std::fs::remove_file(&queue_dir).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        lib.write(|tx| queue.enqueue(tx, "import", "after-err", serde_json::json!({})))
            .unwrap();
        state.update(cx, |s, cx| s.kick_jobs(cx));
        release_err.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(
            launches.get(),
            2,
            "kick arriving during a failing scan must still trigger one fresh pass"
        );
    }

    #[gpui::test]
    fn deleted_meeting_and_revoked_generation_watches_end_silently_while_transient_errors_retry(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;

        #[cfg(debug_assertions)]
        use broscribe_core::library::{reset_read_counters, scan_meeting_folders_count};
        use broscribe_core::queue::{ENRICH_KIND, JOB_JSON, JobState, Queue, REVOKED};

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let lib = state.read_with(cx, |s, _| s.library().clone());
        let notices = Rc::new(RefCell::new(Vec::<String>::new()));
        let seen = notices.clone();
        state.update(cx, |s, _| {
            s.set_generation_sink(Rc::new(move |notice, _, _| {
                seen.borrow_mut()
                    .push(notice.watched.meeting_id.to_string());
            }));
        });

        // 1. Deleted meeting (both job and meeting folder absent) ends silently with zero warnings.
        let deleted_id = lib.new_meeting_id().unwrap();
        let deleted_job = crate::generation::GenerationTarget::Summary.job_id(&deleted_id);
        let (log, _guard) = crate::test_support::LogCapture::start();
        state.update(cx, |s, cx| {
            s.watch_generation(
                deleted_job,
                WatchedJob {
                    generation_run: None,
                    meeting_id: deleted_id,
                    target: crate::generation::GenerationTarget::Summary,
                    baseline: None,
                    failures_before: 0,
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(state.read_with(cx, |s, _| s.generations().is_empty()));
        assert!(notices.borrow().is_empty());
        assert!(
            !log.text().contains("reading a generation job"),
            "deleted meeting must not log repeated warnings: {}",
            log.text()
        );
        // Subsequent check does zero meeting scans because the watch ended.
        #[cfg(debug_assertions)]
        reset_read_counters();
        state.update(cx, |s, cx| s.check_generations(cx));
        cx.run_until_parked();
        #[cfg(debug_assertions)]
        assert_eq!(scan_meeting_folders_count(), 0);

        // 2. Revoked failed job (before folder cleanup) also ends silently without failure notice.
        let revoked_id = lib.new_meeting_id().unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let revoked_job = lib
            .write(|tx| {
                let id =
                    queue.enqueue(tx, ENRICH_KIND, revoked_id.as_str(), serde_json::json!({}))?;
                let mut job = queue.get(&id)?;
                job.state = JobState::Failed;
                job.attempts = broscribe_core::queue::MAX_ATTEMPTS;
                job.error = Some(REVOKED.into());
                broscribe_core::fsutil::write_json_atomic(
                    &queue.job_dir(&id).join(JOB_JSON),
                    &job,
                )?;
                Ok(id)
            })
            .unwrap();
        state.update(cx, |s, cx| {
            s.watch_generation(
                revoked_job,
                WatchedJob {
                    generation_run: None,
                    meeting_id: revoked_id,
                    target: crate::generation::GenerationTarget::Summary,
                    baseline: None,
                    failures_before: 0,
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(state.read_with(cx, |s, _| s.generations().is_empty()));
        assert!(notices.borrow().is_empty());

        // 3. Transient unreadable job record stays watched so a later read can recover.
        let transient_id = lib.new_meeting_id().unwrap();
        let transient_job = crate::generation::GenerationTarget::Summary.job_id(&transient_id);
        let bad_dir = queue.job_dir(&transient_job);
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join(JOB_JSON), b"{corrupt").unwrap();
        state.update(cx, |s, cx| {
            s.watch_generation(
                transient_job.clone(),
                WatchedJob {
                    generation_run: None,
                    meeting_id: transient_id,
                    target: crate::generation::GenerationTarget::Summary,
                    baseline: None,
                    failures_before: 0,
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            state.read_with(cx, |s, _| s.generations().is_watching(&transient_job)),
            "transient read errors must keep the watch active"
        );

        // 4. An unmounted/missing library root must stay retryable rather than
        // being mistaken for a permanently deleted meeting.
        let unmounted_dir = tempfile::tempdir().unwrap();
        let unmounted_root = unmounted_dir.path().join("removable-lib");
        let unmounted_lib = Library::open(&unmounted_root).unwrap();
        let unmounted_id = unmounted_lib.new_meeting_id().unwrap();
        let unmounted_job = crate::generation::GenerationTarget::Summary.job_id(&unmounted_id);
        let unmounted_state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(unmounted_dir.path()),
                    Config::default(),
                    unmounted_lib,
                    unmounted_dir.path().join("no-cli"),
                ),
                cx,
            )
        });
        std::fs::remove_dir_all(&unmounted_root).unwrap();
        unmounted_state.update(cx, |s, cx| {
            s.watch_generation(
                unmounted_job.clone(),
                WatchedJob {
                    generation_run: None,
                    meeting_id: unmounted_id,
                    target: crate::generation::GenerationTarget::Summary,
                    baseline: None,
                    failures_before: 0,
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            unmounted_state.read_with(cx, |s, _| s.generations().is_watching(&unmounted_job)),
            "missing library root (unmounted volume) must keep the generation watch active"
        );
    }

    #[gpui::test]
    fn closed_main_window_pauses_meetings_searches_and_reopen_refreshes_once(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};

        let dir = tempfile::tempdir().unwrap();
        let search_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_cli = Arc::clone(&search_calls);
        let paths = crate::test_support::test_paths(dir.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let meeting = broscribe_core::schema::Meeting::new(
            library.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let mut init = crate::test_support::app_init(
            paths,
            Config::default(),
            library,
            dir.path().join("broscribe"),
        );
        init.cli = crate::test_support::fake_runner(dir.path().join("lib"), move |req, _| {
            if req.full_joined().contains("search") {
                calls_for_cli.fetch_add(1, Ordering::SeqCst);
            }
            Ok(serde_json::json!({ "results": [], "next_cursor": null }))
        });
        cx.update(crate::ui::theme::init);
        let state = cx.new(|cx| AppState::new(init, cx));
        let deps = crate::views::setup::SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };

        // Open main window on Meetings and run a text search.
        let window = cx.add_window(|window, cx| {
            crate::ui::MainWindow::new(state.clone(), deps.clone(), window, cx)
        });
        state.update(cx, |s, cx| {
            s.navigate(Route::Meetings, cx);
            s.search_meetings(
                SearchQuery {
                    text: Some("synthetic".into()),
                    ..SearchQuery::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(search_calls.load(Ordering::SeqCst), 1);

        // Close the main window while staying on Route::Meetings; multiple library
        // changes must run zero searches.
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(!cx.update(|cx| crate::ui::main_window_is_open(cx)));
        for _ in 0..3 {
            state.update(cx, |s, cx| {
                s.library_changed(
                    &Changes {
                        index: true,
                        ..Changes::default()
                    },
                    cx,
                );
            });
            cx.run_until_parked();
        }
        assert_eq!(
            search_calls.load(Ordering::SeqCst),
            1,
            "closed main window must not rerun Meetings text searches"
        );
        assert!(state.read_with(cx, |s, _| s.search_refresh_pending));

        // Reopening the main window runs the deferred search exactly once.
        let reopened = cx.add_window(|window, cx| {
            crate::ui::MainWindow::new(state.clone(), deps.clone(), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            search_calls.load(Ordering::SeqCst),
            2,
            "reopening the main window must run exactly one refresh"
        );
        assert!(!state.read_with(cx, |s, _| s.search_refresh_pending));

        // Closing the window while a search is in flight cancels it, and
        // closing under Settings still refreshes once on reopen when uncovered.
        let _held = state.update(cx, |s, cx| {
            let job = s.hold_search_query_for_test(
                SearchQuery {
                    text: Some("synthetic".into()),
                    ..SearchQuery::default()
                },
                cx,
            );
            s.cover_search(true, cx);
            job
        });
        assert!(state.read_with(cx, |s, _| s.search().loading().is_some()));
        reopened
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(
            state.read_with(cx, |s, _| s.search().loading().is_none()),
            "closing the last main window must cancel in-flight searches"
        );
        assert!(state.read_with(cx, |s, _| s.search_refresh_pending));
        state.update(cx, |s, cx| {
            s.library_changed(
                &Changes {
                    index: true,
                    ..Changes::default()
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(search_calls.load(Ordering::SeqCst), 2);
        let _reopened_after_settings = cx.add_window(|window, cx| {
            crate::ui::MainWindow::new(state.clone(), deps.clone(), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            search_calls.load(Ordering::SeqCst),
            3,
            "reopening after closing under Settings must uncover and refresh once"
        );
        assert!(!state.read_with(cx, |s, _| s.search_refresh_pending));
    }
}
