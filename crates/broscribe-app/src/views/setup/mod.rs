//! The setup assistant (design §4.1; plan §4.6, §8 items 1, 11, 16, 18, 19,
//! 22).
//!
//! Four essentials and optional steps use the existing saved step
//! IDs. Language and speech model covers both `languages` and `models`.
//!
//! Microphone capture runs in the installed helper, or in the app only when
//! no helper is installed; model work runs in a CLI child (`setup voice
//! --check-recording`, `setup voice --from-file`, `setup try --from-file`).
//! Captures are bounded (45 s passage, 25 s confirmation reading, 25 s Try
//! it, 2 s microphone check), carry a generation id so the result of a
//! cancelled or superseded capture is dropped, live in a 0700 temp dir under
//! the cache folder named for this app process (removed on completion,
//! cancel and close; folders of earlier processes removed by
//! [`remove_orphan_capture_dirs`]), and pause app playback first. A capture
//! keeps the device it was recorded on (the helper names the one it opened),
//! which is what the enrollment records; a sample recorded on the default
//! microphone stores no device. Device opens and stops run off the
//! UI thread, and drawing the meter never locks the audio buffer. The meter
//! redraws at most 10 times a second and only when what it shows changed
//! (level, clipping or elapsed second), so elapsed time also advances in
//! silence.
//! Closing the assistant stops its capture and its Accessibility polling.
//! Cancellations of helper captures are tracked app-wide in [`SetupRuns`], so
//! quitting waits (bounded) for them to end even after their assistant
//! closed, and never touches a recording.
//!
//! First-recording check (design §4.1): recording 1 (the reading) goes to
//! `setup voice --check-recording --from-file <copy> --session <cache-id>`
//! off the UI thread before recording 2 (the optional phrase) or its skip
//! is offered. The child receives a 0600 copy under
//! `setup-capture/<cache-id>`; the original clip stays with the check task
//! and becomes the held passage clip only when the reply says
//! `ready` (enough speech for the enrollment's parts, not an identity
//! guarantee). The check's `--session` places the copy only; it is never an
//! enrollment token. Cancel, Read again, navigation, close and quit drop the
//! check: its late reply is ignored, its child is killed and reaped, then
//! its session folder is removed, chained with the pending cancellation so
//! the kill never reaches a later child.
//!
//! Enrollment tokens (plan items 19, 22): the app writes a fresh session id
//! to `config.setup.voice_session` inside `Library::write` before spawning
//! `broscribe setup voice --from-file … --session <id> --keep-as-enrollment`;
//! the child commits only if the id still matches under the same lock.
//! Cancel / supersede / close clear the id under the lock first, then kill
//! and reap the setup child; if the child had already committed (new
//! enrollment voiceprint IDs appeared), enrollment is reported as completed.
//!
//! Inconclusive confirmation check: a submission with the confirmation
//! reading passes `--report-unconfirmed`, and recording 1 itself moves
//! through preparation into the job (RAM only; the child receives its own
//! private copy). Only a typed `confirmation_unconfirmed` reply of the
//! current job gives it back: a comparison below its threshold, less
//! detected speech than `CONFIRM_MIN_SPEECH_S` (`too_short`), or enough
//! speech the model could not use (`unusable`); the last two carry the
//! measured seconds and no score. It comes back as ready with the reply's
//! own reading warnings, and offers three explicit
//! choices: record the phrase again (recording 1 is not recorded again),
//! save recording 1 without the phrase through the normal skip submission,
//! or discard it and read again. Nothing is saved before a choice; cancel,
//! supersede, a late reply, navigation, close and quit drop the held clip.
//! The finished job's token clear and folder removal join the pending
//! cancellation chain, so the next job prepares after them.
//!
//! First run and Settings share one standalone setup window. The window
//! removes itself after [`SetupEvent::Closed`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::ui::kit::Button;
use crate::ui::kit::Input;
use broscribe_core::config::{
    CONFIRM_MAX_CAPTURE_S, CONFIRM_MIN_SPEECH_S, CONFIRM_TARGET_CAPTURE_S, Config, Retention,
};
use broscribe_core::names::validate_name;
use broscribe_core::schema::{Handling, VoiceprintKind};
use broscribe_core::{Library, MeetingId};
use broscribe_ipc::{Call, IpcError};
use broscribe_platform::devices::{is_known_pair, recording_pair};
use broscribe_platform::system::NotificationAuthorization;
use broscribe_platform::{
    AudioDevice, CaptureSession, HostPlatform, InputChannel, MicCapture, MicChunk, PcmSink,
    SettingsPane, SystemInfo, SystemSettingsOpener,
};
use broscribe_platform_native::NativePlatform;
use broscribe_platform_native::ipc::{ANSWER_TIMEOUT, Client, Endpoint};
use futures::FutureExt as _;
use futures::channel::oneshot;
use futures::future::Shared;
use gpui::component::input::{InputEvent, InputState};
use gpui::component::{ActiveTheme as _, Disableable as _};
use gpui::prelude::FluentBuilder as _;
#[cfg(test)]
use gpui::px;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable as _, FontWeight, Global, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
};
use serde_json::Value;

#[cfg(test)]
use super::settings::parse_models_list;
use super::settings::{
    ChoiceGroup, ModelRow, PullCancel, PullState, RetentionGuard, RetentionTrigger, args, choice,
    error_line, mark_setup_completed, mark_step, muted, reload_config, request_retention_change,
    required_profile_models, retention_days_text, row, spawn_pull, storage_section, update_config,
};
use crate::daemon::DaemonEvent;
use crate::i18n::{self, Key, Locale};
use crate::jobs::activity::{DownloadActivity, DownloadName, DownloadRow};
use crate::jobs::{
    ChildKind, ChildrenStopping, CliError, CliRunner, core_user_text_in, failure_text,
    io_cause_key, sentence, unsendable_path,
};
use crate::launch::{AgentRecovery, AgentStartStatus};
use crate::model_catalog::{AsrTestState, DownloadFailure};
use crate::state::{AppEvent, AppState, Route, SettingsPage};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, text_line};
use crate::ui::{assets, kit};
use crate::views::providers::{ProviderScope, ProvidersView};
use crate::views::settings::role_label_in;

mod render;

/// Platform services the assistant uses besides [`AppState`].
#[derive(Clone)]
pub struct SetupDeps {
    pub mic: Arc<dyn MicCapture>,
    pub system: Arc<dyn SystemInfo>,
}

/// Emitted when the user closes or finishes the assistant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupEvent {
    Closed,
}

/// Recorded in `completed_steps` when the user finished the assistant.
pub const ASSISTANT_DONE: &str = "assistant";

/// Folder (under the cache dir) holding capture temp dirs.
pub const CAPTURE_DIR: &str = "setup-capture";

/// Whether to open the assistant at launch: until the user finished it once.
/// Steps done with the CLI count, so the assistant resumes after them.
pub fn should_show_first_run(config: &Config) -> bool {
    !config.setup.defer_assistant
        && !config
            .setup
            .completed_steps
            .iter()
            .any(|s| s == ASSISTANT_DONE)
}

pub(crate) const ESSENTIAL_SETUP_COUNT: usize = 4;

/// The essentials use the existing saved step IDs, including both parts
/// of Language and speech model.
pub(crate) fn unfinished_essentials(config: &Config) -> Option<usize> {
    let done = &config.setup.completed_steps;
    if done.iter().any(|step| step == ASSISTANT_DONE) {
        return None;
    }
    let completed = completed_essentials(config);
    (completed < ESSENTIAL_SETUP_COUNT).then_some(completed)
}

fn completed_essentials(config: &Config) -> usize {
    Step::DISPLAYED[..ESSENTIAL_SETUP_COUNT]
        .iter()
        .filter(|step| step.completed(config))
        .count()
}

/// Removes the capture temp dirs of earlier app processes (a crash or a
/// forced quit), never this process's: an assistant of this process may
/// still be writing, checking or cancelling in its own. Safe to call at any
/// time, from any thread (launch calls it; each new assistant too).
pub fn remove_orphan_capture_dirs(cache_dir: &Path) {
    let dir = cache_dir.join(CAPTURE_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(kind = ?e.kind(), "listing setup capture folders");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(owned_by_this_process) {
            continue;
        }
        let path = entry.path();
        let removed = if entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = removed
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(kind = ?e.kind(), "removing an orphaned setup capture");
        }
    }
}

/// This app process's tag in capture folder names: its PID and start time,
/// so a folder left by an earlier process that had the same PID is still
/// an orphan.
static CAPTURE_OWNER: LazyLock<String> = LazyLock::new(|| {
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u32)
        .unwrap_or(0);
    format!("{}_{started:08x}", std::process::id())
});

/// Whether a capture folder name (`<prefix>-<owner>-<generation>-<nanos>`)
/// belongs to this process.
fn owned_by_this_process(name: &str) -> bool {
    name.split('-').nth(1) == Some(CAPTURE_OWNER.as_str())
}

/// Setup work that must end before the app exits even when the assistant
/// that started it is gone: helper-capture cancellations (stop with discard,
/// then the capture request's own end) and stops of in-app capture devices.
/// Held as a GPUI global; never contains anything that stops or discards a
/// meeting recording.
#[derive(Clone, Default)]
pub struct SetupRuns(Rc<RefCell<Vec<Shared<Task<()>>>>>);

impl Global for SetupRuns {}

impl SetupRuns {
    fn global(cx: &mut App) -> Self {
        cx.default_global::<Self>().clone()
    }

    /// Keeps `task` until it ends; finished ones are dropped.
    fn track(cx: &mut App, task: Shared<Task<()>>) {
        let runs = Self::global(cx);
        let mut tasks = runs.0.borrow_mut();
        tasks.retain(|t| t.peek().is_none());
        tasks.push(task);
    }

    /// For `cx.on_app_quit`: resolves once every setup cancellation tracked
    /// by the time it is first polled has ended (so cancellations other quit
    /// hooks start count too), or after [`QUIT_CANCEL_TIMEOUT`], within
    /// GPUI's shutdown limit. Sends nothing itself and never touches a
    /// recording session.
    pub fn quit(cx: &mut App) -> impl Future<Output = ()> + 'static + use<> {
        let runs = Self::global(cx);
        let deadline = cx.background_executor().timer(QUIT_CANCEL_TIMEOUT);
        async move {
            let pending: Vec<_> = runs
                .0
                .borrow()
                .iter()
                .filter(|t| t.peek().is_none())
                .cloned()
                .collect();
            let all = futures::future::join_all(pending);
            futures::pin_mut!(all, deadline);
            let _ = futures::future::select(all, deadline).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

/// Saved with [`Step::Models`]: that step also picks the spoken languages.
const LANGUAGES_STEP: &str = "languages";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Ready,
    Overview,
    Permissions,
    Models,
    Voice,
    AudioCheck,
    Summaries,
    MeetingApps,
    Storage,
    TryIt,
}

impl Step {
    const DISPLAYED: [Step; 8] = [
        Step::Models,
        Step::Permissions,
        Step::Voice,
        Step::TryIt,
        Step::AudioCheck,
        Step::Summaries,
        Step::MeetingApps,
        Step::Storage,
    ];

    fn completed(self, config: &Config) -> bool {
        let done = &config.setup.completed_steps;
        done.iter().any(|id| id == self.id())
            && (self != Self::Models || done.iter().any(|id| id == LANGUAGES_STEP))
    }
}

/// Whether Setup's speech-models step is currently persisted as completed.
pub(crate) fn models_step_completed(config: &Config) -> bool {
    Step::Models.completed(config)
}

impl Step {
    /// The name stored in `completed_steps` (shared with the CLI).
    pub fn id(self) -> &'static str {
        match self {
            Step::Welcome | Step::Ready | Step::Overview => ASSISTANT_DONE,
            Step::Permissions => "permissions",
            Step::Models => "models",
            Step::Voice => "voice",
            Step::AudioCheck => "audio_check",
            Step::Summaries => "summaries",
            Step::MeetingApps => "meeting_apps",
            Step::Storage => "storage",
            Step::TryIt => "try",
        }
    }

    pub fn title_in(self, locale: Locale) -> &'static str {
        let key = match self {
            Step::Welcome => Key::SetupStepWelcome,
            Step::Ready => Key::SetupStepReady,
            Step::Overview => Key::SetupStepOverview,
            Step::Models => Key::SpeechTitle,
            Step::Permissions => Key::SetupStepPermissions,
            Step::Voice => Key::SettingsSpeechYourVoiceHeading,
            Step::AudioCheck => Key::SettingsRecordingAudioCheckTitle,
            Step::Summaries => Key::SettingsSummariesSectionHeading,
            Step::MeetingApps => Key::SettingsRecordingMeetingAppsHeading,
            Step::Storage => Key::SettingsPageStorageTitle,
            Step::TryIt => Key::SetupStepTryIt,
        };
        i18n::t_in(locale, key)
    }

    fn position(self) -> Option<usize> {
        Self::DISPLAYED.iter().position(|step| *step == self)
    }

    fn next(self) -> Step {
        match self {
            Self::Welcome => Self::Models,
            Self::TryIt | Self::MeetingApps => Self::Ready,
            _ => self
                .position()
                .and_then(|i| Self::DISPLAYED.get(i + 1).copied())
                .unwrap_or(Self::Ready),
        }
    }

    fn prev(self) -> Option<Step> {
        match self {
            Self::Welcome | Self::Overview => None,
            Self::Ready => Some(Self::TryIt),
            Self::Models => Some(Self::Welcome),
            Self::AudioCheck => Some(Self::Ready),
            _ => self
                .position()
                .and_then(|i| i.checked_sub(1))
                .map(|i| Self::DISPLAYED[i]),
        }
    }
}

pub fn resume_step(config: &Config) -> Step {
    let done = &config.setup.completed_steps;
    if done.iter().any(|id| id == ASSISTANT_DONE) {
        return Step::Overview;
    }
    if done.is_empty() {
        return Step::Welcome;
    }
    Step::DISPLAYED
        .into_iter()
        // Storage is available on demand while setting up.
        .find(|step| *step != Step::Storage && !step.completed(config))
        .unwrap_or(Step::Overview)
}

fn effective_default_passage_language(config: &Config) -> Option<String> {
    config
        .default_language
        .clone()
        .filter(|tag| broscribe_core::config::valid_preferred_language_tag(tag))
        .or_else(|| config.preferred_languages().first().cloned())
}

#[derive(Clone, Copy)]
enum Departure {
    Step(Step),
    Later,
}

struct DiscardConfirmation {
    destination: Departure,
    opener: Option<FocusHandle>,
    try_it: bool,
    seconds: Option<f32>,
}

struct DownloadModel {
    id: String,
    name: Option<String>,
    bytes: u64,
    partial_bytes: u64,
    installed: bool,
    /// The unverified licence that was accepted for it.
    accepted_license: Option<String>,
}

// The registry's proper name while the catalog is unavailable.
const LINUX_OCR_NAME: &str = "Ocrs Tile OCR (Linux)";

impl DownloadModel {
    fn new(list: &crate::model_catalog::ModelsList, row: &ModelRow) -> Self {
        Self {
            id: row.id.clone(),
            name: list.registry_name(&row.id).map(str::to_owned),
            bytes: row.bytes,
            partial_bytes: row.partial_bytes,
            installed: row.installed(),
            accepted_license: None,
        }
    }

    fn linux_ocr(list: &crate::model_catalog::ModelsList) -> Self {
        use broscribe_platform::visual::{LINUX_OCR_MODEL_BYTES, LINUX_OCR_MODEL_ID};
        match list.rows.iter().find(|row| row.id == LINUX_OCR_MODEL_ID) {
            Some(row) => Self::new(list, row),
            None => Self {
                id: LINUX_OCR_MODEL_ID.into(),
                name: Some(LINUX_OCR_NAME.into()),
                bytes: LINUX_OCR_MODEL_BYTES,
                partial_bytes: 0,
                installed: false,
                accepted_license: None,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DownloadPurpose {
    SpeechProfile { fingerprint: String },
    LinuxOcr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::views::setup) enum DownloadTarget {
    SpeechProfile,
    LinuxOcr,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum DownloadStatus {
    #[default]
    Idle,
    Running {
        percent: u8,
        total: u64,
    },
    Done(u64),
    Cancelled,
    Failed(DownloadFailure),
}

/// What a speech profile lacked when the user was asked about licences.
#[derive(Clone)]
pub(crate) struct AskedModels {
    profile: String,
    missing: Vec<(String, String, bool)>,
}

impl AskedModels {
    pub(crate) fn new(profile: &broscribe_core::config::Profile, missing: &[&ModelRow]) -> Self {
        Self {
            profile: profile.speech_profile_fingerprint(),
            missing: (missing.iter())
                .map(|row| (row.id.clone(), row.license.clone(), row.license_verified))
                .collect(),
        }
    }

    /// Whether the user saw `row` with the licence it has now, and as
    /// `verified` or not.
    fn showed(&self, row: &ModelRow, verified: bool) -> bool {
        (self.missing).contains(&(row.id.clone(), row.license.clone(), verified))
    }
}

/// Lives in AppState so setup, the main window and Settings can outlive each other.
#[derive(Default)]
pub(crate) struct ModelDownloads {
    status: DownloadStatus,
    purpose: Option<DownloadPurpose>,
    completion_save_error: Option<(String, Outcome)>,
    saving_completion: bool,
    terminal_refresh_done: bool,
    stop: Option<Arc<AtomicBool>>,
    pull: Option<PullCancel>,
    started_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    expires_at: Option<chrono::DateTime<chrono::FixedOffset>>,
}

impl ModelDownloads {
    pub(crate) fn activity_download(&self) -> Option<DownloadRow> {
        let started_at = self.started_at?;
        let activity = match &self.status {
            DownloadStatus::Idle => return None,
            DownloadStatus::Running { .. } if self.stopping() => DownloadActivity::Cancelling,
            DownloadStatus::Running { .. } if !self.can_cancel() => DownloadActivity::Finalizing,
            DownloadStatus::Running { percent, .. } => DownloadActivity::Running(Some(*percent)),
            DownloadStatus::Done(_) => DownloadActivity::Done,
            DownloadStatus::Cancelled => DownloadActivity::Cancelled,
            DownloadStatus::Failed(failure) => DownloadActivity::Failed(failure.clone()),
        };
        let (prefix, name) = match self.purpose {
            Some(DownloadPurpose::LinuxOcr) => {
                ("setup-linux-ocr-download", Key::ActivityDownloadOcr)
            }
            Some(DownloadPurpose::SpeechProfile { .. }) | None => {
                ("setup-model-download", Key::ActivityDownloadSpeech)
            }
        };
        Some(DownloadRow {
            id: format!("{prefix}:{}", started_at.to_rfc3339()),
            name: DownloadName::Label(name),
            started_at,
            expires_at: self.expires_at,
            status: activity,
        })
    }
}

async fn confirm_and_save_models_completion(
    state: Entity<AppState>,
    fingerprint: String,
    cx: &mut gpui::AsyncApp,
) -> Option<(String, Outcome)> {
    let confirm_task = cx.update(|cx| {
        let catalog = state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| {
            c.invalidate_doctor(cx);
            c.refresh_checked(cx)
        })
    });
    match confirm_task.await {
        Ok(list) => {
            let fp_matches = list
                .speech_profile_fingerprint
                .as_deref()
                .is_some_and(|listed_fp| listed_fp == fingerprint.as_str())
                && cx.update(|cx| {
                    state.read(cx).config().profile.speech_profile_fingerprint() == fingerprint
                });
            if fp_matches && list.all_profile_models_installed() {
                let fp_for_save = fingerprint.clone();
                let save_task = cx.update(|cx| {
                    let data_dir = state.read(cx).paths().data_dir.clone();
                    update_config(
                        &state,
                        move |c| {
                            if c.effective_profile(&data_dir).speech_profile_fingerprint()
                                == fp_for_save
                            {
                                mark_setup_completed(c, Step::Models.id());
                            }
                        },
                        cx,
                    )
                });
                match save_task.await {
                    Ok(()) => None,
                    Err(err) => Some((fingerprint, Outcome::Failure(Key::SettingsSaveFailed, err))),
                }
            } else {
                if !fp_matches {
                    cx.update(|cx| state.update(cx, |s, cx| s.schedule_config_reload(cx)));
                }
                None
            }
        }
        Err(err) => Some((
            fingerprint,
            Outcome::Failure(Key::FeedbackModelVerify, SetupCause::Command(err)),
        )),
    }
}

impl ModelDownloads {
    pub(crate) fn running(&self) -> bool {
        matches!(self.status, DownloadStatus::Running { .. })
    }

    pub(crate) fn percent(&self) -> Option<u8> {
        match self.status {
            DownloadStatus::Running { percent, .. } => Some(percent),
            _ => None,
        }
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::SeqCst))
    }

    pub(crate) fn busy(&self) -> bool {
        self.running() || self.saving_completion
    }

    pub(crate) fn can_cancel(&self) -> bool {
        self.running() && self.stop.is_some() && !self.stopping() && !self.saving_completion
    }

    pub(crate) fn is_speech_profile(&self, profile: &broscribe_core::config::Profile) -> bool {
        matches!(
            &self.purpose,
            Some(DownloadPurpose::SpeechProfile { fingerprint })
                if *fingerprint == profile.speech_profile_fingerprint()
        )
    }

    pub(crate) fn running_for_speech_profile(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> bool {
        self.running() && self.is_speech_profile(profile)
    }

    pub(crate) fn percent_for_speech_profile(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> Option<u8> {
        self.is_speech_profile(profile)
            .then(|| self.percent())
            .flatten()
    }

    #[cfg(test)]
    pub(crate) fn done_for_speech_profile(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> bool {
        matches!(self.status, DownloadStatus::Done(_)) && self.is_speech_profile(profile)
    }

    /// How the last download for `profile` ended, unless it finished.
    pub(crate) fn stopped_for_speech_profile(
        &self,
        profile: &broscribe_core::config::Profile,
        locale: i18n::Locale,
    ) -> Option<(kit::StatusKind, String)> {
        match &self.status {
            _ if !self.is_speech_profile(profile) => None,
            DownloadStatus::Cancelled => Some((
                kit::StatusKind::Info,
                i18n::t_in(locale, Key::SpeechCancelled).to_owned(),
            )),
            DownloadStatus::Failed(why) => Some((kit::StatusKind::Failed, why.words_in(locale))),
            _ => None,
        }
    }

    pub(crate) fn is_linux_ocr(&self) -> bool {
        matches!(self.purpose, Some(DownloadPurpose::LinuxOcr))
    }

    fn completion_save_error_for(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> Option<&Outcome> {
        let fp = profile.speech_profile_fingerprint();
        self.completion_save_error
            .as_ref()
            .filter(|(saved_fp, _)| *saved_fp == fp)
            .map(|(_, err)| err)
    }

    pub(crate) fn take_terminal_refresh_done(&mut self) -> bool {
        std::mem::take(&mut self.terminal_refresh_done)
    }

    pub(crate) fn reset_terminal_for_profile_change(&mut self, cx: &mut Context<Self>) {
        let mut changed = self.completion_save_error.take().is_some();
        if !self.running()
            && !self.saving_completion
            && matches!(self.purpose, Some(DownloadPurpose::SpeechProfile { .. }))
        {
            self.status = DownloadStatus::Idle;
            self.purpose = None;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn clear_completion_save_error(&mut self, cx: &mut Context<Self>) {
        if self.completion_save_error.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::SeqCst);
            if let Some(pull) = &self.pull {
                pull.cancel();
            }
            cx.notify();
        }
    }

    fn set_status(&mut self, status: DownloadStatus, cx: &mut Context<Self>) {
        if self.status != status {
            let starts = matches!(
                status,
                DownloadStatus::Running { .. } | DownloadStatus::Failed(_)
            );
            if !self.running() && starts {
                self.started_at = Some(broscribe_core::schema::now());
            }
            self.expires_at = matches!(status, DownloadStatus::Done(_) | DownloadStatus::Cancelled)
                .then(
                    || broscribe_core::activity::done_today_expiry(broscribe_core::schema::now()),
                );
            self.status = status;
            cx.notify();
        }
    }

    pub(crate) fn retry_save_completion(
        &mut self,
        state: Entity<AppState>,
        fingerprint: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.running()
            || self.saving_completion
            || state
                .read(cx)
                .model_catalog()
                .read(cx)
                .has_action_in_flight()
            || state.read(cx).config().profile.speech_profile_fingerprint() != fingerprint
        {
            return false;
        }
        self.saving_completion = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let save_error = confirm_and_save_models_completion(state, fingerprint, cx).await;
            let _ = this.update(cx, |this, cx| {
                this.completion_save_error = save_error;
                this.saving_completion = false;
                cx.notify();
            });
        })
        .detach();
        true
    }

    pub(crate) fn retry_linux_ocr(
        &mut self,
        state: Entity<AppState>,
        cx: &mut Context<Self>,
    ) -> bool {
        let model = DownloadModel::linux_ocr(state.read(cx).model_catalog().read(cx).list());
        let purpose = DownloadPurpose::LinuxOcr;
        self.start(state, purpose, vec![model], None, || None, cx)
    }

    /// Downloads what the active speech profile lacks, for Setup and Settings
    /// alike. `asked`: what the user saw when they accepted the unverified
    /// licences in it; anything else now is not what they accepted. What
    /// stands in the way is shown as the download's failure, before the first
    /// model.
    pub(crate) fn start_speech_profile(
        &mut self,
        state: Entity<AppState>,
        asked: Option<&AskedModels>,
        system: Arc<dyn SystemInfo>,
        cx: &mut Context<Self>,
    ) -> bool {
        let app = state.read(cx);
        let profile = &app.config().profile;
        let catalog = app.model_catalog().read(cx);
        let list = catalog.list();
        let refuse = |name: Option<&str>, code, why| {
            DownloadFailure::new(name, crate::jobs::CliError::answered(code, why))
        };
        let (rows, unknown) = match required_profile_models(list) {
            Ok(rows) => (rows, None),
            Err(error) => (Vec::new(), Some(DownloadFailure::Profile(error))),
        };
        let missing: Vec<_> = rows.iter().filter(|row| !row.installed()).collect();
        let fingerprint = profile.speech_profile_fingerprint();
        let current = catalog.list_matches_profile(profile)
            && asked.is_none_or(|a| a.profile == fingerprint && a.missing.len() == missing.len());
        let refused = unknown.or_else(|| {
            missing.iter().find_map(|row| {
                // An accepted licence may be verified by now.
                let accepted = asked.map_or(row.license_verified, |asked| {
                    asked.showed(row, false) || row.license_verified && asked.showed(row, true)
                });
                let code = match row.platform_supported {
                    false => "unsupported",
                    true if !current || !accepted => "models_changed",
                    true => return None,
                };
                Some(refuse(list.registry_name(&row.id), code, String::new()))
            })
        });
        let total: u64 = missing.iter().map(|row| row.bytes).sum();
        let cached: u64 = missing.iter().map(|row| row.partial_bytes).sum();
        let needed = broscribe_platform::model_disk_required(total, cached);
        let first = (missing.first()).and_then(|row| list.registry_name(&row.id));
        let first = first.map(str::to_owned);
        let models_dir = app.paths().data_dir.join("models");
        let check = move || {
            let free = system.free_disk_bytes(&models_dir).ok()?;
            (free < needed).then(|| {
                let why = format!("{needed} bytes needed, {free} bytes free on this disk");
                refuse(first.as_deref(), "disk_low", why)
            })
        };
        let purpose = DownloadPurpose::SpeechProfile { fingerprint };
        let models = (rows.iter())
            .map(|row| DownloadModel {
                accepted_license: (asked.is_some_and(|asked| asked.showed(row, false)))
                    .then(|| row.license.clone()),
                ..DownloadModel::new(list, row)
            })
            .collect();
        self.start(state.clone(), purpose, models, refused, check, cx)
    }

    /// `check` reads the disk, so it runs in the background.
    fn start(
        &mut self,
        state: Entity<AppState>,
        purpose: DownloadPurpose,
        models: Vec<DownloadModel>,
        refused: Option<DownloadFailure>,
        check: impl FnOnce() -> Option<DownloadFailure> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.running()
            || self.saving_completion
            || state
                .read(cx)
                .model_catalog()
                .read(cx)
                .has_action_in_flight()
            || refused.is_none() && models.iter().all(|row| row.installed)
        {
            return false;
        }
        self.terminal_refresh_done = false;
        if matches!(purpose, DownloadPurpose::SpeechProfile { .. }) {
            self.completion_save_error = None;
        }
        self.purpose = Some(purpose.clone());
        if let Some(why) = refused {
            self.set_status(DownloadStatus::Failed(why), cx);
            return false;
        }
        let total = models.iter().map(|model| model.bytes).sum();
        let mut installed = models
            .iter()
            .filter(|model| model.installed)
            .map(|model| model.bytes)
            .sum();
        self.set_status(
            DownloadStatus::Running {
                percent: download_percent(installed, 0, 0, total),
                total,
            },
            cx,
        );
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Some(stop.clone());
        let cli = state.read(cx).cli().clone();
        let data_dir = state.read(cx).paths().data_dir.clone();
        cx.spawn(async move |this, cx| {
            let refused = cx.background_executor().spawn(async move { check() });
            let (mut end, models) = match refused.await {
                Some(why) => (DownloadStatus::Failed(why), Vec::new()),
                None => (DownloadStatus::Done(total), models),
            };
            for model in models.into_iter().filter(|row| !row.installed) {
                // The set belongs to the profile it was started for. Another
                // program can have saved another one.
                let mut left = false;
                if let DownloadPurpose::SpeechProfile { fingerprint } = &purpose {
                    let dir = data_dir.clone();
                    left = (cx.background_executor())
                        .spawn(async move { Config::load_effective(&dir) })
                        .await
                        .is_ok_and(|(now, _)| {
                            now.profile.speech_profile_fingerprint() != *fingerprint
                        });
                }
                if left || stop.load(Ordering::SeqCst) {
                    end = DownloadStatus::Cancelled;
                    break;
                }
                let (task, mut progress, pull) = spawn_pull(
                    cli.clone(),
                    model.id,
                    model.accepted_license,
                    cx.background_executor(),
                );
                if this
                    .update(cx, |this, _| this.pull = Some(pull.clone()))
                    .is_err()
                {
                    if stop.load(Ordering::SeqCst) {
                        pull.cancel();
                    } else {
                        pull.disconnect();
                    }
                    return;
                }
                while let Some(pct) = progress.next().await {
                    let percent = download_percent(installed, model.bytes, pct, total);
                    let _ = this.update(cx, |this, cx| {
                        this.set_status(DownloadStatus::Running { percent, total }, cx)
                    });
                }
                let result = task.await;
                match PullState::finished(model.name.as_deref(), &result) {
                    PullState::Done => {
                        installed += model.bytes;
                        let percent = download_percent(installed, 0, 0, total);
                        let _ = this.update(cx, |this, cx| {
                            this.set_status(DownloadStatus::Running { percent, total }, cx)
                        });
                    }
                    PullState::Cancelled => {
                        end = DownloadStatus::Cancelled;
                        break;
                    }
                    PullState::Failed(error) => {
                        end = DownloadStatus::Failed(error);
                        break;
                    }
                    _ => unreachable!("a finished pull returns a terminal state"),
                }
            }
            if matches!(end, DownloadStatus::Done(_))
                && let DownloadPurpose::SpeechProfile { fingerprint } = purpose
            {
                let _ = this.update(cx, |this, cx| {
                    this.pull = None;
                    this.stop = None;
                    this.saving_completion = true;
                    cx.notify();
                });
                let save_error = confirm_and_save_models_completion(state, fingerprint, cx).await;
                let _ = this.update(cx, |this, cx| {
                    this.completion_save_error = save_error;
                    this.saving_completion = false;
                    this.terminal_refresh_done = true;
                    this.set_status(end, cx);
                });
            } else {
                let _ = this.update(cx, |this, cx| {
                    this.pull = None;
                    this.stop = None;
                    this.set_status(end, cx);
                });
            }
        })
        .detach();
        true
    }

    #[cfg(test)]
    pub(crate) fn set_running_speech_profile_for_test(
        &mut self,
        profile: &broscribe_core::config::Profile,
        percent: u8,
        total: u64,
        cx: &mut Context<Self>,
    ) {
        self.purpose = Some(DownloadPurpose::SpeechProfile {
            fingerprint: profile.speech_profile_fingerprint(),
        });
        self.stop = Some(Arc::new(AtomicBool::new(false)));
        self.saving_completion = false;
        self.set_status(DownloadStatus::Running { percent, total }, cx);
    }

    #[cfg(test)]
    fn set_linux_ocr_status_for_test(
        &mut self,
        status: DownloadStatus,
        cancellable: bool,
        cx: &mut Context<Self>,
    ) {
        self.purpose = Some(DownloadPurpose::LinuxOcr);
        self.stop = cancellable.then(|| Arc::new(AtomicBool::new(false)));
        self.saving_completion = false;
        self.set_status(status, cx);
    }
}

fn download_percent(installed: u64, bytes: u64, model_percent: u8, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    ((u128::from(installed) * 100 + u128::from(bytes) * u128::from(model_percent))
        / u128::from(total))
    .min(100) as u8
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePurpose {
    MicCheck,
    Passage,
    Confirmation,
    TryIt,
}

impl CapturePurpose {
    pub fn limit(self) -> Duration {
        Duration::from_secs(match self {
            CapturePurpose::MicCheck => 2,
            CapturePurpose::Passage => 45,
            CapturePurpose::Confirmation => CONFIRM_MAX_CAPTURE_S,
            CapturePurpose::TryIt => 25,
        })
    }
}

/// Fastest meter redraw while capturing: the product's 10 Hz meter limit.
pub const METER_INTERVAL: Duration = Duration::from_millis(100);
/// How long quitting waits for setup cancellations (under GPUI's 200 ms
/// shutdown limit).
pub const QUIT_CANCEL_TIMEOUT: Duration = Duration::from_millis(150);

/// Quitting with an assistant open: `cancellation` (token clears under the
/// library lock, then each run's own stop) runs first; whatever setup run is
/// still going is then cancelled with `stop` and its reaping awaited, all
/// within the one `deadline`.
async fn finish_setup_quit(
    cancellation: impl Future<Output = ()>,
    deadline: impl Future<Output = ()>,
    stop: impl FnOnce() -> ChildrenStopping,
) {
    futures::pin_mut!(cancellation, deadline);
    let in_time = matches!(
        futures::future::select(cancellation, deadline.as_mut()).await,
        futures::future::Either::Left(_)
    );
    let stopping = stop();
    if in_time {
        let finished = stopping.finished();
        futures::pin_mut!(finished);
        let _ = futures::future::select(finished, deadline).await;
    }
}

/// Audio captured by one session (mono, device rate) and its live levels.
#[derive(Debug, Default)]
pub struct Recorder {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub max_samples: Option<usize>,
    pub peak: f32,
    pub rms: f32,
    pub clipped: usize,
}

impl Recorder {
    pub fn push(&mut self, chunk: &MicChunk, limit: Duration) {
        if self.sample_rate == 0 {
            self.sample_rate = chunk.sample_rate;
            self.max_samples = Some((limit.as_secs_f64() * f64::from(chunk.sample_rate)) as usize);
        }
        let room = self
            .max_samples
            .map_or(usize::MAX, |m| m.saturating_sub(self.samples.len()));
        let take = chunk.samples_mono_f32.len().min(room);
        let samples = &chunk.samples_mono_f32[..take];
        self.clipped += samples.iter().filter(|s| s.abs() >= 0.99).count();
        self.samples.extend_from_slice(samples);
        self.peak = chunk.level_peak;
        self.rms = chunk.level_rms;
    }

    pub fn full(&self) -> bool {
        self.max_samples.is_some_and(|m| self.samples.len() >= m)
    }
}

/// One in-app capture's audio, filled by the device callback. The callback
/// also publishes the meter's values in atomics, so drawing the meter never
/// locks the recorder (and never makes the callback wait for the UI).
struct CaptureShared {
    rec: Mutex<Recorder>,
    /// The sink was dropped: capture ended (stopped, or the device failed).
    ended: AtomicBool,
    /// The audio was taken or discarded: later chunks are dropped.
    closed: AtomicBool,
    limit: Duration,
    peak: AtomicU32,
    rms: AtomicU32,
    recorded: AtomicUsize,
    sample_rate: AtomicU32,
    full: AtomicBool,
}

impl CaptureShared {
    fn new(limit: Duration) -> Self {
        Self {
            rec: Mutex::new(Recorder::default()),
            ended: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            limit,
            peak: AtomicU32::new(0),
            rms: AtomicU32::new(0),
            recorded: AtomicUsize::new(0),
            sample_rate: AtomicU32::new(0),
            full: AtomicBool::new(false),
        }
    }

    fn rec(&self) -> std::sync::MutexGuard<'_, Recorder> {
        self.rec.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The device callback: records `chunk` (up to the limit) and publishes
    /// the meter's values.
    fn push(&self, chunk: &MicChunk) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut rec = self.rec();
        rec.push(chunk, self.limit);
        self.peak.store(rec.peak.to_bits(), Ordering::Relaxed);
        self.rms.store(rec.rms.to_bits(), Ordering::Relaxed);
        self.recorded.store(rec.samples.len(), Ordering::Relaxed);
        self.sample_rate.store(rec.sample_rate, Ordering::Relaxed);
        self.full.store(rec.full(), Ordering::Release);
    }

    /// The last published level and recorded seconds.
    fn meter(&self) -> (MeterLevel, f64) {
        let level = MeterLevel {
            peak: f32::from_bits(self.peak.load(Ordering::Relaxed)),
            rms: f32::from_bits(self.rms.load(Ordering::Relaxed)),
        };
        let rate = self.sample_rate.load(Ordering::Relaxed);
        let seconds = if rate == 0 {
            0.0
        } else {
            self.recorded.load(Ordering::Relaxed) as f64 / f64::from(rate)
        };
        (level, seconds)
    }

    /// Takes the recorded audio; chunks arriving later are dropped.
    fn take(&self) -> Clip {
        self.closed.store(true, Ordering::Release);
        let mut rec = self.rec();
        Clip {
            samples: std::mem::take(&mut rec.samples),
            sample_rate: rec.sample_rate,
            clipped: rec.clipped,
        }
    }
}

/// Lives inside the capture sink; marks the capture ended when dropped.
struct SinkGuard {
    shared: Arc<CaptureShared>,
    _admission: Arc<broscribe_core::maintenance::ModeLease>,
}

impl SinkGuard {
    fn push(&self, chunk: &MicChunk) {
        self.shared.push(chunk);
    }
}

impl Drop for SinkGuard {
    fn drop(&mut self) {
        self.shared.ended.store(true, Ordering::SeqCst);
    }
}

/// What a capture's meter shows: the level bar in whole percent (`None`
/// before the helper's first level), the clipping warning and the elapsed
/// second. The meter redraws only when this changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MeterView {
    level: Option<(usize, bool)>,
    clipping: bool,
    seconds: u64,
}

impl MeterView {
    fn new(level: Option<MeterLevel>, seconds: f64, clipped: bool) -> Self {
        Self {
            level: level.map(MeterLevel::readout),
            clipping: clipped,
            seconds: seconds.round() as u64,
        }
    }
}

struct ActiveCapture {
    generation: u64,
    purpose: CapturePurpose,
    shared: Arc<CaptureShared>,
    started: Instant,
    /// `false` until the device delivered its session.
    running: bool,
    /// Only native microphone checks measure channel peaks here. The agent
    /// returns them with its sample when it owns microphone access.
    input_meter: Option<broscribe_platform::InputMeter>,
    /// The in-app device session; stopped off the UI thread.
    session: Option<Box<dyn CaptureSession>>,
    /// The in-app device recorded on (an `AudioDevice::id`; `None`: the
    /// system default). A helper capture learns its device from the reply.
    device: Option<String>,
    helper_session: Option<String>,
    /// Levels the helper reports for `helper_session`.
    helper_meters: HelperMeters,
    /// Resolves once the helper's capture request has ended.
    helper_done: Option<Shared<oneshot::Receiver<()>>>,
    /// What the meter showed at its last redraw.
    shown: Option<MeterView>,
    clipped: bool,
    _ticker: Option<Task<()>>,
}

impl ActiveCapture {
    fn new(
        generation: u64,
        purpose: CapturePurpose,
        device: Option<String>,
        helper_session: Option<String>,
    ) -> Self {
        Self {
            generation,
            purpose,
            shared: Arc::new(CaptureShared::new(purpose.limit())),
            input_meter: (purpose == CapturePurpose::MicCheck && helper_session.is_none())
                .then(|| broscribe_platform::InputMeter::new(purpose.limit(), None)),
            started: Instant::now(),
            running: false,
            session: None,
            device,
            helper_session,
            helper_meters: HelperMeters::default(),
            helper_done: None,
            shown: None,
            clipped: false,
            _ticker: None,
        }
    }

    /// The meter's level (`None`: no helper level yet) and elapsed seconds;
    /// `None` while an in-app device is still opening. A helper capture's
    /// time runs on its own clock, so it advances in silence too.
    fn meter(&self) -> Option<(Option<MeterLevel>, f64)> {
        if self.helper_session.is_some() {
            let limit = self.shared.limit.as_secs_f64();
            return Some((
                self.helper_meters.me,
                self.started.elapsed().as_secs_f64().min(limit),
            ));
        }
        if !self.running {
            return None;
        }
        let (level, seconds) = self.shared.meter();
        Some((Some(level), seconds))
    }

    /// Whether the meter shows something new since its last redraw (and
    /// records it as shown).
    fn redraw_needed(&mut self) -> bool {
        let view = self.meter().map(|(level, seconds)| {
            self.clipped |= level.is_some_and(MeterLevel::clipping);
            MeterView::new(level, seconds, self.clipped)
        });
        let changed = view != self.shown;
        self.shown = view;
        changed
    }
}

/// Captured audio handed to the CLI.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub clipped: usize,
}

/// Encodes mono f32 samples as 16-bit PCM WAV.
pub fn wav_bytes(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// A temp dir under the user's cache (0700 on Unix; inherited ACLs elsewhere).
pub fn private_dir(cache_dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let parent = cache_dir.join(CAPTURE_DIR);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(&parent)?;
    let dir = parent.join(name);
    builder.recursive(false).create(&dir)?;
    Ok(dir)
}

/// Creates a new file (0600 on Unix; inherited ACLs elsewhere).
pub fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut f = options.open(path)?;
    f.write_all(bytes)?;
    broscribe_core::fsutil::sync_file(&f)
}

fn remove_dir(dir: &Path) {
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("removing {}: {e}", dir.display());
    }
}

/// Stops an in-app capture device off the UI thread (a stop waits for the
/// device's last chunk), tracked in [`SetupRuns`] so quitting waits for it.
fn stop_device(
    session: Box<dyn CaptureSession>,
    admission: Arc<broscribe_core::maintenance::ModeLease>,
    cx: &mut App,
) {
    let task = cx.background_executor().spawn(async move {
        let _admission = admission;
        if let Err(e) = session.stop() {
            tracing::warn!(code = e.code(), "stopping setup capture");
        }
    });
    SetupRuns::track(cx, task.shared());
}

/// A capture folder / helper session name: `<prefix>-<owner>-<generation>-<nanos>`,
/// `owner` naming this process (see [`remove_orphan_capture_dirs`]).
fn unique_name(prefix: &str, generation: u64) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{}-{generation}-{nanos:x}", CAPTURE_OWNER.as_str())
}

/// Linear peak and RMS of one meter, as [`Recorder`] keeps them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MeterLevel {
    pub peak: f32,
    pub rms: f32,
}

impl MeterLevel {
    fn rms_dbfs(self) -> f32 {
        20.0 * self.rms.max(1e-9).log10()
    }

    fn readout(self) -> (usize, bool) {
        kit::meter_readout(self.rms_dbfs())
    }

    fn clipping(self) -> bool {
        self.peak >= 0.99
    }

    fn from_dbfs(level: &broscribe_ipc::SetupLevel) -> Self {
        let linear = |dbfs: f32| {
            if dbfs.is_finite() {
                10f32.powf(dbfs.clamp(-120.0, 0.0) / 20.0)
            } else {
                0.0
            }
        };
        Self {
            peak: linear(level.peak_dbfs),
            rms: linear(level.rms_dbfs),
        }
    }
}

/// Live meters of a capture or audio check running in the helper, fed by its
/// `setup_levels` events (design §4.1).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HelperMeters {
    /// The microphone; `None` until the first event.
    pub me: Option<MeterLevel>,
    /// The audio check's test sound as played to the output.
    pub others: Option<MeterLevel>,
}

impl HelperMeters {
    /// Takes `event` when it carries the levels of `session` (`None`: the
    /// audio check). Returns whether the meters changed, i.e. whether to redraw.
    pub fn apply(&mut self, session: Option<&str>, event: &broscribe_ipc::Event) -> bool {
        let broscribe_ipc::Event::SetupLevels {
            session: from,
            me,
            others,
        } = event
        else {
            return false;
        };
        if from.as_deref() != session {
            return false;
        }
        let next = Self {
            me: Some(MeterLevel::from_dbfs(me)),
            others: others.as_ref().map(MeterLevel::from_dbfs),
        };
        let changed = *self != next;
        *self = next;
        changed
    }
}

/// What the reading aims for; [`CapturePurpose::limit`] is only its maximum.
const READING_TARGET_SECONDS: u64 = 30;

/// The meter's time line: the first reading names its 30 s target apart
/// from the 45 s maximum, the confirmation reading its elapsed-time target
/// (detected speech is only measured after the capture stops), other
/// captures show elapsed / limit.
fn meter_time_text(
    locale: Locale,
    purpose: CapturePurpose,
    seconds: u64,
    limit: u64,
    unit: impl Fn(Locale, u64) -> String,
) -> String {
    let elapsed = unit(locale, seconds);
    let target = match purpose {
        CapturePurpose::Passage => READING_TARGET_SECONDS,
        CapturePurpose::Confirmation => CONFIRM_TARGET_CAPTURE_S,
        _ => {
            return i18n::fmt_in(
                locale,
                Key::SetupVoiceMeterTotal,
                &[("elapsed", &elapsed), ("total", &unit(locale, limit))],
            );
        }
    };
    i18n::fmt_in(
        locale,
        Key::SetupVoiceMeterTarget,
        &[("elapsed", &elapsed), ("target", &unit(locale, target))],
    )
}

// ---------------------------------------------------------------------------
// Voice enrollment state
// ---------------------------------------------------------------------------

struct VoiceJob {
    generation: u64,
    session: String,
    dir: PathBuf,
    /// Enrollment voiceprint IDs before the child started.
    before: Option<BTreeSet<String>>,
    /// Cancel was asked: preparation writes no token from then on and the
    /// reply is ignored.
    cancelled: Arc<AtomicBool>,
    /// The CLI run's own stop flag, set only after the token is cleared
    /// (setting it kills and reaps that run's process tree).
    stop: Arc<AtomicBool>,
    /// The run is over (`None` until it starts).
    ended: Option<RunEnd>,
    /// Recording 1 itself, held only in RAM while a submission with the
    /// phrase runs: given back only on a typed `confirmation_unconfirmed`
    /// report of this job, dropped on every other end.
    reading: Option<Clip>,
}

/// The private files of a submission, written before its child starts.
struct PreparedVoice {
    dir: PathBuf,
    passage: PathBuf,
    confirm: Option<PathBuf>,
    before: BTreeSet<String>,
    /// The submitted recording 1, moved through preparation (not copied).
    reading: Clip,
    /// The input device recording 1 was made on (`--device`).
    device: Option<String>,
}

/// A `PhraseCheck` as `setup voice` reports it; a field missing from the
/// reply stays missing rather than reading as zero.
#[derive(Clone, Debug, PartialEq)]
pub struct PhraseComparison {
    pub score: Option<f64>,
    pub threshold: Option<f64>,
    /// `calibrated` or `relative`.
    pub method: Option<String>,
}

impl PhraseComparison {
    fn parse(v: &Value) -> Self {
        Self {
            score: v["score"].as_f64(),
            threshold: v["threshold"].as_f64(),
            method: v["method"].as_str().map(str::to_owned),
        }
    }

    fn details(&self, locale: Locale) -> Option<(String, String)> {
        let voice = crate::ui::format::voice_score_number_in(locale, self.score?);
        let needed = crate::ui::format::voice_score_number_in(locale, self.threshold?);
        let args = [("voice", voice.as_str()), ("needed", needed.as_str())];
        Some((
            i18n::fmt_in(locale, Key::SetupVoiceComparison, &args),
            i18n::fmt_in(locale, Key::SetupVoiceComparisonSpoken, &args),
        ))
    }
}

/// Why the optional confirmation reading did not confirm recording 1.
#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmationIssue {
    /// The comparison ran and its similarity stayed below the threshold.
    BelowThreshold(PhraseComparison),
    /// Less detected speech than the minimum: nothing was compared and
    /// there is no score. Both numbers are the reply's own seconds.
    TooShort { speech_s: f64, min_speech_s: f64 },
    /// Enough detected speech, but the model gave no voiceprint for it:
    /// nothing was compared and there is no score.
    Unusable { speech_s: f64, min_speech_s: f64 },
}

/// A `confirmation_unconfirmed` report: nothing was saved, and recording 1
/// remains usable.
#[derive(Clone, Debug, PartialEq)]
pub struct Unconfirmed {
    pub issue: ConfirmationIssue,
    /// Recording 1's warnings (top-level `checks.warnings`), shown again as
    /// its ready feedback.
    pub reading_warnings: Vec<String>,
    /// The phrase's warnings, without the reading-oriented `short_speech`.
    pub phrase_warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum VoiceOutcome {
    Enrolled {
        kept: bool,
        warnings: Vec<String>,
        /// `None`: the phrase check was skipped, not passed.
        confirmation: Option<PhraseComparison>,
    },
    /// The phrase check was inconclusive; nothing was saved and recording 1
    /// is held again for an explicit choice.
    Unconfirmed(Unconfirmed),
    /// The session was superseded or cancelled before the child committed.
    Cancelled,
    /// Cancelled after the child had already committed.
    CompletedBeforeCancel,
    /// The CLI reported an inconclusive reading without usable recovery data.
    Incomplete,
    Failed(Key, SetupCause),
}

fn warning_text(locale: Locale, w: &str) -> &'static str {
    let key = match w {
        "clipping" => Key::SetupVoiceWarningClipping,
        "low_level" => Key::SetupVoiceWarningQuiet,
        "short_speech" => Key::SetupVoiceWarningShort,
        "noisy" => Key::SetupVoiceWarningNoisy,
        _ => Key::SetupVoiceWarningOther,
    };
    i18n::t_in(locale, key)
}

fn voice_outcome(v: &Value) -> VoiceOutcome {
    // The typed report comes first: it is `committed: false` too.
    if v["reason"].as_str() == Some("confirmation_unconfirmed") {
        return unconfirmed(v).map_or(VoiceOutcome::Incomplete, VoiceOutcome::Unconfirmed);
    }
    if v["committed"].as_bool() != Some(true) {
        return VoiceOutcome::Cancelled;
    }
    VoiceOutcome::Enrolled {
        kept: v["enrollment_file"].is_string(),
        warnings: check_warnings(v),
        confirmation: v
            .get("confirmation")
            .filter(|c| c.is_object())
            .map(PhraseComparison::parse),
    }
}

/// A well-formed `confirmation_unconfirmed` report, or `None`. Every report
/// carries the confirmation's detected speech and the minimum it needs; a
/// missing, invalid or contradictory value offers no recovery.
fn unconfirmed(v: &Value) -> Option<Unconfirmed> {
    if v["committed"].as_bool() != Some(false)
        || !v["checks"]["warnings"].is_array()
        || !v["confirmation_checks"]["warnings"].is_array()
    {
        return None;
    }
    let speech_s = v["confirmation_checks"]["speech_s"]
        .as_f64()
        .filter(|s| s.is_finite() && *s >= 0.0)?;
    // The minimum the instruction names; another value is a mismatched CLI.
    let min_speech_s = v["confirmation_min_speech_s"]
        .as_f64()
        .filter(|m| *m == CONFIRM_MIN_SPEECH_S)?;
    let enough = speech_s >= min_speech_s;
    let confirmation = &v["confirmation"];
    let issue = match v["confirmation_issue"].as_str()? {
        "below_threshold"
            if enough
                && confirmation.is_object()
                && confirmation["passed"].as_bool() == Some(false) =>
        {
            ConfirmationIssue::BelowThreshold(PhraseComparison::parse(confirmation))
        }
        "too_short" if !enough && confirmation.is_null() => ConfirmationIssue::TooShort {
            speech_s,
            min_speech_s,
        },
        "unusable" if enough && confirmation.is_null() => ConfirmationIssue::Unusable {
            speech_s,
            min_speech_s,
        },
        _ => return None,
    };
    let mut phrase_warnings = warnings_of(&v["confirmation_checks"]);
    phrase_warnings.retain(|w| w != "short_speech");
    Some(Unconfirmed {
        issue,
        reading_warnings: check_warnings(v),
        phrase_warnings,
    })
}

/// The quality warnings (`checks.warnings`) of a `setup voice` reply.
fn check_warnings(v: &Value) -> Vec<String> {
    warnings_of(&v["checks"])
}

/// The `warnings` of one recording's `AudioChecks`.
fn warnings_of(checks: &Value) -> Vec<String> {
    checks["warnings"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn enrolled_confirmation_line(
    locale: Locale,
    confirmation: Option<&PhraseComparison>,
) -> &'static str {
    let key = if confirmation.is_some() {
        Key::SetupVoiceMatched
    } else {
        Key::SetupVoiceSkipped
    };
    i18n::t_in(locale, key)
}

/// Round down to a tenth so speech just under the minimum never reads as reaching it.
fn speech_seconds(locale: Locale, s: f64) -> String {
    let seconds = format!("{:.1}", (s * 10.0).floor() / 10.0);
    match locale {
        Locale::EnUs => seconds,
        Locale::PtBr | Locale::FrFr => seconds.replace('.', ","),
    }
}

/// Lines shown for an inconclusive confirmation check: `(is_error, text)`.
/// The numbers are the reply's own; without a comparison there is no score.
fn unconfirmed_lines(locale: Locale, u: &Unconfirmed) -> Vec<(bool, String)> {
    let summary = match &u.issue {
        ConfirmationIssue::BelowThreshold(_) => {
            i18n::t_in(locale, Key::SetupVoiceBelowThreshold).to_owned()
        }
        ConfirmationIssue::TooShort {
            speech_s,
            min_speech_s,
        }
        | ConfirmationIssue::Unusable {
            speech_s,
            min_speech_s,
        } => {
            let key = if matches!(u.issue, ConfirmationIssue::TooShort { .. }) {
                Key::SetupVoiceTooShort
            } else {
                Key::SetupVoiceUnusable
            };
            i18n::fmt_in(
                locale,
                key,
                &[
                    ("speech", &speech_seconds(locale, *speech_s)),
                    ("minimum", &min_speech_s.to_string()),
                ],
            )
        }
    };
    let mut lines = vec![(false, summary)];
    if !matches!(u.issue, ConfirmationIssue::BelowThreshold(_)) {
        lines.push((
            false,
            i18n::fmt_in(
                locale,
                Key::SetupVoiceRetryHint,
                &[(
                    "target",
                    &crate::ui::format::seconds_in(locale, CONFIRM_TARGET_CAPTURE_S),
                )],
            ),
        ));
    }
    lines.extend(u.phrase_warnings.iter().map(|w| {
        (
            true,
            i18n::fmt_in(
                locale,
                Key::SetupVoiceConfirmationWarning,
                &[("warning", warning_text(locale, w))],
            ),
        )
    }));
    lines
}

/// The elapsed target is guidance. Speech is measured after capture stops.
fn phrase_instruction(locale: Locale) -> String {
    i18n::fmt_in(
        locale,
        Key::SetupVoiceConfirmationInstruction,
        &[
            (
                "target",
                &crate::ui::format::seconds_in(locale, CONFIRM_TARGET_CAPTURE_S),
            ),
            ("minimum", &CONFIRM_MIN_SPEECH_S.to_string()),
        ],
    )
}

/// A running `setup voice --check-recording` of the first recording. The
/// clip itself travels with the check task, not here.
struct ReadingCheckJob {
    generation: u64,
    /// `<cache>/setup-capture/<session>`, removed after the child is gone.
    dir: PathBuf,
    /// The run's own stop flag (kills and reaps only this check's child).
    cancelled: Arc<AtomicBool>,
    /// The check's run is over.
    ended: RunEnd,
}

/// What `setup voice --check-recording` says about the first recording.
/// `ready` means enough speech for the enrollment's parts, not a confirmed
/// identity; the part counts stay internal.
#[derive(Clone, Debug, PartialEq)]
struct ReadingCheck {
    ready: bool,
    speech_s: Option<f64>,
    warnings: Vec<String>,
}

fn reading_check(v: &Value) -> ReadingCheck {
    ReadingCheck {
        ready: v["ready"].as_bool() == Some(true),
        speech_s: v["checks"]["speech_s"]
            .as_f64()
            .filter(|s| s.is_finite() && *s >= 0.0),
        warnings: check_warnings(v),
    }
}

/// The last first-recording check, shown against recording 1.
#[derive(Clone, Debug, PartialEq)]
enum ReadingFeedback {
    /// Recording 2 may follow; the warnings are not fatal.
    Ready { warnings: Vec<String> },
    /// Not enough clear speech: recording 1 must be done again.
    NotReady {
        speech_s: Option<f64>,
        warnings: Vec<String>,
    },
    /// The check itself failed.
    Failed(SetupCause),
}

/// "Couldn't transcribe the test. {Cause}." (WRT-08): Try it's
/// failure.
#[cfg(test)]
pub fn try_failure(cause: &str) -> String {
    try_failure_in(Locale::EnUs, cause)
}

fn try_failure_in(locale: Locale, cause: &str) -> String {
    failure_text(
        i18n::t_in(locale, Key::FeedbackAgentTranscribeTest),
        cause,
        "",
    )
}

/// Lines shown under recording 1: `(is_error, text)`.
fn reading_feedback_lines(locale: Locale, feedback: &ReadingFeedback) -> Vec<(bool, String)> {
    let (mut lines, warnings) = match feedback {
        ReadingFeedback::Ready { warnings } => (Vec::new(), warnings),
        ReadingFeedback::NotReady { speech_s, warnings } => {
            let retry = i18n::t_in(locale, Key::SetupVoiceNotReady);
            let message = if let Some(seconds) = speech_s {
                let detected = i18n::fmt_in(
                    locale,
                    Key::SetupVoiceDetectedSpeech,
                    &[("speech", &speech_seconds(locale, *seconds))],
                );
                format!("{detected} {retry}")
            } else {
                retry.to_owned()
            };
            (vec![(true, message)], warnings)
        }
        ReadingFeedback::Failed(e) => {
            return vec![(
                true,
                failure_text(
                    i18n::t_in(locale, Key::FeedbackAgentCheckReading),
                    &sentence(&e.text_in(locale)),
                    i18n::t_in(locale, Key::FeedbackAgentRetryReading),
                ),
            )];
        }
    };
    lines.extend(
        warnings
            .iter()
            .map(|w| (true, warning_text(locale, w).to_owned())),
    );
    if warnings.iter().any(|w| w == "low_level") {
        lines.push((
            false,
            i18n::t_in(locale, Key::SetupVoiceQuietHint).to_owned(),
        ));
    }
    lines
}

/// `setup voice --check-recording` for the first recording's private copy;
/// `session` only places the CLI's working folder under `setup-capture`.
fn reading_check_args(copy: &Path, session: &str) -> Vec<OsString> {
    let mut command = args(["setup", "voice", "--check-recording", "--from-file"]);
    command.push(copy.into());
    command.extend(args(["--session", session]));
    command
}

/// Checks a 0600 copy of `clip` in `<cache>/setup-capture/<session>` and
/// removes that folder once the child is gone. Returns the original clip.
fn run_reading_check(
    cli: &CliRunner,
    cache_dir: &Path,
    session: &str,
    clip: Clip,
    cancelled: Arc<AtomicBool>,
) -> (Clip, Result<Value, SetupCause>) {
    if cancelled.load(Ordering::SeqCst) {
        return (clip, Err(SetupCause::Label(Key::FeedbackCauseCanceled)));
    }
    let result = private_dir(cache_dir, session)
        .map_err(SetupCause::io)
        .and_then(|dir| {
            let copy = dir.join("passage.wav");
            let result = write_private_file(&copy, &wav_bytes(&clip.samples, clip.sample_rate))
                .map_err(SetupCause::io)
                .and_then(|()| {
                    cli.run_blocking_cancellable(
                        &reading_check_args(&copy, session),
                        ChildKind::Setup,
                        cancelled,
                    )
                    .map_err(SetupCause::Command)
                });
            remove_dir(&dir);
            result
        });
    (clip, result)
}

/// Background part of a check cancel (its flag already set): waits until
/// this check's own child is reaped, then removes its session folder.
async fn stop_reading_check(ended: RunEnd, dir: PathBuf) {
    let _ = ended.await;
    remove_dir(&dir);
}

fn enrollment_ids(library: &Library) -> broscribe_core::Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for person in library.list_people()?.into_iter().filter(|p| p.is_self) {
        ids.extend(
            library
                .load_voiceprints(&person.id)?
                .embeddings
                .into_iter()
                .filter(|v| v.source.kind == VoiceprintKind::Enrollment)
                .map(|v| v.id),
        );
    }
    Ok(ids)
}

/// Invalidates a child under the same lock as its commit, and detects a
/// completed enrollment independently of audio retention. The token is
/// cleared with `Config::update` inside the library lock (library, then
/// config: the order the child's commit uses).
fn invalidate_session(
    library: &Library,
    data_dir: &Path,
    session: &str,
    before: Option<&BTreeSet<String>>,
) -> broscribe_core::Result<bool> {
    library.write(|_| {
        Config::update(data_dir, |config| {
            if config.setup.voice_session.as_deref() == Some(session) {
                config.setup.voice_session = None;
            }
            Ok(())
        })?;
        match before {
            Some(before) => Ok(enrollment_ids(library)?
                .iter()
                .any(|id| !before.contains(id))),
            None => Ok(false),
        }
    })
}

/// The Voice step's Name and Email fields: the trimmed name and the emails
/// (separated by commas, semicolons or spaces). An invalid email is an
/// error, and so is a typed name the library would refuse
/// ([`validate_name`], checked here only to say so before anything runs;
/// the CLI checks it again). An empty name leaves Me's name as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum IdentityError {
    Name(String),
    Email(String),
}

fn me_fields(
    locale: Locale,
    name: &str,
    emails: &str,
) -> Result<(String, Vec<String>), IdentityError> {
    let emails: Vec<String> = emails
        .split([',', ';', ' ', '\n'])
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
        .collect();
    if let Some(bad) = emails.iter().find(|e| {
        !broscribe_core::names::is_email(e) || e.chars().any(broscribe_core::names::is_name_control)
    }) {
        return Err(IdentityError::Email(i18n::fmt_in(
            locale,
            Key::SetupCheckEmail,
            &[("email", bad)],
        )));
    }
    let name = name.trim();
    if !name.is_empty() {
        validate_name(name).map_err(|e| {
            IdentityError::Name(failure_text(
                i18n::t_in(locale, Key::FeedbackAgentInvalidName),
                &core_user_text_in(locale, &e),
                "",
            ))
        })?;
    }
    Ok((name.to_owned(), emails))
}

/// `setup voice` arguments for prepared recordings. The typed name and
/// emails go on stdin ([`identity_spec`], `--spec-stdin`), never in argv,
/// so the child creates or updates Me under its lock. With the phrase, an
/// inconclusive comparison comes back as a typed report
/// (`--report-unconfirmed`) that saves nothing, so recording 1 can be kept.
pub fn voice_args(
    passage: &Path,
    confirm: Option<&Path>,
    session: &str,
    device: Option<String>,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = args(["setup", "voice", "--from-file"]);
    a.push(passage.into());
    if let Some(c) = confirm {
        a.push("--confirm-file".into());
        a.push(c.into());
        a.push("--report-unconfirmed".into());
    }
    a.push("--session".into());
    a.push(session.into());
    a.push("--keep-as-enrollment".into());
    if let Some(device) = device {
        a.push("--device".into());
        a.push(device.into());
    }
    a.push("--spec-stdin".into());
    a
}

/// The `--spec-stdin` identity of `setup` and `setup voice`: the name
/// (omitted when empty, so a saved one stays) and the email addresses.
pub fn identity_spec(name: &str, emails: &[String]) -> Vec<u8> {
    identity_spec_with_expected(
        (!name.is_empty()).then_some(name),
        emails,
        None,
        None,
        None,
        false,
    )
}

/// The `--spec-stdin` identity payload with optional expected baseline fields
/// so edits to an existing Me (or first enrollment) fail closed if People
/// changed Me meanwhile.
pub(crate) fn identity_spec_with_expected(
    name: Option<&str>,
    emails: &[String],
    expected_name: Option<&str>,
    expected_emails: Option<&[String]>,
    expected_self_id: Option<&str>,
    expected_absent: bool,
) -> Vec<u8> {
    let mut spec = serde_json::json!({ "emails": emails });
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        spec["name"] = name.into();
    }
    if let Some(expected_name) = expected_name {
        spec["expected_name"] = expected_name.into();
    }
    if let Some(expected_emails) = expected_emails {
        spec["expected_emails"] = serde_json::json!(expected_emails);
    }
    if let Some(expected_self_id) = expected_self_id {
        spec["expected_self_id"] = expected_self_id.into();
    }
    if expected_absent {
        spec["expected_absent"] = serde_json::json!(true);
    }
    spec.to_string().into_bytes()
}

/// `setup --non-interactive --spec-stdin`, seeding people from the contacts file
/// of [`people_file_spec`]: its path never goes in argv.
pub fn people_file_args() -> Vec<OsString> {
    args(["setup", "--non-interactive", "--spec-stdin"])
}

/// The `setup --spec-stdin` input naming only the chosen contacts file, so Me
/// stays as it is. `Err` for a path JSON cannot carry (not UTF-8).
pub fn people_file_spec(path: &Path) -> Result<Vec<u8>, String> {
    let path = path.to_str().ok_or_else(|| unsendable_path(path, "used"))?;
    Ok(serde_json::json!({ "people_file": path })
        .to_string()
        .into_bytes())
}

/// `import --spec-stdin` for the manifest of [`manifest_import_spec`].
pub fn manifest_import_args() -> Vec<OsString> {
    args(["import", "--spec-stdin"])
}

/// The `import --spec-stdin` input naming the chosen manifest where it is.
/// `Err` for a path JSON cannot carry (not UTF-8).
pub fn manifest_import_spec(path: &Path) -> Result<Vec<u8>, String> {
    let path = path.to_str().ok_or_else(|| unsendable_path(path, "used"))?;
    Ok(serde_json::json!({ "manifest": path })
        .to_string()
        .into_bytes())
}

/// Resolves once one setup run is over: its CLI child (if it started) is
/// reaped and its own files are handled. Only that run's cancellation
/// waits on it, never another run's.
type RunEnd = Shared<oneshot::Receiver<()>>;

/// A [`RunEnd`] and the sender its run drops when it is over.
fn run_end() -> (oneshot::Sender<()>, RunEnd) {
    let (over, end) = oneshot::channel();
    (over, end.shared())
}

/// Detection policies a meeting app can have (design §4.1).
pub const DETECT_POLICIES: [&str; 3] = ["auto", "ask", "off"];

/// A supported meeting app (from `detect status`) and its detection policy.
#[derive(Clone, Debug, PartialEq)]
pub struct MeetingApp {
    pub id: String,
    pub name: String,
    /// `auto`, `ask` or `off`; `None` when the answer did not say.
    pub policy: Option<String>,
    pub installed: Option<bool>,
}

pub fn parse_meeting_apps(v: &serde_json::Value) -> Vec<MeetingApp> {
    v["apps"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let id = r["app_id"].as_str()?.to_owned();
                    Some(MeetingApp {
                        name: r["name"].as_str().unwrap_or(&id).to_owned(),
                        policy: r["policy"]
                            .as_str()
                            .filter(|p| DETECT_POLICIES.contains(p))
                            .map(str::to_owned),
                        installed: r["installed"].as_bool(),
                        id,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `detect status` says the recording agent's detection is off.
pub fn detection_off(v: &serde_json::Value) -> bool {
    v["enabled"].as_bool() == Some(false)
}

/// The line shown above the Meeting apps rule list, if any: detection being
/// off takes precedence over an empty list.
pub fn meeting_apps_notice_in(
    locale: Locale,
    apps: &[MeetingApp],
    detection_off: bool,
) -> Option<&'static str> {
    if detection_off {
        Some(i18n::t_in(
            locale,
            Key::SettingsRecordingMeetingAppsDetectionOff,
        ))
    } else if apps.is_empty() {
        Some(i18n::t_in(locale, Key::SettingsRecordingMeetingAppsEmpty))
    } else {
        None
    }
}

/// Shows an answer of `detect status`. A failed read leaves the rules that are
/// shown and is returned, to stand beside them.
pub fn show_meeting_apps(
    shown: &mut Option<std::result::Result<Vec<MeetingApp>, CliError>>,
    read: std::result::Result<Vec<MeetingApp>, CliError>,
) -> Option<CliError> {
    match read {
        Err(error) if matches!(shown, Some(Ok(_))) => Some(error),
        read => {
            *shown = Some(read);
            None
        }
    }
}

/// Whether a saved rule waits for the recording agent's next start: the
/// running agent did not reload it.
pub fn policy_waits_for_restart(v: &serde_json::Value) -> bool {
    v["daemon_reloaded"].as_bool() == Some(false)
}

/// `detect policy <app> <policy>` (the CLI saves it and reloads the agent).
pub fn detect_policy_args(app: &str, policy: &str) -> Vec<OsString> {
    args(["detect", "policy", app, policy])
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HelperRoute {
    Native,
    Running,
    Stopped,
}

struct MeProfileState {
    id: broscribe_core::PersonId,
    name: String,
    emails: Vec<String>,
    voice_saved: broscribe_core::Result<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MeIdentityBaseline {
    id: broscribe_core::PersonId,
    name: String,
    emails: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MeProfileLoad {
    Loading,
    Unreadable,
    Absent,
    Present(MeIdentityBaseline),
}

impl MeProfileLoad {
    fn baseline(&self) -> Option<&MeIdentityBaseline> {
        match self {
            Self::Present(baseline) => Some(baseline),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IdentitySubmission {
    full_name: String,
    full_emails: Vec<String>,
    edited_name: Option<String>,
    added_emails: Vec<String>,
    expected_name: Option<String>,
    expected_emails: Option<Vec<String>>,
    profile: MeProfileLoad,
}

impl IdentitySubmission {
    /// Callers must verify absence on disk when the profile was still loading or unreadable.
    fn spec_bytes(&self) -> Vec<u8> {
        match &self.profile {
            MeProfileLoad::Present(baseline) => identity_spec_with_expected(
                self.edited_name.as_deref(),
                &self.added_emails,
                self.expected_name.as_deref(),
                self.expected_emails.as_deref(),
                Some(baseline.id.as_str()),
                false,
            ),
            MeProfileLoad::Absent | MeProfileLoad::Loading | MeProfileLoad::Unreadable => {
                identity_spec_with_expected(
                    (!self.full_name.is_empty()).then_some(self.full_name.as_str()),
                    &self.full_emails,
                    None,
                    None,
                    None,
                    true,
                )
            }
        }
    }
}

/// Reads the active library's `Me` person independently of their voiceprint
/// summary so a corrupted/unreadable voiceprint file never hides a readable
/// `Me` profile. If no readable `Me` exists while some profiles could not be
/// read, returns an error so callers show unavailable instead of "not set up".
fn read_me_profile_state(
    library: &broscribe_core::Library,
) -> broscribe_core::Result<Option<MeProfileState>> {
    let (people, skipped) = library.list_people_with_skipped()?;
    let Some(me) = people.into_iter().find(|person| person.is_self) else {
        if !skipped.is_empty() {
            return Err(broscribe_core::Error::Schema(
                "person profile could not be read".into(),
            ));
        }
        return Ok(None);
    };
    let voice_saved = library
        .voiceprint_summary(&me.id)
        .map(|(owner, count, _)| owner == me.id && count > 0);
    Ok(Some(MeProfileState {
        id: me.id,
        name: me.name,
        emails: me.emails,
        voice_saved,
    }))
}

/// Reads the active library's `Me` person and whether they have at least one
/// saved voiceprint embedding owned by `Me` (even if the original reading audio
/// was removed). If no readable `Me` exists while some profiles could not be
/// read, returns an error so callers show unavailable instead of "not set up".
pub(crate) fn read_me_voice_state(
    library: &broscribe_core::Library,
) -> broscribe_core::Result<Option<(broscribe_core::PersonId, bool)>> {
    match read_me_profile_state(library)? {
        Some(me) => Ok(Some((me.id, me.voice_saved?))),
        None => Ok(None),
    }
}

fn is_helper_transport_failure(cause: &SetupCause) -> bool {
    match cause {
        SetupCause::Label(Key::AgentStatusStopped | Key::FeedbackAgentStartPrompt) => true,
        SetupCause::Agent(error) => matches!(
            error.code.as_str(),
            crate::daemon::AGENT_UNREACHABLE
                | crate::daemon::AGENT_UNCERTAIN
                | crate::daemon::AGENT_NOT_OPERATIONAL
                | broscribe_ipc::IpcError::SHUTTING_DOWN
        ),
        _ => false,
    }
}

#[cfg(test)]
type HelperRouteProbe = Arc<dyn Fn(&Path) -> Result<HelperRoute, SetupCause> + Send + Sync>;

fn helper_route(data_dir: &Path) -> Result<HelperRoute, SetupCause> {
    let socket = Endpoint::new(data_dir);
    let method = Call::Ping.method();
    // Setup may ask right after it started the agent: allow its first answer.
    if let Some(mut client) = Client::connect_daemon(&socket, ANSWER_TIMEOUT)
        .map_err(|e| SetupCause::Label(crate::daemon::connect_failure(method, &e)))?
    {
        crate::daemon::require_operational_agent(&mut client)
            .map_err(|e| SetupCause::Agent(crate::daemon::agent_failure(method, e)))?;
        return Ok(HelperRoute::Running);
    }
    let exe = std::env::current_exe().map_err(SetupCause::io)?;
    NativePlatform::autostart(exe)
        .is_enabled()
        .map(|installed| {
            if installed {
                HelperRoute::Stopped
            } else {
                HelperRoute::Native
            }
        })
        .map_err(|e| {
            tracing::warn!(code = e.code(), "checking whether the agent is installed");
            SetupCause::core(e)
        })
}

pub(crate) fn helper_call(
    data_dir: &Path,
    call: Call,
    timeout: Duration,
) -> Result<Value, SetupCause> {
    let socket = Endpoint::new(data_dir);
    let method = call.method();
    let failure = |e| {
        SetupCause::Agent(crate::daemon::agent_failure(
            method,
            crate::daemon::agent_call_error(e),
        ))
    };
    if call.is_mutating() {
        Client::call_mutating(&socket, call, timeout).map_err(failure)
    } else {
        Client::connect_daemon(&socket, timeout)
            .map_err(|e| SetupCause::Label(crate::daemon::connect_failure(method, &e)))?
            .ok_or(SetupCause::Label(Key::FeedbackAgentStartPrompt))?
            .call(call)
            .map_err(failure)
    }
}

impl PcmSink for Clip {
    fn format(&mut self, sample_rate: u32) -> broscribe_core::Result<()> {
        self.sample_rate = sample_rate;
        Ok(())
    }
    fn samples(&mut self, mono: &[f32]) -> broscribe_core::Result<()> {
        self.clipped += mono.iter().filter(|s| s.abs() >= 0.99).count();
        self.samples.extend_from_slice(mono);
        Ok(())
    }
}

/// Keep the test tied to the input the stream opened. The device list is
/// loaded independently and can still be empty or describe a previous route.
#[derive(Default)]
struct MicCheck {
    audio: broscribe_core::config::AudioConfig,
    channel: InputChannel,
    name: Option<String>,
    system_default: bool,
    peaks: Vec<f32>,
    outcome: Option<Outcome>,
}

#[derive(Default)]
struct SampleInput {
    device: Option<String>,
    name: Option<String>,
    channel: InputChannel,
}

struct HelperSample {
    clip: Clip,
    input: SampleInput,
    peaks: Vec<f32>,
}

/// A capture in the helper: the clip and the input device the helper
/// opened (`device_id`: the pinned microphone, `None` for the system
/// default input).
fn capture_helper_sample(
    purpose: CapturePurpose,
    session: String,
    cache_dir: &Path,
    request: impl FnOnce(Call, Duration) -> Result<Value, SetupCause>,
) -> Result<HelperSample, SetupCause> {
    request(
        Call::CaptureSample {
            session,
            seconds: purpose.limit().as_secs_f64(),
            purpose: match purpose {
                CapturePurpose::MicCheck => "audio_check",
                CapturePurpose::TryIt => "try_it",
                CapturePurpose::Passage | CapturePurpose::Confirmation => "enrollment",
            }
            .into(),
        },
        purpose.limit() + Duration::from_secs(10),
    )
    .and_then(|value| {
        let device = value["device_id"].as_str().map(str::to_owned);
        let name = value["device_name"].as_str().map(str::to_owned);
        let peaks = broscribe_ipc::protocol::sample_channel_peaks(&value);
        let channel = serde_json::from_value(value["input_channel"].clone()).unwrap_or_default();
        let input = SampleInput {
            device,
            name,
            channel,
        };
        helper_clip(value, cache_dir).map(|clip| HelperSample { clip, input, peaks })
    })
}

fn helper_clip(value: Value, cache_dir: &Path) -> Result<Clip, SetupCause> {
    let path = PathBuf::from(
        value["path"]
            .as_str()
            .ok_or(SetupCause::Label(Key::FeedbackAgentSampleMissing))?,
    );
    let dir = path
        .parent()
        .ok_or(SetupCause::Label(Key::FeedbackAgentSampleInvalid))?;
    if path.file_name().is_none_or(|name| name != "sample.wav")
        || dir.parent() != Some(cache_dir.join("helper-capture").as_path())
        || dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| !name.starts_with(broscribe_platform::paths::HELPER_SAMPLE_PREFIX))
    {
        return Err(SetupCause::Label(Key::FeedbackAgentSampleInvalid));
    }
    let mut clip = Clip {
        samples: Vec::new(),
        sample_rate: 0,
        clipped: 0,
    };
    let result = NativePlatform::decoder_chain()
        .decode(&path, &mut clip)
        .map_err(|e| {
            tracing::warn!(code = e.code(), "decoding the agent's sample");
            SetupCause::core(e)
        });
    remove_dir(dir);
    result.map(|_| clip)
}

/// The helper waits up to 120 s for the user to answer a permission prompt
/// (`MacDeviceInfo::request_permission`); the app waits longer, so a slow
/// answer is not reported as an error.
const PERMISSION_WAIT: Duration = Duration::from_secs(130);
const _: () = assert!(PERMISSION_WAIT.as_secs() > 120);
/// A permission status read prompts nobody and answers at once.
const PERMISSION_STATUS_WAIT: Duration = Duration::from_secs(5);

/// The helper call for a permission refresh: a request (`Some`) may wait on
/// the user's answer, a status read must not.
pub(crate) fn permission_call(permission: Option<&str>) -> (Call, Duration) {
    match permission {
        Some(permission) => (
            Call::PermissionsRequest {
                permission: permission.into(),
            },
            PERMISSION_WAIT,
        ),
        None => (Call::PermissionsStatus, PERMISSION_STATUS_WAIT),
    }
}

/// After "Allow Accessibility" the grant arrives later, in System Settings:
/// step 2 re-reads it this often while it is shown, for at most
/// [`ACCESSIBILITY_POLL_LIMIT`] (and whenever the window becomes active).
const ACCESSIBILITY_POLL_INTERVAL: Duration = Duration::from_secs(1);
const ACCESSIBILITY_POLL_LIMIT: Duration = Duration::from_secs(180);

/// Step 2's "Install BroScribe Agent": the CLI registers it as a login
/// item, then starts it (design §4.1 step 2).
fn helper_install_commands() -> [Vec<OsString>; 2] {
    [args(["daemon", "install"]), args(["daemon", "start"])]
}

/// launchd starts the agent asynchronously: Install waits this long, at most,
/// for it to answer on its socket.
const HELPER_START_WAIT: Duration = Duration::from_secs(5);
const HELPER_START_POLL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
enum HelperInstall {
    Idle,
    Running,
    Failed(CliError),
}

/// Length of the audio check's test sound (as `broscribe audio-check`).
const AUDIO_CHECK_SECONDS: f64 = 4.0;

/// Echo handling names (`broscribe_dsp::EchoHandling`, snake case) and labels.
const ECHO_HANDLINGS: [(&str, Key, Key); 3] = [
    (
        "none",
        Key::SetupStepsEchoKeep,
        Key::SetupStepsEchoKeepDetail,
    ),
    (
        "residue_gating",
        Key::SetupStepsEchoMute,
        Key::SetupStepsEchoMuteDetail,
    ),
    (
        "full_aec",
        Key::SetupStepsEchoCancel,
        Key::SetupStepsEchoCancelDetail,
    ),
];

/// Step 5: what the helper measured, and on which devices.
#[derive(Clone, Debug, PartialEq)]
struct AudioCheckResult {
    channel: InputChannel,
    input_identified: bool,
    delay_ms: Option<f64>,
    leakage_db: Option<f64>,
    recommendation: String,
    bluetooth_call_profile: bool,
    /// The setup a remote meeting on these devices is recorded with.
    setup: Option<String>,
    input: broscribe_platform::DeviceDetails,
    output: broscribe_platform::DeviceDetails,
}

impl AudioCheckResult {
    fn matches_input(&self, config: &Config) -> bool {
        config
            .audio
            .can_calibrate(&self.input.id, self.channel.selected())
    }

    /// Why Continue saves nothing: the echo path was not measured, so the
    /// recommendation is a default and not a finding, or the system did not
    /// name the devices, so the finding could be reused on others.
    fn unsaved(&self) -> Option<Key> {
        if matches!(self.channel, InputChannel::Unavailable { .. }) {
            Some(Key::SetupStepsChannelUnavailable)
        } else if self.delay_ms.is_none() || self.leakage_db.is_none() {
            Some(Key::SetupStepsUnmeasured)
        } else if !self.input_identified || !is_known_pair(&self.input.id, &self.output.id) {
            Some(Key::SetupStepsUnknownDevices)
        } else {
            None
        }
    }
}

/// Runs the helper's `audio_check` (it plays the synthetic test sound and
/// listens) and ties the report to the microphone it measured and the default
/// output, which must not change while the check runs.
fn run_audio_check(
    devices: &dyn broscribe_platform::DeviceInfo,
    request: impl FnOnce(Call, Duration) -> Result<Value, SetupCause>,
) -> Result<AudioCheckResult, SetupCause> {
    let list = || devices.devices().map_err(SetupCause::core);
    let pair = |all: &[_], mic: Option<&str>| -> Result<_, SetupCause> {
        let (input, output) = recording_pair(all, mic);
        Ok((
            input.ok_or(SetupCause::Label(Key::FeedbackAgentInputMissing))?,
            output.ok_or(SetupCause::Label(Key::FeedbackAgentOutputMissing))?,
        ))
    };
    let before = list()?;
    pair(&before, None)?;
    let value = request(
        Call::audio_check(AUDIO_CHECK_SECONDS),
        Duration::from_secs_f64(AUDIO_CHECK_SECONDS) + Duration::from_secs(20),
    )?;
    // The pinned microphone while it is connected, else the default input.
    let mic = value["device_id"].as_str();
    let (input, output) = pair(&before, mic)?;
    let (after_input, after_output) = pair(&list()?, mic)?;
    let checked = broscribe_platform::devices::CheckedInput::read(&value, Some(&input.id))
        .ok_or(SetupCause::Label(Key::FeedbackAgentDeviceChanged))?;
    if checked.changed(&input.id)
        || after_input.id != input.id
        || after_output.id != output.id
        || after_output.output_data_source != output.output_data_source
    {
        return Err(SetupCause::Label(Key::FeedbackAgentDeviceChanged));
    }
    let recommendation = value["recommendation"]
        .as_str()
        .filter(|r| ECHO_HANDLINGS.iter().any(|(id, _, _)| id == r))
        .ok_or(SetupCause::Label(Key::FeedbackAgentEchoMissing))?
        .to_owned();
    Ok(AudioCheckResult {
        channel: checked.channel,
        input_identified: checked.uid.is_some(),
        delay_ms: value["delay_ms"].as_f64(),
        leakage_db: value["leakage_db"].as_f64(),
        recommendation,
        bluetooth_call_profile: value["bluetooth_call_profile"].as_bool().unwrap_or(false)
            || after_output.is_bluetooth_call_profile(),
        setup: value["setup"].as_str().map(str::to_owned),
        input: after_input,
        output: after_output,
    })
}

/// Labels of the setups the helper detects (`broscribe_dsp::Setup`, snake case).
const SETUP_LABELS: [(&str, Key); 6] = [
    ("headphones", Key::SetupStepsHeadphones),
    ("speakerphone_aec", Key::SetupStepsSpeakerphone),
    ("speakers_mic", Key::SetupStepsSpeakers),
    ("bluetooth_call", Key::SetupStepsHeadset),
    ("hybrid_room", Key::SetupStepsHybrid),
    ("in_person", Key::SetupStepsInPerson),
];

fn audio_check_measurements_in(locale: Locale, result: &AudioCheckResult) -> String {
    let delay = result.delay_ms.map_or_else(
        || i18n::t_in(locale, Key::SetupStepsDelayUnknown).into(),
        |ms| i18n::fmt_in(locale, Key::SetupStepsDelay, &[("ms", &format!("{ms:.0}"))]),
    );
    let leakage = result.leakage_db.map_or_else(
        || i18n::t_in(locale, Key::SetupStepsLevelUnknown).into(),
        |db| {
            let db = format!("{db:.0}").replace('-', "−");
            i18n::fmt_in(locale, Key::SetupStepsLevel, &[("db", &db)])
        },
    );
    format!("{delay} · {leakage}")
}

fn setup_label_in(locale: Locale, setup: &str) -> &str {
    SETUP_LABELS
        .iter()
        .find(|(id, _)| *id == setup)
        .map_or(setup, |(_, key)| i18n::t_in(locale, *key))
}

/// The config entry the record pipeline reads for this device pair.
fn audio_check_choice(
    result: &AudioCheckResult,
    handling: &str,
) -> broscribe_core::config::AudioCheckChoice {
    broscribe_core::config::AudioCheckChoice {
        saved_order: 0,
        input_uid: result.input.id.clone(),
        input_channel: result.channel.selected(),
        output_uid: result.output.id.clone(),
        output_data_source: result.output.output_data_source.clone(),
        echo_handling: handling.to_owned(),
    }
}

/// What Continue saves for the checked pair: only a real measurement
/// replaces the pair's choice.
fn audio_check_to_save(
    result: &AudioCheckResult,
    echo_choice: Option<&str>,
) -> Option<broscribe_core::config::AudioCheckChoice> {
    result
        .unsaved()
        .is_none()
        .then(|| audio_check_choice(result, echo_choice.unwrap_or(&result.recommendation)))
}

/// Keep failures in their original form until the step is drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupCause {
    Label(Key),
    Command(CliError),
    Agent(IpcError),
}

impl SetupCause {
    fn io(error: std::io::Error) -> Self {
        Self::Label(io_cause_key(&error))
    }

    pub(crate) fn core(error: broscribe_core::Error) -> Self {
        match error {
            broscribe_core::Error::Io { source, .. } => Self::io(source),
            error => Self::Command(CliError::from_core(&error)),
        }
    }

    pub(crate) fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Label(key) => i18n::t_in(locale, *key).into(),
            Self::Command(error) => error.user_text_in(locale),
            Self::Agent(error) => crate::daemon::agent_error_text_in(locale, error),
        }
    }

    pub(crate) fn failure_in(&self, locale: Locale, what: Key) -> String {
        failure_text(
            i18n::t_in(locale, what),
            &sentence(&self.text_in(locale)),
            "",
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Done(Key),
    NoAudio(HostPlatform),
    ProgressFailed(SetupCause),
    Models(crate::model_catalog::ProfileModelsError),
    Invalid(Key),
    Failure(Key, SetupCause),
    Microphone(HostPlatform, SetupCause),
}

impl Outcome {
    fn succeeded(&self) -> bool {
        matches!(self, Self::Done(_))
    }

    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Done(key) | Self::Invalid(key) => i18n::t_in(locale, *key).into(),
            Self::NoAudio(host) => failure_text(
                i18n::t_in(locale, Key::FeedbackAgentNoAudio),
                "",
                microphone_instructions(locale, *host),
            ),
            Self::ProgressFailed(cause) => failure_text(
                i18n::t_in(locale, Key::FeedbackAgentProgressFailed),
                &sentence(&cause.text_in(locale)),
                i18n::t_in(locale, Key::FeedbackAgentProgressStays),
            ),
            Self::Models(error) => error.text_in(locale),
            Self::Failure(key, cause) => cause.failure_in(locale, *key),
            Self::Microphone(host, cause) => failure_text(
                i18n::t_in(locale, Key::FeedbackAgentMicrophone),
                &cause.text_in(locale),
                microphone_instructions(locale, *host),
            ),
        }
    }
}

// Render the same registry failure on the step, during a download, or after
// saving a changed profile. Only the English CLI supplies the detailed cause.
fn setup_models(list: &crate::model_catalog::ModelsList) -> Result<Vec<&ModelRow>, Outcome> {
    required_profile_models(list).map_err(Outcome::Models)
}

/// Setup asks about no licence: Settings does.
fn setup_can_download(row: &ModelRow) -> bool {
    row.license_verified && row.platform_supported
}

#[derive(Clone, Debug, Default)]
struct MachineInfo {
    memory: u64,
    free_disk: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
struct Passage {
    lang: String,
    text: String,
    confirmation: String,
}

const VOICE_LANGUAGES: [&str; 4] = ["en", "pt-BR", "pt-PT", "fr-FR"];

/// Where the Your voice step is; the step's prompt and actions follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoiceStage {
    /// Recording 1 or 2 is being captured.
    Recording(CapturePurpose),
    /// The enrollment child runs.
    Processing,
    /// Recording 1 is being checked.
    Checking,
    /// Recording 1 passed its check: recording 2 (optional) comes next.
    Phrase,
    /// Recording 1 starts (again) from here.
    Start,
}

impl VoiceStage {
    /// Whether the confirmation reading (recording 2) is shown instead of the
    /// first reading.
    fn shows_phrase(self) -> bool {
        matches!(
            self,
            VoiceStage::Phrase | VoiceStage::Recording(CapturePurpose::Confirmation)
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
enum TryState<T> {
    Idle,
    Running,
    Cancelled,
    Unverified,
    Done(Result<T, SetupCause>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TryMe {
    Named,
    Suggested,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TryResult {
    text: String,
    me: TryMe,
    meeting: Option<MeetingId>,
    saved_before_cancel: bool,
}

impl TryResult {
    fn from_reply(reply: Value) -> Result<Self, SetupCause> {
        if reply["committed"].as_bool() == Some(false) {
            return Err(SetupCause::Label(Key::FeedbackAgentSessionEnded));
        }
        let text = reply["transcript"]
            .as_str()
            .ok_or(SetupCause::Label(Key::FeedbackAgentIncomplete))?
            .to_owned();
        let me = match reply["me"].as_str() {
            Some("named") => TryMe::Named,
            Some("suggested") => TryMe::Suggested,
            // Older CLI replies still have the boolean.
            None if reply["recognised_me"] == true => TryMe::Named,
            _ => TryMe::None,
        };
        Ok(Self {
            text,
            me,
            meeting: reply["meeting_id"].as_str().and_then(|id| id.parse().ok()),
            saved_before_cancel: false,
        })
    }
}

/// Computed only for a Try it recording the user asked to keep.
struct RecordingFingerprint {
    sha256: String,
    bytes: u64,
}

#[cfg(test)]
type PermissionsReader = Arc<
    dyn Fn(Option<&'static str>) -> futures::future::BoxFuture<'static, Result<Value, SetupCause>>
        + Send
        + Sync,
>;

pub struct SetupAssistant {
    state: Entity<AppState>,
    deps: SetupDeps,
    system_settings: Arc<dyn SystemSettingsOpener>,
    step: Step,
    rendered_step: Step,
    assistant_focus: FocusHandle,
    heading_focus: FocusHandle,
    nav_focus: FocusHandle,
    nav_cursor: usize,
    all_steps_focus: FocusHandle,
    body_scroll: gpui::ScrollHandle,
    footer_scroll: gpui::ScrollHandle,
    steps_scroll: gpui::ScrollHandle,
    continue_focus: FocusHandle,
    step_action_focus: FocusHandle,
    back_focus: FocusHandle,
    close_focus: FocusHandle,
    models_link_focus: FocusHandle,
    keep_focus: FocusHandle,
    discard_focus: FocusHandle,
    discard: Option<DiscardConfirmation>,
    narrow: bool,
    /// Bumped by navigation and by every Continue/Finish: a progress write
    /// moves on or closes only while it is still the newest, on its step.
    advance_generation: u64,
    /// A Continue/Finish progress write is in flight.
    advancing: bool,
    /// Clearing a previous deferral belongs to the window, across step changes.
    resuming: bool,
    /// "Set up later" is queued or being saved, and Setup closes after it.
    deferring: bool,

    // Language and speech model
    preferred_languages_saving: bool,
    failed_language_add: Option<String>,
    speech_model_manually_chosen: bool,
    last_observed_asr: String,
    pending_auto_preselect_asr: Option<String>,
    auto_preselected_asr: Option<String>,
    last_auto_preselect_attempt: Option<(Vec<String>, String)>,
    last_effective_passage_lang: Option<String>,
    progress_error: Option<Outcome>,
    language_error: Option<SetupCause>,
    capture_error: Option<Outcome>,
    settings_error: Option<ElementId>,
    agent_start_error: Option<Outcome>,
    legacy_outcome: Option<Outcome>,

    // Capture
    capture_generation: u64,
    capture: Option<ActiveCapture>,
    devices: Option<std::result::Result<Vec<AudioDevice>, SetupCause>>,
    /// The microphone the user chose; `None` follows the system default.
    device: Option<String>,
    try_channel: InputChannel,
    mic_check: MicCheck,
    // Audio check
    audio_check: Option<Result<AudioCheckResult, SetupCause>>,
    /// Live meters of the running audio check.
    audio_check_meters: HelperMeters,
    audio_check_clipped: bool,
    audio_checking: bool,
    measurements_open: bool,
    echo_choice: Option<String>,
    helper: Option<std::result::Result<HelperRoute, SetupCause>>,
    /// Set when a daemon disconnect or state change arrives mid-capture or
    /// during audio check; consumed once that operation settles.
    helper_refresh_pending: bool,
    #[cfg(test)]
    helper_route_probe: Option<HelperRouteProbe>,
    permissions: Option<Result<Value, SetupCause>>,
    /// Only the newest permission read is shown.
    permissions_generation: u64,
    permission_request_pending: bool,
    #[cfg(test)]
    permissions_reader: Option<PermissionsReader>,
    notifier: Arc<dyn broscribe_platform::Notifier>,
    notification_authorization: Option<NotificationAuthorization>,
    notifications_generation: u64,
    accessibility_answered: bool,
    agent_location_advisory: bool,
    recording_devices: Option<Result<Vec<super::settings::InputDevice>, CliError>>,
    devices_generation: u64,
    accessibility_trusted: bool,
    accessibility: Arc<dyn broscribe_platform::AppUiReader>,
    /// Re-reads the Accessibility grant after a request (dropping it stops).
    accessibility_poll: Option<Task<()>>,
    helper_install: HelperInstall,

    // Models
    machine: Option<MachineInfo>,
    models_expanded: bool,
    profile_notice: Option<Outcome>,

    // Your voice
    window: gpui::AnyWindowHandle,
    name: Entity<InputState>,
    emails: Entity<InputState>,
    saved_identity: (String, String),
    me_profile: MeProfileLoad,
    /// True while a profile refresh is in flight (blocks resubmitting after a
    /// stale conflict before fresh People values have loaded).
    me_refreshing: bool,
    /// Explicit user-added email addresses preserved across a `stale_person`
    /// refresh so reconciling with People never re-adds removed addresses.
    pending_stale_emails: Option<Vec<String>>,
    /// Original email baseline when the Emails field was edited without a
    /// live window handle for input reconciliation.
    email_edit_origin: Option<Vec<String>>,
    identity_error: Option<IdentityError>,
    identity_save_error: Option<Outcome>,
    voice_saved: Option<bool>,
    voice_read_failed: bool,
    voice_generation: u64,
    people_revision: u64,
    voice_details: bool,
    passage: Option<std::result::Result<Passage, CliError>>,
    /// An explicit reading-language choice is local to this assistant.
    passage_language: Option<String>,
    passage_generation: u64,
    /// Recording 1, held only once its check said `ready`.
    passage_clip: Option<Clip>,
    /// The input device recording 1 was made on, recorded with the voice.
    passage_input: SampleInput,
    /// The running check of recording 1 (its clip travels with the task).
    reading_check: Option<ReadingCheckJob>,
    reading_feedback: Option<ReadingFeedback>,
    voice_job: Option<VoiceJob>,
    voice_outcome: Option<VoiceOutcome>,
    /// Whether a Me person exists, loaded off GPUI's loop with the step
    /// (`None` until known).
    me_exists: Option<bool>,
    /// The phrase recorded while the Name/Email fields were not valid; kept
    /// with [`Self::passage_clip`] until they are fixed and submitted.
    confirmation_clip: Option<Clip>,
    /// A fallback specific to the confirmation, distinct from recording 1.
    confirmation_mix: Option<(u16, u16)>,

    // Summaries: the shared provider view, LLM providers only. Leaving the
    // step or closing drops its API-key draft and consent question.
    providers: Entity<ProvidersView>,

    // Meeting apps
    meeting_apps: Option<std::result::Result<Vec<MeetingApp>, CliError>>,
    /// The last read failed, with the rules before it still shown.
    meeting_apps_error: Option<CliError>,
    /// `detect status` answered `enabled: false`.
    detection_off: bool,
    /// The newest `detect status` read or save; an older read's answer is
    /// dropped.
    meeting_apps_generation: u64,
    policy_errors: BTreeMap<String, Outcome>,
    /// A rule is being saved: the step stays until the answer.
    policy_saving: bool,
    /// Apps whose saved rule the running agent has not loaded.
    policies_waiting: BTreeSet<String>,

    // Storage
    retention_days: Entity<InputState>,
    retention: RetentionGuard,

    // Try it
    try_state: TryState<TryResult>,
    save_try_as_meeting: bool,
    try_job: Option<VoiceJob>,
    try_recording: Option<Arc<OnceLock<RecordingFingerprint>>>,
    pending_cancel: Option<futures::future::Shared<Task<()>>>,

    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SetupEvent> for SetupAssistant {}

impl SetupAssistant {
    pub fn new(
        state: Entity<AppState>,
        deps: SetupDeps,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = state.read(cx).config().clone();
        let initial_asr = config.profile.asr.clone();
        let initial_passage_lang = effective_default_passage_language(&config);
        let initial_people_revision = state.read(cx).people_revision();
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::SetupNameHint, cx))
                .default_value(config.setup.name.clone().unwrap_or_default())
        });
        let emails = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::SetupEmailHint, cx))
                .default_value(config.setup.emails.join(", "))
        });
        let retention_days = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::SetupDaysHint, cx))
                .default_value(retention_days_text(&config))
        });
        let downloads = state.read(cx).model_downloads().clone();
        let model_catalog = state.read(cx).model_catalog().clone();
        let mut subscriptions = vec![
            cx.observe_global_in::<i18n::ActiveLocale>(window, |this: &mut Self, window, cx| {
                for (field, key) in [
                    (&this.name, Key::SetupNameHint),
                    (&this.emails, Key::SetupEmailHint),
                    (&this.retention_days, Key::SetupDaysHint),
                ] {
                    field.update(cx, |input, cx| {
                        input.set_placeholder(i18n::t(key, cx), window, cx)
                    });
                }
                if this.identity_error.is_some() {
                    this.identity_error = this.voice_identity(cx).err();
                }
                cx.notify();
            }),
            cx.observe(&downloads, |this, _, cx| {
                this.sync_passage_language_from_config(cx);
                this.maybe_preselect_best_speech_model(cx);
                cx.notify();
            }),
            cx.observe(&model_catalog, |this, _, cx| {
                this.sync_passage_language_from_config(cx);
                this.maybe_preselect_best_speech_model(cx);
                cx.notify();
            }),
            cx.subscribe_in(&retention_days, window, |this, _, event, window, cx| {
                if this.step == Step::Storage
                    && matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur)
                {
                    this.save_retention_days(window, cx);
                }
            }),
            cx.observe_in(&state, window, |this, _, window, cx| {
                let checking_mic = this
                    .capture
                    .as_ref()
                    .is_some_and(|capture| capture.purpose == CapturePurpose::MicCheck);
                if (checking_mic || this.mic_check.outcome.is_some())
                    && this.mic_check.audio != this.state.read(cx).config().audio
                {
                    if checking_mic {
                        this.cancel_capture(cx);
                    }
                    this.mic_check = MicCheck::default();
                }
                this.sync_passage_language_from_config(cx);
                this.maybe_preselect_best_speech_model(cx);
                let people_revision = this.state.read(cx).people_revision();
                if people_revision != this.people_revision {
                    this.people_revision = people_revision;
                    if matches!(
                        this.step,
                        Step::Ready | Step::Overview | Step::Voice | Step::TryIt
                    ) {
                        this.refresh_me_exists(false, cx);
                    }
                }
                let saved = retention_days_text(this.state.read(cx).config());
                this.retention.follow_days(saved, window, cx);
                cx.notify();
            }),
            // Quitting: invalidate an enrollment token under the lock, then
            // kill the setup children (plan item 22). `AppState::on_quit`
            // leaves the setup children alone while an assistant is alive.
            // Helper-capture cancellations and device stops this release
            // starts are awaited too (bounded); recordings are not touched.
            cx.on_app_quit(|this, cx| {
                this.release(cx);
                let pending = this.pending_cancel.take();
                let runs = SetupRuns::quit(cx);
                let children = this.state.read(cx).cli().children().clone();
                let executor = cx.background_executor().clone();
                let admission = this.state.read(cx).cli().admission();
                async move {
                    let _admission = admission;
                    finish_setup_quit(
                        async move {
                            let pending = async move {
                                if let Some(pending) = pending {
                                    pending.await;
                                }
                            };
                            futures::join!(pending, runs);
                        },
                        executor.timer(QUIT_CANCEL_TIMEOUT),
                        move || children.cancel_setup_children(),
                    )
                    .await;
                }
            }),
            cx.on_release(|this, cx| {
                this.release(cx);
                this.state.update(cx, |s, _| s.setup_assistant_closed());
            }),
            // Back from System Settings: the Accessibility grant, config, or
            // model store may have changed.
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    if this.step != Step::Welcome {
                        this.state.update(cx, |s, cx| s.schedule_config_reload(cx));
                        let catalog = this.state.read(cx).model_catalog().clone();
                        let should_refresh = {
                            let c = catalog.read(cx);
                            !c.loading() && !c.doctor_running() && !c.is_busy(cx)
                        };
                        if should_refresh {
                            catalog.update(cx, |c, cx| c.schedule_refresh(cx));
                        }
                    }
                    if this.step == Step::MeetingApps {
                        this.load_meeting_apps(cx);
                    } else if matches!(this.step, Step::AudioCheck | Step::Voice | Step::TryIt) {
                        if this.capture.is_none() && !this.audio_checking {
                            this.load_devices(cx);
                        } else {
                            this.helper_refresh_pending = true;
                        }
                    } else {
                        this.refresh_recording_access(cx);
                    }
                }
            }),
        ];
        for (input, name_field) in [(&name, true), (&emails, false)] {
            subscriptions.push(
                cx.subscribe_in(input, window, move |this, _, event, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        if matches!(
                            (&this.identity_error, name_field),
                            (Some(IdentityError::Name(_)), true)
                                | (Some(IdentityError::Email(_)), false)
                        ) {
                            this.identity_error = None;
                        }
                        this.identity_save_error = None;
                        cx.notify();
                    }
                }),
            );
        }
        if let Some(agent) = state.read(cx).agent_starter() {
            subscriptions.push(cx.observe(&agent, |this: &mut Self, _, cx| {
                if matches!(this.step, Step::Permissions | Step::Ready) {
                    this.load_devices(cx);
                    this.refresh_permissions(None, cx);
                    cx.notify();
                } else if matches!(this.step, Step::AudioCheck | Step::Voice | Step::TryIt) {
                    if this.capture.is_none() && !this.audio_checking {
                        this.load_devices(cx);
                        cx.notify();
                    } else {
                        this.helper_refresh_pending = true;
                    }
                }
            }));
        }
        // Live levels of captures running in the helper (design §4.1).
        if let Some(daemon) = state.read(cx).daemon().cloned() {
            subscriptions.push(cx.subscribe(&daemon, |this, _, event: &DaemonEvent, cx| {
                this.helper_event(event, cx)
            }));
        }
        state.update(cx, |s, _| s.setup_assistant_opened());
        let cache = state.read(cx).paths().cache_dir.clone();
        state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                remove_orphan_capture_dirs(&cache)
            })
            .detach();
        let accessibility: Arc<dyn broscribe_platform::AppUiReader> =
            Arc::from(NativePlatform::app_ui_reader());
        let providers =
            cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::Llm, cx).in_setup());
        let mut retention = RetentionGuard::new(cx);
        retention.bind_days_input(&retention_days, cx);
        let step = resume_step(&config);
        let paths = state.read(cx).paths();
        let notifier = Arc::from(NativePlatform::notifier(
            paths
                .data_dir_overridden
                .then_some(paths.data_dir.as_path()),
        ));
        let assistant_focus = cx.focus_handle();
        cx.on_focus_lost(window, |this, window, cx| {
            if let Some(target) = window.focus_lost_restore_target(cx)
                && this.assistant_focus.contains(&target, window)
            {
                // Wait for the draw to finish so focusing the heading refreshes the window.
                let previous = window.focused(cx);
                let assistant = this.assistant_focus.clone();
                let heading = this.heading_focus.clone();
                window.defer(cx, move |window, cx| {
                    if window.focused(cx) == previous && assistant.contains(&heading, window) {
                        heading.focus(window, cx);
                    }
                });
            }
        })
        .detach();
        let heading_focus = cx.focus_handle();
        heading_focus.focus(window, cx);
        let mut this = Self {
            step,
            rendered_step: step,
            assistant_focus,
            heading_focus,
            nav_focus: cx.focus_handle(),
            nav_cursor: step.position().unwrap_or(0),
            all_steps_focus: cx.focus_handle(),
            body_scroll: gpui::ScrollHandle::new(),
            footer_scroll: gpui::ScrollHandle::new(),
            steps_scroll: gpui::ScrollHandle::new(),
            continue_focus: cx.focus_handle(),
            step_action_focus: cx.focus_handle(),
            back_focus: cx.focus_handle(),
            close_focus: cx.focus_handle(),
            models_link_focus: cx.focus_handle(),
            keep_focus: cx.focus_handle(),
            discard_focus: cx.focus_handle(),
            discard: None,
            narrow: Self::is_narrow(window),
            advance_generation: 0,
            advancing: false,
            resuming: false,
            deferring: false,
            state,
            deps,
            system_settings: Arc::new(NativePlatform::system_settings()),
            preferred_languages_saving: false,
            failed_language_add: None,
            speech_model_manually_chosen: false,
            last_observed_asr: initial_asr,
            pending_auto_preselect_asr: None,
            auto_preselected_asr: None,
            last_auto_preselect_attempt: None,
            last_effective_passage_lang: initial_passage_lang,
            progress_error: None,
            language_error: None,
            capture_error: None,
            settings_error: None,
            agent_start_error: None,
            legacy_outcome: None,
            capture_generation: 0,
            capture: None,
            devices: None,
            device: None,
            try_channel: InputChannel::Average,
            mic_check: MicCheck::default(),
            audio_check: None,
            audio_check_meters: HelperMeters::default(),
            audio_check_clipped: false,
            audio_checking: false,
            measurements_open: false,
            echo_choice: None,
            helper: None,
            helper_refresh_pending: false,
            #[cfg(test)]
            helper_route_probe: None,
            permissions: None,
            permissions_generation: 0,
            permission_request_pending: false,
            #[cfg(test)]
            permissions_reader: None,
            notifier,
            notification_authorization: None,
            notifications_generation: 0,
            accessibility_answered: false,
            agent_location_advisory: false,
            recording_devices: None,
            devices_generation: 0,
            accessibility_trusted: accessibility.is_trusted(),
            accessibility,
            accessibility_poll: None,
            helper_install: HelperInstall::Idle,
            machine: None,
            models_expanded: false,
            profile_notice: None,
            window: window.window_handle(),
            name,
            emails,
            saved_identity: (
                config.setup.name.unwrap_or_default(),
                config.setup.emails.join(", "),
            ),
            me_profile: MeProfileLoad::Loading,
            me_refreshing: false,
            pending_stale_emails: None,
            email_edit_origin: None,
            identity_error: None,
            identity_save_error: None,
            voice_saved: None,
            voice_read_failed: false,
            voice_generation: 0,
            people_revision: initial_people_revision,
            voice_details: false,
            passage: None,
            passage_language: None,
            passage_generation: 0,
            passage_clip: None,
            passage_input: SampleInput::default(),
            reading_check: None,
            reading_feedback: None,
            voice_job: None,
            voice_outcome: None,
            me_exists: None,
            confirmation_clip: None,
            confirmation_mix: None,
            providers,
            meeting_apps: None,
            meeting_apps_error: None,
            detection_off: false,
            meeting_apps_generation: 0,
            policy_errors: BTreeMap::new(),
            policy_saving: false,
            policies_waiting: BTreeSet::new(),
            retention_days,
            retention,
            try_state: TryState::Idle,
            save_try_as_meeting: false,
            try_job: None,
            try_recording: None,
            pending_cancel: None,
            busy: false,
            _subscriptions: subscriptions,
        };
        this.enter_step(cx);
        this
    }

    #[cfg(test)]
    pub(crate) fn step(&self) -> Step {
        self.step
    }

    // ---- navigation ----

    pub(crate) fn is_capturing(&self) -> bool {
        self.capture.is_some()
    }

    /// Whether a step, a recording rule or a change to deferral is being saved.
    fn saving(&self) -> bool {
        self.advancing
            || self.resuming
            || self.deferring
            || self.policy_saving
            || (self.step == Step::Voice && self.me_refreshing)
    }

    /// Whether the step waits: for a check or a rule whose answer it shows, or
    /// for Setup to close.
    fn step_held(&self) -> bool {
        self.policy_saving || self.deferring || (self.busy && self.step == Step::AudioCheck)
    }

    fn go_to(&mut self, step: Step, cx: &mut Context<Self>) {
        if step == self.step || self.step_held() {
            return;
        }
        // A Continue still saving belongs to the step being left.
        self.advance_generation += 1;
        self.advancing = false;
        self.retention.invalidate();
        if self.step == Step::Summaries {
            self.providers
                .update(cx, |providers, cx| providers.reset_drafts(cx));
        }
        self.accessibility_poll = None;
        self.cancel_capture(cx);
        if self.voice_job.is_some() {
            self.cancel_voice(cx);
        }
        self.discard_try(cx);
        self.cancel_sample(cx);
        self.discard_recordings(cx);
        if let Some(pending) = self.pending_cancel.clone()
            && pending.peek().is_none()
        {
            // The step does not leave until token invalidation and child
            // reaping finish. A commit that already owns the lock finishes
            // while its step is still visible, never after navigation.
            let generation = self.capture_generation;
            cx.spawn(async move |this, cx| {
                pending.await;
                this.update(cx, |this, cx| {
                    if this.capture_generation != generation {
                        return;
                    }
                    this.step = step;
                    this.nav_cursor = step.position().unwrap_or(this.nav_cursor);
                    this.enter_step(cx);
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
            return;
        }
        self.step = step;
        self.nav_cursor = step.position().unwrap_or(self.nav_cursor);
        self.enter_step(cx);
        cx.notify();
    }

    fn enter_step(&mut self, cx: &mut Context<Self>) {
        self.progress_error = None;
        self.capture_error = None;
        self.settings_error = None;
        self.legacy_outcome = None;
        self.body_scroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
        match self.step {
            Step::Permissions => self.refresh_recording_access(cx),
            Step::AudioCheck => self.load_devices(cx),
            Step::TryIt => {
                self.load_devices(cx);
                self.ensure_models_loaded(cx);
                self.load_me_exists(cx);
            }
            Step::Ready | Step::Overview => {
                self.ensure_models_loaded(cx);
                self.load_devices(cx);
                self.load_me_exists(cx);
                self.load_meeting_apps(cx);
                if self.step == Step::Ready {
                    self.refresh_permissions(None, cx);
                }
            }
            Step::Models => {
                self.load_machine(cx);
                self.ensure_models_loaded(cx);
                self.maybe_preselect_best_speech_model(cx);
            }
            Step::Voice => {
                self.load_devices(cx);
                self.ensure_models_loaded(cx);
                self.load_me_exists(cx);
                if !self.sync_passage_language_from_config(cx) && self.passage.is_none() {
                    self.load_passage(cx);
                }
            }
            Step::Summaries => self
                .providers
                .update(cx, |providers, cx| providers.reload(cx)),
            Step::MeetingApps => {
                self.load_meeting_apps(cx);
                if self.system_settings.host_platform() == HostPlatform::Linux {
                    self.ensure_models_loaded(cx);
                }
            }
            _ => {}
        }
    }

    fn skip(&mut self, cx: &mut Context<Self>) {
        self.go_to(self.step.next(), cx);
    }

    /// Marks the current step done and moves on (Models saves the languages
    /// first).
    /// Moving on waits for the progress write; a failed write stays on the
    /// step and says so.
    fn continue_step(&mut self, cx: &mut Context<Self>) {
        if self.advancing {
            return;
        }
        match self.step {
            Step::Welcome => self.skip(cx),
            Step::Ready | Step::Overview => self.finish(cx),
            Step::Models => self.save_language(cx),
            Step::Permissions => self.continue_recording_access(cx),
            Step::AudioCheck => self.save_audio_check(cx),
            Step::TryIt if !matches!(&self.try_state, TryState::Done(Ok(result)) if !result.text.trim().is_empty()) => {
                self.skip(cx)
            }
            Step::Voice if self.identity_dirty(cx) => self.save_me(cx),
            Step::Voice
                if !matches!(
                    self.voice_outcome,
                    Some(VoiceOutcome::Enrolled { .. } | VoiceOutcome::CompletedBeforeCancel)
                ) =>
            {
                // Not enrolled: moving on is a skip.
                self.skip(cx);
            }
            Step::Storage
                if self.retention.is_in_progress()
                    || self.retention.days_to_save(cx).is_some()
                    || matches!(
                        self.legacy_outcome,
                        Some(Outcome::Invalid(Key::SettingsStorageRetentionDaysInvalid))
                    ) => {}
            step => {
                let task = mark_step(&self.state, step.id(), cx);
                self.advance_after(task, false, cx);
            }
        }
    }

    /// Marks the assistant finished in one write, then closes.
    fn finish(&mut self, cx: &mut Context<Self>) {
        if self.advancing {
            return;
        }
        let task = mark_step(&self.state, ASSISTANT_DONE, cx);
        self.advance_after(task, true, cx);
    }

    /// Moves on (or closes, with `close`) once `progress` is saved, only if
    /// no navigation or newer Continue happened meanwhile; a failure stays
    /// on the step with its error.
    fn advance_after(
        &mut self,
        progress: Task<std::result::Result<(), SetupCause>>,
        close: bool,
        cx: &mut Context<Self>,
    ) {
        self.advance_generation += 1;
        let generation = self.advance_generation;
        let step = self.step;
        self.advancing = true;
        self.progress_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = progress.await;
            this.update(cx, |this, cx| {
                if this.advance_generation != generation || this.step != step {
                    if result.is_err() {
                        tracing::warn!("saving setup progress after leaving its step");
                    }
                    return;
                }
                this.advancing = false;
                match result {
                    Ok(()) if close => {
                        this.close(cx);
                        this.state
                            .update(cx, |_, cx| cx.emit(crate::state::AppEvent::SetupFinished));
                    }
                    Ok(()) => {
                        if step == Step::Models {
                            let profile = this.state.read(cx).config().profile.clone();
                            let running_speech = this
                                .download(cx)
                                .read(cx)
                                .running_for_speech_profile(&profile);
                            if !running_speech {
                                let required = {
                                    let catalog = this.state.read(cx).model_catalog().read(cx);
                                    if !catalog.list_matches_profile(&profile) {
                                        None
                                    } else {
                                        Some(setup_models(catalog.list()).map(|rows| {
                                            rows.into_iter().any(|row| !row.installed())
                                        }))
                                    }
                                };
                                match required {
                                    None => {
                                        cx.notify();
                                        return;
                                    }
                                    Some(Err(err)) => {
                                        this.progress_error = Some(err);
                                        cx.notify();
                                        return;
                                    }
                                    Some(Ok(true)) => {
                                        if !this.download_profile(cx) {
                                            cx.notify();
                                            return;
                                        }
                                    }
                                    Some(Ok(false)) => {}
                                }
                            }
                        }
                        this.skip(cx);
                    }
                    Err(e) => {
                        this.progress_error = Some(Outcome::ProgressFailed(e));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Closes without marking anything; the assistant resumes next time.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.release(cx);
        if let Some(pending) = self.pending_cancel.clone()
            && pending.peek().is_none()
        {
            cx.spawn(async move |this, cx| {
                pending.await;
                this.update(cx, |_, cx| cx.emit(SetupEvent::Closed)).ok();
            })
            .detach();
        } else {
            cx.emit(SetupEvent::Closed);
        }
    }

    pub(crate) fn clear_deferral(&mut self, cx: &mut Context<Self>) {
        if self.resuming || self.deferring || !self.state.read(cx).config().setup.defer_assistant {
            return;
        }
        self.resuming = true;
        cx.notify();
        let task = update_config(
            &self.state,
            |config| config.setup.defer_assistant = false,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.resuming = false;
                if let Err(text) = result {
                    this.progress_error = Some(Outcome::ProgressFailed(text));
                }
                if std::mem::take(&mut this.deferring) {
                    this.set_up_later(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn set_up_later(&mut self, cx: &mut Context<Self>) {
        // A window-close request can arrive while the footer is disabled.
        // Decide whether a write is needed only after the resume settles.
        if self.resuming {
            self.deferring = true;
            return;
        }
        if self.saving() {
            return;
        }
        if !should_show_first_run(self.state.read(cx).config()) {
            self.close(cx);
            return;
        }
        self.advancing = true;
        self.deferring = true;
        cx.notify();
        let task = update_config(
            &self.state,
            |config| config.setup.defer_assistant = true,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.advancing = false;
                this.deferring = false;
                match result {
                    Ok(()) => this.close(cx),
                    Err(text) => {
                        this.progress_error = Some(Outcome::ProgressFailed(text));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Stops capture, drops the held recordings (and an inconclusive phrase
    /// report) at once, and cancels a running enrollment.
    fn release(&mut self, cx: &mut App) {
        self.capture_generation += 1;
        self.advance_generation += 1;
        self.advancing = false;
        self.retention.invalidate();
        self.accessibility_poll = None;
        self.discard_capture(cx);
        self.discard_try(cx);
        self.cancel_sample(cx);
        // At once, not when `Closed` is delivered: that may wait for a
        // pending cancellation.
        self.discard_recordings(cx);
        self.providers
            .update(cx, |providers, cx| providers.reset_drafts(cx));
        if let Some(task) = self.cancel_voice_job_task(cx) {
            cx.spawn(async move |_| task.await).detach();
        }
    }

    // ---- Languages ----

    pub(in crate::views::setup) fn apply_preferred_language_action(
        &mut self,
        action: crate::ui::preferred_languages::PreferredLanguageAction,
        cx: &mut Context<Self>,
    ) {
        if self.preferred_languages_saving || self.advancing || self.busy {
            return;
        }
        self.preferred_languages_saving = true;
        self.language_error = None;
        cx.notify();
        let task = super::settings::save_preferred_language(&self.state, action.clone(), cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.preferred_languages_saving = false;
                if let crate::ui::preferred_languages::PreferredLanguageAction::Add(tag) = action {
                    this.failed_language_add = result.is_err().then_some(tag);
                }
                match result {
                    Ok(()) => {
                        this.language_error = None;
                        this.sync_passage_language_from_config(cx);
                        this.maybe_preselect_best_speech_model(cx);
                    }
                    Err(err) => {
                        this.language_error = Some(err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save_language(&mut self, cx: &mut Context<Self>) {
        if self.preferred_languages_saving {
            return;
        }
        self.language_error = None;
        let config = self.state.read(cx).config().clone();
        let needs_models_completion = self.step == Step::Models && !Step::Models.completed(&config);
        let cached_ready_fp = if needs_models_completion {
            let catalog = self.state.read(cx).model_catalog().read(cx);
            (catalog.list_matches_profile(&config.profile)
                && catalog.list().all_profile_models_installed())
            .then(|| config.profile.speech_profile_fingerprint())
        } else {
            None
        };
        let state = self.state.clone();
        let task = cx.spawn(async move |this, cx| {
            let ready_fingerprint = if let Some(fp) = cached_ready_fp {
                let fresh = cx
                    .update(|cx| {
                        state
                            .read(cx)
                            .model_catalog()
                            .clone()
                            .update(cx, |c, cx| c.refresh_checked(cx))
                    })
                    .await;
                match fresh {
                    Ok(list)
                        if list
                            .speech_profile_fingerprint
                            .as_deref()
                            .is_some_and(|listed| listed == fp.as_str())
                            && list.all_profile_models_installed() =>
                    {
                        Some(fp)
                    }
                    _ => None,
                }
            } else {
                None
            };
            let saved = cx.update(|cx| {
                let data_dir = state.read(cx).paths().data_dir.clone();
                super::settings::try_update_config_cause(
                    &state,
                    move |c| {
                        if c.preferred_languages().is_empty() {
                            let effective = c.effective_preferred_languages();
                            c.set_preferred_languages(effective)?;
                        }
                        mark_setup_completed(c, LANGUAGES_STEP);
                        if let Some(expected_fp) = ready_fingerprint.as_deref()
                            && c.effective_profile(&data_dir).speech_profile_fingerprint()
                                == expected_fp
                        {
                            mark_setup_completed(c, Step::Models.id());
                        }
                        Ok(())
                    },
                    cx,
                )
            });
            let result = saved.await;
            if result.is_ok() {
                this.update(cx, |this, cx| {
                    this.sync_passage_language_from_config(cx);
                    cx.notify();
                })
                .ok();
            }
            result
        });
        // Continue moves on only from Models and only if no other
        // navigation or Continue came after it.
        self.advance_after(task, false, cx);
    }

    fn refresh_recording_access(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.step, Step::Permissions | Step::Ready) {
            return;
        }
        if let Some(agent) = self.state.read(cx).agent_starter() {
            agent.update(cx, |agent, cx| agent.refresh_service(cx));
        }
        self.load_devices(cx);
        self.refresh_permissions(None, cx);
        if self.step == Step::Permissions {
            self.recheck_accessibility(cx);
            self.read_notification_authorization(false, cx);
        } else if !self.state.read(cx).library_watched() {
            self.refresh_me_exists(false, cx);
        }
    }

    fn read_notification_authorization(&mut self, request: bool, cx: &mut Context<Self>) {
        if request {
            self.permission_request_pending = true;
            cx.notify();
        } else if self.permission_request_pending {
            return;
        }
        self.notifications_generation += 1;
        let generation = self.notifications_generation;
        let notifier = self.notifier.clone();
        let task = cx.background_executor().spawn(async move {
            if request {
                notifier.request_authorization()
            } else {
                notifier.authorization()
            }
        });
        cx.spawn(async move |this, cx| {
            let status = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.notifications_generation != generation {
                    return;
                }
                if request {
                    this.permission_request_pending = false;
                    if this.step == Step::Ready {
                        this.refresh_permissions(None, cx);
                    }
                }
                if request || this.notification_authorization != Some(status) {
                    this.notification_authorization = Some(status);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn agent_status(&self, cx: &App) -> Option<AgentStartStatus> {
        if let Some(daemon) = self.state.read(cx).daemon()
            && let Some(agent) = self.state.read(cx).agent_starter()
        {
            let unavailable =
                AgentStartStatus::unavailable(daemon.read(cx), agent.read(cx).status());
            if unavailable.is_none() || !matches!(unavailable, Some(AgentStartStatus::Idle)) {
                return unavailable;
            }
        }
        match &self.helper {
            Some(Ok(HelperRoute::Running)) => None,
            Some(Ok(HelperRoute::Stopped)) => Some(AgentStartStatus::Stopped),
            Some(Ok(HelperRoute::Native)) => Some(AgentStartStatus::NotInstalled),
            Some(Err(error)) => Some(AgentStartStatus::SetupFailed(
                error.text_in(i18n::locale(cx)),
            )),
            None => Some(AgentStartStatus::Connecting),
        }
    }

    fn permission_state(&self, key: &str) -> Option<&str> {
        self.permissions.as_ref()?.as_ref().ok()?[key].as_str()
    }

    fn next_permission(&self, cx: &App) -> Option<RecordingPermission> {
        if self.agent_status(cx).is_some() {
            return None;
        }
        match (
            self.permission_state("microphone"),
            self.permission_state("system_audio"),
        ) {
            (Some("not_determined"), _) => return Some(RecordingPermission::Microphone),
            (_, Some("not_determined"))
                if audio_permission_answered(self.permission_state("microphone")) =>
            {
                return Some(RecordingPermission::SystemAudio);
            }
            (mic, system)
                if audio_permission_answered(mic) && audio_permission_answered(system) => {}
            _ => return None,
        }
        if self.notification_authorization == Some(NotificationAuthorization::NotDetermined) {
            return Some(RecordingPermission::Notifications);
        }
        if !self.accessibility_trusted && !self.accessibility_answered {
            return Some(RecordingPermission::MeetingNames);
        }
        None
    }

    fn recording_access_can_continue(&self, cx: &App) -> bool {
        !self.permission_request_pending
            && self.agent_status(cx).is_none()
            && (self.next_permission(cx).is_some() || self.recording_audio_answered())
    }

    fn recording_audio_answered(&self) -> bool {
        audio_permission_answered(self.permission_state("microphone"))
            && audio_permission_answered(self.permission_state("system_audio"))
    }

    fn continue_recording_access(&mut self, cx: &mut Context<Self>) {
        if !self.recording_access_can_continue(cx) {
            return;
        }
        match self.next_permission(cx) {
            Some(RecordingPermission::Microphone) => {
                self.refresh_permissions(Some("microphone"), cx)
            }
            Some(RecordingPermission::SystemAudio) => {
                self.refresh_permissions(Some("system_audio"), cx)
            }
            Some(RecordingPermission::Notifications) => {
                self.read_notification_authorization(true, cx)
            }
            Some(RecordingPermission::MeetingNames) => {
                self.accessibility_answered = true;
                self.request_accessibility(cx);
            }
            None => {
                let task = mark_step(&self.state, Step::Permissions.id(), cx);
                self.advance_after(task, false, cx);
            }
        }
    }

    // ---- capture ----
    /// Reads (or, with `permission`, requests) the helper's audio
    /// permissions; only the newest read is shown, an error included.
    fn refresh_permissions(&mut self, permission: Option<&'static str>, cx: &mut Context<Self>) {
        if permission.is_none() && self.permission_request_pending {
            return;
        }
        if permission.is_some() {
            self.permission_request_pending = true;
            cx.notify();
        } else if self.step == Step::Ready {
            self.permissions = None;
            cx.notify();
        }
        self.permissions_generation += 1;
        let generation = self.permissions_generation;
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        #[cfg(test)]
        let reader = self.permissions_reader.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                #[cfg(test)]
                if let Some(reader) = reader {
                    return reader(permission).await;
                }
                match helper_route(&data_dir)? {
                    HelperRoute::Running => {
                        let (call, timeout) = permission_call(permission);
                        helper_call(&data_dir, call, timeout)
                    }
                    HelperRoute::Stopped => {
                        Err(SetupCause::Label(Key::FeedbackAgentStartPermissions))
                    }
                    HelperRoute::Native => {
                        Err(SetupCause::Label(Key::FeedbackAgentInstallPermissions))
                    }
                }
            });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.permissions_generation != generation {
                    return;
                }
                if permission.is_some() {
                    this.permission_request_pending = false;
                }
                if permission.is_some() || this.permissions.as_ref() != Some(&result) {
                    this.permissions = Some(result);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    // ---- helper levels ----

    /// Consumes a deferred helper-route refresh recorded while a capture or
    /// audio check was active.
    fn consume_pending_helper_refresh(&mut self, cx: &mut Context<Self>) {
        if self.capture.is_none()
            && !self.audio_checking
            && std::mem::take(&mut self.helper_refresh_pending)
            && matches!(
                self.step,
                Step::Permissions | Step::Ready | Step::AudioCheck | Step::Voice | Step::TryIt
            )
        {
            self.helper = None;
            self.load_devices(cx);
        }
    }

    fn refresh_helper_route(&mut self, cx: &mut Context<Self>) {
        if self.capture.is_some() || self.audio_checking {
            self.helper_refresh_pending = true;
            return;
        }
        self.helper_refresh_pending = false;
        self.helper = None;
        if matches!(
            self.step,
            Step::Permissions | Step::Ready | Step::AudioCheck | Step::Voice | Step::TryIt
        ) {
            self.load_devices(cx);
        }
        cx.notify();
    }

    /// Feeds the helper's `setup_levels` events to the meters of the running
    /// helper capture or audio check; redraws only when what a meter shows
    /// changed (the helper sends at most 10 events a second).
    fn helper_event(&mut self, event: &DaemonEvent, cx: &mut Context<Self>) {
        let event = match event {
            DaemonEvent::Disconnected => {
                self.refresh_helper_route(cx);
                return;
            }
            DaemonEvent::Received(event) => event,
        };
        if matches!(event, broscribe_ipc::Event::State(_)) {
            if self.helper != Some(Ok(HelperRoute::Running)) {
                self.refresh_helper_route(cx);
            }
            return;
        }
        let changed = match self.capture.as_mut() {
            Some(capture) => {
                let applied = match capture.helper_session.as_deref() {
                    Some(session) => capture.helper_meters.apply(Some(session), event),
                    None => false,
                };
                applied && capture.redraw_needed()
            }
            None if self.audio_checking => {
                let before = self.audio_check_view();
                let clipped = self.audio_check_clipped;
                if self.audio_check_meters.apply(None, event) {
                    self.audio_check_clipped |=
                        self.audio_check_meters.me.is_some_and(MeterLevel::clipping);
                    self.audio_check_view() != before || self.audio_check_clipped != clipped
                } else {
                    false
                }
            }
            None => false,
        };
        if changed {
            cx.notify();
        }
    }

    /// What the audio check's Me and Others meters show.
    fn audio_check_view(&self) -> [Option<(usize, bool)>; 2] {
        [self.audio_check_meters.me, self.audio_check_meters.others]
            .map(|level| level.map(MeterLevel::readout))
    }

    // ---- Audio check ----
    fn start_audio_check(&mut self, cx: &mut Context<Self>) {
        if self.audio_checking || self.model_action_busy(cx) {
            return;
        }
        if self.helper != Some(Ok(HelperRoute::Running)) {
            self.audio_check = Some(Err(SetupCause::Label(Key::FeedbackAgentStartAudioCheck)));
            self.helper = None;
            self.load_devices(cx);
            cx.notify();
            return;
        }
        // The test sound must not compete with app playback or a capture.
        self.cancel_capture(cx);
        self.state.update(cx, |s, _| {
            if let Some(player) = s.player_mut() {
                player.pause();
            }
        });
        self.audio_checking = true;
        self.audio_check = None;
        self.audio_check_meters = HelperMeters::default();
        self.audio_check_clipped = false;
        self.measurements_open = false;
        self.echo_choice = None;
        self.progress_error = None;
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                let devices = NativePlatform::device_info();
                run_audio_check(devices.as_ref(), |call, timeout| {
                    helper_call(&data_dir, call, timeout)
                })
            });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.audio_checking = false;
                let transport_failed = result
                    .as_ref()
                    .err()
                    .is_some_and(is_helper_transport_failure);
                this.echo_choice = result
                    .as_ref()
                    .ok()
                    .filter(|r| r.unsaved().is_none())
                    .map(|r| r.recommendation.clone());
                this.audio_check = Some(result);
                if transport_failed {
                    this.helper_refresh_pending = false;
                    this.helper = None;
                    this.load_devices(cx);
                } else {
                    this.consume_pending_helper_refresh(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Saves the chosen echo handling for the checked device pair, marks the
    /// step and moves on; without a measurement, moving on is a skip that
    /// leaves the pair's saved choice alone.
    fn save_audio_check(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.audio_checking {
            return;
        }
        let Some(Ok(result)) = &self.audio_check else {
            self.skip(cx);
            return;
        };
        let choice = audio_check_to_save(result, self.echo_choice.as_deref())
            .filter(|_| result.matches_input(self.state.read(cx).config()));
        self.busy = true;
        self.progress_error = None;
        let task = super::settings::try_update_config_cause(
            &self.state,
            move |config| {
                if choice.is_some_and(|choice| !config.set_audio_check(choice)) {
                    return Ok(false);
                }
                mark_setup_completed(config, Step::AudioCheck.id());
                Ok(true)
            },
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(true) if this.step == Step::AudioCheck => this.skip(cx),
                    Ok(true) => cx.notify(),
                    Ok(false) => {
                        this.audio_check =
                            Some(Err(SetupCause::Label(Key::FeedbackAgentDeviceChanged)));
                        cx.notify();
                    }
                    Err(e) => {
                        this.progress_error = Some(Outcome::ProgressFailed(e));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn start_helper(&mut self, cx: &mut Context<Self>) {
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                let exe = std::env::current_exe().map_err(SetupCause::io)?;
                NativePlatform::autostart(exe).start().map_err(|e| {
                    tracing::warn!(code = e.code(), "starting the agent");
                    SetupCause::core(e)
                })
            });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.helper = None;
                this.agent_start_error = result
                    .err()
                    .map(|cause| Outcome::Failure(Key::AgentStatusFailedPrefix, cause));
                this.load_devices(cx);
                this.refresh_permissions(None, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Asks the helper to stop `session` off the UI thread: keeping the
    /// sample for the capture's own reply, or discarding it. A discard is
    /// tracked in [`SetupRuns`] until the capture request itself has ended
    /// (`done`), so quitting waits for it; it never targets a recording.
    fn stop_helper_capture(
        &self,
        session: String,
        discard: bool,
        done: Option<Shared<oneshot::Receiver<()>>>,
        cx: &mut App,
    ) {
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                // The helper logs failures by method and code. Its user text stays out of the log.
                let _ = helper_call(
                    &data_dir,
                    Call::CaptureSampleStop { session, discard },
                    Duration::from_secs(5),
                );
                if let Some(done) = done {
                    let _ = done.await;
                }
            });
        if discard {
            SetupRuns::track(cx, task.shared());
        } else {
            task.detach();
        }
    }

    /// Ends the current capture and drops its audio: a helper capture is
    /// stopped with discard, an in-app device is stopped off the UI thread.
    fn discard_capture(&mut self, cx: &mut App) -> bool {
        let Some(capture) = self.capture.take() else {
            return false;
        };
        capture.shared.closed.store(true, Ordering::Release);
        capture.shared.ended.store(true, Ordering::SeqCst);
        if let Some(session) = capture.helper_session {
            self.stop_helper_capture(session, true, capture.helper_done, cx);
        }
        if let Some(session) = capture.session {
            stop_device(session, self.state.read(cx).cli().admission(), cx);
        }
        true
    }

    fn request_accessibility(&mut self, cx: &mut Context<Self>) {
        self.accessibility_trusted = self.accessibility.request_trust();
        cx.notify();
        if self.accessibility_trusted {
            self.accessibility_poll = None;
            return;
        }
        let ticks = (ACCESSIBILITY_POLL_LIMIT.as_millis() / ACCESSIBILITY_POLL_INTERVAL.as_millis())
            as usize;
        self.accessibility_poll = Some(cx.spawn(async move |this, cx| {
            for _ in 0..ticks {
                cx.background_executor()
                    .timer(ACCESSIBILITY_POLL_INTERVAL)
                    .await;
                let keep = this
                    .update(cx, |this, cx| this.recheck_accessibility(cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    /// Re-reads the Accessibility grant while step 2 is shown; redraws only
    /// when it changed. Returns whether a poll should keep going.
    fn recheck_accessibility(&mut self, cx: &mut Context<Self>) -> bool {
        if self.step != Step::Permissions {
            return false;
        }
        let trusted = self.accessibility.is_trusted();
        if trusted != self.accessibility_trusted {
            self.accessibility_trusted = trusted;
            cx.notify();
        }
        !trusted
    }

    /// Installs the recording agent as a login item and starts it through
    /// the CLI (`daemon install`, `daemon start`), then refreshes the route.
    fn install_helper(&mut self, cx: &mut Context<Self>) {
        if self.helper_install == HelperInstall::Running
            || self
                .state
                .read(cx)
                .daemon()
                .is_some_and(|daemon| daemon.read(cx).panel.recording.is_some())
        {
            return;
        }
        self.helper_install = HelperInstall::Running;
        let agent = self.state.read(cx).agent_starter();
        if let Some(agent) = &agent {
            agent.update(cx, |agent, cx| agent.begin_install(cx));
        } else {
            self.state
                .update(cx, |state, cx| state.set_local_jobs_allowed(false, cx));
        }
        cx.notify();
        let cli = self.state.read(cx).cli().clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let executor = cx.background_executor().clone();
        let task = cx.background_executor().spawn(async move {
            for command in helper_install_commands() {
                cli.run_blocking(&command, ChildKind::Command)?;
            }
            let mut route = helper_route(&data_dir);
            let polls = HELPER_START_WAIT.as_millis() / HELPER_START_POLL.as_millis();
            for _ in 0..polls {
                if route != Ok(HelperRoute::Stopped) {
                    break;
                }
                executor.timer(HELPER_START_POLL).await;
                route = helper_route(&data_dir);
            }
            Ok::<_, CliError>(route)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            if let Some(agent) = agent {
                agent.update(cx, |agent, cx| agent.end_install(cx));
            }
            this.update(cx, |this, cx| {
                match result {
                    Ok(route) => {
                        this.helper_install = HelperInstall::Idle;
                        this.helper = Some(route);
                    }
                    Err(e) => {
                        this.helper_install = HelperInstall::Failed(e);
                        this.helper = None;
                    }
                }
                this.load_devices(cx);
                this.refresh_permissions(None, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_devices(&mut self, cx: &mut Context<Self>) {
        let mic = self.deps.mic.clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        self.devices_generation += 1;
        let generation = self.devices_generation;
        let recording_access = self.step == Step::Permissions;
        let recheck_helper = matches!(
            self.step,
            Step::Permissions | Step::Ready | Step::AudioCheck | Step::Voice | Step::TryIt
        );
        let known = (!recheck_helper).then(|| self.helper.clone()).flatten();
        #[cfg(test)]
        let probe = self.helper_route_probe.clone();
        let device_list = recording_access.then(|| {
            self.state
                .read(cx)
                .run_cli(args(["audio", "devices"]), ChildKind::Command, cx)
        });
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                let route = known.unwrap_or_else(|| {
                    #[cfg(test)]
                    if let Some(probe) = probe {
                        return probe(&data_dir);
                    }
                    helper_route(&data_dir)
                });
                let devices = match &route {
                    Ok(HelperRoute::Native) => mic.devices().map_err(SetupCause::core),
                    Ok(_) => Ok(Vec::new()),
                    Err(e) => Err(e.clone()),
                };
                let advisory = recording_access
                    && std::env::current_exe().ok().is_some_and(|executable| {
                        NativePlatform::autostart(executable).agent_install_location_advisory()
                    });
                (route, devices, advisory)
            });
        cx.spawn(async move |this, cx| {
            let (route, result, advisory) = task.await;
            let recording_devices = match device_list {
                Some(task) => Some(
                    task.await
                        .map(|reply| super::settings::parse_input_devices(&reply)),
                ),
                None => None,
            };
            this.update(cx, |this, cx| {
                if this.devices_generation != generation {
                    return;
                }
                let changed = this.helper.as_ref() != Some(&route)
                    || this.devices.as_ref() != Some(&result)
                    || this.agent_location_advisory != advisory
                    || (recording_devices.is_some() && this.recording_devices != recording_devices);
                this.helper = Some(route);
                this.agent_location_advisory = advisory;
                if recording_devices.is_some() {
                    this.recording_devices = recording_devices;
                }
                this.devices = Some(result);
                if changed {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Tests elsewhere in the crate: starts an in-process capture.
    #[cfg(test)]
    pub(crate) fn start_native_capture_for_test(&mut self, cx: &mut Context<Self>) {
        self.helper = Some(Ok(HelperRoute::Native));
        self.start_capture(CapturePurpose::TryIt, cx);
    }

    pub fn start_capture(&mut self, purpose: CapturePurpose, cx: &mut Context<Self>) {
        if purpose == CapturePurpose::MicCheck {
            self.mic_check = MicCheck {
                audio: self.state.read(cx).config().audio.clone(),
                ..Default::default()
            };
        }
        if matches!(self.step, Step::Voice | Step::TryIt) && !self.models_ready(purpose, cx) {
            self.sync_passage_language_from_config(cx);
            return;
        }
        if !matches!(
            self.helper,
            Some(Ok(HelperRoute::Native | HelperRoute::Running))
        ) {
            self.capture_failed_for(
                purpose,
                match &self.helper {
                    Some(Ok(HelperRoute::Stopped)) => {
                        Outcome::Invalid(Key::FeedbackAgentStartRecording)
                    }
                    Some(Err(e)) => Outcome::Failure(Key::RecordErrorStart, e.clone()),
                    _ => Outcome::Invalid(Key::FeedbackAgentChecking),
                },
                cx,
            );
            self.helper = None;
            self.load_devices(cx);
            cx.notify();
            return;
        }
        // Supersede any previous capture without reloading the passage right
        // before opening the microphone, and pause app playback.
        self.discard_capture(cx);
        self.state.update(cx, |s, _| {
            if let Some(player) = s.player_mut() {
                player.pause();
            }
        });
        self.capture_generation += 1;
        let generation = self.capture_generation;
        let helper_session = (self.helper == Some(Ok(HelperRoute::Running)))
            .then(|| unique_name("sample", generation));
        // The helper records on the recorder's microphone and names it in
        // its reply; an in-app capture records on the chosen device.
        let device = helper_session
            .is_none()
            .then(|| self.device.clone())
            .flatten();
        let capture =
            ActiveCapture::new(generation, purpose, device.clone(), helper_session.clone());
        let shared = capture.shared.clone();
        let meter = capture.input_meter.clone();
        self.capture = Some(capture);
        self.capture_error = None;
        cx.notify();
        if let Some(session) = helper_session {
            let data_dir = self.state.read(cx).paths().data_dir.clone();
            let cache_dir = self.state.read(cx).paths().cache_dir.clone();
            let (done, ended) = oneshot::channel::<()>();
            let task = self
                .state
                .read(cx)
                .cli()
                .spawn(cx.background_executor(), async move {
                    let result =
                        capture_helper_sample(purpose, session, &cache_dir, |call, timeout| {
                            helper_call(&data_dir, call, timeout)
                        });
                    // The request has ended: a pending discard may finish now.
                    drop(done);
                    result
                });
            let ticker = self.meter_ticker(generation, cx);
            if let Some(capture) = self.capture.as_mut() {
                capture.running = true;
                capture.helper_done = Some(ended.shared());
                capture._ticker = Some(ticker);
            }
            cx.spawn(async move |this, cx| {
                let result = task.await;
                this.update(cx, |this, cx| {
                    if !this
                        .capture
                        .as_ref()
                        .is_some_and(|c| c.generation == generation)
                    {
                        return;
                    }
                    this.capture = None;
                    this.capture_generation += 1;
                    match result {
                        Ok(HelperSample { clip, input, peaks }) => {
                            if purpose == CapturePurpose::MicCheck {
                                this.mic_check.peaks = peaks;
                                if input.device != this.mic_check.audio.pinned_mic {
                                    // A pin can disappear before the agent opens it.
                                    this.load_devices(cx);
                                }
                            }
                            this.captured(purpose, clip, input, cx);
                        }
                        Err(e) => {
                            let transport_failed = is_helper_transport_failure(&e);
                            this.capture_failed_for(
                                purpose,
                                Outcome::Failure(Key::FeedbackAgentCapture, e),
                                cx,
                            );
                            if transport_failed {
                                this.helper_refresh_pending = false;
                                this.helper = None;
                                this.load_devices(cx);
                            }
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            return;
        }
        let mic = self.deps.mic.clone();
        let options =
            broscribe_platform::MicOptions::configured(&self.state.read(cx).config().audio, meter);
        let stop_admission = self.state.read(cx).cli().admission();
        let admission = stop_admission.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                let guard = SinkGuard {
                    shared,
                    _admission: admission,
                };
                mic.start_with_options(
                    device.as_deref(),
                    Box::new(move |chunk: MicChunk| guard.push(&chunk)),
                    options,
                )
            });
        cx.spawn(async move |this, cx| {
            // The opened device passes to the assistant only when it takes
            // the result; once the assistant is gone, it is stopped off the
            // UI thread like any other (dropping it here would join the
            // capture on GPUI's thread).
            let mut result = Some(task.await);
            this.update(cx, |this, cx| {
                if let Some(result) = result.take() {
                    this.capture_started(generation, result, cx);
                }
            })
            .ok();
            if let Some(Ok(session)) = result {
                cx.update(|cx| stop_device(session, stop_admission, cx));
            }
        })
        .detach();
    }

    /// Redraws the running capture's meter at most every
    /// [`METER_INTERVAL`], only when what it shows changed; ends an in-app
    /// capture at its limit or when its device stopped.
    fn meter_ticker(&self, generation: u64, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(METER_INTERVAL).await;
                let keep = this
                    .update(cx, |this, cx| this.tick(generation, cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
    }

    fn capture_started(
        &mut self,
        generation: u64,
        result: broscribe_core::Result<Box<dyn CaptureSession>>,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .capture
            .as_ref()
            .is_some_and(|c| c.generation == generation);
        match result {
            Ok(session) if current => {
                let ticker = self.meter_ticker(generation, cx);
                if let Some(c) = self.capture.as_mut() {
                    c.session = Some(session);
                    c.running = true;
                    c.started = Instant::now();
                    c._ticker = Some(ticker);
                }
            }
            Ok(session) => {
                // Superseded while the device was opening.
                stop_device(session, self.state.read(cx).cli().admission(), cx);
            }
            Err(e) if current => {
                let purpose = self.capture.take().map(|c| c.purpose);
                tracing::warn!(code = e.code(), "opening the microphone");
                let text =
                    Outcome::Microphone(self.system_settings.host_platform(), SetupCause::core(e));
                if let Some(purpose) = purpose {
                    self.capture_failed_for(purpose, text, cx);
                }
            }
            Err(_) => {}
        }
        cx.notify();
    }

    /// One meter check: ends an in-app capture at its limit or when the
    /// device stopped, else redraws if what the meter shows changed.
    /// Returns whether to keep ticking.
    fn tick(&mut self, generation: u64, cx: &mut Context<Self>) -> bool {
        let Some(c) = self.capture.as_mut().filter(|c| c.generation == generation) else {
            return false;
        };
        if c.helper_session.is_none() {
            let full = c.shared.full.load(Ordering::Acquire);
            let ended = c.shared.ended.load(Ordering::SeqCst);
            if full || c.started.elapsed() >= c.shared.limit + Duration::from_millis(500) {
                self.stop_capture(cx);
                return false;
            }
            if ended {
                self.capture_failed(cx);
                return false;
            }
        }
        if c.redraw_needed() {
            cx.notify();
        }
        true
    }

    fn capture_failed(&mut self, cx: &mut Context<Self>) {
        self.capture_generation += 1;
        let Some(capture) = self.capture.take() else {
            return;
        };
        if let Some(session) = capture.session {
            stop_device(session, self.state.read(cx).cli().admission(), cx);
        }
        let text = Outcome::Invalid(Key::FeedbackAgentMicStopped);
        self.capture_failed_for(capture.purpose, text, cx);
        cx.notify();
    }

    fn capture_failed_for(
        &mut self,
        purpose: CapturePurpose,
        outcome: Outcome,
        cx: &mut Context<Self>,
    ) {
        if purpose == CapturePurpose::MicCheck {
            self.mic_check.peaks.clear();
            self.mic_check.channel = InputChannel::Average;
            self.mic_check.outcome = Some(outcome);
        } else {
            self.capture_error = Some(outcome);
        }
        self.sync_passage_language_from_config(cx);
        self.consume_pending_helper_refresh(cx);
    }

    /// Stops the current capture and uses what was recorded.
    pub fn stop_capture(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.capture.as_ref().and_then(|c| c.helper_session.clone()) {
            self.stop_helper_capture(session, false, None, cx);
            return;
        }
        let Some(c) = self.capture.take_if(|c| c.running) else {
            return;
        };
        self.capture_generation += 1;
        let clip = c.shared.take();
        if let Some(meter) = c.input_meter {
            self.mic_check.peaks = meter.peaks_dbfs();
        }
        let mut input = SampleInput {
            device: c.device,
            ..Default::default()
        };
        if let Some(session) = c.session {
            input.name = session.device_name();
            input.channel = session.input_channel();
            stop_device(session, self.state.read(cx).cli().admission(), cx);
        }
        self.captured(c.purpose, clip, input, cx);
        cx.notify();
    }

    /// Stops the current capture and discards it.
    pub fn cancel_capture(&mut self, cx: &mut Context<Self>) {
        self.capture_generation += 1;
        let discarded = self.discard_capture(cx);
        self.sync_passage_language_from_config(cx);
        self.consume_pending_helper_refresh(cx);
        if discarded {
            cx.notify();
        }
    }

    fn captured(
        &mut self,
        purpose: CapturePurpose,
        clip: Clip,
        input: SampleInput,
        cx: &mut Context<Self>,
    ) {
        match purpose {
            CapturePurpose::MicCheck => {
                let check = &mut self.mic_check;
                check.system_default = input.device.is_none();
                check.name = input.name;
                check.channel = input.channel;
                check.outcome = Some(match broscribe_platform::mic_check(&clip.samples).0 {
                    "no_audio" => {
                        check.peaks.clear();
                        check.channel = InputChannel::Average;
                        Outcome::NoAudio(self.system_settings.host_platform())
                    }
                    "silence" => {
                        let selected = input.channel.selected().map_or(0, |n| usize::from(n.get()));
                        let other_signal = check.peaks.len() > 1
                            && check
                                .peaks
                                .iter()
                                .enumerate()
                                .any(|(i, db)| i + 1 != selected && *db >= -35.0);
                        Outcome::Invalid(match (other_signal, selected) {
                            (false, _) => Key::FeedbackAgentSilence,
                            (true, 0) => Key::SetupMicMixSilent,
                            _ => Key::SetupMicChannelSilent,
                        })
                    }
                    "quiet" => Outcome::Done(Key::SetupMicQuiet),
                    _ => Outcome::Done(Key::SetupMicGood),
                });
            }
            CapturePurpose::Passage => self.check_reading(clip, input, cx),
            CapturePurpose::Confirmation => {
                let first = &self.passage_input;
                if clip.samples.is_empty() || clip.sample_rate == 0 {
                    self.capture_failed_for(
                        purpose,
                        Outcome::Invalid(Key::FeedbackAgentNoAudio),
                        cx,
                    );
                    return;
                }
                self.confirmation_mix = match input.channel {
                    InputChannel::Unavailable {
                        requested,
                        available,
                    } if input.channel != first.channel => Some((requested.get(), available)),
                    _ => None,
                };
                if first.channel.selected() != input.channel.selected()
                    || !broscribe_platform::capture::same_microphone(
                        (first.device.as_deref(), first.name.as_deref()),
                        (input.device.as_deref(), input.name.as_deref()),
                    )
                {
                    self.confirmation_clip = None;
                    self.capture_failed_for(
                        purpose,
                        Outcome::Invalid(Key::SetupMicInputChanged),
                        cx,
                    );
                    return;
                }
                self.submit_recordings(Some(clip), cx);
            }
            CapturePurpose::TryIt => {
                self.run_try(clip, cx);
                if self.try_job.is_some() {
                    self.try_channel = input.channel;
                }
            }
        }
        self.consume_pending_helper_refresh(cx);
    }

    // ---- Models ----

    fn load_machine(&mut self, cx: &mut Context<Self>) {
        let system = self.deps.system.clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                MachineInfo {
                    memory: system.memory_bytes(),
                    free_disk: system.free_disk_bytes(&data_dir.join("models")).ok(),
                }
            });
        cx.spawn(async move |this, cx| {
            let info = task.await;
            this.update(cx, |this, cx| {
                this.machine = Some(info);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(in crate::views::setup) fn model_action_busy(&self, cx: &App) -> bool {
        self.busy
            || self
                .state
                .read(cx)
                .model_catalog()
                .read(cx)
                .has_action_in_flight()
    }

    fn ensure_models_loaded(&mut self, cx: &mut Context<Self>) {
        let watched = self.state.read(cx).data_dir_watched();
        let catalog = self.state.read(cx).model_catalog().clone();
        if !watched {
            let should_refresh = {
                let c = catalog.read(cx);
                !c.is_busy(cx) && !c.doctor_running()
            };
            if should_refresh {
                catalog.update(cx, |c, cx| c.refresh(cx));
                return;
            }
        }
        catalog.update(cx, |c, cx| c.ensure_loaded(cx));
    }

    fn load_models(&mut self, cx: &mut Context<Self>) {
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| c.refresh(cx));
    }

    fn chain_pending_cancel(&mut self, extra: Shared<Task<()>>, cx: &mut App) {
        let previous = self.pending_cancel.clone();
        let task = cx
            .spawn(async move |_| {
                if let Some(previous) = previous {
                    previous.await;
                }
                extra.await;
            })
            .shared();
        self.pending_cancel = Some(task.clone());
        cx.spawn(async move |_| task.await).detach();
    }

    fn choose_speech_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        if self.start_speech_model_use(model_id, None, cx) {
            self.speech_model_manually_chosen = true;
            self.pending_auto_preselect_asr = None;
            self.auto_preselected_asr = None;
        }
    }

    fn observe_asr_change(&mut self, cx: &App) {
        let state = self.state.read(cx);
        let current = &state.config().profile.asr;
        if current != &self.last_observed_asr {
            if self.pending_auto_preselect_asr.as_deref() == Some(current.as_str()) {
                self.pending_auto_preselect_asr = None;
                self.auto_preselected_asr = Some(current.clone());
            } else {
                self.speech_model_manually_chosen = true;
                self.pending_auto_preselect_asr = None;
                self.auto_preselected_asr = None;
            }
            self.last_observed_asr = current.clone();
        } else if self.pending_auto_preselect_asr.is_some()
            && !state.model_catalog().read(cx).has_action_in_flight()
        {
            self.pending_auto_preselect_asr = None;
        }
    }

    fn start_speech_model_use(
        &mut self,
        model_id: String,
        preselect_asr_from: Option<(String, Vec<String>)>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.busy || self.preferred_languages_saving || self.advancing {
            return false;
        }
        self.profile_notice = None;
        let catalog = self.state.read(cx).model_catalog().clone();
        let started = catalog.update(cx, |c, cx| {
            c.use_model(
                crate::model_catalog::UseModelRequest {
                    role: "asr".into(),
                    id: model_id,
                    display_name: None,
                    allow_unverified: false,
                    require_installed: false,
                    expected_search: None,
                    preselect_asr_from,
                    from_pull: false,
                },
                cx,
            )
        });
        if started {
            if let Some(pending) = catalog.read(cx).asr_test_pending_cancel() {
                self.chain_pending_cancel(pending, cx);
            }
            cx.notify();
        }
        started
    }

    fn maybe_preselect_best_speech_model(&mut self, cx: &mut Context<Self>) {
        self.observe_asr_change(cx);
        if self.step != Step::Models
            || self.speech_model_manually_chosen
            || self.pending_auto_preselect_asr.is_some()
            || self.busy
            || self.advancing
            || self.preferred_languages_saving
        {
            return;
        }
        let state = self.state.read(cx);
        let config = state.config();
        if !config.setup.allows_asr_preselection() {
            return;
        }
        let default_asr = broscribe_core::config::Profile::default().asr;
        if config.profile.asr != default_asr
            && self.auto_preselected_asr.as_deref() != Some(config.profile.asr.as_str())
        {
            return;
        }
        let catalog = state.model_catalog().read(cx);
        if catalog.is_busy(cx)
            || catalog.asr_test_running()
            || catalog.error().is_some()
            || !catalog.loaded()
            || !catalog.list_matches_profile(&config.profile)
        {
            return;
        }
        let candidates: Vec<&ModelRow> = catalog
            .list()
            .rows
            .iter()
            .filter(|row| row.has_role(crate::model_catalog::ROLE_ASR) && row.platform_supported)
            .collect();
        let langs = config.effective_preferred_languages();
        let ranked = crate::model_catalog::rank_speech_models(&candidates, &langs);
        let Some(recommended_id) = crate::model_catalog::recommended_speech_model(&ranked, &langs)
        else {
            return;
        };
        let Some(model) = candidates.iter().find(|row| row.id == recommended_id) else {
            return;
        };
        if !model.license_verified {
            return;
        }
        if !model.has_role(crate::model_catalog::ROLE_LIVE)
            && let Some(live) = &model.live_model
            && !catalog.list().rows.iter().any(|row| {
                row.id == *live
                    && row.has_role(crate::model_catalog::ROLE_LIVE)
                    && row.license_verified
                    && row.platform_supported
            })
        {
            return;
        }
        if recommended_id == config.profile.asr {
            self.last_auto_preselect_attempt = None;
            return;
        }
        if self
            .last_auto_preselect_attempt
            .as_ref()
            .is_some_and(|(previous, id)| *previous == langs && id == recommended_id)
        {
            return;
        }
        let expected = (config.profile.asr.clone(), langs.clone());
        let recommended_id = recommended_id.to_owned();
        if self.start_speech_model_use(recommended_id.clone(), Some(expected), cx) {
            self.last_auto_preselect_attempt = Some((langs, recommended_id.clone()));
            self.pending_auto_preselect_asr = Some(recommended_id);
        }
    }

    fn download<'a>(&self, cx: &'a App) -> &'a Entity<ModelDownloads> {
        self.state.read(cx).model_downloads()
    }

    fn download_profile(&mut self, cx: &mut Context<Self>) -> bool {
        if self.model_action_busy(cx) {
            return false;
        }
        let app = self.state.read(cx);
        let catalog = app.model_catalog().read(cx);
        if catalog.list_matches_profile(&app.config().profile)
            && let Err(error) = setup_models(catalog.list())
        {
            self.profile_notice = Some(error);
            cx.notify();
            return false;
        }
        let (state, system) = (self.state.clone(), self.deps.system.clone());
        self.download(cx).clone().update(cx, |downloads, cx| {
            downloads.start_speech_profile(state, None, system, cx)
        })
    }

    pub(in crate::views::setup) fn download_linux_ocr(&mut self, cx: &mut Context<Self>) -> bool {
        if self.model_action_busy(cx) {
            return false;
        }
        let model = DownloadModel::linux_ocr(self.state.read(cx).model_catalog().read(cx).list());
        if model.installed || self.low_disk(model.bytes, model.partial_bytes) {
            return false;
        }
        let state = self.state.clone();
        (self.download(cx).clone()).update(cx, |downloads, cx| downloads.retry_linux_ocr(state, cx))
    }

    fn low_disk(&self, total: u64, cached: u64) -> bool {
        self.machine
            .as_ref()
            .and_then(|info| info.free_disk)
            .is_some_and(|free| free < broscribe_platform::model_disk_required(total, cached))
    }

    fn models_ready(&self, purpose: CapturePurpose, cx: &App) -> bool {
        if purpose == CapturePurpose::MicCheck {
            return true;
        }
        let state = self.state.read(cx);
        let profile = &state.config().profile;
        let catalog = state.model_catalog().read(cx);
        if !catalog.list_matches_profile(profile) {
            return false;
        }
        match purpose {
            CapturePurpose::Passage | CapturePurpose::Confirmation => {
                [&profile.vad, &profile.speaker_embedding]
                    .into_iter()
                    .all(|id| {
                        catalog
                            .list()
                            .rows
                            .iter()
                            .any(|row| &row.id == id && row.installed())
                    })
            }
            CapturePurpose::TryIt => catalog.list().all_profile_models_installed(),
            CapturePurpose::MicCheck => true,
        }
    }

    /// Transcribes a short bundled example recording with the active ASR model
    /// (`setup try --model-example --asr-only`). Nothing is saved and the
    /// microphone is not used.
    fn test_transcription(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let asr = self.state.read(cx).config().profile.asr.clone();
        let wait_for = self.pending_cancel.clone();
        let catalog = self.state.read(cx).model_catalog().clone();
        if catalog.update(cx, |c, cx| c.start_asr_test(asr, wait_for, cx)) {
            cx.notify();
        }
    }

    /// Stops the example-audio test and chains its reap future into
    /// `self.pending_cancel` so close/quit and subsequent runs wait for it.
    fn cancel_sample(&mut self, cx: &mut App) {
        self.cancel_sample_inner(false, cx);
    }

    fn cancel_sample_from_ui(&mut self, cx: &mut Context<Self>) {
        self.cancel_sample_inner(true, cx);
        cx.notify();
    }

    fn cancel_sample_inner(&mut self, mark_cancelled: bool, cx: &mut App) {
        let catalog = self.state.read(cx).model_catalog().clone();
        if let Some(pending) = catalog.update(cx, |c, cx| c.cancel_asr_test(mark_cancelled, cx)) {
            self.chain_pending_cancel(pending, cx);
        }
    }

    // ---- Your voice ----

    fn invalidate_passage(&mut self) {
        self.passage_generation = self.passage_generation.wrapping_add(1);
        self.passage = None;
    }

    fn can_change_passage_language(&self, cx: &App) -> bool {
        self.capture.is_none()
            && self.passage_clip.is_none()
            && self.confirmation_clip.is_none()
            && self.reading_check.is_none()
            && self.voice_job.is_none()
            && !self.model_action_busy(cx)
    }

    fn choose_passage_language(&mut self, lang: &str, cx: &mut Context<Self>) {
        if !self.can_change_passage_language(cx) || !VOICE_LANGUAGES.contains(&lang) {
            return;
        }
        self.passage_language = Some(lang.to_owned());
        self.load_passage(cx);
        cx.notify();
    }

    /// Returns true if this call started loading a replacement passage.
    fn sync_passage_language_from_config(&mut self, cx: &mut Context<Self>) -> bool {
        let next = effective_default_passage_language(self.state.read(cx).config());
        if next == self.last_effective_passage_lang {
            return false;
        }
        if self.passage_language.is_some() {
            self.last_effective_passage_lang = next;
            return false;
        }
        let blocked = if self.step == Step::Voice {
            !self.can_change_passage_language(cx)
        } else {
            self.capture.is_some()
                || self.passage_clip.is_some()
                || self.confirmation_clip.is_some()
                || self.reading_check.is_some()
                || self.voice_job.is_some()
        };
        if blocked {
            return false;
        }
        if self.step == Step::Voice {
            self.load_passage(cx);
            return true;
        }
        self.last_effective_passage_lang = next;
        self.invalidate_passage();
        false
    }

    fn load_passage(&mut self, cx: &mut Context<Self>) {
        self.invalidate_passage();
        let generation = self.passage_generation;
        let effective_default = effective_default_passage_language(self.state.read(cx).config());
        self.last_effective_passage_lang = effective_default.clone();
        let mut a = args(["setup", "voice", "--show-passage"]);
        if let Some(lang) = self.passage_language.clone().or(effective_default) {
            a.push("--lang".into());
            a.push(lang.into());
        }
        let task = self.state.read(cx).run_cli(a, ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.passage_loaded(generation, result, cx);
            })
            .ok();
        })
        .detach();
    }

    fn passage_loaded(
        &mut self,
        generation: u64,
        result: std::result::Result<Value, CliError>,
        cx: &mut Context<Self>,
    ) {
        if self.passage_generation != generation {
            return;
        }
        self.passage = Some(result.map(|v| Passage {
            lang: v["lang"].as_str().unwrap_or("").to_owned(),
            text: v["passage"].as_str().unwrap_or("").to_owned(),
            confirmation: v["confirmation_phrase"].as_str().unwrap_or("").to_owned(),
        }));
        cx.notify();
    }

    /// The Name and Email fields: trimmed name, and the emails (an invalid
    /// one is an error message).
    fn me_fields(&self, cx: &App) -> Result<(String, Vec<String>), IdentityError> {
        me_fields(
            i18n::locale(cx),
            self.name.read(cx).value().as_ref(),
            self.emails.read(cx).value().as_ref(),
        )
    }

    /// The fields as an enrollment sends them: an invalid email is an
    /// error, and so is an empty name while nothing else names Me (no saved
    /// setup name, no Me person, or not known yet).
    fn voice_identity(&self, cx: &App) -> Result<(String, Vec<String>), IdentityError> {
        let (name, emails) = self.me_fields(cx)?;
        let named = !name.is_empty()
            || self
                .state
                .read(cx)
                .config()
                .setup
                .name
                .as_deref()
                .is_some_and(|n| !n.trim().is_empty())
            || self.me_exists == Some(true);
        if !named {
            return Err(IdentityError::Name(i18n::t(Key::SetupNeedName, cx).into()));
        }
        Ok((name, emails))
    }

    /// Reads whether a Me person and any saved voiceprint exist in the active
    /// library on the background executor, clearing any stale status first.
    fn load_me_exists(&mut self, cx: &mut Context<Self>) {
        self.refresh_me_exists(true, cx);
    }

    fn refresh_me_exists(&mut self, reset: bool, cx: &mut Context<Self>) {
        self.voice_generation = self.voice_generation.wrapping_add(1);
        let generation = self.voice_generation;
        let library = self.state.read(cx).library().clone();
        self.people_revision = self.state.read(cx).people_revision();
        if reset {
            self.me_exists = None;
            self.me_profile = MeProfileLoad::Loading;
            self.voice_saved = None;
            self.voice_read_failed = false;
            cx.notify();
        }
        let task = cx
            .background_executor()
            .spawn(async move { read_me_profile_state(&library) });
        let window = self.window;
        cx.spawn(async move |this, cx| {
            Self::deliver_me_result(this, window, generation, task.await, cx);
        })
        .detach();
    }

    fn deliver_me_result(
        this: gpui::WeakEntity<Self>,
        window: gpui::AnyWindowHandle,
        generation: u64,
        result: broscribe_core::Result<Option<MeProfileState>>,
        cx: &mut gpui::AsyncApp,
    ) {
        let mut result = Some(result);
        let _ = window.update(cx, |_, window, cx| {
            if let Some(res) = result.take() {
                let _ = this.update(cx, |this, cx| {
                    this.apply_me_exists_result(generation, res, Some(window), cx);
                });
            }
        });
        if let Some(res) = result {
            let _ = this.update(cx, |this, cx| {
                this.apply_me_exists_result(generation, res, None, cx);
            });
        }
    }

    fn apply_me_exists_result(
        &mut self,
        generation: u64,
        result: broscribe_core::Result<Option<MeProfileState>>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.voice_generation != generation {
            return;
        }
        self.me_refreshing = false;
        match result {
            Ok(Some(profile)) => {
                self.me_exists = Some(true);
                match profile.voice_saved {
                    Ok(saved) => {
                        self.voice_saved = Some(saved);
                        self.voice_read_failed = false;
                    }
                    Err(e) => {
                        tracing::warn!(code = e.code(), "reading Me voiceprints");
                        self.voice_saved = None;
                        self.voice_read_failed = true;
                    }
                }
                let name_clean =
                    self.name.read(cx).value().as_ref() == self.saved_identity.0.as_str();
                let emails_clean =
                    self.emails.read(cx).value().as_ref() == self.saved_identity.1.as_str();
                let next_emails_text = profile.emails.join(", ");
                let stale_added = self.pending_stale_emails.take();
                if let Some(explicit_added) = stale_added {
                    // Reconcile after stale_person: preserve only the user's explicit
                    // additions on top of People's refreshed addresses, never re-adding
                    // addresses removed in People, and keep a conflicting name visible.
                    if let Some(window) = window {
                        if name_clean && self.saved_identity.0 != profile.name {
                            let next = profile.name.clone();
                            self.name
                                .update(cx, |input, cx| input.set_value(next, window, cx));
                        }
                        let mut reconciled = profile.emails.clone();
                        for addr in explicit_added {
                            if !reconciled.iter().any(|e| e.eq_ignore_ascii_case(&addr)) {
                                reconciled.push(addr);
                            }
                        }
                        let reconciled_text = reconciled.join(", ");
                        self.emails.update(cx, |input, cx| {
                            input.set_value(reconciled_text, window, cx);
                        });
                        self.email_edit_origin = Some(profile.emails.clone());
                    } else if let Some(prev) = self.me_profile.baseline() {
                        let mut union = self
                            .email_edit_origin
                            .clone()
                            .unwrap_or_else(|| prev.emails.clone());
                        for addr in &profile.emails {
                            if !union.iter().any(|e| e.eq_ignore_ascii_case(addr)) {
                                union.push(addr.clone());
                            }
                        }
                        self.email_edit_origin = Some(union);
                    }
                    self.saved_identity.0 = profile.name.clone();
                    self.saved_identity.1 = next_emails_text;
                    self.me_profile = MeProfileLoad::Present(MeIdentityBaseline {
                        id: profile.id,
                        name: profile.name,
                        emails: profile.emails,
                    });
                } else {
                    if let Some(window) = window {
                        if name_clean {
                            if self.saved_identity.0 != profile.name {
                                let next = profile.name.clone();
                                self.name
                                    .update(cx, |input, cx| input.set_value(next, window, cx));
                            }
                            self.saved_identity.0 = profile.name.clone();
                        }
                        if emails_clean {
                            if self.saved_identity.1 != next_emails_text {
                                let next = next_emails_text.clone();
                                self.emails
                                    .update(cx, |input, cx| input.set_value(next, window, cx));
                            }
                            self.saved_identity.1 = next_emails_text;
                            self.email_edit_origin = None;
                        }
                    }
                    match &mut self.me_profile {
                        MeProfileLoad::Present(baseline) => {
                            baseline.id = profile.id;
                            if name_clean {
                                baseline.name = profile.name;
                            }
                            if emails_clean {
                                baseline.emails = profile.emails;
                            }
                        }
                        _ => {
                            if !emails_clean {
                                let mut origin: Vec<String> = self
                                    .saved_identity
                                    .1
                                    .split(',')
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .collect();
                                for addr in &profile.emails {
                                    if !origin.iter().any(|e| e.eq_ignore_ascii_case(addr)) {
                                        origin.push(addr.clone());
                                    }
                                }
                                self.email_edit_origin = Some(origin);
                            }
                            self.me_profile = MeProfileLoad::Present(MeIdentityBaseline {
                                id: profile.id,
                                name: profile.name,
                                emails: profile.emails,
                            });
                        }
                    }
                }
            }
            Ok(None) => {
                self.me_exists = Some(false);
                self.voice_saved = Some(false);
                self.voice_read_failed = false;
                self.me_profile = MeProfileLoad::Absent;
                self.pending_stale_emails = None;
                self.email_edit_origin = None;
            }
            Err(e) => {
                tracing::warn!(code = e.code(), "checking for Me");
                self.me_exists = None;
                self.voice_saved = None;
                self.voice_read_failed = true;
                self.me_profile = MeProfileLoad::Unreadable;
                self.pending_stale_emails = None;
            }
        }
        cx.notify();
    }

    fn identity_inputs(&self, cx: &App) -> (String, String) {
        (
            self.name.read(cx).value().to_string(),
            self.emails.read(cx).value().to_string(),
        )
    }

    fn identity_dirty(&self, cx: &App) -> bool {
        self.identity_inputs(cx) != self.saved_identity
    }

    fn begin_stale_person_refresh(&mut self, submitted_added: Vec<String>, cx: &mut Context<Self>) {
        self.pending_stale_emails = Some(submitted_added);
        self.me_refreshing = true;
        self.refresh_me_exists(false, cx);
    }

    fn identity_submission(
        &self,
        full_name: String,
        full_emails: Vec<String>,
        cx: &App,
    ) -> IdentitySubmission {
        let name_clean = self.name.read(cx).value().as_ref() == self.saved_identity.0.as_str();
        let emails_clean = self.emails.read(cx).value().as_ref() == self.saved_identity.1.as_str();
        let edited_name = (!name_clean && !full_name.is_empty()).then(|| full_name.clone());
        let baseline = self.me_profile.baseline();
        let added_emails = if emails_clean {
            Vec::new()
        } else {
            let fallback_baseline: Vec<String> = self
                .saved_identity
                .1
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let origin_emails = self
                .email_edit_origin
                .as_deref()
                .or_else(|| baseline.map(|b| b.emails.as_slice()))
                .unwrap_or(&fallback_baseline);
            full_emails
                .iter()
                .filter(|addr| !origin_emails.iter().any(|b| b.eq_ignore_ascii_case(addr)))
                .cloned()
                .collect()
        };
        let expected_name = edited_name
            .as_ref()
            .and_then(|_| baseline.map(|b| b.name.clone()));
        let expected_emails = (!added_emails.is_empty())
            .then(|| baseline.map(|b| b.emails.clone()))
            .flatten();
        IdentitySubmission {
            full_name,
            full_emails,
            edited_name,
            added_emails,
            expected_name,
            expected_emails,
            profile: self.me_profile.clone(),
        }
    }

    fn save_me(&mut self, cx: &mut Context<Self>) {
        if self.me_refreshing {
            return;
        }
        let (name, emails) = match self.me_fields(cx) {
            Ok(fields) => fields,
            Err(error) => {
                self.identity_error = Some(error);
                cx.notify();
                return;
            }
        };
        let inputs = self.identity_inputs(cx);
        let submission = self.identity_submission(name, emails, cx);
        if matches!(self.me_profile, MeProfileLoad::Present(_))
            && submission.edited_name.is_none()
            && submission.added_emails.is_empty()
        {
            self.identity_error = None;
            self.identity_save_error = None;
            self.saved_identity = inputs;
            self.refresh_me_exists(false, cx);
            self.skip(cx);
            return;
        }
        self.identity_error = None;
        self.identity_save_error = None;
        self.advancing = true;
        self.advance_generation += 1;
        let generation = self.advance_generation;
        let needs_baseline = matches!(
            self.me_profile,
            MeProfileLoad::Loading | MeProfileLoad::Unreadable
        );
        let library = self.state.read(cx).library().clone();
        let cli = self.state.read(cx).cli().clone();
        let submitted_added = submission.added_emails.clone();
        let window = self.window;
        let task = cx.background_executor().spawn(async move {
            if needs_baseline {
                match read_me_profile_state(&library) {
                    Ok(Some(profile)) => {
                        return Err((
                            Some(profile),
                            SetupCause::Command(CliError::answered(
                                "stale_person",
                                "your profile changed in People while Setup was open; review the updated details and try again",
                            )),
                        ));
                    }
                    Ok(None) => {}
                    Err(err) => return Err((None, SetupCause::core(err))),
                }
            }
            // The name and emails go on stdin, never in argv.
            let spec = submission.spec_bytes();
            cli.run_blocking_stdin(
                &args(["setup", "--non-interactive", "--spec-stdin"]),
                ChildKind::Command,
                spec,
            )
            .map_err(|e| (None, SetupCause::Command(e)))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let Ok(reload) = this.update(cx, |this, cx| reload_config(&this.state, cx)) else {
                return;
            };
            reload.await;
            let mut deferred_profile = None;
            let _ = this.update(cx, |this, cx| {
                if this.advance_generation != generation || this.step != Step::Voice {
                    return;
                }
                this.advancing = false;
                match result {
                    Ok(_) => {
                        this.saved_identity = inputs;
                        this.pending_stale_emails = None;
                        this.email_edit_origin = None;
                        this.refresh_me_exists(false, cx);
                        this.skip(cx);
                    }
                    Err((loaded_profile, cause)) => {
                        let is_stale = matches!(
                            &cause,
                            SetupCause::Command(e) if e.code == "stale_person"
                        );
                        if let Some(profile) = loaded_profile {
                            this.pending_stale_emails = Some(submitted_added);
                            deferred_profile = Some((this.voice_generation, profile));
                        } else if is_stale {
                            this.begin_stale_person_refresh(submitted_added, cx);
                        }
                        this.identity_save_error =
                            Some(Outcome::Failure(Key::FeedbackAgentSaveDetails, cause));
                    }
                }
                cx.notify();
            });
            if let Some((voice_gen, profile)) = deferred_profile {
                Self::deliver_me_result(this, window, voice_gen, Ok(Some(profile)), cx);
            }
        })
        .detach();
        cx.notify();
    }

    /// Starts recording 1 (again) once the Name/Email fields can identify
    /// Me; checked before recording, so no reading is lost to it. Drops the
    /// held recordings and any running check of recording 1.
    fn start_reading(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = self.voice_identity(cx) {
            self.identity_error = Some(error);
            cx.notify();
            return;
        }
        if !matches!(self.passage, Some(Ok(_))) {
            return;
        }
        self.identity_error = None;
        self.discard_recordings(cx);
        self.voice_outcome = None;
        self.voice_details = false;
        self.start_capture(CapturePurpose::Passage, cx)
    }

    fn discard_and_read_again(&mut self, cx: &mut Context<Self>) {
        // Discard is unconditional, even if edited identity fields prevent
        // starting a replacement recording.
        self.discard_recordings(cx);
        self.start_reading(cx);
        if self.capture.is_none() {
            self.sync_passage_language_from_config(cx);
        }
    }

    /// Whether recording 1 passed its check and is held for the enrollment.
    fn first_recording_ready(&self) -> bool {
        self.reading_check.is_none()
            && self.passage_clip.is_some()
            && matches!(self.reading_feedback, Some(ReadingFeedback::Ready { .. }))
    }

    fn voice_stage(&self) -> VoiceStage {
        match self.capture.as_ref().map(|c| c.purpose) {
            Some(purpose @ (CapturePurpose::Passage | CapturePurpose::Confirmation)) => {
                VoiceStage::Recording(purpose)
            }
            _ if self.voice_job.is_some() => VoiceStage::Processing,
            _ if self.reading_check.is_some() => VoiceStage::Checking,
            _ if self.first_recording_ready() => VoiceStage::Phrase,
            _ => VoiceStage::Start,
        }
    }

    /// Records the optional phrase (recording 2), only after recording 1
    /// passed its check. After an inconclusive phrase check this is "Retry
    /// confirmation only": recording 1 stays held and is not recorded again.
    fn record_phrase(&mut self, cx: &mut Context<Self>) {
        if self.first_recording_ready() {
            self.start_capture(CapturePurpose::Confirmation, cx);
            if self.capture.is_some() {
                self.clear_unconfirmed();
            }
        }
    }

    /// Drops both recordings, the check of recording 1 and its result, and
    /// an inconclusive phrase report that offered choices for them.
    fn discard_recordings(&mut self, cx: &mut App) {
        self.cancel_reading_check(cx);
        self.passage_clip = None;
        self.passage_input = SampleInput::default();
        self.confirmation_clip = None;
        self.reading_feedback = None;
        self.clear_unconfirmed();
    }

    fn clear_unconfirmed(&mut self) {
        self.confirmation_mix = None;
        if matches!(self.voice_outcome, Some(VoiceOutcome::Unconfirmed(_))) {
            self.voice_outcome = None;
        }
    }

    /// Checks recording 1 with `setup voice --check-recording` off the UI
    /// thread. The clip moves into the task and comes back with the reply;
    /// it is held only when the reply says `ready`.
    fn check_reading(&mut self, clip: Clip, input: SampleInput, cx: &mut Context<Self>) {
        self.discard_recordings(cx);
        self.voice_outcome = None;
        if clip.samples.is_empty() || clip.sample_rate == 0 {
            self.reading_feedback = Some(ReadingFeedback::NotReady {
                speech_s: None,
                warnings: Vec::new(),
            });
            self.sync_passage_language_from_config(cx);
            cx.notify();
            return;
        }
        self.capture_generation += 1;
        let generation = self.capture_generation;
        let session = unique_name("check", generation);
        let (cache_dir, cli) = {
            let s = self.state.read(cx);
            (s.paths().cache_dir.clone(), s.cli().clone())
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let (over, ended) = run_end();
        self.passage_input = input;
        self.reading_check = Some(ReadingCheckJob {
            generation,
            dir: cache_dir.join(CAPTURE_DIR).join(&session),
            cancelled: cancelled.clone(),
            ended,
        });
        // An earlier cancellation's cleanup finishes before this child starts.
        let previous = self.pending_cancel.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let (clip, result) = executor
                .spawn(async move {
                    let checked = run_reading_check(&cli, &cache_dir, &session, clip, cancelled);
                    // The child (if any) is reaped and the copy removed.
                    drop(over);
                    checked
                })
                .await;
            this.update(cx, |this, cx| {
                this.reading_checked(generation, clip, result, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The check's reply: ignored once the check was cancelled or replaced.
    fn reading_checked(
        &mut self,
        generation: u64,
        clip: Clip,
        result: Result<Value, SetupCause>,
        cx: &mut Context<Self>,
    ) {
        if self
            .reading_check
            .take_if(|c| c.generation == generation)
            .is_none()
        {
            return;
        }
        self.reading_feedback = Some(match result {
            Ok(v) => {
                let check = reading_check(&v);
                if check.ready {
                    self.passage_clip = Some(clip);
                    ReadingFeedback::Ready {
                        warnings: check.warnings,
                    }
                } else {
                    ReadingFeedback::NotReady {
                        speech_s: check.speech_s,
                        warnings: check.warnings,
                    }
                }
            }
            Err(e) => ReadingFeedback::Failed(e),
        });
        self.sync_passage_language_from_config(cx);
        cx.notify();
    }

    /// Drops the running check: its reply is ignored, then (after any
    /// earlier cancel) its child is killed and reaped and its session
    /// folder removed.
    fn cancel_reading_check(&mut self, cx: &mut App) {
        let Some(check) = self.reading_check.take() else {
            return;
        };
        // Stops only this check's child; the folder goes once it is reaped.
        check.cancelled.store(true, Ordering::SeqCst);
        let previous = self.pending_cancel.clone();
        let executor = cx.background_executor().clone();
        let cli = self.state.read(cx).cli().clone();
        let task = cx
            .spawn(async move |_| {
                if let Some(previous) = previous {
                    previous.await;
                }
                cli.spawn(&executor, stop_reading_check(check.ended, check.dir))
                    .await;
            })
            .shared();
        self.pending_cancel = Some(task.clone());
        cx.spawn(async move |_| task.await).detach();
    }

    /// Submits the recorded passage (and phrase) once the Name/Email fields
    /// are valid again: they may have been edited while reading. Otherwise
    /// shows the field error and keeps both recordings until it is fixed.
    fn submit_recordings(&mut self, confirmation: Option<Clip>, cx: &mut Context<Self>) {
        if confirmation.is_none() {
            self.confirmation_mix = None;
        }
        if self.me_refreshing {
            self.confirmation_clip = confirmation;
            return;
        }
        if !self.first_recording_ready() {
            return;
        }
        match self.voice_identity(cx) {
            Ok(me) => {
                self.confirmation_clip = None;
                if let Some(passage) = self.passage_clip.take() {
                    self.submit_voice(passage, confirmation, me, cx);
                }
            }
            Err(error) => {
                self.confirmation_clip = confirmation;
                self.identity_error = Some(error);
                cx.notify();
            }
        }
    }

    /// Hands the passage (and the confirmation phrase) to `setup voice`,
    /// with a fresh session id written under the library lock first. `me`
    /// is the validated Name and Emails, fixed at submission. With the
    /// phrase, recording 1 itself moves through preparation into the job
    /// (RAM only) so an inconclusive phrase check can give it back.
    fn submit_voice(
        &mut self,
        passage: Clip,
        confirmation: Option<Clip>,
        me: (String, Vec<String>),
        cx: &mut Context<Self>,
    ) {
        // A new submission supersedes a running one; its child is killed
        // before the new one can start.
        let previous = self.cancel_voice_job_task(cx);
        self.capture_generation += 1;
        let generation = self.capture_generation;
        let session = unique_name("vs", generation);
        let (library, data_dir, cache_dir) = {
            let s = self.state.read(cx);
            (
                s.library().clone(),
                s.paths().data_dir.clone(),
                s.paths().cache_dir.clone(),
            )
        };
        let dir_name = session.clone();
        let token = session.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let job_cancelled = cancelled.clone();
        self.voice_outcome = None;
        self.reading_feedback = None;
        self.identity_error = None;
        self.capture_error = None;
        let submission = self.identity_submission(me.0, me.1, cx);
        let profile_unknown = matches!(
            submission.profile,
            MeProfileLoad::Loading | MeProfileLoad::Unreadable
        );
        // Recording 1's own device, whatever the picker shows now.
        let device = self.passage_input.device.clone();
        let prep = async move {
            let dir = private_dir(&cache_dir, &dir_name).map_err(SetupCause::io)?;
            let passage_path = dir.join("passage.wav");
            let confirm_path = dir.join("confirmation.wav");
            let written = write_private_file(
                &passage_path,
                &wav_bytes(&passage.samples, passage.sample_rate),
            )
            .and_then(|()| match &confirmation {
                Some(c) => write_private_file(&confirm_path, &wav_bytes(&c.samples, c.sample_rate)),
                None => Ok(()),
            });
            if let Err(e) = written {
                remove_dir(&dir);
                return Err(SetupCause::io(e));
            }
            let prepared = library.write(|_| {
                let before = enrollment_ids(&library)?;
                if profile_unknown {
                    if read_me_profile_state(&library)?.is_some() {
                        return Err(broscribe_core::Error::Service {
                            code: "stale_person",
                            message: "your profile changed in People while Setup was open; review the updated details and try again".into(),
                        });
                    }
                } else {
                    library.self_person()?;
                }
                if cancelled.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                Config::update(&data_dir, |config| {
                    config.setup.voice_session = Some(token.clone());
                    Ok(())
                })?;
                Ok(Some(before))
            });
            match prepared {
                Ok(None) => {
                    remove_dir(&dir);
                    Err(SetupCause::Label(Key::SetupCanceled))
                }
                Ok(Some(before)) => Ok(PreparedVoice {
                    dir,
                    passage: passage_path,
                    confirm: confirmation.is_some().then_some(confirm_path),
                    before,
                    reading: passage,
                    device,
                }),
                Err(broscribe_core::Error::Service {
                    code: "stale_person",
                    message,
                }) => {
                    remove_dir(&dir);
                    Err(SetupCause::Command(CliError::answered(
                        "stale_person",
                        message,
                    )))
                }
                Err(e) => {
                    remove_dir(&dir);
                    Err(SetupCause::core(e))
                }
            }
        };
        // Registered before preparing so cancel works meanwhile.
        self.voice_job = Some(VoiceJob {
            generation,
            session: session.clone(),
            dir: PathBuf::new(),
            before: None,
            cancelled: job_cancelled,
            stop: Arc::new(AtomicBool::new(false)),
            ended: None,
            reading: None,
        });
        cx.notify();
        let executor = cx.background_executor().clone();
        let cli = self.state.read(cx).cli().clone();
        cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let prepared = executor.spawn(prep).await;
            let abandoned_dir = prepared.as_ref().ok().map(|p| p.dir.clone());
            if this
                .update(cx, |this, cx| {
                    this.voice_prepared(generation, session, submission, prepared, cx)
                })
                .is_err()
                && let Some(dir) = abandoned_dir
            {
                cli.spawn(&executor, async move { remove_dir(&dir) })
                    .detach();
            }
        })
        .detach();
    }

    fn voice_prepared(
        &mut self,
        generation: u64,
        session: String,
        submission: IdentitySubmission,
        prepared: Result<PreparedVoice, SetupCause>,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .voice_job
            .as_ref()
            .is_some_and(|j| j.generation == generation);
        let PreparedVoice {
            dir,
            passage,
            confirm,
            before,
            reading,
            device,
        } = match prepared {
            Ok(p) => p,
            Err(e) => {
                if current {
                    let is_stale = matches!(
                        &e,
                        SetupCause::Command(err) if err.code == "stale_person"
                    );
                    self.voice_job = None;
                    if is_stale {
                        self.begin_stale_person_refresh(submission.added_emails, cx);
                    }
                    self.voice_outcome = Some(match e {
                        SetupCause::Label(Key::SetupCanceled) => VoiceOutcome::Cancelled,
                        cause => VoiceOutcome::Failed(Key::FeedbackAgentSaveVoice, cause),
                    });
                    self.sync_passage_language_from_config(cx);
                    cx.notify();
                }
                return;
            }
        };
        if !current {
            // Cancelled while preparing: make sure the token is gone.
            let (library, data_dir) = {
                let s = self.state.read(cx);
                (s.library().clone(), s.paths().data_dir.clone())
            };
            cx.background_executor()
                .spawn(async move {
                    if let Err(e) = invalidate_session(&library, &data_dir, &session, None) {
                        tracing::warn!(code = e.code(), "clearing a cancelled voice session");
                    }
                    remove_dir(&dir);
                })
                .detach();
            return;
        }
        let job = self.voice_job.as_mut().expect("prepared voice job");
        job.dir = dir;
        job.before = Some(before);
        // Only a submission with the phrase can come back inconclusive.
        job.reading = confirm.is_some().then_some(reading);
        // The Name / Email validated at submission, saved or not: for first
        // enrollment the child receives the full identity with an absence fence;
        // for an existing Me untouched fields are omitted and edits carry their
        // baseline + self-ID fence.
        let a = voice_args(&passage, confirm.as_deref(), &session, device);
        let submitted_added = submission.added_emails.clone();
        let spec = submission.spec_bytes();
        let (over, ended) = run_end();
        job.ended = Some(ended);
        let stop = job.stop.clone();
        let cli = self.state.read(cx).cli().clone();
        let task = cx.background_executor().spawn(async move {
            let result = cli.run_blocking_cancellable_stdin(&a, ChildKind::Setup, spec, stop);
            // This run's child is reaped.
            drop(over);
            result
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.voice_done(generation, submitted_added, result, cx)
            })
            .ok();
        })
        .detach();
    }

    fn voice_done(
        &mut self,
        generation: u64,
        submitted_added: Vec<String>,
        result: std::result::Result<Value, CliError>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut job) = self.voice_job.take_if(|j| j.generation == generation) else {
            // Cancelled or superseded: the cancel path reported it.
            return;
        };
        let reading = job.reading.take();
        let outcome = match &result {
            Ok(v) => voice_outcome(v),
            Err(e) => {
                VoiceOutcome::Failed(Key::FeedbackAgentSaveVoice, SetupCause::Command(e.clone()))
            }
        };
        let outcome = match (outcome, reading) {
            // Nothing was saved: recording 1 is held again, as ready as its
            // check left it, until an explicit choice.
            (VoiceOutcome::Unconfirmed(u), Some(reading)) => {
                self.passage_clip = Some(reading);
                self.confirmation_clip = None;
                self.reading_feedback = Some(ReadingFeedback::Ready {
                    warnings: u.reading_warnings.clone(),
                });
                self.capture_error = None;
                VoiceOutcome::Unconfirmed(u)
            }
            (VoiceOutcome::Unconfirmed(_), None) => VoiceOutcome::Incomplete,
            (outcome, _) => outcome,
        };
        if matches!(outcome, VoiceOutcome::Enrolled { .. }) {
            self.state.update(cx, crate::state::AppState::kick_jobs);
            self.saved_identity = self.identity_inputs(cx);
            self.pending_stale_emails = None;
            self.email_edit_origin = None;
            let task = mark_step(&self.state, Step::Voice.id(), cx);
            self.report(task, cx);
            self.load_me_exists(cx);
        } else if matches!(
            &outcome,
            VoiceOutcome::Failed(_, SetupCause::Command(e)) if e.code == "stale_person"
        ) {
            self.begin_stale_person_refresh(submitted_added, cx);
        }
        self.voice_outcome = Some(outcome);
        self.sync_passage_language_from_config(cx);
        // Clear the token (the child may have left it) and the temp dir,
        // after any earlier cancellation and before the next job prepares.
        // The child is already reaped, so nothing is killed or discarded.
        let (library, data_dir) = {
            let s = self.state.read(cx);
            (s.library().clone(), s.paths().data_dir.clone())
        };
        let previous = self.pending_cancel.clone();
        let executor = cx.background_executor().clone();
        let cleanup = cx
            .spawn(async move |_, _| {
                if let Some(previous) = previous {
                    previous.await;
                }
                executor
                    .spawn(async move {
                        if let Err(e) = invalidate_session(
                            &library,
                            &data_dir,
                            &job.session,
                            job.before.as_ref(),
                        ) {
                            tracing::warn!(code = e.code(), "clearing the voice session");
                        }
                        remove_dir(&job.dir);
                    })
                    .await;
            })
            .shared();
        self.pending_cancel = Some(cleanup.clone());
        cx.spawn(async move |this, cx| {
            cleanup.await;
            this.update(cx, |this, cx| reload_config(&this.state, cx).detach())
                .ok();
        })
        .detach();
        cx.notify();
    }

    /// Background part of a cancel: clears the token under the library lock
    /// first (so the child can no longer commit), then stops only this
    /// job's run and waits until its child is reaped, then discards its
    /// staged import and removes the temp dir. Resolves to whether the child
    /// had already committed.
    fn spawn_cancel_job(&self, mut job: VoiceJob, cx: &App) -> Task<broscribe_core::Result<bool>> {
        let (library, data_dir, cli) = {
            let s = self.state.read(cx);
            (
                s.library().clone(),
                s.paths().data_dir.clone(),
                s.cli().clone(),
            )
        };
        // A cancelled job never gives its recording back, and its
        // preparation writes no token from now on.
        job.reading = None;
        job.cancelled.store(true, Ordering::SeqCst);
        cx.background_executor().spawn(async move {
            let committed =
                invalidate_session(&library, &data_dir, &job.session, job.before.as_ref());
            job.stop.store(true, Ordering::SeqCst);
            if let Some(ended) = job.ended {
                let _ = ended.await;
            }
            // The stopped child's staged Try-it import (job and audio) goes
            // now, not at the next import.
            if let Err(e) = cli.run_blocking(
                &args(["queue", "discard-setup", "--session", &job.session]),
                ChildKind::Command,
            ) {
                tracing::warn!(code = %e.code, "discarding the setup import");
            }
            if !job.dir.as_os_str().is_empty() {
                remove_dir(&job.dir);
            }
            committed
        })
    }

    /// Cancels the running enrollment (supersede, close, quit). `None` when
    /// no enrollment runs.
    fn cancel_voice_job_task(&mut self, cx: &mut App) -> Option<futures::future::Shared<Task<()>>> {
        let Some(job) = self.voice_job.take() else {
            return self.pending_cancel.clone();
        };
        let task = self.spawn_cancel_job(job, cx);
        let task = cx
            .spawn(async move |_| {
                if let Err(e) = task.await {
                    tracing::warn!(code = e.code(), "cancelling the voice enrollment");
                }
            })
            .shared();
        self.pending_cancel = Some(task.clone());
        Some(task)
    }

    /// The user's Cancel: reports "completed" when the child had committed.
    fn cancel_voice(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.voice_job.take() else {
            return;
        };
        self.sync_passage_language_from_config(cx);
        let inputs = self.identity_inputs(cx);
        let generation = self.capture_generation;
        let task = self
            .spawn_cancel_job(job, cx)
            .map(|result| result.map_err(SetupCause::core))
            .shared();
        let completion = task.clone();
        self.pending_cancel = Some(
            cx.spawn(async move |_, _| {
                let _ = completion.await;
            })
            .shared(),
        );
        cx.spawn(async move |this, cx| {
            let committed = task.await;
            this.update(cx, |this, cx| {
                if this.capture_generation != generation {
                    return;
                }
                this.voice_outcome = Some(match committed {
                    Ok(true) => {
                        this.saved_identity = inputs;
                        let task = mark_step(&this.state, Step::Voice.id(), cx);
                        this.report(task, cx);
                        this.load_me_exists(cx);
                        VoiceOutcome::CompletedBeforeCancel
                    }
                    Ok(false) => VoiceOutcome::Cancelled,
                    Err(e) => VoiceOutcome::Failed(Key::FeedbackAgentCancelFailed, e),
                });
                reload_config(&this.state, cx).detach();
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // ---- Storage ----

    fn clear_days_error(&mut self) {
        if matches!(
            self.legacy_outcome,
            Some(Outcome::Invalid(Key::SettingsStorageRetentionDaysInvalid))
        ) {
            self.legacy_outcome = None;
        }
    }

    fn save_retention_days(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_days_error();
        cx.notify();
        let Some(text) = self.retention.days_to_save(cx) else {
            return;
        };
        match super::settings::parse_retention_days(&text) {
            Some(days) => {
                self.request_retention(
                    Retention::DeleteAfterDays { days },
                    RetentionTrigger::DaysSave,
                    window,
                    cx,
                );
            }
            None => {
                self.legacy_outcome =
                    Some(Outcome::Invalid(Key::SettingsStorageRetentionDaysInvalid));
            }
        }
    }

    // ---- Meeting apps ----

    fn load_meeting_apps(&mut self, cx: &mut Context<Self>) {
        if self.policy_saving {
            // The save reads the rules again.
            return;
        }
        self.meeting_apps_generation += 1;
        let generation = self.meeting_apps_generation;
        let task = self
            .state
            .read(cx)
            .run_cli(args(["detect", "status"]), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.meeting_apps_generation != generation {
                    return;
                }
                let read = result.map(|v| {
                    this.detection_off = detection_off(&v);
                    parse_meeting_apps(&v)
                });
                this.meeting_apps_error = show_meeting_apps(&mut this.meeting_apps, read);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_detect_policy(&mut self, app: String, policy: &'static str, cx: &mut Context<Self>) {
        if self.saving() {
            return;
        }
        self.policy_saving = true;
        self.meeting_apps_generation += 1;
        self.policy_errors.remove(&app);
        cx.notify();
        let task =
            self.state
                .read(cx)
                .run_cli(detect_policy_args(&app, policy), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.policy_saving = false;
                match result {
                    Ok(v) => {
                        if let Some(Ok(apps)) = this.meeting_apps.as_mut()
                            && let Some(row) = apps.iter_mut().find(|a| a.id == app)
                        {
                            row.policy = Some(policy.to_owned());
                        }
                        if policy_waits_for_restart(&v) {
                            this.policies_waiting.insert(app);
                        } else {
                            // The agent loads every rule at once.
                            this.policies_waiting.clear();
                        }
                    }
                    Err(e) => {
                        this.policy_errors.insert(
                            app,
                            Outcome::Failure(
                                Key::FeedbackAgentChangePolicy,
                                SetupCause::Command(e),
                            ),
                        );
                    }
                }
                this.load_meeting_apps(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- Overview: import recordings ----

    fn choose_recordings(&mut self, cx: &mut Context<Self>) {
        let rx = crate::views::import_sheet::pick_import_paths(
            PathPromptOptions {
                files: true,
                directories: true,
                multiple: true,
                prompt: Some(i18n::t(Key::SetupImport, cx).into()),
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            let Ok(Some(paths)) = rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            this.update(cx, |this, cx| {
                crate::views::import_sheet::ImportRuns::request_dialog(paths, cx);
                this.state
                    .update(cx, |_, cx| cx.emit(crate::state::AppEvent::OpenMainWindow));
            })
            .ok();
        })
        .detach();
    }

    // ---- Try it ----

    fn cancel_try(
        &mut self,
        cx: &mut App,
    ) -> Option<Task<broscribe_core::Result<Option<MeetingId>>>> {
        let job = self.try_job.take()?;
        self.try_state = TryState::Idle;
        let cleanup = self.spawn_cancel_job(job, cx);
        let recording = self.try_recording.take();
        let library = self.state.read(cx).library().clone();
        let task = cx.background_executor().spawn(async move {
            cleanup.await?;
            // Publication and token invalidation take the same library lock.
            // If publication won, retain the user's explicitly saved meeting.
            let Some(fingerprint) = recording.as_ref().and_then(|recording| recording.get()) else {
                return Ok(None);
            };
            find_published_try_meeting(
                &library,
                fingerprint,
                broscribe_core::schema::now().date_naive(),
            )
        });
        Some(task)
    }

    fn stop_try_transcription(&mut self, cx: &mut Context<Self>) {
        let Some(cancelled) = self.cancel_try(cx) else {
            return;
        };
        let generation = self.capture_generation;
        let task = cx
            .spawn(async move |this, cx| {
                let result = cancelled.await;
                let _ = this.update(cx, |this, cx| {
                    if this.capture_generation != generation || this.step != Step::TryIt {
                        return;
                    }
                    this.try_state = match result {
                        Ok(Some(meeting)) => {
                            this.state.update(cx, |s, cx| s.refresh_all(cx));
                            TryState::Done(Ok(TryResult {
                                meeting: Some(meeting),
                                text: String::new(),
                                me: TryMe::None,
                                saved_before_cancel: true,
                            }))
                        }
                        Ok(None) => TryState::Cancelled,
                        Err(error) => {
                            tracing::warn!(code = error.code(), "cancelling Try it");
                            TryState::Unverified
                        }
                    };
                    cx.notify();
                });
            })
            .shared();
        self.pending_cancel = Some(task.clone());
        cx.spawn(async move |_, _| task.await).detach();
        // Keep the panel in its processing state until the child is reaped.
        // Without a job there is no second cancellation action.
        self.try_state = TryState::Running;
        cx.notify();
    }

    fn discard_try(&mut self, cx: &mut App) {
        if self.try_job.is_none() && self.try_state == TryState::Running {
            self.try_state = TryState::Idle;
        }
        if let Some(cancelled) = self.cancel_try(cx) {
            let task = cx
                .spawn(async move |_| {
                    if let Err(error) = cancelled.await {
                        tracing::warn!(code = error.code(), "cancelling Try it");
                    }
                })
                .shared();
            self.pending_cancel = Some(task.clone());
            cx.spawn(async move |_| task.await).detach();
        }
    }

    fn run_try(&mut self, clip: Clip, cx: &mut Context<Self>) {
        self.discard_try(cx);
        if clip.samples.is_empty() {
            self.try_state = TryState::Done(Err(SetupCause::Label(Key::FeedbackAgentEmpty)));
            cx.notify();
            return;
        }
        self.try_state = TryState::Running;
        let generation = self.capture_generation;
        let session = unique_name("try", generation);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (over, ended) = run_end();
        self.try_job = Some(VoiceJob {
            generation,
            session: session.clone(),
            dir: PathBuf::new(),
            before: None,
            cancelled: cancelled.clone(),
            stop: stop.clone(),
            ended: Some(ended),
            reading: None,
        });
        let save = self.save_try_as_meeting;
        let recording = save.then(|| Arc::new(OnceLock::new()));
        self.try_recording = recording.clone();
        let previous = self.pending_cancel.clone();
        let (cache_dir, data_dir, library, cli, lang) = {
            let s = self.state.read(cx);
            (
                s.paths().cache_dir.clone(),
                s.paths().data_dir.clone(),
                s.library().clone(),
                s.cli().clone(),
                s.config().default_language.clone(),
            )
        };
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let task = executor.spawn(async move {
                // Dropped when this run is over (its child reaped).
                let _over = over;
                let dir = private_dir(&cache_dir, &session).map_err(SetupCause::io)?;
                let file = dir.join("try.wav");
                let result = (|| {
                    let wav = wav_bytes(&clip.samples, clip.sample_rate);
                    write_private_file(&file, &wav).map_err(SetupCause::io)?;
                    library
                        .write(|_| {
                            if cancelled.load(Ordering::SeqCst) {
                                // The flag is checked again after releasing the library lock.
                                return Ok(());
                            }
                            Config::update(&data_dir, |config| {
                                config.setup.voice_session = Some(session.clone());
                                Ok(())
                            })
                            .map(|_| ())
                        })
                        .map_err(SetupCause::core)?;
                    if cancelled.load(Ordering::SeqCst) {
                        return Err(SetupCause::Label(Key::FeedbackCauseCanceled));
                    }
                    let mut a = args(["setup", "try", "--from-file"]);
                    a.push(file.into());
                    a.extend(args(["--session", &session]));
                    if let Some(lang) = lang {
                        a.extend(args(["--lang", &lang]));
                    }
                    if save {
                        a.push("--save-as-meeting".into());
                    }
                    if let Some(recording) = recording {
                        let _ = recording.set(RecordingFingerprint {
                            sha256: broscribe_core::schema::sha256_hex(&wav),
                            bytes: wav.len() as u64,
                        });
                    }
                    cli.run_blocking_cancellable(&a, ChildKind::Setup, stop)
                        .map_err(SetupCause::Command)
                })();
                let _ = invalidate_session(&library, &data_dir, &session, None);
                remove_dir(&dir);
                result
            });
            let result = task.await;
            this.update(cx, |this, cx| {
                if this
                    .try_job
                    .take_if(|j| j.generation == generation)
                    .is_none()
                {
                    return;
                }
                this.try_recording = None;
                this.try_state = TryState::Done(result.and_then(TryResult::from_reply));
                if let TryState::Done(Ok(result)) = &this.try_state {
                    if !result.text.trim().is_empty() {
                        let task = mark_step(&this.state, Step::TryIt.id(), cx);
                        this.report(task, cx);
                    }
                    if save {
                        this.state.update(cx, |s, cx| s.refresh_all(cx));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn retry_device_list(&mut self, cx: &mut Context<Self>) {
        self.helper = None;
        self.devices = None;
        self.load_devices(cx);
        cx.notify();
    }

    fn request_retention(
        &mut self,
        retention: Retention,
        trigger: RetentionTrigger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        request_retention_change(
            self,
            state,
            |this| &mut this.retention,
            retention,
            trigger,
            |this, cx| {
                // A number typed since keeps its own error.
                if this.retention.days_to_save(cx).is_none() {
                    this.clear_days_error();
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn report(&mut self, task: Task<Result<(), SetupCause>>, cx: &mut Context<Self>) {
        let step = self.step;
        let generation = self.advance_generation;
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.step != step || this.advance_generation != generation {
                    return;
                }
                match result {
                    Err(e) if step == Step::Storage => {
                        this.legacy_outcome = Some(Outcome::Failure(Key::SettingsSaveFailed, e));
                    }
                    Err(e) => this.progress_error = Some(Outcome::ProgressFailed(e)),
                    Ok(()) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_try_recording(&mut self, cx: &mut Context<Self>) {
        self.try_state = TryState::Idle;
        self.try_channel = InputChannel::Average;
        self.start_capture(CapturePurpose::TryIt, cx);
    }

    fn skip_primary(&self, cx: &App) -> bool {
        !self.step.completed(self.state.read(cx).config())
            && match self.step {
                Step::Voice => {
                    !self.identity_dirty(cx)
                        && !matches!(
                            self.voice_outcome,
                            Some(
                                VoiceOutcome::Enrolled { .. } | VoiceOutcome::CompletedBeforeCancel
                            )
                        )
                }
                Step::TryIt => {
                    !matches!(&self.try_state, TryState::Done(Ok(result)) if !result.text.trim().is_empty())
                }
                Step::AudioCheck => !matches!(self.audio_check, Some(Ok(_))),
                _ => false,
            }
    }

    fn wants_download(&self, cx: &App) -> bool {
        let state = self.state.read(cx);
        let profile = &state.config().profile;
        let catalog = state.model_catalog().read(cx);
        self.step == Step::Models
            && !self
                .download(cx)
                .read(cx)
                .running_for_speech_profile(profile)
            && catalog.list_matches_profile(profile)
            && required_profile_models(catalog.list())
                .is_ok_and(|rows| rows.iter().any(|row| !row.installed()))
    }

    fn primary_enabled(&self, cx: &App) -> bool {
        let state = self.state.read(cx);
        let profile = &state.config().profile;
        let downloads = state.model_downloads().read(cx);
        let catalog = state.model_catalog().read(cx);
        let model_can_continue = self.step != Step::Models
            || (!self.model_action_busy(cx)
                && (downloads.running_for_speech_profile(profile)
                    || (catalog.list_matches_profile(profile)
                        && required_profile_models(catalog.list()).is_ok_and(|rows| {
                            let missing: Vec<&ModelRow> =
                                rows.into_iter().filter(|row| !row.installed()).collect();
                            missing.is_empty()
                                || (!downloads.running()
                                    && !self.low_disk(
                                        missing.iter().map(|row| row.bytes).sum(),
                                        missing.iter().map(|row| row.partial_bytes).sum(),
                                    )
                                    && missing.into_iter().all(setup_can_download))
                        }))));
        model_can_continue
            && (self.step != Step::Permissions
                || (self.recording_access_can_continue(cx) && self.capture.is_none()))
            && !self.saving()
            && !self.preferred_languages_saving
            && !(self.step == Step::AudioCheck
                && (self.model_action_busy(cx) || self.audio_checking))
            && !(self.step == Step::Storage && self.retention.is_in_progress())
    }

    fn activate_primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.primary_enabled(cx) || self.discard.is_some() {
            return;
        }
        self.continue_focus.focus(window, cx);
        if self.step == Step::Permissions {
            self.continue_step(cx);
        } else if self.step == Step::Storage {
            if self.retention.days_to_save(cx).is_some() {
                self.save_retention_days(window, cx);
                return;
            }
            self.continue_step(cx);
        } else if self.skip_primary(cx) || self.has_unsaved_capture() {
            self.request_departure(Departure::Step(self.step.next()), window, cx);
        } else {
            self.continue_step(cx);
        }
    }

    fn previous_step(&self, cx: &App) -> Option<Step> {
        self.step.prev().filter(|step| {
            *step != Step::Welcome
                || self
                    .state
                    .read(cx)
                    .config()
                    .setup
                    .completed_steps
                    .is_empty()
        })
    }

    fn back_disabled(&self) -> bool {
        self.discard.is_some() || self.step_held()
    }

    fn activate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.back_disabled()
            && let Some(step) = self.previous_step(cx)
        {
            self.back_focus.focus(window, cx);
            self.request_departure(Departure::Step(step), window, cx);
        }
    }

    fn has_unsaved_capture(&self) -> bool {
        self.capture.is_some()
            || self.passage_clip.is_some()
            || self.confirmation_clip.is_some()
            || self.reading_check.is_some()
            || self.voice_job.is_some()
            || self.try_job.is_some()
    }

    fn request_departure(
        &mut self,
        destination: Departure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.discard.is_some()
            || matches!(destination, Departure::Step(step) if step == self.step)
            || (self.step == Step::AudioCheck && self.busy)
        {
            return;
        }
        if self.has_unsaved_capture() {
            self.discard = Some(DiscardConfirmation {
                destination,
                opener: window.focused(cx).filter(|focus| {
                    *focus != self.assistant_focus && self.assistant_focus.contains(focus, window)
                }),
                try_it: self.step == Step::TryIt,
                seconds: self
                    .passage_clip
                    .as_ref()
                    .map(|clip| clip.samples.len() as f32 / clip.sample_rate as f32),
            });
            self.keep_focus.focus(window, cx);
            cx.notify();
        } else {
            self.depart(destination, cx);
        }
    }

    pub(crate) fn request_step(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        self.request_departure(Departure::Step(step), window, cx);
    }

    pub(crate) fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.discard.is_some() {
            self.keep_working(window, cx);
        } else {
            self.request_departure(Departure::Later, window, cx);
        }
    }

    fn cancel_transient(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.request_close(window, cx);
        cx.stop_propagation();
    }

    fn depart(&mut self, destination: Departure, cx: &mut Context<Self>) {
        match destination {
            Departure::Step(step) => self.go_to(step, cx),
            Departure::Later => self.set_up_later(cx),
        }
    }

    fn keep_working(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(confirm) = self.discard.take() {
            self.restore_discard_focus(confirm.opener.as_ref(), window, cx);
        }
        cx.notify();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingPermission {
    Microphone,
    SystemAudio,
    Notifications,
    MeetingNames,
}

impl RecordingPermission {
    fn title_in(self, locale: Locale) -> &'static str {
        let key = match self {
            Self::Microphone => Key::SettingsRecordingPermMicLabel,
            Self::SystemAudio => Key::SettingsRecordingPermSystemAudioLabel,
            Self::Notifications => Key::SettingsRecordingPermNotificationsLabel,
            Self::MeetingNames => Key::SetupStepsNames,
        };
        i18n::t_in(locale, key)
    }

    fn purpose_in(self, locale: Locale) -> &'static str {
        let key = match self {
            Self::Microphone => Key::SetupStepsMicPurpose,
            Self::SystemAudio => Key::SetupStepsSystemPurpose,
            Self::Notifications => Key::SetupStepsNotificationsPurpose,
            Self::MeetingNames => Key::SetupStepsNamesPurpose,
        };
        i18n::t_in(locale, key)
    }
}

/// Keep the result short for large interfaces. The CLI shows every input.
fn mic_peaks_in(locale: Locale, peaks: &[f32]) -> Option<String> {
    if peaks.len() <= 1 {
        return None;
    }
    let mut ranked: Vec<_> = peaks.iter().copied().enumerate().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    let levels = ranked
        .into_iter()
        .take(8)
        .map(|(index, db)| {
            i18n::fmt_in(
                locale,
                Key::SetupMicPeak,
                &[
                    ("number", &(index + 1).to_string()),
                    ("level", &(db.round() as i32).to_string().replace('-', "−")),
                ],
            )
        })
        .collect::<Vec<_>>()
        .join(" · ");
    Some(i18n::fmt_in(
        locale,
        Key::SetupMicPeaks,
        &[("levels", &levels)],
    ))
}

fn active_microphone_in(
    locale: Locale,
    devices: &[super::settings::InputDevice],
    pinned: Option<&str>,
) -> String {
    let (device, key) =
        if let Some(device) = pinned.and_then(|id| devices.iter().find(|device| device.id == id)) {
            (device, Key::SetupStepsMicChosen)
        } else if let Some(device) = devices.iter().find(|device| device.is_default) {
            let key = if pinned.is_some() {
                Key::SetupStepsMicUnavailable
            } else {
                Key::SetupStepsMicDefault
            };
            (device, key)
        } else {
            return i18n::t_in(locale, Key::SetupStepsMicMissing).into();
        };
    i18n::fmt_in(locale, key, &[("name", &device.name)])
}

fn permission_words_in(locale: Locale, state: Option<&str>) -> &'static str {
    let key = match state {
        Some("granted") => Key::SettingsRecordingPermAllowed,
        Some("denied") => Key::FeedbackAgentDenied,
        Some("not_determined") => Key::SettingsRecordingPermNotAsked,
        Some("restricted") => Key::SetupStepsPermRestricted,
        Some("unsupported") => Key::SetupStepsPermUnneeded,
        _ => Key::SettingsRecordingPermUnknown,
    };
    i18n::t_in(locale, key)
}

fn find_published_try_meeting(
    library: &broscribe_core::Library,
    fingerprint: &RecordingFingerprint,
    today: chrono::NaiveDate,
) -> broscribe_core::Result<Option<MeetingId>> {
    use chrono::Datelike as _;
    let cutoff = today.pred_opt().unwrap_or(today);
    let mut skipped = Vec::new();
    let folders =
        library.scan_meeting_folders_since(Some((cutoff.year(), cutoff.month())), &mut skipped)?;
    let mut load_error = skipped.into_iter().next();
    for directory in folders.into_iter().rev() {
        if meeting_folder_older_than(&directory, cutoff) {
            continue;
        }
        match library.load_meeting_candidate_without_segments(&directory) {
            Ok(Some(meeting)) => {
                if meeting
                    .recording
                    .is_some_and(|r| r.sha256 == fingerprint.sha256 && r.bytes == fingerprint.bytes)
                {
                    return Ok(Some(meeting.id));
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "skipping unreadable meeting while verifying cancelled Try it"
                );
                if load_error.is_none() {
                    load_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = load_error {
        return Err(error);
    }
    Ok(None)
}

fn meeting_folder_older_than(dir: &Path, cutoff: chrono::NaiveDate) -> bool {
    dir.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.get(..10))
        .and_then(|prefix| chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok())
        .is_some_and(|date| date < cutoff)
}

fn audio_permission_answered(state: Option<&str>) -> bool {
    matches!(
        state,
        Some("granted" | "denied" | "restricted" | "unsupported")
    )
}

fn permission_kind(state: Option<&str>) -> kit::StatusKind {
    match state {
        Some("granted" | "unsupported") => kit::StatusKind::Done,
        Some("denied" | "restricted") => kit::StatusKind::Attention,
        _ => kit::StatusKind::Pending,
    }
}

fn microphone_instructions(locale: Locale, host: HostPlatform) -> &'static str {
    let key = match host {
        HostPlatform::MacOs => Key::FeedbackAgentMicMac,
        HostPlatform::Windows => Key::FeedbackAgentMicWindows,
        HostPlatform::Linux => Key::FeedbackAgentMicLinux,
    };
    i18n::t_in(locale, key)
}

fn system_audio_instructions(locale: Locale, host: HostPlatform) -> &'static str {
    let key = match host {
        HostPlatform::MacOs => Key::FeedbackAgentSystemMac,
        HostPlatform::Windows => Key::FeedbackAgentSystemWindows,
        HostPlatform::Linux => Key::FeedbackAgentSystemLinux,
    };
    i18n::t_in(locale, key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeCliFn, append_log_line as append_line, cli_result_raw};

    use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};
    use gpui::TestAppContext;

    fn click_setup_control(visual: &mut gpui::VisualTestContext, label: &str) {
        let point = visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .iter()
                .find(|node| node.label() == Some(label))
                .unwrap_or_else(|| panic!("No control named {label}"))
                .bounds()
                .center()
        });
        visual.simulate_click(point, Default::default());
    }

    fn assert_setup_focus(visual: &mut gpui::VisualTestContext, id: &str) {
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let focus = tree["gpui_focus"].as_str().expect("No rendered focus");
            assert_eq!(
                tree["nodes"][focus]["element_id"],
                format!("Name(\"{id}\")")
            );
        });
    }

    #[gpui::test]
    fn welcome_footer_steps_and_narrow_focus_follow_the_setup_flow(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) =
            cx.add_window_view(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        visual.simulate_resize(gpui::size(px(760.), px(600.)));
        redraw(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")),
                ("Heading", "Welcome to BroScribe")
            );
            assert_eq!(
                tree.read(tree.find("setup-continue")),
                ("Button", "Get started")
            );
            tree.find("setup-welcome-privacy");
            assert!(tree.all("setup-back").is_empty());
            assert!(tree.all("setup-steps").is_empty());
            assert!(setup.read(cx).heading_focus.is_focused(window));
        });
        assert!(visual.debug_bounds("bro-logo").is_some());
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-position")),
                ("Status", "Step 1 of 4 · Language and speech model")
            );
            assert_eq!(tree.all("setup-step-position").len(), 1);
            tree.find("setup-language-label");
            assert_eq!(
                tree.read(tree.find("setup-step-models")),
                (
                    "ListItem",
                    "Language and speech model, not done, current step"
                )
            );
            assert!(tree.all("setup-step-words").is_empty());
            assert!(tree.all("setup-step-existing").is_empty());
            assert!(setup.read(cx).continue_focus.is_focused(window));
            setup.read(cx).nav_focus.clone().focus(window, cx);
        });
        assert!(visual.debug_bounds("setup-ready-face").is_some());
        visual.simulate_keystrokes("down enter");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(setup.read(cx).step, Step::Permissions);
            assert!(setup.read(cx).nav_focus.is_focused(window));
        });
        visual.simulate_resize(gpui::size(px(640.), px(480.)));
        redraw(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("setup-steps").is_empty());
            tree.find("setup-all-steps");
            assert!(setup.read(cx).all_steps_focus.is_focused(window));
        });
        let footer = visual.debug_bounds("setup-footer").unwrap();
        let body = visual.debug_bounds("setup-step-body").unwrap();
        assert!(body.bottom() <= footer.top());
        assert!(footer.bottom() <= px(480.));
    }

    #[gpui::test]
    fn largest_setup_keeps_step_status_inside_the_selected_pill(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (_, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });
        visual.simulate_resize(gpui::size(
            gpui::Pixels::from(1440.),
            gpui::Pixels::from(900.),
        ));
        visual.update(|window, cx| {
            window.set_rem_size(gpui::Pixels::from(32.));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-models")).1,
                "Language and speech model, not done, current step"
            );
        });
        let selected = visual.debug_bounds("setup-step-models").unwrap();
        let status = visual.debug_bounds("setup-current-step-status").unwrap();
        let next = visual.debug_bounds("setup-step-permissions").unwrap();
        assert!(status.top() >= selected.top() && status.bottom() <= selected.bottom());
        assert!(status.left() >= selected.left() && status.right() <= selected.right());
        assert!(selected.bottom() <= next.top());
    }

    #[gpui::test]
    fn largest_welcome_scrolls_its_checklist_clear_of_the_footer(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) =
            cx.add_window_view(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        visual.simulate_resize(gpui::size(
            gpui::Pixels::from(1440.),
            gpui::Pixels::from(900.),
        ));
        visual.update(|window, cx| {
            window.set_rem_size(gpui::Pixels::from(32.));
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        let body = visual.debug_bounds("setup-step-body").unwrap();
        let footer = visual.debug_bounds("setup-footer").unwrap();
        let plan = visual.debug_bounds("setup-welcome-plan").unwrap();
        assert!(body.bottom() <= footer.top() && footer.bottom() <= gpui::Pixels::from(900.));
        assert!(
            plan.top() + gpui::Pixels::from(56.) <= body.bottom(),
            "{plan:?}, {body:?}"
        );

        visual.update(|window, cx| {
            setup.read(cx).body_scroll.scroll_to_bottom();
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        let plan = visual.debug_bounds("setup-welcome-plan").unwrap();
        assert!(
            plan.bottom() + gpui::Pixels::from(16.) <= body.bottom(),
            "{plan:?}, {body:?}"
        );
    }

    #[gpui::test]
    fn integ15_setup_tab_reveals_the_current_steps_controls(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.set_preferred_languages(["en", "fr"]).unwrap();
            state.set_config(config, cx);
        });
        let (setup, visual) = crate::ui::kit::root_window(cx, 640., 480., |window, cx| {
            cx.new(|cx| SetupAssistant::new(state, fake_deps(), window, cx))
        });
        for (step, control) in [
            (Step::Models, "Remove English"),
            (Step::Overview, "Set up Your voice"),
        ] {
            setup.update(visual, |setup, cx| {
                setup.step = step;
                cx.notify();
            });
            for size in [ReadingSize::Standard, ReadingSize::Largest] {
                crate::ui::kit::use_text_size(visual, size);
                for (area, required) in [("setup-step-body", &[control][..]), ("setup-footer", &[])]
                {
                    crate::ui::kit::assert_tab_region(
                        visual,
                        &format!("Setup {} at {size:?}", step.id()),
                        area,
                        required,
                    );
                }
            }
        }
    }

    /// The steps list scrolls beside the step in a wide window. It only
    /// lists the steps; Tab never lands inside it, at both sizes.
    #[gpui::test]
    fn r13_setup_steps_list_holds_no_tab_stop(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        // Wide enough that the list shows beside the step at Largest too.
        let (setup, visual) = crate::ui::kit::root_window(cx, 2560., 480., |window, cx| {
            cx.new(|cx| SetupAssistant::new(state, fake_deps(), window, cx))
        });
        setup.update(visual, |setup, cx| {
            setup.step = Step::Overview;
            cx.notify();
        });
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            crate::ui::kit::use_text_size(visual, size);
            // The steps move with the arrow keys from the navigation.
            crate::ui::kit::assert_owned_region(
                visual,
                &format!("Setup steps at {size:?}"),
                "setup-steps-list",
                "Setup steps",
                &["end"],
                &["home"],
            );
        }
    }

    #[gpui::test]
    fn finished_setup_opens_overview_and_keeps_footer_visible_at_largest(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.setup.completed_steps =
                vec!["languages".into(), "models".into(), ASSISTANT_DONE.into()];
            state.set_config(config, cx);
        });
        cx.update(gpui::init);
        let (setup, visual) =
            cx.add_window_view(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        visual.simulate_resize(gpui::size(px(640.), px(480.)));
        visual.update(|window, cx| {
            window.set_rem_size(px(32.));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(setup.read(cx).step, Step::Overview);
            assert_eq!(
                tree.read(tree.find("setup-step-title")),
                ("Heading", "Setup")
            );
            assert_eq!(
                tree.read(tree.find("setup-step-position")),
                ("Status", "1 of 4 essentials done")
            );
            assert_eq!(
                tree.read(tree.find("setup-open-step-models")),
                ("Button", "Redo Language and speech model")
            );
            assert_eq!(
                tree.read(tree.find("setup-open-step-voice")),
                ("Button", "Set up Your voice")
            );
            assert_eq!(
                tree.read(tree.find("setup-close")),
                ("Button", "Set up later")
            );
            assert_eq!(tree.read(tree.find("setup-continue")), ("Button", "Done"));
        });
        let body = visual.debug_bounds("setup-step-body").unwrap();
        let footer = visual.debug_bounds("setup-footer").unwrap();
        assert!(body.size.height > px(0.) && body.bottom() <= footer.top());
        assert!(footer.bottom() <= px(480.) && footer.right() <= px(640.));
    }

    #[gpui::test]
    fn setup_later_waits_for_resume_across_an_immediate_step_change(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), |_, _| Ok(serde_json::json!({})));
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (config, ()) = Config::update(&data, |config| {
            config.setup.defer_assistant = true;
            Ok(())
        })
        .unwrap();
        state.update(cx, |state, cx| state.set_config(config, cx));
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        window
            .update(cx, |setup, window, cx| {
                setup.accessibility =
                    Arc::new(broscribe_platform::fakes::FakeAppUiReader::default());
                setup.notifier = Arc::new(broscribe_platform::fakes::FakeNotifier::default());
                setup.clear_deferral(cx);
                setup.request_step(Step::Permissions, window, cx);
                assert_eq!(setup.step, Step::Permissions);
                assert!(setup.saving());
                setup.request_close(window, cx);
                assert!(setup.deferring);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |setup, _, _| {
                assert!(!setup.saving());
                assert!(setup.progress_error.is_none());
            })
            .unwrap();
        assert!(Config::load(&data).unwrap().setup.defer_assistant);
    }

    #[gpui::test]
    fn r21_file_close_respects_the_setup_voice_discard_confirmation(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (setup, handle) = cx.update(|cx| {
            gpui::init(cx);
            crate::menu::install_app_menu(Some(&state), |_, _| {}, cx);
            let setup = crate::ui::setup_window::show(&state, &fake_deps(), cx).unwrap();
            let handle = cx.windows()[0];
            handle
                .update(cx, |_, window, _| window.activate_window())
                .unwrap();
            (setup, handle)
        });
        setup.update(cx, |setup, cx| {
            setup.step = Step::Voice;
            setup.passage_clip = Some(synthetic_reading());
            cx.notify();
        });
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        visual.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(crate::menu::select_file_close);
        assert!(
            cx.windows().contains(&handle),
            "Setup must ask before closing"
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("setup-discard-title");
        });
        visual.simulate_keystrokes("secondary-w");
        assert!(setup.read_with(cx, |setup, _| setup.discard.is_none()
            && setup.passage_clip.is_some()));
        cx.update(crate::menu::select_file_close);
        click_setup_control(&mut visual, "Discard and leave");
        cx.run_until_parked();
        assert!(!cx.windows().contains(&handle));
        assert!(Config::load(&data).unwrap().setup.defer_assistant);
    }

    fn voice_with_reading(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<SetupAssistant>,
        &mut gpui::VisualTestContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
            view.step = Step::Voice;
            view.passage_clip = Some(synthetic_reading());
            view
        });
        (dir, setup, visual)
    }

    #[gpui::test]
    fn changed_input_rejects_only_the_confirmation(cx: &mut TestAppContext) {
        let (_dir, setup, visual) = voice_with_reading(cx);
        setup.update(visual, |this, cx| {
            this.passage_input.name = Some("Acorn".into());
            // While the profile loads, a valid confirmation is held for submission.
            this.me_refreshing = true;
            let second = |name: &str, channel| SampleInput {
                name: Some(name.into()),
                channel,
                ..Default::default()
            };
            for input in [
                second("Clover", InputChannel::Average),
                second("Acorn", InputChannel::Selected(2.try_into().unwrap())),
            ] {
                this.capture_error = None;
                this.captured(CapturePurpose::Confirmation, synthetic_reading(), input, cx);
                assert_eq!(
                    this.capture_error,
                    Some(Outcome::Invalid(Key::SetupMicInputChanged))
                );
                assert!(this.passage_clip.is_some() && this.confirmation_clip.is_none());
                assert!(this.voice_job.is_none());
            }
            // Stopping before the first block arrives cannot submit a phrase.
            this.capture = Some(ActiveCapture::new(
                1,
                CapturePurpose::Confirmation,
                None,
                None,
            ));
            this.stop_capture(cx);
            assert!(
                this.confirmation_clip.is_none(),
                "submitted before the microphone opened"
            );
            this.capture.as_mut().unwrap().running = true;
            this.stop_capture(cx);
            assert_eq!(
                this.capture_error,
                Some(Outcome::Invalid(Key::FeedbackAgentNoAudio))
            );
            assert!(this.passage_clip.is_some() && this.confirmation_clip.is_none());

            // A missing channel already used the average. Removing that
            // preference does not change the audio used for confirmation.
            this.passage_input.channel = InputChannel::Unavailable {
                requested: 3.try_into().unwrap(),
                available: 2,
            };
            let mut original = second("Acorn", InputChannel::Average);
            original.device = Some("mic-a".into());
            this.captured(
                CapturePurpose::Confirmation,
                synthetic_reading(),
                original,
                cx,
            );
            assert!(this.confirmation_clip.is_some());
        });
    }

    #[gpui::test]
    fn discard_prompt_preserves_reading_until_the_user_chooses_to_leave(cx: &mut TestAppContext) {
        let (_dir, setup, visual) = voice_with_reading(cx);
        click_setup_control(visual, "Set up later");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(setup.read(cx).keep_focus.is_focused(window));
            assert_eq!(
                tree.read(tree.find("setup-discard-title")),
                ("Heading", "Leave without saving your voice?")
            );
        });
        visual.simulate_keystrokes("tab");
        visual.update(|window, cx| assert!(setup.read(cx).discard_focus.is_focused(window)));
        visual.simulate_keystrokes("shift-tab");
        visual.update(|window, cx| assert!(setup.read(cx).keep_focus.is_focused(window)));
        visual.simulate_keystrokes("enter");
        assert_setup_focus(visual, "setup-close");
        visual.update(|window, cx| {
            setup.update(cx, |this, cx| {
                assert!(this.discard.is_none());
                assert!(this.passage_clip.is_some());
                assert!(this.close_focus.is_focused(window));
                this.request_departure(Departure::Step(Step::TryIt), window, cx);
            })
        });
        click_setup_control(visual, "Discard and leave");
        visual.run_until_parked();
        assert_eq!(setup.read_with(visual, |this, _| this.step), Step::TryIt);
        assert!(setup.read_with(visual, |this, _| this.passage_clip.is_none()));
        assert_setup_focus(visual, "setup-close");
    }

    #[gpui::test]
    fn escape_returns_to_the_footer_advance_alongside_the_voice_action(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
            view.step = Step::Voice;
            view.passage_clip = Some(synthetic_reading());
            view.reading_feedback = Some(ReadingFeedback::Ready { warnings: vec![] });
            installed_voice_models(&mut view, cx);
            view
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("voice-confirm");
        });
        click_setup_control(visual, "Skip this step");
        assert_setup_focus(visual, "setup-keep-working");
        setup.read_with(visual, |view, _| {
            assert_eq!(
                view.discard
                    .as_ref()
                    .and_then(|confirm| confirm.opener.as_ref()),
                Some(&view.continue_focus)
            );
        });
        visual.simulate_keystrokes("escape");
        assert_setup_focus(visual, "setup-continue");
        setup.read_with(visual, |view, _| {
            assert!(view.discard.is_none());
            assert!(view.passage_clip.is_some());
        });
        visual.simulate_keystrokes("enter");
        assert_setup_focus(visual, "setup-keep-working");
    }

    #[gpui::test]
    fn r18_all_steps_includes_ready_and_a_finished_assistants_overview(cx: &mut TestAppContext) {
        for finished in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            if finished {
                state.update(cx, |state, cx| {
                    let mut config = state.config().clone();
                    config.setup.completed_steps.push(ASSISTANT_DONE.into());
                    state.set_config(config, cx);
                });
            }
            cx.update(gpui::init);
            let (_, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::Models;
                view
            });
            visual.simulate_resize(gpui::size(640_u32.into(), 600_u32.into()));
            click_setup_control(visual, "All steps");
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let entries = tree.assert_menu("Setup steps");
            assert_eq!(entries.last().map(String::as_str), Some("Ready"));
            assert_eq!(
                entries.first().is_some_and(|label| label == "Overview"),
                finished
            );
        }
    }

    #[gpui::test]
    fn discard_from_all_steps_returns_to_navigation_at_either_width(cx: &mut TestAppContext) {
        let (_dir, setup, visual) = voice_with_reading(cx);
        visual.simulate_resize(gpui::size(px(640.), px(600.)));
        for return_wide in [false, true] {
            click_setup_control(visual, "All steps");
            redraw(visual);
            visual.simulate_keystrokes("down enter");
            assert_setup_focus(visual, "setup-keep-working");
            if return_wide {
                visual.simulate_resize(gpui::size(px(832.), px(600.)));
                redraw(visual);
            }
            visual.simulate_keystrokes("escape");
            assert_setup_focus(
                visual,
                if return_wide {
                    "setup-steps"
                } else {
                    "setup-all-steps"
                },
            );
            setup.read_with(visual, |view, _| {
                assert!(view.discard.is_none());
                assert!(view.passage_clip.is_some());
            });
        }
        visual.simulate_keystrokes("home enter");
        assert_setup_focus(visual, "setup-keep-working");
        visual.simulate_resize(gpui::size(px(640.), px(600.)));
        redraw(visual);
        visual.simulate_keystrokes("escape");
        assert_setup_focus(visual, "setup-all-steps");
    }

    #[gpui::test]
    fn discard_from_the_model_link_restores_it_or_the_heading(cx: &mut TestAppContext) {
        let (_dir, setup, visual) = voice_with_reading(cx);
        visual.simulate_resize(gpui::size(px(832.), px(1050.)));
        click_setup_control(visual, "Go to the language step");
        assert_setup_focus(visual, "setup-keep-working");
        visual.simulate_keystrokes("escape");
        assert_setup_focus(visual, "setup-go-models");

        click_setup_control(visual, "Go to the language step");
        assert_setup_focus(visual, "setup-keep-working");
        setup.update(visual, |view, cx| {
            installed_voice_models(view, cx);
            cx.notify();
        });
        redraw(visual);
        visual.simulate_keystrokes("escape");
        assert_setup_focus(visual, "setup-step-title");
        assert!(setup.read_with(visual, |view, _| view.passage_clip.is_some()));

        setup.update(visual, |view, cx| {
            view.state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.clear_for_tests(cx));
            cx.notify();
        });
        click_setup_control(visual, "Go to the language step");
        assert_setup_focus(visual, "setup-keep-working");
        click_setup_control(visual, "Discard and leave");
        visual.run_until_parked();
        redraw(visual);
        assert_setup_focus(visual, "setup-step-title");
        assert_eq!(setup.read_with(visual, |view, _| view.step), Step::Models);
    }

    #[gpui::test]
    fn keep_working_focuses_advance_when_the_contextual_action_finishes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
            view.step = Step::Voice;
            view.passage_clip = Some(synthetic_reading());
            view.reading_feedback = Some(ReadingFeedback::Ready { warnings: vec![] });
            installed_voice_models(&mut view, cx);
            view
        });
        redraw(visual);
        visual.update(|window, cx| setup.read(cx).step_action_focus.clone().focus(window, cx));
        assert_setup_focus(visual, "voice-confirm");
        visual.simulate_keystrokes("escape");
        assert_setup_focus(visual, "setup-keep-working");
        setup.update(visual, |view, cx| {
            view.discard_recordings(cx);
            view.voice_outcome = Some(VoiceOutcome::CompletedBeforeCancel);
            cx.notify();
        });
        redraw(visual);
        visual.simulate_keystrokes("escape");
        assert_setup_focus(visual, "setup-continue");
    }

    #[gpui::test]
    fn back_keeps_its_focus_until_the_destination_has_no_back_button(cx: &mut TestAppContext) {
        let (_dir, setup, visual) = voice_with_reading(cx);
        click_setup_control(visual, "Back");
        assert_setup_focus(visual, "setup-keep-working");
        visual.simulate_keystrokes("escape");
        assert_setup_focus(visual, "setup-back");
        visual.simulate_keystrokes("enter");
        click_setup_control(visual, "Discard and leave");
        visual.run_until_parked();
        assert_setup_focus(visual, "setup-back");
        visual.simulate_keystrokes("enter");
        assert_setup_focus(visual, "setup-back");
        visual.simulate_keystrokes("enter");
        assert_setup_focus(visual, "setup-step-title");
        assert_eq!(setup.read_with(visual, |view, _| view.step), Step::Welcome);
    }

    #[gpui::test]
    fn setup_static_rows_never_gain_a_wait_clock(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Ready;
            view.helper = Some(Ok(HelperRoute::Running));
            view.permissions = Some(Ok(serde_json::json!({
                "microphone": "not_determined", "system_audio": "not_determined"
            })));
            view.accessibility_trusted = false;
            view.notification_authorization = Some(NotificationAuthorization::NotDetermined);
            view
        });
        visual.simulate_resize(gpui::size(px(1200.), px(1250.)));
        for step in [Step::Ready, Step::Permissions] {
            setup.update(visual, |view, cx| {
                view.step = step;
                cx.notify();
            });
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                if step == Step::Ready {
                    tree.find("setup-ready-models");
                    tree.find("setup-overview-audio_check");
                } else {
                    assert_eq!(
                        tree.read(tree.find("setup-microphone-state")).1,
                        "Not asked yet"
                    );
                    assert_eq!(
                        tree.read(tree.find("setup-notifications-state")).1,
                        "Not asked yet"
                    );
                    assert_eq!(
                        tree.read(tree.find("setup-accessibility-state")).1,
                        "Not asked yet"
                    );
                }
            });
            visual.executor().advance_clock(Duration::from_secs(31));
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("pending-elapsed").is_empty());
                assert!(tree.all("pending-help").is_empty());
            });
        }
    }

    #[gpui::test]
    fn recording_access_explains_each_prompt_and_saves_answered_audio(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeNotifier;
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let notifier = Arc::new(FakeNotifier::default());
        *notifier.authorization.lock().unwrap() = NotificationAuthorization::NotDetermined;
        *notifier.authorization_answer.lock().unwrap() = Some(NotificationAuthorization::Denied);
        cx.update(gpui::init);
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Permissions;
            view.helper = Some(Ok(HelperRoute::Running));
            view.permissions = Some(Ok(serde_json::json!({
                "microphone": "not_determined", "system_audio": "not_determined"
            })));
            view.accessibility_trusted = false;
            view.notifier = notifier.clone();
            view.notification_authorization = Some(NotificationAuthorization::NotDetermined);
            view
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-agent-heading")),
                ("Heading", "BroScribe Agent")
            );
            assert_eq!(
                tree.read(tree.find("setup-microphone-purpose")),
                (
                    "Label",
                    RecordingPermission::Microphone.purpose_in(Locale::EnUs)
                )
            );
            assert_eq!(
                tree.read(tree.find("setup-continue")),
                ("Button", "Allow microphone…")
            );
            assert!(tree.all("setup-system_audio-purpose").is_empty());
            assert!(tree.all("setup-refresh-permissions").is_empty());
            assert_eq!(notifier.authorization_requests.load(Ordering::SeqCst), 0);
            assert!(!Step::Permissions.completed(state.read(cx).config()));
        });
        setup.update(visual, |this, cx| {
            this.permissions = Some(Ok(
                serde_json::json!({"microphone": "granted", "system_audio": "not_determined"}),
            ));
            assert_eq!(
                this.next_permission(cx),
                Some(RecordingPermission::SystemAudio)
            );
            cx.notify();
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-system_audio-purpose")),
                (
                    "Label",
                    RecordingPermission::SystemAudio.purpose_in(Locale::EnUs)
                )
            );
            assert_eq!(
                tree.read(tree.find("setup-continue")),
                ("Button", "Allow system audio…")
            );
            tree.find("mic-check");
        });
        visual.update(|window, cx| {
            setup.update(cx, |this, cx| {
                this.permissions = Some(Ok(
                    serde_json::json!({"microphone": "granted", "system_audio": "denied"}),
                ));
                assert_eq!(
                    this.next_permission(cx),
                    Some(RecordingPermission::Notifications)
                );
                this.activate_primary(window, cx);
                assert!(this.permission_request_pending);
            })
        });
        visual.run_until_parked();
        assert_eq!(notifier.authorization_requests.load(Ordering::SeqCst), 1);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("setup-notifications-off");
            tree.find("setup-accessibility-note");
            setup.update(cx, |this, cx| {
                assert_eq!(
                    this.next_permission(cx),
                    Some(RecordingPermission::MeetingNames)
                );
                this.accessibility_answered = true;
                cx.notify();
            });
        });
        click_setup_control(visual, "Continue");
        visual.run_until_parked();
        assert_setup_focus(visual, "voice-record");
        visual.update(|window, cx| {
            assert_eq!(setup.read(cx).step, Step::Voice);
            assert!(Step::Permissions.completed(state.read(cx).config()));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-position")),
                ("Status", "Step 3 of 4 · Your voice")
            );
        });
        setup.update(visual, |this, cx| {
            this.passage = Some(Ok(synthetic_passage()));
            installed_voice_models(this, cx);
            cx.notify();
        });
        visual.simulate_keystrokes("enter");
        visual.update(|window, cx| {
            assert_eq!(setup.read(cx).step, Step::Voice);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("voice-name-error")),
                ("Alert", "Enter your name to save your voice.")
            );
        });
        assert_setup_focus(visual, "voice-record");
        visual.update(|window, cx| {
            setup.update(cx, |this, cx| {
                this.activate_back(window, cx);
                assert_eq!(this.step, Step::Permissions);
                assert!(this.back_focus.is_focused(window));
            })
        });
    }

    #[gpui::test]
    fn recording_access_uses_shared_agent_states_and_the_install_advisory(cx: &mut TestAppContext) {
        use crate::daemon::DaemonClient;
        use broscribe_platform::AgentServiceStatus;
        use broscribe_platform::fakes::{FakeAutostart, FakeSystemSettings};

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let daemon = cx.update(|cx| {
            DaemonClient::detached(
                crate::test_support::FakeTransport::unreachable("unreachable", "synthetic agent"),
                cx,
            )
        });
        let service = Arc::new(FakeAutostart::default());
        let agent = cx.new(|cx| {
            crate::launch::AgentStarter::with_autostart(
                state.clone(),
                daemon.clone(),
                Some(service.clone()),
                cx,
            )
        });
        state.update(cx, |state, cx| {
            state.attach_daemon(daemon.clone(), cx);
            state.attach_agent_starter(&agent);
        });
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Permissions;
            view.system_settings = Arc::new(FakeSystemSettings {
                host: HostPlatform::MacOs,
                supported: [SettingsPane::LoginItems].into(),
                opened: Default::default(),
                notifications_permission: None,
            });
            view
        });
        for (observed, words, action) in [
            (
                AgentServiceStatus::NotInstalled,
                "Not installed",
                "Install and start",
            ),
            (AgentServiceStatus::Stopped, "Stopped", "Start"),
            (
                AgentServiceStatus::NeedsApproval,
                "Waiting for your approval in Login Items",
                "Open Login Items",
            ),
        ] {
            *service.agent_status.lock().unwrap() = Some(observed);
            agent.update(visual, |agent, cx| agent.refresh_service(cx));
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("setup-agent-status")).1, words);
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "Button" && node.name == action)
                );
                assert!(!setup.read(cx).recording_access_can_continue(cx));
            });
        }
        visual.update(|window, cx| {
            daemon.update(cx, |agent, cx| {
                agent.incompatible_agent = Some(Some(1));
                cx.notify();
            });
            setup.update(cx, |this, cx| {
                this.agent_location_advisory = true;
                cx.notify();
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("setup-agent-status"))
                    .1
                    .contains("incompatible")
            );
            tree.find("setup-agent-details");
            tree.find("setup-agent-location");
            assert_eq!(
                tree.read(tree.find("setup-install-helper")),
                ("Button", "Reinstall")
            );
        });
        visual.update(|window, cx| {
            daemon.update(cx, |agent, cx| {
                agent.connected = true;
                agent.incompatible_agent = None;
                cx.notify();
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-agent-status")),
                ("Status", "Running")
            );
        });
    }

    #[gpui::test]
    fn unsupported_audio_and_pinned_microphone_are_named_by_host(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeSystemSettings;
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Permissions;
            view.helper = Some(Ok(HelperRoute::Running));
            view.permissions = Some(Ok(serde_json::json!({
                "microphone": "unsupported", "system_audio": "unsupported"
            })));
            view.notification_authorization = Some(NotificationAuthorization::Unsupported);
            view.accessibility_trusted = true;
            view.recording_devices = Some(Ok(super::super::settings::parse_input_devices(
                &serde_json::json!({
                    "devices": [
                        {"id": "built-in", "name": "Acorn microphone", "is_default": true},
                        {"id": "usb", "name": "Clover microphone", "is_default": false},
                    ]
                }),
            )));
            view
        });
        let select = |pin, state: &mut AppState, cx: &mut Context<AppState>| {
            let mut config = state.config().clone();
            config.audio.pinned_mic = pin;
            state.set_config(config, cx);
        };
        for (host, platform) in [
            (HostPlatform::Windows, "Windows"),
            (HostPlatform::Linux, "Linux"),
        ] {
            setup.update(visual, |this, cx| {
                this.system_settings = Arc::new(FakeSystemSettings {
                    host,
                    supported: Default::default(),
                    opened: Default::default(),
                    notifications_permission: None,
                });
                state.update(cx, |s, cx| select(Some("usb".into()), s, cx));
                assert!(this.recording_access_can_continue(cx));
                // The pinned input is still listed, but the agent opened the
                // default. Loading the list must not relabel or hide that test.
                let pending_devices = this.recording_devices.take();
                this.mic_check = MicCheck {
                    audio: this.state.read(cx).config().audio.clone(),
                    peaks: vec![-42., -6.],
                    ..Default::default()
                };
                this.captured(
                    CapturePurpose::MicCheck,
                    Clip {
                        samples: vec![0.5],
                        sample_rate: 16_000,
                        clipped: 0,
                    },
                    SampleInput {
                        name: Some("Acorn microphone".into()),
                        channel: InputChannel::Unavailable {
                            requested: 3.try_into().unwrap(),
                            available: 2,
                        },
                        ..Default::default()
                    },
                    cx,
                );
                this.recording_devices = pending_devices;
                cx.notify();
            });
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.read(tree.find("setup-audio-not-needed")).1.starts_with(platform));
                tree.find("mic-check");
                assert_eq!(tree.read(tree.find("mic-check-device")).1, "Last test · System default (Acorn microphone)");
                assert!(tree.read(tree.find("setup-channel-used")).1.contains("Channel 3 unavailable"));
                assert!(tree.read(tree.find("mic-check-channel-peaks")).1.contains("Channel 2 (−6 dBFS)"));
                assert_eq!(tree.read(tree.find("setup-notifications-state")), ("Status", "No permission needed"));
                assert_eq!(tree.read(tree.find("setup-recording-microphone")), ("Label", "Microphone: Clover microphone (chosen in Settings)"));
                assert!(tree.all("setup-open-microphone-settings").is_empty());
                let devices = setup.read(cx).recording_devices.as_ref().unwrap().as_ref().unwrap();
                assert_eq!(active_microphone_in(Locale::EnUs, devices, Some("unplugged")),
                    "Microphone: Acorn microphone (system default). The microphone chosen in Settings is unavailable.");
            });
            state.update(visual, |s, cx| select(None, s, cx));
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("mic-check-result").is_empty());
                assert!(tree.all("mic-check-channel-peaks").is_empty());
            });
        }
        // Switch away mid-test, let the old test finish, then switch back.
        setup.update(visual, |this, _| {
            let capture = ActiveCapture::new(1, CapturePurpose::MicCheck, None, None);
            capture.shared.push(&MicChunk::new(vec![0.5; 320], 16_000));
            this.capture = Some(capture);
        });
        state.update(visual, |s, cx| select(Some("usb".into()), s, cx));
        setup.update(visual, |this, cx| this.stop_capture(cx));
        state.update(visual, |s, cx| select(None, s, cx));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("mic-check-result").is_empty());
        });
    }

    #[gpui::test]
    fn model_disclosure_download_states_and_capture_gate_use_registry_rows(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            let profile = state.read(cx).config().profile.clone();
            let list = parse_models_list(&serde_json::json!({
                "models": [
                    {"id": profile.asr, "display_name": "Acorn Speech", "roles": ["asr"], "state": "missing", "license_verified": true, "bytes": 570000000},
                    {"id": profile.vad, "display_name": "Acorn Detection", "roles": ["vad"], "state": "installed", "bytes": 2000000},
                    {"id": profile.speaker_embedding, "display_name": "Acorn Voices", "roles": ["speaker_embedding"], "state": "installed", "bytes": 97000000},
                ],
                "profiles": [{"id": "acorn", "asr": profile.asr, "active": true, "languages": ["en"]}],
                "profile_models": [profile.asr, profile.vad, profile.speaker_embedding],
            }));
            state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            view.machine = Some(MachineInfo { memory: 7_000_000_000, free_disk: Some(420_000_000) });
            view
        });
        let asr = state.read_with(visual, |state, _| state.config().profile.asr.clone());
        let row_id = format!("setup-model-{asr}");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("setup-profile-choices")), ("RadioGroup", "Speech model"));
            assert!(tree.nodes.iter().any(|node| node.role == "RadioButton" && node.name.starts_with("Acorn Speech")));
            assert_eq!(tree.read(tree.find("setup-continue")), ("Button", "Download and continue"));
            assert_eq!(tree.read(tree.find("setup-sample-unavailable")).1,
                "Available once the speech model is downloaded.");
            assert!(tree.read(tree.find("setup-download-space")).1.contains("420 MB"));
            assert!(tree.all(&row_id).is_empty());
            assert!(!setup.read(cx).primary_enabled(cx));
            assert!(setup.read(cx).models_ready(CapturePurpose::Passage, cx));
            assert!(!setup.read(cx).models_ready(CapturePurpose::TryIt, cx));
        });
        setup.update(visual, |this, cx| {
            this.models_expanded = true;
            let profile = this.state.read(cx).config().profile.clone();
            this.download(cx).clone().update(cx, |downloads, cx| {
                downloads.set_running_speech_profile_for_test(&profile, 55, 669_000_000, cx);
                let download = downloads.activity_download().unwrap();
                let activity = download.item(Locale::EnUs);
                assert_eq!(activity.progress.fraction, Some(0.55));
                for locale in Locale::ALL {
                    let row = download.item(locale);
                    assert!(
                        row.label
                            .contains(i18n::t_in(locale, Key::ActivityDownloadSpeech))
                    );
                    assert!(
                        row.progress
                            .words
                            .contains(&crate::ui::format::percent_in(locale, 55))
                    );
                }
                assert_eq!(
                    activity.actions[0].verb,
                    broscribe_core::activity::ActivityVerb::Cancel
                );
            });
            cx.notify();
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-download")),
                ("ProgressIndicator", "Speech model download")
            );
            assert!(
                tree.read(tree.find("setup-download-state"))
                    .1
                    .ends_with("55%")
            );
            assert_eq!(tree.all("setup-download").len(), 1);
            assert_eq!(
                tree.read(tree.find(&row_id)).1,
                "Transcription · Acorn Speech · 570 MB · Not downloaded"
            );
            assert_eq!(
                tree.read(tree.find("setup-continue")),
                ("Button", "Continue")
            );
        });
        for (status, expected) in [
            (
                DownloadStatus::Cancelled,
                "Download canceled. Models already downloaded stay installed.",
            ),
            (
                DownloadStatus::Failed(DownloadFailure::new(
                    Some("Acorn Speech"),
                    CliError::answered("synthetic", "Network unavailable."),
                )),
                "Couldn't download Acorn Speech. Network unavailable. Check your connection, then try again.",
            ),
        ] {
            // Draw the terminal result before allowing the synthetic registry reload.
            visual.update(|window, cx| {
                setup.update(cx, |this, cx| {
                    this.download(cx)
                        .clone()
                        .update(cx, |downloads, cx| downloads.set_status(status, cx));
                    cx.notify();
                });
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("setup-download").is_empty());
                assert_eq!(tree.read(tree.find("setup-download-state")).1, expected);
            });
        }
        // The download can outlive a language change. A literal registry
        // name that looks like the fallback is still the model's real name.
        let error = Err(CliError::answered("io", "/synthetic/private/download"));
        for name in [None, Some("Unnamed model")] {
            let PullState::Failed(failure) = PullState::finished(name, &error) else {
                panic!("expected failed download");
            };
            for locale in Locale::ALL {
                let text = failure.words_in(locale);
                assert!(
                    text.contains(
                        name.unwrap_or_else(|| i18n::t_in(locale, Key::SetupUnnamedModel))
                    )
                );
                assert!(!text.contains("private"));
            }
        }
        assert_eq!(download_percent(200, 800, 50, 1000), 60);
    }

    #[gpui::test]
    fn selected_profile_download_keeps_running_after_setup_closes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), |req, _| {
            if req.full_joined().contains("models list") {
                return Ok(serde_json::json!({
                    "active_speech_profile": { "speech_profile_fingerprint": Config::default().profile.speech_profile_fingerprint() },
                    "models": [{"id": "test-speech", "display_name": "Acorn", "state": "installed",
                        "license_verified": true, "bytes": 1_000_000}],
                    "profile_models": ["test-speech"],
                }));
            }
            Ok(serde_json::json!({}))
        });
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(gpui::init);
        let main = cx.add_window(|window, cx| {
            crate::ui::MainWindow::new(state.clone(), fake_deps(), window, cx)
        });
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        window
            .update(cx, |setup, window, cx| {
                setup.step = Step::Models;
                let list = parse_models_list(&serde_json::json!({
                    "models": [{"id": "test-speech", "display_name": "Acorn", "state": "missing",
                        "license_verified": true, "bytes": 1_000_000}],
                    "profile_models": ["test-speech"],
                }));
                state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
                assert!(setup.download_profile(cx));
                assert!(setup.download(cx).read(cx).running());
                assert!(!Step::Models.completed(state.read(cx).config()));
                setup.close(cx);
                window.remove_window();
            })
            .unwrap();
        cx.update_window(main.into(), |_, window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activity, 1 in progress")
            );
            let jobs = state.read(cx).activity().read(cx).items();
            assert_eq!(jobs[0].label, "Downloading speech models");
            assert_eq!(jobs[0].progress.words, "0% downloaded");
            assert_eq!(
                jobs[0].actions[0].verb,
                broscribe_core::activity::ActivityVerb::Cancel
            );
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(
            Config::load(&data_dir).unwrap().setup.completed_steps,
            ["models"]
        );
        state.read_with(cx, |state, cx| {
            assert_eq!(
                state.model_downloads().read(cx).status,
                DownloadStatus::Done(1_000_000)
            );
        });
    }

    #[test]
    fn permission_states_read_as_words_and_only_answered_audio_can_complete() {
        for (state, words, answered) in [
            (Some("granted"), "Allowed", true),
            (Some("unsupported"), "No permission needed", true),
            (Some("denied"), "Denied", true),
            (Some("restricted"), "Restricted by the system", true),
            (Some("not_determined"), "Not asked yet", false),
            (Some("unrecognised"), "Unknown", false),
            (None, "Unknown", false),
        ] {
            assert_eq!(permission_words_in(Locale::EnUs, state), words);
            assert_eq!(audio_permission_answered(state), answered);
        }
    }

    #[gpui::test]
    fn windows_setup_explains_the_tray_and_opens_taskbar_settings(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeSystemSettings;

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let settings = Arc::new(FakeSystemSettings {
            host: HostPlatform::Windows,
            supported: [SettingsPane::Taskbar].into(),
            opened: Default::default(),
            notifications_permission: None,
        });
        let (_, visual) = cx.add_window_view(|window, cx| {
            let mut assistant = SetupAssistant::new(state, fake_deps(), window, cx);
            assistant.step = Step::Ready;
            assistant.system_settings = settings.clone();
            assistant
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-tray-tip")),
                ("Note", crate::ui::TRAY_TIP)
            );
            assert_eq!(
                tree.read(tree.find("setup-open-taskbar-settings")),
                ("Button", "Open taskbar settings")
            );
        });
        click_setup_control(visual, "Open taskbar settings");
        assert_eq!(*settings.opened.lock().unwrap(), [SettingsPane::Taskbar]);
    }

    #[gpui::test]
    fn denied_microphone_renders_and_opens_only_the_hosts_supported_pane(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeSystemSettings;

        for (host, expected) in [
            (HostPlatform::MacOs, Some("Open System Settings")),
            (HostPlatform::Windows, Some("Open Windows Settings")),
            (HostPlatform::Linux, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            cx.update(gpui::init);
            let settings = Arc::new(FakeSystemSettings {
                host,
                supported: expected
                    .map(|_| SettingsPane::Microphone)
                    .into_iter()
                    .collect(),
                opened: Default::default(),
                notifications_permission: None,
            });
            let (view, visual) = cx.add_window_view(|window, cx| {
                let mut assistant = SetupAssistant::new(state, fake_deps(), window, cx);
                assistant.step = Step::Permissions;
                assistant.system_settings = settings.clone();
                assistant.helper = Some(Ok(HelperRoute::Running));
                assistant.permissions = Some(Ok(
                    serde_json::json!({ "microphone": "denied", "system_audio": "denied" }),
                ));
                assistant
            });
            let id = "setup-open-microphone-settings";
            let position =
                visual.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert!(tree.all("mic-check").is_empty());
                    assert_eq!(
                        tree.read(tree.find("setup-microphone-denied")),
                        ("Status", "Denied")
                    );
                    assert_eq!(
                        tree.read(tree.find("setup-microphone-denied-help")),
                        ("Label", microphone_instructions(Locale::EnUs, host))
                    );
                    assert!(tree.nodes.iter().all(|node| node.element_id.as_deref()
                        != Some("setup-open-system_audio-settings")));
                    match expected {
                        Some(label) => {
                            assert_eq!(tree.read(tree.find(id)), ("Button", label));
                            gpui::base::test_support::snapshots(window)
                                .iter()
                                .find(|node| {
                                    node.role() == Some(Role::Button) && node.label() == Some(label)
                                })
                                .map(|node| node.bounds().center())
                        }
                        None => {
                            assert!(
                                tree.nodes
                                    .iter()
                                    .all(|node| node.element_id.as_deref() != Some(id))
                            );
                            None
                        }
                    }
                });
            if expected.is_some() {
                visual.simulate_click(
                    position.expect("painted settings button"),
                    Default::default(),
                );
            }
            assert_eq!(
                *settings.opened.lock().unwrap(),
                expected
                    .map(|_| SettingsPane::Microphone)
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            view.update(visual, |view, cx| {
                view.permissions = Some(Ok(
                    serde_json::json!({ "microphone": "granted", "system_audio": "unsupported" }),
                ));
                cx.notify();
            });
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.nodes
                        .iter()
                        .all(|node| node.element_id.as_deref() != Some(id))
                );
            });
        }
    }

    #[test]
    fn microphone_instructions_follow_the_native_platform() {
        assert_eq!(
            microphone_instructions(Locale::EnUs, HostPlatform::MacOs),
            "Allow BroScribe Agent in System Settings › Privacy & Security › Microphone, then try again."
        );
        assert_eq!(
            microphone_instructions(Locale::EnUs, HostPlatform::Windows),
            "Check that Let desktop apps access your microphone is on in Settings › Privacy & security › Microphone, then try again."
        );
        assert_eq!(
            microphone_instructions(Locale::EnUs, HostPlatform::Linux),
            "Check that the microphone isn't muted in your sound settings, then try again."
        );
        assert!(
            system_audio_instructions(Locale::EnUs, HostPlatform::MacOs)
                .contains("Screen & System Audio Recording")
        );
        assert!(
            system_audio_instructions(Locale::EnUs, HostPlatform::Windows)
                .contains("output device")
        );
        assert!(system_audio_instructions(Locale::EnUs, HostPlatform::Linux).contains("monitor"));
    }

    #[test]
    fn localized_setup_failures_omit_private_paths_and_keep_recovery() {
        let cache_dir = Path::new("/synthetic/cache");
        for locale in [Locale::PtBr, Locale::FrFr] {
            let invalid = serde_json::json!({"path": "/synthetic/private/sample.wav"});
            let failure = helper_clip(invalid, cache_dir).unwrap_err().text_in(locale);
            assert_eq!(failure, i18n::t_in(locale, Key::FeedbackAgentSampleInvalid));
            assert!(!failure.contains("private"));

            let cause =
                SetupCause::Command(CliError::answered("io", "/synthetic/private/clip.wav"));
            let lines = reading_feedback_lines(locale, &ReadingFeedback::Failed(cause));
            assert_eq!(lines.len(), 1);
            let (failed, line) = &lines[0];
            assert!(*failed);
            assert!(line.contains(i18n::t_in(locale, Key::FeedbackCauseFile)));
            assert!(line.contains(i18n::t_in(locale, Key::FeedbackAgentStartReading)));
            assert!(!line.contains("private"));
            for host in [
                HostPlatform::MacOs,
                HostPlatform::Windows,
                HostPlatform::Linux,
            ] {
                assert_ne!(
                    microphone_instructions(locale, host),
                    microphone_instructions(Locale::EnUs, host)
                );
                assert_ne!(
                    system_audio_instructions(locale, host),
                    system_audio_instructions(Locale::EnUs, host)
                );
            }
        }
    }

    #[test]
    fn a_failed_helper_call_is_logged_by_its_method_and_code() {
        let dir = tempfile::tempdir().unwrap();
        let (log, _guard) = crate::test_support::LogCapture::start();
        let call = Call::KickQueue;
        let method = call.method();
        assert!(call.is_mutating());
        let error = helper_call(dir.path(), call, Duration::from_millis(500)).unwrap_err();
        for locale in Locale::ALL {
            assert_eq!(
                error.text_in(locale),
                i18n::t_in(locale, Key::AgentStatusStopped)
            );
        }
        let text = log.text();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(
            text.contains("agent request failed")
                && text.contains("method=")
                && text.contains(method)
                && text.contains("code=daemon_unavailable"),
            "{text}"
        );
        let data = dir.path().to_string_lossy().into_owned();
        for raw in [data.as_str(), "os error", "Daemon not reached"] {
            assert!(!text.contains(raw), "{raw} logged: {text}");
        }
    }

    #[test]
    fn resume_and_first_run() {
        let mut config = Config::default();
        assert_eq!(resume_step(&config), Step::Welcome);
        assert!(should_show_first_run(&config));
        assert_eq!(
            Step::DISPLAYED.map(Step::id),
            [
                "models",
                "permissions",
                "voice",
                "try",
                "audio_check",
                "summaries",
                "meeting_apps",
                "storage",
            ]
        );
        assert_eq!(Step::Welcome.next(), Step::Models);
        assert_eq!(Step::Models.next(), Step::Permissions);
        assert_eq!(Step::Permissions.next(), Step::Voice);
        assert_eq!(Step::Voice.next(), Step::TryIt);
        assert_eq!(Step::TryIt.next(), Step::Ready);
        assert_eq!(Step::AudioCheck.next(), Step::Summaries);
        assert_eq!(Step::Summaries.next(), Step::MeetingApps);
        assert_eq!(Step::MeetingApps.next(), Step::Ready);
        config.setup.completed_steps.push("languages".into());
        assert_eq!(resume_step(&config), Step::Models);
        config.setup.defer_assistant = true;
        assert!(!should_show_first_run(&config));
        let sequence = Step::DISPLAYED
            .into_iter()
            .take_while(|step| *step != Step::Storage);
        for (i, step) in sequence.enumerate() {
            assert_eq!(resume_step(&config), step);
            config.setup.completed_steps.push(step.id().into());
            if i + 1 == ESSENTIAL_SETUP_COUNT {
                assert_eq!(resume_step(&config), Step::AudioCheck);
            }
        }
        assert_eq!(resume_step(&config), Step::Overview);
        config.setup.completed_steps.retain(|id| id == "languages");
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        assert_eq!(resume_step(&config), Step::Overview);
        // Steps Setup no longer has: their saved IDs lead to a live step.
        config.setup.completed_steps = ["words", "calendars", "agents", "existing"]
            .map(String::from)
            .into();
        assert_eq!(resume_step(&config), Step::Models);
        config.setup.completed_steps.push("languages".into());
        config.setup.completed_steps.push("models".into());
        assert_eq!(resume_step(&config), Step::Permissions);
    }

    #[test]
    fn meeting_apps_step_reads_the_cli() {
        // Daemon-down answer (names and policies) and daemon answer (ids only).
        let apps = parse_meeting_apps(&serde_json::json!({"running": false, "apps": [
            {"app_id": "synthetic-meet", "name": "Synthetic Meet", "policy": "ask"},
            {"app_id": "other", "state": "idle"},
            {"app_id": "bad", "policy": "sometimes"}
        ]}));
        assert_eq!(apps[0].policy.as_deref(), Some("ask"));
        assert_eq!(
            (apps[1].name.as_str(), apps[1].policy.as_deref()),
            ("other", None)
        );
        assert_eq!(apps[2].policy, None);
        // Detection off: the rule list stays, with an "off" note instead of
        // "no supported app".
        let off = serde_json::json!({"enabled": false, "apps": [
            {"app_id": "synthetic-meet", "name": "Synthetic Meet", "policy": "auto"}
        ]});
        assert!(detection_off(&off));
        assert!(!detection_off(
            &serde_json::json!({"running": false, "apps": []})
        ));
        let off_apps = parse_meeting_apps(&off);
        assert_eq!(off_apps.len(), 1);
        for apps in [&off_apps[..], &[]] {
            let notice = meeting_apps_notice_in(Locale::EnUs, apps, true).unwrap();
            assert!(notice.contains("detection is off"), "{notice}");
        }
        assert_eq!(
            meeting_apps_notice_in(Locale::EnUs, &[], false),
            Some("No supported meeting app is configured.")
        );
        assert_eq!(meeting_apps_notice_in(Locale::EnUs, &off_apps, false), None);
        let a: Vec<String> = detect_policy_args("synthetic-meet", "off")
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(a, ["detect", "policy", "synthetic-meet", "off"]);
    }

    /// Summaries enables a provider inline: the registry consent text first,
    /// then the canonical `enable --accept`, with AppState's config and the
    /// provider status reloaded, while the assistant keeps its route, step
    /// and typed input. Back still works, and leaving the step drops an
    /// API-key draft and an open consent question.
    #[gpui::test]
    fn summaries_enable_a_provider_inline_after_consent(cx: &mut TestAppContext) {
        use std::cell::Cell;
        use std::rc::Rc;

        use crate::views::providers::tests::{
            AGENT, agent_consented, args_log, providers_state, stage_enabled_agent,
        };

        let dir = tempfile::tempdir().unwrap();
        stage_enabled_agent(dir.path());
        let state = providers_state(cx, dir.path());
        crate::test_support::open_meetings(&state, cx);
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        let assistant = window.root(cx).unwrap();
        let closed = Rc::new(Cell::new(false));
        let _closed_sub = cx.update(|cx| {
            let closed = closed.clone();
            cx.subscribe(&assistant, move |_, _: &SetupEvent, _| closed.set(true))
        });
        window
            .update(cx, |this, window, cx| {
                this.name
                    .update(cx, |input, cx| input.set_value("Ana", window, cx));
                this.go_to(Step::Summaries, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let providers = window
            .update(cx, |this, _, _| this.providers.clone())
            .unwrap();
        providers.read_with(cx, |p, _| {
            assert_eq!(p.scope(), ProviderScope::Llm);
            let rows: Vec<_> = p
                .rows()
                .map(|r| (r.id.as_str(), r.name.as_str(), r.status.as_deref()))
                .collect();
            assert_eq!(
                rows,
                [
                    (AGENT, "Synthetic Agent", Some("not_found")),
                    ("remote", "remote", None)
                ]
            );
        });
        // Without the human accepting the consent text nothing is enabled.
        providers.update(cx, |p, cx| p.accept_consent(AGENT.into(), cx));
        cx.run_until_parked();
        assert!(!args_log(dir.path()).contains("providers enable"));
        assert!(!agent_consented(&state, cx));
        let listings = |log: &str| {
            log.lines()
                .filter(|l| l.ends_with("providers list"))
                .count()
        };
        let listed_before = listings(&args_log(dir.path()));
        providers.update(cx, |p, cx| {
            p.request_consent(AGENT.into(), cx);
            p.accept_consent(AGENT.into(), cx);
        });
        cx.run_until_parked();
        let log = args_log(dir.path());
        assert_eq!(
            log.matches(&format!("--json providers enable {AGENT} --accept "))
                .count(),
            1,
            "{log}"
        );
        assert!(
            agent_consented(&state, cx),
            "AppState took in the new config"
        );
        assert_eq!(listings(&log), listed_before + 1, "status relisted");
        providers.read_with(cx, |p, _| {
            assert_eq!(
                p.result(AGENT, crate::views::providers::ProviderControl::Consent),
                Some(Ok("Enabled.".to_owned()))
            );
        });
        // Still the same assistant, step, input and route.
        assert!(!closed.get());
        assert!(state.read_with(cx, |s, _| *s.route() == Route::Meetings));
        window
            .update(cx, |this, window, cx| {
                assert_eq!(this.step(), Step::Summaries);
                assert_eq!(this.name.read(cx).value().to_string(), "Ana");
                this.providers.update(cx, |p, cx| {
                    p.type_api_key("remote", "sk-synthetic", window, cx);
                    p.request_consent("remote".into(), cx);
                });
                // Back.
                if let Some(prev) = this.step.prev() {
                    this.go_to(prev, cx);
                }
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.step(), Step::AudioCheck);
                assert_eq!(this.providers.read(cx).open_drafts(), (None, None));
            })
            .unwrap();
        assert!(!closed.get());
        assert!(!args_log(dir.path()).contains("set-key"));
    }

    /// The Voice step refuses, before anything runs, a typed name the
    /// library refuses: more than one line, control or bidirectional
    /// characters, or more than 200 characters. An empty name still leaves
    /// Me's name alone, and a valid one is kept trimmed.
    #[test]
    fn me_fields_refuse_a_name_the_library_refuses() {
        for bad in [
            "Synthetic\nMe",
            "Synthetic\u{0007}Me",
            "Synthetic \u{202E}eM",
            "Synthetic \u{2066}Me\u{2069}",
        ] {
            let err = me_fields(Locale::EnUs, bad, "me@example.org").unwrap_err();
            assert!(
                matches!(&err, IdentityError::Name(text) if text.contains("control characters")),
                "{bad:?}: {err:?}"
            );
        }
        let long = "S".repeat(201);
        let err = me_fields(Locale::EnUs, &long, "").unwrap_err();
        assert!(
            matches!(&err, IdentityError::Name(text) if text.contains("at most 200 characters")),
            "{err:?}"
        );
        assert_eq!(
            me_fields(Locale::EnUs, &"S".repeat(200), "").unwrap(),
            ("S".repeat(200), vec![])
        );
        assert_eq!(
            me_fields(Locale::EnUs, "   ", "me@example.org").unwrap(),
            (String::new(), vec!["me@example.org".to_owned()])
        );
        assert_eq!(
            me_fields(Locale::EnUs, " Synthetic Me ", "").unwrap(),
            ("Synthetic Me".to_owned(), vec![])
        );
    }

    #[test]
    fn enrollment_sends_the_typed_name_and_emails_on_stdin_only() {
        assert!(me_fields(Locale::EnUs, "Synthetic Me", "not-an-email").is_err());
        let (name, emails) = me_fields(
            Locale::EnUs,
            " Synthetic Me ",
            "me@example.org; alt@example.org",
        )
        .unwrap();
        let a: Vec<String> = voice_args(Path::new("/tmp/passage.wav"), None, "session-1", None)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(
            a,
            [
                "setup",
                "voice",
                "--from-file",
                "/tmp/passage.wav",
                "--session",
                "session-1",
                "--keep-as-enrollment",
                "--spec-stdin",
            ]
        );
        let spec: serde_json::Value =
            serde_json::from_slice(&identity_spec(&name, &emails)).unwrap();
        assert_eq!(
            spec,
            serde_json::json!({
                "name": "Synthetic Me",
                "emails": ["me@example.org", "alt@example.org"]
            })
        );
        // Nothing typed: no name, so the CLI keeps the saved Me. Without the
        // phrase there is nothing to report as unconfirmed.
        let spec: serde_json::Value = serde_json::from_slice(&identity_spec("", &[])).unwrap();
        assert_eq!(spec, serde_json::json!({ "emails": [] }));
        let a = voice_args(Path::new("/p.wav"), Some(Path::new("/c.wav")), "s", None);
        assert!(a.iter().any(|a| a == "--report-unconfirmed"));
    }

    #[test]
    fn permission_status_does_not_wait_like_a_prompt() {
        let (call, timeout) = permission_call(Some("microphone"));
        assert_eq!(
            call,
            Call::PermissionsRequest {
                permission: "microphone".into()
            }
        );
        assert_eq!(timeout, PERMISSION_WAIT);
        let (call, timeout) = permission_call(None);
        assert_eq!(call, Call::PermissionsStatus);
        assert!(timeout < Duration::from_secs(30));
    }

    fn acoustic_report(delay_ms: Option<f64>, leakage_db: Option<f64>) -> AudioCheckResult {
        use broscribe_platform::{DeviceTransport, devices::FakeDeviceInfo};
        let mut output = FakeDeviceInfo::device("out", DeviceTransport::BuiltIn, false, true);
        output.output_data_source = Some("Speakers".into());
        let devices = FakeDeviceInfo::new(vec![
            FakeDeviceInfo::device("mic", DeviceTransport::BuiltIn, true, false),
            output,
        ]);
        run_audio_check(&devices, |_, _| {
            Ok(serde_json::json!({
                "delay_ms": delay_ms, "leakage_db": leakage_db,
                "recommendation": "none", "bluetooth_call_profile": false
            }))
        })
        .unwrap()
    }

    fn acoustic_window(
        cx: &mut TestAppContext,
        root: &Path,
        report: AudioCheckResult,
    ) -> (Entity<AppState>, gpui::WindowHandle<SetupAssistant>) {
        let state = new_state(cx, root);
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let mut config = Config::default();
        config.setup.completed_steps = ["languages", "permissions", "models", "voice"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        config.set_audio_check(audio_check_choice(&report, "full_aec"));
        config.save(&data).unwrap();
        state.update(cx, |s, cx| s.set_config(config, cx));
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        window
            .update(cx, |this, _, _| {
                this.step = Step::AudioCheck;
                this.audio_check = Some(Ok(report));
            })
            .unwrap();
        (state, window)
    }

    #[gpui::test]
    fn unmeasured_check_continue_completes_without_recalibrating(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) = acoustic_window(cx, dir.path(), acoustic_report(None, None));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old = Config::load(&data).unwrap().audio_checks;
        window
            .update(cx, |this, _, cx| this.continue_step(cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| assert_eq!(this.step, Step::Summaries))
            .unwrap();
        let config = Config::load(&data).unwrap();
        assert_eq!(config.audio_checks, old);
        assert_eq!(resume_step(&config), Step::TryIt);
        window
            .update(cx, |this, _, cx| {
                this.step = Step::AudioCheck;
                this.continue_step(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let config = Config::load(&data).unwrap();
        assert_eq!(config.audio_checks, old);
        assert_eq!(
            config
                .setup
                .completed_steps
                .iter()
                .filter(|s| *s == "audio_check")
                .count(),
            1
        );
    }

    #[gpui::test]
    fn audio_check_rechecks_the_channel_under_the_config_lock(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            acoustic_window(cx, dir.path(), acoustic_report(Some(12.5), Some(-30.0)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        // Another process changed the preference after the assistant measured the mix.
        Config::update(&data, |c| {
            c.audio
                .mic_channels
                .insert("mic".into(), 2.try_into().unwrap());
            Ok(())
        })
        .unwrap();
        window
            .update(cx, |this, _, cx| this.continue_step(cx))
            .unwrap();
        cx.run_until_parked();
        let config = Config::load(&data).unwrap();
        assert_eq!(config.audio_checks[0].echo_handling, "full_aec");
        assert!(!Step::AudioCheck.completed(&config));
        window
            .update(cx, |this, _, _| {
                assert_eq!(
                    this.audio_check,
                    Some(Err(SetupCause::Label(Key::FeedbackAgentDeviceChanged)))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn measured_check_continue_saves_choice_and_progress(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            acoustic_window(cx, dir.path(), acoustic_report(Some(12.5), Some(-30.0)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        window
            .update(cx, |this, _, cx| {
                this.echo_choice = Some("residue_gating".into());
                this.continue_step(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let config = Config::load(&data).unwrap();
        assert_eq!(config.audio_checks.len(), 1);
        assert_eq!(config.audio_checks[0].echo_handling, "residue_gating");
        assert_eq!(resume_step(&config), Step::TryIt);
    }

    /// The assistant's echo handling, voice-sample language and
    /// meeting-app policy choices read as labelled radio groups whose
    /// options say which one is selected, following the assistant's state
    /// (UI26).
    #[gpui::test]
    fn setup_choices_read_as_radio_groups_with_their_selection(cx: &mut TestAppContext) {
        use crate::views::settings::{ChoiceNodes, choice_nodes};

        let dir = tempfile::tempdir().unwrap();
        let (_state, window) =
            acoustic_window(cx, dir.path(), acoustic_report(Some(12.5), Some(-30.0)));
        let view = window.root(cx).unwrap();
        let set = |cx: &mut TestAppContext, echo: &str, lang: &str, policy: &str| {
            window
                .update(cx, |this, _, _| {
                    this.echo_choice = Some(echo.to_owned());
                    this.passage = Some(Ok(Passage {
                        lang: lang.to_owned(),
                        ..synthetic_passage()
                    }));
                    this.meeting_apps = Some(Ok(vec![MeetingApp {
                        id: "synthetic-meet".into(),
                        name: "Synthetic Meet".into(),
                        policy: Some(policy.to_owned()),
                        installed: Some(true),
                    }]));
                })
                .unwrap();
        };
        let read = |cx: &mut TestAppContext| {
            let view = view.clone();
            choice_nodes(cx, move |_, cx| {
                view.update(cx, |this, cx| {
                    let recommendation = match &this.audio_check {
                        Some(Ok(result)) => result.recommendation.clone(),
                        _ => panic!("a measured check"),
                    };
                    let app = match &this.meeting_apps {
                        Some(Ok(apps)) => apps[0].clone(),
                        _ => panic!("a meeting app"),
                    };
                    vec![
                        this.echo_choices(&recommendation, cx),
                        this.voice_language_choices(cx),
                        this.detect_choices(&app, cx),
                    ]
                })
            })
        };
        let expected = |echo: [bool; 3], lang: &str, policy: [bool; 3]| {
            vec![
                ChoiceNodes::radios(
                    "echo-handling",
                    "How to handle echo",
                    &[
                        (
                            "echo-none",
                            "Leave as is, recommended, Leaves your track as recorded.",
                            echo[0],
                        ),
                        (
                            "echo-residue_gating",
                            "Mute leftover echo, Quiets your track where it only picks up the other side.",
                            echo[1],
                        ),
                        (
                            "echo-full_aec",
                            "Reduce echo, Reduces echo from your speakers when BroScribe processes the recording.",
                            echo[2],
                        ),
                    ],
                ),
                ChoiceNodes::radios(
                    "voice-language",
                    "Reading language",
                    &[
                        ("voice-language-en", "English", lang == "en"),
                        (
                            "voice-language-pt-BR",
                            "Português (Brasil)",
                            lang == "pt-BR",
                        ),
                        (
                            "voice-language-pt-PT",
                            "Português (Portugal)",
                            lang == "pt-PT",
                        ),
                        ("voice-language-fr-FR", "Français", lang == "fr-FR"),
                    ],
                ),
                ChoiceNodes::radios(
                    "detect-synthetic-meet",
                    "When Synthetic Meet starts a call",
                    &[
                        (
                            "detect-synthetic-meet-auto",
                            "Record automatically",
                            policy[0],
                        ),
                        ("detect-synthetic-meet-ask", "Ask first", policy[1]),
                        ("detect-synthetic-meet-off", "Don't record", policy[2]),
                    ],
                ),
            ]
        };

        set(cx, "none", "en", "ask");
        assert_eq!(
            read(cx),
            expected([true, false, false], "en", [false, true, false])
        );
        for language in ["pt-BR", "pt-PT", "fr-FR"] {
            set(cx, "full_aec", language, "off");
            assert_eq!(
                read(cx),
                expected([false, false, true], language, [false, false, true])
            );
        }
    }

    #[gpui::test]
    fn missing_or_failed_check_never_marks_completion(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) = acoustic_window(cx, dir.path(), acoustic_report(None, None));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        for report in [
            None,
            Some(Err(SetupCause::Label(Key::FeedbackAgentCaptureFailed))),
        ] {
            window
                .update(cx, |this, _, cx| {
                    this.step = Step::AudioCheck;
                    this.audio_check = report;
                    this.continue_step(cx);
                })
                .unwrap();
            cx.run_until_parked();
            assert!(
                !Config::load(&data)
                    .unwrap()
                    .setup
                    .completed_steps
                    .iter()
                    .any(|s| s == "audio_check")
            );
        }
    }

    #[gpui::test]
    fn pending_audio_save_cannot_navigate_or_advance_another_step(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_state, window) = acoustic_window(cx, dir.path(), acoustic_report(None, None));
        window
            .update(cx, |this, _, cx| {
                this.audio_checking = true;
                this.continue_step(cx);
                assert!(!this.busy);
                assert_eq!(this.step, Step::AudioCheck);
                this.audio_checking = false;
                this.continue_step(cx);
                assert!(this.busy);
                this.go_to(Step::Storage, cx);
                this.skip(cx);
                this.start_audio_check(cx);
                assert_eq!(this.step, Step::AudioCheck);
                assert!(!this.audio_checking);
                // An external route change must not be advanced by the old callback.
                this.step = Step::Storage;
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.step, Step::Storage);
                assert!(!this.busy);
            })
            .unwrap();
    }

    #[gpui::test]
    fn failed_audio_progress_write_keeps_step_and_calibration(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) = acoustic_window(cx, dir.path(), acoustic_report(None, None));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        std::fs::remove_file(data.join("config.toml")).unwrap();
        std::fs::create_dir(data.join("config.toml")).unwrap();
        window
            .update(cx, |this, _, cx| this.continue_step(cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.step, Step::AudioCheck);
                assert!(!this.busy);
                assert!(this.progress_error.is_some());
                let config = this.state.read(cx).config();
                assert!(
                    !config
                        .setup
                        .completed_steps
                        .iter()
                        .any(|s| s == "audio_check")
                );
                assert_eq!(config.audio_checks[0].echo_handling, "full_aec");
            })
            .unwrap();
    }

    #[test]
    fn unmeasured_audio_check_saves_nothing() {
        use broscribe_platform::DeviceTransport;
        use broscribe_platform::devices::FakeDeviceInfo;
        let devices = FakeDeviceInfo::new(vec![
            FakeDeviceInfo::device("mic", DeviceTransport::BuiltIn, true, false),
            FakeDeviceInfo::device("out", DeviceTransport::BuiltIn, false, true),
        ]);
        let report = |delay: Value, leakage: Value| {
            serde_json::json!({
                "delay_ms": delay, "leakage_db": leakage, "correlation_peak": null,
                "noise_floor_dbfs": -70.0, "recommendation": "residue_gating",
                "bluetooth_call_profile": false
            })
        };
        for (delay, leakage) in [
            (Value::Null, Value::Null),
            (12.5.into(), Value::Null),
            (Value::Null, (-30.0).into()),
        ] {
            let value = report(delay, leakage);
            let result = run_audio_check(&devices, |_, _| Ok(value)).unwrap();
            assert_eq!(result.unsaved(), Some(Key::SetupStepsUnmeasured));
            assert!(audio_check_to_save(&result, Some("full_aec")).is_none());
            assert!(audio_check_to_save(&result, None).is_none());
        }
        // A real measurement saves the user's choice, else the recommendation.
        let measured = report(12.5.into(), (-30.0).into());
        let result = run_audio_check(&devices, |_, _| Ok(measured)).unwrap();
        assert_eq!(
            audio_check_to_save(&result, Some("full_aec")).map(|c| c.echo_handling),
            Some("full_aec".to_owned())
        );
        assert_eq!(
            audio_check_to_save(&result, None).map(|c| c.echo_handling),
            Some("residue_gating".to_owned())
        );
    }

    #[test]
    fn audio_check_ties_recommendation_to_device_pair_and_saves_choice() {
        use broscribe_platform::DeviceTransport;
        use broscribe_platform::devices::FakeDeviceInfo;
        let mut speakers = FakeDeviceInfo::device("out", DeviceTransport::BuiltIn, false, true);
        speakers.output_data_source = Some("Speakers".into());
        let devices = FakeDeviceInfo::new(vec![
            FakeDeviceInfo::device("mic", DeviceTransport::BuiltIn, true, false),
            speakers.clone(),
        ]);
        let report = serde_json::json!({
            "delay_ms": 12.5, "leakage_db": -30.0, "correlation_peak": 0.4,
            "noise_floor_dbfs": -70.0, "recommendation": "residue_gating",
            "bluetooth_call_profile": false, "setup": "speakers_mic"
        });
        let mut asked = None;
        let result = run_audio_check(&devices, |call, timeout| {
            asked = Some((call, timeout));
            Ok(report.clone())
        })
        .unwrap();
        let (call, timeout) = asked.unwrap();
        assert_eq!(call, Call::audio_check(AUDIO_CHECK_SECONDS));
        assert!(timeout > Duration::from_secs_f64(AUDIO_CHECK_SECONDS));
        assert_eq!(result.recommendation, "residue_gating");
        assert_eq!(result.delay_ms, Some(12.5));
        assert_eq!(result.setup.as_deref(), Some("speakers_mic"));
        assert_eq!(
            setup_label_in(Locale::EnUs, "speakers_mic"),
            "Speakers and microphone"
        );
        assert_eq!(setup_label_in(Locale::EnUs, "future_setup"), "future_setup");
        // The saved choice is what the daemon looks up at record start.
        let mut config = Config::default();
        config.set_audio_check(audio_check_choice(&result, "full_aec"));
        assert_eq!(
            config
                .audio_check_for("mic", "out", Some("Speakers"))
                .map(|c| c.echo_handling.as_str()),
            Some("full_aec")
        );
        assert_eq!(
            config.audio_check_for("mic", "out", Some("Headphones")),
            None
        );
        let mut routed = report.clone();
        routed["device_id"] = "coreaudio:mic".into();
        routed["input_uid"] = "mic".into();
        routed["input_channel"] = serde_json::json!({"selected": 2});
        let selected = run_audio_check(&devices, |_, _| Ok(routed.clone())).unwrap();
        assert_eq!(
            audio_check_to_save(&selected, None)
                .unwrap()
                .input_channel
                .unwrap()
                .get(),
            2
        );
        routed["input_channel"] =
            serde_json::json!({"unavailable": {"requested": 2, "available": 1}});
        let mixed = run_audio_check(&devices, |_, _| Ok(routed)).unwrap();
        assert_eq!(mixed.unsaved(), Some(Key::SetupStepsChannelUnavailable));
        assert!(audio_check_to_save(&mixed, Some("none")).is_none());
        // The agent measured a pinned microphone: the default one keeps its own.
        let mut pinned = FakeDeviceInfo::device("usb-mic", DeviceTransport::Usb, true, false);
        pinned.is_default_input = false;
        let default = FakeDeviceInfo::device("mic", DeviceTransport::BuiltIn, true, false);
        let mut answer = report.clone();
        answer["device_id"] = "usb-mic".into();
        let measured = |output: &broscribe_platform::DeviceDetails| {
            let all = vec![default.clone(), pinned.clone(), output.clone()];
            run_audio_check(&FakeDeviceInfo::new(all), |_, _| Ok(answer.clone())).unwrap()
        };
        config.set_audio_check(audio_check_to_save(&measured(&speakers), Some("none")).unwrap());
        for (mic, handling) in [("usb-mic", "none"), ("mic", "full_aec")] {
            let saved = config
                .audio_check_for(mic, "out", Some("Speakers"))
                .map(|c| c.echo_handling.as_str());
            assert_eq!(saved, Some(handling), "{mic}");
        }
        // Devices the system does not name: measured, but not saved.
        let mut unnamed = speakers.clone();
        unnamed.id = "pipewire:output_default".into();
        let unnamed = measured(&unnamed);
        assert_eq!(unnamed.unsaved(), Some(Key::SetupStepsUnknownDevices));
        assert!(audio_check_to_save(&unnamed, Some("none")).is_none());
        // Devices changing mid-check void the measurement.
        let mut headphones = speakers.clone();
        headphones.output_data_source = Some("Headphones".into());
        let error = run_audio_check(&devices, |_, _| {
            devices.set(vec![
                FakeDeviceInfo::device("mic", DeviceTransport::BuiltIn, true, false),
                headphones,
            ]);
            Ok(report.clone())
        })
        .unwrap_err();
        assert_eq!(error, SetupCause::Label(Key::FeedbackAgentDeviceChanged));
        // An unknown recommendation is refused rather than saved.
        let mut bogus = report.clone();
        bogus["recommendation"] = "bogus".into();
        assert!(run_audio_check(&devices, |_, _| Ok(bogus)).is_err());
        // Helper errors surface as-is.
        assert_eq!(
            run_audio_check(&devices, |_, _| Err(SetupCause::Label(
                Key::FeedbackCauseBusy
            )))
            .unwrap_err(),
            SetupCause::Label(Key::FeedbackCauseBusy)
        );
    }

    #[test]
    fn wav_header_and_meter() {
        let bytes = wav_bytes(&[0.0, 1.0, -1.0], 16_000);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 6);
        assert_eq!(i16::from_le_bytes([bytes[46], bytes[47]]), i16::MAX);
        assert_eq!(kit::meter_fraction(MeterLevel::default().rms_dbfs()), 0.0);
        assert!(
            (kit::meter_fraction(MeterLevel { peak: 1., rms: 1. }.rms_dbfs()) - 1.0).abs() < 1e-6
        );
    }

    fn setup_levels(
        session: Option<&str>,
        me_dbfs: f32,
        others: Option<f32>,
    ) -> broscribe_ipc::Event {
        let level = |dbfs| broscribe_ipc::SetupLevel {
            peak_dbfs: dbfs,
            rms_dbfs: dbfs - 6.0,
        };
        broscribe_ipc::Event::SetupLevels {
            session: session.map(str::to_owned),
            me: level(me_dbfs),
            others: others.map(level),
        }
    }

    #[test]
    fn helper_level_events_map_to_meter_state() {
        let mut meters = HelperMeters::default();
        let event = setup_levels(Some("sample-1"), -6.0, None);
        assert!(meters.apply(Some("sample-1"), &event));
        let me = meters.me.unwrap();
        assert!((me.peak - 0.501).abs() < 0.01, "{me:?}");
        assert!((kit::meter_fraction(me.rms_dbfs()) - 0.8).abs() < 0.01);
        assert_eq!(meters.others, None);
        // The same levels again: nothing to redraw.
        assert!(!meters.apply(Some("sample-1"), &event));
        // Another session's levels, the audio check's, or other events are ignored.
        for other in [
            setup_levels(Some("sample-2"), -1.0, None),
            setup_levels(None, -1.0, Some(-3.0)),
            broscribe_ipc::Event::Lagged { dropped: 1 },
        ] {
            assert!(!meters.apply(Some("sample-1"), &other));
        }
        assert_eq!(meters.me, Some(me));
        // Silence empties the meter; a clipped peak trips the warning level.
        assert!(meters.apply(
            Some("sample-1"),
            &setup_levels(Some("sample-1"), -120.0, None)
        ));
        assert_eq!(kit::meter_fraction(meters.me.unwrap().rms_dbfs()), 0.0);
        assert!(meters.apply(Some("sample-1"), &setup_levels(Some("sample-1"), 0.0, None)));
        assert!(meters.me.unwrap().peak >= 0.99);
        // The audio check takes only untagged levels, with the test sound as Others.
        let mut check = HelperMeters::default();
        assert!(!check.apply(None, &setup_levels(Some("sample-1"), -6.0, None)));
        assert!(check.apply(None, &setup_levels(None, -20.0, Some(-6.0))));
        assert!(check.others.unwrap().rms > check.me.unwrap().rms);
    }

    #[gpui::test]
    fn helper_levels_reach_only_the_running_capture_or_check(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let deps = fake_deps();
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| SetupAssistant::new(state, deps, window, cx));
        window
            .update(cx, |this, _, cx| {
                let received = DaemonEvent::Received;
                // Nothing running: levels are dropped.
                this.helper_event(&received(setup_levels(None, -6.0, Some(-6.0))), cx);
                assert_eq!(this.audio_check_meters, HelperMeters::default());
                // A helper capture shows its own session's levels.
                let mut capture =
                    ActiveCapture::new(1, CapturePurpose::Passage, None, Some("sample-1".into()));
                capture.running = true;
                this.capture = Some(capture);
                this.helper_event(&received(setup_levels(Some("sample-2"), -6.0, None)), cx);
                assert_eq!(this.capture.as_ref().unwrap().helper_meters.me, None);
                this.helper_event(&received(setup_levels(Some("sample-1"), -6.0, None)), cx);
                assert!(this.capture.as_ref().unwrap().helper_meters.me.is_some());
                assert!(this.render_meter(cx).is_some());
                this.capture = None;
                // The audio check shows Me and Others.
                this.audio_checking = true;
                this.helper_event(&received(setup_levels(None, -20.0, Some(-6.0))), cx);
                assert!(this.audio_check_meters.me.is_some());
                assert!(this.audio_check_meters.others.is_some());
                this.audio_checking = false;
            })
            .unwrap();
    }

    #[test]
    fn recorder_is_bounded() {
        let mut r = Recorder::default();
        let chunk = MicChunk::new(vec![0.5; 1000], 1000);
        for _ in 0..5 {
            r.push(&chunk, Duration::from_secs(2));
        }
        assert_eq!(r.samples.len(), 2000);
        assert!(r.full());
    }

    /// Draws the window's current state.
    fn redraw(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// CL02: the contacts file the user picks reaches its CLI child only as
    /// the stdin spec; argv never names it.
    #[gpui::test]
    fn picked_contacts_path_reaches_its_child_only_on_stdin(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let dir_buf = dir.path().to_path_buf();
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            append_line(&dir_buf.join("args.log"), &req.full_joined());
            match req.joined().as_str() {
                "setup --non-interactive --spec-stdin" => {
                    std::fs::write(
                        dir_buf.join("people-spec.json"),
                        req.stdin.unwrap_or_default(),
                    )
                    .map_err(|e| CliError::new("io", e.to_string()))?;
                    Ok(serde_json::json!({"people": {"contacts": 2, "created": 1, "updated": 1}}))
                }
                _ => Ok(serde_json::json!({})),
            }
        });
        cx.update(gpui::init);
        let people =
            cx.add_window(|window, cx| super::super::people::PeopleView::new(state, window, cx));
        cx.run_until_parked();
        let contacts = dir
            .path()
            .join("synthetic.owner@example.invalid contacts.vcf");

        people
            .update(cx, |this, _, cx| this.import_contacts(cx))
            .unwrap();
        assert!(cx.did_prompt_for_paths());
        let chosen = contacts.clone();
        cx.simulate_path_prompt_response(move |_| Some(vec![chosen]));
        cx.run_until_parked();
        for locale in Locale::ALL {
            people
                .update(cx, |this, _, cx| {
                    i18n::apply_locale(locale, cx);
                    let expected = i18n::fmt_plural_in(
                        locale,
                        i18n::PluralKey::PeopleStateImported,
                        2,
                        &[("created", "1"), ("updated", "1")],
                    );
                    assert!(
                        this.import_contacts_result.as_ref().unwrap().text(cx) == expected,
                        "{locale:?}"
                    );
                })
                .unwrap();
        }
        cx.update(|cx| i18n::apply_locale(Locale::EnUs, cx));

        let commands = crate::views::agents::tests::commands(dir.path());
        assert!(
            commands
                .iter()
                .any(|c| c == "setup --non-interactive --spec-stdin"),
            "{commands:?}"
        );
        let argv = crate::views::agents::tests::args_log(dir.path());
        assert!(
            !argv.contains("synthetic.owner@example.invalid") && !argv.contains("--people-file"),
            "{argv}"
        );
        let spec = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(dir.path().join(name)).unwrap()).unwrap()
        };
        assert_eq!(
            spec("people-spec.json"),
            serde_json::json!({"people_file": contacts.to_str().unwrap()})
        );
    }

    #[test]
    fn invalidating_a_session_clears_only_its_own_token() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let mut c = Config::default();
        c.setup.voice_session = Some("newer".into());
        c.save(&data).unwrap();
        assert!(!invalidate_session(&lib, &data, "older", Some(&BTreeSet::new())).unwrap());
        assert_eq!(
            Config::load(&data).unwrap().setup.voice_session.as_deref(),
            Some("newer")
        );
        assert!(!invalidate_session(&lib, &data, "newer", Some(&BTreeSet::new())).unwrap());
        assert_eq!(Config::load(&data).unwrap().setup.voice_session, None);
    }

    #[gpui::test]
    fn voice_language_is_independent_and_rejects_stale_replies(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), |req, _| {
            let words = req.words();
            let lang = words
                .get(4)
                .map(AsRef::<str>::as_ref)
                .filter(|s| !s.is_empty())
                .unwrap_or("en");
            Ok(serde_json::json!({
                "lang": lang,
                "passage": "synthetic reading",
                "confirmation_phrase": "synthetic phrase",
            }))
        });
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Voice;
                this.load_passage(cx);
                let old = this.passage_generation;
                this.choose_passage_language("pt-BR", cx);
                this.passage_loaded(old, Ok(serde_json::json!({
                "lang": "en", "passage": "stale reading", "confirmation_phrase": "stale phrase"
            })), cx);
                assert!(this.passage.is_none());
                this.passage_loaded(
                    old,
                    Err(CliError::answered("synthetic", "stale failure")),
                    cx,
                );
                assert!(this.passage.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "pt-BR"
                );
                assert_eq!(this.state.read(cx).config().default_language, None);
                this.apply_preferred_language_action(
                    crate::ui::preferred_languages::PreferredLanguageAction::Add("fr".into()),
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                this.apply_preferred_language_action(
                    crate::ui::preferred_languages::PreferredLanguageAction::Remove("en".into()),
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(
                    this.state.read(cx).config().effective_preferred_languages(),
                    vec!["fr"]
                );
                assert_eq!(this.state.read(cx).config().default_language, None);
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "pt-BR"
                );
                // Without a manual choice, a changed first preferred language invalidates
                // in-flight replies and loads the new fallback language.
                this.passage_language = None;
                this.load_passage(cx);
                this.apply_preferred_language_action(
                    crate::ui::preferred_languages::PreferredLanguageAction::Add("pt-PT".into()),
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        let old = window
            .update(cx, |this, _, cx| {
                let generation = this.passage_generation;
                this.apply_preferred_language_action(
                    crate::ui::preferred_languages::PreferredLanguageAction::Remove("fr".into()),
                    cx,
                );
                generation
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                this.passage_loaded(
                    old,
                    Err(CliError::answered(
                        "synthetic",
                        "late failure before saving language",
                    )),
                    cx,
                );
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "pt-PT"
                );
                assert!(this.capture.is_none());
            })
            .unwrap();
        let saved = Config::load(&dir.path().join("data")).unwrap();
        assert_eq!(saved.default_language, None);
        assert_eq!(saved.effective_preferred_languages(), vec!["pt-PT"]);
    }

    #[gpui::test]
    fn voice_language_cannot_change_during_capture_or_with_pending_recordings(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        let clip = || Clip {
            samples: vec![0.1; 16_000 * 12],
            sample_rate: 16_000,
            clipped: 0,
        };
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Voice;
                this.helper = Some(Ok(HelperRoute::Native));
                installed_voice_models(this, cx);
                this.start_capture(CapturePurpose::Passage, cx);
                assert!(this.capture.is_some());
                this.choose_passage_language("pt-BR", cx);
                assert_eq!(this.passage_language, None);
                this.cancel_capture(cx);
                // A first recording being checked locks the language too.
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                assert!(this.reading_check.is_some());
                this.choose_passage_language("pt-BR", cx);
                assert_eq!(this.passage_language, None);
                this.discard_recordings(cx);
                assert!(this.reading_check.is_none());
                accept_reading(this, clip(), cx);
                this.choose_passage_language("pt-BR", cx);
                assert_eq!(this.passage_language, None);
                this.discard_recordings(cx);
                this.confirmation_clip = Some(clip());
                this.choose_passage_language("pt-BR", cx);
                assert_eq!(this.passage_language, None);
                this.confirmation_clip = None;
                this.submit_voice(clip(), None, ("Robin Example".into(), vec![]), cx);
                assert!(this.voice_job.is_some());
                this.choose_passage_language("pt-BR", cx);
                assert_eq!(this.passage_language, None);
                this.cancel_voice(cx);
            })
            .unwrap();
        cx.run_until_parked();
    }

    /// Holds `clip` as recording 1 through the check's own acceptance path,
    /// as a `ready` reply does.
    fn accept_reading(this: &mut SetupAssistant, clip: Clip, cx: &mut Context<SetupAssistant>) {
        this.capture_generation += 1;
        let generation = this.capture_generation;
        this.reading_check = Some(ReadingCheckJob {
            generation,
            dir: PathBuf::new(),
            cancelled: Arc::default(),
            ended: run_end().1,
        });
        this.reading_checked(
            generation,
            clip,
            Ok(serde_json::json!({
                "ready": true, "usable_parts": 4, "required_parts": 4,
                "checks": {"warnings": []}
            })),
            cx,
        );
        assert!(this.first_recording_ready());
    }

    #[gpui::test]
    fn every_setup_step_has_at_most_one_primary_in_its_footer(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = crate::views::person_picker::fixtures::state_with_cli(
            cx,
            dir.path(),
            dir.path().join("unused-cli"),
        );
        cx.update(crate::ui::theme::init);
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| SetupAssistant::new(state, fake_deps(), window, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        for step in Step::DISPLAYED {
            view.update(cx, |view, cx| {
                view.step = step;
                cx.notify();
            });
            cx.update_window(window.into(), |_, window, cx| {
                let actions = crate::ui::kit::painted_primary_actions(window, cx);
                assert!(actions.len() <= 1, "{step:?}: {actions:?}");
                assert!(
                    actions.iter().all(|action| matches!(
                        action.as_str(),
                        "setup-continue"
                            | "setup-install-helper"
                            | "setup-start-agent"
                            | "setup-open-login-items"
                            | "voice-record"
                            | "try-record"
                            | "setup-audio-check"
                    )),
                    "{step:?}: {actions:?}"
                );
            })
            .unwrap();
        }
    }

    #[test]
    fn capture_times_speak_the_elapsed_time_and_target() {
        use crate::ui::format::{seconds_in, spoken_seconds_in};
        assert_eq!(
            meter_time_text(Locale::EnUs, CapturePurpose::Passage, 1, 45, seconds_in),
            "1 s of about 30 s",
        );
        assert_eq!(
            meter_time_text(
                Locale::EnUs,
                CapturePurpose::Passage,
                1,
                45,
                spoken_seconds_in
            ),
            "1 second of about 30 seconds",
        );
        assert_eq!(
            meter_time_text(
                Locale::FrFr,
                CapturePurpose::Passage,
                1,
                45,
                spoken_seconds_in
            ),
            "1 seconde sur environ 30 secondes",
        );
    }

    #[gpui::test]
    fn setup_steps_are_read_by_their_heading_lines_and_messages(cx: &mut TestAppContext) {
        use crate::ui::{a11y_name, spoken_log};

        assert_eq!(
            a11y_name(&crate::ui::title(
                "setup-step-title",
                Step::Models.title_in(Locale::EnUs)
            )),
            Some((
                "setup-step-title".to_owned(),
                Role::Heading,
                "Language and speech model".to_owned()
            ))
        );
        cx.update(gpui::init);
        let progress = Outcome::ProgressFailed(SetupCause::Label(Key::FeedbackCauseSettings));
        let text = progress.text_in(Locale::EnUs);
        for locale in Locale::ALL {
            assert_eq!(
                progress.text_in(locale),
                [
                    i18n::t_in(locale, Key::FeedbackAgentProgressFailed),
                    i18n::t_in(locale, Key::FeedbackCauseSettings),
                    i18n::t_in(locale, Key::FeedbackAgentProgressStays),
                ]
                .join(" ")
            );
        }
        let failure = cx.update(|cx| a11y_name(&error_line("setup-message", text.clone(), cx)));
        assert_eq!(
            failure,
            Some(("setup-message".to_owned(), Role::Alert, text.clone()))
        );

        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        cx.run_until_parked();
        for step in Step::DISPLAYED {
            window
                .update(cx, |this, _, cx| {
                    this.step = step;
                    cx.notify();
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx).assert_title("setup-step-title");
            })
            .unwrap();
        }
        window
            .update(cx, |this, window, cx| {
                for step in Step::DISPLAYED {
                    {
                        this.step = step;
                        this.progress_error = Some(progress.clone());
                        let (_, named) =
                            spoken_log::while_building(|| Render::render(this, window, cx));
                        let ids: BTreeSet<&str> =
                            named.iter().map(|(id, ..)| id.as_str()).collect();
                        assert_eq!(
                            ids.len(),
                            named.len(),
                            "{step:?}: IDs are unique: {named:?}"
                        );
                        assert!(
                            named.iter().all(|(_, _, name)| !name.trim().is_empty()),
                            "{step:?}: {named:?}"
                        );
                        let find = |id: &str| {
                            named
                                .iter()
                                .find(|(i, ..)| i == id)
                                .unwrap_or_else(|| panic!("{step:?}: no {id} in {named:?}"))
                        };
                        assert_eq!(
                            find("setup-step-title"),
                            &(
                                "setup-step-title".to_owned(),
                                Role::Heading,
                                step.title_in(Locale::EnUs).to_owned()
                            )
                        );
                        let (_, shown_role, shown) = find("setup-message");
                        assert_eq!((*shown_role, shown), (Role::Alert, &text), "{step:?}");
                    }
                }
                this.step = Step::Models;
                this.progress_error = None;
                let (_, named) = spoken_log::while_building(|| Render::render(this, window, cx));
                let (_, role, first) = named
                    .iter()
                    .find(|(id, ..)| id == "setup-intro")
                    .expect("the language section heading is read");
                assert_eq!(*role, Role::Heading);
                assert_eq!(first, "Which languages do you speak?");
                let (_, role, help) = named
                    .iter()
                    .find(|(id, ..)| id == "setup-language-note")
                    .expect("the language hint is read");
                assert_eq!(*role, Role::Label);
                assert_eq!(
                    help,
                    "List your languages in order of use. They appear first in language pickers and help BroScribe rate speech models. If no meeting language is set, the list also determines the passage in Your voice. Edit the list in Settings › General."
                );
                assert!(named.iter().all(|(id, ..)| id != "setup-message"));
            })
            .unwrap();
    }

    fn new_state(cx: &mut TestAppContext, dir: &Path) -> Entity<AppState> {
        state_with_cli(cx, dir, dir.join("no-such-cli"))
    }

    fn state_with_cli(cx: &mut TestAppContext, dir: &Path, cli: PathBuf) -> Entity<AppState> {
        let library = Library::open(dir.join("lib")).unwrap();
        let paths = crate::test_support::test_paths(dir);
        cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(paths, Config::default(), library, cli),
                cx,
            )
        })
    }

    fn state_with_fake_cli(
        cx: &mut TestAppContext,
        dir: &Path,
        handler: impl FakeCliFn,
    ) -> Entity<AppState> {
        let library = Library::open(dir.join("lib")).unwrap();
        let paths = crate::test_support::test_paths(dir);
        cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths, Config::default(), library, handler),
                cx,
            )
        })
    }

    fn installed_voice_models(this: &mut SetupAssistant, cx: &mut Context<SetupAssistant>) {
        let profile = this.state.read(cx).config().profile.clone();
        let models = [&profile.vad, &profile.speaker_embedding].map(|id| {
            serde_json::json!({
                "id": id, "state": "installed",
            })
        });
        let list = parse_models_list(&serde_json::json!({"models": models}));
        this.state
            .read(cx)
            .model_catalog()
            .clone()
            .update(cx, |c, cx| c.set_list_for_tests(list, cx));
    }

    fn fake_deps() -> SetupDeps {
        SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        }
    }

    /// Grants Accessibility only when the test says so, as System Settings
    /// does some time after the request; counts the status reads.
    #[derive(Default)]
    struct LateGrantReader {
        granted: AtomicBool,
        checks: std::sync::atomic::AtomicUsize,
    }

    impl broscribe_platform::AppUiReader for LateGrantReader {
        fn is_trusted(&self) -> bool {
            self.checks.fetch_add(1, Ordering::SeqCst);
            self.granted.load(Ordering::SeqCst)
        }
        fn request_trust(&self) -> bool {
            self.granted.load(Ordering::SeqCst)
        }
        fn snapshot(
            &self,
            _: u32,
            _: broscribe_platform::AxLimits,
        ) -> broscribe_platform::Result<broscribe_platform::AxTree> {
            Err(broscribe_platform::Error::Unsupported("synthetic".into()))
        }
        fn observe(
            &self,
            _: u32,
            _: &[broscribe_platform::AxChange],
            _: broscribe_platform::AxChangeCallback,
        ) -> broscribe_platform::Result<Box<dyn broscribe_platform::AxObservation>> {
            Err(broscribe_platform::Error::Unsupported("synthetic".into()))
        }
        fn manual_accessibility(&self, _: u32) -> broscribe_platform::Result<Option<bool>> {
            Ok(None)
        }
        fn set_manual_accessibility(&self, _: u32, _: bool) -> broscribe_platform::Result<()> {
            Ok(())
        }
    }

    #[gpui::test]
    fn accessibility_grant_appears_without_another_click(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let reader = Arc::new(LateGrantReader::default());
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Permissions;
                this.accessibility = reader.clone();
                this.accessibility_trusted = false;
                this.request_accessibility(cx);
                assert!(!this.accessibility_trusted);
            })
            .unwrap();
        let tick = |cx: &mut TestAppContext| {
            cx.executor().advance_clock(ACCESSIBILITY_POLL_INTERVAL);
            cx.run_until_parked();
        };
        tick(cx);
        assert!(reader.checks.load(Ordering::SeqCst) >= 1);
        assert!(
            !window
                .update(cx, |this, _, _| this.accessibility_trusted)
                .unwrap()
        );
        // The user grants it in System Settings: no second click needed.
        reader.granted.store(true, Ordering::SeqCst);
        tick(cx);
        assert!(
            window
                .update(cx, |this, _, _| this.accessibility_trusted)
                .unwrap()
        );
        // Polling stopped once granted.
        let checks = reader.checks.load(Ordering::SeqCst);
        for _ in 0..5 {
            tick(cx);
        }
        assert_eq!(reader.checks.load(Ordering::SeqCst), checks);
    }

    #[gpui::test]
    fn accessibility_poll_stops_when_leaving_the_step(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let reader = Arc::new(LateGrantReader::default());
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Permissions;
                this.accessibility = reader.clone();
                this.request_accessibility(cx);
                this.go_to(Step::Storage, cx);
                assert!(this.accessibility_poll.is_none());
            })
            .unwrap();
        let checks = reader.checks.load(Ordering::SeqCst);
        for _ in 0..3 {
            cx.executor().advance_clock(ACCESSIBILITY_POLL_INTERVAL);
            cx.run_until_parked();
        }
        assert_eq!(reader.checks.load(Ordering::SeqCst), checks);
    }

    #[gpui::test]
    fn recording_access_rechecks_agent_devices_and_permissions_on_activation(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), |_, _| {
            Ok(serde_json::json!({
                "devices": [{"id": "acorn", "name": "Acorn microphone", "is_default": true}]
            }))
        });
        let notifier = Arc::new(broscribe_platform::fakes::FakeNotifier::default());
        *notifier.authorization.lock().unwrap() = NotificationAuthorization::Granted;
        let reader = Arc::new(LateGrantReader::default());
        cx.update(gpui::init);
        let (view, cx) =
            cx.add_window_view(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        view.update(cx, |this, _| {
            this.step = Step::Permissions;
            this.accessibility = reader.clone();
            this.notifier = notifier.clone();
            this.helper = Some(Ok(HelperRoute::Running));
            this.permissions = Some(Ok(serde_json::json!({"microphone":"granted"})));
            this.notification_authorization = Some(NotificationAuthorization::Denied);
            this.accessibility_trusted = false;
        });
        cx.deactivate_window();
        reader.granted.store(true, Ordering::SeqCst);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            assert!(this.accessibility_trusted);
            assert_eq!(
                this.notification_authorization,
                Some(NotificationAuthorization::Granted)
            );
            assert_eq!(notifier.authorization_requests.load(Ordering::SeqCst), 0);
            assert!(this.permissions_generation > 0 && this.devices_generation > 0);
            assert_ne!(
                this.permissions,
                Some(Ok(serde_json::json!({"microphone":"granted"})))
            );
            let devices = this.recording_devices.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(
                active_microphone_in(Locale::EnUs, devices, None),
                "Microphone: Acorn microphone (system default)"
            );
        });
    }

    #[gpui::test]
    fn step_text_wraps_inside_a_narrow_window(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (view, cx) =
            cx.add_window_view(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        assert_eq!(view.read_with(cx, |this, _| this.step), Step::Welcome);
        let width = px(640.);
        cx.simulate_resize(gpui::size(width, px(480.)));
        cx.run_until_parked();
        let column = cx.debug_bounds("setup-step").expect("step column drawn");
        assert!(
            column.right() <= width,
            "the step column overflows the window: {column:?}"
        );
    }

    /// A synthetic `broscribe` that logs its argv and fails `daemon <fail>`.
    fn daemon_cli(dir: &Path, fail: &str) -> impl FakeCliFn {
        let log = dir.join("args.log");
        let fail = fail.to_owned();
        move |req, emit_stderr| {
            let words = req.words();
            let w0 = words.first().map(AsRef::as_ref).unwrap_or("");
            let w1 = words.get(1).map(AsRef::as_ref).unwrap_or("");
            append_line(&log, &format!("{w0} {w1}"));
            if w1 == fail {
                emit_stderr(b"synthetic failure");
                return cli_result_raw(3, b"");
            }
            Ok(serde_json::json!({"installed": true, "running": false}))
        }
    }

    fn run_install(cx: &mut TestAppContext, dir: &Path, fail: &str) -> HelperInstall {
        let state = state_with_fake_cli(cx, dir, daemon_cli(dir, fail));
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Permissions;
                this.helper = Some(Ok(HelperRoute::Native));
                this.install_helper(cx);
                assert_eq!(this.helper_install, HelperInstall::Running);
                // A second click while installing does nothing.
                this.install_helper(cx);
            })
            .unwrap();
        // The bounded wait for the started agent's socket.
        for _ in 0..=(HELPER_START_WAIT.as_millis() / HELPER_START_POLL.as_millis()) {
            cx.run_until_parked();
            cx.executor().advance_clock(HELPER_START_POLL);
        }
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| this.helper_install.clone())
            .unwrap()
    }

    #[gpui::test]
    fn install_agent_runs_install_then_start(cx: &mut TestAppContext) {
        assert_eq!(
            helper_install_commands(),
            [args(["daemon", "install"]), args(["daemon", "start"])]
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(run_install(cx, dir.path(), "none"), HelperInstall::Idle);
        let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert_eq!(log, "daemon install\ndaemon start\naudio devices\n");
    }

    #[gpui::test]
    fn install_agent_failure_is_shown_and_skips_start(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let outcome = run_install(cx, dir.path(), "install");
        assert!(matches!(outcome, HelperInstall::Failed(e) if !e.user_text().is_empty()));
        let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert_eq!(log, "daemon install\naudio devices\n");
    }

    #[test]
    fn example_audio_of_each_asr_layout_and_never_another_models() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        // Parakeet: the archive's test_wavs folder.
        let wavs = models.join("parakeet").join("root").join("test_wavs");
        std::fs::create_dir_all(&wavs).unwrap();
        std::fs::write(wavs.join("en.wav"), b"RIFF").unwrap();
        assert_eq!(
            broscribe_core::fsutil::find_sample_wav(&models.join("parakeet")),
            Some(wavs.join("en.wav"))
        );
        // Whisper: the model file alone has none; the pinned WAV installed
        // next to it is used, and another model's sample never is.
        let whisper = models.join("whisper");
        std::fs::create_dir_all(&whisper).unwrap();
        std::fs::write(whisper.join("ggml-model.bin"), b"ggml").unwrap();
        assert_eq!(broscribe_core::fsutil::find_sample_wav(&whisper), None);
        std::fs::write(whisper.join("jfk.wav"), b"RIFF").unwrap();
        assert_eq!(
            broscribe_core::fsutil::find_sample_wav(&whisper),
            Some(whisper.join("jfk.wav"))
        );
    }

    #[gpui::test]
    fn example_audio_test_completes_without_the_microphone(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let log_for_fake = log.clone();
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            append_line(&log_for_fake, &req.joined());
            Ok(
                serde_json::json!({"model": Config::default().profile.asr, "transcript": "synthetic example words"}),
            )
        });
        let asr = state.read_with(cx, |s, _| s.config().profile.asr.clone());
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), deps, window, cx));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Models;
                let list = parse_models_list(&serde_json::json!({
                    "models": [{"id": asr, "roles": ["asr"], "state": "installed"}]
                }));
                state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
                this.test_transcription(cx);
                assert!(matches!(
                    state.read(cx).model_catalog().read(cx).asr_test(),
                    AsrTestState::Running { .. }
                ));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(
                    state.read(cx).model_catalog().read(cx).asr_test(),
                    &AsrTestState::Done(Ok(crate::model_catalog::AsrTestResult {
                        model: asr.clone(),
                        transcript: "synthetic example words".into(),
                        transcribe_ms: None,
                    }))
                );
                assert!(this.capture.is_none());
            })
            .unwrap();
        assert!(mic.started.lock().unwrap().is_empty());
        // `setup try --model-example --asr-only` runs without mic or saving a meeting.
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "setup try --model-example --asr-only\n"
        );
    }

    #[gpui::test]
    fn choosing_a_speech_model_persists_only_asr_then_relists(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let data = crate::test_support::test_paths(dir.path()).data_dir;
        let log = dir.path().join("args.log");
        let log_for_fake = log.clone();
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            let command = req.joined();
            if command.starts_with("models use asr synthetic-asr") {
                let mut config = Config::default();
                config.profile.asr = "synthetic-asr".into();
                config.save(&data).unwrap();
            }
            append_line(&log_for_fake, &command);
            Ok(serde_json::json!({
                "models": [
                    {"id": "synthetic-asr", "display_name": "Synthetic ASR", "roles": ["asr"], "state": "installed", "active_for": ["asr"]}
                ],
                "profiles": [{"id": "multilingual", "asr": "synthetic-asr", "active": true}]
            }))
        });
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Models;
                let catalog = state.read(cx).model_catalog().clone();
                catalog.update(cx, |c, cx| {
                    c.set_asr_test_for_tests(
                        AsrTestState::Done(Ok(crate::model_catalog::AsrTestResult {
                            model: "old-asr".into(),
                            transcript: "previous model's example".into(),
                            transcribe_ms: None,
                        })),
                        cx,
                    );
                });
                this.choose_speech_model("synthetic-asr".into(), cx);
                assert!(catalog.read(cx).has_action_in_flight());
                assert_eq!(catalog.read(cx).asr_test(), &AsrTestState::Idle);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |_this, _, cx| {
                let catalog = state.read(cx).model_catalog().read(cx);
                assert!(!catalog.has_action_in_flight());
                assert!(matches!(
                    catalog.role_outcome("asr").map(|result| result.kind),
                    Some(kit::StatusKind::Done)
                ));
                assert!(
                    catalog.loaded() && catalog.error().is_none(),
                    "models not relisted"
                );
                assert!(catalog.list().profiles[0].active);
            })
            .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        window
            .update(cx, |this, _, cx| {
                let catalog = state.read(cx).model_catalog().clone();
                catalog.update(cx, |c, cx| {
                    c.set_asr_test_running_for_tests("synthetic-asr".into(), cancelled.clone(), cx);
                });
                this.choose_speech_model("parakeet-tdt-0.6b-v3".into(), cx);
                assert!(cancelled.load(Ordering::SeqCst));
                assert_eq!(catalog.read(cx).asr_test(), &AsrTestState::Idle);
            })
            .unwrap();
        let log = std::fs::read_to_string(&log).unwrap();
        let mut lines = log.lines();
        assert_eq!(lines.next(), Some("models use asr synthetic-asr"));
        assert!(lines.any(|l| l.starts_with("models list")), "{log}");
    }

    #[gpui::test]
    fn profile_download_pulls_every_model_the_registry_resolved_including_live(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let listing = dir.path().join("list.json");
        let log_for_fake = log.clone();
        let listing_for_fake = listing.clone();
        let row = |id: &str, state: &str| {
            serde_json::json!({"id": id, "roles": [], "license": "MIT",
                "license_verified": true, "bytes": 1024, "state": state})
        };
        let rows = serde_json::json!([
            row("synthetic-vad", "installed"),
            row("synthetic-asr", "installed"),
            row("synthetic-live", "missing"),
            row("synthetic-diar", "installed"),
            row("synthetic-emb", "missing"),
            row("synthetic-unrelated", "missing"),
        ]);
        // The live model is not one of the config's four IDs: only the
        // registry's resolution names it.
        std::fs::write(
            &listing,
            serde_json::json!({"models": rows, "profiles": [],
                "active_speech_profile": {"speech_profile_fingerprint": Config::default().profile.speech_profile_fingerprint()},
                "profile_models": ["synthetic-vad", "synthetic-asr", "synthetic-live",
                                   "synthetic-diar", "synthetic-emb"]})
            .to_string(),
        )
        .unwrap();
        let pulled = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let pulled_for_fake = Arc::clone(&pulled);
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            let words = req.words();
            let w0 = words.first().map(AsRef::as_ref).unwrap_or("");
            let w1 = words.get(1).map(AsRef::as_ref).unwrap_or("");
            let w2 = words.get(2).map(AsRef::as_ref).unwrap_or("");
            append_line(&log_for_fake, &format!("{w0} {w1} {w2}"));
            if w1 == "pull" {
                pulled_for_fake.lock().unwrap().insert(w2.to_owned());
                Ok(serde_json::json!({}))
            } else if w1 == "list" {
                let bytes = std::fs::read(&listing_for_fake)
                    .map_err(|e| CliError::new("io", e.to_string()))?;
                let mut val: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| CliError::new("io", e.to_string()))?;
                let done = pulled_for_fake.lock().unwrap();
                if let Some(arr) = val["models"].as_array_mut() {
                    for row in arr {
                        if row["id"].as_str().is_some_and(|id| done.contains(id)) {
                            row["state"] = serde_json::json!("installed");
                        }
                    }
                }
                Ok(val)
            } else {
                Ok(serde_json::json!({}))
            }
        });
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Models;
                this.load_models(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, window, cx| {
                assert!(this.wants_download(cx));
                this.activate_primary(window, cx);
                assert!(this.advancing);
                assert!(!this.download(cx).read(cx).running());
                assert!(!Step::Models.completed(this.state.read(cx).config()));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.step, Step::Permissions);
                assert!(Step::Models.completed(this.state.read(cx).config()));
                assert!(!this.download(cx).read(cx).running());
                assert!(matches!(
                    this.download(cx).read(cx).status,
                    DownloadStatus::Done(_)
                ));
            })
            .unwrap();
        let pulls: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("models pull"))
            .map(str::to_owned)
            .collect();
        assert_eq!(
            pulls,
            ["models pull synthetic-live", "models pull synthetic-emb"]
        );

        // The registry cannot resolve the profile: an error, and nothing is
        // pulled from a list guessed here.
        std::fs::write(&log, "").unwrap();
        std::fs::write(
            &listing,
            serde_json::json!({"models": rows, "profiles": [],
                "profile_models_error": "ASR model synthetic-asr declares no live_model"})
            .to_string(),
        )
        .unwrap();
        window
            .update(cx, |this, _, cx| this.load_models(cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                this.download_profile(cx);
                assert!(!this.download(cx).read(cx).running());
                let notice = this.profile_notice.as_ref().unwrap();
                assert!(
                    notice
                        .text_in(Locale::EnUs)
                        .contains("declares no live_model")
                );
                for locale in [Locale::FrFr, Locale::PtBr] {
                    assert_eq!(
                        notice.text_in(locale),
                        i18n::t_in(locale, Key::SetupStepsModelsUnknown)
                    );
                }
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            !std::fs::read_to_string(&log)
                .unwrap()
                .contains("models pull"),
            "nothing pulled"
        );
    }

    #[gpui::test]
    fn superseded_capture_is_discarded(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), deps, window, cx));
        window
            .update(cx, |this, _, cx| {
                this.helper = Some(Ok(HelperRoute::Native));
                this.start_capture(CapturePurpose::TryIt, cx);
                // A second start supersedes the first before it opened.
                this.start_capture(CapturePurpose::TryIt, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                let c = this.capture.as_ref().unwrap();
                assert_eq!(c.generation, this.capture_generation);
                assert!(c.running);
                // Leaving the step stops and discards the capture.
                this.go_to(Step::Storage, cx);
                assert!(this.capture.is_none());
            })
            .unwrap();
        // Both sessions were stopped, off the UI thread: the superseded one
        // at once, the other on leaving.
        cx.run_until_parked();
        assert_eq!(mic.stopped.load(Ordering::SeqCst), 2);
    }

    /// Setup records the system's default microphone of the moment, whether
    /// the earlier one was unplugged or only replaced, until the user chooses.
    #[gpui::test]
    fn setup_follows_the_default_microphone_until_one_is_chosen(cx: &mut TestAppContext) {
        struct ChangingMic {
            listed: Mutex<Vec<AudioDevice>>,
            asked: Mutex<Vec<Option<String>>>,
        }
        impl MicCapture for ChangingMic {
            fn devices(&self) -> broscribe_platform::Result<Vec<AudioDevice>> {
                Ok(self.listed.lock().unwrap().clone())
            }
            fn start(
                &self,
                device: Option<&str>,
                sink: broscribe_platform::MicSink,
            ) -> broscribe_platform::Result<Box<dyn CaptureSession>> {
                self.asked.lock().unwrap().push(device.map(str::to_owned));
                FakeMicCapture::new(16_000).start(None, sink)
            }
        }
        let list = |ids: &[&str], default: &str| -> Vec<AudioDevice> {
            ids.iter()
                .map(|id| AudioDevice {
                    id: (*id).to_owned(),
                    name: (*id).to_owned(),
                    is_default: *id == default,
                    input_channels: None,
                    sample_rates: vec![16_000],
                })
                .collect()
        };
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let mic = Arc::new(ChangingMic {
            listed: Mutex::default(),
            asked: Mutex::default(),
        });
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), deps, window, cx));
        // The devices change, the list loads again, and a capture starts.
        let mut record = |devices: Vec<AudioDevice>, choose: Option<&str>| {
            *mic.listed.lock().unwrap() = devices.clone();
            window
                .update(cx, |this, _, cx| {
                    this.helper = Some(Ok(HelperRoute::Native));
                    this.load_devices(cx);
                })
                .unwrap();
            cx.run_until_parked();
            let shown = window
                .update(cx, |this, _, cx| {
                    if let Some(id) = choose {
                        this.device = Some(id.to_owned());
                    }
                    this.start_capture(CapturePurpose::MicCheck, cx);
                    this.shown_mic(&devices)
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |this, _, cx| this.cancel_capture(cx))
                .unwrap();
            (shown, mic.asked.lock().unwrap().pop().unwrap())
        };
        let chosen = |id: &str| (id.to_owned(), Some(id.to_owned()));
        assert_eq!(record(list(&["a", "b"], "a"), None), ("a".into(), None));
        assert_eq!(record(list(&["b"], "b"), None), ("b".into(), None));
        assert_eq!(record(list(&["a", "b"], "a"), None), ("a".into(), None));
        assert_eq!(record(list(&["a", "b"], "a"), Some("b")), chosen("b"));
        assert_eq!(record(list(&["a", "b", "c"], "c"), None), chosen("b"));
    }

    #[test]
    fn cancel_waiting_for_commit_lock_reports_completed_without_kept_audio() {
        use broscribe_core::schema::{
            self, Person, Strength, Voiceprint, VoiceprintSource, Voiceprints,
        };
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let library = Library::open(dir.path().join("lib")).unwrap();
        let mut config = Config::default();
        config.setup.voice_session = Some("enrollment-session".into());
        config.save(&data).unwrap();
        let mut me = Person::new(library.new_person_id(), "Synthetic Person");
        me.is_self = true;
        let print = Voiceprint {
            id: "synthetic-enrollment".into(),
            model: "synthetic".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Enrollment,
                meeting_id: None,
                sha256: Some("a".repeat(64)),
                start: 0.0,
                end: 12.0,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        let cancel_library = library.clone();
        let cancel_data = data.clone();
        let (started, receive) = std::sync::mpsc::channel();
        let cancellation = library
            .write(|tx| {
                tx.save_person(&me)?;
                tx.save_voiceprints(&Voiceprints {
                    schema_version: schema::VOICEPRINTS_SCHEMA_VERSION,
                    person_id: me.id.clone(),
                    embeddings: vec![print],
                    removed_confirmations: Default::default(),
                })?;
                let cancellation = std::thread::spawn(move || {
                    started.send(()).unwrap();
                    invalidate_session(
                        &cancel_library,
                        &cancel_data,
                        "enrollment-session",
                        Some(&BTreeSet::new()),
                    )
                });
                receive.recv().unwrap();
                Ok(cancellation)
            })
            .unwrap();
        assert!(cancellation.join().unwrap().unwrap());
        assert_eq!(Config::load(&data).unwrap().setup.voice_session, None);
        let before = enrollment_ids(&library).unwrap();
        assert!(!invalidate_session(&library, &data, "enrollment-session", Some(&before)).unwrap());
    }

    #[gpui::test]
    fn quit_cancels_setup_runs_after_150ms_when_token_clear_cannot_finish(cx: &mut TestAppContext) {
        let killed = Arc::new(AtomicBool::new(false));
        let observed = killed.clone();
        let dir = tempfile::tempdir().unwrap();
        let runner =
            crate::test_support::runner(dir.path().join("missing"), dir.path().join("library"));
        let task = cx.update(|cx| {
            let deadline = cx.background_executor().timer(QUIT_CANCEL_TIMEOUT);
            cx.spawn(async move |_| {
                finish_setup_quit(futures::future::pending(), deadline, move || {
                    observed.store(true, Ordering::SeqCst);
                    runner.children().cancel_setup_children()
                })
                .await;
            })
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(149));
        cx.run_until_parked();
        assert!(!killed.load(Ordering::SeqCst));
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(killed.load(Ordering::SeqCst));
        task.detach();
    }

    #[gpui::test]
    fn leaving_voice_and_try_steps_cancels_before_preparation(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let deps = fake_deps();
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), deps, window, cx));
        let clip = || Clip {
            samples: vec![0.1; 16_000],
            sample_rate: 16_000,
            clipped: 0,
        };
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Voice;
                this.submit_voice(clip(), None, (String::new(), Vec::new()), cx);
                let cancelled = this.voice_job.as_ref().unwrap().cancelled.clone();
                this.go_to(Step::Storage, cx);
                assert!(cancelled.load(Ordering::SeqCst));
                assert!(this.voice_job.is_none());
                assert_eq!(this.step, Step::Voice);
                this.step = Step::TryIt;
                this.save_try_as_meeting = true;
                this.run_try(clip(), cx);
                let cancelled = this.try_job.as_ref().unwrap().cancelled.clone();
                this.go_to(Step::Storage, cx);
                assert!(cancelled.load(Ordering::SeqCst));
                assert!(this.try_job.is_none());
                assert_eq!(this.try_state, TryState::Idle);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            Config::load(&dir.path().join("data"))
                .unwrap()
                .setup
                .voice_session,
            None
        );
        state.read_with(cx, |state, _| {
            assert!(state.cli().children().is_empty());
            assert!(state.library().list_meeting_dirs().unwrap().is_empty());
        });
    }

    #[gpui::test]
    fn enrollment_needs_a_name_and_valid_fields_at_submit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let deps = fake_deps();
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), deps, window, cx));
        let clip = || Clip {
            samples: vec![0.1; 16_000 * 12],
            sample_rate: 16_000,
            clipped: 0,
        };
        let set = |input: &Entity<InputState>, text: &str, window: &mut Window, cx: &mut App| {
            input.update(cx, |i, cx| i.set_value(text.to_owned(), window, cx));
        };
        window
            .update(cx, |this, window, cx| {
                this.helper = Some(Ok(HelperRoute::Native));
                this.step = Step::Voice;
                this.passage = Some(Ok(synthetic_passage()));
                set(&this.name.clone(), "  ", window, cx);
                this.load_me_exists(cx);
            })
            .unwrap();
        cx.run_until_parked();
        // No typed name, no saved setup name, no Me: reading is refused.
        window
            .update(cx, |this, window, cx| {
                assert_eq!(this.me_exists, Some(false));
                installed_voice_models(this, cx);
                this.start_reading(cx);
                assert_eq!(
                    this.identity_error,
                    Some(IdentityError::Name(
                        "Enter your name to save your voice.".into()
                    ))
                );
                assert!(this.capture.is_none());
                set(&this.name.clone(), "Synthetic Me", window, cx);
                this.identity_error = None;
                this.start_reading(cx);
                assert_eq!(this.identity_error, None);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, window, cx| {
                assert!(this.capture.is_some());
                this.cancel_capture(cx);
                // An email made invalid while reading: the submission is
                // refused with the field error and both recordings are kept.
                accept_reading(this, clip(), cx);
                set(&this.emails.clone(), "not-an-email", window, cx);
                this.captured(CapturePurpose::Confirmation, clip(), Default::default(), cx);
                assert!(matches!(&this.identity_error, Some(IdentityError::Email(m)) if m.contains("email")));
                assert!(this.voice_job.is_none());
                assert!(this.passage_clip.is_some() && this.confirmation_clip.is_some());
            })
            .unwrap();
        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        cx.run_until_parked();
        window
            .update(cx, |this, window, cx| {
                assert_eq!(&*this.name.read(cx).value(), "Synthetic Me");
                assert_eq!(&*this.emails.read(cx).value(), "not-an-email");
                assert!(matches!(&this.identity_error, Some(IdentityError::Email(message))
                    if *message == i18n::fmt(Key::SetupCheckEmail, &[("email", "not-an-email")], cx)));
                assert!(this.passage_clip.is_some() && this.confirmation_clip.is_some());
                // Fixed: the kept recordings go out with the name.
                set(&this.emails.clone(), "me@example.org", window, cx);
                let confirmation = this.confirmation_clip.take();
                this.submit_recordings(confirmation, cx);
                assert!(this.voice_job.is_some());
                assert!(this.passage_clip.is_none() && this.confirmation_clip.is_none());
                this.go_to(Step::Storage, cx);
            })
            .unwrap();
        cx.run_until_parked();
        // A Me person names the enrollment even with the field empty.
        state.read_with(cx, |state, _| {
            let mut me = broscribe_core::schema::Person::new(
                state.library().new_person_id(),
                "Synthetic Person",
            );
            me.is_self = true;
            state.library().write(|tx| tx.save_person(&me)).unwrap();
        });
        window
            .update(cx, |this, window, cx| {
                this.step = Step::Voice;
                set(&this.name.clone(), "", window, cx);
                set(&this.emails.clone(), "", window, cx);
                this.load_me_exists(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.me_exists, Some(true));
                this.identity_error = None;
                this.start_reading(cx);
                assert_eq!(this.identity_error, None);
                this.cancel_capture(cx);
            })
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn stopped_helper_never_falls_back_to_native_capture(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| SetupAssistant::new(state, deps, window, cx));
        window
            .update(cx, |this, _, cx| {
                this.helper = Some(Ok(HelperRoute::Stopped));
                this.start_capture(CapturePurpose::TryIt, cx);
                assert!(this.capture.is_none());
                assert!(this.capture_error.is_some());
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(mic.stopped.load(Ordering::SeqCst), 0);
        assert!(mic.started.lock().unwrap().is_empty());
    }

    #[gpui::test]
    fn optional_accessibility_requests_trust_only_on_action(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeAppUiReader;
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let deps = fake_deps();
        let reader = Arc::new(FakeAppUiReader::default());
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| SetupAssistant::new(state, deps, window, cx));
        window
            .update(cx, |this, _, cx| {
                this.accessibility = reader.clone();
                this.accessibility_trusted = false;
                assert_eq!(reader.trust_requests.load(Ordering::SeqCst), 0);
                this.request_accessibility(cx);
                assert!(this.accessibility_trusted);
                assert_eq!(reader.trust_requests.load(Ordering::SeqCst), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn microphone_peaks_explain_a_silent_mix_and_clear_on_failure(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(crate::ui::theme::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
        window
            .update(cx, |this, _, cx| {
                let capture = ActiveCapture::new(1, CapturePurpose::MicCheck, None, None);
                let meter = capture.input_meter.as_ref().unwrap();
                let mut writer = meter.prepare(2, 16_000).unwrap();
                writer.observe(&[0.5, -0.5], None, |s| s);
                capture.shared.push(&MicChunk::new(vec![0.0; 320], 16_000));
                this.capture = Some(ActiveCapture {
                    running: true,
                    ..capture
                });
                this.stop_capture(cx);
                assert_eq!(
                    this.mic_check.outcome,
                    Some(Outcome::Invalid(Key::SetupMicMixSilent))
                );
                assert_eq!(this.mic_check.peaks.len(), 2);
                let check = |samples| Clip {
                    samples,
                    sample_rate: 16_000,
                    clipped: 0,
                };
                let input = || SampleInput {
                    channel: InputChannel::Selected(2.try_into().unwrap()),
                    ..Default::default()
                };
                for (peaks, key) in [
                    ([-6., -160.], Key::SetupMicChannelSilent),
                    ([-160., -6.], Key::FeedbackAgentSilence),
                ] {
                    this.mic_check.peaks = peaks.into();
                    this.captured(CapturePurpose::MicCheck, check(vec![0.; 320]), input(), cx);
                    assert_eq!(this.mic_check.outcome, Some(Outcome::Invalid(key)));
                }
                this.captured(CapturePurpose::MicCheck, check(vec![]), input(), cx);
                assert_eq!(this.mic_check.channel, InputChannel::Average);
                assert!(matches!(this.mic_check.outcome, Some(Outcome::NoAudio(_))));
                assert!(this.mic_check.peaks.is_empty());
                this.mic_check.peaks = vec![-6., -6.];
                this.capture_failed_for(
                    CapturePurpose::MicCheck,
                    Outcome::Invalid(Key::FeedbackAgentMicStopped),
                    cx,
                );
                assert!(this.mic_check.peaks.is_empty());
            })
            .unwrap();
    }

    #[test]
    fn microphone_peaks_keep_the_input_numbers_when_ranked() {
        assert!(mic_peaks_in(Locale::EnUs, &[-6.0]).is_none());
        let peaks = [-160., -3.2, -11., -12., -13., -14., -15., -16., -6.];
        let line = mic_peaks_in(Locale::PtBr, &peaks).unwrap();
        assert!(
            line.contains("Canal 2 (−3 dBFS) · Canal 9 (−6 dBFS)"),
            "{line}"
        );
        assert!(!line.contains("Canal 1 ("));
    }

    #[test]
    fn helper_capture_routes_purpose_and_bound_then_consumes_private_sample() {
        let cache = tempfile::tempdir().unwrap();
        for (index, (purpose, wire_purpose, seconds)) in [
            (CapturePurpose::MicCheck, "audio_check", 2),
            (CapturePurpose::Passage, "enrollment", 45),
            (
                CapturePurpose::Confirmation,
                "enrollment",
                CONFIRM_MAX_CAPTURE_S,
            ),
            (CapturePurpose::TryIt, "try_it", 25),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = cache
                .path()
                .join("helper-capture")
                .join(format!("sample-{index}"));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("sample.wav");
            write_private_file(&path, &wav_bytes(&[0.0, 0.5, -0.5], 16_000)).unwrap();
            // The helper names the pinned device it opened, or null for the
            // system default input.
            let pinned = (index % 2 == 1).then(|| format!("synthetic-usb-{index}"));
            let HelperSample { clip, input, peaks } = capture_helper_sample(
                purpose,
                "synthetic".into(),
                cache.path(),
                |call, timeout| {
                    assert_eq!(
                        call,
                        Call::CaptureSample {
                            session: "synthetic".into(),
                            seconds: seconds as f64,
                            purpose: wire_purpose.into(),
                        }
                    );
                    assert_eq!(timeout, Duration::from_secs(seconds + 10));
                    Ok(serde_json::json!({
                        "path": path,
                        "sample_rate": 16_000,
                        "device_id": pinned,
                        "device_name": "Acorn microphone",
                        "input_channel": (purpose == CapturePurpose::MicCheck).then_some(serde_json::json!({"selected": 2})),
                        "channel_peaks_dbfs": (purpose == CapturePurpose::MicCheck).then_some([-47.5, -6.0]),
                    }))
                },
            )
            .unwrap();
            let SampleInput {
                device,
                name,
                channel,
            } = input;
            assert_eq!(device, pinned);
            assert_eq!(name.as_deref(), Some("Acorn microphone"));
            if purpose == CapturePurpose::MicCheck {
                assert_eq!(peaks, [-47.5, -6.0]);
                assert_eq!(channel, InputChannel::Selected(2.try_into().unwrap()));
            } else {
                assert_eq!(channel, InputChannel::Average);
                assert!(peaks.is_empty());
            }
            assert_eq!(clip.sample_rate, 16_000);
            assert_eq!(clip.samples.len(), 3);
            assert!((clip.samples[1] - 0.5).abs() < 0.001);
            assert!(!dir.exists());
        }
    }

    #[test]
    fn invalid_helper_path_never_removes_unrelated_files() {
        let cache = tempfile::tempdir().unwrap();
        let path = cache.path().join("unrelated.wav");
        write_private_file(&path, &wav_bytes(&[0.0], 16_000)).unwrap();
        assert!(helper_clip(serde_json::json!({"path": path}), cache.path()).is_err());
        assert!(path.is_file());
    }

    #[test]
    fn recording_readiness_requires_boolean_success() {
        for ready in [
            serde_json::json!("true"),
            serde_json::json!(1),
            serde_json::Value::Null,
        ] {
            let result = reading_check(&serde_json::json!({
                "ready": ready,
                "usable_parts": 5,
                "required_parts": 4,
                "checks": {"warnings": []}
            }));
            assert!(!result.ready);
        }
    }

    /// A synthetic `broscribe` for `setup voice --check-recording`: it takes
    /// a private copy under `setup-capture/<session>` (0600 on Unix), logs
    /// the flags and answers with `answer.json`.
    fn reading_check_cli(dir: &Path) -> impl FakeCliFn {
        let log = dir.join("args.log");
        let answer = dir.join("answer.json");
        move |req, _| {
            let words = req.words();
            let copy = Path::new(words.get(4).map(AsRef::as_ref).unwrap_or(""));
            let session = words.get(6).map(AsRef::as_ref).unwrap_or("");
            let ok_path = copy.file_name().and_then(|n| n.to_str()) == Some("passage.wav")
                && copy
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some(session)
                && copy
                    .parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("setup-capture");
            if !ok_path {
                return cli_result_raw(9, b"");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let ok_mode = std::fs::metadata(copy)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o777 == 0o600);
                if !ok_mode {
                    return cli_result_raw(9, b"");
                }
            }
            let w = |i: usize| words.get(i).map(AsRef::as_ref).unwrap_or("");
            append_line(
                &log,
                &format!("{} {} {} {} {}", w(0), w(1), w(2), w(3), w(5)),
            );
            let bytes = std::fs::read(&answer).map_err(|e| CliError::new("io", e.to_string()))?;
            cli_result_raw(0, &bytes)
        }
    }

    fn synthetic_passage() -> Passage {
        Passage {
            lang: "en".into(),
            text: "synthetic reading".into(),
            confirmation: "synthetic phrase".into(),
        }
    }

    const CHECK_LOG_LINE: &str = "setup voice --check-recording --from-file --session\n";

    #[gpui::test]
    fn first_reading_check_gates_the_phrase_until_ready(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), reading_check_cli(dir.path()));
        let cache = state.read_with(cx, |s, _| s.paths().cache_dir.join(CAPTURE_DIR));
        let answer = |v: serde_json::Value| {
            std::fs::write(dir.path().join("answer.json"), v.to_string()).unwrap();
        };
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), deps, window, cx));
        // The launch sweep of orphaned capture folders runs first.
        cx.run_until_parked();
        let clip = || Clip {
            samples: vec![0.1; 16_000 * 20],
            sample_rate: 16_000,
            clipped: 0,
        };
        let quiet_short = vec!["low_level".to_owned(), "short_speech".to_owned()];
        answer(serde_json::json!({
            "ready": false, "usable_parts": 2, "required_parts": 4,
            "checks": {
                "duration_s": 20.0, "speech_s": 7.96, "speech_rms_dbfs": -44.0,
                "noise_rms_dbfs": -62.0, "noise_reference_s": 2.0,
                "snr_db": 18.0, "clipped_fraction": 0.0,
                "warnings": quiet_short
            }
        }));
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Voice;
                this.helper = Some(Ok(HelperRoute::Native));
                this.passage = Some(Ok(synthetic_passage()));
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                // Checking: still recording 1, no phrase and no way past it.
                assert_eq!(this.voice_stage(), VoiceStage::Checking);
                assert!(!this.voice_stage().shows_phrase());
                assert!(this.passage_clip.is_none());
                this.record_phrase(cx);
                assert!(this.capture.is_none());
                this.submit_recordings(None, cx);
                assert!(this.voice_job.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(
                    this.reading_feedback,
                    Some(ReadingFeedback::NotReady {
                        speech_s: Some(7.96),
                        warnings: quiet_short.clone()
                    })
                );
                assert_eq!(this.voice_stage(), VoiceStage::Start);
                assert!(!this.voice_stage().shows_phrase());
                assert!(this.passage_clip.is_none());
                // Actionable, with the translated warnings and the quiet hint.
                let lines =
                    reading_feedback_lines(Locale::EnUs, this.reading_feedback.as_ref().unwrap());
                assert_eq!(
                    lines,
                    [
                        (
                            true,
                            format!(
                                "The first recording contained 7.9 s of detected speech. {}",
                                i18n::t_in(Locale::EnUs, Key::SetupVoiceNotReady)
                            )
                        ),
                        (true, warning_text(Locale::EnUs, "low_level").to_owned()),
                        (true, warning_text(Locale::EnUs, "short_speech").to_owned()),
                        (
                            false,
                            i18n::t_in(Locale::EnUs, Key::SetupVoiceQuietHint).to_owned()
                        ),
                    ]
                );
                this.record_phrase(cx);
                this.submit_recordings(None, cx);
                assert!(this.capture.is_none() && this.voice_job.is_none());
                // Ready but quiet: the phrase comes next, the warning stays
                // non-fatal and still suggests recording 1 again.
                answer(serde_json::json!({
                    "ready": true, "usable_parts": 4, "required_parts": 4,
                    "checks": {"warnings": ["low_level"]}
                }));
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                assert_eq!(this.voice_stage(), VoiceStage::Checking);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.voice_stage(), VoiceStage::Phrase);
                assert!(this.voice_stage().shows_phrase());
                assert!(this.first_recording_ready());
                assert_eq!(this.passage_clip, Some(clip()));
                assert_eq!(
                    reading_feedback_lines(Locale::EnUs, this.reading_feedback.as_ref().unwrap()),
                    [
                        (true, warning_text(Locale::EnUs, "low_level").to_owned()),
                        (
                            false,
                            i18n::t_in(Locale::EnUs, Key::SetupVoiceQuietHint).to_owned()
                        ),
                    ]
                );
                // An operational failure keeps the user on recording 1.
                answer(serde_json::json!({
                    "error": {"code": "synthetic", "message": "synthetic check failure"}
                }));
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                assert!(this.passage_clip.is_none());
                assert_eq!(this.voice_stage(), VoiceStage::Checking);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(
                    this.reading_feedback,
                    Some(ReadingFeedback::Failed(SetupCause::Command(
                        CliError::answered("synthetic", "synthetic check failure")
                    )))
                );
                assert_eq!(this.voice_stage(), VoiceStage::Start);
                assert!(this.passage_clip.is_none());
                this.record_phrase(cx);
                this.submit_recordings(None, cx);
                assert!(this.capture.is_none() && this.voice_job.is_none());
            })
            .unwrap();
        // Three checks, each on a private copy whose folder is gone again.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args.log")).unwrap(),
            CHECK_LOG_LINE.repeat(3)
        );
        assert_eq!(std::fs::read_dir(&cache).map(|d| d.count()).unwrap_or(0), 0);
        state.read_with(cx, |s, _| assert!(s.cli().children().is_empty()));
        assert!(mic.started.lock().unwrap().is_empty());
        // The check never writes an enrollment token.
        assert_eq!(
            Config::load(&dir.path().join("data"))
                .unwrap()
                .setup
                .voice_session,
            None
        );
    }

    #[gpui::test]
    fn cancelled_or_replaced_reading_checks_never_answer(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), reading_check_cli(dir.path()));
        let cache = state.read_with(cx, |s, _| s.paths().cache_dir.join(CAPTURE_DIR));
        let ready = serde_json::json!({
            "ready": true, "usable_parts": 4, "required_parts": 4, "checks": {"warnings": []}
        });
        std::fs::write(dir.path().join("answer.json"), ready.to_string()).unwrap();
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        cx.run_until_parked();
        let clip = || Clip {
            samples: vec![0.1; 16_000 * 20],
            sample_rate: 16_000,
            clipped: 0,
        };
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Voice;
                this.passage = Some(Ok(synthetic_passage()));
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                let first = this.reading_check.as_ref().unwrap().generation;
                let first_cancelled = this.reading_check.as_ref().unwrap().cancelled.clone();
                // Cancel while checking: a late success is ignored.
                this.discard_recordings(cx);
                assert!(first_cancelled.load(Ordering::SeqCst));
                assert_eq!(this.voice_stage(), VoiceStage::Start);
                this.reading_checked(first, clip(), Ok(ready.clone()), cx);
                assert!(this.passage_clip.is_none() && this.reading_feedback.is_none());
                // A new recording replaces a check still running.
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                let second = this.reading_check.as_ref().unwrap().generation;
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                this.reading_checked(second, clip(), Ok(ready.clone()), cx);
                assert_eq!(this.voice_stage(), VoiceStage::Checking);
                assert!(this.passage_clip.is_none() && this.reading_feedback.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.voice_stage(), VoiceStage::Phrase);
                // Leaving the step while checking: the check is dropped and
                // the step changes only after its child is gone.
                this.captured(CapturePurpose::Passage, clip(), Default::default(), cx);
                this.go_to(Step::Storage, cx);
                assert!(this.reading_check.is_none() && this.passage_clip.is_none());
                assert_eq!(this.step, Step::Voice);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.step, Step::Storage);
                assert!(this.passage_clip.is_none() && this.reading_feedback.is_none());
            })
            .unwrap();
        // Cancelled checks never started a child; only the kept one ran.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args.log")).unwrap(),
            CHECK_LOG_LINE
        );
        assert_eq!(std::fs::read_dir(&cache).map(|d| d.count()).unwrap_or(0), 0);
        state.read_with(cx, |s, _| assert!(s.cli().children().is_empty()));
    }

    #[test]
    fn killed_reading_check_child_is_reaped_before_its_copy_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        // A real OS child that writes a readiness marker then sleeps until its
        // contained process tree is killed and reaped.
        let ready = dir.path().join("child-ready");
        let ready_sh = ready.to_str().unwrap().replace('\'', "'\\''");
        let cli_path = crate::test_support::write_cli(
            &dir.path().join("synthetic-cli"),
            &format!(": > '{ready_sh}'\nexec sleep 60\n"),
            &format!(
                "fx_touch {};Start-Sleep 60",
                crate::test_support::ps_path(&ready)
            ),
        );
        let cli = crate::test_support::runner(cli_path, dir.path().join("lib"));
        let cache = dir.path().join("cache");
        let session = unique_name("check", 1);
        let session_dir = cache.join(CAPTURE_DIR).join(&session);
        let cancelled = Arc::new(AtomicBool::new(false));
        let clip = Clip {
            samples: vec![0.1; 1_600],
            sample_rate: 16_000,
            clipped: 0,
        };
        let worker = {
            let (cli, cache, session, clip, cancelled) = (
                cli.clone(),
                cache.clone(),
                session.clone(),
                clip.clone(),
                cancelled.clone(),
            );
            std::thread::spawn(move || run_reading_check(&cli, &cache, &session, clip, cancelled))
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the check child never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!cli.children().is_empty());
        // Unix permission bits are platform-specific; cancellation, reaping
        // and removal of the actual copy are checked on every platform.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&session_dir), 0o700);
            assert_eq!(mode(&session_dir.join("passage.wav")), 0o600);
        }
        let cancel_started = Instant::now();
        cancelled.store(true, Ordering::SeqCst);
        // Its own flag stops it: the run kills and reaps only its child,
        // then removes the copy, before returning.
        let (returned, result) = worker.join().unwrap();
        assert!(
            cancel_started.elapsed() < Duration::from_secs(30),
            "cancelling the check child took too long"
        );
        assert!(cli.children().is_empty());
        assert!(!session_dir.exists());
        // The original clip comes back; the stopped child's reply is a cancel error.
        assert_eq!(returned, clip);
        let error = result.unwrap_err();
        for locale in Locale::ALL {
            assert_eq!(
                error.text_in(locale),
                i18n::t_in(locale, Key::FeedbackCauseCanceled)
            );
        }
    }

    fn unconfirmed_reply() -> serde_json::Value {
        serde_json::json!({
            "committed": false,
            "reason": "confirmation_unconfirmed",
            "confirmation_issue": "below_threshold",
            "confirmation": {
                "score": 0.8, "threshold": 0.9, "method": "calibrated", "passed": false
            },
            "checks": {"warnings": ["low_level"]},
            "confirmation_checks": {"speech_s": 12.5, "warnings": ["noisy", "short_speech"]},
            "confirmation_min_speech_s": 8.0,
            "model": "synthetic-embedder",
            "voiceprints": 0,
            "enrollment_file": null
        })
    }

    #[test]
    fn unconfirmed_reports_parse_only_when_typed_and_complete() {
        let below = PhraseComparison {
            score: Some(0.8),
            threshold: Some(0.9),
            method: Some("calibrated".into()),
        };
        assert_eq!(
            voice_outcome(&unconfirmed_reply()),
            VoiceOutcome::Unconfirmed(Unconfirmed {
                issue: ConfirmationIssue::BelowThreshold(below.clone()),
                reading_warnings: vec!["low_level".into()],
                // The phrase never gets the reading's ten-second warning.
                phrase_warnings: vec!["noisy".into()],
            })
        );
        // Too short to compare: the reply's own detected speech and minimum,
        // no score at all, and none is invented.
        let mut short = unconfirmed_reply();
        short["confirmation_issue"] = "too_short".into();
        short["confirmation"] = serde_json::Value::Null;
        short["confirmation_checks"]["speech_s"] = serde_json::json!(7.96);
        short["confirmation_checks"]["warnings"] = serde_json::json!(["short_speech", "low_level"]);
        let VoiceOutcome::Unconfirmed(u) = voice_outcome(&short) else {
            panic!("too short is a typed report");
        };
        assert_eq!(
            u.issue,
            ConfirmationIssue::TooShort {
                speech_s: 7.96,
                min_speech_s: CONFIRM_MIN_SPEECH_S
            }
        );
        assert_eq!(u.phrase_warnings, ["low_level"]);
        assert_eq!(u.reading_warnings, ["low_level"]);
        // The only numbers shown are the detected speech (rounded down, so
        // it never reads as the minimum), the minimum and the retry target.
        let numbers = |u: &Unconfirmed| -> BTreeSet<String> {
            unconfirmed_lines(Locale::EnUs, u)
                .iter()
                .flat_map(|(_, l)| {
                    l.split(|c: char| !c.is_ascii_digit() && c != '.')
                        .map(|n| n.trim_matches('.').to_owned())
                        .filter(|n| !n.is_empty())
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let target = CONFIRM_TARGET_CAPTURE_S.to_string();
        assert_eq!(
            numbers(&u),
            BTreeSet::from(["7.9".to_owned(), "8".to_owned(), target.clone()])
        );
        assert!(unconfirmed_lines(Locale::PtBr, &u)[0].1.contains("7,9 s"));
        assert!(
            unconfirmed_lines(Locale::FrFr, &u)[0]
                .1
                .contains("7,9\u{a0}s")
        );
        // Exactly the minimum is enough speech: never too short.
        let mut exact = short.clone();
        exact["confirmation_checks"]["speech_s"] = CONFIRM_MIN_SPEECH_S.into();
        assert_eq!(voice_outcome(&exact), VoiceOutcome::Incomplete);
        // Enough speech the model could not use: distinct, still no score.
        exact["confirmation_issue"] = "unusable".into();
        let VoiceOutcome::Unconfirmed(u) = voice_outcome(&exact) else {
            panic!("unusable is a typed report");
        };
        assert_eq!(
            u.issue,
            ConfirmationIssue::Unusable {
                speech_s: CONFIRM_MIN_SPEECH_S,
                min_speech_s: CONFIRM_MIN_SPEECH_S
            }
        );
        assert_eq!(
            numbers(&u),
            BTreeSet::from(["8.0".to_owned(), "8".to_owned(), target])
        );
        // A missing score reads as missing, never as zero.
        let mut unscored = unconfirmed_reply();
        unscored["confirmation"]
            .as_object_mut()
            .unwrap()
            .remove("score");
        let VoiceOutcome::Unconfirmed(u) = voice_outcome(&unscored) else {
            panic!("a missing score keeps the typed report");
        };
        let ConfirmationIssue::BelowThreshold(c) = &u.issue else {
            panic!("below threshold");
        };
        assert_eq!(c.score, None);
        let summary = &unconfirmed_lines(Locale::EnUs, &u)[0].1;
        assert!(summary.contains("confirmation reading"), "{summary}");
        assert_eq!(c.details(Locale::EnUs), None);
        assert!(!summary.contains("0.00"), "{summary}");
        // Incomplete or contradictory reports offer no recovery.
        for edit in [
            ("committed", serde_json::json!(true)),
            ("checks", serde_json::json!({})),
            ("confirmation_checks", serde_json::Value::Null),
            ("confirmation_issue", serde_json::json!("other")),
            ("confirmation", serde_json::Value::Null),
            (
                "confirmation",
                serde_json::json!({"score": 0.95, "threshold": 0.9, "passed": true}),
            ),
            ("confirmation_min_speech_s", serde_json::Value::Null),
            ("confirmation_min_speech_s", serde_json::json!("8")),
            // Another minimum than the one the instruction names.
            ("confirmation_min_speech_s", serde_json::json!(5.0)),
        ] {
            let mut v = unconfirmed_reply();
            v[edit.0] = edit.1;
            assert_eq!(voice_outcome(&v), VoiceOutcome::Incomplete, "{v}");
        }
        // Missing, invalid or contradictory detected speech, for every issue.
        for (issue, speech) in [
            ("below_threshold", serde_json::Value::Null),
            ("below_threshold", serde_json::json!("12.5")),
            ("below_threshold", serde_json::json!(-1.0)),
            // A comparison never runs on less than the minimum.
            ("below_threshold", serde_json::json!(7.9)),
            ("too_short", serde_json::Value::Null),
            ("too_short", serde_json::json!(-0.5)),
            ("too_short", serde_json::json!(12.5)),
            ("unusable", serde_json::Value::Null),
            ("unusable", serde_json::json!(7.9)),
        ] {
            let mut v = if issue == "below_threshold" {
                unconfirmed_reply()
            } else {
                let mut v = short.clone();
                v["confirmation_issue"] = issue.into();
                v
            };
            v["confirmation_checks"]["speech_s"] = speech;
            assert_eq!(voice_outcome(&v), VoiceOutcome::Incomplete, "{v}");
        }
        let mut missing = unconfirmed_reply();
        missing["confirmation_checks"]
            .as_object_mut()
            .unwrap()
            .remove("speech_s");
        assert!(matches!(voice_outcome(&missing), VoiceOutcome::Incomplete));
        // An unusable confirmation never carries a score.
        let mut scored = exact.clone();
        scored["confirmation"] = serde_json::json!({"score": 0.5, "passed": false});
        assert!(matches!(voice_outcome(&scored), VoiceOutcome::Incomplete));
        let mut boxed = short.clone();
        boxed["confirmation"] = serde_json::json!({"score": 0.5});
        assert!(matches!(voice_outcome(&boxed), VoiceOutcome::Incomplete));
        // A superseded session stays a cancellation.
        assert_eq!(
            voice_outcome(&serde_json::json!({
                "committed": false, "reason": "session_superseded",
                "checks": {"warnings": []}, "confirmation": null
            })),
            VoiceOutcome::Cancelled
        );
        // Saved without the phrase: skipped, never shown as matched.
        let VoiceOutcome::Enrolled { confirmation, .. } = voice_outcome(&serde_json::json!({
            "committed": true, "voiceprints": 4, "enrollment_file": null,
            "checks": {"warnings": []}, "confirmation": null
        })) else {
            panic!("committed");
        };
        assert_eq!(confirmation, None);
        assert_eq!(
            enrolled_confirmation_line(Locale::EnUs, None),
            "The optional confirmation reading was skipped. Only the first reading was used."
        );
    }

    /// A synthetic `broscribe` for `setup voice --from-file`: it checks the
    /// private session path, logs flags, captures the submitted WAV bytes
    /// and answers with `answer.json`. Cancel commands answer `{}`.
    fn voice_cli(dir: &Path) -> impl FakeCliFn {
        let log = dir.join("voice-args.log");
        let capture_dir = dir.to_path_buf();
        let answer = dir.join("answer.json");
        move |req, _| {
            let words = req.words();
            if words.first().map(AsRef::as_ref) != Some("setup")
                || words.get(1).map(AsRef::as_ref) != Some("voice")
            {
                return Ok(serde_json::json!({}));
            }
            let mut passage = "";
            let mut session = "";
            let mut prev = "";
            let mut flags = String::new();
            for a in &words {
                let a: &str = a.as_ref();
                match prev {
                    "--from-file" => passage = a,
                    "--session" => session = a,
                    _ => {}
                }
                if a.starts_with("--") {
                    flags.push(' ');
                    flags.push_str(a);
                }
                prev = a;
            }
            let passage_path = Path::new(passage);
            let ok_path = passage_path.file_name().and_then(|n| n.to_str()) == Some("passage.wav")
                && passage_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some(session)
                && passage_path
                    .parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("setup-capture");
            if !ok_path {
                return cli_result_raw(9, b"");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let ok_mode = std::fs::metadata(passage_path)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o777 == 0o600);
                if !ok_mode {
                    return cli_result_raw(9, b"");
                }
            }
            append_line(&log, &flags);
            let mut idx = 0usize;
            let dest = loop {
                let candidate = capture_dir.join(format!("passage-copy-{idx}.wav"));
                if !candidate.exists() {
                    break candidate;
                }
                idx += 1;
            };
            std::fs::copy(passage_path, dest).map_err(|e| CliError::new("io", e.to_string()))?;
            let bytes = std::fs::read(&answer).map_err(|e| CliError::new("io", e.to_string()))?;
            cli_result_raw(0, &bytes)
        }
    }

    fn synthetic_reading() -> Clip {
        Clip {
            samples: (0..16_000 * 20)
                .map(|i| ((i % 160) as f32 / 160.0 - 0.5) * 0.2)
                .collect(),
            sample_rate: 16_000,
            clipped: 0,
        }
    }

    /// Holds the synthetic reading as recording 1 and submits it with a
    /// synthetic phrase, as recording the phrase does.
    fn submit_with_phrase(
        this: &mut SetupAssistant,
        window: &mut Window,
        cx: &mut Context<SetupAssistant>,
    ) {
        this.step = Step::Voice;
        this.helper = Some(Ok(HelperRoute::Native));
        this.passage = Some(Ok(synthetic_passage()));
        let name = this.name.clone();
        name.update(cx, |i, cx| i.set_value("Synthetic Me", window, cx));
        accept_reading(this, synthetic_reading(), cx);
        let phrase = Clip {
            samples: vec![0.05; 16_000 * 3],
            sample_rate: 16_000,
            clipped: 0,
        };
        this.captured(CapturePurpose::Confirmation, phrase, Default::default(), cx);
        assert_eq!(this.voice_stage(), VoiceStage::Processing);
        assert!(this.passage_clip.is_none());
    }

    fn assert_held_after_unconfirmed(this: &SetupAssistant) {
        assert!(
            matches!(this.voice_outcome, Some(VoiceOutcome::Unconfirmed(_))),
            "{:?}",
            this.voice_outcome
        );
        // The original recording 1, ready with the reply's reading warnings
        // only (not the phrase's).
        assert_eq!(this.passage_clip, Some(synthetic_reading()));
        assert_eq!(
            this.reading_feedback,
            Some(ReadingFeedback::Ready {
                warnings: vec!["low_level".into()]
            })
        );
        assert_eq!(this.voice_stage(), VoiceStage::Phrase);
        assert!(this.voice_job.is_none() && this.confirmation_clip.is_none());
    }

    #[gpui::test]
    fn inconclusive_phrase_keeps_the_first_reading_until_an_explicit_choice(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), voice_cli(dir.path()));
        let cache = state.read_with(cx, |s, _| s.paths().cache_dir.join(CAPTURE_DIR));
        let data = dir.path().join("data");
        let answer = |v: serde_json::Value| {
            std::fs::write(dir.path().join("answer.json"), v.to_string()).unwrap();
        };
        let log = || std::fs::read_to_string(dir.path().join("voice-args.log")).unwrap();
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), deps, window, cx));
        cx.run_until_parked();
        answer(unconfirmed_reply());
        window.update(cx, submit_with_phrase).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| assert_held_after_unconfirmed(this))
            .unwrap();
        // Nothing was saved: no Me, no completed step, no token, no files.
        let nothing_saved = |cx: &mut TestAppContext| {
            let config = Config::load(&data).unwrap();
            assert_eq!(config.setup.voice_session, None);
            assert!(!config.setup.completed_steps.iter().any(|s| s == "voice"));
            state.read_with(cx, |s, _| {
                assert!(s.library().list_people().unwrap().is_empty());
                assert!(s.cli().children().is_empty());
            });
            assert_eq!(std::fs::read_dir(&cache).map(|d| d.count()).unwrap_or(0), 0);
        };
        nothing_saved(cx);
        assert!(mic.started.lock().unwrap().is_empty());
        // Retry confirmation only, after each kind of report: the microphone
        // records the confirmation reading, never the reading again. Too
        // short and unusable keep the reply's own seconds and offer the same
        // choices without a score.
        let mut too_short = unconfirmed_reply();
        too_short["confirmation_issue"] = "too_short".into();
        too_short["confirmation"] = serde_json::Value::Null;
        too_short["confirmation_checks"]["speech_s"] = serde_json::json!(3.0);
        let mut unusable = too_short.clone();
        unusable["confirmation_issue"] = "unusable".into();
        unusable["confirmation_checks"]["speech_s"] = serde_json::json!(9.5);
        let below = PhraseComparison {
            score: Some(0.8),
            threshold: Some(0.9),
            method: Some("calibrated".into()),
        };
        for (attempt, (reply, issue)) in [
            (
                unconfirmed_reply(),
                ConfirmationIssue::BelowThreshold(below),
            ),
            (
                too_short,
                ConfirmationIssue::TooShort {
                    speech_s: 3.0,
                    min_speech_s: CONFIRM_MIN_SPEECH_S,
                },
            ),
            (
                unusable,
                ConfirmationIssue::Unusable {
                    speech_s: 9.5,
                    min_speech_s: CONFIRM_MIN_SPEECH_S,
                },
            ),
        ]
        .into_iter()
        .enumerate()
        {
            answer(reply);
            window
                .update(cx, |this, _, cx| {
                    installed_voice_models(this, cx);
                    this.record_phrase(cx);
                    assert_eq!(
                        this.capture.as_ref().map(|c| c.purpose),
                        Some(CapturePurpose::Confirmation)
                    );
                    assert_eq!(this.voice_outcome, None);
                    assert_eq!(this.passage_clip, Some(synthetic_reading()));
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |this, _, cx| this.stop_capture(cx))
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |this, _, _| {
                    assert_held_after_unconfirmed(this);
                    let Some(VoiceOutcome::Unconfirmed(u)) = &this.voice_outcome else {
                        unreachable!("held after an unconfirmed report");
                    };
                    assert_eq!(u.issue, issue);
                })
                .unwrap();
            nothing_saved(cx);
            assert_eq!(mic.started.lock().unwrap().len(), attempt + 1);
        }
        // Save first reading without confirmation: the normal skip
        // submission of the same recording 1, with no phrase.
        answer(serde_json::json!({
            "committed": true, "person_id": "synthetic", "model": "synthetic-embedder",
            "voiceprints": 4, "enrollment_file": null,
            "checks": {"warnings": ["low_level"]}, "confirmation": null
        }));
        window
            .update(cx, |this, _, cx| {
                this.submit_recordings(None, cx);
                assert_eq!(this.voice_stage(), VoiceStage::Processing);
                assert!(this.passage_clip.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert!(
                    matches!(
                        &this.voice_outcome,
                        Some(VoiceOutcome::Enrolled {
                            confirmation: None,
                            ..
                        })
                    ),
                    "{:?}",
                    this.voice_outcome
                );
                assert!(this.passage_clip.is_none());
            })
            .unwrap();
        let log = log();
        let runs: Vec<&str> = log.lines().collect();
        assert_eq!(runs.len(), 5, "{log}");
        for run in &runs[..4] {
            assert!(run.contains(" --confirm-file") && run.contains(" --report-unconfirmed"));
        }
        assert!(!runs[4].contains(" --confirm-file") && !runs[4].contains(" --report-unconfirmed"));
        // Every run got recording 1 itself.
        let expected = wav_bytes(&synthetic_reading().samples, 16_000);
        for run in 0..5 {
            let submitted =
                std::fs::read(dir.path().join(format!("passage-copy-{run}.wav"))).unwrap();
            assert_eq!(submitted, expected, "run {run} must receive recording 1");
        }
        assert_eq!(mic.started.lock().unwrap().len(), 3);
        assert_eq!(std::fs::read_dir(&cache).map(|d| d.count()).unwrap_or(0), 0);
        assert_eq!(Config::load(&data).unwrap().setup.voice_session, None);
    }

    #[gpui::test]
    fn inconclusive_reading_is_dropped_on_leave_close_cancel_or_supersede(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_fake_cli(cx, dir.path(), voice_cli(dir.path()));
        let cache = state.read_with(cx, |s, _| s.paths().cache_dir.join(CAPTURE_DIR));
        let answer = |v: serde_json::Value| {
            std::fs::write(dir.path().join("answer.json"), v.to_string()).unwrap();
        };
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        cx.run_until_parked();
        answer(unconfirmed_reply());
        let dropped = |this: &SetupAssistant| {
            assert!(this.passage_clip.is_none() && this.reading_feedback.is_none());
            assert!(!matches!(
                this.voice_outcome,
                Some(VoiceOutcome::Unconfirmed(_))
            ));
        };
        // Leaving the step.
        window.update(cx, submit_with_phrase).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_held_after_unconfirmed(this);
                this.go_to(Step::Storage, cx);
                dropped(this);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| assert_eq!(this.step, Step::Storage))
            .unwrap();
        // Closing: dropped at once, even before `Closed` is delivered.
        window.update(cx, submit_with_phrase).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_held_after_unconfirmed(this);
                this.close(cx);
                dropped(this);
            })
            .unwrap();
        cx.run_until_parked();
        // Explicit discard must not keep audio when edited fields are invalid.
        window.update(cx, submit_with_phrase).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, window, cx| {
                assert_held_after_unconfirmed(this);
                this.emails.update(cx, |input, cx| {
                    input.set_value("invalid-email", window, cx);
                });
                this.discard_and_read_again(cx);
                dropped(this);
                assert!(this.capture.is_none());
                assert!(matches!(this.identity_error, Some(IdentityError::Email(_))));
                this.emails.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        // Cancelled: a late reply of the cancelled job restores nothing.
        window
            .update(cx, |this, window, cx| {
                submit_with_phrase(this, window, cx);
                let generation = this.voice_job.as_ref().unwrap().generation;
                this.cancel_voice(cx);
                this.voice_done(generation, Vec::new(), Ok(unconfirmed_reply()), cx);
                dropped(this);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.voice_outcome, Some(VoiceOutcome::Cancelled));
                dropped(this);
                assert_eq!(this.voice_stage(), VoiceStage::Start);
            })
            .unwrap();
        // Superseded session: a cancellation, never a recovery.
        answer(serde_json::json!({
            "committed": false, "reason": "session_superseded", "model": "synthetic-embedder",
            "voiceprints": 0, "enrollment_file": null, "checks": {"warnings": []},
            "confirmation": {"score": 0.8, "threshold": 0.9, "method": "calibrated", "passed": false}
        }));
        window.update(cx, submit_with_phrase).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.voice_outcome, Some(VoiceOutcome::Cancelled));
                dropped(this);
                // A report whose recording is no longer held offers nothing.
                this.capture_generation += 1;
                let generation = this.capture_generation;
                this.voice_job = Some(VoiceJob {
                    generation,
                    session: "synthetic-missing".into(),
                    dir: cache.join("synthetic-missing"),
                    before: None,
                    cancelled: Arc::default(),
                    stop: Arc::default(),
                    ended: None,
                    reading: None,
                });
                this.voice_done(generation, Vec::new(), Ok(unconfirmed_reply()), cx);
                assert_eq!(this.voice_outcome, Some(VoiceOutcome::Incomplete));
                dropped(this);
                assert_eq!(this.voice_stage(), VoiceStage::Start);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(std::fs::read_dir(&cache).map(|d| d.count()).unwrap_or(0), 0);
        assert_eq!(
            Config::load(&dir.path().join("data"))
                .unwrap()
                .setup
                .voice_session,
            None
        );
        state.read_with(cx, |s, _| {
            assert!(s.cli().children().is_empty());
            assert!(s.library().list_people().unwrap().is_empty());
        });
    }

    #[gpui::test]
    fn languages_continue_moves_on_only_once_saved_and_only_from_its_step(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        // An unwritable config: the progress write fails.
        std::fs::create_dir_all(data.join("config.toml")).unwrap();
        window
            .update(cx, |this, _, cx| {
                this.go_to(Step::Models, cx);
                this.continue_step(cx);
                assert!(this.advancing);
                // A second Continue while saving does nothing.
                this.continue_step(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.step, Step::Models);
                assert!(!this.advancing);
                assert!(this.progress_error.is_some());
            })
            .unwrap();
        // Writable again; the user navigates before the save lands.
        std::fs::remove_dir(data.join("config.toml")).unwrap();
        window
            .update(cx, |this, _, cx| {
                this.continue_step(cx);
                this.go_to(Step::Storage, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                // Saved, but the late answer never moves Storage on.
                assert_eq!(this.step, Step::Storage);
                let config = this.state.read(cx).config();
                assert_eq!(config.default_language, None);
                assert_eq!(config.effective_preferred_languages(), vec!["en"]);
                assert!(
                    config
                        .setup
                        .completed_steps
                        .iter()
                        .any(|s| s == "languages")
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn finish_closes_only_after_progress_is_saved(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        let view = window.root(cx).unwrap();
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = closed.clone();
        let _closed = cx.update(|cx| {
            cx.subscribe(&view, move |_, _: &SetupEvent, _| {
                seen.fetch_add(1, Ordering::SeqCst);
            })
        });
        std::fs::create_dir_all(data.join("config.toml")).unwrap();
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Ready;
                this.finish(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        window
            .update(cx, |this, _, _| assert!(this.progress_error.is_some()))
            .unwrap();
        std::fs::remove_dir(data.join("config.toml")).unwrap();
        window
            .update(cx, |this, _, cx| {
                this.step = Step::Ready;
                this.finish(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        let done = Config::load(&data).unwrap().setup.completed_steps;
        assert_eq!(done, [ASSISTANT_DONE]);
    }

    #[test]
    fn orphan_cleanup_keeps_this_process_capture_folders() {
        let cache = tempfile::tempdir().unwrap();
        let mine = private_dir(cache.path(), &unique_name("check", 7)).unwrap();
        write_private_file(&mine.join("passage.wav"), b"synthetic").unwrap();
        let parent = cache.path().join(CAPTURE_DIR);
        // PID 1 never runs this app; a folder name from an older layout.
        let earlier = parent.join("check-1_00000000-7-1f");
        let unnamed = parent.join("broscribe-voice-123-abc");
        std::fs::create_dir_all(&earlier).unwrap();
        std::fs::create_dir_all(&unnamed).unwrap();
        remove_orphan_capture_dirs(cache.path());
        assert!(mine.join("passage.wav").is_file());
        assert!(!earlier.exists());
        assert!(!unnamed.exists());
    }

    #[cfg(unix)]
    #[test]
    fn orphan_cleanup_logs_the_io_kind_without_the_cache_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("synthetic-private-cache");
        std::fs::write(&file, b"synthetic").unwrap();
        let (log, _guard) = crate::test_support::LogCapture::start();
        remove_orphan_capture_dirs(&file);
        let log = log.text();
        assert!(log.contains("listing setup capture folders") && log.contains("kind="));
        assert!(!log.contains("synthetic-private-cache"));
    }

    #[test]
    fn meters_redraw_only_on_change_and_helper_time_runs_in_silence() {
        let mut helper =
            ActiveCapture::new(1, CapturePurpose::Passage, None, Some("sample-1".into()));
        helper.running = true;
        assert!(helper.redraw_needed());
        assert!(!helper.redraw_needed());
        // No level event arrives (silence): the elapsed second still moves.
        helper.started -= Duration::from_secs(2);
        assert!(helper.redraw_needed());
        assert!(!helper.redraw_needed());

        let mut native = ActiveCapture::new(2, CapturePurpose::TryIt, None, None);
        native.running = true;
        native.shared.push(&MicChunk::new(vec![0.25; 1000], 1000));
        assert!(native.redraw_needed());
        // A tenth of a second more at the same level shows nothing new.
        native.shared.push(&MicChunk::new(vec![0.25; 100], 1000));
        assert!(!native.redraw_needed());
        native.shared.push(&MicChunk::new(vec![0.9; 1000], 1000));
        assert!(native.redraw_needed());
        // Taken audio is the whole recording; later chunks are dropped.
        let clip = native.shared.take();
        assert_eq!(clip.samples.len(), 2100);
        native.shared.push(&MicChunk::new(vec![0.25; 1000], 1000));
        assert!(native.shared.rec().samples.is_empty());
    }

    #[gpui::test]
    fn closing_the_assistant_stops_its_capture_and_polling(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| SetupAssistant::new(state, deps, window, cx));
        window
            .update(cx, |this, _, cx| {
                this.helper = Some(Ok(HelperRoute::Native));
                this.start_capture(CapturePurpose::TryIt, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert!(this.capture.as_ref().is_some_and(|c| c.running));
                this.accessibility_poll = Some(Task::ready(()));
                this.close(cx);
                assert!(this.capture.is_none());
                assert!(this.accessibility_poll.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(mic.stopped.load(Ordering::SeqCst), 1);
    }

    /// A device session that counts its explicit stops and its drops apart.
    struct CountedSession {
        stops: Arc<std::sync::atomic::AtomicUsize>,
        drops: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl CaptureSession for CountedSession {
        fn sample_rate(&self) -> u32 {
            16_000
        }
        fn failure(&self) -> Option<String> {
            None
        }
        fn stop(self: Box<Self>) -> broscribe_platform::Result<()> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    impl Drop for CountedSession {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A microphone whose every start opens a [`CountedSession`].
    #[derive(Default)]
    struct CountedMic {
        starts: std::sync::atomic::AtomicUsize,
        stops: Arc<std::sync::atomic::AtomicUsize>,
        drops: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl MicCapture for CountedMic {
        fn devices(&self) -> broscribe_platform::Result<Vec<AudioDevice>> {
            Ok(Vec::new())
        }
        fn start(
            &self,
            _: Option<&str>,
            _: broscribe_platform::MicSink,
        ) -> broscribe_platform::Result<Box<dyn CaptureSession>> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountedSession {
                stops: self.stops.clone(),
                drops: self.drops.clone(),
            }))
        }
    }

    /// The assistant is closed while its microphone is still opening: the
    /// session that opens afterwards is never adopted, and is stopped
    /// through the tracked off-UI-thread stop rather than dropped (a drop
    /// joins the native capture worker on whatever thread drops it).
    #[gpui::test]
    fn a_microphone_opening_after_the_assistant_closed_is_stopped_not_dropped(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let mic = Arc::new(CountedMic::default());
        let deps = SetupDeps {
            mic: mic.clone(),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| SetupAssistant::new(state, deps, window, cx));
        // The device opens on the background executor, which the test
        // scheduler runs only when parked: the window closes first.
        let assistant = window
            .update(cx, |this, window, cx| {
                this.helper = Some(Ok(HelperRoute::Native));
                this.start_capture(CapturePurpose::TryIt, cx);
                window.remove_window();
                cx.entity().downgrade()
            })
            .unwrap();
        assert!(assistant.upgrade().is_none(), "the assistant is released");
        assert_eq!(mic.starts.load(Ordering::SeqCst), 0, "still opening");

        cx.run_until_parked();
        assert_eq!(mic.starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            mic.stops.load(Ordering::SeqCst),
            1,
            "stopped, not just dropped"
        );
        assert_eq!(mic.drops.load(Ordering::SeqCst), 1, "nothing keeps it");
    }

    #[gpui::test]
    fn quit_waits_for_tracked_setup_cancellations_within_its_bound(cx: &mut TestAppContext) {
        let (ended, end) = oneshot::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let observed = finished.clone();
        let quit = cx.update(|cx| {
            // A helper-capture discard still waiting for its request to end.
            let task = cx.background_executor().spawn(async move {
                let _ = end.await;
            });
            SetupRuns::track(cx, task.shared());
            let quit = SetupRuns::quit(cx);
            cx.spawn(async move |_| {
                quit.await;
                observed.store(true, Ordering::SeqCst);
            })
        });
        cx.run_until_parked();
        assert!(!finished.load(Ordering::SeqCst));
        drop(ended);
        cx.run_until_parked();
        assert!(finished.load(Ordering::SeqCst));
        quit.detach();

        // A cancellation that never ends is waited for no longer than the bound.
        let finished = Arc::new(AtomicBool::new(false));
        let observed = finished.clone();
        let quit = cx.update(|cx| {
            let task = cx
                .background_executor()
                .spawn(futures::future::pending::<()>());
            SetupRuns::track(cx, task.shared());
            let quit = SetupRuns::quit(cx);
            cx.spawn(async move |_| {
                quit.await;
                observed.store(true, Ordering::SeqCst);
            })
        });
        cx.run_until_parked();
        assert!(!finished.load(Ordering::SeqCst));
        cx.executor().advance_clock(QUIT_CANCEL_TIMEOUT);
        cx.run_until_parked();
        assert!(finished.load(Ordering::SeqCst));
        quit.detach();
    }

    #[gpui::test]
    fn enrollment_records_the_device_recording_one_was_made_on(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("voice-args.log");
        let log_for_fake = log.clone();
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            let words = req.words();
            if words.first().map(AsRef::as_ref) == Some("setup")
                && words.get(1).map(AsRef::as_ref) == Some("voice")
            {
                append_line(&log_for_fake, &req.full_joined());
                Ok(serde_json::json!({"committed": false, "reason": "session_superseded"}))
            } else {
                Ok(serde_json::json!({}))
            }
        });
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        window
            .update(cx, |this, window, cx| {
                this.step = Step::Voice;
                this.helper = Some(Ok(HelperRoute::Native));
                this.passage = Some(Ok(synthetic_passage()));
                this.name
                    .update(cx, |i, cx| i.set_value("Synthetic Me", window, cx));
                // Recording 1 came from the pinned USB microphone the helper
                // reported; the picker shows another device by now.
                this.captured(
                    CapturePurpose::Passage,
                    synthetic_reading(),
                    SampleInput {
                        device: Some("synthetic-usb".into()),
                        ..Default::default()
                    },
                    cx,
                );
                let generation = this.reading_check.as_ref().unwrap().generation;
                this.reading_checked(
                    generation,
                    synthetic_reading(),
                    Ok(serde_json::json!({
                        "ready": true, "usable_parts": 4, "required_parts": 4,
                        "checks": {"warnings": []}
                    })),
                    cx,
                );
                assert!(this.first_recording_ready());
                this.device = Some("synthetic-builtin".into());
                this.submit_recordings(None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains("--device synthetic-usb"), "{args}");
        assert!(!args.contains("synthetic-builtin"), "{args}");
        // The typed name travels on stdin, never in argv.
        assert!(args.contains("--spec-stdin"), "{args}");
        assert!(!args.contains("Synthetic Me"), "{args}");
    }

    #[gpui::test]
    fn r47_setup_confirms_staged_copies_and_keep_exemption(cx: &mut TestAppContext) {
        setup_confirms_staged_copies(cx, 1);
    }

    #[gpui::test]
    fn r52_setup_confirms_when_only_staged_audio_is_due(cx: &mut TestAppContext) {
        setup_confirms_staged_copies(cx, 0);
    }

    /// Tabbing through the days field is not a choice to delete recordings:
    /// it shows 30 while they are kept forever. Only the number the user
    /// typed last, or the option they clicked last, is saved.
    #[gpui::test]
    fn only_an_edited_days_field_turns_on_deletion(cx: &mut TestAppContext) {
        use crate::views::settings::hold_next_retention_write;
        use std::sync::atomic::{AtomicI64, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let mut paths = crate::test_support::test_paths(dir.path());
        paths.library_from_env = None;
        // The library the settings name, so its policy may change here.
        let library = Library::open(&paths.default_library_dir).unwrap();
        // Recordings a policy would delete now (none: no dialog), or -1 for
        // a check that fails.
        let due = std::sync::Arc::new(AtomicI64::new(0));
        let found = due.clone();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    paths,
                    Config::default(),
                    library,
                    move |req, _| {
                        let recordings = found.load(Ordering::SeqCst);
                        if recordings < 0 {
                            return Err(CliError::new("spawn", "synthetic failure"));
                        }
                        let words = req.words();
                        Ok(serde_json::json!({
                            "dry_run": true, "policy": words.last().map(AsRef::as_ref),
                            "recordings": recordings, "bytes": 0, "kept_for_live_jobs": 0,
                            "kept_for_live_jobs_bytes": 0, "enrollment_files_removed": 0,
                            "unreadable": 0, "unreadable_people": 0,
                        }))
                    },
                ),
                cx,
            )
        });
        cx.update(crate::ui::theme::init);
        let slot: std::rc::Rc<std::cell::RefCell<Option<Entity<SetupAssistant>>>> =
            Default::default();
        let (out, for_window) = (slot.clone(), state.clone());
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| SetupAssistant::new(for_window, fake_deps(), window, cx));
            *out.borrow_mut() = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        visual.simulate_resize(gpui::size(px(710.), px(900.)));
        let view = slot.borrow().clone().unwrap();
        view.update(visual, |this, cx| this.go_to(Step::Storage, cx));
        visual.run_until_parked();
        let days = view.read_with(visual, |this, _| this.retention_days.clone());
        let leave = |visual: &mut gpui::VisualTestContext, text: Option<&'static str>| {
            visual.update(|window, cx| {
                days.update(cx, |input, cx| {
                    if let Some(text) = text {
                        input.set_value(text, window, cx);
                    }
                    cx.emit(InputEvent::Blur);
                });
            });
        };
        let saved = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            let shown = days.read_with(visual, |days, _| days.value().to_string());
            (
                state.read_with(visual, |state, _| state.config().retention),
                shown,
            )
        };
        let after = |days| Retention::DeleteAfterDays { days };
        let kept = (Retention::KeepForever, "30".to_owned());

        leave(visual, None);
        assert_eq!(saved(visual), kept);
        // Clicked while the typed number is still being saved, the selected
        // option wins over it.
        let release = hold_next_retention_write();
        leave(visual, Some("60"));
        visual.run_until_parked();
        click_setup_control(visual, "Forever");
        release.send(()).unwrap();
        assert_eq!(saved(visual), kept);
        // The option beside the field takes the typed number.
        let release = hold_next_retention_write();
        leave(visual, Some("045"));
        visual.run_until_parked();
        click_setup_control(visual, "Delete after 30 days");
        release.send(()).unwrap();
        assert_eq!(saved(visual), (after(45), "45".to_owned()));
        // A correction typed while the first number is being saved stays,
        // also when it goes back to the number saved before.
        for (typed, again) in [("90", 90), ("90", 90), ("45", 45)] {
            let release = hold_next_retention_write();
            leave(visual, Some("7"));
            visual.run_until_parked();
            visual.update(|window, cx| {
                days.update(cx, |input, cx| input.set_value(typed, window, cx));
            });
            release.send(()).unwrap();
            assert_eq!(saved(visual), (after(7), typed.to_owned()));
            leave(visual, None);
            assert_eq!(saved(visual), (after(again), typed.to_owned()));
        }
        // Leaving the field with it before the save ends saves it too.
        let release = hold_next_retention_write();
        leave(visual, Some("7"));
        visual.run_until_parked();
        leave(visual, Some("45"));
        release.send(()).unwrap();
        assert_eq!(saved(visual), (after(45), "45".to_owned()));
        // A number out of range is not replaced with another one, and its
        // error goes once the field holds the saved number again.
        let refused = |visual: &mut gpui::VisualTestContext| {
            view.read_with(visual, |this, _| {
                matches!(this.legacy_outcome, Some(Outcome::Invalid(_)))
            })
        };
        leave(visual, Some("3651"));
        click_setup_control(visual, "Delete after 45 days");
        assert_eq!(saved(visual), (after(45), "3651".to_owned()));
        assert!(refused(visual));
        leave(visual, Some("45"));
        assert!(!refused(visual));
        // The untouched field follows a policy saved in another window, also
        // while another choice is checked and that check then fails.
        let save_elsewhere = |visual: &mut gpui::VisualTestContext, retention| {
            state.update(visual, |state, cx| {
                let mut config = state.config().clone();
                config.retention = retention;
                state.set_config(config, cx);
            });
        };
        due.store(-1, Ordering::SeqCst);
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                let choice = Retention::DeleteImmediately {
                    wait_until_named: false,
                };
                this.request_retention(choice, RetentionTrigger::Immediate, window, cx);
            });
        });
        save_elsewhere(visual, Retention::KeepForever);
        assert_eq!(saved(visual), kept);
        due.store(0, Ordering::SeqCst);
        leave(visual, None);
        assert_eq!(saved(visual), kept);
        // The confirmation takes the focus from a number being typed: it is
        // not saved, and Cancel leaves it in the field.
        due.store(1, Ordering::SeqCst);
        leave(visual, Some("7"));
        visual.update(|window, cx| {
            days.update(cx, |input, cx| input.set_value("36", window, cx));
        });
        visual.run_until_parked();
        due.store(0, Ordering::SeqCst);
        leave(visual, None);
        let typed = (Retention::KeepForever, "36".to_owned());
        assert_eq!(saved(visual), typed);
        click_setup_control(visual, "Cancel");
        assert_eq!(saved(visual), typed);
    }

    fn setup_confirms_staged_copies(cx: &mut TestAppContext, kept: usize) {
        use gpui::component::WindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        // The step only asks about `processed`.
        let reply = serde_json::json!({
            "dry_run": true, "policy": "processed", "checked": kept + 1,
            "recordings": 0, "recording_files": 1, "recordings_left_in_place": kept,
            "bytes": 0, "kept_for_live_jobs": 0, "kept_for_live_jobs_bytes": 0,
            "enrollment_files_removed": 0, "unreadable": 0, "unreadable_people": 0,
        });
        let mut paths = crate::test_support::test_paths(dir.path());
        paths.library_from_env = None;
        let mut config = Config::default();
        config.setup.completed_steps = vec!["languages".into(), "models".into()];
        config.save(&paths.data_dir).unwrap();
        let data_dir = paths.data_dir.clone();
        // The library the settings name (the default one): a stricter choice
        // is checked there.
        let library = Library::open(&paths.default_library_dir).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths, config, library, move |req, _| {
                    if req.joined().contains("retention apply --dry-run") {
                        Ok(reply.clone())
                    } else {
                        Ok(serde_json::json!({}))
                    }
                }),
                cx,
            )
        });
        cx.update(crate::ui::theme::init);
        let view_slot: std::rc::Rc<std::cell::RefCell<Option<Entity<SetupAssistant>>>> =
            Default::default();
        let slot = view_slot.clone();
        let state_for_win = state.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| SetupAssistant::new(state_for_win, fake_deps(), window, cx));
            *slot.borrow_mut() = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        vcx.simulate_resize(gpui::size(px(710.), px(900.)));
        vcx.run_until_parked();
        click_setup_control(vcx, "All steps");
        redraw(vcx);
        vcx.simulate_keystrokes("end up enter");
        vcx.run_until_parked();
        view_slot
            .borrow()
            .as_ref()
            .unwrap()
            .read_with(vcx, |view, _| {
                assert_eq!(view.step, Step::Storage);
            });
        click_setup_control(vcx, "Until transcribed");
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        vcx.update(|window, cx| window.draw(cx).clear(cx));

        // Dialog is open and nothing was saved yet.
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.nodes.iter().any(|node| {
            node.name
                .contains("such as staged recordings or playback copies")
        }));
        assert!(tree.nodes.iter().any(|node| {
            node.name
                .contains(broscribe_core::ledger::older::SCOPE_WORDS)
        }));
        assert!(tree.nodes.iter().any(|node| {
            node.name
                .contains("Recordings made before you updated BroScribe")
        }));
        if kept == 0 {
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.name.contains("Stop keeping"))
            );
        } else {
            let (_, words) = tree.read(tree.find("retention-confirm-kept"));
            assert!(
                words.contains("1 recording") && words.contains("Stop keeping"),
                "{words}"
            );
        }

        assert_eq!(
            Config::load(&data_dir).unwrap().retention,
            Retention::KeepForever
        );

        // Escape cancels without saving.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(vcx.update(|window, cx| !window.has_active_dialog(cx)));
        assert_eq!(
            Config::load(&data_dir).unwrap().retention,
            Retention::KeepForever
        );

        // Re-open and confirm via the danger button: saves the policy.
        click_setup_control(vcx, "Until transcribed");
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        let confirm_center = vcx.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::Button)
                        && node
                            .path()
                            .last()
                            .is_some_and(|last| last.to_string() == "retention-confirm-delete")
                })
                .expect("retention-confirm-delete button not painted")
                .bounds()
                .center()
        });
        vcx.simulate_click(confirm_center, gpui::Modifiers::none());
        vcx.run_until_parked();
        assert!(vcx.update(|window, cx| !window.has_active_dialog(cx)));
        assert_eq!(
            Config::load(&data_dir).unwrap().retention,
            Retention::DeleteImmediately {
                wait_until_named: false,
            }
        );
    }
    mod u54 {
        use super::click_setup_control as click;
        use super::*;
        use crate::ui::a11y_tree::{Tree, draw_and_read};
        use gpui::{VisualContext as _, VisualTestContext};

        fn assert_other_window_title(visual: &mut VisualTestContext, title: &str) {
            let id = visual.window_handle().window_id();
            let settings = visual.update(|_, cx| {
                cx.windows()
                    .into_iter()
                    .find(|window| window.window_id() != id)
                    .unwrap()
            });
            assert_eq!(
                VisualTestContext::from_window(settings, visual)
                    .window_title()
                    .as_deref(),
                Some(crate::ui::windows::title(title).as_str())
            );
        }

        fn before(tree: &Tree, first: &str, second: &str) {
            fn visit(tree: &Tree, node: usize, order: &mut Vec<usize>) {
                order.push(node);
                for &child in &tree.nodes[node].children {
                    visit(tree, child, order);
                }
            }
            let mut order = Vec::new();
            for root in (0..tree.nodes.len()).filter(|&index| tree.parent(index).is_none()) {
                visit(tree, root, &mut order);
            }
            let first_index = tree.find(first);
            let second_index = tree.find(second);
            assert!(
                order
                    .iter()
                    .position(|&index| index == first_index)
                    .unwrap()
                    < order
                        .iter()
                        .position(|&index| index == second_index)
                        .unwrap(),
                "{first} should precede {second}"
            );
        }

        #[gpui::test]
        fn enter_from_heading_uses_the_visible_voice_action(cx: &mut TestAppContext) {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            cx.update(gpui::init);
            let (setup, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::Voice;
                view.passage = Some(Ok(synthetic_passage()));
                view.helper = Some(Ok(HelperRoute::Native));
                installed_voice_models(&mut view, cx);
                view
            });
            visual.simulate_resize(gpui::size(px(832.), px(640.)));
            redraw(visual);
            visual.simulate_keystrokes("enter");
            visual.update(|window, cx| {
                assert_eq!(setup.read(cx).step, Step::Voice);
                assert!(setup.read(cx).step_action_focus.is_focused(window));
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("voice-name-error")),
                    ("Alert", "Enter your name to save your voice.")
                );
                assert_eq!(
                    tree.read(tree.find("voice-record")),
                    ("Button", "Start reading")
                );
                assert_eq!(
                    tree.read(tree.find("setup-continue")),
                    ("Button", "Skip this step")
                );
            });
        }

        #[gpui::test]
        fn voice_fields_and_reading_controls_follow_the_document_order(cx: &mut TestAppContext) {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            cx.update(gpui::init);
            let (setup, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::Voice;
                view.passage = Some(Ok(synthetic_passage()));
                view.helper = Some(Ok(HelperRoute::Native));
                installed_voice_models(&mut view, cx);
                view.start_reading(cx);
                view
            });
            visual.simulate_resize(gpui::size(px(640.), px(1050.)));
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("voice-name-label")),
                    ("Label", "Your name")
                );
                assert_eq!(
                    tree.read(tree.find("voice-emails-label")),
                    ("Label", "Email addresses")
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.role == "TextInput" && n.name == "Your name")
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.role == "TextInput" && n.name == "Email addresses")
                );
                assert_eq!(
                    tree.read(tree.find("voice-name-error")),
                    ("Alert", "Enter your name to save your voice.")
                );
                assert!(tree.all("save-me").is_empty());
                assert!(tree.all("setup-message").is_empty());
                before(&tree, "setup-intro", "voice-alternative");
                before(&tree, "voice-alternative", "voice-name-label");
                before(&tree, "voice-name-help", "voice-name-error");
                before(&tree, "voice-name-error", "voice-emails-label");
                before(&tree, "passage-instruction", "passage-text");
                before(&tree, "passage-text", "voice-record");
                assert_eq!(
                    tree.read(tree.find("voice-record")),
                    ("Button", "Start reading")
                );
                assert_eq!(
                    tree.read(tree.find("setup-continue")),
                    ("Button", "Skip this step")
                );
            });
            click(visual, "Skip this step");
            assert_eq!(setup.read_with(visual, |view, _| view.step), Step::TryIt);
            assert_setup_focus(visual, "try-record");
        }

        #[gpui::test]
        fn voice_continue_validates_the_email_and_sends_details_only_on_stdin(
            cx: &mut TestAppContext,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let spec = dir.path().join("stdin.json");
            let args_path = dir.path().join("argv.txt");
            let spec_for_fake = spec.clone();
            let args_for_fake = args_path.clone();
            let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
                let words = req.words();
                if words.get(2).map(AsRef::as_ref) == Some("--spec-stdin") {
                    std::fs::write(&args_for_fake, req.full_joined())
                        .map_err(|e| CliError::new("io", e.to_string()))?;
                    std::fs::write(&spec_for_fake, req.stdin.unwrap_or_default())
                        .map_err(|e| CliError::new("io", e.to_string()))?;
                }
                Ok(serde_json::json!({}))
            });
            cx.update(gpui::init);
            let (setup, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
                view.step = Step::Voice;
                view.name
                    .update(cx, |input, cx| input.set_value("Ari Example", window, cx));
                view.emails
                    .update(cx, |input, cx| input.set_value("bad-address", window, cx));
                view
            });
            click(visual, "Continue");
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("voice-emails-error")),
                    ("Alert", "Check this email address: bad-address.")
                );
                before(&tree, "voice-emails-help", "voice-emails-error");
                assert!(tree.all("setup-message").is_empty());
                setup.update(cx, |view, cx| {
                    view.emails.update(cx, |input, cx| {
                        input.set_value("ari@example.org", window, cx)
                    });
                });
            });
            assert!(!spec.exists());
            click(visual, "Continue");
            visual.run_until_parked();
            assert_eq!(setup.read_with(visual, |view, _| view.step), Step::TryIt);
            let sent: Value = serde_json::from_slice(&std::fs::read(spec).unwrap()).unwrap();
            assert_eq!(
                sent,
                serde_json::json!({
                    "name": "Ari Example",
                    "emails": ["ari@example.org"],
                    "expected_absent": true,
                })
            );
            let argv = std::fs::read_to_string(args_path).unwrap();
            assert!(!argv.contains("Ari") && !argv.contains("ari@example.org"));
            assert!(!state.read_with(visual, |s, _| Step::Voice.completed(s.config())));
        }

        #[gpui::test]
        fn reading_language_radios_fit_without_overlap_at_both_text_sizes(cx: &mut TestAppContext) {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            cx.update(gpui::init);
            let (_, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::Voice;
                view.passage = Some(Ok(synthetic_passage()));
                view
            });
            visual.simulate_resize(gpui::size(px(640.), px(1500.)));
            for rem in [16., 32.] {
                for locale in Locale::ALL {
                    visual.update(|window, cx| {
                        i18n::apply_locale(locale, cx);
                        window.set_rem_size(px(rem));
                        let tree = draw_and_read(window, cx);
                        assert_eq!(
                            tree.read(tree.find("voice-language")),
                            ("RadioGroup", i18n::t_in(locale, Key::SetupVoiceLanguage))
                        );
                        before(&tree, "setup-voice-language-label", "voice-language");
                        let snapshots = gpui::base::test_support::snapshots(window);
                        let bounds = [
                            "English",
                            "Português (Brasil)",
                            "Português (Portugal)",
                            "Français",
                        ]
                        .map(|label| {
                            snapshots
                                .iter()
                                .find(|node| node.label() == Some(label))
                                .unwrap()
                                .bounds()
                        });
                        assert!(
                            bounds.iter().all(|b| b.left() >= px(0.)
                                && b.right() <= px(640.)
                                && b.right() > b.left()),
                            "{rem} {locale:?} {bounds:?}"
                        );
                        for pair in bounds.windows(2) {
                            let (previous, next) = (&pair[0], &pair[1]);
                            assert!(
                                (next.top() == previous.top() && next.left() >= previous.right())
                                    || next.top() >= previous.bottom(),
                                "{rem} {locale:?} {bounds:?}"
                            );
                        }
                    });
                }
            }
        }

        #[gpui::test]
        fn confirmation_retry_is_primary_and_saved_voice_links_to_transcription(
            cx: &mut TestAppContext,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            cx.update(gpui::init);
            let (setup, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::Voice;
                view.passage = Some(Ok(synthetic_passage()));
                installed_voice_models(&mut view, cx);
                accept_reading(&mut view, synthetic_reading(), cx);
                view.voice_outcome = Some(voice_outcome(&unconfirmed_reply()));
                view
            });
            visual.simulate_resize(gpui::size(px(860.), px(1050.)));
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("voice-retry-confirm")),
                    ("Button", "Read confirmation again")
                );
                assert!(
                    tree.read(tree.find("voice-unconfirmed-0"))
                        .1
                        .starts_with("The confirmation reading didn't match")
                );
                assert_eq!(
                    tree.read(tree.find("voice-comparison")).1,
                    "voice similarity 0.80, needed 0.90"
                );
                before(&tree, "voice-discard-unconfirmed", "voice-retry-confirm");
                before(&tree, "voice-save-unconfirmed", "voice-discard-unconfirmed");
                let actions = kit::painted_primary_actions(window, cx);
                assert!(
                    actions.iter().any(|action| action == "voice-retry-confirm"),
                    "{actions:?}"
                );
                assert!(
                    !actions.iter().any(|action| action.contains("unconfirmed")),
                    "{actions:?}"
                );
                setup.update(cx, |view, cx| {
                    view.passage_clip = None;
                    view.voice_outcome = Some(VoiceOutcome::Enrolled {
                        kept: true,
                        warnings: vec![],
                        confirmation: Some(PhraseComparison {
                            score: Some(0.91),
                            threshold: Some(0.70),
                            method: None,
                        }),
                    });
                    cx.notify();
                });
            });
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("voice-outcome")),
                    ("Status", "Your voice is saved.")
                );
                assert_eq!(
                    tree.read(tree.find("voice-confirmation")).1,
                    "Your confirmation reading matched your first reading."
                );
                assert!(tree.all("voice-comparison").is_empty());
                before(&tree, "voice-kept", "Open voice settings");
            });
            click(visual, "Details");
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("voice-comparison")).1,
                    "voice similarity 0.91, needed 0.70"
                );
            });
            click(visual, "Open voice settings");
            visual.run_until_parked();
            assert_other_window_title(visual, "Speech and voices");
        }

        #[gpui::test]
        fn try_feedback_precedes_the_transcript_and_saved_tests_open_the_meeting(
            cx: &mut TestAppContext,
        ) {
            use std::{cell::Cell, rc::Rc};
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            let opened = Rc::new(Cell::new(false));
            let _subscription = cx.update(|cx| {
                cx.subscribe(&state, {
                    let opened = opened.clone();
                    move |_, event, _| {
                        if matches!(event, AppEvent::OpenMainWindow) {
                            opened.set(true);
                        }
                    }
                })
            });
            cx.update(gpui::init);
            let (setup, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
                view.step = Step::TryIt;
                view.voice_saved = Some(false);
                view
            });
            visual.simulate_resize(gpui::size(px(800.), px(900.)));
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("try-no-voice")).1,
                    "Your voice isn't set up, so this test can't label you as Me."
                );
                assert_eq!(
                    tree.read(tree.find("setup-open-step-voice")).1,
                    "Go to Your voice"
                );
            });
            for (me, expected) in [
                ("named", "Recognized you as Me."),
                (
                    "suggested",
                    "This test wasn't labeled as Me. Recording your voice again can help.",
                ),
                (
                    "none",
                    "This test wasn't labeled as Me. Recording your voice again can help.",
                ),
            ] {
                setup.update(visual, |view, cx| {
                    view.try_state = TryState::Done(TryResult::from_reply(serde_json::json!({
                        "transcript":"Synthetic test words", "me":me, "meeting_id":"m-a1b2c3",
                    })));
                    cx.notify();
                });
                visual.update(|window, cx| {
                    let tree = draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find("try-result")).1, expected);
                    before(&tree, "try-result", "try-transcript");
                    assert_eq!(tree.read(tree.find("try-saved")).1, "Saved as a meeting.");
                    assert!(
                        tree.nodes
                            .iter()
                            .all(|node| !node.name.contains("m-a1b2c3"))
                    );
                });
            }
            click(visual, "Open meeting");
            assert!(opened.get());
            assert_eq!(
                state.read_with(visual, |s, _| s.route().clone()),
                Route::Meeting {
                    id: MeetingId::parse("m-a1b2c3").unwrap()
                }
            );
            setup.update(visual, |view, cx| {
                view.try_state = TryState::Done(TryResult::from_reply(
                    serde_json::json!({"transcript":"", "me":"none"}),
                ));
                cx.notify();
            });
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert!(
                    tree.read(tree.find("try-result"))
                        .1
                        .starts_with("No speech was recognized.")
                );
                assert!(tree.all("try-transcript").is_empty());
            });
            setup.update(visual, |view, cx| {
                view.try_state = TryState::Done(Err(SetupCause::Command(CliError::answered(
                    "invalid_input",
                    "Synthetic failure.",
                ))));
                cx.notify();
            });
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("try-result")),
                    ("Alert", "Couldn't transcribe the test. Synthetic failure.")
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "Button" && node.name.starts_with("Try again"))
                );
            });
            // The failed recording is retained while the app changes language.
            setup.update(visual, |view, cx| {
                view.run_try(
                    Clip {
                        samples: Vec::new(),
                        sample_rate: 16_000,
                        clipped: 0,
                    },
                    cx,
                );
            });
            for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = draw_and_read(window, cx);
                    assert_eq!(
                        tree.read(tree.find("try-result")).1,
                        try_failure_in(locale, i18n::t_in(locale, Key::FeedbackAgentEmpty))
                    );
                });
            }
        }

        #[gpui::test]
        fn audio_check_discloses_measurements_below_the_choices(cx: &mut TestAppContext) {
            let dir = tempfile::tempdir().unwrap();
            let mut report = acoustic_report(Some(12.), Some(-20.));
            report.setup = Some("speakers_mic".into());
            let (_, window) = acoustic_window(cx, dir.path(), report);
            let view = window.root(cx).unwrap();
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.simulate_resize(gpui::size(px(800.), px(900.)));
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert!(
                    tree.read(tree.find("audio-check-result"))
                        .1
                        .starts_with("Check complete · Detected setup:")
                );
                assert!(tree.all("audio-check-delay").is_empty());
                before(&tree, "audio-check-result", "echo-handling");
                before(&tree, "echo-handling", "audio-check-measurements");
            });
            click(&mut visual, "Measurements");
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("audio-check-delay")).1,
                    "Echo arrives after 12 ms · echo level −20 dB"
                );
                assert!(
                    tree.read(tree.find("audio-check-devices"))
                        .1
                        .contains("Speakers")
                );
            });
            view.update(&mut visual, |view, cx| {
                view.audio_check = Some(Ok(acoustic_report(None, None)));
                cx.notify();
            });
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert!(
                    tree.read(tree.find("audio-check-delay"))
                        .1
                        .contains("not measurable")
                );
                assert!(tree.all("echo-handling").is_empty());
            });
        }

        #[gpui::test]
        fn setup_segment_meters_separate_the_tracks_and_latch_clipping(cx: &mut TestAppContext) {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            cx.update(gpui::init);
            let (setup, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::TryIt;
                view.capture = Some(ActiveCapture::new(
                    1,
                    CapturePurpose::TryIt,
                    None,
                    Some("synthetic-session".into()),
                ));
                view
            });
            let event = |session: Option<&str>, peak, rms, others: bool| {
                DaemonEvent::Received(broscribe_ipc::Event::SetupLevels {
                    session: session.map(str::to_owned),
                    me: broscribe_ipc::SetupLevel {
                        peak_dbfs: peak,
                        rms_dbfs: rms,
                    },
                    others: others.then_some(broscribe_ipc::SetupLevel {
                        peak_dbfs: -8.,
                        rms_dbfs: -15.,
                    }),
                })
            };
            setup.update(visual, |view, cx| {
                view.helper_event(&event(Some("other-session"), 0., -12., false), cx);
                assert!(!view.capture.as_ref().unwrap().clipped);
                view.helper_event(&event(Some("synthetic-session"), 0., -12., false), cx);
                view.helper_event(&event(Some("synthetic-session"), -90., -90., false), cx);
            });
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("setup-level")),
                    ("Meter", "Me: recording, silent")
                );
                assert_eq!(
                    tree.read(tree.find("setup-too-loud")),
                    (
                        "Status",
                        "Too loud at times: move a little away from the microphone."
                    )
                );
                before(&tree, "setup-level", "try-stop");
                assert_eq!(tree.read(tree.find("try-stop")), ("Button", "Stop"));
            });
            setup.update(visual, |view, cx| {
                view.capture = None;
                view.step = Step::AudioCheck;
                view.audio_checking = true;
                view.helper_event(&event(None, -70., -75., true), cx);
                cx.notify();
            });
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("audio-check-me")),
                    ("Meter", "Me: recording, silent")
                );
                assert_eq!(
                    tree.read(tree.find("audio-check-others")),
                    ("Meter", "Others: recording, sound")
                );
                assert!(tree.all("setup-too-loud").is_empty());
            });
            for (locale, mic, system) in [
                (
                    Locale::FrFr,
                    "Moi : enregistrement en cours, silence",
                    "Autres : enregistrement en cours, son détecté",
                ),
                (
                    Locale::PtBr,
                    "Eu: gravando, sem som",
                    "Outros: gravando, com som",
                ),
            ] {
                visual.update(|_, cx| i18n::apply_locale(locale, cx));
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let tree = draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find("audio-check-me")), ("Meter", mic));
                    assert_eq!(
                        tree.read(tree.find("audio-check-others")),
                        ("Meter", system)
                    );
                });
            }
        }

        #[gpui::test]
        fn setup_lists_available_providers_before_the_names_only_disclosure(
            cx: &mut TestAppContext,
        ) {
            use crate::views::providers::tests::providers_state;
            let dir = tempfile::tempdir().unwrap();
            let state = providers_state(cx, dir.path());
            std::fs::write(dir.path().join("providers.json"), serde_json::json!({"providers": [
                {"id":"missing","name":"Missing CLI","purpose":"llm","detection":{"status":"not_installed"}},
                {"id":"ready","name":"Available CLI","purpose":"llm","detection":{"status":"ready"},"consent_text":"Synthetic terms."},
                {"id":"http","name":"HTTP provider","purpose":"llm","runtime":"openai-compatible-http"}
            ]}).to_string()).unwrap();
            cx.update(gpui::init);
            let (setup, visual) = cx
                .add_window_view(|window, cx| SetupAssistant::new(state, fake_deps(), window, cx));
            setup.update(visual, |view, cx| view.go_to(Step::Summaries, cx));
            visual.run_until_parked();
            visual.simulate_resize(gpui::size(px(860.), px(900.)));
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                before(&tree, "provider-name-ready", "provider-not-installed");
                before(&tree, "provider-name-http", "provider-not-installed");
                assert!(tree.all("provider-unavailable-missing").is_empty());
                assert_eq!(tree.read(tree.find("provider-state-ready")).1, "Off");
            });
            click(visual, "Not found on this computer (1)");
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("provider-unavailable-missing")).1,
                    "Missing CLI"
                );
                assert!(tree.all("provider-enable-missing").is_empty());
                tree.find("provider-enable-ready");
                tree.find("provider-key-http");
            });
        }

        #[gpui::test]
        fn meeting_apps_use_plain_labels_and_open_recording_when_detection_is_off(
            cx: &mut TestAppContext,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let state = new_state(cx, dir.path());
            cx.update(gpui::init);
            let (_, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::MeetingApps;
                view.detection_off = true;
                view.meeting_apps = Some(Ok(vec![MeetingApp {
                    id: "mock".into(),
                    name: "Synthetic Meet".into(),
                    policy: Some("ask".into()),
                    installed: Some(true),
                }]));
                view.policy_errors
                    .insert("mock".into(), Outcome::Invalid(Key::FeedbackCauseCanceled));
                view.progress_error = Some(Outcome::ProgressFailed(SetupCause::Label(
                    Key::FeedbackCauseSettings,
                )));
                view
            });
            visual.simulate_resize(gpui::size(px(800.), px(900.)));
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("detect-mock")),
                    ("RadioGroup", "When Synthetic Meet starts a call")
                );
                for (id, label) in [
                    ("auto", "Record automatically"),
                    ("ask", "Ask first"),
                    ("off", "Don't record"),
                ] {
                    assert_eq!(
                        tree.read(tree.find(&format!("detect-mock-{id}"))),
                        ("RadioButton", label)
                    );
                }
                assert!(
                    tree.read(tree.find("meeting-apps-notice"))
                        .1
                        .contains("detection is off")
                );
                before(&tree, "meeting-apps-notice", "Recording settings");
                before(&tree, "detect-mock", "detect-error-mock");
                assert_eq!(
                    tree.read(tree.find("detect-error-mock")),
                    (
                        "Alert",
                        i18n::t_in(Locale::EnUs, Key::FeedbackCauseCanceled)
                    )
                );
                let footer = tree.subtree(tree.find("setup-footer"));
                assert!(footer.contains(&tree.find("setup-message")));
                assert!(!footer.contains(&tree.find("detect-error-mock")));
            });
            click(visual, "Recording settings");
            visual.run_until_parked();
            assert_other_window_title(visual, "Recording");
        }
        /// Each seed runs the read and the save in another order.
        #[gpui::test(iterations = 20)]
        fn a_saved_meeting_app_rule_stays_and_says_when_it_waits_for_a_restart(
            cx: &mut TestAppContext,
        ) {
            use std::sync::Mutex;
            /// The recording agent, as the CLI reports it.
            struct Agent {
                rules: BTreeMap<String, String>,
                reloads: bool,
                answers: bool,
            }
            let dir = tempfile::tempdir().unwrap();
            let agent = Arc::new(Mutex::new(Agent {
                rules: ["mock", "other"]
                    .map(|app| (app.into(), "auto".into()))
                    .into(),
                reloads: false,
                answers: true,
            }));
            let state = state_with_fake_cli(cx, dir.path(), {
                let agent = agent.clone();
                move |req, _| {
                    let joined = req.joined();
                    let mut agent = agent.lock().unwrap();
                    if let Some((_, rule)) = joined.split_once("detect policy ") {
                        let (app, policy) = rule.split_once(' ').unwrap();
                        agent.rules.insert(app.into(), policy.into());
                        // An agent that does not reload does not answer either.
                        agent.answers = agent.reloads;
                        Ok(serde_json::json!({"daemon_reloaded": agent.reloads}))
                    } else if joined.contains("detect status") {
                        if !agent.answers {
                            return Err(CliError::new("timeout", "No answer."));
                        }
                        let apps: Vec<_> = (agent.rules.iter())
                            .map(|(app, policy)| {
                                serde_json::json!({"app_id": app, "name": app, "policy": policy})
                            })
                            .collect();
                        Ok(serde_json::json!({"apps": apps}))
                    } else {
                        Ok(serde_json::json!({}))
                    }
                }
            });
            cx.update(gpui::init);
            let (view, visual) = cx.add_window_view(|window, cx| {
                let mut view = SetupAssistant::new(state, fake_deps(), window, cx);
                view.step = Step::MeetingApps;
                view.load_meeting_apps(cx);
                view
            });
            visual.simulate_resize(gpui::size(px(800.), px(900.)));
            visual.run_until_parked();
            let closed = std::rc::Rc::new(std::cell::Cell::new(false));
            let _closed = visual.update(|_, cx| {
                let closed = closed.clone();
                cx.subscribe(&view, move |_, event, _| match event {
                    SetupEvent::Closed => closed.set(true),
                })
            });
            let save = |app: &str, policy: &'static str, visual: &mut VisualTestContext| {
                view.update(visual, |view, cx| {
                    view.load_meeting_apps(cx);
                    view.set_detect_policy(app.into(), policy, cx);
                    // The step waits for the answer.
                    assert!(!view.primary_enabled(cx) && view.back_disabled());
                    view.go_to(Step::Ready, cx);
                    assert_eq!(view.step, Step::MeetingApps);
                    // So does the window.
                    view.set_up_later(cx);
                    assert!(!view.advancing);
                });
                visual.run_until_parked();
                view.read_with(visual, |view, cx| {
                    assert!(view.primary_enabled(cx) && !view.back_disabled());
                    let Some(Ok(apps)) = &view.meeting_apps else {
                        panic!("the rules are listed");
                    };
                    let row = apps.iter().find(|row| row.id == app).unwrap();
                    assert_eq!(row.policy.as_deref(), Some(policy));
                });
            };
            let ready = |visual: &mut VisualTestContext| {
                view.update(visual, |view, cx| view.go_to(Step::Ready, cx));
                visual.run_until_parked();
                view.update(visual, |view, _| {
                    view.helper = Some(Ok(HelperRoute::Running));
                });
                let tree = visual.update(draw_and_read);
                view.update(visual, |view, cx| view.go_to(Step::MeetingApps, cx));
                visual.run_until_parked();
                tree
            };
            save("mock", "ask", visual);
            let tree = visual.update(draw_and_read);
            let waits = "Saved. BroScribe Agent applies this change when it next starts.";
            assert_eq!(
                tree.read(tree.find("detect-waiting-mock")),
                ("Status", waits)
            );
            tree.find("meeting-apps-state");
            let tree = ready(visual);
            assert_eq!(
                tree.read(tree.find("setup-ready-waiting-mock")).1,
                format!("mock: {waits}")
            );
            assert!(tree.all("setup-ready-detection").is_empty());
            // The next save reaches the agent, which loads every rule.
            agent.lock().unwrap().reloads = true;
            save("other", "off", visual);
            let tree = visual.update(draw_and_read);
            assert!(tree.all("detect-waiting-mock").is_empty());
            assert!(tree.all("meeting-apps-state").is_empty());
            let tree = ready(visual);
            assert!(tree.all("setup-ready-waiting-mock").is_empty());
            assert_eq!(
                tree.read(tree.find("setup-ready-detection")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameAskRecord)
            );
            assert!(!closed.get());
            view.update(visual, |view, cx| view.go_to(Step::Ready, cx));
            visual.run_until_parked();
            view.update(visual, |view, cx| {
                view.set_up_later(cx);
                view.go_to(Step::MeetingApps, cx);
                assert_eq!(view.step, Step::Ready, "the step waits for the close");
                // The answer to an older save, such as the one on opening.
                view.advancing = false;
                view.set_detect_policy("mock".into(), "off", cx);
                assert!(!view.policy_saving, "no save starts while closing");
            });
            visual.run_until_parked();
            assert!(closed.get());
        }

        #[gpui::test]
        fn cancel_actions_stop_each_transcription_without_saving(cx: &mut TestAppContext) {
            let dir = tempfile::tempdir().unwrap();
            let state = state_with_fake_cli(cx, dir.path(), |_, _| {
                Ok(serde_json::json!({"transcript": "late reply"}))
            });
            let (data, cache, asr) = state.read_with(cx, |state, _| {
                (
                    state.paths().data_dir.clone(),
                    state.paths().cache_dir.join(CAPTURE_DIR),
                    state.config().profile.asr.clone(),
                )
            });
            let sample = data.join("models").join(&asr).join("test_wavs/en.wav");
            std::fs::create_dir_all(sample.parent().unwrap()).unwrap();
            std::fs::write(&sample, wav_bytes(&[0.1; 160], 16_000)).unwrap();
            cx.update(gpui::init);
            let (setup, visual) = cx.add_window_view(|window, cx| {
                SetupAssistant::new(state.clone(), fake_deps(), window, cx)
            });
            visual.simulate_resize(gpui::size(px(920.), px(1000.)));
            for (step, name, id) in [
                (Step::TryIt, "Transcribing the test…", "try-result"),
                (Step::Models, "Transcribing the example…", "sample-result"),
            ] {
                // Hold the previous cleanup to keep this run waiting while the
                // user cancels through the rendered action.
                let (release, wait) = oneshot::channel();
                let cancelled = setup.update(visual, |view, cx| {
                    view.step = step;
                    let previous = cx
                        .spawn(async move |_, _| {
                            let _ = wait.await;
                        })
                        .shared();
                    view.pending_cancel = Some(previous.clone());
                    cx.spawn(async move |_, _| previous.await).detach();
                    if step == Step::TryIt {
                        view.save_try_as_meeting = true;
                        view.run_try(synthetic_reading(), cx);
                        view.try_job.as_ref().unwrap().cancelled.clone()
                    } else {
                        let list = parse_models_list(&serde_json::json!({"models": [
                            {"id":asr, "state":"installed", "roles":["asr"]},
                        ], "profile_models": [asr]}));
                        let catalog = view.state.read(cx).model_catalog().clone();
                        catalog.update(cx, |c, cx| c.set_list_for_tests(list, cx));
                        view.test_transcription(cx);
                        catalog.read(cx).asr_test_cancelled_for_tests().unwrap()
                    }
                });
                visual.update(|window, cx| {
                    let tree = draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find(id)).1, name);
                });
                click(visual, "Cancel");
                assert!(cancelled.load(Ordering::SeqCst));
                release.send(()).unwrap();
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let tree = draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find(id)).1, "Canceled. Nothing was saved.");
                    assert!(tree.all("try-transcript").is_empty());
                    assert!(tree.all("sample-transcript").is_empty());
                });
                assert_eq!(
                    std::fs::read_dir(&cache)
                        .map(|dirs| dirs.count())
                        .unwrap_or(0),
                    0
                );
                assert!(state.read_with(visual, |state, _| state.cli().children().is_empty()));
                assert!(state.read_with(visual, |state, _| {
                    state.library().list_meeting_dirs().unwrap().is_empty()
                }));
                assert!(Config::load(&data).unwrap().setup.voice_session.is_none());
                assert!(
                    !Config::load(&data)
                        .unwrap()
                        .setup
                        .completed_steps
                        .iter()
                        .any(|step| step == "try")
                );
            }
        }
    }

    #[gpui::test]
    fn save_language_toctou_and_fresh_confirmation_prevent_stale_models_completion(
        cx: &mut TestAppContext,
    ) {
        // Case (a): A is installed -> Continue -> external switch to B before Config::update
        // acquires the lock -> delayed language save must NOT re-mark "models" complete.
        let dir = tempfile::tempdir().unwrap();
        let data_for_cli = crate::test_support::test_paths(dir.path()).data_dir;
        std::fs::create_dir_all(&data_for_cli).unwrap();
        let mut cfg_a = Config::default();
        cfg_a.profile.asr = "parakeet-tdt-0.6b-v3".into();
        cfg_a.save(&data_for_cli).unwrap();
        let fp_a = cfg_a.profile.speech_profile_fingerprint();

        let switch_on_list = Arc::new(AtomicBool::new(false));
        let switch_c = Arc::clone(&switch_on_list);
        let data_c = data_for_cli.clone();
        let fp_a_c = fp_a.clone();
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            if req.full_joined().contains("models list") {
                if switch_c.load(Ordering::SeqCst) {
                    // External switch A -> B happened after fresh list saw A installed,
                    // right before save_language writes config.toml.
                    Config::update(&data_c, |c| {
                        c.profile.asr = "whisper-small".into();
                        c.setup.completed_steps.retain(|s| s != "models");
                        Ok(())
                    })
                    .unwrap();
                }
                return Ok(serde_json::json!({
                    "active_speech_profile": { "speech_profile_fingerprint": fp_a_c },
                    "profile_models": ["parakeet-tdt-0.6b-v3"],
                    "models": [{"id": "parakeet-tdt-0.6b-v3", "roles": ["asr"], "state": "installed", "license_verified": true}]
                }));
            }
            Ok(serde_json::json!({}))
        });
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });
        // Prime cached catalog with A installed.
        state.update(cx, |s, cx| {
            s.model_catalog().update(cx, |c, cx| c.refresh(cx))
        });
        cx.run_until_parked();

        // Trigger Continue while external switch fires during fresh confirmation.
        switch_on_list.store(true, Ordering::SeqCst);
        window
            .update(cx, |this, _, cx| this.save_language(cx))
            .unwrap();
        cx.run_until_parked();
        let disk = Config::load(&data_for_cli).unwrap();
        assert_eq!(disk.profile.asr, "whisper-small");
        assert!(
            !disk.setup.completed_steps.iter().any(|s| s == "models"),
            "delayed language save must NOT re-mark models complete after external switch A -> B"
        );

        // Case (b): Same-fingerprint live_model dependency added before Continue ->
        // fresh refresh_checked sees newly missing model and does NOT mark "models" complete.
        let dir2 = tempfile::tempdir().unwrap();
        let data2 = crate::test_support::test_paths(dir2.path()).data_dir;
        std::fs::create_dir_all(&data2).unwrap();
        let mut cfg2 = Config::default();
        cfg2.save(&data2).unwrap();
        let fp2 = cfg2.profile.speech_profile_fingerprint();
        let fp2_c = fp2.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        let state2 = state_with_fake_cli(cx, dir2.path(), move |req, _| {
            if req.full_joined().contains("models list") {
                let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Ok(serde_json::json!({
                        "active_speech_profile": { "speech_profile_fingerprint": fp2_c },
                        "profile_models": ["parakeet-tdt-0.6b-v3"],
                        "models": [{"id": "parakeet-tdt-0.6b-v3", "roles": ["asr"], "state": "installed", "license_verified": true}]
                    }));
                }
                return Ok(serde_json::json!({
                    "active_speech_profile": { "speech_profile_fingerprint": fp2_c },
                    "profile_models": ["parakeet-tdt-0.6b-v3", "newly-added-live"],
                    "models": [
                        {"id": "parakeet-tdt-0.6b-v3", "roles": ["asr"], "state": "installed", "license_verified": true},
                        {"id": "newly-added-live", "roles": ["live"], "state": "missing", "license_verified": true}
                    ]
                }));
            }
            Ok(serde_json::json!({}))
        });
        let win2 = cx.add_window(|window, cx| {
            let mut view = SetupAssistant::new(state2.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });
        state2.update(cx, |s, cx| {
            s.model_catalog().update(cx, |c, cx| c.refresh(cx))
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        win2.update(cx, |this, _, cx| this.save_language(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "Continue reads the model list again before it saves"
        );
        let disk2 = Config::load(&data2).unwrap();
        assert!(
            !disk2.setup.completed_steps.iter().any(|s| s == "models"),
            "fresh refresh_checked must prevent completing models when live_model is missing"
        );
    }

    #[gpui::test]
    fn setup_models_stays_on_step_when_refreshed_profile_cannot_resolve(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let fp = Config::default().profile.speech_profile_fingerprint();
        let fp_c = fp.clone();
        let list_calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&list_calls);
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            if req.full_joined().contains("models list") {
                let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Ok(serde_json::json!({
                        "active_speech_profile": { "speech_profile_fingerprint": fp_c },
                        "profile_models": ["acorn"],
                        "models": [{"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "installed", "bytes": 1000}]
                    }));
                }
                return Ok(serde_json::json!({
                    "active_speech_profile": { "speech_profile_fingerprint": fp_c },
                    "profile_models_error": "Selected VAD model 'custom-vad' is missing from models.toml.",
                    "models": [{"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "installed", "bytes": 1000}]
                }));
            }
            Ok(serde_json::json!({}))
        });

        cx.update(gpui::init);
        let win = cx.add_window(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });
        state.update(cx, |s, cx| {
            s.model_catalog().update(cx, |c, cx| c.refresh(cx))
        });
        cx.run_until_parked();
        assert_eq!(list_calls.load(Ordering::SeqCst), 1);

        win.update(cx, |this, _, cx| this.save_language(cx))
            .unwrap();
        cx.run_until_parked();

        assert_eq!(list_calls.load(Ordering::SeqCst), 2);
        win.read_with(cx, |this, _| {
            assert_eq!(
                this.step,
                Step::Models,
                "resolution error on refreshed profile must keep Setup on Models"
            );
            assert!(
                this.progress_error
                    .as_ref()
                    .is_some_and(|e| e.text_in(Locale::EnUs).contains("custom-vad")),
                "resolution error must be surfaced: {:?}",
                this.progress_error
            );
        })
        .unwrap();
        let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let disk = Config::load(&data_dir).unwrap();
        assert!(
            !disk.setup.completed_steps.iter().any(|s| s == "models"),
            "models step must not be marked complete when profile resolution failed"
        );
    }

    #[gpui::test]
    fn setup_confirmation_failure_follows_language_after_catalog_recovers(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let fp = Config::default().profile.speech_profile_fingerprint();
        let confirmed = fp.clone();
        let fail = Arc::new(AtomicBool::new(false));
        let fail_next = fail.clone();
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            if req.joined() != "models list" {
                return Ok(serde_json::json!({}));
            }
            if fail_next.swap(false, Ordering::SeqCst) {
                return Err(CliError::new("spawn", "/synthetic/private/tool"));
            }
            Ok(serde_json::json!({
                "active_speech_profile": { "speech_profile_fingerprint": confirmed },
                "profile_models": ["acorn"],
                "models": [{"id":"acorn", "state":"installed", "roles":["asr"], "license_verified":true}]
            }))
        });
        cx.update(gpui::init);
        let (_view, vcx) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });
        vcx.run_until_parked();
        let downloads = state.read_with(vcx, |s, _| s.model_downloads().clone());
        let catalog = state.read_with(vcx, |s, _| s.model_catalog().clone());
        fail.store(true, Ordering::SeqCst);
        downloads.update(vcx, |d, cx| {
            assert!(d.retry_save_completion(state.clone(), fp, cx))
        });
        vcx.run_until_parked();
        assert!(catalog.read_with(vcx, |c, _| c.error().is_some()));

        // A separate refresh restores the installed rows without retrying the progress save.
        vcx.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        catalog.update(vcx, |c, cx| c.refresh(cx));
        vcx.run_until_parked();
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            vcx.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let label = tree.read(tree.find("setup-models-save-error")).1;
                assert!(
                    label.contains(i18n::t_in(locale, Key::FeedbackCauseToolFailed)),
                    "{label}"
                );
                assert!(!label.contains("/synthetic"));
                tree.find("setup-retry-save-models");
            });
        }
    }

    #[gpui::test]
    fn setup_save_retry_requires_explicit_profile_identity_and_never_redownloads(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lists = Arc::new(AtomicUsize::new(0));
        let calls = lists.clone();
        let fp = Config::default().profile.speech_profile_fingerprint();
        let confirmed = fp.clone();
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            assert_eq!(req.joined(), "models list");
            let mut list = serde_json::json!({
                "profile_models": ["acorn"],
                "models": [{"id":"acorn", "state":"installed", "roles":["asr"]}]
            });
            if calls.fetch_add(1, Ordering::SeqCst) != 0 {
                list["active_speech_profile"] =
                    serde_json::json!({"speech_profile_fingerprint": confirmed});
            }
            Ok(list)
        });
        let downloads = state.read_with(cx, |s, _| s.model_downloads().clone());
        for expected in [false, true] {
            downloads.update(cx, |d, cx| {
                d.completion_save_error = Some((
                    fp.clone(),
                    Outcome::Failure(
                        Key::SettingsSaveFailed,
                        SetupCause::Label(Key::FeedbackCauseSettings),
                    ),
                ));
                assert!(d.retry_save_completion(state.clone(), fp.clone(), cx));
                assert!(!d.retry_save_completion(state.clone(), fp.clone(), cx));
                assert!(!d.running());
                assert!(!d.retry_linux_ocr(state.clone(), cx));
            });
            assert!(state.read_with(cx, |state, cx| state.model_catalog().read(cx).is_busy(cx)));
            cx.run_until_parked();
            state.read_with(cx, |s, _| {
                let saved = Config::load(&s.paths().data_dir).unwrap();
                assert_eq!(
                    saved.setup.completed_steps,
                    s.config().setup.completed_steps
                );
                assert_eq!(
                    saved.setup.completed_steps.iter().any(|id| id == "models"),
                    expected
                );
            });
        }
        assert_eq!(lists.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    fn setup_completion_confirmation_single_refresh_can_cancel_and_retry_save_guard(
        cx: &mut TestAppContext,
    ) {
        // (a) Normal SpeechProfile::Done with BOTH Settings and Setup open AND an armed
        // debounce timer invokes `models list` EXACTLY ONCE after transfer ends, marks
        // "models" complete, and omits Cancel in Activity & Setup while saving_completion.
        let dir = tempfile::tempdir().unwrap();
        let data = crate::test_support::test_paths(dir.path()).data_dir;
        std::fs::create_dir_all(&data).unwrap();
        let mut cfg = Config::default();
        cfg.save(&data).unwrap();
        let fp = cfg.profile.speech_profile_fingerprint();
        let fp_c = fp.clone();

        let post_pull_lists = Arc::new(AtomicUsize::new(0));
        let post_pull_c = Arc::clone(&post_pull_lists);
        let pull_done = Arc::new(AtomicBool::new(false));
        let pull_done_c = Arc::clone(&pull_done);

        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            let full = req.full_joined();
            if full.contains("models pull") {
                pull_done_c.store(true, Ordering::SeqCst);
                return Ok(serde_json::json!({"installed": "test-asr"}));
            }
            if full.contains("models list") {
                let done = pull_done_c.load(Ordering::SeqCst);
                if done {
                    post_pull_c.fetch_add(1, Ordering::SeqCst);
                }
                return Ok(serde_json::json!({
                    "active_speech_profile": { "speech_profile_fingerprint": fp_c },
                    "profile_models": ["test-asr"],
                    "models": [{"id": "test-asr", "display_name": "Test ASR", "roles": ["asr"],
                                "state": if done { "installed" } else { "missing" },
                                "license_verified": true, "bytes": 1_000_000}]
                }));
            }
            Ok(serde_json::json!({}))
        });

        cx.update(gpui::init);
        let _settings = cx.add_window(|window, cx| {
            crate::views::settings::SettingsView::open_for_test(
                state.clone(),
                fake_deps(),
                crate::state::SettingsPage::SpeechModels,
                window,
                cx,
            )
        });
        let (setup, setup_vcx) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });
        setup_vcx.run_until_parked();
        assert_eq!(post_pull_lists.load(Ordering::SeqCst), 0);

        // Observe ModelDownloads live to verify `saving_completion` + `!can_cancel()` + Activity
        // omitting Cancel during the live confirmation window.
        let saw_finalizing = Arc::new(AtomicBool::new(false));
        let saw_c = Arc::clone(&saw_finalizing);
        let _obs = setup_vcx.update(|_, cx| {
            let downloads = state.read(cx).model_downloads().clone();
            cx.observe(&downloads, move |downloads, cx| {
                let d = downloads.read(cx);
                if d.saving_completion {
                    assert!(!d.can_cancel());
                    let item = d.activity_download().unwrap().item(Locale::EnUs);
                    assert!(
                        item.actions.is_empty(),
                        "Activity must expose NO Cancel action during saving_completion"
                    );
                    saw_c.store(true, Ordering::SeqCst);
                }
            })
        });

        // Arm a pending debounce timer right before starting download.
        setup_vcx.update(|_, cx| {
            state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.schedule_refresh(cx));
            setup.update(cx, |this, cx| assert!(this.download_profile(cx)));
        });
        setup_vcx.executor().advance_clock(Duration::from_secs(1));
        setup_vcx.run_until_parked();

        assert!(
            saw_finalizing.load(Ordering::SeqCst),
            "live SpeechProfile::Done must enter saving_completion with Finalizing Activity"
        );
        assert_eq!(
            post_pull_lists.load(Ordering::SeqCst),
            1,
            "normal SpeechProfile::Done with both windows open must run models list exactly once"
        );
        assert!(state.read_with(setup_vcx, |s, _| {
            s.config()
                .setup
                .completed_steps
                .iter()
                .any(|id| id == Step::Models.id())
        }));
        assert!(state.read_with(setup_vcx, |s, cx| {
            s.model_downloads()
                .read(cx)
                .done_for_speech_profile(&s.config().profile)
        }));

        // Also assert Setup's matching-profile transfer UI omits Cancel outright while saving_completion is true.
        setup_vcx.update(|window, cx| {
            state
                .read(cx)
                .model_downloads()
                .clone()
                .update(cx, |d, cx| {
                    d.purpose = Some(DownloadPurpose::SpeechProfile {
                        fingerprint: fp.clone(),
                    });
                    d.stop = None;
                    d.saving_completion = true;
                    d.set_status(
                        DownloadStatus::Running {
                            percent: 100,
                            total: 1_000_000,
                        },
                        cx,
                    );
                });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("setup-download-state");
            assert!(
                tree.all("cancel-download-profile").is_empty(),
                "Setup must omit Cancel button outright during saving_completion"
            );
        });
    }

    #[gpui::test]
    fn delayed_confirmation_after_external_switch_omits_cancel_in_activity_and_setup(
        cx: &mut TestAppContext,
    ) {
        // Profile B has a matching catalog with missing models,
        // while profile A's download is in `saving_completion` (`can_cancel() == false`).
        // Assert "Waiting for current download…" is visible AND Cancel is absent in both Activity & Setup.
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, vcx) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });

        let mut cfg_b = Config::default();
        cfg_b.profile.asr = "whisper-small".into();
        let fp_b = cfg_b.profile.speech_profile_fingerprint();
        let fp_a = Config::default().profile.speech_profile_fingerprint();
        assert_ne!(fp_a, fp_b);

        vcx.update(|window, cx| {
            state.update(cx, |s, cx| s.set_config(cfg_b.clone(), cx));
            let list_b = parse_models_list(&serde_json::json!({
                "active_speech_profile": { "speech_profile_fingerprint": fp_b },
                "profile_models": ["whisper-small"],
                "models": [{"id": "whisper-small", "display_name": "Whisper Small", "roles": ["asr"], "state": "missing", "license_verified": true, "bytes": 500_000_000}]
            }));
            state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(list_b, cx));
            // Simulate profile A's download in saving_completion (stop = None, saving_completion = true).
            state.read(cx).model_downloads().clone().update(cx, |d, cx| {
                d.purpose = Some(DownloadPurpose::SpeechProfile { fingerprint: fp_a });
                d.stop = None;
                d.saving_completion = true;
                d.set_status(
                    DownloadStatus::Running {
                        percent: 100,
                        total: 500_000_000,
                    },
                    cx,
                );
                assert!(!d.can_cancel());
                let item = d.activity_download().unwrap().item(Locale::EnUs);
                assert!(item.actions.is_empty());
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-download-state")).1,
                "Waiting for current download…"
            );
            assert!(
                tree.all("cancel-download-profile").is_empty(),
                "non-matching transfer UI must omit Cancel when can_cancel() is false"
            );
        });
        let _ = setup;
    }

    #[test]
    fn linux_ocr_prefers_the_catalog_and_keeps_the_registry_name_before_load() {
        let fallback = DownloadModel::linux_ocr(&Default::default());
        let registry = broscribe_models::Registry::builtin().unwrap();
        let entry = registry
            .models
            .iter()
            .find(|m| m.id == fallback.id)
            .unwrap();
        assert_eq!(fallback.name, entry.display_name);
        assert!(!fallback.installed);

        let list = parse_models_list(&serde_json::json!({"models": [{
            "id": fallback.id, "display_name": "Synthetic OCR", "roles": ["ocr"],
            "state": "installed", "bytes": 42, "license_verified": true
        }]}));
        let model = DownloadModel::linux_ocr(&list);
        assert_eq!(model.name.as_deref(), Some("Synthetic OCR"));
        assert_eq!(model.bytes, 42);
        assert!(model.installed);
    }

    #[gpui::test]
    fn setup_offers_no_download_that_it_cannot_start(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let mut deps = fake_deps();
        deps.system = Arc::new(crate::test_support::ModelsVolume);
        let (setup, vcx) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), deps, window, cx);
            view.step = Step::Models;
            view.load_machine(cx);
            view
        });
        vcx.run_until_parked();
        let free = setup.read_with(vcx, |setup, _| setup.machine.as_ref().unwrap().free_disk);
        assert_eq!(free, Some(900_000_000), "where the models go");
        let fingerprint = Config::default().profile.speech_profile_fingerprint();
        for (verified, supported) in [(true, true), (false, true), (true, false)] {
            vcx.update(|window, cx| {
                let list = parse_models_list(&serde_json::json!({
                    "active_speech_profile": {"speech_profile_fingerprint": fingerprint},
                    "profile_models": ["acorn"],
                    "models": [{"id": "acorn", "display_name": "Acorn", "state": "missing",
                        "bytes": 500_000_000, "license": "C-1", "license_verified": verified,
                        "platform_supported": supported}]
                }));
                let app = state.read(cx);
                let (catalog, downloads) =
                    (app.model_catalog().clone(), app.model_downloads().clone());
                catalog.update(cx, |c, cx| c.set_list_for_tests(list, cx));
                downloads.update(cx, |d, cx| {
                    let fingerprint = fingerprint.clone();
                    d.purpose = Some(DownloadPurpose::SpeechProfile { fingerprint });
                    let why = CliError::new("io", "synthetic");
                    let why = DownloadFailure::new(Some("Acorn"), why);
                    d.set_status(DownloadStatus::Failed(why), cx);
                });
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let can = verified && supported;
                let shown = |id: &str| !tree.all(id).is_empty();
                assert_eq!(shown("setup-download-retry"), can, "{verified} {supported}");
                assert_eq!(setup.read(cx).primary_enabled(cx), can);
                assert_eq!(shown("setup-licence-acorn"), !verified);
                assert_eq!(shown("setup-unsupported-acorn"), !supported);
            });
        }
    }

    fn installed_speech_models(fp: &str) -> Value {
        serde_json::json!({
            "active_speech_profile": { "speech_profile_fingerprint": fp },
            "profile_models": ["m1", "m2"],
            "models": [
                {"id": "m1", "display_name": "M1", "roles": ["asr"], "state": "installed", "bytes": 100_000, "license_verified": true},
                {"id": "m2", "display_name": "M2", "roles": ["vad"], "state": "installed", "bytes": 200_000, "license_verified": true}
            ]
        })
    }

    #[gpui::test]
    fn ocr_isolation_precedence_and_ready_resolution_repair_link(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let (setup, vcx) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Ready;
            view
        });
        let profile = state.read_with(vcx, |s, _| s.config().profile.clone());
        let fp = profile.speech_profile_fingerprint();

        // 1. Fresh assistant with installed speech models (purpose == None) + LinuxOcr running:
        // Step::Ready still renders "Speech models downloaded · …", sidebar & tooltip stay isolated!
        vcx.update(|window, cx| {
            let installed_list = parse_models_list(&installed_speech_models(&fp));
            state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(installed_list, cx));
            state
                .read(cx)
                .model_downloads()
                .clone()
                .update(cx, |d, cx| {
                    d.set_linux_ocr_status_for_test(
                        DownloadStatus::Running {
                            percent: 40,
                            total: 10_000_000,
                        },
                        true,
                        cx,
                    );
                    let download = d.activity_download().unwrap();
                    assert!(download.id.starts_with("setup-linux-ocr-download:"));
                    for locale in Locale::ALL {
                        let item = download.item(locale);
                        assert!(
                            item.label
                                .contains(i18n::t_in(locale, Key::ActivityDownloadOcr))
                        );
                    }
                    assert!(d.percent_for_speech_profile(&profile).is_none());
                });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-download-state")).1,
                "Speech models downloaded · 300 KB"
            );
        });

        // 2. LinuxOcr running + catalog error -> Step::Ready renders "Speech models · status unavailable".
        vcx.update(|window, cx| {
            state.read(cx).model_catalog().clone().update(cx, |c, cx| {
                c.set_error_for_tests("catalog unavailable".into(), cx)
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-models")).1,
                "Speech models · status unavailable"
            );
        });

        // 3. `required_profile_models == Err(_)` on Step::Ready -> "Speech models · status unavailable"
        // WITH repair link to Settings -> Transcription (never "not downloaded").
        vcx.update(|window, cx| {
            let broken_list = parse_models_list(&serde_json::json!({
                "active_speech_profile": { "speech_profile_fingerprint": fp },
                "profile_models_error": "invalid live_model reference",
                "models": []
            }));
            state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(broken_list, cx));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-models")).1,
                "Speech models · status unavailable"
            );
            assert!(
                tree.nodes
                    .iter()
                    .any(|n| n.name == "Open Speech models settings"),
                "broken profile resolution on Step::Ready must link to Speech models settings"
            );
        });

        // 4. Failed speech download followed by external installation -> shows "Speech models downloaded · …"
        // summed from required rows without obsolete Retry button.
        vcx.update(|window, cx| {
            setup.update(cx, |this, cx| {
                this.step = Step::Models;
                cx.notify();
            });
            state.read(cx).model_downloads().clone().update(cx, |d, cx| {
                d.purpose = Some(DownloadPurpose::SpeechProfile {
                    fingerprint: fp.clone(),
                });
                d.set_status(DownloadStatus::Failed(DownloadFailure::new(Some("Acorn"), CliError::new("io", "old network error"))), cx);
            });
            let installed_list = parse_models_list(&serde_json::json!({
                "active_speech_profile": { "speech_profile_fingerprint": fp },
                "profile_models": ["m1"],
                "models": [{"id": "m1", "display_name": "M1", "roles": ["asr"], "state": "installed", "bytes": 500_000, "license_verified": true}]
            }));
            state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(installed_list, cx));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-download-state")).1,
                "Speech models downloaded · 500 KB"
            );
            assert!(tree.all("setup-download-retry").is_empty());
        });

        // 5. Failed completion save persists across a LinuxOcr transfer and exposes guarded
        // save-only "Retry saving setup progress" button.
        vcx.update(|window, cx| {
            state
                .read(cx)
                .model_downloads()
                .clone()
                .update(cx, |d, cx| {
                    d.completion_save_error = Some((
                        fp.clone(),
                        Outcome::Failure(
                            Key::SettingsSaveFailed,
                            SetupCause::Label(Key::FeedbackCauseSettings),
                        ),
                    ));
                    d.set_linux_ocr_status_for_test(
                        DownloadStatus::Failed(DownloadFailure::new(
                            Some("OCR"),
                            CliError::new("io", "ocr failed"),
                        )),
                        false,
                        cx,
                    );
                });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("setup-models-save-error");
            assert_eq!(
                tree.read(tree.find("setup-retry-save-models")),
                ("Button", "Retry saving setup progress")
            );
        });
    }

    #[gpui::test]
    fn cross_window_settings_and_setup_step1_share_catalog_ranking_and_busy_gating(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(gpui::init);
        let _settings = cx.add_window(|window, cx| {
            crate::views::settings::SettingsView::open_for_test(
                state.clone(),
                fake_deps(),
                crate::state::SettingsPage::General,
                window,
                cx,
            )
        });
        let (setup, setup_vcx) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::Models;
            view
        });

        let profile = state.read_with(setup_vcx, |s, _| s.config().profile.clone());
        let fp = profile.speech_profile_fingerprint();

        // Populate catalog with 3 ASR models (1 strong pt-BR, 1 English-only, 1 custom unverified).
        setup_vcx.update(|window, cx| {
            state.update(cx, |s, cx| {
                let mut c = s.config().clone();
                c.set_preferred_languages(["pt-BR"]).unwrap();
                s.set_config(c, cx);
            });
            let list = parse_models_list(&serde_json::json!({
                "active_speech_profile": { "speech_profile_fingerprint": fp },
                "profile_models": [profile.asr],
                "models": [
                    {
                        "id": "moonshine-en",
                        "display_name": "Moonshine English",
                        "roles": ["asr"],
                        "languages": ["en"],
                        "language_scores": {"en": 4},
                        "bytes": 250_000_000,
                        "license_verified": true,
                        "state": "missing"
                    },
                    {
                        "id": profile.asr,
                        "display_name": "Whisper Multilingual",
                        "roles": ["asr"],
                        "languages": ["*"],
                        "language_scores": {"pt": 5, "en": 5},
                        "bytes": 800_000_000,
                        "license_verified": true,
                        "state": "installed"
                    },
                    {
                        "id": "custom-unverified",
                        "display_name": "Custom ASR",
                        "roles": ["asr"],
                        "languages": ["*"],
                        "bytes": 100_000_000,
                        "license_verified": false,
                        "state": "missing"
                    }
                ]
            }));
            state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(list, cx));

            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            // Best for you badge + a11y label on top pt-BR choice.
            let rec_node = &tree.nodes[tree.find(&format!("speech-model-{}", profile.asr))];
            assert!(
                rec_node.name.contains("Best for you"),
                "top pt-BR choice must carry Best for you in accessibility label: {}",
                rec_node.name
            );
            // Custom unverified ASR option is disabled with Settings › Speech models guidance.
            let unverified = &tree.nodes[tree.find("speech-model-custom-unverified")];
            assert!(
                unverified
                    .name
                    .contains("Unverified license · confirm in Settings › Speech models"),
                "unverified custom ASR must explain Settings › Speech models: {}",
                unverified.name
            );
        });

        // While Settings has a model action running, Setup gates audio_check,
        // passage_language, Continue, and shows "Waiting for model actions in Settings…".
        let set_pull = |cx: &mut App, pull: Option<PullState>| {
            let catalog = state.read(cx).model_catalog().clone();
            catalog.update(cx, |c, cx| {
                c.pulls_mut_for_tests().clear();
                c.pulls_mut_for_tests()
                    .extend(pull.map(|pull| ("custom-unverified".to_owned(), pull)));
                cx.notify();
            });
        };
        setup_vcx.update(|_, cx| set_pull(cx, Some(PullState::Running(None))));
        setup_vcx.update(|window, cx| {
            let s = setup.read(cx);
            assert!(s.model_action_busy(cx));
            assert!(!s.can_change_passage_language(cx));
            assert!(!s.primary_enabled(cx));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-settings-busy")).1,
                "Waiting for model actions in Settings…"
            );
        });

        setup_vcx.update(|_, cx| {
            set_pull(cx, None);
            assert!(!setup.read(cx).model_action_busy(cx));
        });
    }

    fn setup_in_root(
        cx: &mut TestAppContext,
        state: Entity<AppState>,
    ) -> (Entity<SetupAssistant>, &mut gpui::VisualTestContext) {
        let mut setup = None;
        let (_, visual) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| SetupAssistant::new(state, fake_deps(), window, cx));
            setup = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        (setup.unwrap(), visual)
    }

    #[gpui::test]
    fn p6_4_setup_step1_your_languages_preselects_best_model_and_preserves_automatic_default(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::preferred_languages::PreferredLanguageAction;

        let dir = tempfile::tempdir().unwrap();
        let data = crate::test_support::test_paths(dir.path()).data_dir;
        let log = dir.path().join("args.log");
        let log_for_fake = log.clone();
        let data_for_fake = data.clone();
        let make_models_json = |active_asr: &str| {
            serde_json::json!({
                "models": [
                    {
                        "id": "parakeet-tdt-0.6b-v3",
                        "display_name": "Parakeet TDT",
                        "roles": ["asr"],
                        "languages": ["en", "pt"],
                        "language_scores": {"en": 5, "pt": 5, "ja": 0},
                        "accuracy": 4,
                        "speed": 5,
                        "bytes": 487_000_000,
                        "license_verified": true,
                        "platform_supported": true,
                        "state": "installed",
                        "active_for": if active_asr == "parakeet-tdt-0.6b-v3" { serde_json::json!(["asr"]) } else { serde_json::json!([]) }
                    },
                    {
                        "id": "whisper-large-v3",
                        "display_name": "Whisper large-v3",
                        "roles": ["asr"],
                        "languages": ["*"],
                        "language_scores": {"en": 5, "pt": 5, "ja": 5, "fr": 4},
                        "accuracy": 5,
                        "speed": 2,
                        "bytes": 1_081_000_000,
                        "license_verified": true,
                        "platform_supported": true,
                        "state": "installed",
                        "active_for": if active_asr == "whisper-large-v3" { serde_json::json!(["asr"]) } else { serde_json::json!([]) }
                    },
                    {
                        "id": "whisper-small",
                        "display_name": "Whisper small",
                        "roles": ["asr"],
                        "languages": ["*"],
                        "language_scores": {"en": 4, "pt": 4, "ja": 3, "fr": 2},
                        "accuracy": 3,
                        "speed": 4,
                        "bytes": 190_000_000,
                        "license_verified": true,
                        "platform_supported": true,
                        "state": "installed",
                        "active_for": if active_asr == "whisper-small" { serde_json::json!(["asr"]) } else { serde_json::json!([]) }
                    }
                ],
                "profiles": [
                    {
                        "id": "default",
                        "asr": active_asr,
                        "active": true
                    }
                ]
            })
        };
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            append_line(&log_for_fake, &req.joined());
            let words = req.words();
            if words.first().map(AsRef::<str>::as_ref) == Some("models")
                && words.get(1).map(AsRef::<str>::as_ref) == Some("use")
                && words.get(2).map(AsRef::<str>::as_ref) == Some("asr")
                && let Some(target) = words.get(3)
            {
                let target = target.to_string();
                let mut cfg = Config::load(&data_for_fake).unwrap_or_default();
                cfg.profile.asr = target.clone();
                cfg.save(&data_for_fake).unwrap();
                return Ok(make_models_json(&target));
            }
            let current_asr = Config::load(&data_for_fake).unwrap_or_default().profile.asr;
            Ok(make_models_json(&current_asr))
        });

        cx.update(crate::ui::theme::init);
        let (setup, visual) = setup_in_root(cx, state.clone());

        setup.update(visual, |this, cx| this.go_to(Step::Models, cx));
        visual.run_until_parked();

        // With default ["en"], parakeet-tdt-0.6b-v3 already wins; zero unprompted `models use`.
        let initial_log = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !initial_log.contains("models use asr"),
            "must not spawn `models use` when default already matches Best for you: {initial_log}"
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-your-languages-chip-en")),
                ("Label", "EN · English")
            );
            let parakeet = &tree.nodes[tree.find("speech-model-parakeet-tdt-0.6b-v3")];
            assert!(parakeet.name.contains("Best for you"), "{}", parakeet.name);
            assert!(parakeet.name.contains("EN 5/5"), "{}", parakeet.name);
        });

        // Adding "ja" persists ["en", "ja"], keeps default_language == None, and auto-preselects whisper-large-v3.
        setup.update(visual, |this, cx| {
            this.apply_preferred_language_action(PreferredLanguageAction::Add("ja".into()), cx);
        });
        visual.run_until_parked();
        let cfg_after_ja = Config::load(&data).unwrap();
        assert_eq!(
            cfg_after_ja.effective_preferred_languages(),
            vec!["en", "ja"]
        );
        assert_eq!(cfg_after_ja.default_language, None);
        assert_eq!(cfg_after_ja.profile.asr, "whisper-large-v3");
        assert!(
            std::fs::read_to_string(&log).unwrap().contains(
                "models use asr whisper-large-v3 --preselect-asr-from parakeet-tdt-0.6b-v3 --preselect-languages en,ja"
            )
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let whisper = &tree.nodes[tree.find("speech-model-whisper-large-v3")];
            assert!(whisper.name.contains("Best for you"), "{}", whisper.name);
            let parakeet = &tree.nodes[tree.find("speech-model-parakeet-tdt-0.6b-v3")];
            assert!(
                parakeet.name.contains("JA not supported"),
                "{}",
                parakeet.name
            );
        });

        // A manual selection must never be overwritten by subsequent chip edits.
        setup.update(visual, |this, cx| {
            this.choose_speech_model("whisper-small".into(), cx);
        });
        visual.run_until_parked();
        assert_eq!(Config::load(&data).unwrap().profile.asr, "whisper-small");
        setup.update(visual, |this, cx| {
            this.apply_preferred_language_action(PreferredLanguageAction::Add("fr".into()), cx);
        });
        visual.run_until_parked();
        let cfg_after_fr = Config::load(&data).unwrap();
        assert_eq!(
            cfg_after_fr.effective_preferred_languages(),
            vec!["en", "ja", "fr"]
        );
        assert_eq!(cfg_after_fr.profile.asr, "whisper-small");
        assert_eq!(cfg_after_fr.default_language, None);

        // Continuing completes the languages step while leaving default_language unset (Automatic).
        setup.update(visual, |this, cx| {
            this.save_language(cx);
        });
        visual.run_until_parked();
        let cfg_final = Config::load(&data).unwrap();
        assert!(
            cfg_final
                .setup
                .completed_steps
                .iter()
                .any(|s| s == "languages")
        );
        assert_eq!(cfg_final.default_language, None);
    }

    #[gpui::test]
    fn p6_4_setup_never_overwrites_existing_model_or_completed_step_or_active_download(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::preferred_languages::PreferredLanguageAction;

        let catalog_json = serde_json::json!({
            "models": [
                {
                    "id": "parakeet-tdt-0.6b-v3",
                    "display_name": "Parakeet TDT",
                    "roles": ["asr"],
                    "languages": ["en"],
                    "language_scores": {"en": 5, "ja": 0},
                    "accuracy": 4,
                    "speed": 5,
                    "bytes": 487_000_000,
                    "license_verified": true,
                    "platform_supported": true,
                    "state": "installed"
                },
                {
                    "id": "whisper-large-v3",
                    "display_name": "Whisper large-v3",
                    "roles": ["asr"],
                    "languages": ["*"],
                    "language_scores": {"en": 5, "ja": 5},
                    "accuracy": 5,
                    "speed": 2,
                    "bytes": 1_081_000_000,
                    "license_verified": true,
                    "platform_supported": true,
                    "state": "installed"
                },
                {
                    "id": "whisper-small",
                    "display_name": "Whisper small",
                    "roles": ["asr"],
                    "languages": ["*"],
                    "language_scores": {"en": 4, "ja": 3},
                    "accuracy": 3,
                    "speed": 4,
                    "bytes": 190_000_000,
                    "license_verified": true,
                    "platform_supported": true,
                    "state": "installed"
                }
            ],
            "profiles": []
        });

        // A non-default model, an explicit choice of the default, or any of these saved
        // steps must independently prevent automatic selection.
        let default_asr = "parakeet-tdt-0.6b-v3";
        for (asr, explicit, completed_step) in [
            ("whisper-small", false, None),
            (default_asr, true, None),
            (default_asr, false, Some("languages")),
            (default_asr, false, Some("models")),
            (default_asr, false, Some(ASSISTANT_DONE)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("args.log");
            let log_for_fake = log.clone();
            let catalog_payload = catalog_json.clone();
            let mut initial = Config::default();
            if let Some(step) = completed_step {
                initial.setup.completed_steps.push(step.into());
            } else {
                initial.profile.asr = asr.into();
                initial.setup.asr_chosen = explicit;
            }
            initial.set_preferred_languages(["en", "ja"]).unwrap();
            let paths = crate::test_support::test_paths(dir.path());
            initial.save(&paths.data_dir).unwrap();
            let library = Library::open(dir.path().join("lib")).unwrap();
            let state = cx.new(|cx| {
                AppState::new(
                    crate::test_support::app_init_fake(paths, initial, library, move |req, _| {
                        append_line(&log_for_fake, &req.joined());
                        Ok(catalog_payload.clone())
                    }),
                    cx,
                )
            });
            cx.update(gpui::init);
            let window = cx.add_window(|window, cx| {
                let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
                view.go_to(Step::Models, cx);
                view
            });
            cx.run_until_parked();
            let recorded = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(
                !recorded.contains("models use"),
                "asr={asr} explicit={explicit} completed_step={completed_step:?}: {recorded}"
            );
            assert_eq!(
                window
                    .read_with(cx, |v, cx| v.state.read(cx).config().profile.asr.clone())
                    .unwrap(),
                asr
            );
        }

        // Case C: active model download blocks auto-preselect.
        {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("args.log");
            let log_for_fake = log.clone();
            let catalog_payload = catalog_json.clone();
            let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
                append_line(&log_for_fake, &req.joined());
                Ok(catalog_payload.clone())
            });
            cx.update(gpui::init);
            let window = cx.add_window(|window, cx| {
                SetupAssistant::new(state.clone(), fake_deps(), window, cx)
            });
            window
                .update(cx, |this, _, cx| {
                    this.go_to(Step::Models, cx);
                    let fp = this
                        .state
                        .read(cx)
                        .config()
                        .profile
                        .speech_profile_fingerprint();
                    this.download(cx).clone().update(cx, |d, cx| {
                        d.purpose = Some(DownloadPurpose::SpeechProfile { fingerprint: fp });
                        d.status = DownloadStatus::Running {
                            percent: 25,
                            total: 1000,
                        };
                        cx.notify();
                    });
                    this.apply_preferred_language_action(
                        PreferredLanguageAction::Add("ja".into()),
                        cx,
                    );
                })
                .unwrap();
            cx.run_until_parked();
            let recorded = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(!recorded.contains("models use"), "{recorded}");
            assert_eq!(
                state.read_with(cx, |s, _| s.config().profile.asr.clone()),
                "parakeet-tdt-0.6b-v3"
            );
        }

        // Case D: external ASR switch (e.g. Settings/CLI switching back to default ASR)
        // relinquishes auto-preselect and is never reverted.
        {
            let dir = tempfile::tempdir().unwrap();
            let data = crate::test_support::test_paths(dir.path()).data_dir;
            let data_for_fake = data.clone();
            let log = dir.path().join("args.log");
            let log_for_fake = log.clone();
            let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
                append_line(&log_for_fake, &req.joined());
                if req.args.first().and_then(|s| s.to_str()) == Some("models")
                    && req.args.get(1).and_then(|s| s.to_str()) == Some("use")
                {
                    let id = req
                        .args
                        .get(3)
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_owned();
                    Config::update(&data_for_fake, |c| {
                        c.profile.asr = id.clone();
                        Ok(())
                    })
                    .unwrap();
                    return Ok(serde_json::json!({"ok": true}));
                }
                Ok(catalog_json.clone())
            });
            cx.update(gpui::init);
            let window = cx.add_window(|window, cx| {
                let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
                view.go_to(Step::Models, cx);
                view
            });
            cx.run_until_parked();
            window
                .update(cx, |this, _, cx| {
                    this.apply_preferred_language_action(
                        PreferredLanguageAction::Add("ja".into()),
                        cx,
                    );
                })
                .unwrap();
            cx.run_until_parked();
            assert_eq!(
                state.read_with(cx, |s, _| s.config().profile.asr.clone()),
                "whisper-large-v3"
            );

            // Simulate Settings/CLI switching back to the default ASR while Setup is open.
            std::fs::write(&log, "").unwrap();
            Config::update(&data, |c| {
                c.profile.asr = "parakeet-tdt-0.6b-v3".into();
                Ok(())
            })
            .unwrap();
            let reloaded = Config::load(&data).unwrap();
            state.update(cx, |s, cx| s.set_config(reloaded, cx));
            cx.run_until_parked();
            let recorded = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(
                !recorded.contains("models use"),
                "external switch back to default ASR must not be reverted: {recorded}"
            );
            assert_eq!(
                state.read_with(cx, |s, _| s.config().profile.asr.clone()),
                "parakeet-tdt-0.6b-v3"
            );
        }

        // Case E: unverified-license top `Best for you` model is never auto-preselected.
        {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("args.log");
            let log_for_fake = log.clone();
            let unverified_catalog = serde_json::json!({
                "models": [
                    {
                        "id": "parakeet-tdt-0.6b-v3",
                        "display_name": "Parakeet TDT v3",
                        "roles": ["asr"],
                        "languages": ["en"],
                        "language_scores": {"en": 5, "ja": 0},
                        "accuracy": 4,
                        "speed": 5,
                        "bytes": 487_000_000,
                        "license_verified": true,
                        "platform_supported": true,
                        "state": "not_installed"
                    },
                    {
                        "id": "custom-unverified-ja",
                        "display_name": "Custom Unverified",
                        "roles": ["asr"],
                        "languages": ["*"],
                        "language_scores": {"en": 5, "ja": 5},
                        "accuracy": 5,
                        "speed": 4,
                        "bytes": 500_000_000,
                        "license_verified": false,
                        "platform_supported": true,
                        "state": "not_installed"
                    }
                ],
                "profiles": [{"id": "default", "asr": "parakeet-tdt-0.6b-v3", "active": true}]
            });
            let mut initial = Config::default();
            initial.set_preferred_languages(["en", "ja"]).unwrap();
            let paths = crate::test_support::test_paths(dir.path());
            initial.save(&paths.data_dir).unwrap();
            let library = Library::open(dir.path().join("lib")).unwrap();
            let state = cx.new(|cx| {
                AppState::new(
                    crate::test_support::app_init_fake(paths, initial, library, move |req, _| {
                        append_line(&log_for_fake, &req.joined());
                        Ok(unverified_catalog.clone())
                    }),
                    cx,
                )
            });
            cx.update(gpui::init);
            let _window = cx.add_window(|window, cx| {
                let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
                view.go_to(Step::Models, cx);
                view
            });
            cx.run_until_parked();
            let recorded = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(!recorded.contains("models use"), "{recorded}");
            assert_eq!(
                state.read_with(cx, |s, _| s.config().profile.asr.clone()),
                "parakeet-tdt-0.6b-v3"
            );
        }
    }

    #[gpui::test]
    fn p6_4_setup_step3_reading_passage_syncs_from_first_preferred_language_and_respects_guards(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let data = crate::test_support::test_paths(dir.path()).data_dir;
        let mut initial = Config::default();
        initial.set_preferred_languages(["pt-BR", "en"]).unwrap();
        let paths = crate::test_support::test_paths(dir.path());
        initial.save(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths, initial, library, move |req, _| {
                    let words = req.words();
                    let lang = words
                        .get(4)
                        .map(AsRef::<str>::as_ref)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("en");
                    Ok(serde_json::json!({
                        "lang": lang,
                        "passage": format!("synthetic reading ({lang})"),
                        "confirmation_phrase": "synthetic phrase",
                    }))
                }),
                cx,
            )
        });
        cx.update(gpui::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));

        // Step 3 loads passage for preferred_languages[0] ("pt-BR") when default_language is None.
        window
            .update(cx, |this, _, cx| {
                this.go_to(Step::Voice, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "pt-BR"
                );
            })
            .unwrap();

        // Reloading config with a new first preferred language refreshes the idle Step 3 passage.
        Config::update(&data, |c| {
            c.set_preferred_languages(["fr", "en"]).map(|_| ())
        })
        .unwrap();
        let reloaded = Config::load(&data).unwrap();
        state.update(cx, |s, cx| s.set_config(reloaded, cx));
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.passage.as_ref().unwrap().as_ref().unwrap().lang, "fr");
            })
            .unwrap();

        // Explicit manual reading choice is untouched by config changes.
        window
            .update(cx, |this, _, cx| {
                this.choose_passage_language("pt-BR", cx);
            })
            .unwrap();
        cx.run_until_parked();
        Config::update(&data, |c| c.set_preferred_languages(["en"]).map(|_| ())).unwrap();
        let reloaded = Config::load(&data).unwrap();
        state.update(cx, |s, cx| s.set_config(reloaded, cx));
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "pt-BR"
                );
            })
            .unwrap();

        // When clearing manual choice and starting capture, config changes must NOT interrupt capture;
        // once capture is cancelled, deferred sync catches up to the new language.
        Config::update(&data, |c| {
            c.set_preferred_languages(["fr", "en"]).map(|_| ())
        })
        .unwrap();
        window
            .update(cx, |this, _, cx| {
                this.passage_language = None;
                this.last_effective_passage_lang = Some("en".into());
                installed_voice_models(this, cx);
                this.helper = Some(Ok(HelperRoute::Native));
                this.start_capture(CapturePurpose::Passage, cx);
                assert!(!this.can_change_passage_language(cx));
                let reloaded = Config::load(&data).unwrap();
                this.state.update(cx, |s, cx| s.set_config(reloaded, cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert!(this.capture.is_some());
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "pt-BR",
                    "active capture must fence automatic passage invalidation"
                );
                this.cancel_capture(cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, window, cx| {
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "fr",
                    "cancelling capture must reconcile the deferred passage language"
                );
                // Changing preferred language during a reading check must reconcile as
                // soon as the check finishes NotReady, and starting capture must never
                // kick off a passage reload right before opening the microphone.
                this.name
                    .update(cx, |input, cx| input.set_value("Synthetic Me", window, cx));
                this.reading_check = Some(ReadingCheckJob {
                    generation: 99,
                    cancelled: Arc::default(),
                    ended: run_end().1,
                    dir: PathBuf::new(),
                });
                Config::update(&data, |c| c.set_preferred_languages(["en"]).map(|_| ())).unwrap();
                let reloaded = Config::load(&data).unwrap();
                this.state.update(cx, |s, cx| s.set_config(reloaded, cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "fr",
                    "active reading check must hold the current passage"
                );
                this.reading_checked(
                    99,
                    Clip {
                        samples: vec![0.1; 1600],
                        sample_rate: 16_000,
                        clipped: 0,
                    },
                    Ok(serde_json::json!({"ready": false, "checks": {"warnings": []}})),
                    cx,
                );
                // While the replacement passage is loading, start_reading refuses to open the mic.
                assert!(this.passage.is_none());
                this.start_reading(cx);
                assert!(this.identity_error.is_none());
                assert!(this.capture.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(
                    this.passage.as_ref().unwrap().as_ref().unwrap().lang,
                    "en",
                    "NotReady reading check must reconcile the deferred passage language"
                );
                // Starting capture directly when a deferred language change is pending
                // must never trigger an async passage reload before opening the mic.
                this.last_effective_passage_lang = Some("fr".into());
                let gen_before = this.passage_generation;
                this.start_capture(CapturePurpose::Passage, cx);
                assert!(this.capture.is_some());
                assert_eq!(this.passage_generation, gen_before);
                assert_eq!(this.passage.as_ref().unwrap().as_ref().unwrap().lang, "en");
                // A disconnected device releases the language guard just like Cancel.
                this.capture_failed(cx);
                assert!(this.capture_error.is_some());
                assert!(this.passage.is_none());
                assert_eq!(this.last_effective_passage_lang.as_deref(), Some("en"));
            })
            .unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn p6_4_setup_step1_layout_matrix_en_fr_light_dark_standard_largest_880_1280(
        cx: &mut TestAppContext,
    ) {
        use crate::i18n::Locale;
        use broscribe_core::config::{AppLanguage, ReadingSize, ThemeChoice};

        let dir = tempfile::tempdir().unwrap();
        let mut initial = Config::default();
        initial.profile.asr = "whisper-large-v3".into();
        initial
            .set_preferred_languages(["pt-BR", "fr-CA", "yue-Hant"])
            .unwrap();
        let paths = crate::test_support::test_paths(dir.path());
        initial.save(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let models = serde_json::json!({
            "models": [
                {
                    "id": "whisper-large-v3",
                    "display_name": "Whisper large-v3",
                    "roles": ["asr"],
                    "languages": ["*"],
                    "language_scores": {"pt": 5, "fr": 4},
                    "accuracy": 5,
                    "speed": 2,
                    "bytes": 1_081_000_000,
                    "license_verified": true,
                    "platform_supported": true,
                    "state": "installed"
                },
                {
                    "id": "parakeet-tdt-0.6b-v3",
                    "display_name": "Parakeet TDT",
                    "roles": ["asr"],
                    "languages": ["en"],
                    "language_scores": {"pt": 1, "fr": 0},
                    "accuracy": 4,
                    "speed": 5,
                    "bytes": 487_000_000,
                    "license_verified": true,
                    "platform_supported": true,
                    "state": "installed"
                }
            ],
            "profiles": [{"id": "default", "asr": "whisper-large-v3", "active": true}]
        });
        let reply = models.clone();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths, initial, library, move |_, _| {
                    Ok(reply.clone())
                }),
                cx,
            )
        });

        cx.update(crate::ui::theme::init);
        let (setup, visual) = setup_in_root(cx, state.clone());
        setup.update(visual, |view, cx| {
            crate::ui::follow_reading_size(&state, cx);
            view.go_to(Step::Models, cx);
            let catalog = state.read(cx).model_catalog().clone();
            catalog.update(cx, |c, cx| {
                let list = parse_models_list(&models);
                c.set_list_for_tests(list, cx);
            });
        });

        for (locale, expected_title, expected_best) in [
            (Locale::EnUs, "Your languages", "Best for you"),
            (Locale::FrFr, "Vos langues", "Le meilleur pour vous"),
            (Locale::PtBr, "Seus idiomas", "Melhor para você"),
        ] {
            for theme in [ThemeChoice::Light, ThemeChoice::Dark] {
                for size in [ReadingSize::Standard, ReadingSize::Largest] {
                    for width in [px(880.), px(1280.)] {
                        visual.simulate_resize(gpui::size(width, px(760.)));
                        visual.update(|window, cx| {
                            state.update(cx, |state, cx| {
                                let mut config = state.config().clone();
                                config.app.language = AppLanguage::Fixed(locale);
                                config.appearance.theme = theme;
                                config.appearance.reading_size = size;
                                state.set_config(config, cx);
                            });
                            crate::ui::apply_reading_size(size, cx);
                            crate::ui::theme::apply_theme_choice(theme, cx);
                            window.set_rem_size(cx.theme().font_size);
                        });
                        visual.run_until_parked();
                        visual.update(|window, cx| {
                            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                            assert_eq!(
                                tree.read(tree.find("setup-language-label")),
                                ("Label", expected_title),
                                "{locale:?}/{theme:?}/{size:?}/{width:?}"
                            );
                            let best = &tree.nodes[tree.find("speech-model-whisper-large-v3")];
                            assert!(
                                best.name.contains(expected_best),
                                "{locale:?}/{theme:?}/{size:?}/{width:?}: {}",
                                best.name
                            );
                        });
                        let body = visual.debug_bounds("setup-step-body").unwrap();
                        let footer = visual.debug_bounds("setup-footer").unwrap();
                        let chips = visual.debug_bounds("setup-your-languages-chips").unwrap();
                        let (choices, radio_bounds) = visual.update(|window, _| {
                            let snaps = gpui::base::test_support::snapshots(window);
                            let group = snaps
                                .iter()
                                .find(|node| {
                                    node.role() == Some(Role::RadioGroup)
                                        && node.path().last().is_some_and(|part| {
                                            part.to_string() == "setup-profile-choices"
                                        })
                                })
                                .expect("setup-profile-choices RadioGroup")
                                .bounds();
                            let radios: Vec<_> = snaps
                                .iter()
                                .filter(|node| {
                                    node.path().last().is_some_and(|part| {
                                        part.to_string().starts_with("speech-model-")
                                    })
                                })
                                .map(|node| node.bounds())
                                .collect();
                            (group, radios)
                        });
                        assert_eq!(radio_bounds.len(), 2);
                        for radio in radio_bounds {
                            assert!(
                                radio.left() >= body.left() && radio.right() <= body.right(),
                                "{locale:?}/{theme:?}/{size:?}/{width:?}: radio {radio:?} overflow {body:?}"
                            );
                        }
                        assert!(
                            chips.left() >= body.left() && chips.right() <= body.right(),
                            "{locale:?}/{theme:?}/{size:?}/{width:?}: chips {chips:?} overflow {body:?}"
                        );
                        assert!(
                            choices.left() >= body.left() && choices.right() <= body.right(),
                            "{locale:?}/{theme:?}/{size:?}/{width:?}: choices {choices:?} overflow {body:?}"
                        );
                        assert!(
                            body.bottom() <= footer.top() && footer.bottom() <= px(760.),
                            "{locale:?}/{theme:?}/{size:?}/{width:?}: footer overlap {body:?} vs {footer:?}"
                        );
                    }
                }
            }
        }
    }

    fn save_import_fixture(
        lib: &Library,
        started_at: chrono::DateTime<chrono::FixedOffset>,
        fp: &RecordingFingerprint,
    ) -> MeetingId {
        let id = lib.new_meeting_id().unwrap();
        lib.write(|tx| {
            let mut m = broscribe_core::schema::Meeting::new(
                id.clone(),
                broscribe_core::schema::Source::Import,
                started_at,
            );
            m.recording = Some(broscribe_core::schema::Recording {
                path: "audio.wav".into(),
                sha256: fp.sha256.clone(),
                bytes: fp.bytes,
                handling: broscribe_core::schema::Handling::Copy,
                state: broscribe_core::schema::RecordingState::Available,
                original_path: None,
                source_sha256: None,
                sources: Vec::new(),
                retention_override: None,
                delete_after: None,
            });
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Ok(id)
        })
        .unwrap()
    }

    #[gpui::test]
    fn cancel_try_survives_unrelated_corrupt_meeting_and_finds_saved_try(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let lib = state.read_with(cx, |s, _| s.library().clone());
        // Seed an unrelated corrupt meeting in an older year.
        let old_corrupt = lib.root().join("2025/01/2025-01-10_09-00_m-old001");
        std::fs::create_dir_all(&old_corrupt).unwrap();
        std::fs::write(old_corrupt.join("meeting.json"), b"{corrupt").unwrap();

        cx.update(gpui::init);
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.step = Step::TryIt;
            view
        });
        let make_pending_job = |view: &mut SetupAssistant, fp: RecordingFingerprint| {
            let lock = Arc::new(OnceLock::new());
            let _ = lock.set(fp);
            view.try_recording = Some(lock);
            let (over, ended) = run_end();
            drop(over);
            view.try_job = Some(VoiceJob {
                generation: view.capture_generation,
                session: unique_name("try", view.capture_generation),
                dir: PathBuf::new(),
                before: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                stop: Arc::new(AtomicBool::new(false)),
                ended: Some(ended),
                reading: None,
            });
            view.try_state = TryState::Running;
        };

        // 1. No Try-it meeting saved; old unrelated corrupt meeting must not yield Unverified.
        view.update(visual, |this, cx| {
            make_pending_job(
                this,
                RecordingFingerprint {
                    sha256: "a".repeat(64),
                    bytes: 4096,
                },
            );
            this.stop_try_transcription(cx);
        });
        visual.run_until_parked();
        view.read_with(visual, |this, _| {
            assert_eq!(this.try_state, TryState::Cancelled);
        });

        // 2. Today's folder has both a corrupt meeting and the published Try-it meeting.
        let now = broscribe_core::schema::now();
        let today_corrupt = lib.root().join(format!(
            "{}/{}/{}_00-00_m-bad002",
            now.format("%Y"),
            now.format("%m"),
            now.format("%Y-%m-%d"),
        ));
        std::fs::create_dir_all(&today_corrupt).unwrap();
        std::fs::write(today_corrupt.join("meeting.json"), b"{corrupt").unwrap();
        let saved_id = save_import_fixture(
            &lib,
            now,
            &RecordingFingerprint {
                sha256: "b".repeat(64),
                bytes: 8192,
            },
        );
        view.update(visual, |this, cx| {
            make_pending_job(
                this,
                RecordingFingerprint {
                    sha256: "b".repeat(64),
                    bytes: 8192,
                },
            );
            this.stop_try_transcription(cx);
        });
        visual.run_until_parked();
        view.read_with(visual, |this, _| match &this.try_state {
            TryState::Done(Ok(result)) => {
                assert_eq!(result.meeting.as_ref(), Some(&saved_id));
                assert!(result.saved_before_cancel);
            }
            other => panic!("expected saved Try-it meeting, got {other:?}"),
        });

        // 3. Today's folder still has a corrupt meeting and NO matching Try-it -> Unverified.
        view.update(visual, |this, cx| {
            make_pending_job(
                this,
                RecordingFingerprint {
                    sha256: "c".repeat(64),
                    bytes: 1024,
                },
            );
            this.stop_try_transcription(cx);
        });
        visual.run_until_parked();
        view.read_with(visual, |this, _| {
            assert_eq!(this.try_state, TryState::Unverified);
        });
    }

    #[test]
    fn find_published_try_meeting_handles_unreadable_dirs_misplaced_leaf_and_month_rollover() {
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
        let fp = RecordingFingerprint {
            sha256: "d".repeat(64),
            bytes: 2048,
        };
        let dec31 = chrono::NaiveDate::from_ymd_opt(2026, 12, 31)
            .unwrap()
            .and_hms_opt(23, 59, 0)
            .unwrap()
            .and_utc()
            .fixed_offset();
        let saved_id = save_import_fixture(&lib, dec31, &fp);

        // Misplaced older leaf sorting ahead of 2026/12 in reverse order must NOT break the scan.
        let misplaced = lib.root().join("2027/01/2025-01-10_09-00_m-old999");
        std::fs::create_dir_all(&misplaced).unwrap();
        std::fs::write(misplaced.join("meeting.json"), b"{corrupt").unwrap();

        // Unpublished sibling folder (no meeting.json) in the window is skipped cleanly.
        let unpublished = lib.root().join("2027/01/2027-01-01_00-01_m-draft1");
        std::fs::create_dir_all(&unpublished).unwrap();

        // Unreadable old branch (2025/01) is never walked.
        let old_dir = lib.root().join("2025/01/2025-01-10_09-00_m-locked");
        std::fs::create_dir_all(&old_dir).unwrap();
        #[cfg(unix)]
        let _restore_old = {
            use std::os::unix::fs::PermissionsExt as _;
            struct Restore(PathBuf);
            impl Drop for Restore {
                fn drop(&mut self) {
                    let _ =
                        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                }
            }
            let month = lib.root().join("2025/01");
            std::fs::set_permissions(&month, std::fs::Permissions::from_mode(0o000)).unwrap();
            Restore(month)
        };

        // Run spanning two months (today = 2027-01-01, cutoff = 2026-12-31) finds Dec 31 hit.
        let jan1 = chrono::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        assert_eq!(
            find_published_try_meeting(&lib, &fp, jan1).unwrap(),
            Some(saved_id.clone())
        );

        // Unreadable sibling in the active window: exact match STILL succeeds, miss returns Err.
        let sibling_corrupt = lib.root().join("2027/01/2027-01-01_00-02_m-bad001");
        std::fs::create_dir_all(&sibling_corrupt).unwrap();
        std::fs::write(sibling_corrupt.join("meeting.json"), b"{corrupt").unwrap();
        assert_eq!(
            find_published_try_meeting(&lib, &fp, jan1).unwrap(),
            Some(saved_id)
        );
        let miss = RecordingFingerprint {
            sha256: "e".repeat(64),
            bytes: 512,
        };
        assert!(find_published_try_meeting(&lib, &miss, jan1).is_err());

        // Removing the in-window corrupt sibling leaves only the locked old branch -> clean miss.
        std::fs::remove_dir_all(&sibling_corrupt).unwrap();
        assert_eq!(find_published_try_meeting(&lib, &miss, jan1).unwrap(), None);
    }

    #[gpui::test]
    fn ready_refreshes_recording_access_without_prompting_across_states(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let fp = Config::default().profile.speech_profile_fingerprint();
        let models_reply = installed_speech_models(&fp);
        let state = state_with_fake_cli(cx, dir.path(), move |req, _| {
            if req.full_joined().contains("models list") {
                Ok(models_reply.clone())
            } else {
                Ok(serde_json::json!({}))
            }
        });
        cx.update(gpui::init);
        let calls: Arc<Mutex<Vec<Option<&'static str>>>> = Default::default();
        let reply: Arc<Mutex<Result<Value, SetupCause>>> = Arc::new(Mutex::new(Ok(
            serde_json::json!({"microphone": "granted", "system_audio": "granted"}),
        )));
        type PendingPermissionReply =
            futures::channel::oneshot::Receiver<Result<Value, SetupCause>>;
        let held: Arc<Mutex<std::collections::VecDeque<PendingPermissionReply>>> =
            Default::default();
        let calls_hook = calls.clone();
        let reply_hook = reply.clone();
        let held_hook = held.clone();
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.permissions_reader = Some(Arc::new(move |permission| {
                calls_hook.lock().unwrap().push(permission);
                if let Some(rx) = held_hook.lock().unwrap().pop_front() {
                    Box::pin(async move { rx.await.unwrap() })
                } else {
                    let answer = reply_hook.lock().unwrap().clone();
                    Box::pin(futures::future::ready(answer))
                }
            }));
            view
        });
        visual.simulate_resize(gpui::size(px(1200.), px(900.)));

        // Jumping directly to Ready starts a read-only refresh; before it resolves,
        // Ready shows "Almost ready" and "Recording access · checking…" without "Set up access".
        view.update(visual, |this, cx| {
            this.go_to(Step::Ready, cx);
            this.helper = Some(Ok(HelperRoute::Running));
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameAlmostReady)
            );
            assert_eq!(
                tree.read(tree.find("setup-ready-permissions")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameAccessChecking)
            );
            assert!(tree.all("setup-open-step-permissions").is_empty());
        });

        // Granted + granted -> Ready heading, no "Set up access", zero prompts.
        visual.run_until_parked();
        view.update(visual, |this, _| {
            this.helper = Some(Ok(HelperRoute::Running));
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")).1,
                i18n::t_in(Locale::EnUs, Key::SetupStepReady)
            );
            assert!(tree.all("setup-ready-permissions").is_empty());
            assert!(tree.all("setup-open-step-permissions").is_empty());
        });

        let reactivate = |visual: &mut gpui::VisualTestContext| {
            visual.deactivate_window();
            visual.update(|window, _| window.activate_window());
            visual.run_until_parked();
            view.update(visual, |this, _| {
                this.helper = Some(Ok(HelperRoute::Running));
            });
        };

        // Hold the next reactivation response: Ready clears stale granted state immediately
        // to "Almost ready" + "Recording access · checking…" (no stale Ready heading, denial, or retry).
        let (tx_stale, rx_stale) = futures::channel::oneshot::channel();
        let (tx_newer, rx_newer) = futures::channel::oneshot::channel();
        {
            let mut queue = held.lock().unwrap();
            queue.push_back(rx_stale);
            queue.push_back(rx_newer);
        }
        reactivate(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameAlmostReady)
            );
            assert_eq!(
                tree.read(tree.find("setup-ready-permissions")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameAccessChecking)
            );
            assert!(tree.all("setup-ready-microphone").is_empty());
            assert!(tree.all("setup-ready-permissions-error").is_empty());
        });

        // A second refresh supersedes the first; deliver denial for the newer refresh,
        // then deliver an older out-of-order granted response -> denial must win.
        visual.deactivate_window();
        visual.update(|window, _| window.activate_window());
        tx_newer
            .send(Ok(
                serde_json::json!({"microphone": "denied", "system_audio": "granted"}),
            ))
            .unwrap();
        visual.run_until_parked();
        tx_stale
            .send(Ok(
                serde_json::json!({"microphone": "granted", "system_audio": "granted"}),
            ))
            .unwrap();
        visual.run_until_parked();
        view.update(visual, |this, _| {
            this.helper = Some(Ok(HelperRoute::Running));
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameAlmostReady)
            );
            tree.find("setup-ready-microphone");
            assert!(tree.all("setup-ready-permissions-error").is_empty());
        });

        // Granted + unsupported -> Ready heading on reactivation.
        *reply.lock().unwrap() =
            Ok(serde_json::json!({"microphone": "granted", "system_audio": "unsupported"}));
        reactivate(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")).1,
                i18n::t_in(Locale::EnUs, Key::SetupStepReady)
            );
            assert!(tree.all("setup-open-step-permissions").is_empty());
        });

        // Not determined -> Almost ready + "Set up access" link (zero prompts).
        *reply.lock().unwrap() =
            Ok(serde_json::json!({"microphone": "not_determined", "system_audio": "granted"}));
        reactivate(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameAlmostReady)
            );
            tree.find("setup-open-step-permissions");
            assert!(tree.all("setup-ready-microphone").is_empty());
        });

        // Stale Start/Install/Stopped agent cause while agent is running -> localized unavailable
        // copy (never contradicts "BroScribe Agent · running") + Retry.
        for cause in [Key::FeedbackAgentStartPermissions, Key::AgentStatusStopped] {
            *reply.lock().unwrap() = Err(SetupCause::Label(cause));
            reactivate(visual);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("setup-step-title")).1,
                    i18n::t_in(Locale::EnUs, Key::SetupFrameAlmostReady)
                );
                assert_eq!(
                    tree.read(tree.find("setup-ready-permissions-error")).1,
                    i18n::t_in(Locale::EnUs, Key::SetupFrameAccessUnavailable)
                );
                tree.find("setup-ready-permissions-error-retry");
                assert!(tree.all("setup-ready-microphone").is_empty());
                assert!(tree.all("setup-open-step-permissions").is_empty());
            });
        }

        // Returning from System Settings with a pending request skips refreshing;
        // once cleared, reactivation loads the newly granted state.
        *reply.lock().unwrap() =
            Ok(serde_json::json!({"microphone": "granted", "system_audio": "granted"}));
        let count_before = calls.lock().unwrap().len();
        view.update(visual, |this, _| this.permission_request_pending = true);
        visual.deactivate_window();
        visual.update(|window, _| window.activate_window());
        visual.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), count_before);

        view.update(visual, |this, _| this.permission_request_pending = false);
        reactivate(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-step-title")).1,
                i18n::t_in(Locale::EnUs, Key::SetupStepReady)
            );
        });

        // Every single read initiated from Ready was read-only (zero prompts).
        let recorded = calls.lock().unwrap().clone();
        assert!(!recorded.is_empty());
        assert!(
            recorded.iter().all(Option::is_none),
            "Ready must never request permissions: {recorded:?}"
        );
    }

    #[gpui::test]
    fn ready_reports_current_library_voice_status_not_completed_steps(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let lib = state.read_with(cx, |s, _| s.library().clone());
        // Mismatch 1: Voice is marked completed in config, but the current library is truly empty.
        Config::update(&data_dir, |c| {
            c.setup.completed_steps = vec![Step::Voice.id().to_owned()];
            Ok(())
        })
        .unwrap();
        state.update(cx, |s, cx| {
            let cfg = Config::load(&data_dir).unwrap().into_effective(&data_dir);
            s.apply_saved_config(cfg, cx);
        });
        cx.update(gpui::init);
        let (view, visual) = cx.add_window_view(|window, cx| {
            SetupAssistant::new(state.clone(), fake_deps(), window, cx)
        });
        visual.simulate_resize(gpui::size(px(1200.), px(900.)));

        // Stale true value resets to checking on entry, then resolves to missing + Set up link.
        view.update(visual, |this, cx| {
            this.voice_saved = Some(true);
            this.go_to(Step::Ready, cx);
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceChecking)
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceMissing)
            );
            tree.find("setup-open-step-voice");
            assert!(Step::Voice.completed(state.read(cx).config()));
        });

        // Mismatch 2: Voice is NOT in completed_steps, but Me has a saved embedding
        // with no enrollment audio files left on disk -> saved, no Set up link.
        Config::update(&data_dir, |c| {
            c.setup.completed_steps.clear();
            Ok(())
        })
        .unwrap();
        state.update(visual, |s, cx| {
            let cfg = Config::load(&data_dir).unwrap().into_effective(&data_dir);
            s.apply_saved_config(cfg, cx);
        });
        let me_id = lib.new_person_id();
        let mut me = broscribe_core::schema::Person::new(me_id.clone(), "Synthetic Me");
        me.is_self = true;
        let make_vp = |owner: broscribe_core::PersonId| {
            let mut vp = broscribe_core::schema::Voiceprints::empty(owner);
            vp.embeddings.push(broscribe_core::schema::Voiceprint {
                id: "vp-synthetic".into(),
                model: "synthetic-speaker".into(),
                dim: 4,
                vector_b64: broscribe_core::schema::encode_vector(&[0.5, 0.5, 0.5, 0.5]),
                source: broscribe_core::schema::VoiceprintSource {
                    kind: broscribe_core::schema::VoiceprintKind::Enrollment,
                    meeting_id: None,
                    sha256: None,
                    start: 0.0,
                    end: 1.0,
                    ranges: Vec::new(),
                    speaker_id: None,
                    speaker_track: None,
                    speaker_namespace: String::new(),
                    line: None,
                },
                device: None,
                strength: broscribe_core::schema::Strength::Confirmed,
                created_at: broscribe_core::schema::now(),
            });
            vp
        };
        let vp = make_vp(me_id.clone());
        lib.write(|tx| {
            tx.save_person(&me)?;
            tx.save_voiceprints(&vp)
        })
        .unwrap();
        let valid_me_md = std::fs::read(lib.person_dir(&me_id).join("person.md")).unwrap();
        let valid_vp_bytes =
            std::fs::read(lib.person_dir(&me_id).join("voiceprints.json")).unwrap();

        // people_revision observer reload on Ready: updates without blanking synchronously.
        state.update(visual, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    people: true,
                    ..Default::default()
                },
                cx,
            );
        });
        view.read_with(visual, |this, _| {
            assert_eq!(
                this.voice_saved,
                Some(false),
                "background observer reload must not blank existing voice status"
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceSaved)
            );
            assert!(tree.all("setup-open-step-voice").is_empty());
            assert!(!Step::Voice.completed(state.read(cx).config()));
        });

        // Readable Me beside an unrelated corrupt sibling profile STILL reports saved.
        let other_id = lib.new_person_id();
        std::fs::create_dir_all(lib.person_dir(&other_id)).unwrap();
        std::fs::write(
            lib.person_dir(&other_id).join("person.md"),
            b"---\n: bad yaml\n---\n",
        )
        .unwrap();
        view.update(visual, |this, cx| this.load_me_exists(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceSaved)
            );
        });
        std::fs::remove_dir_all(lib.person_dir(&other_id)).unwrap();

        // Unreadable Me profile -> unavailable + Retry (never "not set up").
        std::fs::write(
            lib.person_dir(&me_id).join("person.md"),
            b"---\n: bad yaml\n---\n",
        )
        .unwrap();
        view.update(visual, |this, cx| this.load_me_exists(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceUnavailable)
            );
            tree.find("setup-ready-voice-retry");
            assert!(tree.all("setup-open-step-voice").is_empty());
        });
        std::fs::write(lib.person_dir(&me_id).join("person.md"), &valid_me_md).unwrap();

        // Mismatched voiceprint owner stored under Me's folder -> NOT saved.
        let wrong_owner = lib.new_person_id();
        let foreign_vp = serde_json::to_vec_pretty(&make_vp(wrong_owner)).unwrap();
        std::fs::write(lib.person_dir(&me_id).join("voiceprints.json"), foreign_vp).unwrap();
        view.update(visual, |this, cx| this.load_me_exists(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceMissing)
            );
            tree.find("setup-open-step-voice");
        });

        // Watcher-unavailable Ready activation picks up external voice changes without blanking.
        std::fs::write(
            lib.person_dir(&me_id).join("voiceprints.json"),
            &valid_vp_bytes,
        )
        .unwrap();
        assert!(!state.read_with(visual, |s, _| s.library_watched()));
        visual.deactivate_window();
        visual.update(|window, _| window.activate_window());
        view.read_with(visual, |this, _| {
            assert_eq!(
                this.voice_saved,
                Some(false),
                "activation fallback reload must not blank existing voice status"
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceSaved)
            );
        });

        // Out-of-order generation reply is ignored.
        view.update(visual, |this, cx| {
            let stale_gen = this.voice_generation.wrapping_sub(1);
            this.apply_me_exists_result(stale_gen, Ok(None), None, cx);
            assert_eq!(this.voice_saved, Some(true));
        });

        // Corrupt voiceprints.json -> unavailable + Retry (never missing or saved).
        std::fs::write(lib.person_dir(&me_id).join("voiceprints.json"), b"{corrupt").unwrap();
        view.update(visual, |this, cx| this.load_me_exists(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceUnavailable)
            );
            tree.find("setup-ready-voice-retry");
            assert!(tree.all("setup-open-step-voice").is_empty());
        });

        // Restoring voiceprints.json and retrying recovers cleanly to saved.
        std::fs::write(
            lib.person_dir(&me_id).join("voiceprints.json"),
            valid_vp_bytes,
        )
        .unwrap();
        view.update(visual, |this, cx| this.load_me_exists(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("setup-ready-voice")).1,
                i18n::t_in(Locale::EnUs, Key::SetupFrameVoiceSaved)
            );
        });
    }

    #[gpui::test]
    fn re_enrollment_seeds_clean_fields_from_self_person_and_fences_conflicting_edits(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::Person;

        let dir = tempfile::tempdir().unwrap();
        type SpecRecord = (Vec<String>, Value);
        let seen_specs: Arc<Mutex<Vec<SpecRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen_specs);
        let mut config = Config::default();
        config.setup.name = Some("Old Setup Name".into());
        config.setup.emails = vec!["old@example.org".into()];
        let paths = crate::test_support::test_paths(dir.path());
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let mut me = Person::new(lib.new_person_id(), "People Renamed");
        me.is_self = true;
        me.emails = vec!["new@example.org".into()];
        lib.write(|tx| tx.save_person(&me)).unwrap();

        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths, config, lib.clone(), move |req, _| {
                    let args: Vec<String> = req
                        .args
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect();
                    if args.iter().any(|a| a == "--spec-stdin") {
                        let parsed: Value = serde_json::from_slice(req.stdin.unwrap_or_default())
                            .unwrap_or(Value::Null);
                        seen_bg.lock().unwrap().push((args.clone(), parsed));
                        if args.iter().any(|a| a == "voice") {
                            return Ok(serde_json::json!({
                                "committed": true,
                                "person_id": "p-me",
                                "model": "synthetic",
                                "voiceprints": 3,
                                "checks": { "warnings": [] }
                            }));
                        }
                        return Ok(serde_json::json!({}));
                    }
                    if args.iter().any(|a| a == "--show-passage") {
                        return Ok(serde_json::json!({
                            "lang": "en",
                            "passage": "Synthetic passage",
                            "confirmation_phrase": "Synthetic phrase"
                        }));
                    }
                    Ok(serde_json::json!({}))
                }),
                cx,
            )
        });
        cx.update(crate::ui::theme::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |this, _, cx| {
                this.go_to(Step::Voice, cx);
                this.helper = Some(Ok(HelperRoute::Native));
            })
            .unwrap();
        visual.run_until_parked();

        // Clean fields must show the current self person from People, not stale config.setup.
        window
            .read_with(visual, |this, cx| {
                assert_eq!(this.name.read(cx).value().as_ref(), "People Renamed");
                assert_eq!(this.emails.read(cx).value().as_ref(), "new@example.org");
                assert!(!this.identity_dirty(cx));
            })
            .unwrap();

        // Redoing voice reading without touching Name/Emails omits untouched fields.
        let clip = Clip {
            samples: vec![0.1; 16_000 * 12],
            sample_rate: 16_000,
            clipped: 0,
        };
        window
            .update(visual, |this, _, cx| {
                this.submit_voice(
                    clip.clone(),
                    None,
                    ("People Renamed".into(), vec!["new@example.org".into()]),
                    cx,
                );
            })
            .unwrap();
        visual.run_until_parked();
        {
            let specs = seen_specs.lock().unwrap();
            let (args, spec) = specs.last().expect("voice spec sent");
            assert!(args.iter().any(|a| a == "voice"));
            assert!(
                spec.get("name").is_none(),
                "untouched name must be omitted: {spec}"
            );
            assert_eq!(
                spec["emails"],
                serde_json::json!([]),
                "untouched emails must be omitted: {spec}"
            );
            assert!(spec.get("expected_name").is_none());
            assert!(spec.get("expected_emails").is_none());
            assert_eq!(spec["expected_self_id"], serde_json::json!(me.id.as_str()));
        }

        // Adding a new email without touching Name sends only the addition + expected_emails + expected_self_id.
        window
            .update(visual, |this, window, cx| {
                this.emails.update(cx, |input, cx| {
                    input.set_value("new@example.org, work@example.org", window, cx)
                });
                this.save_me(cx);
            })
            .unwrap();
        visual.run_until_parked();
        {
            let specs = seen_specs.lock().unwrap();
            let (_, spec) = specs.last().expect("save_me spec sent");
            assert!(
                spec.get("name").is_none(),
                "clean name must stay omitted: {spec}"
            );
            assert_eq!(spec["emails"], serde_json::json!(["work@example.org"]));
            assert_eq!(
                spec["expected_emails"],
                serde_json::json!(["new@example.org"])
            );
            assert_eq!(spec["expected_self_id"], serde_json::json!(me.id.as_str()));
        }

        // Editing Name sends expected_name so a concurrent People rename is fenced at commit.
        window
            .update(visual, |this, window, cx| {
                this.go_to(Step::Voice, cx);
                this.name
                    .update(cx, |input, cx| input.set_value("Setup Edited", window, cx));
            })
            .unwrap();
        visual.run_until_parked();
        window
            .update(visual, |this, _, cx| {
                // Dirty name survives a People refresh while clean emails refresh.
                let mut edited = lib.self_person().unwrap().unwrap();
                edited.name = "Concurrent People Name".into();
                edited.emails = vec!["concurrent@example.org".into()];
                lib.write(|tx| tx.save_person(&edited)).unwrap();
                this.refresh_me_exists(false, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, cx| {
                assert_eq!(this.name.read(cx).value().as_ref(), "Setup Edited");
                assert_eq!(
                    this.emails.read(cx).value().as_ref(),
                    "concurrent@example.org"
                );
            })
            .unwrap();
        window
            .update(visual, |this, _, cx| this.save_me(cx))
            .unwrap();
        visual.run_until_parked();
        {
            let specs = seen_specs.lock().unwrap();
            let (_, spec) = specs.last().expect("fenced name spec sent");
            assert_eq!(spec["name"], serde_json::json!("Setup Edited"));
            assert_eq!(spec["expected_name"], serde_json::json!("People Renamed"));
            assert_eq!(spec["emails"], serde_json::json!([]));
        }

        // First enrollment (no Me person exists) sends the full identity without expected_* fences.
        let dir2 = tempfile::tempdir().unwrap();
        let first_specs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let first_bg = Arc::clone(&first_specs);
        let paths2 = crate::test_support::test_paths(dir2.path());
        let lib2 = Library::open(dir2.path().join("lib")).unwrap();
        let state2 = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    paths2,
                    Config::default(),
                    lib2,
                    move |req, _| {
                        if req.args.iter().any(|a| a == "--spec-stdin") {
                            first_bg.lock().unwrap().push(
                                serde_json::from_slice(req.stdin.unwrap_or_default()).unwrap(),
                            );
                            return Ok(serde_json::json!({
                                "committed": true,
                                "person_id": "p-new",
                                "model": "synthetic",
                                "voiceprints": 3,
                                "checks": { "warnings": [] }
                            }));
                        }
                        Ok(serde_json::json!({}))
                    },
                ),
                cx,
            )
        });
        let window2 = cx
            .add_window(|window, cx| SetupAssistant::new(state2.clone(), fake_deps(), window, cx));
        let visual2 = &mut gpui::VisualTestContext::from_window(window2.into(), cx);
        window2
            .update(visual2, |this, window, cx| {
                this.go_to(Step::Voice, cx);
                this.helper = Some(Ok(HelperRoute::Native));
                this.name
                    .update(cx, |i, cx| i.set_value("First User", window, cx));
                this.emails
                    .update(cx, |i, cx| i.set_value("first@example.org", window, cx));
            })
            .unwrap();
        visual2.run_until_parked();
        window2
            .update(visual2, |this, _, cx| {
                this.submit_voice(
                    clip,
                    None,
                    ("First User".into(), vec!["first@example.org".into()]),
                    cx,
                );
            })
            .unwrap();
        visual2.run_until_parked();
        let sent = first_specs.lock().unwrap();
        let spec = sent.last().expect("first enrollment spec");
        assert_eq!(spec["name"], serde_json::json!("First User"));
        assert_eq!(spec["emails"], serde_json::json!(["first@example.org"]));
        assert_eq!(spec["expected_absent"], serde_json::json!(true));
        assert!(spec.get("expected_name").is_none());
        assert!(spec.get("expected_emails").is_none());
    }

    #[gpui::test]
    fn me_baseline_handles_corrupt_voiceprints_delayed_read_and_stale_person_retry(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::Person;

        // Part 1: Readable Me with corrupt voiceprints.json still populates clean fields
        // and fences edits with expected_self_id (never treated as missing Me).
        let dir = tempfile::tempdir().unwrap();
        let sent_specs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_bg = Arc::clone(&sent_specs);
        let mut config = Config::default();
        config.setup.name = Some("Stale Config Name".into());
        config.setup.emails = vec!["stale@example.org".into()];
        let paths = crate::test_support::test_paths(dir.path());
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let mut me = Person::new(lib.new_person_id(), "People Current");
        me.is_self = true;
        me.emails = vec!["a@example.org".into()];
        lib.write(|tx| tx.save_person(&me)).unwrap();
        std::fs::write(lib.person_dir(&me.id).join("voiceprints.json"), b"{corrupt").unwrap();

        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths, config, lib.clone(), move |req, _| {
                    if req.args.iter().any(|a| a == "--spec-stdin") {
                        sent_bg
                            .lock()
                            .unwrap()
                            .push(serde_json::from_slice(req.stdin.unwrap_or_default()).unwrap());
                    }
                    Ok(serde_json::json!({}))
                }),
                cx,
            )
        });
        cx.update(crate::ui::theme::init);
        let window =
            cx.add_window(|window, cx| SetupAssistant::new(state.clone(), fake_deps(), window, cx));
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |this, _, cx| {
                this.go_to(Step::Voice, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, cx| {
                assert!(this.voice_read_failed, "voiceprint read failed");
                assert_eq!(this.me_exists, Some(true), "readable Me must not be hidden");
                assert_eq!(this.name.read(cx).value().as_ref(), "People Current");
                assert_eq!(this.emails.read(cx).value().as_ref(), "a@example.org");
            })
            .unwrap();

        // Part 2: Delayed initial read (me_profile == Loading) refuses to send an unfenced
        // full identity from stale config when Me already exists on disk.
        let dir2 = tempfile::tempdir().unwrap();
        let cli_calls = Arc::new(AtomicUsize::new(0));
        let cli_bg = Arc::clone(&cli_calls);
        let mut config2 = Config::default();
        config2.setup.name = Some("Stale Config Name".into());
        config2.setup.emails = vec!["stale@example.org".into()];
        let paths2 = crate::test_support::test_paths(dir2.path());
        let lib2 = Library::open(dir2.path().join("lib")).unwrap();
        let mut me2 = Person::new(lib2.new_person_id(), "People Authoritative");
        me2.is_self = true;
        me2.emails = vec!["auth@example.org".into()];
        lib2.write(|tx| tx.save_person(&me2)).unwrap();
        let state2 = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(paths2, config2, lib2.clone(), move |_, _| {
                    cli_bg.fetch_add(1, Ordering::SeqCst);
                    Ok(serde_json::json!({}))
                }),
                cx,
            )
        });
        let window2 = cx
            .add_window(|window, cx| SetupAssistant::new(state2.clone(), fake_deps(), window, cx));
        let visual2 = &mut gpui::VisualTestContext::from_window(window2.into(), cx);
        window2
            .update(visual2, |this, window, cx| {
                this.step = Step::Voice;
                this.me_profile = MeProfileLoad::Loading;
                this.me_exists = None;
                this.emails.update(cx, |i, cx| {
                    i.set_value("stale@example.org, extra@example.org", window, cx)
                });
                this.save_me(cx);
            })
            .unwrap();
        visual2.run_until_parked();
        assert_eq!(
            cli_calls.load(Ordering::SeqCst),
            0,
            "save_me must not send an unfenced identity while baseline was Loading and Me exists"
        );
        window2
            .read_with(visual2, |this, cx| {
                assert_eq!(this.name.read(cx).value().as_ref(), "People Authoritative");
                assert!(this.identity_save_error.is_some());
            })
            .unwrap();

        // Part 3: End-to-end stale_person retry after People removes address A:
        // start [A], edit Setup to [A, B], remove A in People -> stale_person -> refresh
        // reconciles to [B] -> retry persists ONLY [B] (never re-adding A).
        let dir3 = tempfile::tempdir().unwrap();
        let paths3 = crate::test_support::test_paths(dir3.path());
        let lib3 = Library::open(dir3.path().join("lib")).unwrap();
        let mut me3 = Person::new(lib3.new_person_id(), "Alex");
        me3.is_self = true;
        me3.emails = vec!["a@example.org".into()];
        lib3.write(|tx| tx.save_person(&me3)).unwrap();
        let lib3_cli = lib3.clone();
        let state3 = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    paths3,
                    Config::default(),
                    lib3.clone(),
                    move |req, _| {
                        if req.args.iter().any(|a| a == "--spec-stdin") {
                            let spec: Value =
                                serde_json::from_slice(req.stdin.unwrap_or_default()).unwrap();
                            let expected_id = spec["expected_self_id"].as_str();
                            let expected_emails: Option<Vec<String>> =
                                spec["expected_emails"].as_array().map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_owned))
                                        .collect()
                                });
                            let add_emails: Vec<String> = spec["emails"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                            let res = lib3_cli.write(|tx| {
                                let mut current = tx.library().self_person()?.unwrap();
                                if let Some(id) = expected_id
                                    && current.id.as_str() != id
                                {
                                    return Err(broscribe_core::Error::Service {
                                        code: "stale_person",
                                        message: "profile changed".into(),
                                    });
                                }
                                if let Some(exp) = &expected_emails
                                    && current.emails != *exp
                                {
                                    return Err(broscribe_core::Error::Service {
                                        code: "stale_person",
                                        message: "profile changed".into(),
                                    });
                                }
                                for addr in &add_emails {
                                    if !current.emails.iter().any(|e| e.eq_ignore_ascii_case(addr))
                                    {
                                        current.emails.push(addr.clone());
                                    }
                                }
                                tx.save_person(&current)
                            });
                            return match res {
                                Ok(()) => Ok(serde_json::json!({})),
                                Err(err) => Err(CliError::answered(err.code(), err.to_string())),
                            };
                        }
                        Ok(serde_json::json!({}))
                    },
                ),
                cx,
            )
        });
        let window3 = cx
            .add_window(|window, cx| SetupAssistant::new(state3.clone(), fake_deps(), window, cx));
        let visual3 = &mut gpui::VisualTestContext::from_window(window3.into(), cx);
        window3
            .update(visual3, |this, _, cx| {
                this.go_to(Step::Voice, cx);
            })
            .unwrap();
        visual3.run_until_parked();
        window3
            .update(visual3, |this, window, cx| {
                assert_eq!(this.emails.read(cx).value().as_ref(), "a@example.org");
                this.emails.update(cx, |i, cx| {
                    i.set_value("a@example.org, b@example.org", window, cx)
                });
                // People removes a@example.org concurrently.
                let mut edited = lib3.self_person().unwrap().unwrap();
                edited.emails.clear();
                lib3.write(|tx| tx.save_person(&edited)).unwrap();
                this.save_me(cx);
            })
            .unwrap();
        visual3.run_until_parked();
        window3
            .read_with(visual3, |this, cx| {
                assert!(this.identity_save_error.is_some());
                assert!(!this.me_refreshing);
                assert_eq!(
                    this.emails.read(cx).value().as_ref(),
                    "b@example.org",
                    "refresh after stale_person must drop People-removed A and keep explicit addition B"
                );
            })
            .unwrap();
        // Retry now succeeds and persists ONLY [b@example.org].
        window3
            .update(visual3, |this, _, cx| {
                this.save_me(cx);
            })
            .unwrap();
        visual3.run_until_parked();
        assert_eq!(
            lib3.self_person().unwrap().unwrap().emails,
            vec!["b@example.org".to_owned()]
        );

        // Part 4: First-enrollment race — Me is absent when Setup prepares submission
        // (`expected_absent: true`), then Me is created concurrently before commit ->
        // CLI returns `stale_person`, Setup refreshes and does not overwrite the new Me.
        let dir4 = tempfile::tempdir().unwrap();
        let paths4 = crate::test_support::test_paths(dir4.path());
        let lib4 = Library::open(dir4.path().join("lib")).unwrap();
        let lib4_cli = lib4.clone();
        let seen_absent_fence = Arc::new(AtomicUsize::new(0));
        let seen_bg = Arc::clone(&seen_absent_fence);
        let state4 = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    paths4,
                    Config::default(),
                    lib4.clone(),
                    move |req, _| {
                        if req.args.iter().any(|a| a == "--spec-stdin") {
                            let spec: Value =
                                serde_json::from_slice(req.stdin.unwrap_or_default()).unwrap();
                            if spec["expected_absent"].as_bool() == Some(true) {
                                seen_bg.fetch_add(1, Ordering::SeqCst);
                                if lib4_cli.self_person().unwrap().is_some() {
                                    return Err(CliError::answered(
                                        "stale_person",
                                        "profile already exists",
                                    ));
                                }
                            }
                        }
                        Ok(serde_json::json!({}))
                    },
                ),
                cx,
            )
        });
        let window4 = cx
            .add_window(|window, cx| SetupAssistant::new(state4.clone(), fake_deps(), window, cx));
        let visual4 = &mut gpui::VisualTestContext::from_window(window4.into(), cx);
        window4
            .update(visual4, |this, _, cx| {
                this.go_to(Step::Voice, cx);
            })
            .unwrap();
        visual4.run_until_parked();
        window4
            .update(visual4, |this, window, cx| {
                assert_eq!(this.me_exists, Some(false));
                this.name
                    .update(cx, |i, cx| i.set_value("New Setup Name", window, cx));
                // Another window creates Me before Setup commits.
                let mut created = Person::new(lib4.new_person_id(), "People Created");
                created.is_self = true;
                created.emails = vec!["created@example.org".into()];
                lib4.write(|tx| tx.save_person(&created)).unwrap();
                this.save_me(cx);
            })
            .unwrap();
        visual4.run_until_parked();
        assert_eq!(seen_absent_fence.load(Ordering::SeqCst), 1);
        assert_eq!(
            lib4.self_person().unwrap().unwrap().name,
            "People Created",
            "concurrently created Me must not be overwritten"
        );
        window4
            .read_with(visual4, |this, cx| {
                assert!(this.identity_save_error.is_some());
                assert_eq!(this.me_exists, Some(true));
                assert_eq!(this.emails.read(cx).value().as_ref(), "created@example.org");
            })
            .unwrap();
    }

    #[gpui::test]
    fn load_devices_reprobes_helper_route_on_audio_check_voice_and_try_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(crate::ui::theme::init);
        let route = Arc::new(Mutex::new(Ok(HelperRoute::Stopped)));
        let probes = Arc::new(AtomicUsize::new(0));
        let probe_fn: HelperRouteProbe = Arc::new({
            let route = Arc::clone(&route);
            let probes = Arc::clone(&probes);
            move |_| {
                probes.fetch_add(1, Ordering::SeqCst);
                route.lock().unwrap().clone()
            }
        });
        let window = cx.add_window(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.helper_route_probe = Some(probe_fn);
            view
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);

        // Welcome preserves its cached route (does not re-probe when already cached).
        window
            .update(visual, |this, _, cx| {
                this.step = Step::Welcome;
                this.helper = Some(Ok(HelperRoute::Native));
                this.load_devices(cx);
                assert_eq!(this.helper, Some(Ok(HelperRoute::Native)));
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(probes.load(Ordering::SeqCst), 0);

        // On AudioCheck, Voice, and TryIt, load_devices re-probes even when self.helper is cached.
        for step in [Step::AudioCheck, Step::Voice, Step::TryIt] {
            *route.lock().unwrap() = Ok(HelperRoute::Running);
            window
                .update(visual, |this, _, cx| {
                    this.step = step;
                    this.helper = Some(Ok(HelperRoute::Stopped));
                    this.load_devices(cx);
                })
                .unwrap();
            visual.run_until_parked();
            window
                .read_with(visual, |this, _| {
                    assert_eq!(this.helper, Some(Ok(HelperRoute::Running)), "{step:?}");
                })
                .unwrap();
        }

        // Recovery in start_audio_check clears stale Stopped route and re-probes Running.
        *route.lock().unwrap() = Ok(HelperRoute::Running);
        window
            .update(visual, |this, _, cx| {
                this.step = Step::AudioCheck;
                this.helper = Some(Ok(HelperRoute::Stopped));
                this.start_audio_check(cx);
                assert!(this.helper.is_none());
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, _| {
                assert_eq!(this.helper, Some(Ok(HelperRoute::Running)));
            })
            .unwrap();

        // Recovery in start_capture clears stale Stopped route and re-probes Running.
        window
            .update(visual, |this, _, cx| {
                this.step = Step::Voice;
                installed_voice_models(this, cx);
                this.helper = Some(Ok(HelperRoute::Stopped));
                this.start_capture(CapturePurpose::Passage, cx);
                assert!(this.helper.is_none());
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, _| {
                assert_eq!(this.helper, Some(Ok(HelperRoute::Running)));
            })
            .unwrap();

        // DaemonEvent::Disconnected invalidates cached Running route and re-probes Stopped,
        // then DaemonEvent::Received(Event::State) re-probes Running, while SetupLevels never re-probes.
        *route.lock().unwrap() = Ok(HelperRoute::Stopped);
        window
            .update(visual, |this, _, cx| {
                this.step = Step::Voice;
                this.helper = Some(Ok(HelperRoute::Running));
                this.helper_event(&DaemonEvent::Disconnected, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, _| {
                assert_eq!(this.helper, Some(Ok(HelperRoute::Stopped)));
            })
            .unwrap();

        *route.lock().unwrap() = Ok(HelperRoute::Running);
        let state_event = DaemonEvent::Received(broscribe_ipc::Event::State(Box::new(
            serde_json::from_value(serde_json::json!({
                "pid": 1,
                "version": "0.6.0",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": dir.path().join("lib"),
                "recording": null,
                "preview": { "state": "off" },
                "stopped": [],
                "saved": [],
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "index": { "state": "current" },
                "install": null,
                "journal_issues": [],
                "pending_notifications": []
            }))
            .unwrap(),
        )));
        window
            .update(visual, |this, _, cx| {
                this.helper_event(&state_event, cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, _| {
                assert_eq!(this.helper, Some(Ok(HelperRoute::Running)));
            })
            .unwrap();

        // Meter events (SetupLevels) do NOT re-probe.
        let before_meter = probes.load(Ordering::SeqCst);
        let levels = DaemonEvent::Received(broscribe_ipc::Event::SetupLevels {
            session: None,
            me: broscribe_ipc::SetupLevel {
                peak_dbfs: -20.0,
                rms_dbfs: -26.0,
            },
            others: None,
        });
        window
            .update(visual, |this, _, cx| {
                this.helper_event(&levels, cx);
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(probes.load(Ordering::SeqCst), before_meter);

        // Window activation re-probes on Voice/TryIt/AudioCheck when idle,
        // but does NOT disrupt an in-progress native capture.
        *route.lock().unwrap() = Ok(HelperRoute::Stopped);
        visual.deactivate_window();
        visual.update(|window, _| window.activate_window());
        visual.run_until_parked();
        window
            .read_with(visual, |this, _| {
                assert_eq!(this.helper, Some(Ok(HelperRoute::Stopped)));
            })
            .unwrap();

        window
            .update(visual, |this, _, cx| {
                this.step = Step::Voice;
                installed_voice_models(this, cx);
                this.helper = Some(Ok(HelperRoute::Native));
                this.start_capture(CapturePurpose::Passage, cx);
                assert!(this.capture.is_some());
            })
            .unwrap();
        let before_active = probes.load(Ordering::SeqCst);
        *route.lock().unwrap() = Ok(HelperRoute::Running);
        visual.deactivate_window();
        visual.update(|window, _| window.activate_window());
        visual.run_until_parked();
        assert_eq!(probes.load(Ordering::SeqCst), before_active);
        // Event::State arriving mid-capture does NOT disrupt the running capture,
        // and runs its deferred route refresh once capture settles.
        window
            .update(visual, |this, _, cx| {
                this.helper_event(&state_event, cx);
                assert!(this.helper_refresh_pending);
                assert_eq!(this.helper, Some(Ok(HelperRoute::Native)));
                assert_eq!(probes.load(Ordering::SeqCst), before_active);
                this.cancel_capture(cx);
            })
            .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, _| {
                assert!(!this.helper_refresh_pending);
                assert_eq!(this.helper, Some(Ok(HelperRoute::Running)));
            })
            .unwrap();
    }

    #[gpui::test]
    fn permissions_primary_action_is_disabled_during_mic_check_and_resumes_after(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(crate::ui::theme::init);
        let requested: Arc<Mutex<Vec<Option<&'static str>>>> = Arc::new(Mutex::new(Vec::new()));
        let req_bg = Arc::clone(&requested);
        let window = cx.add_window(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.permissions_reader = Some(Arc::new(move |perm| {
                req_bg.lock().unwrap().push(perm);
                let reply = if perm == Some("system_audio") {
                    serde_json::json!({ "microphone": "granted", "system_audio": "granted" })
                } else {
                    serde_json::json!({ "microphone": "granted", "system_audio": "not_determined" })
                };
                Box::pin(futures::future::ready(Ok(reply)))
            }));
            view
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |this, _, cx| {
                this.step = Step::Permissions;
                this.helper = Some(Ok(HelperRoute::Running));
                this.permissions = Some(Ok(serde_json::json!({
                    "microphone": "granted",
                    "system_audio": "not_determined"
                })));
                // Start a helper-backed MicCheck capture while System Audio is still pending.
                this.capture = Some(ActiveCapture::new(
                    1,
                    CapturePurpose::MicCheck,
                    Some("helper-mic-check".into()),
                    None,
                ));
                assert!(
                    !this.primary_enabled(cx),
                    "Permissions primary must be disabled while MicCheck is active"
                );
                assert!(
                    !this.back_disabled(),
                    "Back must never be trapped during MicCheck"
                );
                assert_eq!(
                    this.next_permission(cx),
                    Some(RecordingPermission::SystemAudio)
                );
            })
            .unwrap();

        // Neither Enter / footer primary activation nor button click departs or races permissions.
        window
            .update(visual, |this, window, cx| {
                this.activate_footer_primary(window, cx);
                this.activate_primary(window, cx);
                assert!(this.discard.is_none());
                assert!(this.capture.is_some());
                assert_eq!(this.step, Step::Permissions);
            })
            .unwrap();
        visual.run_until_parked();
        assert!(
            requested.lock().unwrap().is_empty(),
            "no permission request may race an active MicCheck capture"
        );

        // Once MicCheck finishes, primary re-enables and requests System Audio normally.
        window
            .update(visual, |this, window, cx| {
                this.capture = None;
                assert!(this.primary_enabled(cx));
                this.activate_footer_primary(window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            *requested.lock().unwrap(),
            vec![Some("system_audio")],
            "primary action must request the advertised next permission once MicCheck ends"
        );
        window
            .read_with(visual, |this, _| {
                assert_eq!(this.step, Step::Permissions);
                assert_eq!(this.permission_state("system_audio"), Some("granted"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn passive_permission_refresh_is_skipped_while_permission_prompt_is_pending(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = new_state(cx, dir.path());
        cx.update(crate::ui::theme::init);
        let (tx, rx) = futures::channel::oneshot::channel();
        let rx = Arc::new(Mutex::new(Some(rx)));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        let window = cx.add_window(|window, cx| {
            let mut view = SetupAssistant::new(state.clone(), fake_deps(), window, cx);
            view.permissions_reader = Some(Arc::new(move |perm| {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                if perm.is_some() {
                    let rx = rx.lock().unwrap().take().expect("one prompt");
                    Box::pin(async move { rx.await.unwrap() })
                } else {
                    Box::pin(futures::future::ready(Ok(serde_json::json!({
                        "microphone": "not_determined",
                        "system_audio": "not_determined"
                    }))))
                }
            }));
            view
        });
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(visual, |this, _, cx| {
                this.step = Step::Permissions;
                this.helper = Some(Ok(HelperRoute::Running));
                this.refresh_permissions(Some("microphone"), cx);
                assert!(this.permission_request_pending);
                let gen_after_prompt = this.permissions_generation;
                // A passive refresh (as fired when install_helper / start_helper finishes)
                // must return early without bumping permissions_generation.
                this.refresh_permissions(None, cx);
                assert_eq!(this.permissions_generation, gen_after_prompt);
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tx.send(Ok(serde_json::json!({
            "microphone": "granted",
            "system_audio": "granted"
        })))
        .unwrap();
        visual.run_until_parked();
        window
            .read_with(visual, |this, cx| {
                assert!(!this.permission_request_pending);
                assert_eq!(this.permission_state("microphone"), Some("granted"));
                assert!(this.recording_access_can_continue(cx));
            })
            .unwrap();
    }

    #[gpui::test]
    fn storage_continue_holds_for_pending_retention_check_and_invalid_days(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = futures::channel::oneshot::channel();
        let rx = Arc::new(Mutex::new(Some(rx)));
        let paths = crate::test_support::test_paths(dir.path());
        let library = Library::open(&paths.default_library_dir).unwrap();
        let mut init =
            crate::test_support::app_init_fake(paths, Config::default(), library, move |req, _| {
                if req.joined().contains("retention apply --dry-run") {
                    let policy = req
                        .args
                        .last()
                        .map(|a| a.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    Ok(serde_json::json!({
                        "dry_run": true,
                        "policy": policy,
                        "recordings": 2,
                        "bytes": 1024,
                        "kept_for_live_jobs": 0,
                        "kept_for_live_jobs_bytes": 0,
                        "enrollment_files_removed": 0,
                        "unreadable": 0,
                        "unreadable_people": 0
                    }))
                } else {
                    Ok(serde_json::json!({}))
                }
            });
        let gate = Arc::clone(&rx);
        init.cli = init.cli.with_test_gate(move |args| {
            if args.iter().any(|a| a == "--dry-run") {
                gate.lock().unwrap().take()
            } else {
                None
            }
        });
        let state = cx.new(|cx| AppState::new(init, cx));
        cx.update(crate::ui::theme::init);
        let (view, visual) = setup_in_root(cx, state);
        visual.update(|_, cx| {
            view.update(cx, |this, cx| this.go_to(Step::Storage, cx));
        });
        visual.run_until_parked();

        // 1. Typing invalid days and clicking Continue keeps Storage open with visible error.
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.retention_days
                    .update(cx, |input, cx| input.set_value("0", window, cx));
                this.activate_primary(window, cx);
                assert_eq!(this.step, Step::Storage);
                assert_eq!(
                    this.legacy_outcome,
                    Some(Outcome::Invalid(Key::SettingsStorageRetentionDaysInvalid))
                );
                assert!(!this.back_disabled(), "Back must never be trapped");
            });
        });

        // 2. Typing valid stricter days and clicking Continue starts the dry run and disables Continue.
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.retention_days
                    .update(cx, |input, cx| input.set_value("14", window, cx));
                this.activate_primary(window, cx);
                assert_eq!(this.step, Step::Storage);
                assert!(this.retention.is_in_progress());
                assert!(!this.primary_enabled(cx));
                assert!(!this.back_disabled(), "Back stays enabled during check");
            });
        });

        // Complete the delayed dry run: confirmation dialog opens and Continue stays held.
        tx.send(()).unwrap();
        visual.run_until_parked();
        view.read_with(visual, |this, cx| {
            assert_eq!(this.step, Step::Storage);
            assert!(this.retention.is_in_progress());
            assert!(!this.primary_enabled(cx));
        });
    }
}
