//! Settings (plan §4.5; §8 items 10, 14, 17, 18, 21; design §7.2).
//!
//! Sections: General (library folder, default language, microphone for
//! recordings, menu bar at login), Storage & retention, Models, Privacy, AI
//! providers, Summaries (what summaries focus on), Templates and Agents.
//! Every change goes through the same files and
//! commands the CLI uses: config edits apply to a fresh `config.toml` under
//! the data directory's config lock (`Config::update`) on the background
//! executor, so a concurrent `broscribe setup` is never overwritten with
//! stale values, and the saved revision goes to [`AppState`], which keeps
//! only the newest. Model,
//! enrollment, microphone, open-at-login, provider and agent actions run CLI
//! children. The setup assistant opens inside this
//! view (see [`SettingsView::open_setup`]).
//!
//! Mounting: the main window creates [`SettingsView::new_embedded`] on a page
//! and calls [`SettingsView::on_enter_embedded`] each time Settings opens.

pub mod agents;
pub mod integrations;
pub mod providers;
pub mod templates;
pub mod update;

#[cfg(test)]
use broscribe_core::fsutil::directory_bytes;
use broscribe_core::ops::enrollment_files;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ui::kit::Button;
use crate::ui::kit::Switch;
use broscribe_core::config::{AutoEnrich, Config, ReadingSize, Retention, ThemeChoice};
use broscribe_core::retention::PreviewFailure;
use broscribe_core::schema::Handling;
use broscribe_core::{Library, Result};
use broscribe_platform::about::PlatformAboutReader;
use broscribe_platform_native::NativePlatform;
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState, TextareaState};
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, ElementId, Entity, FocusHandle,
    Focusable as _, InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions,
    Render, Role, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, WeakEntity, Window, div, px,
};
use serde_json::Value;

use crate::i18n::{self, Key, Locale};
#[cfg(test)]
use crate::jobs::CliRunner;
use crate::jobs::{ChildKind, CliError, WorkerState, core_user_text_in, failure_text};
use crate::state::{AppState, OtherLibrary, SettingsPage, SummarySettingsSection};
use crate::ui::kit::{self, StatusKind};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, heading, text_line, title};
use crate::views::agents::AgentsView;
use crate::views::generate::{save_instructions_command, saved_instructions};
use crate::views::import_sheet::ImportRuns;
use crate::views::providers::{ProviderScope, ProvidersView};
use crate::views::setup::{self, MeetingApp, SetupAssistant, SetupDeps, Step};
use crate::views::templates::TemplatesSettings;
use crate::views::update::UpdateView;

mod about_page;
mod calendars;
mod dictation;
mod general;
mod maintenance;
mod notifications;
mod privacy;
mod recording;
mod render;
mod render_maintenance;
mod search;
mod speaker_grouping;
mod speaker_naming;
mod speech_and_voices;
mod speech_models;
mod storage;
mod summaries;
mod uninstall;
use general::LoginError;
pub(crate) use search::{search_options, search_result};
use speaker_grouping::SpeakerGroupingEditor;
use speaker_naming::SpeakerNamingEditor;
#[cfg(test)]
pub(crate) use storage::{handling_choices, retention_choices};
pub(crate) use storage::{recording_file_choices, recording_file_consequence_in, storage_section};

/// Roles shown in the Models section, in this order; other roles a model
/// declares are listed after them.
pub(crate) const MODEL_ROLES: [&str; 4] = ["vad", "asr", "diarization", "speaker_embedding"];
pub(super) const SPEAKER_GROUPING_CONTROL: &str = "speaker-grouping";

fn ssd_caveat_in(locale: Locale) -> &'static str {
    storage::ssd_caveat_for_in(locale, NativePlatform::host_platform())
}

// ---------------------------------------------------------------------------
// Shared helpers (also used by the setup assistant)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) fn edit_config(data_dir: &Path, edit: impl FnOnce(&mut Config)) -> Result<Config> {
    try_edit_config(data_dir, |config| {
        edit(config);
        Ok(())
    })
    .map(|(config, ())| config)
}

/// Applies fallible `edit` to a fresh `config.toml` and saves it as the next
/// revision under the data directory's config lock (`Config::update`;
/// blocking, call off the main thread). Returns the saved config. `edit`
/// takes no other lock; read-only, lock-free `models.toml` reads via
/// `effective_profile(&data_dir)` are permitted.
fn try_edit_config<T>(
    data_dir: &Path,
    edit: impl FnOnce(&mut Config) -> Result<T>,
) -> Result<(Config, T)> {
    Config::update(data_dir, edit).map(|(config, value)| (config.into_effective(data_dir), value))
}

pub(super) fn try_update_config_cause<T: Send + 'static>(
    state: &Entity<AppState>,
    edit: impl FnOnce(&mut Config) -> Result<T> + Send + 'static,
    cx: &mut App,
) -> Task<std::result::Result<T, setup::SetupCause>> {
    let save = try_update_config_result(state, edit, cx);
    cx.spawn(async move |_| save.await.map_err(setup::SetupCause::core))
}

/// Keep the failure available for views that relabel it when the language changes.
pub(crate) fn try_update_config_result<T: Send + 'static>(
    state: &Entity<AppState>,
    edit: impl FnOnce(&mut Config) -> Result<T> + Send + 'static,
    cx: &mut App,
) -> Task<Result<T>> {
    let data_dir = state.read(cx).paths().data_dir.clone();
    let task = state
        .read(cx)
        .cli()
        .spawn(cx.background_executor(), async move {
            try_edit_config(&data_dir, edit)
        });
    let state = state.clone();
    cx.spawn(async move |cx| {
        let (config, value) = task.await.inspect_err(|e| {
            tracing::warn!(code = e.code(), "saving the settings");
        })?;
        state.update(cx, |s, cx| s.apply_saved_config(config, cx));
        Ok(value)
    })
}

/// Adds `words` to the word list by the config's own rules; how many were new.
pub(crate) fn add_words(
    state: &Entity<AppState>,
    words: Vec<String>,
    cx: &mut App,
) -> Task<std::result::Result<usize, setup::SetupCause>> {
    try_update_config_cause(state, move |config| config.add_hotwords(&words), cx)
}

const PREFERRED_LANGUAGES_CONTROL: &str = "preferred-languages";

/// Even a refused removal must publish the fresh list to both windows.
pub(super) fn save_preferred_language(
    state: &Entity<AppState>,
    action: crate::ui::preferred_languages::PreferredLanguageAction,
    cx: &mut App,
) -> Task<std::result::Result<(), setup::SetupCause>> {
    use crate::ui::preferred_languages::{
        PreferredLanguageAction, apply_preferred_language_action,
    };
    let task = try_update_config_cause(
        state,
        move |config| {
            let changed = apply_preferred_language_action(config, &action)?;
            let PreferredLanguageAction::Remove(tag) = action else {
                return Ok(false);
            };
            Ok(!changed
                && config
                    .effective_preferred_languages()
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&tag)))
        },
        cx,
    );
    cx.spawn(async move |_| {
        if task.await? {
            return Err(setup::SetupCause::Label(Key::PreferredLanguagesKeepOne));
        }
        Ok(())
    })
}

/// [`try_edit_config`] on the background executor, then hands the saved config
/// to [`AppState`] (which drops it if a newer revision is already applied).
/// Keep the safe cause for the active language, logging only the error code.
pub(crate) fn update_config(
    state: &Entity<AppState>,
    edit: impl FnOnce(&mut Config) + Send + 'static,
    cx: &mut App,
) -> Task<std::result::Result<(), setup::SetupCause>> {
    try_update_config_cause(
        state,
        move |config| {
            edit(config);
            Ok(())
        },
        cx,
    )
}

/// Re-reads `config.toml` (after a CLI child changed it) into [`AppState`]
/// through the serialized loader.
pub(crate) fn reload_config(state: &Entity<AppState>, cx: &mut App) -> Task<()> {
    let task = state.update(cx, |s, cx| s.reload_config_checked(cx));
    cx.spawn(async move |_| {
        let _ = task.await;
    })
}

/// Marks progress without conflating it with a measured calibration.
pub(crate) fn mark_setup_completed(config: &mut Config, step: &str) -> bool {
    if config.setup.completed_steps.iter().any(|s| s == step) {
        return false;
    }
    config.setup.completed_steps.push(step.to_owned());
    true
}

/// Marks a setup-assistant step completed in the config.
pub(crate) fn mark_step(
    state: &Entity<AppState>,
    step: &'static str,
    cx: &mut App,
) -> Task<std::result::Result<(), setup::SetupCause>> {
    update_config(
        state,
        move |c| {
            mark_setup_completed(c, step);
        },
        cx,
    )
}

/// `OsString` arguments from string slices.
pub(crate) fn args<I, S>(items: I) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    items.into_iter().map(Into::into).collect()
}

/// Whether background processing is busy (library switching waits for it):
/// the queue worker, running jobs, or imports from the import sheet.
pub(crate) fn jobs_busy(state: &AppState, imports: &ImportRuns) -> bool {
    let jobs = state.jobs();
    !jobs.active.is_empty() || matches!(jobs.worker, WorkerState::Running) || imports.is_busy()
}

fn exit_drafts_pending(cx: &App) -> bool {
    crate::ui::settings_window::has_unsaved_edits(cx) || other_window_drafts(cx)
}

fn other_window_drafts(cx: &App) -> bool {
    super::people::has_unsaved_edits(cx)
        || super::panel::has_unsaved_edits(cx)
        || super::meeting::pending_notes(cx).is_some()
}

/// A library switch waits for recording, dictation, model work, local jobs and open drafts.
pub fn library_switch_busy(state: &AppState, imports: &ImportRuns, cx: &App) -> bool {
    library_activity_busy(state, imports, cx) || exit_drafts_pending(cx)
}

fn library_activity_busy(state: &AppState, imports: &ImportRuns, cx: &App) -> bool {
    state.daemon().is_some_and(|daemon| {
        let daemon = daemon.read(cx);
        daemon.panel.recording.is_some()
            || daemon.record_start_pending()
            || daemon.panel.job_running
            || daemon.panel.jobs_queued
            || daemon
                .panel
                .stopped
                .iter()
                .any(|r| r.state.is_pending_save())
    }) || state
        .dictation()
        .is_some_and(|dictation| dictation.read(cx).is_active())
        || state.model_catalog().read(cx).is_busy(cx)
        || jobs_busy(state, imports)
}

/// Which control initiated a retention change, so closing the confirmation
/// dialog returns keyboard focus to it (SET-01, §4.2 Focus).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetentionTrigger {
    Keep,
    Immediate,
    Named,
    Days,
    DaysSave,
}

/// Retain the cause, not the language in which the check or save ran.
pub(crate) enum RetentionStatus {
    Pending,
    Saving,
    CheckFailed(Key),
    OtherLibrary(OtherLibrary),
    SaveFailed(Box<broscribe_core::Error>),
}

impl RetentionStatus {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Pending => i18n::t_in(locale, Key::SettingsStorageRetentionChecking).into(),
            Self::Saving => i18n::t_in(locale, Key::CommonSaving).into(),
            Self::CheckFailed(cause) => i18n::fmt_in(
                locale,
                Key::FeedbackSettingsRetentionPreview,
                &[("cause", i18n::t_in(locale, *cause))],
            ),
            Self::OtherLibrary(other) => retention_other_library_line_in(locale, *other),
            Self::SaveFailed(error) => failure_text(
                i18n::t_in(locale, Key::FeedbackSettingsRetentionSave),
                &core_user_text_in(locale, error),
                "",
            ),
        }
    }
}

/// Shown under the retention group when a save found other saved settings
/// than the choice was checked against, and checked it again.
#[cfg(test)]
const RETENTION_CHANGED_ELSEWHERE: &str =
    "Keep recordings changed elsewhere, so BroScribe checked your choice again.";

/// Shared state for retention-policy confirmation in Settings and Setup's
/// Storage step (SET-01).
pub(crate) struct RetentionGuard {
    status: Option<RetentionStatus>,
    /// A save found the saved policy or library changed and started over.
    changed_elsewhere: bool,
    generation: u64,
    keep_focus: FocusHandle,
    immediate_focus: FocusHandle,
    named_focus: FocusHandle,
    days_focus: FocusHandle,
    days_save_focus: FocusHandle,
    days_input: Option<Entity<InputState>>,
    /// The days field's text for the saved policy.
    days_saved: String,
    /// The days field's text when the choice now being checked or saved was
    /// made. Only a text other than this one, or than the saved one when
    /// nothing is in flight, is an edit.
    days_asked: Option<String>,
    confirming: bool,
}

impl RetentionGuard {
    pub(crate) fn new(cx: &App) -> Self {
        Self {
            status: None,
            changed_elsewhere: false,
            generation: 0,
            keep_focus: cx.focus_handle(),
            immediate_focus: cx.focus_handle(),
            named_focus: cx.focus_handle(),
            days_focus: cx.focus_handle(),
            days_save_focus: cx.focus_handle(),
            days_input: None,
            days_saved: String::new(),
            days_asked: None,
            confirming: false,
        }
    }

    pub(crate) fn status(&self) -> Option<&RetentionStatus> {
        self.status.as_ref()
    }

    /// Whether a retention dry-run check, confirmation dialog or save is in progress.
    pub(crate) fn is_in_progress(&self) -> bool {
        self.confirming
            || matches!(
                self.status,
                Some(RetentionStatus::Pending | RetentionStatus::Saving)
            )
    }

    pub(crate) fn changed_elsewhere(&self) -> bool {
        self.changed_elsewhere
    }

    pub(crate) fn focus_for(&self, trigger: RetentionTrigger) -> &FocusHandle {
        match trigger {
            RetentionTrigger::Keep => &self.keep_focus,
            RetentionTrigger::Immediate => &self.immediate_focus,
            RetentionTrigger::Named => &self.named_focus,
            RetentionTrigger::Days => &self.days_focus,
            RetentionTrigger::DaysSave => &self.days_save_focus,
        }
    }

    fn days_text(&self, cx: &App) -> Option<String> {
        let input = self.days_input.as_ref()?;
        Some(input.read(cx).value().trim().to_owned())
    }

    fn set_days_text(&self, window: &mut Window, cx: &mut App) {
        if let Some(input) = &self.days_input {
            let saved = self.days_saved.clone();
            input.update(cx, |input, cx| input.set_value(saved, window, cx));
        }
    }

    fn edited_days(&self, cx: &App) -> Option<String> {
        self.days_text(cx)
            .filter(|text| text != self.days_asked.as_ref().unwrap_or(&self.days_saved))
    }

    /// The number to save when the user leaves the days field: only one they
    /// typed. A confirmation dialog takes the focus from a number that may be
    /// half typed.
    pub(crate) fn days_to_save(&self, cx: &App) -> Option<String> {
        if self.confirming {
            return None;
        }
        self.edited_days(cx)
    }

    /// A days field nobody typed in follows a policy saved elsewhere, also
    /// while another choice is being checked.
    pub(crate) fn follow_days(&mut self, saved: String, window: &mut Window, cx: &mut App) {
        if saved == self.days_saved {
            return;
        }
        let untouched =
            self.edited_days(cx).is_none() && self.days_text(cx).as_ref() == Some(&self.days_saved);
        self.days_saved = saved;
        if untouched {
            self.days_asked = None;
            self.set_days_text(window, cx);
        }
    }

    /// A choice was saved or dropped: the days field shows the saved number
    /// again, unless the user typed another one since.
    fn settle_days(&mut self, saved: String, window: &mut Window, cx: &mut App) {
        let untouched = self.edited_days(cx).is_none();
        self.days_asked = None;
        self.days_saved = saved;
        if untouched {
            self.set_days_text(window, cx);
        }
    }

    /// The choice was not saved; a number typed for it can be tried again.
    fn fail(&mut self, status: RetentionStatus) {
        self.days_asked = None;
        self.status = Some(status);
    }

    pub(crate) fn bind_days_input(&mut self, input: &Entity<InputState>, cx: &App) {
        self.days_save_focus = input.read(cx).focus_handle(cx);
        self.days_input = Some(input.clone());
        self.days_saved = self.days_text(cx).unwrap_or_default();
    }

    /// Voids the check in flight and any confirmation it opened: a late
    /// answer is dropped, and Delete in a confirmation still on screen
    /// closes it without saving.
    pub(crate) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.changed_elsewhere = false;
        self.confirming = false;
        self.days_asked = None;
        if matches!(
            self.status,
            Some(RetentionStatus::Pending | RetentionStatus::Saving)
        ) {
            self.status = None;
        }
    }
}

/// The saved settings a retention choice was decided against. A save writes
/// only while `config.toml` still holds them (SET-01).
#[derive(Clone, Debug, PartialEq)]
struct RetentionBaseline {
    retention: Retention,
    /// The saved library: the check ran on the library it names.
    library: Option<PathBuf>,
}

impl RetentionBaseline {
    fn of(config: &Config) -> Self {
        Self {
            retention: config.retention,
            library: config.library.clone(),
        }
    }

    fn holds_in(&self, config: &Config) -> bool {
        config.retention == self.retention && config.library == self.library
    }
}

/// What a proposed policy deletes, from `broscribe retention apply --dry-run
/// --policy <policy> --json` (SET-01).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RetentionPreview {
    /// Meeting recordings deleted at once, and their size.
    recordings: u64,
    recordings_kept: u64,
    related_files: u64,
    bytes: u64,
    /// Meeting recordings deleted once the jobs working on them finish.
    held: u64,
    held_bytes: u64,
    /// Kept voice readings (`people/*/enrollment/*.wav`).
    voice_readings: u64,
    /// What the check could not prove, by name and reason.
    waiting: Vec<RetentionWaiting>,
}

impl RetentionPreview {
    fn waiting_in(&self, locale: Locale) -> impl Iterator<Item = String> + '_ {
        self.waiting.iter().map(move |item| item.words_in(locale))
    }

    fn meetings(&self) -> u64 {
        self.recordings.saturating_add(self.held)
    }

    fn meeting_bytes(&self) -> u64 {
        self.bytes.saturating_add(self.held_bytes)
    }

    fn needs_no_confirmation(&self) -> bool {
        self.meetings() == 0
            && self.recordings_kept == 0
            && self.related_files == 0
            && self.voice_readings == 0
            && self.waiting.is_empty()
    }
}

#[cfg(test)]
const UNEXPECTED_ANSWER: &str = "The check gave an unexpected answer";

/// Reads the dry run's answer for `proposed`: a dry run of that very policy
/// with every count, or the cause for the Failed line. A meeting or a
/// person the check couldn't prove is listed by name, waiting for
/// attention; it never fails the check.
fn parse_retention_dry_run(
    value: &Value,
    proposed: Retention,
) -> std::result::Result<RetentionPreview, Key> {
    if value["dry_run"].as_bool() != Some(true)
        || value["policy"].as_str() != Some(proposed.cli_value().as_str())
    {
        return Err(Key::FeedbackSettingsRetentionUnexpected);
    }
    let count = |key: &str| value[key].as_u64();
    let (
        Some(recordings),
        Some(bytes),
        Some(held),
        Some(held_bytes),
        Some(voice_readings),
        Some(unreadable),
        Some(unreadable_people),
    ) = (
        count("recordings"),
        count("bytes"),
        count("kept_for_live_jobs"),
        count("kept_for_live_jobs_bytes"),
        count("enrollment_files_removed"),
        count("unreadable"),
        count("unreadable_people"),
    )
    else {
        return Err(Key::FeedbackSettingsRetentionUnexpected);
    };
    let _ = unreadable_people;
    let mut waiting = pending_retention_items(value, false).collect::<Vec<_>>();
    if unreadable > 0 {
        waiting.push(RetentionWaiting::UnreadableFolders(unreadable));
    }
    Ok(RetentionPreview {
        recordings,
        recordings_kept: count("recordings_left_in_place").unwrap_or(0),
        related_files: count("recording_files")
            .unwrap_or(0)
            .saturating_sub(recordings),
        bytes,
        held,
        held_bytes,
        voice_readings,
        waiting,
    })
}

/// Keep the preview's evidence independent of the language in which it was read.
/// Titles are library data. Only the CLI's summary and advice are translatable.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RetentionWaiting {
    Pending {
        title: Option<String>,
        summary: String,
        advice: Option<String>,
    },
    UnreadableFolders(u64),
}

impl RetentionWaiting {
    fn words_in(&self, locale: Locale) -> String {
        use crate::views::activity::removal_words_in;
        match self {
            Self::UnreadableFolders(count) => {
                i18n::plural_in(locale, i18n::PluralKey::RetentionUnreadableFolders, *count)
            }
            Self::Pending {
                title,
                summary,
                advice,
            } => {
                let name = title
                    .as_deref()
                    .unwrap_or_else(|| i18n::t_in(locale, Key::RetentionUntitled));
                let summary = removal_words_in(summary, locale);
                let words = if let Some(advice) = advice {
                    let advice = removal_words_in(advice, locale);
                    format!("{summary} {advice}")
                } else {
                    summary
                };
                i18n::fmt_in(
                    locale,
                    Key::RetentionItem,
                    &[("name", name), ("words", &words)],
                )
            }
        }
    }
}

fn pending_retention_items(
    value: &Value,
    include_advice: bool,
) -> impl Iterator<Item = RetentionWaiting> + '_ {
    value["pending"]
        .as_array()
        .into_iter()
        .flatten()
        .map(move |entry| RetentionWaiting::Pending {
            title: entry["title"]
                .as_str()
                .filter(|t| !t.trim().is_empty())
                .map(str::to_owned),
            summary: entry["summary"].as_str().unwrap_or_default().to_owned(),
            advice: entry["advice"]
                .as_str()
                .filter(|_| include_advice)
                .map(str::to_owned),
        })
}

fn pending_retention_lines_in(
    locale: Locale,
    value: &Value,
    include_advice: bool,
) -> impl Iterator<Item = String> + '_ {
    pending_retention_items(value, include_advice).map(move |item| item.words_in(locale))
}

/// The cause shown for a failed check, never a path or an ID: the CLI's own
/// cause when it is a [`PreviewFailure`], else one for the error's code (the
/// message itself is never shown).
fn retention_check_cause(err: &CliError) -> Key {
    // raw-text-allowed: read as a known PreviewFailure, never shown.
    let failure = PreviewFailure::from_text(err.message.trim());
    match (failure, err.code.as_str()) {
        (None, "spawn") => Key::FeedbackSettingsRetentionSpawn,
        (None, "cancelled") => Key::FeedbackSettingsRetentionCanceled,
        (None, "bad_output" | "output_too_large") => Key::FeedbackSettingsRetentionUnexpected,
        (None, "io" | "exit") => Key::FeedbackSettingsRetentionInterrupted,
        (None, broscribe_core::maintenance::ERROR_CODE) => {
            Key::FeedbackSettingsRetentionMaintenance
        }
        (failure, code) => {
            match failure.unwrap_or_else(|| PreviewFailure::from_code(code, false)) {
                PreviewFailure::DataFolderUnreadable => Key::FeedbackSettingsRetentionData,
                PreviewFailure::SettingsUnreadable => Key::FeedbackSettingsRetentionSettings,
                PreviewFailure::LibraryMissing => Key::FeedbackSettingsRetentionMissing,
                PreviewFailure::LibraryUnreadable => Key::FeedbackSettingsRetentionLibrary,
                PreviewFailure::DamagedFile => Key::FeedbackSettingsRetentionDamaged,
                PreviewFailure::LibraryBusy => Key::FeedbackSettingsRetentionBusy,
                PreviewFailure::Failed => Key::FeedbackSettingsRetentionFailed,
            }
        }
    }
}

/// The confirmation's words for what `preview` deletes (SET-01).
#[derive(Debug, PartialEq, Eq)]
struct RetentionConfirmText {
    warning: &'static str,
    goes: Vec<String>,
    waiting: Vec<String>,
    recordings_kept: u64,
}

fn retention_confirm_text_in(locale: Locale, preview: &RetentionPreview) -> RetentionConfirmText {
    use i18n::{PluralKey, fmt_in, plural_in, t_in};

    let meetings = preview.meetings();
    let mut goes = Vec::new();
    if meetings > 0 {
        let meetings = plural_in(locale, PluralKey::SettingsRepairMeetings, meetings);
        let size = crate::ui::format::bytes_in(locale, preview.meeting_bytes());
        goes.push(fmt_in(
            locale,
            Key::RetentionExisting,
            &[("meetings", &meetings), ("size", &size)],
        ));
        if preview.held > 0 {
            let recordings = plural_in(locale, PluralKey::MaintenanceRecordings, preview.held);
            goes.push(fmt_in(
                locale,
                Key::RetentionHeld,
                &[("recordings", &recordings)],
            ));
        }
    }
    if preview.related_files > 0 {
        goes.push(related_retention_files_in(locale, preview.related_files));
    }
    goes.push(t_in(locale, Key::RetentionLater).to_owned());
    if preview.voice_readings > 0 {
        goes.push(plural_in(
            locale,
            PluralKey::RetentionReadings,
            preview.voice_readings,
        ));
    }
    let warning = if meetings > 0 {
        Key::RetentionWarningAudio
    } else if preview.related_files > 0 {
        Key::RetentionWarningRelated
    } else {
        match preview.voice_readings {
            0 if preview.waiting.is_empty() => Key::RetentionWarningKept,
            0 => Key::RetentionWarningPending,
            1 => Key::RetentionWarningReading,
            _ => Key::RetentionWarningReadings,
        }
    };
    RetentionConfirmText {
        warning: t_in(locale, warning),
        goes,
        waiting: preview.waiting_in(locale).collect(),
        recordings_kept: preview.recordings_kept,
    }
}

fn kept_recordings_change_in(locale: Locale, count: u64) -> String {
    let recordings = i18n::plural_in(locale, i18n::PluralKey::MaintenanceRecordings, count);
    i18n::fmt_in(locale, Key::RetentionKeep, &[("recordings", &recordings)])
}

fn related_retention_files_in(locale: Locale, n: u64) -> String {
    i18n::plural_in(locale, i18n::PluralKey::RetentionRelatedFiles, n)
}

fn retention_rule_name_in(locale: Locale, rule: Retention) -> String {
    let key = match rule {
        Retention::KeepForever => Key::SettingsStorageRetentionForever,
        Retention::DeleteImmediately {
            wait_until_named: false,
        } => Key::SettingsStorageRetentionImmediate,
        Retention::DeleteImmediately {
            wait_until_named: true,
        } => Key::SettingsStorageRetentionNamed,
        Retention::DeleteAfterDays { days } => {
            let count = i18n::plural_in(
                locale,
                i18n::PluralKey::SettingsStorageRetentionDayCount,
                u64::from(days),
            );
            return i18n::fmt_in(
                locale,
                Key::SettingsStorageRetentionDaysA11y,
                &[("count", &count)],
            );
        }
    };
    i18n::t_in(locale, key).to_owned()
}

/// Told once a choice is saved; a failed save is the retention group's own
/// line ([`RetentionStatus::SaveFailed`]), beside the choice.
type RetentionSaved<V> = Rc<dyn Fn(&mut V, &mut Context<V>)>;

/// One retention choice on its way to `config.toml` (SET-01).
struct RetentionRequest<V> {
    state: Entity<AppState>,
    guard: fn(&mut V) -> &mut RetentionGuard,
    proposed: Retention,
    trigger: RetentionTrigger,
    on_saved: RetentionSaved<V>,
    /// This choice's number, and the newest choice's
    /// ([`AppState::retention_choices`]): a save writes only while they
    /// match.
    choice: u64,
    latest_choice: Arc<AtomicU64>,
}

impl<V> Clone for RetentionRequest<V> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            guard: self.guard,
            proposed: self.proposed,
            trigger: self.trigger,
            on_saved: self.on_saved.clone(),
            choice: self.choice,
            latest_choice: self.latest_choice.clone(),
        }
    }
}

/// What a retention save found under the config lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetentionWrite {
    Saved,
    /// A newer choice was made since: it decides, this one writes nothing.
    Superseded,
    /// `config.toml` no longer holds the baseline: nothing was written.
    ChangedElsewhere,
    /// A stricter choice, and the connected recording agent now runs on
    /// another library than the one checked: nothing was written.
    AgentElsewhere,
}

/// The line shown instead of a check while the saved settings or the
/// recording agent name another library than the open one: what goes there
/// is unknown here.
fn retention_other_library_line_in(locale: Locale, other: OtherLibrary) -> String {
    let (cause, fix) = match other {
        OtherLibrary::SwitchPending => (
            Key::FeedbackSettingsRetentionSwitch,
            Key::FeedbackSettingsRestart,
        ),
        OtherLibrary::LaunchEnv | OtherLibrary::LaunchFlag => (
            Key::FeedbackSettingsRetentionLaunch,
            Key::FeedbackSettingsRestartNormally,
        ),
        OtherLibrary::AgentElsewhere => (
            Key::FeedbackSettingsRetentionAgent,
            Key::FeedbackSettingsRestartAgent,
        ),
    };
    let failed = i18n::fmt_in(
        locale,
        Key::FeedbackSettingsRetentionPreview,
        &[("cause", i18n::t_in(locale, cause))],
    );
    failure_text(&failed, "", i18n::t_in(locale, fix))
}

/// Runs the retention safeguard shared by Settings and Setup's Storage step
/// (SET-01), against the saved settings as this view knows them:
/// - If `proposed` cannot delete more than the saved policy, saves at once.
/// - While the saved settings name another library than the open one (a
///   switch waiting for the restart, or a launch with `--library` or
///   `BROSCRIBE_LIBRARY`), or the connected recording agent runs on another
///   one, a stricter choice fails and says what to do: a check here would
///   describe the wrong library. The agent's library is checked again
///   when the save is written, under the config lock.
/// - Otherwise leaves the radios and config untouched, shows a Pending status
///   line, runs `broscribe retention apply --dry-run --policy <proposed> --json`
///   off the UI thread (generation-fenced), and:
///   - on a failure or an incomplete answer: shows a `Role::Alert` Failed
///     line and changes nothing;
///   - when nothing would go (no recording, held or not, and no kept voice
///     reading): saves at once with no dialog;
///   - otherwise: opens a modal `AlertDialog` and saves only after explicit
///     confirmation.
///
/// Every save writes only if this is still the newest choice and
/// `config.toml` still holds the policy and library the choice was decided
/// against, deciding under the config lock. A newer choice silently wins;
/// a changed file writes nothing, loads the saved settings, says so and
/// checks the choice again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_retention_change<V: 'static>(
    this: &mut V,
    state: Entity<AppState>,
    guard: fn(&mut V) -> &mut RetentionGuard,
    proposed: Retention,
    trigger: RetentionTrigger,
    on_saved: impl Fn(&mut V, &mut Context<V>) + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    guard(this).changed_elsewhere = false;
    let latest_choice = state.read(cx).retention_choices().clone();
    let choice = latest_choice.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    let days_text = guard(this).days_text(cx);
    guard(this).days_asked = days_text;
    let request = RetentionRequest {
        state,
        guard,
        proposed,
        trigger,
        on_saved: Rc::new(on_saved),
        choice,
        latest_choice,
    };
    start_retention_change(this, request, window, cx);
}

fn start_retention_change<V: 'static>(
    this: &mut V,
    request: RetentionRequest<V>,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let guard = request.guard;
    let (baseline, other_library) = {
        let state = request.state.read(cx);
        (
            RetentionBaseline::of(state.config()),
            state.settings_library_mismatch(),
        )
    };
    let generation = {
        let g = guard(this);
        g.generation = g.generation.wrapping_add(1);
        g.status = None;
        g.generation
    };
    cx.notify();

    if !request.proposed.may_delete_more_than(baseline.retention) {
        guard(this).status = Some(RetentionStatus::Saving);
        save_retention_change(cx.weak_entity(), request, baseline, generation, window, cx);
        return;
    }
    if let Some(other) = other_library {
        guard(this).fail(RetentionStatus::OtherLibrary(other));
        return;
    }

    let trigger_focus = {
        let g = guard(this);
        g.status = Some(RetentionStatus::Pending);
        g.focus_for(request.trigger).clone()
    };
    let policy_arg = request.proposed.cli_value();
    let dry_run = request.state.read(cx).run_cli(
        args(["retention", "apply", "--dry-run", "--policy", &policy_arg]),
        ChildKind::Command,
        cx,
    );
    cx.spawn_in(window, async move |this, cx| {
        let outcome = dry_run.await;
        let _ = this.update_in(cx, |this, window, cx| {
            if guard(this).generation != generation {
                return;
            }
            guard(this).status = None;
            cx.notify();
            let preview = outcome
                .map_err(|err| {
                    // The code only: the message may name a path.
                    tracing::warn!(code = %err.code, "checking a retention policy failed");
                    retention_check_cause(&err)
                })
                .and_then(|value| parse_retention_dry_run(&value, request.proposed));
            match preview {
                Err(cause) => guard(this).fail(RetentionStatus::CheckFailed(cause)),
                Ok(preview) if preview.needs_no_confirmation() => {
                    guard(this).status = Some(RetentionStatus::Saving);
                    save_retention_change(
                        cx.weak_entity(),
                        request,
                        baseline,
                        generation,
                        window,
                        cx,
                    );
                }
                Ok(preview) => {
                    guard(this).confirming = true;
                    open_retention_confirm_dialog(
                        cx.weak_entity(),
                        request,
                        baseline,
                        generation,
                        preview,
                        trigger_focus,
                        window,
                        cx,
                    );
                }
            }
        });
    })
    .detach();
}

#[cfg(test)]
type WriteHold = futures::channel::oneshot::Receiver<()>;

#[cfg(test)]
thread_local! {
    /// Test hook: the next retention save waits for this before it takes
    /// the config lock (it then writes or not as usual).
    static HOLD_NEXT_RETENTION_WRITE: std::cell::RefCell<Option<WriteHold>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn hold_next_retention_write() -> futures::channel::oneshot::Sender<()> {
    let (release, hold) = futures::channel::oneshot::channel();
    HOLD_NEXT_RETENTION_WRITE.with(|next| *next.borrow_mut() = Some(hold));
    release
}

/// Saves `request.proposed` only while it is still the newest choice and
/// `config.toml` still holds `baseline`, deciding both under the config lock
/// (`Config::update`). A superseded choice writes nothing and says nothing:
/// the newer one decides. A changed file writes nothing, hands the saved
/// settings to [`AppState`] and, unless the view moved on, says so and
/// checks the choice again. A stricter choice also writes only while the
/// connected recording agent's library, as it reported it last, is the open
/// one, decided under the same lock: an agent that has since connected on
/// another library saves nothing and the line says what to do. That check
/// loads the comparison the daemon client published when the state arrived
/// ([`crate::daemon::AgentLibraryFlag`], one atomic value), so the config
/// lock stays the last lock taken: the closure takes no other lock. A save
/// that fails (an unreadable `config.toml`, a full disk) says so on the
/// retention group's line, unless the view moved on; only a saved choice
/// reaches `on_saved`.
fn save_retention_change<V: 'static>(
    view: WeakEntity<V>,
    request: RetentionRequest<V>,
    baseline: RetentionBaseline,
    generation: u64,
    window: &mut Window,
    cx: &mut App,
) {
    let state = request.state.clone();
    let stricter = request.proposed.may_delete_more_than(baseline.retention);
    // An atomic value the daemon client publishes: the closure below reads
    // it under the config lock without taking another lock.
    let agent = state.read(cx).agent_library().clone();
    let data_dir = state.read(cx).paths().data_dir.clone();
    let proposed = request.proposed;
    let (choice, latest_choice) = (request.choice, request.latest_choice.clone());
    #[cfg(test)]
    let hold = HOLD_NEXT_RETENTION_WRITE.with(|hold| hold.borrow_mut().take());
    let write = state
        .read(cx)
        .cli()
        .spawn(cx.background_executor(), async move {
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.await;
            }
            Config::update(&data_dir, |config| {
                if latest_choice.load(Ordering::SeqCst) != choice {
                    return Ok(RetentionWrite::Superseded);
                }
                if !baseline.holds_in(config) {
                    return Ok(RetentionWrite::ChangedElsewhere);
                }
                if stricter && agent.elsewhere() {
                    return Ok(RetentionWrite::AgentElsewhere);
                }
                config.retention = proposed;
                Ok(RetentionWrite::Saved)
            })
            .map(|(config, outcome)| (config.into_effective(&data_dir), outcome))
        });
    window
        .spawn(cx, async move |cx| {
            let outcome = write.await;
            let _ = view.update_in(cx, |this, window, cx| match outcome {
                Ok((config, RetentionWrite::Saved)) => {
                    state.update(cx, |s, cx| s.apply_saved_config(config, cx));
                    let guard = (request.guard)(this);
                    if guard.generation == generation {
                        guard.status = None;
                        let saved = retention_days_text(state.read(cx).config());
                        guard.settle_days(saved, window, cx);
                        (request.on_saved)(this, cx);
                    }
                    cx.notify();
                }
                Ok((config, RetentionWrite::Superseded)) => {
                    state.update(cx, |s, cx| s.apply_saved_config(config, cx));
                    let guard = (request.guard)(this);
                    if guard.generation == generation {
                        guard.status = None;
                        let saved = retention_days_text(state.read(cx).config());
                        guard.settle_days(saved, window, cx);
                        cx.notify();
                    }
                }
                Ok((config, RetentionWrite::ChangedElsewhere)) => {
                    state.update(cx, |s, cx| s.apply_saved_config(config, cx));
                    let guard = request.guard;
                    if guard(this).generation == generation {
                        guard(this).changed_elsewhere = true;
                        start_retention_change(this, request, window, cx);
                    }
                    cx.notify();
                }
                Ok((config, RetentionWrite::AgentElsewhere)) => {
                    state.update(cx, |s, cx| s.apply_saved_config(config, cx));
                    let guard = request.guard;
                    if guard(this).generation == generation {
                        guard(this)
                            .fail(RetentionStatus::OtherLibrary(OtherLibrary::AgentElsewhere));
                    }
                    cx.notify();
                }
                // Beside the choice, on the retention group's own line, as a
                // failed check is: never beside the page's title.
                Err(e) => {
                    tracing::warn!(code = e.code(), "saving the retention choice");
                    let guard = request.guard;
                    if guard(this).generation == generation {
                        guard(this).fail(RetentionStatus::SaveFailed(Box::new(e)));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
}

#[allow(clippy::too_many_arguments)]
fn open_retention_confirm_dialog<V: 'static>(
    view: WeakEntity<V>,
    request: RetentionRequest<V>,
    baseline: RetentionBaseline,
    generation: u64,
    preview: RetentionPreview,
    trigger_focus: FocusHandle,
    window: &mut Window,
    cx: &mut App,
) {
    use kit::confirm_line as line;
    let proposed = request.proposed;
    let wait_until_named = matches!(
        proposed,
        Retention::DeleteImmediately {
            wait_until_named: true
        }
    );
    let hours = broscribe_core::retention::SWEEP_INTERVAL.as_secs() / 3600;
    let minutes = broscribe_core::retention::DISMISS_GRACE
        .num_minutes()
        .unsigned_abs();
    let acted = Rc::new(Cell::new(false));
    let cancel_view = view.clone();
    let cancel_request = request.clone();

    kit::confirm_dialog(
        trigger_focus,
        window,
        cx,
        move |cx| {
            let locale = i18n::locale(cx);
            let text = retention_confirm_text_in(locale, &preview);
            let rule = retention_rule_name_in(locale, proposed);
            let t = |key| i18n::t_in(locale, key);
            let mut spec = kit::ConfirmSpec::new(
                line("retention-confirm-title", t(Key::RetentionTitle)),
                "retention-confirm-body",
                "retention-confirm-footer",
                "retention-confirm-cancel",
                line("retention-confirm-delete", t(Key::RetentionSave)),
            );
            spec.headings = [
                "retention-confirm-goes-heading",
                "retention-confirm-changes-heading",
                "retention-confirm-stays-heading",
            ];
            spec.warning = Some(line("retention-confirm-warning", text.warning));
            spec.goes = text
                .goes
                .into_iter()
                .enumerate()
                .map(|(ix, words)| line(("retention-confirm-goes", ix), words))
                .collect();
            spec.stays = vec![
                line(
                    ("retention-confirm-stays", 0usize),
                    t(Key::RetentionStaysText),
                ),
                line(
                    ("retention-confirm-stays", 1usize),
                    t(Key::RetentionStaysOriginals),
                ),
                line(
                    ("retention-confirm-stays", 2usize),
                    t(Key::RetentionStaysOlder),
                ),
            ];
            spec.changes = vec![line(
                "retention-confirm-rule",
                i18n::fmt_in(locale, Key::RetentionRule, &[("rule", &rule)]),
            )];
            if wait_until_named {
                spec.changes.push(line(
                    "retention-confirm-dismissed",
                    i18n::plural_in(locale, i18n::PluralKey::RetentionDismissed, minutes),
                ));
            }
            spec.changes.extend([
                line("retention-confirm-scope", t(Key::RetentionScope)),
                line(
                    "retention-confirm-schedule",
                    i18n::plural_in(locale, i18n::PluralKey::RetentionSchedule, hours),
                ),
            ]);
            if text.recordings_kept > 0 {
                spec.changes.push(line(
                    "retention-confirm-kept",
                    kept_recordings_change_in(locale, text.recordings_kept),
                ));
            }
            if !text.waiting.is_empty() {
                spec.changes
                    .push(line("retention-confirm-pending", t(Key::RetentionPending)));
                spec.changes
                    .extend(text.waiting.iter().enumerate().map(|(ix, words)| {
                        line(
                            ("retention-confirm-waiting", ix),
                            i18n::fmt_in(locale, Key::RetentionWaiting, &[("words", words)]),
                        )
                    }));
            }
            spec.caveat = Some(line("retention-confirm-ssd-caveat", ssd_caveat_in(locale)));
            spec.irreversible_id = "retention-confirm-irreversible";
            Some(spec)
        },
        move |window, cx| {
            let _ = cancel_view.update(cx, |this, cx| {
                let guard = (cancel_request.guard)(this);
                if guard.generation == generation {
                    guard.confirming = false;
                    let saved = retention_days_text(cancel_request.state.read(cx).config());
                    guard.settle_days(saved, window, cx);
                    cx.notify();
                }
            });
            true
        },
        move |window, cx| {
            if acted.replace(true) {
                return false;
            }
            // An answer for a previous check must never save the proposed policy.
            let guard = request.guard;
            let current = view
                .update(cx, |this, cx| {
                    let guard = guard(this);
                    if guard.generation != generation {
                        return false;
                    }
                    guard.confirming = false;
                    guard.status = Some(RetentionStatus::Saving);
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if current {
                save_retention_change(
                    view.clone(),
                    request.clone(),
                    baseline.clone(),
                    generation,
                    window,
                    cx,
                );
            }
            true
        },
    );
}

pub(crate) use broscribe_core::config::valid_recording_language_tag;

/// A secondary line of text, read as itself (`Role::Label`).
pub(crate) fn muted(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    text_line(id, Role::Label, text)
        .text_role(TextRole::Caption)
        .text_color(cx.theme().muted_foreground)
}

/// An error line, announced as an alert carrying its words.
pub(crate) fn error_line(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    kit::status_line(id, StatusKind::Failed, text, cx)
}

/// The status-line kind and words of an action's outcome: `Done` for a
/// success, `Failed` (announced as an alert) for an error.
pub(crate) fn outcome(result: std::result::Result<String, String>) -> (StatusKind, String) {
    match result {
        Ok(text) => (StatusKind::Done, text),
        Err(text) => (StatusKind::Failed, text),
    }
}

pub(crate) fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(kit::CONTROL_GAP)
}

// ---- models (shared in crate::model_catalog) ----

pub(crate) use crate::model_catalog::{
    ModelRow, ModelsList, PullCancel, PullState, hotword_note, model_state_label,
    parse_models_list, required_profile_models, spawn_pull, transcription_block_in,
};
#[cfg(test)]
pub(crate) use crate::model_catalog::{
    ProfileChoice, PullProgress, download_failure, parse_pull_line, run_pull, verify_failure,
};

/// “Couldn't open that folder as a library. {Cause}.” (SET-64, WRT-08).
#[cfg(test)]
pub(crate) fn library_open_failure(error: broscribe_core::Error) -> String {
    SettingNotice::library_open_failure(error).text_in(Locale::EnUs)
}

/// Read-only check that `path` is either an empty folder or a recognizable
/// BroScribe library, without creating library subdirectories yet.
fn validate_chosen_library(path: &Path) -> Result<()> {
    use broscribe_core::Error;
    use broscribe_core::paths::{INDEX_DIR, PEOPLE_DIR, QUEUE_DIR};

    let entries = std::fs::read_dir(path).map_err(|e| Error::io_at(path, e))?;
    let mut has_content = false;
    for entry in entries {
        let entry = entry.map_err(|e| Error::io_at(path, e))?;
        let name = entry.file_name();
        let os_metadata = name
            .to_str()
            .is_some_and(broscribe_platform::profile_cleanup::is_os_metadata);
        if !os_metadata
            || !entry
                .file_type()
                .map_err(|e| Error::io_at(&entry.path(), e))?
                .is_file()
        {
            has_content = true;
            break;
        }
    }
    if !has_content {
        return Ok(());
    }
    match Library::open_existing(path) {
        Ok(lib) => {
            // Core's read-only open also recognizes a lone people or year
            // folder. Require actual library structure before writing here.
            let initialized = [PEOPLE_DIR, QUEUE_DIR, INDEX_DIR]
                .into_iter()
                .all(|name| path.join(name).is_dir());
            if initialized || !lib.list_meeting_dirs()?.is_empty() {
                return Ok(());
            }
        }
        Err(Error::NotFound(_)) => {}
        Err(e) => return Err(e),
    }
    Err(Error::Service {
        code: "not_a_library",
        message: i18n::t_in(Locale::EnUs, Key::SettingsLibraryNotLibrary).into(),
    })
}

/// Only an empty folder or a recognizable library can be opened for writing.
fn open_chosen_library(path: &Path) -> Result<Library> {
    validate_chosen_library(path)?;
    Library::open(path)
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum SettingNotice {
    Done(Key),
    Failed(Key),
    Failure(Key, setup::SetupCause),
    ReadingsDeleted(u64),
    WordsAdded(u64),
}

impl SettingNotice {
    fn library_open_failure(error: broscribe_core::Error) -> Self {
        let cause = if error.code() == "not_a_library" {
            setup::SetupCause::Label(Key::SettingsLibraryNotLibrary)
        } else {
            setup::SetupCause::core(error)
        };
        Self::Failure(Key::FeedbackSettingsLibraryOpen, cause)
    }

    fn library_switch_failure(error: broscribe_core::Error) -> Self {
        if error.code() == "not_a_library" {
            return Self::library_open_failure(error);
        }
        Self::Failure(
            Key::FeedbackSettingsLibrarySwitch,
            setup::SetupCause::core(error),
        )
    }

    fn is_error(&self) -> bool {
        matches!(self, Self::Failed(_) | Self::Failure(..))
    }

    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Done(key) | Self::Failed(key) => i18n::t_in(locale, *key).into(),
            Self::Failure(key, cause) => cause.failure_in(locale, *key),
            Self::ReadingsDeleted(0) => i18n::t_in(locale, Key::SettingsModelsNoReading).into(),
            Self::ReadingsDeleted(n) => {
                i18n::plural_in(locale, i18n::PluralKey::SettingsModelsReadingsDeleted, *n)
            }
            Self::WordsAdded(0) => i18n::t_in(locale, Key::SettingsSpeechWordKnown).into(),
            Self::WordsAdded(n) => {
                i18n::plural_in(locale, i18n::PluralKey::SettingsSpeechWordsAdded, *n)
            }
        }
    }
}

fn model_label(locale: Locale, name: Option<&str>) -> &str {
    name.unwrap_or_else(|| i18n::t_in(locale, Key::SetupUnnamedModel))
}

#[derive(Default)]
struct ModelsModel {
    advanced: bool,
    filter: speech_models::SpeechModelFilter,
    details: Option<String>,
    row_focus: RefCell<BTreeMap<String, FocusHandle>>,
    seen_text_embedding: String,
}

#[derive(Default)]
struct EnrollmentModel {
    loaded: bool,
    generation: u64,
    files: Vec<(PathBuf, u64)>,
    saved: bool,
    details: bool,
    error: Option<SettingNotice>,
    deleting: bool,
}

/// The question before a model whose licence nobody checked is used.
fn license_dialog(accept: Key, cx: &App) -> kit::ConfirmSpec {
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line(
            "license-title",
            i18n::t(Key::SettingsModelsLicenseTitle, cx),
        ),
        "license-confirm",
        "license-actions",
        "license-cancel",
        kit::confirm_line("license-accept", i18n::t(accept, cx)),
    );
    spec.primary_action = true;
    spec.irreversible = false;
    spec
}

/// One input device from `broscribe audio devices --json`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct InputDevice {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) is_default: bool,
}

/// One "Microphone for recordings" option.
#[derive(Clone, Debug, PartialEq)]
struct MicOption {
    /// The device `audio pin` pins; `None` is the system default.
    target: Option<String>,
    label: String,
    #[cfg(test)]
    selected: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum MicResult {
    Pinned(String),
    DefaultSaved,
    Failed(CliError),
}

#[derive(Default)]
struct MicsModel {
    /// The last list `audio devices` returned; `None` until one loaded, or
    /// after it failed (whether the pinned device is connected is unknown).
    devices: Option<Vec<InputDevice>>,
    loading: bool,
    generation: u64,
    error: Option<CliError>,
    /// An `audio pin` child is running.
    pinning: bool,
    result: Option<MicResult>,
}

/// "Start BroScribe at login" (`app open-at-login`).
#[derive(Default)]
struct LoginModel {
    /// The CLI's last answer; `None` until known.
    value: Option<bool>,
    /// An `app open-at-login on|off` child is running.
    running: bool,
    generation: u64,
    error: Option<LoginError>,
}

impl LoginModel {
    fn apply(&mut self, result: std::result::Result<Value, CliError>) {
        match result {
            Ok(v) => match v["open_at_login"].as_bool() {
                Some(on) => {
                    self.value = Some(on);
                    self.error = None;
                }
                None => self.error = Some(LoginError::UnexpectedAnswer),
            },
            Err(e) => self.error = Some(LoginError::Cli(e)),
        }
    }
}

#[derive(Clone, Debug)]
enum LibrarySwitch {
    Idle,
    Opening,
    /// Validated; waits for active recording, dictation, downloads, jobs and drafts to finish.
    Waiting(PathBuf),
    /// Coordinating with BroScribe Agent, committing `config.library` and verifying the new root.
    Switching {
        path: PathBuf,
        gate: broscribe_platform_native::library_switch::SwitchPhaseGate,
    },
    /// Config committed and agent verified on the new library; waits for late
    /// local drafts or activity before relaunching the UI. Cannot be cancelled.
    Restarting(PathBuf),
    Cancelling,
}

impl PartialEq for LibrarySwitch {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Idle, Self::Idle)
            | (Self::Opening, Self::Opening)
            | (Self::Cancelling, Self::Cancelling) => true,
            (Self::Waiting(a), Self::Waiting(b))
            | (Self::Switching { path: a, .. }, Self::Switching { path: b, .. })
            | (Self::Restarting(a), Self::Restarting(b)) => a == b,
            _ => false,
        }
    }
}

pub(crate) struct OwnedSwitchDeps {
    pub(crate) autostart: Box<dyn broscribe_platform::Autostart>,
    pub(crate) agent_instance: Box<dyn broscribe_platform::AgentInstanceProbe>,
    pub(crate) process: Box<dyn broscribe_platform::ProcessProbe>,
    pub(crate) timeout: std::time::Duration,
}

impl OwnedSwitchDeps {
    fn native() -> std::result::Result<Self, broscribe_platform_native::library_switch::SwitchError>
    {
        let exe = std::env::current_exe().map_err(|e| {
            broscribe_platform_native::library_switch::SwitchError::refused(
                broscribe_core::Error::io("locating BroScribe", e),
            )
        })?;
        Ok(Self {
            autostart: NativePlatform::autostart(exe),
            agent_instance: Box::new(broscribe_platform_native::ipc::NativeAgentInstanceProbe),
            process: NativePlatform::process_probe(),
            timeout: std::time::Duration::from_secs(60),
        })
    }
}

#[cfg(test)]
pub(crate) type LibrarySwitchDepsFactory = Arc<dyn Fn() -> OwnedSwitchDeps + Send + Sync>;

pub(crate) type SettingsExit = fn(&mut Window, &mut App);

#[derive(Clone)]
pub(crate) enum SettingsPageFollowUp {
    None,
    CalendarProvider(String),
    SummarySection(SummarySettingsSection),
    WordList,
    YourVoice,
    CheckUpdates,
    /// The heading with this id, or the page's own, from a search in Settings.
    Heading(Option<&'static str>),
}

#[derive(Default)]
struct PendingPageSwitch(
    Option<(
        gpui::WeakEntity<SettingsView>,
        SettingsPage,
        bool,
        SettingsPageFollowUp,
    )>,
);

impl gpui::Global for PendingPageSwitch {}

fn clear_pending_page(cx: &mut App) {
    if cx.has_global::<PendingPageSwitch>() {
        cx.global_mut::<PendingPageSwitch>().0 = None;
    }
}

pub(super) fn clear_pending_transitions(cx: &mut App) {
    clear_pending_page(cx);
    crate::ui::settings_window::clear_pending_leave(cx);
}

fn complete_pending_page(window: &mut Window, cx: &mut App) {
    if !cx.has_global::<PendingPageSwitch>() {
        return;
    }
    let Some((view, page, focus_content, follow_up)) =
        cx.global_mut::<PendingPageSwitch>().0.take()
    else {
        return;
    };
    let _ = view.update(cx, |this, cx| {
        this.request_page_with_follow_up(page, focus_content, follow_up, window, cx);
    });
}

/// Whether `page` shows models; on Linux, Recording offers the OCR model.
fn shows_models(page: SettingsPage) -> bool {
    matches!(
        page,
        SettingsPage::SpeechAndVoices | SettingsPage::SpeechModels | SettingsPage::Dictation
    ) || (page == SettingsPage::Recording
        && NativePlatform::host_platform() == broscribe_platform::HostPlatform::Linux)
}

pub struct SettingsView {
    active: bool,
    state: Entity<AppState>,
    /// The import sheet's runs; a library switch waits for them too.
    imports: Entity<ImportRuns>,
    deps: SetupDeps,
    language: Entity<InputState>,
    /// The saved value the Default language field was last set from.
    seen_language: String,
    retention_days: Entity<InputState>,
    retention: RetentionGuard,
    speaker_grouping: SpeakerGroupingEditor,
    speaker_naming: SpeakerNamingEditor,
    failed_language_add: Option<String>,
    setting_notices: BTreeMap<&'static str, SettingNotice>,
    saving: std::collections::BTreeSet<&'static str>,
    summary_section_focus: [FocusHandle; 4],
    window_page: SettingsPage,
    page_scroll: gpui::ScrollHandle,
    retention_result_scroll: gpui::ScrollHandle,
    retention_receipt_anchor: gpui::ScrollAnchor,
    maintenance: maintenance::Maintenance,
    /// Not a tab stop: the start of the page's content, so the next tab stop
    /// after it is the page's first control (ACC-07).
    pane_focus: FocusHandle,
    /// The focus of the heading that a search went to.
    heading_focus: FocusHandle,
    your_voice_focus: FocusHandle,
    landing: Option<search::Landing>,
    updates: Option<Entity<UpdateView>>,
    updates_observer: Option<Subscription>,
    uninstall: uninstall::RemovalDialog,
    uninstall_focus: FocusHandle,
    about_reader: Arc<dyn PlatformAboutReader>,
    about_facts: Option<broscribe_core::Result<broscribe_platform::about::AboutFacts>>,
    about_generation: u64,
    about_licence_counts_open: bool,
    largest_meetings_open: bool,
    about_licences_focus: FocusHandle,
    about_licences_anchor: gpui::ScrollAnchor,
    tray_place: broscribe_platform::StatusIconPlace,
    library_switch: LibrarySwitch,
    library_before_switch: Option<PathBuf>,
    library_switch_old: Option<PathBuf>,
    library_switch_quit_prompt: bool,
    library_switch_retry_waiting: bool,
    library_switch_watch: Option<gpui::Task<()>>,
    library_switch_watch_generation: u64,
    library_change_focus: FocusHandle,
    #[cfg(test)]
    library_switch_deps: Option<LibrarySwitchDepsFactory>,
    disk_use: Option<storage::DiskUseSnapshot>,
    disk_use_generation: Arc<AtomicU64>,
    models: ModelsModel,
    download_all_focus: FocusHandle,
    models_reveal_focus: FocusHandle,
    search_model_focus: FocusHandle,
    enrollment: EnrollmentModel,
    enrollment_delete_focus: FocusHandle,
    /// AI providers, every purpose; the assistant's Summaries step has its own.
    providers: Entity<ProvidersView>,
    search_providers: Entity<ProvidersView>,
    /// Agent access (CLI link, skill, MCP), shared with the assistant.
    agents: Entity<AgentsView>,
    login: LoginModel,
    mics: MicsModel,
    meeting_apps: Option<std::result::Result<Vec<MeetingApp>, CliError>>,
    /// The last read failed, with the rules before it still shown.
    meeting_apps_error: Option<CliError>,
    meeting_apps_generation: u64,
    detection_off: bool,
    detection_results: BTreeMap<String, (StatusKind, SettingNotice)>,
    permissions: Option<std::result::Result<Value, setup::SetupCause>>,
    permission_generation: u64,
    audio_check_names: Option<(String, String)>,
    notifications_permission: Option<&'static str>,
    accessibility_trusted: Option<bool>,
    calendar_lead_last: u8,
    words: Entity<TextareaState>,
    setup: Option<Entity<SetupAssistant>>,
    /// The assistant is cancelling its work before it closes.
    integrations: Entity<crate::views::integrations::IntegrationsView>,
    people_revision: u64,
    /// Settings → Summaries: the default summary instructions.
    summary_instructions: Entity<TextareaState>,
    /// The saved text the field was last set from.
    seen_instructions: String,
    /// The latest saved instructions observed from `AppState`.
    last_observed_instructions: String,
    instructions_saving: bool,
    exit_on_summary_save: Option<(gpui::AnyWindowHandle, SettingsExit)>,
    exit_on_speaker_grouping_save: Option<(gpui::AnyWindowHandle, SettingsExit)>,
    instructions_notice: Option<std::result::Result<Key, CliError>>,
    /// Settings → Templates.
    templates: Entity<TemplatesSettings>,
    _subscriptions: Vec<Subscription>,
    daemon_entity_id: Option<gpui::EntityId>,
    daemon_subscriptions: Vec<Subscription>,
    /// Settings › Dictation's shortcut recorder and its last answer.
    dictation: dictation::DictationSettings,
}

impl SettingsView {
    pub(crate) fn new_embedded(
        state: Entity<AppState>,
        deps: SetupDeps,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = state.read(cx).config().clone();
        let seen_text_embedding = config.profile.text_embedding.clone();
        let speaker_grouping = SpeakerGroupingEditor::new(&config, window, cx);
        let speaker_naming = SpeakerNamingEditor::new(&config, window, cx);
        let seen_language = language_text(&config);
        let language = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::SelectLanguageAutomatic, cx))
                .default_value(seen_language.clone())
        });
        let retention_days = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::SetupDaysHint, cx))
                .default_value(retention_days_text(&config))
        });
        let people_revision = state.read(cx).people_revision();
        let imports = ImportRuns::global(cx);
        let seen_instructions = saved_instructions(&config).to_owned();
        let last_observed_instructions = seen_instructions.clone();
        let summary_instructions = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(crate::i18n::t(
                    crate::i18n::Key::SettingsSummariesInstructionsPlaceholder,
                    cx,
                ))
                .default_value(seen_instructions.clone())
        });
        let calendar_lead_last = config.notifications.calendar_lead_minutes.unwrap_or(1);
        let initial_locale = crate::i18n::locale(cx);
        let words = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .submit_on_enter(true)
                .placeholder(crate::i18n::t_in(
                    initial_locale,
                    crate::i18n::Key::SettingsSpeechWordPlaceholder,
                ))
        });
        let settings = cx.weak_entity();
        let assistant_closed = crate::ui::setup_window::on_closed(cx, move |cx| {
            let _ = settings.update(cx, |view, cx| {
                view.setup = None;
                // Closed Settings reads its page again when it opens.
                if !view.active {
                    return;
                }
                if shows_models(view.window_page) {
                    view.load_models(cx);
                }
                match view.window_page {
                    SettingsPage::Recording => view.load_permissions(cx),
                    SettingsPage::Notifications => view.load_notifications_permission(cx),
                    page @ (SettingsPage::SpeechAndVoices
                    | SettingsPage::SummariesAndAi
                    | SettingsPage::SummaryTemplates
                    | SettingsPage::AiTools
                    | SettingsPage::Privacy) => view.refresh_page_data(page, cx),
                    _ => {}
                }
                cx.notify();
            });
        });
        let page_scroll = gpui::ScrollHandle::new();
        let activity = state.read(cx).activity().clone();
        let mut subscriptions = vec![
            assistant_closed,
            cx.observe(&summary_instructions, |this, _, cx| {
                this.maybe_switch_library(cx);
                cx.notify();
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if this.active && window.is_window_active() {
                    this.maybe_switch_library(cx);
                    reload_config(&this.state, cx).detach();
                    if this.window_page == SettingsPage::General {
                        this.reload_agent_status(cx);
                        this.load_login(cx);
                    }
                    if this.window_page == SettingsPage::Recording {
                        this.load_permissions(cx);
                        this.load_meeting_apps(cx);
                    }
                    if this.window_page == SettingsPage::Notifications {
                        this.load_notifications_permission(cx);
                    }
                    if shows_models(this.window_page) && !this.model_actions_busy(cx) {
                        let catalog = this.state.read(cx).model_catalog().clone();
                        let should_refresh = {
                            let c = catalog.read(cx);
                            !c.loading() && !c.doctor_running()
                        };
                        if should_refresh {
                            catalog.update(cx, |c, cx| c.schedule_refresh(cx));
                        }
                    }
                    if this.window_page == SettingsPage::Calendars {
                        this.integrations.update(cx, |view, cx| view.reload(cx));
                    }
                    if matches!(
                        this.window_page,
                        SettingsPage::SummariesAndAi | SettingsPage::SummaryTemplates
                    ) {
                        this.providers.update(cx, |view, cx| view.reload(cx));
                    }
                    if this.window_page == SettingsPage::SummariesAndAi {
                        (this.state).update(cx, |state, cx| state.read_summary_receivers(cx));
                    }
                    if matches!(
                        this.window_page,
                        SettingsPage::AiTools | SettingsPage::Privacy
                    ) {
                        this.agents.update(cx, |view, cx| view.reload(cx));
                    }
                    if this.window_page == SettingsPage::Privacy {
                        this.providers.update(cx, |view, cx| view.reload(cx));
                        this.integrations.update(cx, |view, cx| view.reload(cx));
                        let updates = this.ensure_updates_view(cx);
                        updates.update(cx, |view, cx| view.refresh(cx));
                    }
                }
            }),
            cx.subscribe_in(&words, window, |this, _, event, window, cx| {
                // Shift+Enter adds a line.
                if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                    this.save_words(window, cx);
                }
            }),
            cx.subscribe_in(&language, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.save_language(window, cx);
                }
            }),
            cx.subscribe_in(&retention_days, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.save_retention_days(window, cx);
                }
            }),
            cx.observe(&state, |this, state, cx| {
                let (revision, text_embedding) = {
                    let s = state.read(cx);
                    (
                        s.people_revision(),
                        s.config().profile.text_embedding.clone(),
                    )
                };
                if this.active
                    && this.window_page == SettingsPage::SpeechAndVoices
                    && revision != this.people_revision
                {
                    this.load_enrollment(cx);
                }
                if text_embedding != this.models.seen_text_embedding {
                    this.models.seen_text_embedding = text_embedding.clone();
                    if this.active
                        && this.window_page == SettingsPage::SpeechModels
                        && !broscribe_core::config::is_text_embedding_off(&text_embedding)
                    {
                        this.search_providers.update(cx, |view, cx| view.reload(cx));
                    }
                }
                if this.active {
                    cx.notify();
                }
            }),
            cx.observe(&activity, |this, _, cx| {
                if this.active
                    && matches!(
                        this.window_page,
                        SettingsPage::About | SettingsPage::Storage
                    )
                {
                    cx.notify();
                }
            }),
            // A deferred library switch also waits for the sheet's imports.
            cx.observe(&imports, |this, _, cx| {
                this.maybe_switch_library(cx);
                if this.active {
                    cx.notify();
                }
            }),
            // Saved values changed (here, from a meeting's "Save as default"
            // or a terminal): an untouched field follows them, a draft stays.
            cx.observe_in(&state, window, |this, state, window, cx| {
                this.ensure_daemon_subscriptions(cx);
                let config = state.read(cx).config();
                if let Some(minutes) = config.notifications.calendar_lead_minutes {
                    this.calendar_lead_last = minutes;
                }
                let saved = saved_instructions(config).to_owned();
                let language = language_text(config);
                let model = config.profile.speaker_embedding.clone();
                let grouping = config.speaker_grouping(&model);
                let naming = config.speaker_naming(&model);
                this.sync_speaker_grouping(model.clone(), grouping, window, cx);
                this.speaker_naming.sync(model, naming, window, cx);
                if saved != this.last_observed_instructions {
                    this.last_observed_instructions = saved.clone();
                    if saved != this.seen_instructions {
                        let current = this.summary_instructions.read(cx).value().to_string();
                        if current.trim() == this.seen_instructions {
                            this.summary_instructions
                                .update(cx, |input, cx| input.set_value(saved.clone(), window, cx));
                        }
                        this.seen_instructions = saved;
                    }
                }
                if language != this.seen_language {
                    let current = this.language.read(cx).value().to_string();
                    if current.trim() == this.seen_language {
                        this.language.update(cx, |input, cx| {
                            input.set_value(language.clone(), window, cx)
                        });
                    }
                    this.seen_language = language;
                }
                let saved = retention_days_text(this.state.read(cx).config());
                this.retention.follow_days(saved, window, cx);
                this.maybe_switch_library(cx);
            }),
        ];
        subscriptions.extend(speaker_grouping.subscribe(window, cx));
        subscriptions.extend(speaker_naming.subscribe(window, cx));
        let mut retention = RetentionGuard::new(cx);
        retention.bind_days_input(&retention_days, cx);
        let mut this = Self {
            active: false,
            state: state.clone(),
            imports,
            deps,
            language,
            seen_language,
            retention_days,
            retention,
            speaker_grouping,
            speaker_naming,
            failed_language_add: None,
            setting_notices: BTreeMap::new(),
            saving: std::collections::BTreeSet::new(),
            summary_section_focus: std::array::from_fn(|_| cx.focus_handle()),
            window_page: page,
            retention_receipt_anchor: gpui::ScrollAnchor::for_handle(page_scroll.clone()),
            about_licences_anchor: gpui::ScrollAnchor::for_handle(page_scroll.clone()),
            retention_result_scroll: gpui::ScrollHandle::new(),
            page_scroll,
            maintenance: maintenance::Maintenance::new(cx),
            pane_focus: cx.focus_handle().tab_stop(false),
            heading_focus: cx.focus_handle().tab_stop(false),
            your_voice_focus: cx.focus_handle().tab_stop(false),
            landing: None,
            updates: None,
            updates_observer: None,
            uninstall: uninstall::RemovalDialog::default(),
            uninstall_focus: cx.focus_handle(),
            about_reader: NativePlatform::about_reader(crate::views::about::APP_VERSION),
            about_facts: None,
            about_generation: 0,
            about_licence_counts_open: false,
            largest_meetings_open: false,
            about_licences_focus: cx.focus_handle().tab_stop(false),
            tray_place: crate::ui::status_icon_place(cx),
            library_switch: LibrarySwitch::Idle,
            library_before_switch: None,
            library_switch_old: None,
            library_switch_quit_prompt: false,
            library_switch_retry_waiting: false,
            library_switch_watch: None,
            library_switch_watch_generation: 0,
            library_change_focus: cx.focus_handle(),
            #[cfg(test)]
            library_switch_deps: None,
            disk_use: None,
            disk_use_generation: Arc::new(AtomicU64::new(0)),
            models: ModelsModel {
                seen_text_embedding,
                ..Default::default()
            },
            download_all_focus: cx.focus_handle(),
            models_reveal_focus: cx.focus_handle(),
            search_model_focus: cx.focus_handle(),
            enrollment: EnrollmentModel::default(),
            enrollment_delete_focus: cx.focus_handle(),
            providers: cx.new(|cx| {
                ProvidersView::new(state.clone(), ProviderScope::All, cx).defer_default_models()
            }),
            search_providers: cx
                .new(|cx| ProvidersView::new(state.clone(), ProviderScope::Search, cx)),
            agents: cx.new(|_| AgentsView::new(state.clone())),
            login: LoginModel::default(),
            mics: MicsModel::default(),
            meeting_apps: None,
            meeting_apps_error: None,
            meeting_apps_generation: 0,
            detection_off: false,
            detection_results: BTreeMap::new(),
            permissions: None,
            permission_generation: 0,
            audio_check_names: None,
            notifications_permission: None,
            accessibility_trusted: None,
            calendar_lead_last,
            words,
            setup: None,
            integrations: cx.new(|cx| {
                crate::views::integrations::IntegrationsView::new(state.clone(), window, cx)
            }),
            people_revision,
            summary_instructions,
            seen_instructions,
            last_observed_instructions,
            instructions_saving: false,
            exit_on_summary_save: None,
            exit_on_speaker_grouping_save: None,
            instructions_notice: None,
            templates: cx.new(|cx| TemplatesSettings::new(state.clone(), cx)),
            _subscriptions: subscriptions,
            daemon_entity_id: None,
            daemon_subscriptions: Vec::new(),
            dictation: dictation::DictationSettings::new(cx),
        };
        if let Some(controller) = state.read(cx).dictation().cloned() {
            this._subscriptions
                .push(cx.observe(&controller, |this, _, cx| {
                    this.maybe_switch_library(cx);
                    if this.window_page == SettingsPage::Dictation {
                        cx.notify();
                    }
                }));
            // Closing Settings mid-recording never leaves shortcuts paused.
            let weak = controller.downgrade();
            this._subscriptions.push(cx.on_release(move |this, cx| {
                if this.dictation.is_recording()
                    && let Some(controller) = weak.upgrade()
                {
                    controller.update(cx, |ctl, cx| ctl.set_recording_shortcut(false, cx));
                }
            }));
        }
        let downloads = state.read(cx).model_downloads().clone();
        this._subscriptions
            .push(cx.observe(&downloads, |this, _, cx| {
                this.maybe_switch_library(cx);
                if shows_models(this.window_page) {
                    cx.notify();
                }
            }));
        let catalog = state.read(cx).model_catalog().clone();
        this._subscriptions
            .push(cx.observe(&catalog, |this, _, cx| {
                this.maybe_switch_library(cx);
                cx.notify();
            }));
        this._subscriptions
            .push(cx.observe(&this.providers, |_, _, cx| cx.notify()));
        this._subscriptions
            .push(cx.observe(&this.search_providers, |_, _, cx| cx.notify()));
        this._subscriptions
            .push(cx.observe(&this.agents, |_, _, cx| cx.notify()));
        this._subscriptions
            .push(cx.observe(&this.integrations, |_, _, cx| cx.notify()));
        this.templates.update(cx, |view, cx| {
            view.use_summary_providers(this.providers.clone(), cx)
        });
        this._subscriptions
            .push(cx.observe(&this.templates, |this, _, cx| {
                this.maybe_switch_library(cx);
                cx.notify();
            }));
        this._subscriptions.push(cx.on_release(|this, _| {
            if let LibrarySwitch::Switching { gate, .. } = &this.library_switch {
                gate.try_cancel();
            }
        }));
        this.ensure_daemon_subscriptions(cx);
        this._subscriptions.push(cx.subscribe(
            &state,
            |this, _, event: &crate::state::AppEvent, cx| {
                if matches!(event, crate::state::AppEvent::DaemonAttached) {
                    this.ensure_daemon_subscriptions(cx);
                    if this.window_page == SettingsPage::About {
                        cx.notify();
                    }
                }
            },
        ));
        this._subscriptions
            .push(
                cx.observe_global_in::<crate::i18n::ActiveLocale>(window, |this, window, cx| {
                    let placeholder =
                        crate::i18n::t(crate::i18n::Key::SettingsSpeechWordPlaceholder, cx);
                    this.words.update(cx, |input, cx| {
                        input.set_placeholder(placeholder, window, cx);
                    });
                    let instructions_placeholder = crate::i18n::t(
                        crate::i18n::Key::SettingsSummariesInstructionsPlaceholder,
                        cx,
                    );
                    this.summary_instructions.update(cx, |input, cx| {
                        input.set_placeholder(instructions_placeholder, window, cx);
                    });
                    for (field, hint) in [
                        (&this.language, Key::SelectLanguageAutomatic),
                        (&this.retention_days, Key::SetupDaysHint),
                    ] {
                        field.update(cx, |input, cx| {
                            input.set_placeholder(i18n::t(hint, cx), window, cx)
                        });
                    }
                    this.speaker_grouping.refresh_locale(window, cx);
                    this.speaker_naming.refresh_locale(window, cx);
                    cx.notify();
                }),
            );
        this
    }

    fn report_setting(
        &mut self,
        control: &'static str,
        notice: SettingNotice,
        cx: &mut Context<Self>,
    ) {
        self.setting_notices.insert(control, notice);
        cx.notify();
    }

    fn setting_notice(&self, control: &'static str, cx: &App) -> Option<Stateful<Div>> {
        let locale = crate::i18n::locale(cx);
        if self.saving.contains(control) {
            return Some(kit::status_line(
                format!("status-{control}"),
                StatusKind::Pending,
                crate::i18n::t_in(locale, crate::i18n::Key::CommonSaving),
                cx,
            ));
        }
        let notice = self.setting_notices.get(control)?;
        if !notice.is_error()
            && matches!(
                control,
                "language"
                    | "consent-reminder"
                    | "browser-calls"
                    | "live-identity"
                    | "reading-size"
                    | "summary-mode"
                    | "speaker-grouping"
                    | "calendar-invitees"
                    | "notif-calendar-lead"
                    | "notif-meeting-started"
                    | "notif-transcript-ready"
                    | "notif-voices-waiting"
                    | "notif-summary-ready"
                    | "notif-actions-due"
                    | "notif-long-recording"
                    | "notif-sound"
                    | "notif-show-title"
            )
        {
            return None;
        }
        Some(kit::status_line(
            format!("status-{control}"),
            if notice.is_error() {
                StatusKind::Failed
            } else {
                StatusKind::Done
            },
            notice.text_in(locale),
            cx,
        ))
    }

    fn begin_save(&mut self, control: &'static str, cx: &mut Context<Self>) -> bool {
        if !self.saving.insert(control) {
            return false;
        }
        self.setting_notices.remove(control);
        cx.notify();
        true
    }

    fn finish_command_save(
        &mut self,
        control: &'static str,
        key: Key,
        result: std::result::Result<(), CliError>,
        cx: &mut Context<Self>,
    ) {
        self.finish_save(control, key, result.map_err(setup::SetupCause::Command), cx);
    }

    fn finish_save_cause(
        &mut self,
        control: &'static str,
        result: std::result::Result<(), setup::SetupCause>,
        cx: &mut Context<Self>,
    ) {
        self.finish_save(control, Key::SettingsSaveFailed, result, cx);
    }

    fn finish_save(
        &mut self,
        control: &'static str,
        key: Key,
        result: std::result::Result<(), setup::SetupCause>,
        cx: &mut Context<Self>,
    ) {
        self.saving.remove(control);
        if let Err(cause) = result {
            self.setting_notices
                .insert(control, SettingNotice::Failure(key, cause));
        }
        cx.notify();
    }

    fn apply_setting(
        &mut self,
        control: &'static str,
        edit: impl FnOnce(&mut Config) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.try_apply_setting(
            control,
            move |config| {
                edit(config);
                Ok(())
            },
            cx,
        );
    }

    fn try_apply_setting(
        &mut self,
        control: &'static str,
        edit: impl FnOnce(&mut Config) -> Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if !self.begin_save(control, cx) {
            return;
        }
        let task = try_update_config_cause(&self.state, edit, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| this.finish_save_cause(control, result, cx));
        })
        .detach();
    }

    /// Settings on `page`, mounted and entered as the main window does it.
    #[cfg(test)]
    pub(crate) fn open_for_test(
        state: Entity<AppState>,
        deps: SetupDeps,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::new_embedded(state, deps, page, window, cx);
        this.on_enter_embedded(Some(page), SettingsPageFollowUp::None, false, window, cx);
        this
    }

    /// The page anchor and the page shown.
    #[cfg(test)]
    pub(crate) fn page_focus_for_test(&self) -> (FocusHandle, SettingsPage) {
        (self.pane_focus.clone(), self.window_page)
    }

    pub(crate) fn current_page(&self) -> SettingsPage {
        self.window_page
    }

    pub(crate) fn pane_focus(&self) -> &FocusHandle {
        &self.pane_focus
    }

    #[cfg(test)]
    pub(crate) fn is_active_for_test(&self) -> bool {
        self.active
    }

    pub(crate) const fn page_for_summary_section(section: SummarySettingsSection) -> SettingsPage {
        match section {
            SummarySettingsSection::Providers
            | SummarySettingsSection::AutomaticSummaries
            | SummarySettingsSection::BulkSummaries => SettingsPage::SummariesAndAi,
            SummarySettingsSection::Templates => SettingsPage::SummaryTemplates,
        }
    }

    /// Focuses the shown page's first control (ACC-07): when the Settings
    /// window opens, and when another window opens it at a page. Moving
    /// through the page list keeps focus in the list.
    pub(crate) fn focus_first_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.land(None, self.pane_focus.clone(), true, window, cx);
    }

    pub(crate) fn has_blocking_guard_or_dialog(&self, window: &mut Window, cx: &mut App) -> bool {
        use gpui::component::WindowExt as _;
        let (has_discard, has_editor_modal, template_saving) = {
            let templates = self.templates.read(cx);
            (
                templates.has_discard_prompt(),
                templates.has_editor_modal(),
                templates.is_saving(),
            )
        };
        let has_dialog = window.root::<gpui::component::Root>().flatten().is_some()
            && window.has_active_dialog(cx);
        self.uninstall.applying()
            || self.instructions_saving
            || template_saving
            || has_discard
            || (has_dialog && !has_editor_modal)
    }

    fn library_switch_committing(&self) -> bool {
        matches!(&self.library_switch, LibrarySwitch::Switching { gate, .. } if gate.is_committing())
    }

    pub(crate) fn library_switch_blocks_leave(&self) -> bool {
        matches!(
            self.library_switch,
            LibrarySwitch::Opening | LibrarySwitch::Cancelling
        ) || self.library_switch_committing()
    }

    pub(crate) fn needs_quit_guard(&self, cx: &App) -> bool {
        self.uninstall.applying()
            || self.instructions_saving
            || self.speaker_grouping_busy()
            || self.library_switch_blocks_leave()
            || self.has_unsaved_edits(cx)
            || self.templates.read(cx).has_discard_prompt()
    }

    pub(crate) fn on_enter_embedded(
        &mut self,
        page: Option<SettingsPage>,
        follow_up: SettingsPageFollowUp,
        focus_content: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active = true;
        let target = page.unwrap_or_else(|| self.current_page());
        // A terminal may have changed the settings; the page reads its own data.
        reload_config(&self.state, cx).detach();
        self.mics.result = None;
        if self.window_page == target {
            self.show_providers(Some(target), cx);
            self.refresh_page_data(target, cx);
            crate::ui_state::remember_settings_page(target, cx);
            cx.notify();
        } else {
            self.set_page(target, window, cx);
        }
        self.apply_page_follow_up(follow_up, focus_content, window, cx);
    }

    pub(crate) fn on_leave_embedded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active = false;
        self.show_providers(None, cx);
        self.reset_page_transient_state(self.window_page, window, cx);
        self.discard_speaker_grouping_failure_and_draft(window, cx);
    }

    /// The provider views follow the app only while `page` shows them.
    fn show_providers(&mut self, page: Option<SettingsPage>, cx: &mut Context<Self>) {
        self.providers.update(cx, |view, cx| {
            view.set_hidden(!matches!(
                page,
                Some(
                    SettingsPage::SummariesAndAi
                        | SettingsPage::SummaryTemplates
                        | SettingsPage::Privacy
                )
            ));
            view.set_default_models_enabled(page == Some(SettingsPage::SummariesAndAi), cx);
        });
        self.search_providers.update(cx, |view, _| {
            view.set_hidden(page != Some(SettingsPage::SpeechModels))
        });
    }

    fn reset_page_transient_state(
        &mut self,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.landing = None;
        match page {
            SettingsPage::SpeechAndVoices => {
                self.flush_or_cancel_speaker_grouping_debounce(cx);
                self.discard_speaker_grouping_failure_and_draft(window, cx);
            }
            SettingsPage::SummariesAndAi => {
                self.providers.update(cx, |view, cx| view.reset_drafts(cx))
            }
            SettingsPage::SpeechModels => self
                .search_providers
                .update(cx, |view, cx| view.reset_drafts(cx)),
            SettingsPage::Calendars => self.integrations.update(cx, |view, cx| view.deactivate(cx)),
            SettingsPage::Dictation => self.stop_recording(cx),
            SettingsPage::Storage => {
                self.retention.invalidate();
                self.disk_use_generation.fetch_add(1, Ordering::Release);
                self.disk_use = None;
                self.largest_meetings_open = false;
            }
            SettingsPage::AiTools => {
                self.agents.update(cx, |view, cx| view.reset_subview(cx));
            }
            _ => {}
        }
    }

    fn ensure_updates_view(&mut self, cx: &mut Context<Self>) -> Entity<UpdateView> {
        if let Some(updates) = &self.updates {
            return updates.clone();
        }
        let updates = UpdateView::shared(&self.state, cx);
        self.updates_observer = Some(cx.observe(&updates, |_, _, cx| cx.notify()));
        self.updates = Some(updates.clone());
        updates
    }

    /// Reads what `page` shows. Opening Settings reads nothing else but the config.
    fn refresh_page_data(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        if shows_models(page) {
            let catalog = self.state.read(cx).model_catalog().read(cx);
            let unread = catalog.list().rows.is_empty() || catalog.error().is_some();
            if unread && !catalog.loading() {
                self.load_models(cx);
            }
        }
        match page {
            SettingsPage::General => {
                self.reload_agent_status(cx);
                self.load_login(cx);
            }
            SettingsPage::Dictation => {
                self.load_mics(cx);
                if let Some(controller) = self.state.read(cx).dictation().cloned() {
                    controller.update(cx, |ctl, cx| {
                        ctl.refresh_permissions(cx);
                        ctl.refresh_recents(cx);
                    });
                }
            }
            SettingsPage::Recording => {
                self.load_mics(cx);
                self.load_meeting_apps(cx);
                self.load_permissions(cx);
            }
            SettingsPage::SpeechAndVoices => self.load_enrollment(cx),
            SettingsPage::SpeechModels => {
                self.search_providers.update(cx, |view, cx| view.reload(cx));
            }
            SettingsPage::Storage => self.measure_disk_use(cx),
            SettingsPage::SummariesAndAi => {
                self.providers.update(cx, |view, cx| view.reload(cx));
                (self.state).update(cx, |state, cx| state.read_summary_receivers(cx));
            }
            SettingsPage::SummaryTemplates => {
                self.providers.update(cx, |view, cx| view.reload(cx));
                (self.state).update(cx, |state, cx| state.ask_summary_receivers(cx));
                self.templates.update(cx, |view, cx| view.load(cx));
            }
            SettingsPage::AiTools => self.agents.update(cx, |view, cx| view.reload(cx)),
            SettingsPage::Calendars => self.integrations.update(cx, |view, cx| {
                view.set_window_target(None, cx);
                view.reload(cx);
            }),
            SettingsPage::Notifications => self.load_notifications_permission(cx),
            SettingsPage::Privacy => {
                self.providers.update(cx, |view, cx| view.reload(cx));
                self.agents.update(cx, |view, cx| view.reload(cx));
                self.integrations.update(cx, |view, cx| view.reload(cx));
                let updates = self.ensure_updates_view(cx);
                updates.update(cx, |view, cx| view.refresh(cx));
            }
            SettingsPage::Updates => {
                let updates = self.ensure_updates_view(cx);
                updates.update(cx, |view, cx| view.refresh(cx));
            }
            SettingsPage::About => {
                self.ensure_daemon_subscriptions(cx);
                self.load_about_facts(cx);
            }
        }
    }

    fn apply_page_follow_up(
        &mut self,
        follow_up: SettingsPageFollowUp,
        focus_content: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match follow_up {
            SettingsPageFollowUp::None => {
                if focus_content {
                    self.focus_first_control(window, cx);
                }
            }
            SettingsPageFollowUp::CalendarProvider(provider) => {
                self.set_calendar_target(&provider, cx);
                if focus_content {
                    self.focus_first_control(window, cx);
                }
            }
            SettingsPageFollowUp::SummarySection(section) => {
                self.focus_summary_section(section, window, cx);
            }
            SettingsPageFollowUp::WordList => {
                self.focus_word_list(window, cx);
            }
            SettingsPageFollowUp::YourVoice => {
                self.focus_your_voice(window, cx);
            }
            SettingsPageFollowUp::Heading(id) => self.focus_heading(id, window, cx),
            SettingsPageFollowUp::CheckUpdates => {
                if focus_content {
                    self.focus_first_control(window, cx);
                }
                self.check_for_updates_from_menu(cx);
            }
        }
    }

    pub(crate) fn request_page(
        &mut self,
        page: SettingsPage,
        focus_content: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.request_page_with_follow_up(
            page,
            focus_content,
            SettingsPageFollowUp::None,
            window,
            cx,
        )
    }

    pub(crate) fn request_page_with_follow_up(
        &mut self,
        page: SettingsPage,
        focus_content: bool,
        follow_up: SettingsPageFollowUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.has_blocking_guard_or_dialog(window, cx) {
            return false;
        }
        if self.window_page == page {
            clear_pending_page(cx);
            if matches!(follow_up, SettingsPageFollowUp::CalendarProvider(_)) {
                self.integrations.update(cx, |view, cx| view.reload(cx));
            }
            self.apply_page_follow_up(follow_up, focus_content, window, cx);
            return true;
        }
        let weak = cx.weak_entity();
        cx.set_global(PendingPageSwitch(Some((
            weak,
            page,
            focus_content,
            follow_up.clone(),
        ))));
        let ready = self.templates.update(cx, |templates, cx| {
            templates.close_editor(window, cx, Some(complete_pending_page))
        }) && self.resolve_exit_draft(window, cx, complete_pending_page);
        if ready {
            clear_pending_page(cx);
            self.set_page(page, window, cx);
            self.apply_page_follow_up(follow_up, focus_content, window, cx);
        }
        ready
    }

    pub(crate) fn set_page(
        &mut self,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.window_page == page {
            return;
        }
        self.reset_page_transient_state(self.window_page, window, cx);
        self.show_providers(Some(page), cx);
        self.refresh_page_data(page, cx);
        self.window_page = page;
        self.page_scroll.set_offset(gpui::point(px(0.), px(0.)));
        crate::ui_state::remember_settings_page(page, cx);
        cx.notify();
    }

    pub(crate) fn focus_your_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.your_voice_focus.clone();
        self.land(Some("settings-your-voice"), focus, true, window, cx);
    }

    pub(crate) fn has_pending_focus_target(&self) -> bool {
        self.landing.is_some()
    }

    #[cfg(test)]
    pub(crate) fn your_voice_focus_for_test(&self) -> gpui::FocusHandle {
        self.your_voice_focus.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_summary_instructions_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.summary_instructions.update(cx, |input, cx| {
            input.set_value(value.to_owned(), window, cx)
        });
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_library_switch_waiting_for_test(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.library_switch = LibrarySwitch::Waiting(path);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_library_switch_deps_for_test(&mut self, factory: LibrarySwitchDepsFactory) {
        self.library_switch_deps = Some(factory);
    }

    #[cfg(test)]
    pub(crate) fn select_library_for_test(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.select_library(path, cx);
    }

    #[cfg(test)]
    pub(crate) fn library_switch_is_idle_for_test(&self) -> bool {
        self.library_switch == LibrarySwitch::Idle
    }

    #[cfg(test)]
    pub(crate) fn calendar_target_for_test(&self, cx: &App) -> Option<String> {
        self.integrations
            .read(cx)
            .window_target_for_test()
            .map(str::to_owned)
    }

    #[cfg(test)]
    pub(crate) fn set_instructions_saving_for_test(
        &mut self,
        saving: bool,
        cx: &mut Context<Self>,
    ) {
        self.instructions_saving = saving;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn has_pending_page_for_test(cx: &App) -> bool {
        cx.try_global::<PendingPageSwitch>()
            .is_some_and(|pending| pending.0.is_some())
    }

    pub(crate) fn focus_summary_section(
        &mut self,
        section: SummarySettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.landing = None;
        if section == SummarySettingsSection::BulkSummaries
            && !self
                .maintenance
                .is_busy(maintenance::Operation::Summarise, cx)
        {
            self.maintenance.include_outdated_summaries = false;
        }
        let (index, item) = summary_section_target(section);
        let focus = self.summary_section_focus[index].clone();
        let scroll = self.page_scroll.clone();
        window.on_next_frame(move |window, cx| {
            scroll.scroll_to_top_of_item(item);
            focus.focus(window, cx);
            window.refresh();
        });
        cx.notify();
    }

    pub(crate) fn focus_word_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.words.read(cx).focus_handle(cx);
        self.land(Some("settings-word-list"), focus, false, window, cx);
    }

    pub(crate) fn check_for_updates_from_menu(&self, cx: &mut Context<Self>) {
        if let Some(updates) = &self.updates {
            updates.update(cx, |updates, cx| updates.check_from_menu(cx));
        }
    }

    pub(crate) fn set_calendar_target(&mut self, provider: &str, cx: &mut Context<Self>) {
        let provider = (!provider.is_empty()).then(|| provider.to_owned());
        self.integrations.update(cx, |view, cx| {
            view.set_target_scroll(self.page_scroll.clone());
            view.set_window_target(provider, cx);
        });
    }

    /// Brings up the standalone setup assistant.
    pub fn open_setup(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let assistant = match crate::ui::setup_window::show(&self.state, &self.deps, cx) {
            Ok(assistant) => assistant,
            Err(error) => {
                tracing::error!(%error, "cannot open the setup assistant");
                self.report_setting(
                    "setup",
                    SettingNotice::Failed(Key::SettingsGeneralSetupOpenFailed),
                    cx,
                );
                return;
            }
        };
        if self.setup.as_ref() == Some(&assistant) {
            return;
        }
        self.retention.invalidate();
        self.setup = Some(assistant);
        cx.notify();
    }

    // ---- General ----

    fn open_setup_step(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        self.open_setup(window, cx);
        if self.setup.is_some() {
            crate::ui::setup_window::request_step(step, cx);
        }
    }

    /// One rule is saved at a time, so that a late answer about one cannot
    /// clear the notice of a newer one.
    fn policy_saving(&self) -> bool {
        let mut results = self.detection_results.values();
        results.any(|(kind, _)| *kind == StatusKind::Pending)
    }

    fn load_meeting_apps(&mut self, cx: &mut Context<Self>) {
        if self.policy_saving() {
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
            let _ = this.update(cx, |this, cx| {
                if this.meeting_apps_generation != generation {
                    return;
                }
                let read = result.map(|v| {
                    this.detection_off = setup::detection_off(&v);
                    let mut apps = setup::parse_meeting_apps(&v);
                    apps.sort_by_key(|app| app.installed == Some(false));
                    apps
                });
                this.meeting_apps_error = setup::show_meeting_apps(&mut this.meeting_apps, read);
                cx.notify();
            });
        })
        .detach();
    }

    fn change_meeting_policy(&mut self, id: String, policy: String, cx: &mut Context<Self>) {
        if self.policy_saving() {
            return;
        }
        self.meeting_apps_generation += 1;
        self.detection_results.insert(
            id.clone(),
            (StatusKind::Pending, SettingNotice::Done(Key::CommonSaving)),
        );
        cx.notify();
        let task = self.state.read(cx).run_cli(
            setup::detect_policy_args(&id, &policy),
            ChildKind::Command,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let message = match result {
                    Ok(v) => {
                        if let Some(Ok(apps)) = &mut this.meeting_apps
                            && let Some(app) = apps.iter_mut().find(|app| app.id == id)
                        {
                            app.policy = Some(policy);
                        }
                        if setup::policy_waits_for_restart(&v) {
                            Some((
                                StatusKind::Attention,
                                SettingNotice::Done(
                                    Key::SettingsRecordingMeetingPolicySavedRestart,
                                ),
                            ))
                        } else {
                            // The agent loads every rule at once.
                            this.detection_results
                                .retain(|_, (kind, _)| *kind != StatusKind::Attention);
                            None
                        }
                    }
                    Err(e) => Some((
                        StatusKind::Failed,
                        SettingNotice::Failure(
                            Key::SettingsRecordingMeetingPolicySaveFailed,
                            setup::SetupCause::Command(e),
                        ),
                    )),
                };
                if let Some(message) = message {
                    this.detection_results.insert(id, message);
                } else {
                    this.detection_results.remove(&id);
                }
                this.load_meeting_apps(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a platform system settings pane, reporting failures under `"system-checks"`.
    pub(super) fn open_system_settings_pane(
        &mut self,
        pane: broscribe_platform::SettingsPane,
        cx: &mut Context<Self>,
    ) {
        use broscribe_platform::SystemSettingsOpener as _;
        let task = cx
            .background_executor()
            .spawn(async move { NativePlatform::system_settings().open(pane) });
        cx.spawn(async move |this, cx| {
            if let Err(e) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.report_setting(
                        "system-checks",
                        SettingNotice::Failure(
                            Key::SettingsRecordingOpenSystemSettingsFailed,
                            setup::SetupCause::core(e),
                        ),
                        cx,
                    )
                });
            }
        })
        .detach();
    }

    fn load_permissions(&mut self, cx: &mut Context<Self>) {
        use broscribe_platform::{SettingsPane, SystemSettingsOpener as _};
        self.permission_generation += 1;
        let generation = self.permission_generation;
        let state = self.state.read(cx);
        let measured = last_audio_check(state.config()).cloned();
        let data = state.paths().data_dir.clone();
        let task = cx.background_executor().spawn(async move {
            let opener = NativePlatform::system_settings();
            let permissions = if opener.supports(SettingsPane::Microphone)
                || opener.supports(SettingsPane::SystemAudio)
            {
                let (call, timeout) = setup::permission_call(None);
                setup::helper_call(&data, call, timeout)
            } else {
                Ok(Value::Null)
            };
            let audio = measured.and_then(|check| {
                let devices = NativePlatform::device_info().devices().ok()?;
                let mic = devices
                    .iter()
                    .find(|device| device.id == check.input_uid)?
                    .name
                    .clone();
                let output = check.output_data_source.or_else(|| {
                    devices
                        .iter()
                        .find(|device| device.id == check.output_uid)
                        .map(|device| device.name.clone())
                })?;
                Some((mic, output))
            });
            let accessibility = opener
                .supports(SettingsPane::Accessibility)
                .then(|| NativePlatform::app_ui_reader().is_trusted());
            (
                permissions,
                audio,
                opener.notifications_permission(),
                accessibility,
            )
        });
        cx.spawn(async move |this, cx| {
            let (permissions, audio, notifications, accessibility) = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.window_page == SettingsPage::Recording
                    && this.permission_generation == generation
                    && (this.permissions.as_ref() != Some(&permissions)
                        || this.audio_check_names != audio
                        || this.notifications_permission != notifications
                        || this.accessibility_trusted != accessibility)
                {
                    this.permissions = Some(permissions);
                    this.audio_check_names = audio;
                    this.notifications_permission = notifications;
                    this.accessibility_trusted = accessibility;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn load_notifications_permission(&mut self, cx: &mut Context<Self>) {
        use broscribe_platform::SystemSettingsOpener as _;
        self.permission_generation += 1;
        let generation = self.permission_generation;
        let task = cx
            .background_executor()
            .spawn(async move { NativePlatform::system_settings().notifications_permission() });
        cx.spawn(async move |this, cx| {
            let notifications = task.await;
            let _ = this.update(cx, |this, cx| {
                if matches!(
                    this.window_page,
                    SettingsPage::Recording | SettingsPage::Notifications
                ) && this.permission_generation == generation
                    && this.notifications_permission != notifications
                {
                    this.notifications_permission = notifications;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn ensure_daemon_subscriptions(&mut self, cx: &mut Context<Self>) {
        let daemon = self.state.read(cx).daemon().cloned();
        let next_id = daemon.as_ref().map(Entity::entity_id);
        if self.daemon_entity_id == next_id {
            return;
        }
        self.daemon_entity_id = next_id;
        self.daemon_subscriptions.clear();
        if let Some(daemon) = daemon {
            self.daemon_subscriptions
                .push(cx.observe(&daemon, |this, _, cx| {
                    this.maybe_switch_library(cx);
                    if this.active && this.window_page == SettingsPage::About {
                        cx.notify();
                    }
                }));
            self.daemon_subscriptions.push(cx.subscribe(
                &daemon,
                |view, _, event: &crate::daemon::DaemonEvent, cx| {
                    if matches!(
                        event,
                        crate::daemon::DaemonEvent::Received(broscribe_ipc::Event::State(_))
                    ) {
                        view.maybe_switch_library(cx);
                    }
                },
            ));
        }
    }

    pub(super) fn load_about_facts(&mut self, cx: &mut Context<Self>) {
        self.about_generation += 1;
        let generation = self.about_generation;
        if matches!(&self.about_facts, Some(Err(_))) {
            self.about_facts = None;
            cx.notify();
        }
        let reader = Arc::clone(&self.about_reader);
        let task = cx.background_executor().spawn(async move { reader.read() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.about_generation == generation {
                    this.about_facts = Some(result);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub(crate) fn set_about_reader_for_test(
        &mut self,
        reader: Arc<dyn PlatformAboutReader>,
        cx: &mut Context<Self>,
    ) {
        self.about_reader = reader;
        self.about_facts = None;
        if self.window_page == SettingsPage::About {
            self.load_about_facts(cx);
        } else {
            cx.notify();
        }
    }

    fn save_words(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.words.read(cx).value().to_string();
        // A pasted list separates its words in any of these ways, and the
        // config takes no control character inside one.
        let words: Vec<String> = text
            .split(|c: char| matches!(c, ',' | ';' | '\u{2028}' | '\u{2029}') || c.is_control())
            .map(str::trim)
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect();
        if words.is_empty() {
            let notice = SettingNotice::Failed(Key::SettingsSpeechWordEmpty);
            self.report_setting("word-list", notice, cx);
            return;
        }
        if !self.begin_save("word-list", cx) {
            return;
        }
        let task = add_words(&self.state, words, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving.remove("word-list");
                this.setting_notices.remove("word-list");
                match result {
                    Ok(added) => {
                        if this.words.read(cx).value().as_ref() == text {
                            this.words
                                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                        }
                        this.setting_notices
                            .insert("word-list", SettingNotice::WordsAdded(added as u64));
                    }
                    Err(cause) => {
                        this.setting_notices.insert(
                            "word-list",
                            SettingNotice::Failure(Key::SettingsSpeechWordSaveFailed, cause),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.language.read(cx).value().trim().to_owned();
        if text == self.seen_language || self.saving.contains("language") {
            return;
        }
        if !text.is_empty() && !valid_recording_language_tag(&text) {
            self.report_setting(
                "language",
                SettingNotice::Failed(Key::SettingsModelsLanguageTag),
                cx,
            );
            return;
        }
        if !self.begin_save("language", cx) {
            return;
        }
        let value = (!text.is_empty()).then_some(text.clone());
        let task = update_config(&self.state, move |c| c.default_language = value, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if result.is_err() && this.language.read(cx).value().trim() == text {
                    let saved = this.seen_language.clone();
                    this.language
                        .update(cx, |input, cx| input.set_value(saved, window, cx));
                }
                this.finish_save_cause("language", result, cx);
            });
        })
        .detach();
    }

    fn choose_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(i18n::t(Key::SettingsLibraryUse, cx).into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            if let Some(path) = paths.into_iter().next() {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.confirm_library(path, window, cx)
                });
            }
        })
        .detach();
    }

    fn confirm_library(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.state.read(cx).library().root();
        if current == path || self.state.read(cx).paths().library_from_env.is_some() {
            return;
        }
        let label = folder_name(&path);
        let current = current.display().to_string();
        let settings = cx.weak_entity();
        kit::confirm_dialog(
            self.library_change_focus.clone(),
            window,
            cx,
            move |cx| {
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line(
                        "library-switch-title",
                        i18n::fmt(Key::SettingsLibraryTitle, &[("label", &label)], cx),
                    ),
                    "library-switch-dialog",
                    "library-switch-actions",
                    "library-switch-cancel",
                    kit::confirm_line(
                        "library-switch-confirm",
                        i18n::t(Key::SettingsLibraryConfirm, cx),
                    ),
                );
                spec.primary_action = true;
                spec.irreversible = false;
                spec.changes = vec![kit::confirm_line(
                    "library-switch-change",
                    i18n::t(Key::SettingsLibraryChanges, cx),
                )];
                spec.stays = vec![kit::confirm_line(
                    "library-switch-stays",
                    i18n::fmt(Key::SettingsLibraryStays, &[("folder", &current)], cx),
                )];
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = settings.update(cx, |this, cx| this.select_library(path.clone(), cx));
                true
            },
        );
    }

    /// Shows `route` in the main window once Settings may close.
    fn leave_to(
        &mut self,
        route: crate::state::Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::ui::settings_window::leave_to_route(route.clone(), window, cx) {
            self.state.update(cx, |state, cx| {
                state.navigate(route, cx);
                cx.emit(crate::state::AppEvent::OpenMainWindow);
            });
        }
    }

    fn measure_disk_use(&mut self, cx: &mut Context<Self>) {
        let generation = self.disk_use_generation.fetch_add(1, Ordering::Release) + 1;
        let current_generation = Arc::clone(&self.disk_use_generation);
        self.disk_use = None;
        let state = self.state.read(cx);
        let root = state.library().root().to_owned();
        let models_root = state
            .paths()
            .data_dir
            .join(broscribe_core::paths::MODELS_DIR);
        let system = self.deps.system.clone();
        let task = cx.background_executor().spawn(async move {
            measure_disk_use_snapshot(
                &root,
                &models_root,
                system.as_ref(),
                generation,
                &current_generation,
            )
        });
        cx.spawn(async move |this, cx| {
            let Some(measured) = task.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.disk_use_generation.load(Ordering::Acquire) == generation {
                    this.disk_use = Some(measured);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Validates the chosen library folder, waits until local activity and
    /// drafts are idle, then coordinates switch admission, config commit and
    /// agent restart before relaunching the app. Nothing is moved between
    /// libraries.
    fn select_library(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.library_switch != LibrarySwitch::Idle {
            return;
        }
        if self.state.read(cx).library().root() == path {
            self.report_setting(
                "library",
                SettingNotice::Done(Key::SettingsLibraryAlreadyOpen),
                cx,
            );
            return;
        }
        if self.has_unsaved_edits(cx)
            || self.speaker_grouping_has_unresolved_failure()
            || other_window_drafts(cx)
        {
            self.report_setting(
                "library",
                SettingNotice::Failed(Key::FeedbackSettingsExitDrafts),
                cx,
            );
            return;
        }
        self.library_switch = LibrarySwitch::Opening;
        self.setting_notices.remove("library");
        cx.notify();
        let paths = self.state.read(cx).paths().clone();
        let target = path.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                validate_chosen_library(&target)?;
                let saved = Config::load(&paths.data_dir)?;
                let old_library = std::path::absolute(
                    paths.library(None, saved.library.as_deref()),
                )
                .map_err(|e| broscribe_core::Error::io("resolving the current library", e))?;
                Ok::<_, broscribe_core::Error>((saved.library, old_library))
            });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok((previous, old_library)) => {
                    this.library_chosen(previous, old_library, path, cx);
                }
                Err(e) => {
                    this.library_switch = LibrarySwitch::Idle;
                    tracing::warn!(code = e.code(), "opening the chosen library");
                    this.report_setting("library", SettingNotice::library_open_failure(e), cx)
                }
            })
            .ok();
        })
        .detach();
    }

    /// The chosen library is validated (`path`): any pending retention check
    /// taken on the open library no longer applies, and once local work is
    /// idle the switch coordinates with BroScribe Agent, commits the config
    /// and restarts the app.
    fn library_chosen(
        &mut self,
        expected_saved: Option<PathBuf>,
        old_library: PathBuf,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.library_before_switch = expected_saved;
        self.library_switch_old = Some(old_library);
        self.retention.invalidate();
        self.library_switch = LibrarySwitch::Waiting(path);
        self.maybe_switch_library(cx);
        cx.notify();
    }

    fn library_switch_local_busy(&self, cx: &App) -> bool {
        self.has_unsaved_edits(cx)
            || self.speaker_grouping_has_unresolved_failure()
            || other_window_drafts(cx)
            || library_activity_busy(self.state.read(cx), self.imports.read(cx), cx)
    }

    fn start_library_switch_watcher(&mut self, cx: &mut Context<Self>) {
        self.library_switch_watch_generation = self.library_switch_watch_generation.wrapping_add(1);
        let generation = self.library_switch_watch_generation;
        self.library_switch_watch = Some(cx.spawn(async move |this, cx| {
            let mut saw_pre_commit = false;
            let mut notify_commit = false;
            loop {
                let (interval, committing_now) = this
                    .read_with(cx, |this, cx| match &this.library_switch {
                        LibrarySwitch::Switching { gate, .. } if !gate.is_committing() => {
                            (Some(std::time::Duration::from_millis(100)), false)
                        }
                        LibrarySwitch::Switching { gate, .. } if gate.is_committing() => {
                            (None, saw_pre_commit)
                        }
                        LibrarySwitch::Restarting(_) => {
                            (Some(std::time::Duration::from_millis(200)), false)
                        }
                        LibrarySwitch::Waiting(_) if this.library_switch_retry_waiting => {
                            (Some(std::time::Duration::from_secs(2)), false)
                        }
                        LibrarySwitch::Waiting(_) if other_window_drafts(cx) => {
                            (Some(std::time::Duration::from_millis(200)), false)
                        }
                        _ => (None, false),
                    })
                    .unwrap_or((None, false));
                if committing_now {
                    notify_commit = true;
                    break;
                }
                let Some(interval) = interval else {
                    break;
                };
                if interval == std::time::Duration::from_millis(100) {
                    saw_pre_commit = true;
                }
                cx.background_executor().timer(interval).await;
                if this
                    .update(cx, |this, cx| this.maybe_switch_library(cx))
                    .is_err()
                {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.library_switch_watch_generation == generation {
                    this.library_switch_watch = None;
                }
                if notify_commit {
                    cx.notify();
                }
            });
        }));
    }

    fn maybe_switch_library(&mut self, cx: &mut Context<Self>) {
        match &self.library_switch {
            LibrarySwitch::Switching { gate, .. } => {
                if !gate.is_committing()
                    && (self.library_switch_quit_prompt || self.library_switch_local_busy(cx))
                {
                    let _ = gate.try_withdraw();
                }
                return;
            }
            LibrarySwitch::Restarting(_) => {
                if !self.library_switch_local_busy(cx) {
                    self.library_switch = LibrarySwitch::Idle;
                    self.library_switch_watch = None;
                    tracing::info!("restarting on the newly selected library");
                    cx.restart();
                }
                return;
            }
            LibrarySwitch::Waiting(_) => {}
            _ => return,
        }
        if self.library_switch_quit_prompt || self.library_switch_local_busy(cx) {
            if other_window_drafts(cx) && self.library_switch_watch.is_none() {
                self.start_library_switch_watcher(cx);
            }
            return;
        }
        let LibrarySwitch::Waiting(path) = &self.library_switch else {
            return;
        };
        let target = path.clone();
        let gate = broscribe_platform_native::library_switch::SwitchPhaseGate::new();
        self.library_switch_retry_waiting = false;
        self.library_switch = LibrarySwitch::Switching {
            path: target.clone(),
            gate: gate.clone(),
        };
        self.start_library_switch_watcher(cx);
        cx.notify();

        let state = self.state.read(cx);
        let data_dir = state.paths().data_dir.clone();
        let old_library = self
            .library_switch_old
            .clone()
            .unwrap_or_else(|| state.library().root().to_path_buf());
        let expected_saved = if self.library_switch_old.is_some() {
            self.library_before_switch.clone()
        } else {
            state.config().library.clone()
        };
        #[cfg(test)]
        let test_deps = self.library_switch_deps.clone();
        let target_for_finish = target.clone();
        let admission = state.cli().admission();
        // Synchronous pre-commit readiness handshake on the UI thread (run
        // before taking the config lock) so unobserved window-local drafts
        // (Meeting Notes, People) cannot slip between poll ticks, and commit
        // entry is claimed atomically in the exact same foreground turn.
        let (ready_req_tx, ready_req_rx) =
            futures::channel::oneshot::channel::<std::sync::mpsc::SyncSender<bool>>();
        let ready_gate = gate.clone();
        let ready_guard = cx.spawn(async move |this, cx| {
            let Ok(reply_tx) = ready_req_rx.await else {
                return;
            };
            let ready = this
                .update(cx, |this, cx| {
                    let can_commit = matches!(this.library_switch, LibrarySwitch::Switching { .. })
                        && !this.library_switch_quit_prompt
                        && !this.library_switch_local_busy(cx);
                    if can_commit && ready_gate.try_enter_commit() {
                        cx.notify();
                        true
                    } else {
                        let _ = ready_gate.try_withdraw();
                        false
                    }
                })
                .unwrap_or(false);
            let _ = reply_tx.send(ready);
        });
        let ready_req_tx = std::sync::Mutex::new(Some(ready_req_tx));
        let confirm_ready: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            let Some(req_tx) = ready_req_tx.lock().unwrap().take() else {
                return false;
            };
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            if req_tx.send(reply_tx).is_err() {
                return false;
            }
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or(false)
        });
        let (tx, rx) = futures::channel::oneshot::channel();
        let spawn_err = std::thread::Builder::new()
            .name("library-switch".into())
            .spawn(move || {
                let _admission = admission;
                let outcome = (|| {
                    use broscribe_platform_native::library_switch::{
                        SwitchDeps, SwitchRequest, switch_library,
                    };

                    let deps = {
                        #[cfg(test)]
                        if let Some(factory) = test_deps {
                            factory()
                        } else {
                            OwnedSwitchDeps::native()?
                        }
                        #[cfg(not(test))]
                        {
                            OwnedSwitchDeps::native()?
                        }
                    };

                    switch_library(
                        SwitchRequest {
                            data_dir: &data_dir,
                            old_library: &old_library,
                            expected_saved_library: expected_saved.as_deref(),
                            target: &target,
                            timeout: deps.timeout,
                            coordinate_app: None,
                            phase_gate: Some(gate),
                            confirm_ready_before_commit: Some(confirm_ready),
                        },
                        SwitchDeps {
                            autostart: deps.autostart.as_ref(),
                            agent_instance: deps.agent_instance.as_ref(),
                            process: deps.process.as_ref(),
                        },
                        &mut || Ok(()),
                        &mut |p| {
                            let resolved = std::path::absolute(p)
                                .map_err(|e| broscribe_core::Error::io_at(p, e))?;
                            open_chosen_library(&resolved)
                        },
                    )
                })();
                let _ = tx.send(outcome);
            })
            .err();
        cx.spawn(async move |this, cx| {
            let _ready_guard = ready_guard;
            let result = if let Some(err) = spawn_err {
                Err(
                    broscribe_platform_native::library_switch::SwitchError::refused(
                        broscribe_core::Error::io("starting the library switch worker", err),
                    ),
                )
            } else {
                let Ok(result) = rx.await else {
                    return;
                };
                result
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok(outcome) => {
                    this.state
                        .update(cx, |s, cx| s.apply_saved_config(outcome.config, cx));
                    this.retention.invalidate();
                    this.library_switch_old = None;
                    this.library_switch_retry_waiting = false;
                    this.library_switch_watch = None;
                    if !this.library_switch_local_busy(cx) {
                        this.library_switch = LibrarySwitch::Idle;
                        tracing::info!("restarting on the newly selected library");
                        cx.restart();
                    } else {
                        this.library_switch = LibrarySwitch::Restarting(target_for_finish);
                        this.start_library_switch_watcher(cx);
                        cx.notify();
                    }
                }
                Err(err) => {
                    use broscribe_platform_native::library_switch::SwitchErrorKind;

                    this.library_switch_watch = None;
                    match err.kind {
                        SwitchErrorKind::Cancelled
                        | SwitchErrorKind::Withdrawn
                        | SwitchErrorKind::RetryableBusy
                            if this.library_switch == LibrarySwitch::Cancelling =>
                        {
                            reload_config(&this.state, cx).detach();
                            this.retention.invalidate();
                            this.library_switch_retry_waiting = false;
                            this.library_switch = LibrarySwitch::Idle;
                            this.library_switch_old = None;
                            this.report_setting(
                                "library",
                                SettingNotice::Done(Key::SettingsLibraryCanceled),
                                cx,
                            );
                        }
                        SwitchErrorKind::RetryableBusy => {
                            this.library_switch_retry_waiting = true;
                            this.library_switch = LibrarySwitch::Waiting(target_for_finish);
                            this.start_library_switch_watcher(cx);
                            cx.notify();
                        }
                        SwitchErrorKind::Withdrawn => {
                            this.library_switch_retry_waiting = false;
                            this.library_switch = LibrarySwitch::Waiting(target_for_finish);
                            this.maybe_switch_library(cx);
                            cx.notify();
                        }
                        SwitchErrorKind::Cancelled => {
                            reload_config(&this.state, cx).detach();
                            this.retention.invalidate();
                            this.library_switch_retry_waiting = false;
                            this.library_switch = LibrarySwitch::Idle;
                            this.library_switch_old = None;
                            this.report_setting(
                                "library",
                                SettingNotice::Done(Key::SettingsLibraryCanceled),
                                cx,
                            );
                        }
                        SwitchErrorKind::PartialAfterCommit => {
                            reload_config(&this.state, cx).detach();
                            this.retention.invalidate();
                            this.library_switch_retry_waiting = false;
                            this.library_switch = LibrarySwitch::Idle;
                            this.library_switch_old = None;
                            tracing::warn!(
                                code = err.error.code(),
                                "library saved, but BroScribe Agent did not finish switching"
                            );
                            this.report_setting(
                                "library",
                                SettingNotice::Failure(
                                    Key::FeedbackSettingsLibrarySwitchPartial,
                                    setup::SetupCause::core(err.error),
                                ),
                                cx,
                            );
                        }
                        SwitchErrorKind::Refused => {
                            reload_config(&this.state, cx).detach();
                            this.retention.invalidate();
                            this.library_switch_retry_waiting = false;
                            this.library_switch = LibrarySwitch::Idle;
                            this.library_switch_old = None;
                            tracing::warn!(code = err.error.code(), "switching the library");
                            this.report_setting(
                                "library",
                                SettingNotice::library_switch_failure(err.error),
                                cx,
                            );
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn hold_library_switch_for_quit(&mut self) -> bool {
        match &self.library_switch {
            LibrarySwitch::Waiting(_) => {
                self.library_switch_quit_prompt = true;
                true
            }
            LibrarySwitch::Switching { gate, .. } if gate.try_withdraw() => {
                self.library_switch_quit_prompt = true;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn resume_library_switch(&mut self, cx: &mut Context<Self>) {
        self.library_switch_quit_prompt = false;
        self.maybe_switch_library(cx);
    }

    pub(crate) fn cancel_library_switch(&mut self, cx: &mut Context<Self>) {
        match &self.library_switch {
            LibrarySwitch::Waiting(_) => {
                self.library_switch_quit_prompt = false;
                self.library_switch_retry_waiting = false;
                self.library_switch_watch = None;
                self.library_switch = LibrarySwitch::Idle;
                self.library_switch_old = None;
                self.retention.invalidate();
                self.report_setting(
                    "library",
                    SettingNotice::Done(Key::SettingsLibraryCanceled),
                    cx,
                );
            }
            LibrarySwitch::Switching { gate, .. } => {
                if gate.try_cancel() {
                    self.library_switch_quit_prompt = false;
                    self.library_switch_retry_waiting = false;
                    self.library_switch_watch = None;
                    self.library_switch = LibrarySwitch::Cancelling;
                }
                cx.notify();
            }
            _ => {}
        }
    }

    /// Reads the open-at-login setting with `app open-at-login status`.
    fn load_login(&mut self, cx: &mut Context<Self>) {
        if self.login.running {
            return;
        }
        self.login.generation += 1;
        let generation = self.login.generation;
        let task = self.state.read(cx).run_cli(
            args(["app", "open-at-login", "status"]),
            ChildKind::Command,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.login.generation != generation {
                    return;
                }
                this.login.apply(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// `app open-at-login on|off`; one at a time, nothing when already set.
    fn set_open_at_login(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.login.running || self.login.value == Some(on) {
            return;
        }
        self.login.running = true;
        self.login.generation += 1;
        cx.notify();
        let task = self.state.read(cx).run_cli(
            args(["app", "open-at-login", if on { "on" } else { "off" }]),
            ChildKind::Command,
            cx,
        );
        let state = self.state.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            // The child saved `[app] open_at_login`.
            cx.update(|cx| reload_config(&state, cx)).await;
            this.update(cx, |this, cx| {
                this.login.running = false;
                this.login.apply(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Lists the input devices with `audio devices`.
    fn load_mics(&mut self, cx: &mut Context<Self>) {
        self.mics.generation += 1;
        let generation = self.mics.generation;
        self.mics.loading = true;
        self.mics.error = None;
        cx.notify();
        let task = self
            .state
            .read(cx)
            .run_cli(args(["audio", "devices"]), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.mics.generation != generation {
                    return;
                }
                this.mics.loading = false;
                match result {
                    Ok(v) => {
                        this.mics.devices = Some(parse_input_devices(&v));
                        this.mics.error = None;
                    }
                    Err(e) => {
                        this.mics.devices = None;
                        this.mics.error = Some(e);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Pins `target` with `audio pin`, or goes back to the system default
    /// with `audio pin --clear` (`None`). The options stay disabled until the
    /// changed config is loaded, so the highlighted option is never stale.
    fn pin_mic(&mut self, target: Option<String>, cx: &mut Context<Self>) {
        if self.mics.pinning {
            return;
        }
        self.mics.pinning = true;
        self.mics.result = None;
        cx.notify();
        let name = target.as_ref().map(|id| {
            self.mics
                .devices
                .iter()
                .flatten()
                .find(|d| &d.id == id)
                .map_or_else(|| id.clone(), |d| d.name.clone())
        });
        let task =
            self.state
                .read(cx)
                .run_cli(pin_mic_args(target.as_deref()), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let Ok(reload) = this.update(cx, |this, cx| {
                this.mics.result = Some(match (result, name) {
                    (Ok(_), Some(name)) => MicResult::Pinned(name),
                    (Ok(_), None) => MicResult::DefaultSaved,
                    (Err(e), _) => MicResult::Failed(e),
                });
                this.load_mics(cx);
                reload_config(&this.state, cx)
            }) else {
                return;
            };
            reload.await;
            this.update(cx, |this, cx| {
                this.mics.pinning = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- Storage ----

    fn set_handling(&mut self, handling: Handling, cx: &mut Context<Self>) {
        self.apply_setting("import-handling", move |c| c.import_handling = handling, cx);
    }

    fn set_retention(
        &mut self,
        retention: Retention,
        trigger: RetentionTrigger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.setting_notices.remove("retention");
        if self.library_switch != LibrarySwitch::Idle
            && retention.may_delete_more_than(self.state.read(cx).config().retention)
        {
            self.retention.invalidate();
            self.retention
                .fail(RetentionStatus::OtherLibrary(OtherLibrary::SwitchPending));
            cx.notify();
            return;
        }
        let state = self.state.clone();
        request_retention_change(
            self,
            state,
            |this| &mut this.retention,
            retention,
            trigger,
            |this, cx| {
                this.setting_notices.remove("retention");
                // A number typed since keeps its own error.
                if this.retention.days_to_save(cx).is_none() {
                    this.setting_notices.remove("retention-days");
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn save_retention_days(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.setting_notices.remove("retention-days").is_some() {
            cx.notify();
        }
        let Some(text) = self.retention.days_to_save(cx) else {
            return;
        };
        match parse_retention_days(&text) {
            Some(days) => self.set_retention(
                Retention::DeleteAfterDays { days },
                RetentionTrigger::DaysSave,
                window,
                cx,
            ),
            _ => self.report_setting(
                "retention-days",
                SettingNotice::Failed(Key::SettingsStorageRetentionDaysInvalid),
                cx,
            ),
        }
    }

    fn instructions_dirty(&self, cx: &App) -> bool {
        self.summary_instructions.read(cx).value().trim() != self.seen_instructions
    }

    pub(crate) fn has_unsaved_edits(&self, cx: &App) -> bool {
        self.instructions_saving
            || self.instructions_dirty(cx)
            || self.templates.read(cx).has_unsaved_edits(cx)
            || self.speaker_grouping_busy()
    }

    fn revert_instructions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.summary_instructions.update(cx, |input, cx| {
            input.set_value(self.seen_instructions.clone(), window, cx)
        });
        self.instructions_notice = None;
        cx.notify();
    }

    pub(crate) fn prepare_to_leave(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_resolved: SettingsExit,
    ) -> bool {
        if self.library_switch_blocks_leave() || self.has_blocking_guard_or_dialog(window, cx) {
            return false;
        }
        clear_pending_page(cx);
        self.templates.update(cx, |templates, cx| {
            templates.close_editor(window, cx, Some(on_resolved))
        }) && self.resolve_exit_draft(window, cx, on_resolved)
    }

    pub(crate) fn prepare_to_quit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_resolved: SettingsExit,
    ) -> bool {
        self.prepare_to_leave(window, cx, on_resolved)
    }

    /// Keep Settings available while it owns a confirmed library switch or draft.
    pub(crate) fn should_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_resolved: SettingsExit,
    ) -> bool {
        if self.library_switch != LibrarySwitch::Idle
            || self.has_blocking_guard_or_dialog(window, cx)
        {
            return false;
        }
        clear_pending_page(cx);
        self.templates.update(cx, |templates, cx| {
            templates.close_editor(window, cx, Some(on_resolved))
        }) && self.resolve_exit_draft(window, cx, on_resolved)
    }

    fn resolve_exit_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_resolved: SettingsExit,
    ) -> bool {
        use gpui::component::WindowExt as _;
        if self.uninstall.applying() || self.instructions_saving {
            return false;
        }
        self.flush_or_cancel_speaker_grouping_debounce(cx);
        if !self.instructions_dirty(cx) {
            return self.defer_exit_if_speaker_grouping_saving(window, cx, on_resolved);
        }
        if window.has_active_dialog(cx) {
            return false;
        }
        let view = cx.weak_entity();
        let focus_cancel = Cell::new(true);
        let cancel_focus = cx.focus_handle();
        let invalid = broscribe_core::config::validate_instructions(
            self.summary_instructions.read(cx).value().as_ref(),
        )
        .is_err();
        window.open_alert_dialog(cx, move |alert, window, cx| {
            let locale = i18n::locale(cx);
            // BroScribe's dialogs stand on the popover ground, not the desk.
            let alert = alert.bg(cx.theme().popover);
            let discard = view.clone();
            let save = view.clone();
            if focus_cancel.replace(false) {
                cancel_focus.focus(window, cx);
            }
            alert
                .title(kit::dialog_heading(
                    "summary-instructions-save-title",
                    crate::i18n::t_in(locale, crate::i18n::Key::SettingsSummariesDraftDialogTitle),
                ))
                .width(window.rem_size() * 27.5)
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .on_ok(|_, _, _| false)
                .on_cancel(|_, _, cx| {
                    clear_pending_transitions(cx);
                    true
                })
                .footer(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .gap(kit::CONTROL_GAP)
                        .child(
                            Button::new("summary-close-discard")
                                .label(crate::i18n::t_in(
                                    locale,
                                    crate::i18n::Key::SettingsSummariesDraftDontSave,
                                ))
                                .ghost()
                                .on_click(move |_, window, cx| {
                                    let can_exit = discard
                                        .update(cx, |this, cx| {
                                            this.revert_instructions(window, cx);
                                            this.defer_exit_if_speaker_grouping_saving(
                                                window,
                                                cx,
                                                on_resolved,
                                            )
                                        })
                                        .unwrap_or(true);
                                    window.close_dialog(cx);
                                    if can_exit {
                                        on_resolved(window, cx);
                                    }
                                }),
                        )
                        .child(kit::confirm_actions(
                            Button::new("summary-close-cancel")
                                .label(crate::i18n::t_in(locale, crate::i18n::Key::CommonCancel))
                                .outline()
                                .track_focus(&cancel_focus)
                                .on_click(|_, window, cx| {
                                    clear_pending_transitions(cx);
                                    window.close_dialog(cx);
                                }),
                            Button::new("summary-close-save")
                                .label(crate::i18n::t_in(
                                    locale,
                                    crate::i18n::Key::SettingsSummariesDraftSave,
                                ))
                                .map(|button| kit::primary(button, invalid, cx))
                                .disabled(invalid)
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = save.update(cx, |this, cx| {
                                        this.exit_on_summary_save =
                                            Some((window.window_handle(), on_resolved));
                                        this.save_summary_instructions(cx);
                                    });
                                }),
                            cx,
                        )),
                )
        });
        false
    }

    /// Saves the Summaries instructions (blank clears them); the text goes
    /// on stdin.
    pub fn save_summary_instructions(&mut self, cx: &mut Context<Self>) {
        if self.instructions_saving {
            return;
        }
        let text = self.summary_instructions.read(cx).value().to_string();
        if broscribe_core::config::validate_instructions(&text).is_err() {
            if self.exit_on_summary_save.take().is_some() {
                clear_pending_transitions(cx);
            }
            return;
        }
        let (command, stdin) = save_instructions_command(&text);
        let task = {
            let state = self.state.read(cx);
            match stdin {
                Some(stdin) => state.cli().run_with_stdin(
                    command,
                    ChildKind::Command,
                    stdin,
                    cx.background_executor(),
                ),
                None => state.run_cli(command, ChildKind::Command, cx),
            }
        };
        self.instructions_saving = true;
        self.instructions_notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let reload = this
                .update(cx, |this, cx| {
                    this.instructions_saving = false;
                    if result.is_ok() {
                        this.seen_instructions = text.trim().to_owned();
                    }
                    let had_exit = this.exit_on_summary_save.is_some();
                    let exit = this.exit_on_summary_save.take().filter(|_| result.is_ok());
                    if result.is_err() && had_exit {
                        clear_pending_transitions(cx);
                    }
                    this.instructions_notice = Some(match &result {
                        Ok(_) if text.trim().is_empty() => {
                            Ok(Key::SettingsSummariesInstructionsCleared)
                        }
                        Ok(_) => Ok(Key::SettingsSummariesInstructionsSaved),
                        Err(error) => Err(error.clone()),
                    });
                    cx.notify();
                    result
                        .is_ok()
                        .then(|| (reload_config(&this.state, cx), exit))
                })
                .ok()
                .flatten();
            if let Some((reload, exit)) = reload {
                reload.await;
                if let Some((handle, on_resolved)) = exit {
                    let _ = cx.update_window(handle, |_, window, cx| {
                        let can_exit = this
                            .update(cx, |this, cx| {
                                this.defer_exit_if_speaker_grouping_saving(window, cx, on_resolved)
                            })
                            .unwrap_or(true);
                        if can_exit {
                            on_resolved(window, cx);
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn set_theme_choice(&mut self, choice: ThemeChoice, cx: &mut Context<Self>) {
        self.apply_setting("theme", move |c| c.appearance.theme = choice, cx);
    }

    fn set_reading_size(&mut self, size: ReadingSize, cx: &mut Context<Self>) {
        self.apply_setting(
            "reading-size",
            move |c| c.appearance.reading_size = size,
            cx,
        );
    }

    fn set_speaker_activity(
        &mut self,
        mode: broscribe_core::config::UiSpeakerNaming,
        cx: &mut Context<Self>,
    ) {
        self.apply_setting(
            "speaker-activity",
            move |c| c.readers.speaker_activity = Some(mode),
            cx,
        );
    }

    fn set_auto_enrich(&mut self, value: AutoEnrich, cx: &mut Context<Self>) {
        self.apply_setting("summary-mode", move |c| c.auto_enrich = value, cx);
    }

    /// Off always works. On is the command line's to decide: it resolves the
    /// providers again and saves only for the ones this page named, by the
    /// confirmation `shown`, when it was drawn.
    fn set_auto_enrich_recorded(&mut self, on: bool, shown: &str, cx: &mut Context<Self>) {
        if !on {
            self.apply_setting("summary-recorded", |c| c.approve_recorded(None), cx);
            return;
        }
        if !self.begin_save("summary-recorded", cx) {
            return;
        }
        let command = args([
            "settings",
            "automatic-summaries",
            "--recorded",
            "on",
            "--expect-providers",
            shown,
        ]);
        let task = (self.state.read(cx)).run_cli(command, ChildKind::Command, cx);
        let state = self.state.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            cx.update(|cx| reload_config(&state, cx)).await;
            let _ = this.update(cx, |this, cx| {
                if result.is_err() {
                    (this.state).update(cx, |state, cx| state.read_summary_receivers(cx));
                }
                let result = result.map(|_| ()).map_err(setup::SetupCause::Command);
                this.finish_save_cause("summary-recorded", result, cx);
            });
        })
        .detach();
    }

    // ---- Models ----

    fn model_actions_busy(&self, cx: &App) -> bool {
        self.state.read(cx).model_catalog().read(cx).is_busy(cx)
    }

    /// Downloads what the active speech profile lacks. The app's shared
    /// runner does it, so it goes on when every window closes. Licences
    /// nobody checked are accepted together, before anything starts.
    pub(super) fn start_batch_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model_actions_busy(cx) {
            return;
        }
        let state = self.state.clone();
        let system = self.deps.system.clone();
        // What the question is about, and the name and licence it shows of
        // each model.
        let (asked, unverified): (_, Vec<(Option<String>, String)>) = {
            let app = state.read(cx);
            let catalog = app.model_catalog().read(cx);
            let mut rows = required_profile_models(catalog.list()).unwrap_or_default();
            rows.retain(|row| !row.installed());
            // Nothing to ask about a set that can't be downloaded.
            if rows.iter().any(|row| !row.platform_supported) {
                rows.clear();
            }
            let asked = setup::AskedModels::new(&app.config().profile, &rows);
            rows.retain(|row| !row.license_verified);
            let shown = rows.into_iter().map(|row| {
                let name = catalog.list().registry_name(&row.id).map(str::to_owned);
                (name, row.license.clone())
            });
            (asked, shown.collect())
        };
        let asked = (!unverified.is_empty()).then_some(asked);
        let start = move |cx: &mut App| {
            let downloads = state.read(cx).model_downloads().clone();
            downloads.update(cx, |downloads, cx| {
                downloads.start_speech_profile(state.clone(), asked.as_ref(), system.clone(), cx)
            });
        };
        if unverified.is_empty() {
            return start(cx);
        }
        kit::confirm_dialog(
            self.download_all_focus.clone(),
            window,
            cx,
            move |cx| {
                let warnings: Vec<_> = unverified
                    .iter()
                    .map(|(name, license)| {
                        let name = model_label(i18n::locale(cx), name.as_deref());
                        i18n::fmt(
                            Key::SettingsModelsLicenseWarning,
                            &[("name", name), ("license", license)],
                            cx,
                        )
                    })
                    .collect();
                let mut spec = license_dialog(Key::SettingsModelsDownloadAnyway, cx);
                spec.caveat = Some(kit::confirm_line(
                    "license-confirm-question",
                    warnings.join("\n"),
                ));
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                start(cx);
                true
            },
        );
    }

    fn load_models(&mut self, cx: &mut Context<Self>) {
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| c.refresh(cx));
    }

    #[cfg(test)]
    fn pull(&mut self, id: String, cx: &mut Context<Self>) {
        self.pull_model(id, None, None, cx);
    }

    fn pull_model(
        &mut self,
        id: String,
        accepted_license: Option<String>,
        role: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| {
            c.pull_model(
                crate::model_catalog::PullRequest {
                    id,
                    accepted_license,
                    use_after_role: role,
                },
                cx,
            )
        });
    }

    /// Asks the running download of `id` to stop; its own answer ends it.
    fn cancel_pull(&mut self, id: &str, cx: &mut Context<Self>) {
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| c.cancel_pull(id, cx));
    }

    fn use_model(
        &mut self,
        role: String,
        id: String,
        allow_unverified: bool,
        expected_search: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let display_name = self
            .search_providers
            .read(cx)
            .rows()
            .find(|provider| role == "text_embedding" && provider.id == id)
            .map(|provider| provider.name.clone());
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| {
            c.use_model(
                crate::model_catalog::UseModelRequest {
                    role,
                    id,
                    display_name,
                    allow_unverified,
                    require_installed: true,
                    expected_search: expected_search.map(str::to_owned),
                    preselect_asr_from: None,
                    from_pull: false,
                },
                cx,
            );
        });
    }

    fn request_model(
        &mut self,
        id: String,
        role: Option<String>,
        opener: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let catalog = self.state.read(cx).model_catalog().clone();
        let row_info = {
            let c = catalog.read(cx);
            c.list().rows.iter().find(|row| row.id == id).map(|row| {
                (
                    row.platform_supported,
                    row.installed(),
                    row.license_verified,
                    c.list().registry_name(&id).map(str::to_owned),
                    row.license.clone(),
                )
            })
        };
        let Some((platform_supported, installed, verified, name, license)) = row_info else {
            return;
        };
        if !platform_supported || self.model_actions_busy(cx) {
            return;
        }
        let speaker = role.as_deref() == Some("speaker_embedding");
        if verified && !speaker {
            self.start_model_action(id, role, installed, None, cx);
            return;
        }
        let uncalibrated = speaker && self.state.read(cx).config().thresholds(&id).is_none();
        let use_installed = role.is_some() && installed;
        let accept = cx.weak_entity();
        let accepted = (!verified).then(|| license.clone());
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let name = model_label(i18n::locale(cx), name.as_deref());
                let mut spec = if speaker {
                    kit::ConfirmSpec::new(
                        kit::confirm_line(
                            "speaker-switch-title",
                            i18n::fmt(Key::SettingsModelsSwitchTitle, &[("name", name)], cx),
                        ),
                        "speaker-switch-confirm",
                        "speaker-switch-actions",
                        "speaker-switch-cancel",
                        kit::confirm_line(
                            "speaker-switch-accept",
                            i18n::t(
                                if installed {
                                    Key::SettingsModelsSwitch
                                } else {
                                    Key::SettingsModelsDownloadSwitch
                                },
                                cx,
                            ),
                        ),
                    )
                } else {
                    license_dialog(
                        if use_installed {
                            Key::SettingsModelsUseAnyway
                        } else {
                            Key::SettingsModelsDownloadAnyway
                        },
                        cx,
                    )
                };
                spec.primary_action = true;
                spec.irreversible = false;
                if speaker {
                    let mut effect = i18n::t(Key::SettingsModelsSwitchEffect, cx).to_owned();
                    if uncalibrated {
                        effect.push(' ');
                        effect.push_str(i18n::t(Key::SettingsModelsUncalibrated, cx));
                    }
                    spec.warning = Some(kit::confirm_line("speaker-switch-effect", effect));
                }
                if !verified {
                    spec.caveat = Some(kit::confirm_line(
                        "license-confirm-question",
                        i18n::fmt(
                            Key::SettingsModelsLicenseWarning,
                            &[("name", name), ("license", &license)],
                            cx,
                        ),
                    ));
                }
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = accept.update(cx, |this, cx| {
                    this.start_model_action(
                        id.clone(),
                        role.clone(),
                        installed,
                        accepted.clone(),
                        cx,
                    )
                });
                true
            },
        );
    }

    fn start_model_action(
        &mut self,
        id: String,
        role: Option<String>,
        installed: bool,
        accepted_license: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let catalog = self.state.read(cx).model_catalog().clone();
        if self.model_actions_busy(cx) {
            return;
        }
        catalog.update(cx, |c, _| c.clear_removal_for(&id));
        if installed && let Some(role) = role {
            self.use_model(role, id, accepted_license.is_some(), None, cx);
        } else {
            self.pull_model(id, accepted_license, role, cx);
        }
    }

    fn confirm_model_removal(
        &mut self,
        id: String,
        opener: FocusHandle,
        details_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .state
            .read(cx)
            .model_catalog()
            .read(cx)
            .list()
            .registry_name(&id)
            .map(str::to_owned);
        let settings = cx.weak_entity();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let name = model_label(i18n::locale(cx), name.as_deref());
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line(
                        "remove-model-title",
                        i18n::fmt(Key::SettingsModelsRemoveTitle, &[("name", name)], cx),
                    ),
                    "remove-model-confirm",
                    "remove-model-actions",
                    "remove-model-cancel",
                    kit::confirm_line(
                        "remove-model-accept",
                        i18n::t(Key::SettingsModelsRemove, cx),
                    ),
                );
                spec.irreversible = false;
                spec.success_focus = Some(details_focus.clone());
                spec.caveat = Some(kit::confirm_line(
                    "remove-model-caveat",
                    i18n::t(Key::SettingsModelsRemoveCaveat, cx),
                ));
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = settings.update(cx, |this, cx| this.remove_model(id.clone(), cx));
                true
            },
        );
    }

    fn remove_model(&mut self, id: String, cx: &mut Context<Self>) {
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| c.remove_model(id, cx));
    }

    fn run_doctor(&mut self, cx: &mut Context<Self>) {
        if self.model_actions_busy(cx) {
            return;
        }
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |c, cx| c.run_doctor(cx));
    }

    // ---- Privacy ----

    fn load_enrollment(&mut self, cx: &mut Context<Self>) {
        self.enrollment.generation = self.enrollment.generation.wrapping_add(1);
        let generation = self.enrollment.generation;
        // Until the answer, the page says it is checking and offers no deletion.
        self.enrollment.loaded = false;
        self.enrollment.error = None;
        cx.notify();
        self.people_revision = self.state.read(cx).people_revision();
        let library = self.state.read(cx).library().clone();
        let task = cx.background_executor().spawn(async move {
            let Some((me_id, saved)) = setup::read_me_voice_state(&library)? else {
                return Ok((false, Vec::new()));
            };
            Ok::<_, broscribe_core::Error>((saved, enrollment_files(&library, &me_id)?))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.enrollment.generation != generation {
                    return;
                }
                this.enrollment.loaded = true;
                match result {
                    Ok((saved, files)) => {
                        this.enrollment.saved = saved;
                        this.enrollment.files = files;
                        this.enrollment.error = None;
                    }
                    Err(e) => {
                        tracing::warn!(code = e.code(), "reading the enrollment recordings");
                        this.enrollment.error = Some(SettingNotice::Failure(
                            Key::FeedbackSettingsReadingCheck,
                            setup::SetupCause::core(e),
                        ))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn confirm_enrollment_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.enrollment.deleting || !self.enrollment.loaded || self.enrollment.files.is_empty() {
            return;
        }
        let generation = self.enrollment.generation;
        let opener = self.enrollment_delete_focus.clone();
        let settings = cx.weak_entity();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            |cx| {
                use kit::confirm_line as line;
                let mut spec = kit::ConfirmSpec::new(
                    line(
                        "enrollment-confirm",
                        i18n::t(Key::SettingsModelsReadingTitle, cx),
                    ),
                    "enrollment-confirm-body",
                    "enrollment-confirm-footer",
                    "enrollment-delete-no",
                    line(
                        "enrollment-delete-yes",
                        i18n::t(Key::SettingsModelsDeleteReading, cx),
                    ),
                );
                spec.goes = vec![line(
                    "enrollment-confirm-question",
                    i18n::t(Key::SettingsModelsReadingGoes, cx),
                )];
                spec.changes = vec![line(
                    "enrollment-confirm-changes",
                    i18n::t(Key::SettingsModelsReadingChanges, cx),
                )];
                spec.stays = vec![line(
                    "enrollment-confirm-stays",
                    i18n::t(Key::SettingsModelsReadingStays, cx),
                )];
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = settings.update(cx, |this, cx| {
                    if this.enrollment.generation == generation && !this.enrollment.deleting {
                        this.delete_enrollment(cx);
                    } else {
                        this.report_setting(
                            "enrollment",
                            SettingNotice::Failed(Key::FeedbackSettingsReadingChanged),
                            cx,
                        );
                    }
                });
                true
            },
        );
    }

    fn delete_enrollment(&mut self, cx: &mut Context<Self>) {
        self.enrollment.deleting = true;
        cx.notify();
        let task = self.state.read(cx).run_cli(
            args(["setup", "voice", "--delete-enrollment"]),
            ChildKind::Command,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.enrollment.deleting = false;
                let message = match result {
                    Ok(v) => {
                        SettingNotice::ReadingsDeleted(v["deleted_files"].as_u64().unwrap_or(0))
                    }
                    Err(e) => SettingNotice::Failure(
                        Key::FeedbackSettingsReadingDelete,
                        setup::SetupCause::Command(e),
                    ),
                };
                this.report_setting("enrollment", message, cx);
                this.load_enrollment(cx);
            })
            .ok();
        })
        .detach();
    }
}

impl Drop for SettingsView {
    fn drop(&mut self) {
        self.disk_use_generation.fetch_add(1, Ordering::Release);
    }
}

fn measure_disk_use_snapshot(
    root: &std::path::Path,
    models_root: &std::path::Path,
    system: &dyn broscribe_platform::SystemInfo,
    generation: u64,
    current_generation: &AtomicU64,
) -> Option<storage::DiskUseSnapshot> {
    let is_cancelled = || current_generation.load(Ordering::Acquire) != generation;
    let mut check_cancelled = || {
        if is_cancelled() {
            Err(broscribe_core::Error::Service {
                code: "cancelled",
                message: "superseded".into(),
            })
        } else {
            Ok(())
        }
    };
    let breakdown = broscribe_core::fsutil::library_breakdown(
        root,
        models_root,
        &broscribe_platform::release_layout::is_reparse,
        &mut check_cancelled,
    )
    .ok();
    if is_cancelled() {
        return None;
    }
    let library = breakdown.as_ref();
    let models = library
        .filter(|b| b.models_nested)
        .map(|b| b.nested_models_bytes)
        .or_else(|| {
            broscribe_core::fsutil::models_dir_bytes(
                models_root,
                Some(root),
                &broscribe_platform::release_layout::is_reparse,
                &mut check_cancelled,
            )
            .ok()
            .flatten()
        });
    if is_cancelled() {
        return None;
    }
    let library_free = system.free_disk_bytes(root).ok();
    let models_free = system.free_disk_bytes(models_root).ok();
    let models_same_volume = broscribe_platform::same_volume(root, models_root);
    Some(storage::DiskUseSnapshot {
        library_total: library.map(|b| b.library_total_bytes()),
        audio: library.map(|b| b.audio_bytes),
        transcripts: library.map(|b| b.transcripts_bytes),
        other: library.map(|b| b.other_bytes()),
        largest_meetings: library
            .and_then(|b| {
                let is_link = &broscribe_platform::release_layout::is_reparse;
                broscribe_core::index::Index::largest_meetings_at(root, &b.meeting_audio, is_link)
                    .ok()
            })
            .unwrap_or_default(),
        library_free,
        models,
        models_free,
        models_same_volume,
    })
}

/// The Default language field's text for `config`.
fn language_text(config: &Config) -> String {
    config.default_language.clone().unwrap_or_default()
}

/// The retention-days field's text for `config` (30 when retention is not
/// by days).
pub(crate) fn retention_days_text(config: &Config) -> String {
    match config.retention {
        Retention::DeleteAfterDays { days } => days,
        _ => 30,
    }
    .to_string()
}

pub(crate) use crate::ui::kit::{ChoiceGroup, choice};

/// What assistive technology reads for a [`ChoiceGroup`], as GPUI's own
/// node writers give it.
#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) struct ChoiceNodes {
    /// The group's ID, role and name.
    pub(crate) group: (String, Role, String),
    /// Each option's ID, role, name and toggled state, in order.
    pub(crate) options: Vec<(String, Role, String, Option<gpui::Toggled>)>,
}

/// Makes the choice groups a [`ChoiceProbe`] renders.
#[cfg(test)]
type BuildChoices = Box<dyn Fn(&mut Window, &mut Context<ChoiceProbe>) -> Vec<ChoiceGroup>>;

/// Draws the actual group and component subtrees; the SDK's opt-in paint
/// observer reads their native accessibility metadata without an AT process.
#[cfg(test)]
pub(crate) struct ChoiceProbe {
    build: BuildChoices,
}

#[cfg(test)]
impl Render for ChoiceProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().flex_col().children((self.build)(window, cx))
    }
}

/// What assistive technology reads for the groups `build` makes when a
/// window draws them.
#[cfg(test)]
pub(crate) fn choice_nodes(
    cx: &mut gpui::TestAppContext,
    build: impl Fn(&mut Window, &mut Context<ChoiceProbe>) -> Vec<ChoiceGroup> + 'static,
) -> Vec<ChoiceNodes> {
    let probe = ChoiceProbe {
        build: Box::new(build),
    };
    let window = cx.add_window(move |_, _| probe);
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        let snapshots = gpui::base::test_support::snapshots(window);
        let position = |node: &gpui::base::test_support::ElementSnapshot| {
            (node.bounds().origin.y, node.bounds().origin.x)
        };
        let mut groups: Vec<_> = snapshots
            .iter()
            .filter(|node| node.role() == Some(Role::RadioGroup))
            .collect();
        groups.sort_by_key(|node| position(node));
        groups
            .into_iter()
            .map(|group| {
                let mut options: Vec<_> = snapshots
                    .iter()
                    .filter(|node| {
                        node.role() == Some(Role::RadioButton)
                            && node.path().starts_with(group.path())
                    })
                    .collect();
                options.sort_by_key(|node| position(node));
                ChoiceNodes {
                    group: (
                        group.path().last().expect("identified group").to_string(),
                        group.role().expect("radio group"),
                        group.label().unwrap_or_default().to_owned(),
                    ),
                    options: options
                        .into_iter()
                        .map(|node| {
                            (
                                node.path().last().expect("identified radio").to_string(),
                                node.role().expect("radio button"),
                                node.label().unwrap_or_default().to_owned(),
                                node.checked().map(|checked| {
                                    if checked {
                                        gpui::Toggled::True
                                    } else {
                                        gpui::Toggled::False
                                    }
                                }),
                            )
                        })
                        .collect(),
                }
            })
            .collect()
    })
    .unwrap()
}

#[cfg(test)]
impl ChoiceNodes {
    /// A radio group `id` named `label` with `options` (ID, name, whether
    /// selected) in order: what every choice group must read as.
    pub(crate) fn radios(id: &str, label: &str, options: &[(&str, &str, bool)]) -> Self {
        Self {
            group: (id.to_owned(), Role::RadioGroup, label.to_owned()),
            options: options
                .iter()
                .map(|&(id, label, selected)| {
                    let toggled = if selected {
                        gpui::Toggled::True
                    } else {
                        gpui::Toggled::False
                    };
                    (
                        id.to_owned(),
                        Role::RadioButton,
                        label.to_owned(),
                        Some(toggled),
                    )
                })
                .collect(),
        }
    }
}

pub(crate) fn role_label_in(role: &str, locale: Locale) -> &'static str {
    let key = match role {
        "vad" => Key::SpeechModelsRoleDetection,
        "asr" => Key::SpeechModelsRoleTranscription,
        "live" => Key::SpeechModelsRoleLive,
        "diarization" => Key::SpeechModelsRoleSeparation,
        "speaker_embedding" => Key::SpeechModelsRoleRecognition,
        "text_embedding" => Key::SettingsSpeechSearchHeading,
        "ocr" => Key::SpeechModelsRoleOcr,
        "llm" => Key::SpeechModelsRoleLanguageModel,
        _ => Key::SpeechModelsRoleOther,
    };
    i18n::t_in(locale, key)
}

fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
fn disk_usage_text(library: Option<u64>, free: Option<u64>) -> String {
    storage::disk_usage_summary_in(crate::i18n::Locale::EnUs, library, free)
}

pub(crate) fn parse_retention_days(text: &str) -> Option<u32> {
    text.trim()
        .parse()
        .ok()
        .filter(|days| (1..=Retention::MAX_DAYS).contains(days))
}

pub(crate) fn speech_model_choices<V: 'static>(
    id: &'static str,
    list: &ModelsList,
    active_asr: &str,
    languages: &[String],
    disabled: bool,
    cx: &Context<V>,
    select: fn(&mut V, String, &mut Context<V>),
) -> ChoiceGroup {
    use crate::i18n::{self, Key};
    let locale = i18n::locale(cx);
    let mut choices = ChoiceGroup::new(
        kit::stack().w_full().min_w_0().items_start(),
        id,
        i18n::t(Key::SpeechModel, cx),
    )
    .always_radios();
    let candidates: Vec<&ModelRow> = list
        .rows
        .iter()
        .filter(|row| {
            row.roles.iter().any(|r| r == "asr") && (row.platform_supported || row.id == active_asr)
        })
        .collect();
    let ranked = crate::model_catalog::rank_speech_models(&candidates, languages);
    let recommended_id = crate::model_catalog::recommended_speech_model(&ranked, languages);
    let badge_langs = crate::model_catalog::dedup_normalized_langs(languages);
    for row in ranked {
        let name = list.model_name_in(i18n::locale(cx), &row.id);
        let selected = row.id == active_asr;
        let is_top_recommended = recommended_id == Some(row.id.as_str());
        let unverified_custom = !row.license_verified && !selected;
        let avg_fit = (!languages.is_empty())
            .then(|| crate::model_catalog::fit_score(row, languages))
            .flatten();
        let dimmed = row.dimmed(avg_fit);
        let mut facts: Vec<_> = speech_models::model_language_summary(row, cx)
            .into_iter()
            .collect();
        if row.bytes > 0 {
            facts.push(crate::ui::format::bytes_in(locale, row.bytes));
        }
        if let Some(runtime) = row.runtime_name() {
            facts.push(runtime.to_owned());
        }
        let lang_badges: Vec<_> = badge_langs
            .iter()
            .map(|lang| speech_models::language_score_badge_parts(row, lang, cx))
            .collect();
        if unverified_custom {
            facts.push(i18n::t(Key::SpeechUnverified, cx).to_owned());
        }
        let key = row.id.clone();
        let mut option = kit::radio_option(
            format!("speech-model-{key}"),
            name.clone(),
            selected,
            !disabled && !unverified_custom,
            cx,
            move |this, _, cx| select(this, key.clone(), cx),
        )
        .dimmed(dimmed);
        let best_label = i18n::t(Key::SpeechModelsBestForYou, cx);
        if is_top_recommended {
            option = option.trailing(kit::badge(kit::BadgeTone::Strong, best_label, cx));
        }
        let mut a11y_parts = vec![name];
        if is_top_recommended {
            a11y_parts.push(best_label.to_owned());
        }
        if !facts.is_empty() {
            a11y_parts.push(facts.join(" · "));
        }
        if let Some(acc) = row.accuracy {
            let score_s = acc.to_string();
            a11y_parts.push(i18n::fmt(
                Key::SpeechModelsAccuracyAria,
                &[("score", &score_s)],
                cx,
            ));
        }
        if let Some(spd) = row.speed {
            let score_s = spd.to_string();
            a11y_parts.push(i18n::fmt(
                Key::SpeechModelsSpeedAria,
                &[("score", &score_s)],
                cx,
            ));
        }
        let for_text = (!badge_langs.is_empty())
            .then(|| speech_models::for_your_languages_label(badge_langs.len(), cx));
        let fit_score_display =
            avg_fit.map(|score| speech_models::fit_score_display(score, locale, cx));
        if let (Some(for_label), Some((score_text, _))) = (for_text, &fit_score_display) {
            a11y_parts.push(format!("{for_label} {score_text}"));
        } else if let Some(for_label) = for_text
            && !lang_badges.is_empty()
        {
            a11y_parts.push(for_label.to_owned());
        }
        for (_, badge_label) in &lang_badges {
            a11y_parts.push(badge_label.clone());
        }
        let has_metrics = row.accuracy.is_some() || row.speed.is_some() || !lang_badges.is_empty();
        if !facts.is_empty() || has_metrics {
            let facts_text = facts.join(" · ");
            let mut details = kit::stack().w_full().min_w_0().gap_1();
            if !facts_text.is_empty() {
                details = details.child(
                    div()
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground)
                        .child(facts_text),
                );
            }
            if has_metrics {
                let mut meter_row = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2();
                if let Some(acc) = row.accuracy {
                    meter_row = meter_row.child(speech_models::compact_five_bar_visual(
                        i18n::t(Key::SpeechModelsAccuracy, cx),
                        acc,
                        cx,
                    ));
                }
                if let Some(spd) = row.speed {
                    meter_row = meter_row.child(speech_models::compact_five_bar_visual(
                        i18n::t(Key::SpeechModelsSpeed, cx),
                        spd,
                        cx,
                    ));
                }
                if let Some(for_label) = for_text {
                    meter_row = meter_row.child(
                        div()
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground)
                            .child(for_label),
                    );
                }
                if let Some((score_text, color)) = fit_score_display {
                    meter_row = meter_row.child(
                        div()
                            .text_role(TextRole::Caption)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(color)
                            .child(score_text),
                    );
                }
                for (tone, badge_label) in lang_badges {
                    meter_row = meter_row.child(kit::badge(tone, badge_label, cx));
                }
                details = details.child(meter_row);
            }
            option = option.details(details);
        }
        if a11y_parts.len() > 1 {
            option = option.accessibility_label(a11y_parts.join(" · "));
        }
        choices = choices.option(option);
    }
    choices
}

fn role_usable(role: &str) -> bool {
    MODEL_ROLES.contains(&role) || role == "text_embedding"
}

pub(super) fn parse_input_devices(v: &Value) -> Vec<InputDevice> {
    v["devices"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|d| {
                    let id = d["id"].as_str().filter(|id| !id.is_empty())?.to_owned();
                    let name = d["name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .map_or_else(|| id.clone(), str::to_owned);
                    Some(InputDevice {
                        id,
                        name,
                        is_default: d["is_default"].as_bool().unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) struct SystemCheckSpec {
    pub(super) id: &'static str,
    pub(super) label: crate::i18n::Key,
    pub(super) help: crate::i18n::Key,
    pub(super) pane: broscribe_platform::SettingsPane,
}

pub(super) const SYSTEM_CHECKS: [SystemCheckSpec; 4] = [
    SystemCheckSpec {
        id: "microphone",
        label: crate::i18n::Key::SettingsRecordingPermMicLabel,
        help: crate::i18n::Key::SettingsRecordingPermMicSub,
        pane: broscribe_platform::SettingsPane::Microphone,
    },
    SystemCheckSpec {
        id: "system_audio",
        label: crate::i18n::Key::SettingsRecordingPermSystemAudioLabel,
        help: crate::i18n::Key::SettingsRecordingPermSystemAudioSub,
        pane: broscribe_platform::SettingsPane::SystemAudio,
    },
    SystemCheckSpec {
        id: "accessibility",
        label: crate::i18n::Key::SettingsRecordingPermAccessibilityLabel,
        help: crate::i18n::Key::SettingsRecordingPermAccessibilitySub,
        pane: broscribe_platform::SettingsPane::Accessibility,
    },
    SystemCheckSpec {
        id: "notifications",
        label: crate::i18n::Key::SettingsRecordingPermNotificationsLabel,
        help: crate::i18n::Key::SettingsRecordingPermNotificationsSub,
        pane: broscribe_platform::SettingsPane::Notifications,
    },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PermissionStatusBadge {
    Allowed,
    NotAllowed,
    NotAsked,
    Unknown,
}

pub(super) fn permission_status_badge(
    permissions: Option<&Value>,
    notifications: Option<&'static str>,
    id: &str,
    pane: broscribe_platform::SettingsPane,
    accessibility_trusted: Option<bool>,
) -> PermissionStatusBadge {
    if pane == broscribe_platform::SettingsPane::Accessibility {
        match accessibility_trusted {
            Some(true) => PermissionStatusBadge::Allowed,
            Some(false) => PermissionStatusBadge::NotAllowed,
            None => PermissionStatusBadge::Unknown,
        }
    } else {
        let raw = if pane == broscribe_platform::SettingsPane::Notifications {
            notifications
        } else {
            permissions.and_then(|v| v[id].as_str())
        };
        match raw {
            Some("granted") => PermissionStatusBadge::Allowed,
            Some("denied" | "restricted") => PermissionStatusBadge::NotAllowed,
            Some("not_determined") => PermissionStatusBadge::NotAsked,
            _ => PermissionStatusBadge::Unknown,
        }
    }
}

pub(super) fn permission_status_badge_for_notifications(
    notifications: Option<&'static str>,
) -> PermissionStatusBadge {
    permission_status_badge(
        None,
        notifications,
        "",
        broscribe_platform::SettingsPane::Notifications,
        None,
    )
}

pub(super) fn about_architecture_key(os: &str, arch: &str) -> crate::i18n::Key {
    use crate::i18n::Key;
    match (os, arch) {
        ("macos", "aarch64") => Key::SettingsAboutArchAppleSilicon,
        ("macos", "x86_64") => Key::SettingsAboutArchIntel,
        (_, "aarch64") => Key::SettingsAboutArchArm64,
        (_, "x86_64") => Key::SettingsAboutArchX8664,
        (_, "x86") => Key::SettingsAboutArchX86,
        _ => Key::SettingsAboutArchUnknown,
    }
}

/// The latest audio check recordings can use: one saved under a stand-in for
/// "the default" is never used again.
pub(super) fn last_audio_check(
    config: &broscribe_core::config::Config,
) -> Option<&broscribe_core::config::AudioCheckChoice> {
    config
        .audio_checks
        .iter()
        .rfind(|c| broscribe_platform::devices::is_known_pair(&c.input_uid, &c.output_uid))
}

/// The microphone options: "System default", then each device. A pinned
/// device missing from a loaded list is kept (selected) so the user sees it
/// is not used and can switch back to the default; `devices` is `None` when
/// no list is known.
fn mic_options_in(
    locale: crate::i18n::Locale,
    devices: Option<&[InputDevice]>,
    pinned: Option<&str>,
) -> Vec<MicOption> {
    use crate::i18n::{self, Key};
    let mut options = vec![MicOption {
        target: None,
        label: devices
            .and_then(|devices| devices.iter().find(|device| device.is_default))
            .map_or_else(
                || i18n::t_in(locale, Key::SettingsRecordingMicDefault).to_owned(),
                |device| {
                    i18n::fmt_in(
                        locale,
                        Key::SettingsRecordingMicDefaultNamed,
                        &[("name", &device.name)],
                    )
                },
            ),
        #[cfg(test)]
        selected: pinned.is_none(),
    }];
    let mut devices_sorted: Vec<_> = devices.unwrap_or_default().iter().collect();
    devices_sorted.sort_by_cached_key(|device| device.name.to_lowercase());
    for d in devices_sorted {
        options.push(MicOption {
            target: Some(d.id.clone()),
            label: d.name.clone(),
            #[cfg(test)]
            selected: pinned == Some(d.id.as_str()),
        });
    }
    if let Some(id) = pinned
        && !devices.unwrap_or_default().iter().any(|d| d.id == id)
    {
        options.push(MicOption {
            target: Some(id.to_owned()),
            label: if devices.is_some() {
                i18n::fmt_in(locale, Key::SettingsRecordingMicNotConnected, &[("id", id)])
            } else {
                id.to_owned()
            },
            #[cfg(test)]
            selected: true,
        });
    }
    options
}

#[cfg(test)]
fn mic_options(devices: Option<&[InputDevice]>, pinned: Option<&str>) -> Vec<MicOption> {
    mic_options_in(crate::i18n::Locale::EnUs, devices, pinned)
}

/// `audio pin -- <id>`, or `audio pin --clear` for the system default.
fn pin_mic_args(target: Option<&str>) -> Vec<OsString> {
    match target {
        Some(id) => args(["audio", "pin", "--", id]),
        None => args(["audio", "pin", "--clear"]),
    }
}

/// The cards shared by Speech and voices rendering and scroll targets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SpeechAndVoicesCard {
    ModelStatus,
    Language,
    YourVoice,
    Speakers,
    WordList,
    Search,
}

impl SpeechAndVoicesCard {
    pub(super) const ORDER: [Self; 6] = [
        Self::ModelStatus,
        Self::Language,
        Self::YourVoice,
        Self::Speakers,
        Self::WordList,
        Self::Search,
    ];

    #[cfg(test)]
    pub(super) fn scroll_index(self) -> usize {
        // The page header precedes the cards.
        1 + Self::ORDER.iter().position(|card| *card == self).unwrap()
    }
}

/// The cards shared by Speech models rendering and scroll targets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SpeechModelsCard {
    ModelStatus,
    SpeechModels,
    AdvancedModels,
}

impl SpeechModelsCard {
    pub(super) const ORDER: [Self; 3] =
        [Self::ModelStatus, Self::SpeechModels, Self::AdvancedModels];

    #[cfg(test)]
    pub(super) fn scroll_index(self) -> usize {
        // The page header precedes the cards.
        1 + Self::ORDER.iter().position(|card| *card == self).unwrap()
    }
}

/// The section's focus handle in `summary_section_focus` and its page item.
/// Item 0 is the page header on both `SummariesAndAi` and `SummaryTemplates`.
fn summary_section_target(section: SummarySettingsSection) -> (usize, usize) {
    match section {
        SummarySettingsSection::Providers => (0, 1),
        SummarySettingsSection::AutomaticSummaries => (1, 2),
        SummarySettingsSection::Templates => (2, 1),
        SummarySettingsSection::BulkSummaries => (3, 3),
    }
}

#[cfg(test)]
mod tests {
    use super::render::settings_landmark_in;
    use super::*;
    use gpui::component::WindowExt as _;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use broscribe_platform::AppPaths as _;
    use broscribe_platform::fakes::{FakeMicCapture, FakePaths, FakeSystemInfo};
    use gpui::TestAppContext;

    use crate::state::Route;

    /// Textarea placeholders stay on one line even when the value wraps.
    pub(super) fn assert_hint_fits(window: &Window, text: &'static str) {
        let field = gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.placeholder() == Some(text))
            .expect("localized placeholder");
        let width = window
            .text_system()
            .shape_line(
                text.into(),
                window.rem_size(),
                &[window.text_style().to_run(text.len())],
                None,
            )
            .width;
        let padding = gpui::component::Size::default().input_px();
        assert!(
            width + padding * 2. <= field.bounds().size.width,
            "hint width {width}, field {:?}",
            field.bounds()
        );
    }

    #[test]
    fn folder_picker_refuses_to_initialize_a_nonempty_nonlibrary_folder() {
        use broscribe_core::paths::{INDEX_DIR, PEOPLE_DIR, QUEUE_DIR};

        let dir = tempfile::tempdir().unwrap();
        let unrelated = dir.path().join("unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        let existing = unrelated.join(".synthetic-file");
        std::fs::write(&existing, b"synthetic").unwrap();
        for folder in ["2026", PEOPLE_DIR, INDEX_DIR] {
            assert_eq!(
                open_chosen_library(&unrelated).unwrap_err().code(),
                "not_a_library"
            );
            std::fs::create_dir(unrelated.join(folder)).unwrap();
        }
        let error = open_chosen_library(&unrelated).unwrap_err();
        assert_eq!(error.code(), "not_a_library");
        let notice = SettingNotice::library_open_failure(error);
        for locale in Locale::ALL {
            let text = notice.text_in(locale);
            assert!(text.contains(i18n::t_in(locale, Key::SettingsLibraryNotLibrary)));
            assert!(!text.contains("unrelated"));
        }
        assert!(!unrelated.join(QUEUE_DIR).exists());
        assert_eq!(std::fs::read(existing).unwrap(), b"synthetic");

        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let first = open_chosen_library(&empty).unwrap();
        assert_eq!(open_chosen_library(&empty).unwrap().root(), first.root());
    }

    #[test]
    fn folder_picker_accepts_folders_with_only_os_metadata_files() {
        let dir = tempfile::tempdir().unwrap();
        let names = [".DS_Store", "Desktop.INI", "THUMBS.DB", "._synthetic"];
        for name in names {
            std::fs::write(dir.path().join(name), b"metadata").unwrap();
        }
        open_chosen_library(dir.path()).unwrap();
        for name in names {
            assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), b"metadata");
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("._directory")).unwrap();
        assert_eq!(
            open_chosen_library(dir.path()).unwrap_err().code(),
            "not_a_library"
        );
    }

    /// Either an executable CLI path or an in-process fake handler for settings tests.
    #[derive(Clone)]
    pub(super) enum TestCli {
        Path(PathBuf),
        Fake(Arc<crate::jobs::FakeCliHandler>),
    }

    impl TestCli {
        pub(super) fn fake(handler: impl crate::test_support::FakeCliFn) -> Self {
            Self::Fake(Arc::new(handler))
        }

        pub(super) fn into_init(
            self,
            paths: broscribe_platform::ResolvedPaths,
            config: Config,
            library: Library,
        ) -> crate::state::AppStateInit {
            match self {
                Self::Path(cli) => crate::test_support::app_init(paths, config, library, cli),
                Self::Fake(handler) => crate::test_support::app_init_fake(
                    paths,
                    config,
                    library,
                    move |req, on_stderr| handler(req, on_stderr),
                ),
            }
        }
    }

    impl From<PathBuf> for TestCli {
        fn from(path: PathBuf) -> Self {
            Self::Path(path)
        }
    }

    /// A synthetic `broscribe` that logs its argv and lists one HTTP provider
    /// without consent text and two input devices.
    pub(super) fn synthetic_cli(dir: &Path) -> TestCli {
        let log = dir.join("args.log");
        let reply: serde_json::Value = serde_json::json!({
            "providers": [{"id": "remote", "runtime": "openai-compatible-http", "has_key": false}],
            "devices": [
                {"id": "synthetic-builtin", "name": "Synthetic Built-in Mic", "is_default": true},
                {"id": "synthetic-usb", "name": "Synthetic USB Mic", "is_default": false}
            ]
        });
        TestCli::fake(move |req, _| {
            crate::test_support::append_log_line(&log, &req.full_joined());
            Ok(reply.clone())
        })
    }

    #[test]
    fn storage_recovery_names_only_the_hosts_backup_service() {
        use broscribe_platform::HostPlatform;
        for (host, backup) in [
            (HostPlatform::MacOs, "Time Machine or synced backups"),
            (HostPlatform::Windows, "File History or synced backups"),
            (HostPlatform::Linux, "your backups"),
        ] {
            let words = storage::ssd_caveat_for_in(Locale::EnUs, host);
            assert!(
                words.ends_with(&format!("Copies may remain in {backup}.")),
                "{words}"
            );
        }
    }

    #[test]
    fn input_devices_parsing_and_options() {
        let v = serde_json::json!({"devices":[
            {"id":"synthetic-builtin","name":"Synthetic Built-in Mic","is_default":true,
             "sample_rates":[48000]},
            {"id":"synthetic-usb","name":"  "},
            {"name":"no id"}
        ]});
        let devices = parse_input_devices(&v);
        assert_eq!(
            devices,
            [
                InputDevice {
                    id: "synthetic-builtin".into(),
                    name: "Synthetic Built-in Mic".into(),
                    is_default: true,
                },
                InputDevice {
                    id: "synthetic-usb".into(),
                    name: "synthetic-usb".into(),
                    is_default: false,
                },
            ]
        );
        assert!(parse_input_devices(&serde_json::json!({"providers": []})).is_empty());

        let labels = |options: &[MicOption]| -> Vec<(String, bool)> {
            options
                .iter()
                .map(|o| (o.label.clone(), o.selected))
                .collect()
        };
        // Nothing pinned: the system default is selected.
        let options = mic_options(Some(&devices), None);
        assert_eq!(
            labels(&options),
            [
                ("System default (Synthetic Built-in Mic)".into(), true),
                ("Synthetic Built-in Mic".into(), false),
                ("synthetic-usb".into(), false),
            ]
        );
        assert_eq!(options[0].target, None);
        assert_eq!(options[2].target.as_deref(), Some("synthetic-usb"));
        // A connected pinned device is selected in place.
        let options = mic_options(Some(&devices), Some("synthetic-usb"));
        assert_eq!(options.len(), 3);
        assert!(!options[0].selected && options[2].selected);
        // A pinned device that is not connected stays listed and selected,
        // so switching back to the default can clear it.
        let options = mic_options(Some(&devices), Some("gone-mic"));
        assert_eq!(
            labels(&options[3..]),
            [("gone-mic (not connected)".into(), true)]
        );
        assert_eq!(options[3].target.as_deref(), Some("gone-mic"));
        assert!(!options[0].selected);
        // Without a list, connectivity is unknown: no "not connected" claim.
        assert_eq!(
            labels(&mic_options(None, Some("gone-mic"))),
            [("System default".into(), false), ("gone-mic".into(), true)]
        );

        assert_eq!(
            pin_mic_args(Some("synthetic-usb")),
            args(["audio", "pin", "--", "synthetic-usb"])
        );
        assert_eq!(pin_mic_args(None), args(["audio", "pin", "--clear"]));
    }

    #[gpui::test]
    fn mic_choice_goes_through_the_cli(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let log = || std::fs::read_to_string(dir.path().join("args.log")).unwrap_or_default();
        let listings = || {
            log()
                .lines()
                .filter(|l| l.ends_with("audio devices"))
                .count()
        };
        assert_eq!(listings(), 0, "General shows no microphone");
        window
            .update(cx, |this, window, cx| {
                this.set_page(SettingsPage::Recording, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(listings(), 1);
        window
            .update(cx, |this, _, _| {
                let ids: Vec<_> = this.mics.devices.iter().flatten().map(|d| &d.id).collect();
                assert_eq!(ids, ["synthetic-builtin", "synthetic-usb"]);
            })
            .unwrap();
        // Reopening Settings reloads the list and the config (a pin made from
        // a terminal) and drops the last message; other changes do not reload.
        let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let mut pinned = Config::default();
        pinned.audio.pinned_mic = Some("synthetic-usb".into());
        pinned.save(&data_dir).unwrap();
        window
            .update(cx, |this, _, _| {
                this.mics.result = Some(MicResult::DefaultSaved)
            })
            .unwrap();
        assert_eq!(listings(), 1);
        window
            .update(cx, |this, window, cx| {
                this.on_enter_embedded(None, SettingsPageFollowUp::None, false, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(listings(), 2);
        let pinned_mic = |cx: &mut TestAppContext| {
            state.read_with(cx, |s, _| s.config().audio.pinned_mic.clone())
        };
        assert_eq!(pinned_mic(cx).as_deref(), Some("synthetic-usb"));
        window
            .update(cx, |this, _, _| assert_eq!(this.mics.result, None))
            .unwrap();
        // A snapshot at the file's revision that says "System default": the
        // app applies it (only older revisions are refused).
        let forget_pin = |cx: &mut TestAppContext| {
            state.update(cx, |s, cx| {
                let mut stale = s.config().clone();
                stale.audio.pinned_mic = None;
                s.set_config(stale, cx)
            });
            cx.run_until_parked();
        };
        forget_pin(cx);
        assert_eq!(listings(), 2);

        // The in-memory config says "System default" (stale: the file pins
        // synthetic-usb); choosing it still clears the pin.
        assert_eq!(pinned_mic(cx), None);
        window
            .update(cx, |this, _, cx| this.pin_mic(None, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(log().contains("--json audio pin --clear"), "{}", log());
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.mics.result, Some(MicResult::DefaultSaved));
            })
            .unwrap();

        // Pinning keeps the options disabled until the changed config is in:
        // memory says "System default" again, the file still pins synthetic-usb
        // (the reload after the click brings it in).
        forget_pin(cx);
        let view = window.root(cx).unwrap();
        let pinning_at_reload = Rc::new(RefCell::new(Vec::new()));
        let _observer = cx.update(|cx| {
            let seen = pinning_at_reload.clone();
            let was_pinned = Cell::new(false);
            cx.observe(&state, move |state, cx| {
                let pinned = state.read(cx).config().audio.pinned_mic.is_some();
                if pinned && !was_pinned.replace(pinned) {
                    seen.borrow_mut().push(view.read(cx).mics.pinning);
                }
            })
        });
        window
            .update(cx, |this, _, cx| {
                this.pin_mic(Some("synthetic-usb".into()), cx);
                assert!(this.mics.pinning);
                // A second click while it runs is ignored.
                this.pin_mic(None, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            log().contains("--json audio pin -- synthetic-usb"),
            "{}",
            log()
        );
        assert_eq!(log().matches("--clear").count(), 1, "{}", log());
        assert_eq!(*pinning_at_reload.borrow(), [true]);
        assert_eq!(pinned_mic(cx).as_deref(), Some("synthetic-usb"));
        window
            .update(cx, |this, _, _| {
                assert!(!this.mics.pinning);
                assert_eq!(
                    this.mics.result,
                    Some(MicResult::Pinned("Synthetic USB Mic".into()))
                );
            })
            .unwrap();
    }

    fn settings_window(
        cx: &mut TestAppContext,
        dir: &Path,
        mic: Arc<FakeMicCapture>,
    ) -> (Entity<AppState>, gpui::WindowHandle<SettingsView>) {
        let cli = synthetic_cli(dir);
        settings_window_with(cx, dir, mic, cli)
    }

    fn settings_window_with(
        cx: &mut TestAppContext,
        dir: &Path,
        mic: Arc<FakeMicCapture>,
        cli: impl Into<TestCli>,
    ) -> (Entity<AppState>, gpui::WindowHandle<SettingsView>) {
        let cli = cli.into();
        let state = cx.new(|cx| {
            AppState::new(
                cli.into_init(
                    crate::test_support::test_paths(dir),
                    Config::default(),
                    Library::open(dir.join("lib")).unwrap(),
                ),
                cx,
            )
        });
        let deps = SetupDeps {
            mic,
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| {
            SettingsView::open_for_test(state.clone(), deps, SettingsPage::General, window, cx)
        });
        cx.run_until_parked();
        (state, window)
    }

    /// Opening Settings starts the commands and reads of the page it shows,
    /// each once, and nothing for the other pages.
    #[gpui::test]
    fn opening_settings_reads_only_the_shown_page_and_once(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let have_models = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cli = TestCli::fake({
            let calls = Arc::clone(&calls);
            let have_models = Arc::clone(&have_models);
            let failing = Arc::clone(&failing);
            move |req, _| {
                let words = req.words();
                let words: Vec<_> = words.iter().map(|word| word.as_ref()).collect();
                let command = words.join(" ");
                let answer = if command == "models list" && have_models.load(Ordering::SeqCst) {
                    serde_json::json!({"models": [{"id": "synthetic-asr", "roles": ["asr"]}]})
                } else {
                    serde_json::json!({})
                };
                let failed = command == "models list" && failing.load(Ordering::SeqCst);
                calls.lock().unwrap().push(command);
                if failed {
                    return Err(CliError::answered("io", "synthetic failure"));
                }
                Ok(answer)
            }
        });
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let counts = |visual: &mut gpui::VisualTestContext| {
            let mut commands = std::mem::take(&mut *calls.lock().unwrap());
            commands.sort();
            view.read_with(visual, |view, cx| {
                let templates = view.templates.read(cx).load_generation();
                (commands, templates, view.enrollment.generation)
            })
        };
        let owned = |commands: &[&str]| -> Vec<String> {
            commands.iter().map(|command| command.to_string()).collect()
        };
        assert_eq!(
            counts(visual),
            (owned(&["app open-at-login status", "daemon status"]), 0, 0),
            "the first opening, on General"
        );
        let mut open = |page, follow_up| {
            visual.update(|window, cx| {
                view.update(cx, |view, cx| view.on_leave_embedded(window, cx))
            });
            visual.run_until_parked();
            let (_, templates, voices) = counts(visual);
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.on_enter_embedded(Some(page), follow_up, false, window, cx)
                })
            });
            visual.run_until_parked();
            let after = counts(visual);
            (after.0, after.1 - templates, after.2 - voices)
        };
        use SettingsPage::*;
        let table = [
            (
                General,
                &["app open-at-login status", "daemon status"][..],
                0,
                0,
            ),
            (Recording, &["audio devices", "detect status"], 0, 0),
            (SpeechAndVoices, &[], 0, 1),
            (SpeechModels, &["providers list"], 0, 0),
            (Dictation, &["audio devices"], 0, 0),
            (Storage, &[], 0, 0),
            (SummariesAndAi, &["providers list"], 0, 0),
            (SummaryTemplates, &["providers list"], 1, 0),
            (Calendars, &["integrations status"], 0, 0),
            (Notifications, &[], 0, 0),
            (AiTools, &["agents status"], 0, 0),
            (
                Privacy,
                &[
                    "agents status",
                    "integrations status",
                    "providers list",
                    "update status",
                ],
                0,
                0,
            ),
            (Updates, &["update status"], 0, 0),
            (About, &[], 0, 0),
        ];
        let linux = NativePlatform::host_platform() == broscribe_platform::HostPlatform::Linux;
        for models in [false, true] {
            have_models.store(models, Ordering::SeqCst);
            if models {
                assert_eq!(
                    open(SpeechModels, SettingsPageFollowUp::None).0,
                    ["models list", "providers list"]
                );
            }
            for (page, commands, templates, voices) in table {
                let mut commands = owned(commands);
                // Until a list has models, the pages that show them read it too.
                if !models
                    && (matches!(page, SpeechAndVoices | SpeechModels | Dictation)
                        || (linux && page == Recording))
                {
                    commands.push("models list".into());
                    commands.sort();
                }
                assert_eq!(
                    open(page, SettingsPageFollowUp::None),
                    (commands, templates, voices),
                    "{page:?}, models: {models}"
                );
            }
        }
        assert_eq!(
            open(
                Calendars,
                SettingsPageFollowUp::CalendarProvider("google".into())
            ),
            (vec!["integrations status".to_owned()], 0, 0)
        );
        // A provider asked for on the open page reads again; and a read that
        // Privacy started doesn't stand in for the one of Calendars.
        let calendar_reads = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            let (commands, ..) = counts(visual);
            commands
                .iter()
                .filter(|command| *command == "integrations status")
                .count()
        };
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                let google = SettingsPageFollowUp::CalendarProvider("google".into());
                view.request_page_with_follow_up(Calendars, false, google, window, cx)
            })
        });
        assert_eq!(calendar_reads(visual), 1);
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(Privacy, window, cx);
                view.set_page(Calendars, window, cx);
            })
        });
        assert_eq!(calendar_reads(visual), 2);

        // A failed read keeps the earlier models; the next page that shows them
        // reads once more, and General doesn't.
        let catalog = state.read_with(visual, |state, _| state.model_catalog().clone());
        failing.store(true, Ordering::SeqCst);
        catalog.update(visual, |catalog, cx| catalog.refresh(cx));
        visual.run_until_parked();
        failing.store(false, Ordering::SeqCst);
        catalog.read_with(visual, |catalog, _| {
            assert!(catalog.error().is_some() && !catalog.list().rows.is_empty());
        });
        counts(visual);
        let mut commands = |page| {
            visual.update(|window, cx| view.update(cx, |view, cx| view.set_page(page, window, cx)));
            visual.run_until_parked();
            counts(visual).0
        };
        assert_eq!(
            commands(General),
            owned(&["app open-at-login status", "daemon status"])
        );
        assert_eq!(commands(SpeechAndVoices), owned(&["models list"]));
        assert_eq!(commands(SpeechModels), owned(&["providers list"]));
        catalog.read_with(visual, |catalog, _| assert!(catalog.error().is_none()));
    }

    /// Settings covers Meetings without changing the route: its text search
    /// waits, and runs once when Settings closes.
    #[gpui::test]
    fn a_text_search_waits_while_settings_covers_meetings(cx: &mut TestAppContext) {
        use crate::state::Route;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(FakePaths::new(dir.path()).default_library_dir()).unwrap();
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
        let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cli = TestCli::fake({
            let searches = Arc::clone(&searches);
            move |req, _| {
                if req.words().first().is_some_and(|word| word == "search") {
                    searches.fetch_add(1, Ordering::SeqCst);
                }
                Ok(serde_json::json!({"results": [], "next_cursor": null}))
            }
        });
        let count = || searches.load(Ordering::SeqCst);
        let (state, main, _, visual) =
            settings_host_window_with(cx, dir.path(), Config::default(), cli);
        let leave = |visual: &mut gpui::VisualTestContext| {
            assert!(visual.update(|window, cx| {
                main.update(cx, |main, cx| main.leave_settings(window, cx))
            }));
            visual.run_until_parked();
        };
        leave(visual);
        state.update(visual, |state, cx| state.navigate(Route::Meetings, cx));
        visual.run_until_parked();
        draw_twice(visual);
        let field = visual.debug_bounds("library-search-control").unwrap();
        visual.simulate_click(field.center(), gpui::Modifiers::none());
        visual.simulate_input("synthetic");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        let typed = count();
        assert!(typed > 0);

        visual.update(|window, cx| {
            main.update(cx, |main, cx| {
                main.open_settings_with_follow_up(
                    Some(SettingsPage::SpeechAndVoices),
                    false,
                    SettingsPageFollowUp::None,
                    window,
                    cx,
                )
            })
        });
        for seconds in [8., 9.] {
            state.update(visual, |state, cx| {
                let mut config = state.config().clone();
                config.set_review_min_speech_s(seconds).unwrap();
                state.set_config(config, cx);
            });
            visual.run_until_parked();
        }
        assert_eq!(count(), typed, "Settings covers Meetings");
        leave(visual);
        assert_eq!(count(), typed + 1, "Meetings shows again");

        // Left for People, Meetings is not shown: its search keeps waiting.
        visual.simulate_resize(gpui::size(px(1280.), px(1800.)));
        visual.update(|window, cx| {
            let handle = window.window_handle().downcast().unwrap();
            crate::ui::settings_window::register_main_window(handle, main.downgrade(), cx);
            main.update(cx, |main, cx| {
                main.open_settings_with_follow_up(
                    Some(SettingsPage::Privacy),
                    false,
                    SettingsPageFollowUp::None,
                    window,
                    cx,
                )
            })
        });
        state.update(visual, |state, cx| {
            let mut config = state.config().clone();
            config.set_review_min_speech_s(7.).unwrap();
            state.set_config(config, cx);
        });
        visual.run_until_parked();
        crate::ui::kit::dialog_gate::click(visual, "privacy-open-people", Role::Button);
        visual.run_until_parked();
        assert!(!main.read_with(visual, |main, _| main.is_settings_open()));
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &Route::People { person: None });
        });
        assert_eq!(count(), typed + 1, "People shows, not Meetings");
        state.update(visual, |state, cx| state.navigate(Route::Meetings, cx));
        visual.run_until_parked();
        assert_eq!(count(), typed + 2, "back on Meetings");
    }

    /// A voice reading that is read again can't be deleted until the answer,
    /// and a question about the earlier one deletes nothing.
    #[gpui::test]
    fn an_earlier_voice_reading_is_never_deleted(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        let library = state.read_with(visual, |state, _| state.library().clone());
        let mut me = broscribe_core::schema::Person::new(library.new_person_id(), "Ana Example");
        me.is_self = true;
        library.write(|tx| tx.save_person(&me)).unwrap();
        let readings = library.person_dir(&me.id).join("enrollment");
        std::fs::create_dir_all(&readings).unwrap();
        std::fs::write(readings.join("reading.wav"), [0_u8; 16]).unwrap();
        let deletions = || {
            let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap_or_default();
            log.matches("--delete-enrollment").count()
        };
        let ask = |visual: &mut gpui::VisualTestContext| {
            view.update_in(visual, |view, window, cx| {
                view.confirm_enrollment_delete(window, cx)
            });
            has_dialog(visual)
        };
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::SpeechAndVoices, window, cx)
        });
        visual.run_until_parked();
        view.update(visual, |view, cx| view.load_enrollment(cx));
        assert!(!ask(visual), "being read again");
        visual.run_until_parked();

        // Setup records again, with the same name and size, under the question.
        assert!(ask(visual));
        view.update(visual, |view, cx| view.load_enrollment(cx));
        visual.run_until_parked();
        crate::ui::kit::dialog_gate::click(visual, "enrollment-delete-yes", Role::Button);
        visual.run_until_parked();
        assert_eq!(deletions(), 0, "the question was about the earlier reading");

        assert!(ask(visual));
        crate::ui::kit::dialog_gate::click(visual, "enrollment-delete-yes", Role::Button);
        visual.run_until_parked();
        assert_eq!(deletions(), 1);
    }

    /// A quit question can bring a closed Settings back; its page is read again.
    #[gpui::test]
    fn settings_brought_back_by_a_question_reads_its_page(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, main, view, visual) =
            settings_host_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        assert!(
            visual.update(|window, cx| {
                main.update(cx, |main, cx| main.leave_settings(window, cx))
            })
        );
        visual.run_until_parked();
        let reads = view.read_with(visual, |view, _| view.login.generation);
        visual.update(|window, cx| {
            main.update(cx, |main, cx| main.open_settings_after_guard(window, cx))
        });
        view.read_with(visual, |view, _| {
            assert!(view.active);
            assert_eq!(view.login.generation, reads + 1);
        });
    }

    #[gpui::test]
    fn open_at_login_and_agent_access_go_through_the_cli(cx: &mut TestAppContext) {
        use crate::views::agents::tests::{commands, synthetic_agents_fake};
        let dir = tempfile::tempdir().unwrap();
        let cli = TestCli::fake(synthetic_agents_fake(dir.path()));
        let (_state, window) =
            settings_window_with(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)), cli);
        let count = |c: &str| commands(dir.path()).iter().filter(|l| *l == c).count();
        assert_eq!(count("app open-at-login status"), 1);
        assert_eq!(count("agents status"), 0, "General shows no AI tool");
        window
            .update(cx, |this, window, cx| {
                this.set_page(SettingsPage::AiTools, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(count("agents status"), 1);
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.login.value, Some(true));
                assert_eq!(this.login.error, None);
                assert!(matches!(this.agents.read(cx).status(), Some(Ok(_))));
                // Already on: nothing runs.
                this.set_open_at_login(true, cx);
                assert!(!this.login.running);
                this.set_open_at_login(false, cx);
                assert!(this.login.running, "the switch is disabled while it runs");
                // A second change waits for the first.
                this.set_open_at_login(true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(count("app open-at-login off"), 1);
        assert_eq!(count("app open-at-login on"), 0);
        window
            .update(cx, |this, _, cx| {
                assert!(!this.login.running);
                assert_eq!(this.login.value, Some(false));
                this.set_open_at_login(true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(count("app open-at-login on"), 1);
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.login.value, Some(true));
                // Agent actions in Settings run the same commands.
                this.agents.update(cx, |agents, cx| agents.install(cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(count("agents install"), 1);
        // A failed command is shown.
        std::fs::write(dir.path().join("fail-cli"), b"").unwrap();
        window
            .update(cx, |this, _, cx| this.set_open_at_login(false, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert!(!this.login.running);
                assert_eq!(this.login.value, Some(true));
                assert!(this.login.error.is_some());
            })
            .unwrap();
    }

    /// Settings' microphone, automatic-summary and storage choices read as
    /// labelled radio groups whose options say which one is selected, and
    /// the selection follows the configuration (UI26).
    #[gpui::test]
    fn settings_choices_read_as_radio_groups_with_their_selection(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let view = window.root(cx).unwrap();
        let read = |cx: &mut TestAppContext| {
            let view = view.clone();
            choice_nodes(cx, move |_, cx| {
                view.update(cx, |this, cx| {
                    let config = this.state.read(cx).config().clone();
                    vec![
                        handling_choices(config.import_handling, cx, |_, _, _| {}),
                        retention_choices(config.retention, cx, |_, _, _| {}),
                    ]
                })
            })
        };
        let expected = |handling: [bool; 3], keep: [bool; 4]| {
            vec![
                ChoiceNodes::radios(
                    "storage-handling",
                    "Imported recordings",
                    &[
                        ("handling-copy", "Copy into the library", handling[0]),
                        ("handling-move", "Move into the library", handling[1]),
                        ("handling-reference", "Keep in place", handling[2]),
                    ],
                ),
                ChoiceNodes::radios(
                    "storage-retention",
                    "Keep recordings",
                    &[
                        ("retention-keep", "Forever", keep[0]),
                        ("retention-immediate", "Until transcribed", keep[1]),
                        (
                            "retention-named",
                            "Until transcribed and every speaker is named",
                            keep[2],
                        ),
                        ("retention-days", "Delete after", keep[3]),
                    ],
                ),
            ]
        };
        assert_eq!(
            read(cx),
            expected([true, false, false], [true, false, false, false])
        );

        state.update(cx, |s, cx| {
            let mut config = s.config().clone();
            config.audio.pinned_mic = Some("synthetic-usb".into());
            config.auto_enrich = AutoEnrich::Off;
            config.import_handling = Handling::Reference;
            config.retention = Retention::DeleteImmediately {
                wait_until_named: true,
            };
            s.set_config(config, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            read(cx),
            expected([false, false, true], [false, false, true, false])
        );
    }

    #[gpui::test]
    fn open_at_login_switch_changes_the_cli_setting_and_exposes_its_value(cx: &mut TestAppContext) {
        use crate::views::agents::tests::synthetic_agents_fake;
        let dir = tempfile::tempdir().unwrap();
        let cli = TestCli::fake(synthetic_agents_fake(dir.path()));
        let _tray = broscribe_platform::fakes::FakeStatusIconPlace::new(
            broscribe_platform::StatusIconPlace::NoTrayHost,
        );
        let (_state, window) =
            settings_window_with(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)), cli);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let inspect = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("settings-login")),
                    ("Switch", "Start BroScribe at login")
                );
                assert_eq!(tree.read(tree.find("settings-login-note")).1, "Your desktop doesn't show tray icons, so BroScribe opens its window when you log in.");
                assert_eq!(tree.read(tree.find("settings-no-tray")), ("Note", crate::ui::NO_TRAY_TEXT));
                let controls = gpui::base::test_support::snapshots(window);
                let login = controls
                    .iter()
                    .find(|node| {
                        node.role() == Some(Role::Switch)
                            && node.label() == Some("Start BroScribe at login")
                    })
                    .expect("login switch");
                (login.checked(), login.bounds().center())
            })
        };
        let (on, point) = inspect(&mut visual);
        assert_eq!(on, Some(true));
        visual.simulate_click(point, Default::default());
        visual.run_until_parked();
        assert_eq!(inspect(&mut visual).0, Some(false));
    }

    /// SET-05: the Main landmark and the page title it holds are named
    /// differently, read through the names GPUI writes for them (the
    /// landmark is named by `aria_label`, which `spoken_log` doesn't record).
    #[test]
    fn the_settings_landmark_is_not_named_like_its_title() {
        use crate::ui::a11y_name;
        let (landmark_id, landmark_role, landmark) =
            a11y_name(&settings_landmark_in(crate::i18n::Locale::EnUs))
                .expect("the landmark is a node");
        let page_title =
            crate::i18n::t_in(crate::i18n::Locale::EnUs, crate::i18n::Key::SettingsTitle);
        assert_eq!(
            (landmark_id.as_str(), landmark_role, landmark.as_str()),
            ("settings", Role::Main, "BroScribe settings")
        );
        assert_eq!(page_title, "Settings");
        assert_ne!(landmark.to_lowercase(), page_title.to_lowercase());
    }

    #[gpui::test]
    fn settings_fields_commit_on_enter_and_blur_and_keep_independent_feedback(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
        let mut initial = Config::default();
        initial.retention = Retention::DeleteAfterDays { days: 30 };
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), initial, cli);
        let data = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        let language = view.read_with(visual, |view, _| view.language.clone());
        visual.update(|window, cx| {
            language.update(cx, |input, cx| {
                input.set_value("pt-BR", window, cx);
                cx.emit(InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                });
            });
        });
        visual.run_until_parked();
        assert_eq!(
            Config::load(&data).unwrap().default_language.as_deref(),
            Some("pt-BR")
        );

        let days = view.read_with(visual, |view, _| view.retention_days.clone());
        visual.update(|window, cx| {
            days.update(cx, |input, cx| {
                input.set_value("45", window, cx);
                cx.emit(InputEvent::Blur);
            });
        });
        visual.run_until_parked();
        assert_eq!(
            Config::load(&data).unwrap().retention,
            Retention::DeleteAfterDays { days: 45 }
        );

        std::fs::write(Config::path(&data), "[invalid").unwrap();
        visual.update(|window, cx| {
            language.update(cx, |input, cx| {
                input.set_value("en", window, cx);
                cx.emit(InputEvent::Blur);
            });
        });
        visual.run_until_parked();
        assert_eq!(
            language.read_with(visual, |input, _| input.value().to_string()),
            "pt-BR"
        );
        view.update(visual, |this, cx| {
            this.set_reading_size(ReadingSize::Large, cx)
        });
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            assert!(view.setting_notices["language"].is_error());
            assert!(view.setting_notices["reading-size"].is_error());
            assert!(view.saving.is_empty());
        });
    }

    #[gpui::test]
    fn r11_failed_maintenance_jobs_have_terminal_activity_titles(cx: &mut TestAppContext) {
        use super::maintenance::{Operation, Request};
        use broscribe_core::activity::ActivityState;

        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), "{}", false);
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        let cases = [
            (Request::Recheck, Operation::Recheck, "Voice recheck failed"),
            (
                Request::Summarise {
                    include_outdated: false,
                },
                Operation::Summarise,
                "Bulk summary failed",
            ),
            (Request::Rebuild, Operation::Rebuild, "Index rebuild failed"),
        ];
        for (request, _, _) in &cases {
            view.update(visual, |view, cx| view.run_maintenance(request.clone(), cx));
            visual.run_until_parked();
        }
        let actual = feed.read_with(visual, |feed, _| {
            cases
                .iter()
                .map(|(_, operation, _)| {
                    let row = feed
                        .items()
                        .iter()
                        .find(|row| row.id.starts_with(operation.id()))
                        .unwrap();
                    assert_eq!(row.state, ActivityState::Failed);
                    row.label.clone()
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(actual, cases.map(|(_, _, title)| title));
    }

    #[gpui::test]
    fn r54_follow_up_retention_reaches_mounted_settings_and_activity(cx: &mut TestAppContext) {
        use super::maintenance::{Operation, Request};
        use broscribe_core::activity::ActivityState;

        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::json!({
            "total": {"auto_named": 0, "suggested": 0, "demoted": 0, "cleared": 0, "skipped_busy": 0},
            "enriched": [], "queued": [], "failed": [], "skipped_existing": 0,
            "retention": {"recordings": 1, "enrollment_files_removed": 0,
                "leftovers_removed": 0, "due_dates_updated": 0, "kept_for_live_jobs": 0, "unreadable": 0},
        });
        let cli = TestCli::fake(move |_, _| Ok(report.clone()));
        let cases = [
            (
                Request::Recheck,
                Operation::Recheck,
                SettingsPage::SpeechAndVoices,
                "Voice recheck finished",
            ),
            (
                Request::Summarise {
                    include_outdated: false,
                },
                Operation::Summarise,
                SettingsPage::SummariesAndAi,
                "Bulk summary finished",
            ),
        ];
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        kit::resize(visual, 1440., 1300.);
        for (request, operation, page, title) in cases {
            view.update_in(visual, |view, window, cx| {
                view.set_page(page, window, cx);
                view.run_maintenance(request, cx);
            });
            visual.run_until_parked();
            feed.read_with(visual, |feed, _| {
                let row = feed
                    .items()
                    .iter()
                    .find(|row| row.id.starts_with(operation.id()))
                    .unwrap();
                assert_eq!(
                    (row.state, row.label.as_str()),
                    (ActivityState::DoneRecently, title)
                );
                assert!(row.progress.words.contains("Recordings deleted · 1"));
            });
            visual.update(|window, cx| {
                let scroll = view.read(cx).page_scroll.clone();
                scroll.set_offset(gpui::point(gpui::Pixels::ZERO, -scroll.max_offset().y));
                window.refresh();
            });
            draw_twice(visual);
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name.contains("Recordings deleted · 1"))
            );
        }
    }

    #[gpui::test]
    fn r12_index_rebuilt_with_search_warning_has_a_partial_activity_title(cx: &mut TestAppContext) {
        use super::maintenance::{Operation, Request};
        use broscribe_core::activity::ActivityState;

        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::json!({
            "meetings": 2, "people": 1, "vectors_pruned": 0, "skipped": [],
            "vectors_error": "synthetic_vectors_error"
        });
        let cli = TestCli::fake(move |_, _| Ok(report.clone()));
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        view.update(visual, |view, cx| {
            view.run_maintenance(Request::Rebuild, cx)
        });
        visual.run_until_parked();
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        feed.read_with(visual, |feed, _| {
            let row = feed
                .items()
                .iter()
                .find(|row| row.id.starts_with(Operation::Rebuild.id()))
                .unwrap();
            assert_eq!(row.label, "Index rebuilt · search by meaning not updated");
            assert_eq!(row.state, ActivityState::DoneWithProblems);
            assert_eq!(
                row.progress.words,
                "Search by meaning could not be updated."
            );
        });
    }

    #[gpui::test]
    fn r14_partial_index_rebuild_explains_the_first_skipped_update(cx: &mut TestAppContext) {
        use super::maintenance::{Operation, Request};

        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::json!({
            "meetings": 2, "people": 1, "vectors_pruned": 0,
            "skipped": [{"path": "/synthetic/library/meeting.json", "error": "permission denied"}]
        });
        let cli = TestCli::fake(move |_, _| Ok(report.clone()));
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        view.update(visual, |view, cx| {
            view.run_maintenance(Request::Rebuild, cx)
        });
        visual.run_until_parked();
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        feed.read_with(visual, |feed, _| {
            let row = feed
                .items()
                .iter()
                .find(|row| row.id.starts_with(Operation::Rebuild.id()))
                .unwrap();
            assert_eq!(row.label, "Index rebuilt · some updates skipped");
            assert!(
                row.progress.words.contains("Permission denied"),
                "{}",
                row.progress.words
            );
            assert!(!row.progress.words.contains("/synthetic/"));
        });
    }

    #[gpui::test]
    fn dismissing_one_maintenance_failure_does_not_hide_the_next(cx: &mut TestAppContext) {
        use super::maintenance::{Operation, Request};
        use broscribe_core::activity::ActivityState;

        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), "{}", false);
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let run = |vcx: &mut gpui::VisualTestContext| {
            view.update(vcx, |view, cx| view.run_maintenance(Request::Recheck, cx));
            vcx.run_until_parked();
            let feed = state.read_with(vcx, |state, _| state.activity().clone());
            feed.read_with(vcx, |feed, _| {
                let mut runs = feed
                    .items()
                    .iter()
                    .filter(|item| item.id.starts_with(Operation::Recheck.id()));
                let run = runs.next().expect("maintenance Activity item");
                assert_eq!(run.state, ActivityState::Failed);
                assert!(runs.next().is_none(), "the operation bucket holds one run");
                let attempt = run.failure_attempt.clone().expect("maintenance attempt");
                assert_eq!(run.id, format!("{}:{attempt}", Operation::Recheck.id()));
                (run.id.clone(), attempt)
            })
        };
        let first = run(vcx);
        state.update(vcx, |state, cx| {
            state.dismiss_job_failure(first.0.clone(), first.1.clone(), cx)
        });
        let second = run(vcx);
        assert_ne!(first.0, second.0);
        assert_ne!(first.1, second.1);
        state.read_with(vcx, |state, _| {
            assert!(state.job_failure_dismissed(&first.0, &first.1));
            assert!(!state.job_failure_dismissed(&second.0, &second.1));
        });
    }

    #[gpui::test]
    fn r62_storage_shows_older_recordings_note_with_no_review_action(cx: &mut TestAppContext) {
        use broscribe_core::ledger::{Kind, Owner, Store};

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), config, dir.path().join("no-such-cli"));
        visual.update(|window, cx| {
            let lib = state.read(cx).library().clone();
            let id = lib.new_meeting_id().unwrap();
            let audio = super::super::retention_fixtures::due_recording(&lib, &id);
            let store = Store::library(lib.root());
            let owner = Owner::Meeting(id);
            store.record(&owner, &audio, Kind::Recording).unwrap();
            store
                .update(&owner, |ledger| {
                    ledger
                        .entries
                        .iter_mut()
                        .for_each(|entry| entry.legacy = Some(true));
                })
                .unwrap();
            state.update(cx, |state, cx| state.refresh_activity(cx));
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::Storage, window, cx)
            });
        });
        kit::resize(visual, 1440., 1300.);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("storage-older-note")).1,
                "Older recordings made before you updated stay on your disk."
            );
            assert!(tree.all("storage-older-review").is_empty());
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.name.contains("Review older recordings"))
            );
        });
    }

    #[gpui::test]
    fn apply_retention_previews_overrides_under_keep_forever_and_restores_focus(
        cx: &mut TestAppContext,
    ) {
        use super::maintenance::Operation;

        let dir = tempfile::tempdir().unwrap();
        let reply = dry_run_reply(
            RetentionPreview {
                recordings: 2,
                bytes: 2_000_000,
                voice_readings: 1,
                ..Default::default()
            },
            0,
        );
        let cli = retention_cli(dir.path(), &reply, false);
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.simulate_resize(gpui::size(px(960.), px(1300.)));
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Storage, window, cx);
            })
        });
        vcx.run_until_parked();
        draw_twice(vcx);
        vcx.update(|window, cx| {
            view.read(cx).page_scroll.scroll_to_bottom();
            window.refresh();
        });
        draw_twice(vcx);
        let preview = |vcx: &mut gpui::VisualTestContext| {
            click_button(vcx, Operation::Retention.id());
        };
        preview(vcx);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let dialog = tree
                .nodes
                .iter()
                .find(|node| node.role == "AlertDialog")
                .unwrap();
            assert_eq!(dialog.name, "Apply the retention rule now?");
            assert!(dialog.description.contains("2 recordings"));
            assert!(dialog.description.contains("learned voices"));
            let json: Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let focus = json["gpui_focus"].as_str().unwrap();
            assert_eq!(
                json["nodes"][focus]["element_id"],
                "Name(\"settings-operation-cancel\")"
            );
        });
        assert_eq!(dry_runs(dir.path()), 1);
        assert!(!cli_log(dir.path()).contains("--expect-policy"));
        click_button(vcx, "settings-operation-cancel");
        assert!(!has_dialog(vcx));
        vcx.update(|window, cx| {
            assert!(
                view.read(cx)
                    .maintenance
                    .focus(Operation::Retention)
                    .unwrap()
                    .is_focused(window)
            );
        });
        preview(vcx);
        click_button(vcx, "settings-operation-accept");
        assert!(!has_dialog(vcx));
        assert!(cli_log(dir.path()).contains("retention apply --expect-policy keep"));
        preview(vcx);
        let opener = view.read_with(vcx, |view, _| {
            view.maintenance
                .focus(Operation::Retention)
                .unwrap()
                .clone()
        });
        assert!(has_dialog(vcx));
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!has_dialog(vcx));
        vcx.update(|window, _| assert!(opener.is_focused(window)));
        assert_eq!(cli_log(dir.path()).matches("--expect-policy").count(), 1);
    }

    #[gpui::test]
    fn settings_panes_have_one_title_and_named_subsections(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, main, view, vcx) =
            settings_host_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        for page in SettingsPage::ALL {
            vcx.update(|window, cx| {
                main.update(cx, |main, cx| {
                    assert!(main.select_settings_page(page, false, window, cx));
                });
                view.update(cx, |view, cx| {
                    if page == SettingsPage::SpeechModels {
                        view.models.advanced = true;
                        let list = parse_models_list(&serde_json::json!({
                            "models": [{
                                "id": "synthetic-model-id",
                                "display_name": "Synthetic model",
                                "roles": ["asr"],
                                "state": "installed"
                            }]
                        }));
                        view.state
                            .read(cx)
                            .model_catalog()
                            .clone()
                            .update(cx, |c, cx| c.set_list_for_tests(list, cx));
                    }
                });
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let expected: Vec<_> = SettingsPage::ALL.iter().map(|p| p.title()).collect();
                let pane_list = &tree.nodes[tree.find("settings-sidebar-owner")];
                let names: Vec<_> = pane_list
                    .children
                    .iter()
                    .map(|index| tree.nodes[*index].name.as_str())
                    .collect();
                assert_eq!(names, expected);
                assert_eq!(pane_list.role, "ListBox");
                assert_eq!(pane_list.name, "Settings panes");
                assert!(
                    pane_list
                        .children
                        .iter()
                        .all(|index| tree.nodes[*index].role == "ListBoxOption")
                );
                tree.assert_title("toolbar-title");
                assert_eq!(
                    tree.read(tree.find("toolbar-title")),
                    ("Heading", page.title())
                );
                tree.assert_heading(
                    match page {
                        SettingsPage::Calendars => "calendars-heading",
                        SettingsPage::Updates => "updates-title",
                        _ => "settings-page-title",
                    },
                    2,
                );
                if page == SettingsPage::General {
                    assert_eq!(
                        tree.read(tree.find("settings-reading-size-title")),
                        ("Label", "Text size")
                    );
                    assert_eq!(
                        tree.read(tree.find("open-setup")),
                        ("Button", "Open setup assistant")
                    );
                }
                if page == SettingsPage::SummariesAndAi {
                    assert_eq!(
                        tree.read(tree.find("settings-providers-note")),
                        (
                            "Label",
                            i18n::t_in(Locale::EnUs, Key::SettingsProvidersNote)
                        ),
                    );
                }
                if page == SettingsPage::Recording {
                    tree.assert_heading("settings-mic-title", 3);
                }
                let expected_action = match page {
                    SettingsPage::General => Some("Refresh status"),
                    SettingsPage::SpeechAndVoices => Some("Preview changes"),
                    SettingsPage::SummariesAndAi => Some("Preview summaries"),
                    SettingsPage::Storage => Some("Preview retention"),
                    SettingsPage::About => {
                        for name in [
                            "Check library",
                            "Preview repair",
                            "Rebuild index",
                            "Copy diagnostics",
                            "Keyboard shortcuts",
                            "Open setup assistant",
                            "Third-party licenses",
                        ] {
                            assert!(
                                tree.nodes
                                    .iter()
                                    .any(|node| node.role == "Button" && node.name == name),
                                "{name}"
                            );
                        }
                        assert!(tree.all("about-signing").is_empty());
                        assert!(tree.all("about-notarization").is_empty());
                        Some("Check installation")
                    }
                    _ => None,
                };
                if let Some(name) = expected_action {
                    assert!(
                        tree.nodes
                            .iter()
                            .any(|node| node.role == "Button" && node.name == name),
                        "{name}"
                    );
                }
                if page == SettingsPage::SpeechAndVoices {
                    tree.assert_heading("settings-speaker-grouping-title", 3);
                    let choices = &tree.nodes[tree.find("speaker-grouping")];
                    assert_eq!(choices.name, "Speaker grouping");
                    assert!(
                        tree.nodes
                            .iter()
                            .any(|node| node.name == "Suggest duplicates (%)")
                    );
                    assert!(
                        tree.nodes
                            .iter()
                            .any(|node| node.name == "Merge automatically (%)")
                    );
                }
                if page == SettingsPage::SpeechModels {
                    tree.assert_heading("settings-models-role-asr", 3);
                    assert_eq!(
                        tree.read(tree.find("model-asr-synthetic-model-id-name")),
                        ("Label", "Synthetic model")
                    );
                    assert!(
                        tree.nodes
                            .iter()
                            .any(|node| node.name == "Show details for Synthetic model")
                    );
                    assert!(
                        !tree
                            .nodes
                            .iter()
                            .any(|node| node.name == "synthetic-model-id")
                    );
                }
            });
        }
    }

    /// SET-05: every text of the Settings page is its own named node with a
    /// stable ID; waits are Pending lines (`Status`) and failures Failed
    /// lines (`Alert`), never colour alone.
    #[gpui::test]
    fn settings_texts_are_named_nodes_with_waits_and_failures_by_role(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{self, node};

        let dir = tempfile::tempdir().unwrap();
        let (_state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let pages = [
            SettingsPage::General,
            SettingsPage::Recording,
            SettingsPage::Storage,
            SettingsPage::SpeechAndVoices,
            SettingsPage::SpeechModels,
            SettingsPage::SummariesAndAi,
            SettingsPage::Privacy,
        ];
        window
            .update(cx, |this, _, _| this.models.advanced = true)
            .unwrap();
        // Said twice on purpose: a row under a heading of the same name, and the
        // models once more in the full list below their cards.
        let repeats = [
            "system-check-microphone",
            "settings-language-title",
            "settings-search-by-meaning",
            "settings-models-error",
            "model-asr-synthetic-asr-name",
            "model-asr-synthetic-asr-size",
            "model-asr-synthetic-asr-state",
            "model-asr-synthetic-asr-pull-result",
        ];
        // Each page as a visit draws it: entered, settled, then changed.
        let named =
            |cx: &mut TestAppContext,
             change: &dyn Fn(&mut SettingsView, &mut Context<SettingsView>)| {
                let mut all = Vec::new();
                for page in pages {
                    window
                        .update(cx, |this, window, cx| this.set_page(page, window, cx))
                        .unwrap();
                    cx.run_until_parked();
                    let named = window
                        .update(cx, |this, window, cx| {
                            change(this, cx);
                            let named =
                                spoken_log::while_building(|| Render::render(this, window, cx)).1;
                            // Settling the next page would restart on the library.
                            this.library_switch = LibrarySwitch::Idle;
                            named
                        })
                        .unwrap();
                    let (twice, once): (Vec<_>, Vec<_>) = named
                        .into_iter()
                        .partition(|(id, ..)| repeats.contains(&id.as_str()));
                    for group in [once, twice] {
                        spoken_log::assert_distinct(&group, &["system-check-*-state"]);
                        all.extend(group);
                    }
                }
                all
            };

        // Loaded: titles, headings and values are named; the synthetic CLI's
        // open-at-login answer is unexpected, so that line is an alert.
        let loaded = named(cx, &|_, _| {});
        for (id, role, text) in [
            ("settings-page-title", Role::Heading, "General"),
            ("settings-summaries", Role::Heading, "Summaries"),
            ("settings-mic-title", Role::Heading, "Microphone"),
            ("settings-language-title", Role::Label, "Meeting language"),
            ("settings-reading-size-title", Role::Label, "Text size"),
            (
                "settings-live-identity-title",
                Role::Label,
                "Live speaker recognition",
            ),
            (
                "settings-login-title",
                Role::Label,
                "Start BroScribe at login",
            ),
            (
                "settings-login-error",
                Role::Alert,
                "Couldn't change this setting. BroScribe got an answer it didn't expect.",
            ),
            (
                "storage-handling-title",
                Role::Heading,
                "Imported recordings",
            ),
            ("storage-retention-title", Role::Heading, "Keep recordings"),
            (
                "settings-enrollment-heading",
                Role::Heading,
                "Your voice reading",
            ),
            ("settings-enrollment-state", Role::Label, "Not recorded yet"),
            (
                "settings-auto-enrich-title",
                Role::Label,
                "Summarize imported recordings automatically",
            ),
            (
                "settings-summary-instructions-title",
                Role::Label,
                "What should summaries focus on?",
            ),
        ] {
            assert_eq!(node(&loaded, id), (role, text), "{id}");
        }
        let (role, folder) = node(&loaded, "settings-library-folder");
        assert_eq!(role, Role::Label);
        assert!(folder.starts_with("Library folder: "), "{folder}");

        let models = || {
            parse_models_list(&serde_json::json!({"models": [
                {"id": "synthetic-asr", "display_name": "Synthetic speech model", "roles": ["asr"], "license": "MIT",
                 "license_verified": true, "bytes": 1024, "state": "missing",
                 "active_for": ["asr"]}
            ]}))
        };
        // A page that shows models reads a failed list again when it is entered,
        // so the failure is set on each page.
        let fail_models = |this: &SettingsView, cx: &mut Context<SettingsView>| {
            let catalog = this.state.read(cx).model_catalog().clone();
            catalog.update(cx, |c, cx| {
                c.set_error_for_tests("Synthetic cause.".into(), cx);
                *c.list_mut_for_tests() = models();
                *c.doctor_mut_for_tests() =
                    Some(Err(CliError::answered("synthetic", "Synthetic cause.")));
                c.pulls_mut_for_tests().insert(
                    "synthetic-asr".into(),
                    PullState::Failed(crate::model_catalog::DownloadFailure::new(
                        Some("Synthetic speech model"),
                        CliError::answered("io", "/synthetic/private/partial: disk full"),
                    )),
                );
            });
        };

        // Waits read as statuses.
        let waiting = named(cx, &|this, cx| {
            this.mics.loading = true;
            this.mics.devices = None;
            this.enrollment.loaded = false;
            this.library_switch = LibrarySwitch::Waiting(PathBuf::from("/synthetic/library"));
            let catalog = this.state.read(cx).model_catalog().clone();
            catalog.update(cx, |c, cx| {
                c.clear_for_tests(cx);
                *c.list_mut_for_tests() = models();
                c.pulls_mut_for_tests()
                    .insert("synthetic-asr".into(), PullState::Cancelling);
            });
        });
        for (id, text) in [
            ("settings-mic-loading", "Looking for microphones…"),
            ("settings-models-loading", "Checking models…"),
            (
                "settings-enrollment-state",
                "Looking for your voice reading…",
            ),
            ("model-asr-synthetic-asr-state", "Canceling the download…"),
        ] {
            assert_eq!(node(&waiting, id), (Role::Status, text), "{id}");
        }
        let (role, switching) = node(&waiting, "settings-library-switching");
        assert_eq!(role, Role::Status);
        assert!(switching.starts_with("Switches to "), "{switching}");
        // Model rows: the role is a heading, the model and its state labels.
        assert_eq!(
            node(&waiting, "settings-models-role-asr"),
            (Role::Heading, "Transcription")
        );
        assert_eq!(
            node(&waiting, "model-asr-synthetic-asr-name"),
            (Role::Label, "Synthetic speech model")
        );

        // Failures read as alerts, each beside its control.
        let failed = named(cx, &|this, cx| {
            this.mics.loading = false;
            this.mics.error = Some(CliError::answered("synthetic", "Synthetic cause."));
            this.mics.result = Some(MicResult::Failed(CliError::answered(
                "synthetic",
                "Synthetic cause.",
            )));
            fail_models(this, cx);
            this.enrollment.loaded = true;
            let cause = setup::SetupCause::Label(Key::FeedbackCauseCanceled);
            this.enrollment.error = Some(SettingNotice::Failure(
                Key::FeedbackSettingsReadingCheck,
                cause.clone(),
            ));
            this.setting_notices.insert(
                "reading-size",
                SettingNotice::Failure(Key::SettingsSaveFailed, cause),
            );
            this.instructions_notice = Some(Err(crate::jobs::cancelled_error()));
        });
        for (id, text) in [
            (
                "settings-mic-error",
                "Couldn't list the microphones. Synthetic cause.",
            ),
            (
                "settings-mic-result",
                "Couldn't change the microphone. Synthetic cause.",
            ),
            (
                "settings-models-error",
                "Couldn't list the models. Synthetic cause.",
            ),
            (
                "settings-models-verified",
                "Couldn't check the models. Synthetic cause.",
            ),
            (
                "model-asr-synthetic-asr-pull-result",
                "Couldn't download Synthetic speech model. The download didn't finish. Check your \
                 connection, then try again.",
            ),
            (
                "settings-enrollment-state",
                "Couldn't check for your voice reading. It was canceled.",
            ),
            (
                "status-reading-size",
                "Couldn't save the settings. It was canceled.",
            ),
            (
                "settings-summary-instructions-notice",
                "Couldn't save the instructions. It was canceled. Your text is kept.",
            ),
        ] {
            assert_eq!(node(&failed, id), (Role::Alert, text), "{id}");
        }

        for locale in [crate::i18n::Locale::PtBr, crate::i18n::Locale::FrFr] {
            let translated = named(cx, &|this, cx| {
                crate::i18n::apply_locale(locale, cx);
                fail_models(this, cx);
            });
            for id in ["settings-models-error", "settings-models-verified"] {
                let (role, words) = node(&translated, id);
                assert_eq!(role, Role::Alert);
                assert!(
                    words.ends_with(crate::i18n::t_in(locale, Key::FeedbackCauseRefusal)),
                    "{words}"
                );
            }
            let (_, download) = node(&translated, "model-asr-synthetic-asr-pull-result");
            assert!(download.contains("Synthetic speech model"));
            assert!(
                download.ends_with(crate::i18n::t_in(locale, Key::FeedbackModelConnection)),
                "{download}"
            );
            assert!(!download.contains("/synthetic"));
        }
        cx.update(|cx| crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx));

        // Successes are statuses with their words.
        let done = named(cx, &|this, cx| {
            this.mics.result = Some(MicResult::DefaultSaved);
            let catalog = this.state.read(cx).model_catalog().clone();
            catalog.update(cx, |c, _| {
                *c.doctor_mut_for_tests() = Some(Ok(serde_json::json!({"ok": true, "models": []})));
            });
            this.setting_notices
                .insert("enrollment", SettingNotice::ReadingsDeleted(1));
            this.instructions_notice = Some(Ok(Key::SettingsSummariesInstructionsSaved));
        });
        for (id, text) in [
            (
                "settings-mic-result",
                "Recording with the system default microphone.",
            ),
            (
                "settings-models-verified",
                "All models in use are downloaded and intact.",
            ),
            (
                "status-enrollment",
                "Deleted your voice reading. BroScribe still recognizes your voice.",
            ),
            ("settings-summary-instructions-notice", "Saved."),
        ] {
            assert_eq!(node(&done, id), (Role::Status, text), "{id}");
        }
    }

    #[test]
    fn model_names_and_missing_requirements_come_from_the_registry() {
        let registry = broscribe_models::Registry::builtin().unwrap();
        assert!(!registry.models.is_empty());
        assert!(registry.models.iter().all(|entry| {
            entry
                .display_name
                .as_deref()
                .is_some_and(|name| name != entry.id)
        }));

        let list = parse_models_list(&serde_json::json!({
            "profile_models": ["required", "installed"],
            "models": [
                {"id": "required", "display_name": "Acorn", "bytes": 1_000_000, "state": "missing"},
                {"id": "installed", "display_name": "Beech", "state": "installed"},
                {"id": "optional", "display_name": "Clover", "state": "missing"}
            ],
        }));
        let required = list.missing_profile_models();
        assert_eq!(required.len(), 1);
        assert_eq!(
            list.model_name_in(crate::i18n::Locale::EnUs, &required[0].id),
            "Acorn"
        );
        assert_eq!(
            transcription_block_in(Locale::EnUs, &required).as_deref(),
            Some("Transcription can’t run until 1 model is downloaded (1.0 MB).")
        );
        assert_eq!(
            model_state_label("corrupt: checksum", crate::i18n::Locale::EnUs),
            "Damaged. Download again."
        );
        assert!(transcription_block_in(Locale::EnUs, &[]).is_none());
    }

    #[test]
    fn login_description_names_the_platform_surface() {
        use broscribe_platform::StatusIconPlace::*;
        use general::login_description;
        assert!(login_description(MenuBar).contains("menu bar"));
        assert!(login_description(NotificationArea).contains("Show hidden icons"));
        assert!(login_description(SystemTray).contains("system tray"));
        assert!(login_description(NoTrayHost).contains("opens its window"));
    }

    #[gpui::test]
    fn one_meeting_app_rule_is_saved_at_a_time(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("saves.log");
        // An agent that does not reload does not answer a status read either.
        let answers = Arc::new(AtomicBool::new(true));
        let cli = TestCli::fake({
            let (log, answers) = (log.clone(), answers.clone());
            move |req, _| {
                let joined = req.joined();
                if joined.contains("detect policy ") {
                    crate::test_support::append_log_line(&log, &joined);
                    Ok(serde_json::json!({"daemon_reloaded": answers.load(SeqCst)}))
                } else if joined.contains("detect status") && !answers.load(SeqCst) {
                    Err(CliError::new("timeout", "No answer."))
                } else {
                    Ok(serde_json::json!({"apps": [
                        {"app_id": "acorn", "name": "Acorn", "policy": "auto"},
                        {"app_id": "beech", "name": "Beech", "policy": "auto"}
                    ]}))
                }
            }
        });
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let (_, window) = settings_window_with(cx, dir.path(), mic, cli);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        window
            .update(&mut visual, |view, window, cx| {
                view.set_page(SettingsPage::Recording, window, cx);
                view.load_meeting_apps(cx);
            })
            .unwrap();
        visual.run_until_parked();
        let saves = |visual: &mut gpui::VisualTestContext, apps: [&str; 2]| {
            window
                .update(visual, |view, _, cx| {
                    for app in apps {
                        view.change_meeting_policy(app.into(), "off".into(), cx);
                    }
                })
                .unwrap();
            visual.run_until_parked();
            std::fs::read_to_string(&log).unwrap().lines().count()
        };
        answers.store(false, SeqCst);
        assert_eq!(saves(&mut visual, ["acorn", "beech"]), 1);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        tree.find("meeting-app-result-acorn");
        assert!(tree.all("meeting-app-result-beech").is_empty());
        // The failed read left the rules, and says so beside them.
        tree.find("meeting-app-acorn");
        tree.find("meeting-apps-error");
        // The next save reaches the agent, which loads every rule.
        answers.store(true, SeqCst);
        assert_eq!(saves(&mut visual, ["beech", "acorn"]), 2);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("meeting-app-result-acorn").is_empty());
        assert!(tree.all("meeting-apps-error").is_empty());
    }

    #[gpui::test]
    fn recording_and_transcription_settings_expose_pane_controls(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, window) = settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        window.update(&mut visual, |view, window, cx| {
            view.set_page(SettingsPage::Recording, window, cx);
            view.meeting_apps = Some(Ok(setup::parse_meeting_apps(&serde_json::json!({
                "apps": [{"app_id": "acorn", "name": "Acorn Call", "policy": "ask", "installed": true}]
            }))));
        }).unwrap();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for id in ["live-identity", "consent-reminder", "browser-calls"] {
                assert_eq!(tree.read(tree.find(id)).0, "Switch");
            }
            for id in [
                "recording-meeting-apps",
                "recording-system-checks",
                "recording-run-audio-check",
            ] {
                tree.find(id);
            }
            use broscribe_platform::{HostPlatform, SettingsPane, SystemSettingsOpener as _};
            let opener = NativePlatform::system_settings();
            if opener.supports(SettingsPane::Microphone) {
                let label = if opener.host_platform() == HostPlatform::Windows {
                    "Open privacy settings"
                } else {
                    "Open System Settings"
                };
                let privacy = tree.assert_button_label("system-check-microphone-open", label);
                assert_eq!(privacy.description, "System permissions for Microphone");
            }
        });
        window.update(&mut visual, |view, window, cx| {
            view.set_page(SettingsPage::SpeechAndVoices, window, cx);
            let list = parse_models_list(&serde_json::json!({
                "profile_models": ["acorn"],
                "profiles": [{"id": "example", "asr": "acorn", "languages": ["*"], "active": true}],
                "models": [{"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "missing"}]
            }));
            view.state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(list, cx));
        }).unwrap();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for id in [
                "transcription-download-all",
                "settings-word-list",
                "settings-words-save",
            ] {
                tree.find(id);
            }
            assert!(
                tree.nodes
                    .iter()
                    .all(|node| node.name != "Models run locally. Downloads are verified.")
            );
        });
        window
            .update(&mut visual, |view, window, cx| {
                view.set_page(SettingsPage::SpeechModels, window, cx);
            })
            .unwrap();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for id in ["settings-speech-models", "settings-models-advanced"] {
                tree.find(id);
            }
        });
        window
            .update(&mut visual, |view, window, cx| {
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
            })
            .unwrap();
        window
            .update(&mut visual, |view, _, cx| {
                let catalog = view.state.read(cx).model_catalog().clone();
                catalog.update(cx, |c, cx| {
                    let mut list = c.list().clone();
                    list.rows[0].state = "installed".into();
                    c.set_list_for_tests(list, cx);
                });
                cx.notify();
            })
            .unwrap();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("transcription-models-ready")).1,
                "All models in use are downloaded."
            );
        });
        window
            .update(&mut visual, |view, window, cx| {
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
            })
            .unwrap();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for id in [
                "settings-enrollment-heading",
                "settings-voice-record",
                "settings-speaker-naming-title",
            ] {
                tree.find(id);
            }
        });
    }

    #[gpui::test]
    fn word_list_shows_terms_keeps_input_wide_and_removes_the_selected_term(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (seed, ()) = Config::update(&data, |config| {
            config.hotwords = vec!["Acorn Labs".into(), "Sabiá".into()];
            Ok(())
        })
        .unwrap();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(640.), px(480.)));
        window
            .update(&mut visual, |view, window, cx| {
                state.update(cx, |state, cx| state.set_config(seed, cx));
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
                view.page_scroll
                    .scroll_to_top_of_item(SpeechAndVoicesCard::WordList.scroll_index());
                view.words
                    .update(cx, |input, cx| input.set_value("TEST", window, cx));
            })
            .unwrap();
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.set_rem_size(px(21.));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for (id, text) in [
                ("settings-word-count", "2 words saved"),
                ("settings-saved-word-0", "Acorn Labs"),
                ("settings-saved-word-1", "Sabiá"),
                ("settings-remove-word-1", "Remove Sabiá from the word list"),
                ("settings-words-save", "Add"),
            ] {
                assert_eq!(tree.read(tree.find(id)).1, text);
            }
        });
        window
            .update(&mut visual, |view, _, cx| {
                let input = view.words.read(cx);
                let card = view
                    .page_scroll
                    .bounds_for_item(SpeechAndVoicesCard::WordList.scroll_index())
                    .unwrap();
                let editor = input.input_bounds();
                assert!(editor.size.width > card.size.width * 0.75, "{editor:?}");
                let first = input.range_to_bounds(&(0..1)).unwrap();
                let last = input.range_to_bounds(&(3..4)).unwrap();
                assert_eq!(first.origin.y, last.origin.y);
                assert!(last.origin.x > first.origin.x);
            })
            .unwrap();

        // Another writer adds terms while Settings is showing the old list.
        let long_word = "SyntheticWord".repeat(12);
        Config::update(&data, |config| {
            config.hotwords.push("Juniper".into());
            config.hotwords.push(long_word.clone());
            Ok(())
        })
        .unwrap();
        visual.simulate_resize(gpui::size(px(640.), px(900.)));
        window
            .update(&mut visual, |view, window, _| {
                view.page_scroll
                    .scroll_to_top_of_item(SpeechAndVoicesCard::WordList.scroll_index());
                window.refresh();
            })
            .unwrap();
        visual.run_until_parked();
        crate::ui::kit::dialog_gate::click(&mut visual, "settings-remove-word-1", Role::Button);
        assert_eq!(
            Config::load(&data).unwrap().hotwords,
            ["Acorn Labs", "Juniper", long_word.as_str()]
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("settings-saved-word-1")).1, "Juniper");
            assert!(!tree.nodes.iter().any(|node| node.name == "Sabiá"));
        });
        let scroll = window
            .update(&mut visual, |view, _, _| view.page_scroll.clone())
            .unwrap();
        visual.update(|window, _| {
            scroll.scroll_to_top_of_item(SpeechAndVoicesCard::WordList.scroll_index());
            window.refresh();
        });
        crate::ui::kit::dialog_gate::click(&mut visual, "settings-remove-word-2", Role::Button);
        assert_eq!(
            Config::load(&data).unwrap().hotwords,
            ["Acorn Labs", "Juniper"]
        );
        window
            .update(&mut visual, |view, _, cx| {
                assert_eq!(view.words.read(cx).value().as_ref(), "TEST");
            })
            .unwrap();
    }

    #[gpui::test]
    fn model_catalog_fits_the_settings_pane_at_the_largest_text_size(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.appearance.reading_size = ReadingSize::Largest;
            state.set_config(config, cx);
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(640.), px(480.)));
        window.update(&mut visual, |view, window, cx| {
            view.set_page(SettingsPage::SpeechModels, window, cx);
            view.models.advanced = true;
            view.models.details = Some("model-asr-clover".into());
            let list = parse_models_list(&serde_json::json!({"models": [
                {"id": "acorn", "display_name": "Acorn", "roles": ["asr", "live"], "state": "installed",
                 "active_for": ["live"], "license_verified": true},
                {"id": "clover", "display_name": "Clover Voice", "roles": ["asr"], "state": "installed",
                 "license_verified": true, "download_hosts": ["huggingface.co", "raw.githubusercontent.com"]},
                {"id": "birch", "display_name": "Birch Transcription Model With A Longer Name", "roles": ["asr"],
                 "state": "missing", "has_model_files": true, "license_verified": true},
                {"id": "elm", "display_name": "Elm", "roles": ["asr"], "state": "missing",
                 "platform_supported": false, "license_verified": true},
                {"id": "fir", "display_name": "Fir", "roles": ["asr"], "state": "missing",
                 "license_verified": true}
            ]}));
            let catalog = view.state.read(cx).model_catalog().clone();
            catalog.update(cx, |c, cx| {
                c.set_list_for_tests(list, cx);
                c.pulls_mut_for_tests()
                    .insert("fir".into(), PullState::Running(Some(42)));
            });
        }).unwrap();
        let scroll = window
            .update(&mut visual, |view, _, _| view.page_scroll.clone())
            .unwrap();
        visual.update(|window, cx| {
            crate::ui::apply_reading_size(ReadingSize::Largest, cx);
            window.set_rem_size(cx.theme().font_size);
            assert_eq!(window.rem_size(), px(32.));
            window.draw(cx).clear(cx);
            scroll.scroll_to_top_of_item(SpeechModelsCard::AdvancedModels.scroll_index());
            window.refresh();
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name == "Use Clover Voice")
            );
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name == "Delete Clover Voice")
            );
            assert!(!tree.nodes.iter().any(|node| node.name == "Delete Acorn"));
            assert_eq!(tree.read(tree.find("model-asr-clover-id")).1, "clover");
            assert_eq!(
                tree.read(tree.find("model-asr-birch-state")).1,
                "Incomplete download"
            );
            assert_eq!(
                tree.read(tree.find("model-asr-elm-state")).1,
                "Unavailable on this computer"
            );
            assert_eq!(
                tree.read(tree.find("pull-asr-fir")).1,
                "Downloading Fir: 42%"
            );
        });
        let catalog = visual.debug_bounds("model-catalog").unwrap();
        let card = scroll
            .bounds_for_item(SpeechModelsCard::AdvancedModels.scroll_index())
            .unwrap();
        assert!(catalog.right() <= card.right(), "{catalog:?} vs {card:?}");
        for selector in [
            "model-asr-acorn-row",
            "model-asr-clover-row",
            "model-asr-birch-row",
            "model-asr-elm-row",
            "model-asr-fir-row",
        ] {
            let row = visual.debug_bounds(selector).unwrap();
            assert!(
                row.right() <= catalog.right(),
                "{selector}: {row:?} vs {catalog:?}"
            );
        }
        assert_eq!(scroll.max_offset().x, px(0.));
    }

    #[gpui::test]
    fn speech_model_warning_uses_the_summary_card_width(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, window) = settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(880.), px(720.)));
        window
            .update(&mut visual, |this, window, cx| {
                this.set_page(SettingsPage::SpeechAndVoices, window, cx);
                let list = parse_models_list(&serde_json::json!({
                    "models": [{"id":"birch","roles":["vad"],"state":"missing","bytes":12_000_000}],
                    "profile_models":["birch"]
                }));
                let catalog = this.state.read(cx).model_catalog().clone();
                catalog.update(cx, |c, cx| c.set_list_for_tests(list, cx));
            })
            .unwrap();
        let scroll = window
            .update(&mut visual, |view, _, _| view.page_scroll.clone())
            .unwrap();
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            for locale in Locale::ALL {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    crate::ui::apply_reading_size(size, cx);
                    window.set_rem_size(cx.theme().font_size);
                    window.draw(cx).clear(cx);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    tree.find("transcription-download-all");
                    assert_eq!(
                        tree.read(tree.find("settings-active-asr-name")).1,
                        i18n::t_in(locale, Key::SetupUnnamedModel)
                    );
                });
                let warning = visual.debug_bounds("transcription-blocked").unwrap();
                let card = scroll
                    .bounds_for_item(SpeechAndVoicesCard::ModelStatus.scroll_index())
                    .unwrap();
                assert!(
                    warning.size.width > card.size.width * 0.7,
                    "{size:?} {locale:?} {warning:?} vs {card:?}"
                );
            }
        }
    }

    #[gpui::test]
    fn advanced_model_progress_has_a_named_percentage(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, window) = settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        window.update(cx, |this, window, cx| {
            this.set_page(SettingsPage::SpeechModels, window, cx);
            this.models.advanced = true;
            let list = parse_models_list(&serde_json::json!({"models":[
                {"id":"acorn", "display_name":"Acorn", "roles":["asr"], "state":"missing", "bytes":3456789}
            ]}));
            let catalog = this.state.read(cx).model_catalog().clone();
            catalog.update(cx, |c, cx| {
                c.set_list_for_tests(list, cx);
                c.pulls_mut_for_tests()
                    .insert("acorn".into(), PullState::Running(Some(42)));
            });
        }).unwrap();
        for locale in Locale::ALL {
            cx.update_window(window.into(), |_, window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("pull-asr-acorn")).1,
                    i18n::fmt_in(
                        locale,
                        Key::SettingsModelsDownloadProgress,
                        &[
                            ("model", "Acorn"),
                            ("percent", &crate::ui::format::percent_in(locale, 42))
                        ]
                    )
                );
                assert_eq!(
                    tree.read(tree.find("pull-cancel-asr-acorn")).1,
                    i18n::t_in(locale, Key::CommonCancel)
                );
                assert_eq!(
                    tree.read(tree.find("model-asr-acorn-size")).1,
                    crate::ui::format::bytes_in(locale, 3_456_789)
                );
            })
            .unwrap();
        }
    }

    #[gpui::test]
    fn download_and_use_waits_for_a_successful_model_pull(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("model-commands.log");
        let fail = dir.path().join("fail");
        let cli = {
            let log = log.clone();
            let fail = fail.clone();
            TestCli::fake(move |req, _| {
                let full = req.full_joined();
                crate::test_support::append_log_line(&log, &full);
                if full.contains("models pull acorn") && fail.exists() {
                    return Err(CliError::answered("cancelled", "synthetic cancellation"));
                }
                Ok(serde_json::json!({"installed": true}))
            })
        };
        std::fs::write(&fail, "").unwrap();
        let (_, window) =
            settings_window_with(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)), cli);
        let act = |cx: &mut TestAppContext| {
            window.update(cx, |this, window, cx| {
            let list = parse_models_list(&serde_json::json!({"models": [
                {"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "missing", "license_verified":true},
                {"id": "clover", "display_name": "Clover", "active_for":["asr"]}
            ]}));
            this.state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            this.request_model("acorn".into(), Some("asr".into()), cx.focus_handle(), window, cx);
        }).unwrap()
        };
        act(cx);
        cx.run_until_parked();
        assert!(
            !std::fs::read_to_string(&log)
                .unwrap()
                .contains("models use asr acorn")
        );
        window
            .update(cx, |this, _, cx| {
                let catalog = this.state.read(cx).model_catalog().read(cx);
                assert_eq!(catalog.pulls().get("acorn"), Some(&PullState::Cancelled));
                assert_eq!(
                    catalog
                        .outcomes()
                        .get(&("asr".into(), "acorn".into()))
                        .unwrap()
                        .words_in(i18n::locale(cx)),
                    "Still using Clover."
                );
            })
            .unwrap();
        std::fs::remove_file(fail).unwrap();
        act(cx);
        cx.run_until_parked();
        let lines = std::fs::read_to_string(&log).unwrap();
        assert!(
            lines.rfind("models pull acorn").unwrap()
                < lines.rfind("models use asr acorn").unwrap()
        );
        window
            .update(cx, |this, _, cx| {
                let catalog = this.state.read(cx).model_catalog().read(cx);
                assert_eq!(catalog.pulls().get("acorn"), Some(&PullState::Done))
            })
            .unwrap();

        std::fs::write(&log, "").unwrap();
        window.update(cx, |this, window, cx| {
            let list = parse_models_list(&serde_json::json!({"models": [
                {"id": "acorn", "state": "installed", "roles": ["asr"], "license_verified": true}
            ]}));
            this.state
                .read(cx)
                .model_catalog()
                .clone()
                .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            this.request_model("acorn".into(), Some("asr".into()), cx.focus_handle(), window, cx);
        }).unwrap();
        cx.run_until_parked();
        let lines = std::fs::read_to_string(&log).unwrap();
        assert!(lines.contains("models use asr acorn --require-installed"));
        assert!(!lines.contains("models pull"));
    }

    #[gpui::test]
    fn download_all_stops_on_failure_and_keeps_completed_models(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("download-commands.log");
        let models = serde_json::json!({
            "profile_models": ["acorn", "beech", "clover"],
            "models": [
                {"id":"acorn", "display_name":"Acorn", "state":"missing", "license_verified":true},
                {"id":"beech", "display_name":"Beech", "state":"missing", "license_verified":true},
                {"id":"clover", "display_name":"Clover", "state":"missing", "license_verified":true}
            ]
        });
        let cli = {
            let log = log.clone();
            TestCli::fake(move |req, _| {
                let full = req.full_joined();
                crate::test_support::append_log_line(&log, &full);
                if full.contains("models pull beech") {
                    return Err(CliError::answered("io", "download failed"));
                }
                Ok(models.clone())
            })
        };
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx)
            })
        });
        vcx.run_until_parked();
        crate::ui::kit::dialog_gate::click(vcx, "transcription-download-all", Role::Button);
        let calls = std::fs::read_to_string(log).unwrap();
        assert!(
            calls.find("models pull acorn").unwrap() < calls.find("models pull beech").unwrap()
        );
        assert!(!calls.contains("models pull clover"));
        assert!(!view.read_with(vcx, |this, cx| this.model_actions_busy(cx)));
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (role, words) = tree.read(tree.find("transcription-download-result"));
            assert_eq!(role, "Alert");
            assert!(words.contains("Beech"), "{words}");
            // What is still missing can be asked for again.
            tree.find("transcription-download-all");
        });
    }

    #[gpui::test]
    fn download_all_goes_on_after_the_main_window_closes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("download-commands.log");
        let cli = {
            let log = log.clone();
            TestCli::fake(move |req, _| {
                crate::test_support::append_log_line(&log, &req.full_joined());
                Ok(serde_json::json!({
                    "profile_models": ["acorn", "beech", "clover"],
                    "models": [
                        {"id":"acorn", "state":"missing", "license_verified":true},
                        {"id":"beech", "state":"missing", "license_verified":true},
                        {"id":"clover", "state":"missing", "license_verified":true}
                    ]
                }))
            })
        };
        let (_state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        view.update_in(vcx, |this, window, cx| {
            this.set_page(SettingsPage::SpeechModels, window, cx)
        });
        vcx.run_until_parked();
        view.update_in(vcx, |this, window, cx| {
            this.start_batch_download(window, cx)
        });
        vcx.update(|window, _| window.remove_window());
        drop(view);
        vcx.run_until_parked();
        let calls = std::fs::read_to_string(log).unwrap();
        for id in ["acorn", "beech", "clover"] {
            assert!(
                calls.contains(&format!("models pull {id}")),
                "{id}: {calls}"
            );
        }
    }

    #[gpui::test]
    fn download_all_asks_once_for_every_unverified_licence(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("download-commands.log");
        let listed = |clover_verified: bool| {
            serde_json::json!({
                "profile_models": ["acorn", "beech", "clover"],
                "models": [
                    {"id":"acorn", "display_name":"Acorn", "state":"missing", "license":"A-1", "license_verified":false},
                    {"id":"beech", "display_name":"Beech", "state":"missing", "license_verified":true},
                    {"id":"clover", "display_name":"Clover", "state":"missing", "license":"C-1", "license_verified":clover_verified}
                ]
            })
        };
        let cli = {
            let log = log.clone();
            TestCli::fake(move |req, _| {
                crate::test_support::append_log_line(&log, &req.full_joined());
                Ok(listed(false))
            })
        };
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        view.update_in(vcx, |this, window, cx| {
            this.set_page(SettingsPage::SpeechModels, window, cx)
        });
        vcx.run_until_parked();
        crate::ui::kit::dialog_gate::click(vcx, "transcription-download-all", Role::Button);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let words = tree.read(tree.find("license-confirm-question")).1;
            for named in ["Acorn (A-1)", "Clover (C-1)"] {
                assert!(words.contains(named), "{words}");
            }
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("license-confirm-question").is_empty());
        });
        assert!(
            !std::fs::read_to_string(&log)
                .unwrap()
                .contains("models pull")
        );
        crate::ui::kit::dialog_gate::click(vcx, "transcription-download-all", Role::Button);
        // Clover's licence is verified while the question is open. It is still
        // the one that was accepted, and the pull still compares it.
        state.update(vcx, |state, cx| {
            let list = parse_models_list(&listed(true));
            (state.model_catalog()).update(cx, |c, cx| c.set_list_for_tests(list, cx));
        });
        crate::ui::kit::dialog_gate::click(vcx, "license-accept", Role::Button);
        let calls = std::fs::read_to_string(&log).unwrap();
        for (id, flag) in [("acorn", true), ("beech", false), ("clover", true)] {
            let call = calls
                .lines()
                .find(|line| line.contains(&format!("models pull {id}")))
                .unwrap_or_else(|| panic!("{id}: {calls}"));
            assert_eq!(call.contains("--allow-unverified-license"), flag, "{call}");
            assert_eq!(call.contains("--expect-license="), flag, "{call}");
        }
    }

    /// Three missing models; `clover` with a licence nobody checked.
    fn three_missing_models(fingerprint: &str, license: &str, supported: bool) -> Value {
        serde_json::json!({
            "active_speech_profile": {"speech_profile_fingerprint": fingerprint},
            "profile_models": ["acorn", "beech", "clover"],
            "models": [
                {"id":"acorn", "display_name":"Acorn", "state":"missing", "bytes":500_000_000, "license_verified":true},
                {"id":"beech", "display_name":"Beech", "state":"missing", "bytes":500_000_000, "license_verified":true,
                 "platform_supported":supported},
                {"id":"clover", "display_name":"Clover", "state":"missing", "bytes":500_000_000,
                 "license":license, "license_verified":false}
            ]
        })
    }

    /// Settings on Speech models, with a CLI that answers `listed`.
    struct DownloadAll {
        state: Entity<AppState>,
        view: Entity<SettingsView>,
        listed: Arc<std::sync::Mutex<Value>>,
        log: PathBuf,
    }

    impl DownloadAll {
        fn open<'a>(
            cx: &'a mut TestAppContext,
            dir: &Path,
        ) -> (Self, &'a mut gpui::VisualTestContext) {
            let log = dir.join("download-commands.log");
            let listed = Arc::new(std::sync::Mutex::new(serde_json::json!({})));
            let cli = {
                let (log, listed) = (log.clone(), listed.clone());
                TestCli::fake(move |req, _| {
                    crate::test_support::append_log_line(&log, &req.full_joined());
                    Ok(listed.lock().unwrap().clone())
                })
            };
            let (state, view, vcx) = settings_root_window_with(cx, dir, Config::default(), cli);
            view.update_in(vcx, |this, window, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx)
            });
            vcx.run_until_parked();
            let page = Self {
                state,
                view,
                listed,
                log,
            };
            (page, vcx)
        }

        fn list(&self, vcx: &mut gpui::VisualTestContext, license: &str, supported: bool) {
            let fingerprint = Config::default().profile.speech_profile_fingerprint();
            self.show(vcx, three_missing_models(&fingerprint, license, supported));
        }

        fn show(&self, vcx: &mut gpui::VisualTestContext, models: Value) {
            self.state.update(vcx, |state, cx| {
                let list = parse_models_list(&models);
                *self.listed.lock().unwrap() = models;
                (state.model_catalog()).update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        }

        fn pulled(&self, id: &str) -> bool {
            let ran = std::fs::read_to_string(&self.log).unwrap();
            ran.contains(&format!("models pull {id}"))
        }
    }

    #[gpui::test]
    fn download_all_says_why_nothing_was_downloaded(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (page, vcx) = DownloadAll::open(cx, dir.path());
        let refused = |vcx: &mut gpui::VisualTestContext, why: &str| {
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let (role, words) = tree.read(tree.find("transcription-download-result"));
                assert_eq!(role, "Alert");
                assert!(words.contains(why), "{words}");
            });
            assert!(!page.pulled(""), "nothing may be downloaded");
        };
        let click = crate::ui::kit::dialog_gate::click;
        // One model can't run here: no question about the licence of another.
        page.list(vcx, "C-1", false);
        click(vcx, "transcription-download-all", Role::Button);
        refused(vcx, "Couldn't download Beech. This isn't supported here.");
        // The list changes while the question about Clover's licence is open:
        // another licence, another profile, a set without Clover, no set.
        let current = Config::default().profile.speech_profile_fingerprint();
        let mut verified = three_missing_models(&current, "C-2", true);
        verified["models"][2]["license_verified"] = true.into();
        let mut without_clover = three_missing_models(&current, "C-1", true);
        without_clover["profile_models"] = serde_json::json!(["beech"]);
        let unknown = serde_json::json!({
            "active_speech_profile": {"speech_profile_fingerprint": current},
            "profile_models_error": "synthetic reason",
        });
        for (models, why) in [
            (
                three_missing_models(&current, "C-2", true),
                "Couldn't download Clover. The model or its license changed",
            ),
            (
                without_clover,
                "Couldn't download Beech. The model or its license changed",
            ),
            (
                verified,
                "Couldn't download Clover. The model or its license changed",
            ),
            (
                three_missing_models("another profile", "C-1", true),
                "Couldn't download Acorn. The model or its license changed",
            ),
            (
                unknown,
                "Couldn't find the models needed for transcription.",
            ),
        ] {
            page.list(vcx, "C-1", true);
            click(vcx, "transcription-download-all", Role::Button);
            page.show(vcx, models);
            click(vcx, "license-accept", Role::Button);
            refused(vcx, why);
        }
        // Room for one model is not room for the set, and it counts where
        // the models go.
        page.list(vcx, "C-1", true);
        page.view.update(vcx, |view, _| {
            view.deps.system = Arc::new(crate::test_support::ModelsVolume);
        });
        click(vcx, "transcription-download-all", Role::Button);
        click(vcx, "license-accept", Role::Button);
        refused(vcx, "Not enough free space. 1.6 GB needed, 900 MB free");
        // The profile changes with its list, and still needs Clover.
        page.list(vcx, "C-1", true);
        click(vcx, "transcription-download-all", Role::Button);
        page.state.update(vcx, |state, cx| {
            let mut config = state.config().clone();
            config.profile.asr = "dogwood".into();
            state.set_config(config, cx);
        });
        let asr = page
            .state
            .read_with(vcx, |state, _| state.config().profile.clone());
        page.show(
            vcx,
            three_missing_models(&asr.speech_profile_fingerprint(), "C-1", true),
        );
        click(vcx, "license-accept", Role::Button);
        refused(
            vcx,
            "Couldn't download Acorn. The model or its license changed",
        );
    }

    #[gpui::test]
    fn download_all_stops_after_the_running_model_when_the_profile_changes(
        cx: &mut TestAppContext,
    ) {
        // The command line can save another profile before the app reads it.
        for noticed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (page, vcx) = DownloadAll::open(cx, dir.path());
            let state = page.state.clone();
            page.list(vcx, "C-1", true);
            vcx.update(|_, cx| {
                let downloads = state.read(cx).model_downloads().clone();
                downloads.update(cx, |downloads, cx| {
                    let app = state.read(cx);
                    let list = app.model_catalog().read(cx).list();
                    let missing = required_profile_models(list).unwrap();
                    let asked = setup::AskedModels::new(&app.config().profile, &missing);
                    let system = Arc::new(broscribe_platform::fakes::FakeSystemInfo::default());
                    let state = state.clone();
                    assert!(downloads.start_speech_profile(state, Some(&asked), system, cx));
                });
            });
            while !page.pulled("acorn") {
                assert!(vcx.executor().tick(), "the first model was never asked for");
            }
            state.update(vcx, |state, cx| {
                let mut config = state.config().clone();
                config.profile.asr = "another-speech-model".into();
                config.save(&state.paths().data_dir).unwrap();
                if noticed {
                    state.set_config(config, cx);
                }
            });
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                tree.find("settings-setup-download");
                tree.find("settings-setup-cancel");
            });
            vcx.run_until_parked();
            assert!(!page.pulled("beech") && !page.pulled("clover"));
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("settings-setup-cancel").is_empty());
            });
        }
    }

    #[gpui::test]
    fn deleting_a_model_restores_focus_and_runs_only_after_confirmation(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("remove.log");
        let listing = r#"{"models":[{"id":"clover","display_name":"Clover","roles":["asr"],"state":"installed","license_verified":true}]}"#;
        let listing_val: serde_json::Value = serde_json::from_str(listing).unwrap();
        let removed_val: serde_json::Value =
            serde_json::from_str(&listing.replace("installed", "missing")).unwrap();
        let cli = {
            let log = log.clone();
            TestCli::fake(move |req, _| {
                let full = req.full_joined();
                if full.contains("models remove") {
                    std::fs::write(&log, &full)
                        .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    Ok(serde_json::json!({"removed": true}))
                } else if full.contains("models list") {
                    Ok(if log.exists() {
                        removed_val.clone()
                    } else {
                        listing_val.clone()
                    })
                } else {
                    Ok(serde_json::json!({}))
                }
            })
        };
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                this.models.advanced = true;
                let list = parse_models_list(&serde_json::from_str(listing).unwrap());
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            })
        });
        vcx.run_until_parked();
        draw_twice(vcx);
        vcx.update(|window, cx| {
            view.update(cx, |this, _| {
                this.page_scroll
                    .scroll_to_top_of_item(SpeechModelsCard::AdvancedModels.scroll_index());
                window.refresh();
            })
        });
        let delete = "model-asr-clover-remove";
        let details = "model-asr-clover-details";
        let focused = |vcx: &mut gpui::VisualTestContext, id: &str| {
            vcx.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                            && node.focused() == Some(true)
                    })
            })
        };
        click_button(vcx, delete);
        assert!(!log.exists());
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "AlertDialog" && node.name == "Delete Clover?")
            );
        });
        vcx.simulate_keystrokes("escape");
        draw_twice(vcx);
        assert!(focused(vcx, delete));
        assert!(!log.exists());

        let key = gpui::Keystroke::parse("enter").unwrap();
        vcx.simulate_event(gpui::KeyDownEvent {
            keystroke: key.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        vcx.simulate_event(gpui::KeyUpEvent { keystroke: key });
        draw_twice(vcx);
        click_button(vcx, "remove-model-accept");
        assert!(
            std::fs::read_to_string(&log)
                .unwrap()
                .contains("models remove --yes -- clover")
        );
        assert!(focused(vcx, details));
        for locale in Locale::ALL {
            // Let locale observers run before reading the completed action.
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let expected =
                    i18n::fmt_in(locale, Key::FeedbackModelDeleted, &[("name", "Clover")]);
                assert!(
                    tree.nodes.iter().any(|node| node.name == expected),
                    "removal ({locale:?})"
                );
            });
        }
    }

    #[gpui::test]
    fn search_picker_selects_a_configured_server_and_reopens_with_its_privacy_notice(
        cx: &mut TestAppContext,
    ) {
        use super::providers::tests::{args_log, synthetic_providers_cli};
        use crate::ui::kit::dialog_gate::{click, draw};
        use broscribe_core::config::ProviderConfig;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = crate::test_support::test_paths(root);
        let cli = synthetic_providers_cli(root, &paths.data_dir);
        let mut setup = Config::default();
        let address = "https://embedding.example.test/v1";
        let model = "synthetic-text";
        setup.providers.insert(
            "embed".into(),
            ProviderConfig {
                base_url: Some(address.into()),
                model: Some(model.into()),
                ..Default::default()
            },
        );
        let mut consented = setup.clone();
        let provider = consented.providers.get_mut("embed").unwrap();
        provider.enabled = true;
        provider.consented_at = Some("2026-11-14T00:00:00Z".parse().unwrap());
        let mut selected = consented.clone();
        selected.profile.text_embedding = "embed".into();
        setup.save(&root.join("staged-setup")).unwrap();
        consented.save(&root.join("staged")).unwrap();
        selected.save(&root.join("staged-selection")).unwrap();

        let open_search = |view: &Entity<SettingsView>, visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.set_page(SettingsPage::SpeechModels, window, cx)
                });
            });
            visual.run_until_parked();
            draw(visual);
        };
        let (_, view, visual) = settings_root_window_with(cx, root, Config::default(), cli.clone());
        open_search(&view, visual);
        click(visual, "provider-key-embed", Role::Button);
        visual.simulate_input(address);
        visual.simulate_keystrokes("tab");
        visual.simulate_input(model);
        click(visual, "provider-setup-save", Role::Button);
        assert!(args_log(root).contains(&format!(
            "providers configure embed --base-url {address} --model {model}"
        )));
        click(visual, "provider-enable-embed", Role::Button);
        click(visual, "provider-terms-accept", Role::Button);
        assert!(args_log(root).contains(
            "providers enable embed --accept --expect-consent Embedding terms. \
             --expect-origin https://embedding.example.test"
        ));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("search-provider-privacy").is_empty());
        });

        click(visual, "settings-search-picker", Role::ComboBox);
        visual.simulate_input("Synthetic Embeddings");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        let grant =
            broscribe_core::config::ProviderConsent::capture(&consented, "embed", true).unwrap();
        let fingerprint = grant
            .search_fingerprint(consented.provider("embed").and_then(|p| p.model.as_deref()))
            .unwrap();
        assert!(args_log(root).contains(&format!(
            "models use text_embedding embed --require-installed --expect-search {fingerprint}"
        )));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("text_embedding-model-result-embed")),
                ("Status", "Synthetic Embeddings is now used for search.")
            );
        });

        let inspect = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let node = tree.find("search-provider-privacy");
                assert_eq!(
                    tree.nodes[node].name,
                    "Transcript text is sent to that server to build the search index."
                );
                let picker = gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| node.role() == Some(Role::ComboBox))
                    .unwrap();
                assert_eq!(
                    picker.value(),
                    Some("Synthetic Embeddings (https://embedding.example.test)")
                );
            });
        };
        inspect(visual);
        visual.update(|window, _| window.remove_window());
        let saved = Config::load(&paths.data_dir).unwrap();
        assert_eq!(saved.profile.text_embedding, "embed");
        let (_, reopened, visual) = settings_root_window_with(cx, root, saved, cli);
        open_search(&reopened, visual);
        inspect(visual);
    }

    #[gpui::test]
    fn search_picker_can_turn_off_semantic_search_and_reopens_as_off(cx: &mut TestAppContext) {
        use super::providers::tests::{args_log, synthetic_providers_cli};
        use crate::ui::kit::dialog_gate::{click, draw};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = crate::test_support::test_paths(root);
        let cli = synthetic_providers_cli(root, &paths.data_dir);
        let mut off_cfg = Config::default();
        off_cfg.profile.text_embedding.clear();
        off_cfg.save(&root.join("staged-selection")).unwrap();

        let open_search = |view: &Entity<SettingsView>, visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.set_page(SettingsPage::SpeechModels, window, cx)
                });
            });
            visual.run_until_parked();
            draw(visual);
        };
        let (_, view, visual) = settings_root_window_with(cx, root, Config::default(), cli.clone());
        open_search(&view, visual);

        click(visual, "settings-search-picker", Role::ComboBox);
        visual.simulate_input("Off");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();

        let local_token = broscribe_core::config::SearchDestination::local()
            .preview()
            .unwrap()
            .token;
        assert!(args_log(root).contains(&format!(
            "models use text_embedding off --require-installed --expect-search {local_token}"
        )));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("text_embedding-model-result-off")),
                (
                    "Status",
                    "Search by meaning is turned off. Keyword search still works."
                )
            );
        });

        visual.update(|window, _| window.remove_window());
        let saved = Config::load(&paths.data_dir).unwrap();
        assert_eq!(saved.profile.text_embedding, "");
        let (_, reopened, visual) = settings_root_window_with(cx, root, saved, cli);
        open_search(&reopened, visual);
        visual.update(|window, _cx| {
            let picker = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(Role::ComboBox))
                .unwrap();
            assert_eq!(picker.value(), Some("Off"));
        });
    }

    #[gpui::test]
    fn search_picker_excludes_providers_sharing_retired_model_ids(cx: &mut TestAppContext) {
        use super::providers::tests::{args_log, synthetic_providers_cli};
        use crate::ui::kit::dialog_gate::{click, draw};
        use broscribe_core::config::ProviderConfig;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = crate::test_support::test_paths(root);
        let cli = synthetic_providers_cli(root, &paths.data_dir);
        std::fs::write(
            root.join("providers.json"),
            serde_json::json!({"providers": [
                {"id": "embed", "name": "Synthetic Embeddings",
                 "runtime": "openai-compatible-http", "purpose": "text_embedding",
                 "enabled": true, "origin": "https://embedding.example.test",
                 "consent_text": "Embedding terms.", "has_key": false},
                {"id": "potion-multilingual-128m", "name": "Retired Conflict Search",
                 "runtime": "openai-compatible-http", "purpose": "text_embedding",
                 "enabled": true, "origin": "https://conflict.example.test",
                 "consent_text": "Conflict terms.", "has_key": false}
            ]})
            .to_string(),
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.providers.insert(
            "embed".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00Z".parse().unwrap()),
                model: Some("synthetic-text".into()),
                base_url: Some("https://embedding.example.test/v1".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "potion-multilingual-128m".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00Z".parse().unwrap()),
                model: Some("conflict-text".into()),
                base_url: Some("https://conflict.example.test/v1".into()),
                ..Default::default()
            },
        );

        let (_, view, visual) = settings_root_window_with(cx, root, cfg, cli);
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::SpeechModels, window, cx)
            });
        });
        visual.run_until_parked();
        draw(visual);

        click(visual, "settings-search-picker", Role::ComboBox);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let picker_items: Vec<&str> = tree
                .nodes
                .iter()
                .filter(|node| node.role == "ListItem")
                .map(|node| node.name.as_str())
                .collect();
            assert!(
                picker_items
                    .iter()
                    .any(|name| name.contains("Synthetic Embeddings")),
                "expected normal search provider in picker: {picker_items:?}"
            );
            assert!(
                !picker_items
                    .iter()
                    .any(|name| name.contains("Retired Conflict Search")),
                "retired-ID provider must be excluded from search picker: {picker_items:?}"
            );
        });
        visual.simulate_input("Retired Conflict Search");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "List"
                        && node.name == "Search by meaning, no matches"),
                "filtering by retired provider name should match nothing"
            );
        });
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(!args_log(root).contains("potion-multilingual-128m"));
    }

    #[gpui::test]
    fn switching_to_a_search_server_replaces_the_earlier_result(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, settings) = settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        settings
            .update(cx, |this, _, cx| {
                let catalog = this.state.read(cx).model_catalog().clone();
                catalog.update(cx, |c, _| {
                    c.outcomes_mut_for_tests().insert(
                        ("text_embedding".into(), "bge-m3".into()),
                        crate::model_catalog::ModelOutcome::new(StatusKind::Done, |_| {
                            "BGE-M3 is now used for search.".into()
                        }),
                    );
                });
                this.use_model(
                    "text_embedding".into(),
                    "synthetic-server".into(),
                    false,
                    None,
                    cx,
                );
                assert!(
                    !catalog
                        .read(cx)
                        .outcomes()
                        .keys()
                        .any(|(role, _)| role == "text_embedding")
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_running_model_verification_survives_window_activation(cx: &mut TestAppContext) {
        struct OtherWindow;
        impl Render for OtherWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (_, settings) = settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let other = cx.update(|cx| {
            cx.open_window_sync(gpui::WindowOptions::default(), |_, cx| {
                cx.new(|_| OtherWindow)
            })
            .unwrap()
        });
        other
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        let (generation, doctor_gen) = settings
            .update(cx, |this, window, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                let catalog = this.state.read(cx).model_catalog().clone();
                catalog.update(cx, |c, cx| c.set_doctor_running_for_tests(true, cx));
                window.activate_window();
                let c = catalog.read(cx);
                (c.generation_for_tests(), c.doctor_generation_for_tests())
            })
            .unwrap();
        cx.run_until_parked();
        settings
            .update(cx, |this, window, cx| {
                assert!(window.is_window_active());
                let catalog = this.state.read(cx).model_catalog().clone();
                assert_eq!(catalog.read(cx).generation_for_tests(), generation);
                catalog.update(cx, |c, cx| {
                    c.finish_doctor(doctor_gen, Ok(serde_json::json!({"ok": true})), cx);
                });
                assert!(
                    catalog
                        .read(cx)
                        .doctor()
                        .is_some_and(|result| result.is_ok())
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn late_model_verification_cannot_restore_an_old_report(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, window) = settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        window
            .update(cx, |this, _, cx| {
                let catalog = this.state.read(cx).model_catalog().clone();
                let doctor_gen = catalog.update(cx, |c, cx| {
                    c.set_doctor_running_for_tests(true, cx);
                    *c.doctor_mut_for_tests() = Some(Ok(serde_json::json!({"ok": true})));
                    c.doctor_generation_for_tests()
                });
                catalog.update(cx, |c, cx| c.invalidate_doctor(cx));
                assert!(catalog.read(cx).doctor().is_none());
                catalog.update(cx, |c, cx| {
                    c.finish_doctor(doctor_gen, Ok(serde_json::json!({"ok": true})), cx);
                });
                assert!(catalog.read(cx).doctor().is_none());
                assert!(!catalog.read(cx).doctor_running());
            })
            .unwrap();
    }

    #[gpui::test]
    fn unverified_model_opens_cancel_focused_without_downloading(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                this.models.advanced = true;
                let list = parse_models_list(&serde_json::json!({"models": [
                    {"id":"acorn", "display_name":"Acorn", "roles":["asr"], "state":"missing",
                     "license":"Unknown licence", "license_verified": false}
                ]}));
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
                this.request_model(
                    "acorn".into(),
                    Some("asr".into()),
                    cx.focus_handle(),
                    window,
                    cx,
                );
            })
        });
        for locale in Locale::ALL {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            draw_twice(vcx);
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.nodes.iter().any(|node| node.role == "AlertDialog"
                    && node.name == i18n::t_in(locale, Key::SettingsModelsLicenseTitle)));
                assert_eq!(
                    tree.read(tree.find("license-confirm-question")).1,
                    i18n::fmt_in(
                        locale,
                        Key::SettingsModelsLicenseWarning,
                        &[("name", "Acorn"), ("license", "Unknown licence")]
                    )
                );
                assert_eq!(
                    tree.read(tree.find("license-accept")).1,
                    i18n::t_in(locale, Key::SettingsModelsDownloadAnyway)
                );
                assert!(gpui::base::test_support::snapshots(window).iter().any(
                    |node| node.label() == Some(i18n::t_in(locale, Key::CommonCancel))
                        && node.focused() == Some(true)
                ));
            });
        }
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!cli_log(dir.path()).contains("models pull acorn"));
    }

    #[gpui::test]
    fn storage_shows_disk_use_and_cancelling_folder_change_creates_nothing(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let root = state.read_with(vcx, |state, _| state.library().root().to_owned());
        std::fs::write(root.join("synthetic-file"), vec![0; 128]).unwrap();
        let other = dir.path().join("New library");
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Storage, window, cx);
                this.measure_disk_use(cx);
            })
        });
        vcx.run_until_parked();
        assert_eq!(directory_bytes(&root).unwrap(), 128);
        assert_eq!(
            disk_usage_text(None, None),
            "Library: Unknown · Unknown free space"
        );
        assert!(disk_usage_text(Some(3_100_000_000), Some(120_000_000_000)).contains("3.1 GB"));
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("storage-disk-use-value"))
                    .1
                    .contains("128 B")
            );
            assert_eq!(
                tree.read(tree.find("reveal-library")).1,
                crate::i18n::reveal_label_in(
                    crate::i18n::Locale::EnUs,
                    NativePlatform::host_platform()
                )
            );
            assert!(tree.nodes.iter().all(|node| node.name != "Save"));
            view.update(cx, |this, cx| {
                this.confirm_library(other.clone(), window, cx)
            });
        });
        assert!(has_dialog(vcx));
        for locale in Locale::ALL {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            let words = spoken_now(vcx);
            assert!(
                words
                    .iter()
                    .any(|(id, _, name)| id == "library-switch-change"
                        && name == i18n::t_in(locale, Key::SettingsLibraryChanges))
            );
            assert!(
                words
                    .iter()
                    .any(|(id, _, name)| id == "library-switch-stays"
                        && name.contains(root.to_string_lossy().as_ref()))
            );
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("library-switch-confirm")).1,
                    i18n::t_in(locale, Key::SettingsLibraryConfirm)
                );
            });
        }
        assert!(!other.exists());
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!has_dialog(vcx));
        assert!(!other.exists());
        assert!(state.read_with(vcx, |state, _| state.config().library.is_none()));
    }

    #[gpui::test]
    fn uninstall_confirmation_previews_and_escape_returns_to_the_opener(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.log");
        let preview = serde_json::json!({
            "ready": true, "confirmation": "synthetic-preview",
            "manual_steps": [
                "Review BroScribe’s permissions in System Settings › Privacy & Security."
            ],
            "manual_step_ids": ["review_permissions"],
            "steps": [{
                "action_id": "remove_library",
                "action": "Remove library", "path": "/synthetic/library", "status": "skipped"
            }]
        });
        let cli = {
            let log = log.clone();
            TestCli::fake(move |req, _| {
                crate::test_support::append_log_line(&log, &req.full_joined());
                Ok(preview.clone())
            })
        };
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Privacy, window, cx)
            });
        });
        draw_twice(vcx);
        let opener = vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                let opener = this.uninstall_focus.clone();
                opener.focus(window, cx);
                this.open_uninstall(window, cx);
                opener
            })
        });
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx.run_until_parked();
            let t = |key| i18n::t_in(locale, key);
            assert_eq!(
                button_label(vcx, "uninstall-confirm").as_deref(),
                Some(t(Key::UninstallConfirm))
            );
            let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
            let dialog = tree
                .nodes
                .iter()
                .find(|node| node.role == "AlertDialog")
                .unwrap();
            assert_eq!(dialog.name, t(Key::UninstallTitle));
            let kept = format!("{} (/synthetic/library)", t(Key::UninstallKeepLibrary));
            for text in [kept.as_str(), t(Key::UninstallPermissions)] {
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.name.contains(text) || n.description.contains(text)),
                    "missing uninstall detail in {locale:?}"
                );
            }
            assert_eq!(
                cli_log(dir.path()).matches("uninstall --dry-run").count(),
                1
            );
        }
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!has_dialog(vcx));
        vcx.update(|window, _| assert!(opener.is_focused(window)));
        assert!(cli_log(dir.path()).contains("uninstall --dry-run"));
        assert!(!cli_log(dir.path()).contains("uninstall --yes"));
    }

    #[gpui::test]
    fn legacy_uninstall_preview_without_ids_localizes_and_unknown_planned_action_blocks_confirm(
        cx: &mut TestAppContext,
    ) {
        // 1. Legacy v0.6.0 preview (no action_id or manual_step_ids): planned & skipped rows
        //    and manual steps localize in all three locales and keep Confirm enabled.
        let dir = tempfile::tempdir().unwrap();
        let legacy = serde_json::json!({
            "ready": true,
            "confirmation": "synthetic-legacy-token",
            "manual_steps": [
                "Review BroScribe’s permissions in System Settings › Privacy & Security."
            ],
            "steps": [
                { "action": "Remove cache", "path": "/synthetic/cache", "status": "planned" },
                { "action": "Remove library", "path": "/synthetic/library", "status": "skipped" }
            ]
        });
        let cli = TestCli::fake(move |_, _| Ok(legacy.clone()));
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Privacy, window, cx);
                this.open_uninstall(window, cx);
            });
        });
        vcx.run_until_parked();
        for locale in Locale::ALL {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx.run_until_parked();
            let t = |key| i18n::t_in(locale, key);
            let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
            let planned = format!("{} (/synthetic/cache)", t(Key::UninstallCache));
            let kept = format!("{} (/synthetic/library)", t(Key::UninstallKeepLibrary));
            for expected in [
                planned.as_str(),
                kept.as_str(),
                t(Key::UninstallPermissions),
            ] {
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.name.contains(expected) || n.description.contains(expected)),
                    "missing legacy localized text {expected:?} in {locale:?}"
                );
            }
            let confirm_disabled = vcx.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|n| {
                        n.role() == Some(Role::Button)
                            && n.path()
                                .last()
                                .is_some_and(|last| last.to_string() == "uninstall-confirm")
                    })
                    .map(|n| n.disabled() == Some(true))
            });
            assert_eq!(
                confirm_disabled,
                Some(false),
                "legacy known plan should remain confirmable in {locale:?}"
            );
        }

        // 2. Future/unknown planned action_id with a real confirmation token must disable
        //    Confirm and refuse apply.
        let dir2 = tempfile::tempdir().unwrap();
        let unknown = serde_json::json!({
            "ready": true,
            "confirmation": "synthetic-unknown-token",
            "manual_steps": [],
            "manual_step_ids": [],
            "steps": [
                {
                    "action_id": "future_destructive_step",
                    "action": "Remove library",
                    "path": "/synthetic/future",
                    "status": "planned"
                }
            ]
        });
        let cli2 = TestCli::fake(move |_, _| Ok(unknown.clone()));
        let (_, view2, vcx2) = settings_root_window_with(cx, dir2.path(), Config::default(), cli2);
        vcx2.update(|window, cx| {
            view2.update(cx, |this, cx| {
                this.set_page(SettingsPage::Privacy, window, cx);
                this.open_uninstall(window, cx);
            });
        });
        vcx2.run_until_parked();
        draw_twice(vcx2);
        let confirm_disabled = vcx2.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.role() == Some(Role::Button)
                        && n.path()
                            .last()
                            .is_some_and(|last| last.to_string() == "uninstall-confirm")
                })
                .map(|n| n.disabled() == Some(true))
        });
        assert_eq!(
            confirm_disabled,
            Some(true),
            "unknown planned action must disable Confirm"
        );
        for locale in Locale::ALL {
            vcx2.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx2.run_until_parked();
            let tree = vcx2.update(crate::ui::a11y_tree::draw_and_read);
            let guidance = i18n::t_in(locale, Key::UninstallUnknownPlan);
            assert!(
                tree.nodes
                    .iter()
                    .any(|n| n.name.contains(guidance) || n.description.contains(guidance)),
                "missing unknown-plan guidance in {locale:?}"
            );
        }
        vcx2.update(|window, cx| {
            view2.update(cx, |this, cx| this.load_uninstall(true, window, cx));
        });
        assert!(
            !view2.read_with(vcx2, |view, _| view.uninstall.applying()),
            "apply must refuse unknown planned actions without entering Applying"
        );
    }

    #[gpui::test]
    fn privacy_names_each_channel_and_opens_people(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Privacy, window, cx)
            })
        });
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("privacy-local")).1,
                "Stays on this computer"
            );
            assert_eq!(
                tree.read(tree.find("privacy-optional")).1,
                "Leaves only when you turn it on"
            );
            for id in ["providers", "tools", "calendars", "updates", "downloads"] {
                tree.find(&format!("privacy-badge-{id}"));
                assert!(
                    tree.read(tree.find(&format!("privacy-open-{id}")))
                        .1
                        .starts_with("Open ")
                );
            }
        });
        let scroll = view.read_with(vcx, |this, _| this.page_scroll.clone());
        vcx.update(|window, cx| {
            scroll.set_offset(gpui::point(px(0.), -scroll.max_offset().y));
            window.refresh();
            window.draw(cx).clear(cx);
        });
        crate::ui::kit::dialog_gate::click(vcx, "privacy-open-people", Role::Button);
        assert_eq!(
            state.read_with(vcx, |state, _| state.route().clone()),
            Route::People { person: None }
        );
    }

    #[gpui::test]
    fn summary_switch_and_draft_revert_have_independent_state(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SummariesAndAi, window, cx);
                this.summary_instructions
                    .update(cx, |input, cx| input.set_value("Éco", window, cx));
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("settings-auto-enrich")).0, "Switch");
            assert!(
                tree.read(tree.find("settings-auto-enrich-note"))
                    .1
                    .contains("single recording")
            );
            assert_eq!(
                tree.read(tree.find("summary-instructions-count")).1,
                "3 / 4,000"
            );
            assert_eq!(
                tree.read(tree.find("summary-instructions-unsaved")).1,
                "Unsaved changes"
            );
        });
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                assert!(this.instructions_dirty(cx));
                assert!(!this.should_close(window, cx, crate::ui::windows::close_window_checked));
            })
        });
        assert!(has_dialog(vcx));
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                assert!(this.instructions_dirty(cx));
                this.revert_instructions(window, cx);
                assert!(!this.instructions_dirty(cx));
            })
        });
    }

    const SYNTHETIC_CLOUD: &str = "[[provider]]\nid = \"synthetic-cloud\"\n\
        name = \"Synthetic Cloud\"\nvendor = \"Nobody\"\nruntime = \"agent-cli\"\n\
        binary = \"synthetic\"\nprompt_transport = \"stdin\"\n\
        output_keys = [\"structured_output\"]\nargs = [{ flag = \"-p\", need = \"required\" }]\n";

    /// Summaries and AI over the real command line, which fails while `broken`,
    /// with the providers `ids` consented. `on`: for the ones built in.
    fn recorded_summaries_page(
        cx: &mut TestAppContext,
        dir: &Path,
        on: bool,
        ids: &[&str],
        broken: bool,
    ) -> (Entity<AppState>, gpui::VisualTestContext) {
        let paths = crate::test_support::test_paths(dir);
        let cli = TestCli::fake(move |req, _| {
            if broken {
                return Err(CliError::answered("synthetic", "Synthetic cause."));
            }
            let words = req.words();
            let words: Vec<&str> = words.iter().map(|word| word.as_ref()).collect();
            let (code, answer) = crate::views::meeting::recording_actions::tests::real_cli_run(
                &paths,
                &paths.default_library_dir,
                &words,
            );
            let error = |key: &str| answer["error"][key].as_str().unwrap_or_default().to_owned();
            if code == 0 {
                Ok(answer)
            } else {
                Err(CliError::answered(&error("code"), error("message")))
            }
        });
        let mut config = Config::default();
        for id in ids {
            config.providers.insert(
                (*id).into(),
                broscribe_core::config::ProviderConfig {
                    enabled: true,
                    consented_at: Some(broscribe_core::schema::now()),
                    model: Some("synthetic-model".into()),
                    base_url: (*id == "openai-http").then(|| "http://127.0.0.1:9/v1".into()),
                    ..Default::default()
                },
            );
        }
        if on {
            let builtin = broscribe_models::llm::ProviderRegistry::builtin().unwrap();
            let to = broscribe_models::outbound::recorded_recipients(&config, &builtin);
            config.approve_recorded(Some(&to.unwrap_or_else(|_| "0".repeat(64))));
        }
        let (state, view, vcx) = settings_root_window_with(cx, dir, config, cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SummariesAndAi, window, cx)
            })
        });
        // The real provider list is long: keep the switch on screen.
        crate::ui::kit::resize(vcx, 1200., 6000.);
        vcx.run_until_parked();
        (state, vcx.clone())
    }

    /// The note of the switch for recorded meetings, whether it is disabled,
    /// and whether it shows on.
    fn recorded_summaries_switch(vcx: &mut gpui::VisualTestContext) -> (String, bool, bool) {
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let note = tree.read(tree.find("settings-auto-recorded-note")).1;
            let switch = recorded_summaries_control(window);
            let [disabled, on] = [switch.disabled(), switch.checked()].map(|is| is == Some(true));
            (note.to_owned(), disabled, on)
        })
    }

    fn recorded_summaries_control(
        window: &gpui::Window,
    ) -> gpui::base::test_support::ElementSnapshot {
        (gpui::base::test_support::snapshots(window).into_iter())
            .find(|node| {
                (node.path().last()).is_some_and(|id| id.to_string() == "settings-auto-recorded")
            })
            .expect("the switch")
    }

    /// Whether the settings file has recorded meetings summarized on their own.
    fn recorded_summaries_on(state: &Entity<AppState>, vcx: &gpui::VisualTestContext) -> bool {
        let data = state.read_with(vcx, |state, _| state.paths().data_dir.clone());
        let saved = Config::load(&data).unwrap().recorded_opt_in();
        state.read_with(vcx, |state, _| {
            assert_eq!(state.config().recorded_opt_in(), saved);
        });
        saved.is_some()
    }

    fn press_recorded_summaries(vcx: &mut gpui::VisualTestContext) {
        crate::ui::kit::dialog_gate::click(vcx, "settings-auto-recorded", Role::Switch);
        vcx.run_until_parked();
    }

    /// Sending each recorded meeting waits for its own switch, whose note
    /// names who receives the text.
    #[gpui::test]
    fn recorded_summaries_stay_off_until_switched_on_and_name_the_provider(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, mut vcx) =
            recorded_summaries_page(cx, dir.path(), false, &["openai-http"], false);
        let (note, disabled, on) = recorded_summaries_switch(&mut vcx);
        assert!(
            note.contains("(http://127.0.0.1:9) with your word list, without asking again")
                && !disabled
                && !on,
            "{note}"
        );
        assert!(!recorded_summaries_on(&state, &vcx));
        press_recorded_summaries(&mut vcx);
        assert!(recorded_summaries_on(&state, &vcx));
        assert!(recorded_summaries_switch(&mut vcx).2);
        assert_eq!(
            state.read_with(&vcx, |state, _| state.config().auto_enrich),
            AutoEnrich::New
        );
    }

    /// Nobody to name, or nobody could say who: a press never switches it on.
    /// It shows off when nobody receives them, and what is saved while nobody
    /// could say.
    #[gpui::test]
    fn recorded_summaries_cannot_be_switched_on_for_an_unnamed_provider(cx: &mut TestAppContext) {
        for (ids, broken) in [
            (&["openai-http"][..], true),
            (&["absent"], false),
            (&[], false),
        ] {
            for saved in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (state, mut vcx) = recorded_summaries_page(cx, dir.path(), saved, ids, broken);
                let (note, disabled, on) = recorded_summaries_switch(&mut vcx);
                assert!(note.contains("go to your AI provider"), "{note}");
                assert_eq!((disabled, on), (ids.is_empty(), saved && broken), "{ids:?}");
                press_recorded_summaries(&mut vcx);
                assert!(!recorded_summaries_switch(&mut vcx).2);
                // Only a press on a switch that shows on withdraws it.
                assert_eq!(recorded_summaries_on(&state, &vcx), saved && !broken);
            }
        }
    }

    /// The switch is off for providers the user did not approve, wherever
    /// they changed, and the note names them for the next press.
    #[gpui::test]
    fn recorded_summaries_show_off_once_someone_else_would_receive_them(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let ids = ["openai-http", "synthetic-cloud"];
        let (state, mut vcx) = recorded_summaries_page(cx, dir.path(), true, &ids, false);
        assert!(recorded_summaries_switch(&mut vcx).2);
        // Another window names them too, and asked first.
        let data = state.read_with(&vcx, |state, _| state.paths().data_dir.clone());
        std::fs::write(data.join("models.toml"), SYNTHETIC_CLOUD).unwrap();
        state.update(&mut vcx, |state, cx| {
            let changes = crate::watch::Changes {
                models: true,
                ..Default::default()
            };
            state.library_changed(&changes, cx);
            state.ask_summary_receivers(cx);
            let names = state.summary_receiver_names(crate::i18n::Locale::EnUs);
            assert!(names.contains("127.0.0.1"), "until the new answer: {names}");
        });
        vcx.run_until_parked();
        let (note, disabled, on) = recorded_summaries_switch(&mut vcx);
        assert!(note.contains("Synthetic Cloud"), "{note}");
        assert_eq!((disabled, on), (false, false));
        press_recorded_summaries(&mut vcx);
        assert!(recorded_summaries_switch(&mut vcx).2);
    }

    /// The Actions page open in the other window asks for the same names. The
    /// answer reaches both, whoever asked.
    #[gpui::test]
    fn an_empty_actions_page_never_leaves_the_switch_checking(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let ids = ["openai-http"];
        let (state, mut vcx) = recorded_summaries_page(cx, dir.path(), false, &ids, false);
        let mut actions = crate::views::actions::tests::window_with_actions(state.clone(), cx);
        let data = state.read_with(&vcx, |state, _| state.paths().data_dir.clone());
        let (config, _) = Config::update(&data, |config| {
            let http = config.providers.get_mut("openai-http").unwrap();
            http.base_url = Some("http://127.0.0.1:19/v1".into());
            Ok(())
        })
        .unwrap();
        state.update(cx, |state, cx| state.set_config(config, cx));
        cx.run_until_parked();
        actions.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let body = tree.read(tree.find("actions-empty-body")).1;
            assert!(body.contains("http://127.0.0.1:19"), "{body}");
        });
        let (note, disabled, _) = recorded_summaries_switch(&mut vcx);
        assert!(note.contains("http://127.0.0.1:19") && !disabled, "{note}");
        press_recorded_summaries(&mut vcx);
        assert!(recorded_summaries_on(&state, &vcx));
    }

    /// The only provider goes away and comes back while Settings stays open: a
    /// press is refused meanwhile, and works again without leaving the page,
    /// whether or not anyone reported the repair.
    #[gpui::test]
    fn recorded_summaries_can_be_switched_on_after_a_repair(cx: &mut TestAppContext) {
        for reported in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let ids = ["synthetic-cloud"];
            let (state, mut vcx) = recorded_summaries_page(cx, dir.path(), false, &ids, false);
            let data = state.read_with(&vcx, |state, _| state.paths().data_dir.clone());
            let registry = data.join("models.toml");
            press_recorded_summaries(&mut vcx);
            assert!(!recorded_summaries_on(&state, &vcx), "nobody to send to");
            std::fs::write(&registry, "not a registry").unwrap();
            press_recorded_summaries(&mut vcx);
            assert!(!recorded_summaries_on(&state, &vcx), "unreadable");
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let why = tree.read(tree.find("summary-provider-unread")).1;
                assert!(why.contains("couldn't check"), "{why}");
            });
            std::fs::write(&registry, SYNTHETIC_CLOUD).unwrap();
            if reported {
                let changes = crate::watch::Changes {
                    models: true,
                    ..Default::default()
                };
                state.update(&mut vcx, |state, cx| state.library_changed(&changes, cx));
                vcx.run_until_parked();
            } else {
                press_recorded_summaries(&mut vcx);
                assert!(!recorded_summaries_on(&state, &vcx), "not named yet");
            }
            let (note, disabled, _) = recorded_summaries_switch(&mut vcx);
            assert!(note.contains("Synthetic Cloud") && !disabled, "{note}");
            press_recorded_summaries(&mut vcx);
            assert!(recorded_summaries_on(&state, &vcx));
        }
    }

    /// A press agrees to the names it was drawn with, not to an answer that
    /// arrived before the page was drawn again.
    #[gpui::test]
    fn a_press_agrees_to_the_names_on_screen(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let ids = ["openai-http", "synthetic-cloud"];
        let (state, mut vcx) = recorded_summaries_page(cx, dir.path(), false, &ids, false);
        let data = state.read_with(&vcx, |state, _| state.paths().data_dir.clone());
        std::fs::write(data.join("models.toml"), SYNTHETIC_CLOUD).unwrap();
        let read = vcx.update(|_, cx| {
            state.update(cx, |state, cx| {
                crate::views::generate::read_summary_receivers(state, cx)
            })
        });
        vcx.run_until_parked();
        let answer = vcx.foreground_executor().block_test(read);
        crate::ui::kit::dialog_gate::draw(&mut vcx);
        vcx.update(|window, cx| {
            let position = recorded_summaries_control(window).bounds().center();
            state.update(cx, |state, cx| state.answer_summary_receivers(answer, cx));
            let button = gpui::MouseButton::Left;
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    position,
                    button,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    position,
                    button,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
        });
        vcx.run_until_parked();
        assert!(
            !recorded_summaries_on(&state, &vcx),
            "not the ones on screen"
        );
        press_recorded_summaries(&mut vcx);
        assert!(recorded_summaries_on(&state, &vcx));
    }

    /// The user agrees to the providers the note names. When others would
    /// receive the recordings by now, the first press only names them, also if
    /// just the registry changed, and the second is for those.
    #[gpui::test]
    fn recorded_summaries_name_a_changed_provider_before_they_go_to_it(cx: &mut TestAppContext) {
        for registry_only in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let ids = ["openai-http", "synthetic-cloud"];
            let (state, mut vcx) = recorded_summaries_page(cx, dir.path(), false, &ids, false);
            let (note, ..) = recorded_summaries_switch(&mut vcx);
            assert!(!note.contains("Synthetic Cloud"), "{note}");
            let data = state.read_with(&vcx, |state, _| state.paths().data_dir.clone());
            let named = if registry_only {
                std::fs::write(data.join("models.toml"), SYNTHETIC_CLOUD).unwrap();
                "Synthetic Cloud"
            } else {
                Config::update(&data, |config| {
                    let http = config.providers.get_mut("openai-http").unwrap();
                    http.base_url = Some("http://127.0.0.1:19/v1".into());
                    Ok(())
                })
                .unwrap();
                "http://127.0.0.1:19"
            };
            press_recorded_summaries(&mut vcx);
            assert!(
                !recorded_summaries_on(&state, &vcx),
                "{named} was not shown"
            );
            let (note, disabled, _) = recorded_summaries_switch(&mut vcx);
            assert!(note.contains(named) && !disabled, "{note}");
            press_recorded_summaries(&mut vcx);
            assert!(recorded_summaries_on(&state, &vcx));
        }
    }

    #[test]
    fn hotword_note_follows_the_models_list() {
        let v = |plain_hints: Value| {
            parse_models_list(&serde_json::json!({
                "models": [
                    {"id": "synthetic-asr-plain", "display_name": "Acorn Voice", "accepts_hotwords": plain_hints,
                     "active_for": ["asr"]},
                    {"id": "synthetic-asr-hints", "display_name": "Clover Voice", "accepts_hotwords": true, "active_for": []}
                ],
                "profiles": [
                    {"id": "synthetic-plain", "asr": "synthetic-asr-plain", "active": true},
                    {"id": "synthetic-hints", "asr": "synthetic-asr-hints"},
                    {"id": "synthetic-gone", "asr": "synthetic-asr-missing"}
                ]
            }))
        };
        let note =
            hotword_note(crate::i18n::Locale::EnUs, &v(Value::Bool(false)), "ignored").unwrap();
        assert_eq!(note.model, "Acorn Voice");
        assert_eq!(note.profiles, ["Clover Voice"]);
        assert_eq!(
            speech_and_voices::format_hotword_note_in(crate::i18n::Locale::EnUs, &note),
            "Acorn Voice doesn’t use your word list. Clover Voice does."
        );
        // Takes hints, or the list does not say: no note.
        assert_eq!(
            hotword_note(crate::i18n::Locale::EnUs, &v(Value::Bool(true)), "ignored"),
            None
        );
        assert_eq!(
            hotword_note(crate::i18n::Locale::EnUs, &v(Value::Null), "ignored"),
            None
        );
        // No model marked active: the configured one.
        let mut list = v(Value::Bool(false));
        list.rows[0].active_for.clear();
        assert_eq!(
            hotword_note(crate::i18n::Locale::EnUs, &list, "synthetic-asr-hints"),
            None
        );
        let note = hotword_note(crate::i18n::Locale::EnUs, &list, "synthetic-asr-plain").unwrap();
        assert_eq!(note.model, "Acorn Voice");
        list.rows[0].display_name = None;
        list.profiles[0].description.clear();
        for locale in [crate::i18n::Locale::PtBr, crate::i18n::Locale::FrFr] {
            let note = hotword_note(locale, &list, "synthetic-asr-plain").unwrap();
            assert_eq!(
                note.model,
                crate::i18n::t_in(locale, Key::SetupUnnamedModel)
            );
        }
        list.rows.retain(|r| r.id != "synthetic-asr-hints");
        assert!(
            hotword_note(crate::i18n::Locale::EnUs, &list, "synthetic-asr-plain")
                .unwrap()
                .profiles
                .is_empty()
        );
    }

    fn settings_tab_reveals_controls_in_every_pane(cx: &mut TestAppContext, size: ReadingSize) {
        use gpui::component::ActiveTheme as _;

        let rem = 16. * size.scale();
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.appearance.reading_size = size;
        let speaker_model = config.profile.speaker_embedding.clone();
        config.set_speaker_grouping(
            &speaker_model,
            broscribe_core::config::SpeakerGrouping::custom(Some(0.5), Some(0.8)).unwrap(),
        );
        let (_, main, _view, visual) = settings_host_window_with(
            cx,
            dir.path(),
            config,
            retention_cli(dir.path(), "{}", false),
        );
        let [width, height] = [1440., 900.].map(gpui::Pixels::from);
        visual.simulate_resize(gpui::size(width, height));
        visual.update(|window, cx| {
            crate::ui::apply_reading_size(size, cx);
            window.set_rem_size(cx.theme().font_size);
            window.refresh();
        });
        for page in SettingsPage::ALL {
            let switched = main.update_in(visual, |main, window, cx| {
                main.select_settings_page(page, false, window, cx)
            });
            assert!(switched, "switching to {page:?} should succeed cleanly");
            visual.run_until_parked();
            crate::ui::kit::dialog_gate::draw(visual);
            visual.update(|window, cx| {
                assert_eq!(window.rem_size(), gpui::Pixels::from(rem));
                assert_eq!(cx.theme().font_size, gpui::Pixels::from(rem));
            });
            if page == SettingsPage::SummaryTemplates {
                visual.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert_eq!(
                        tree.read(tree.find("settings-templates-heading")),
                        ("Heading", "Templates"),
                    );
                    let duplicate = gpui::base::test_support::snapshots(window)
                        .into_iter()
                        .find(|node| node.label() == Some("Duplicate Meeting notes"))
                        .expect("Duplicate is labelled with its template");
                    let size = duplicate.bounds().size;
                    assert!(
                        size.width > size.height,
                        "Duplicate button has space for its label"
                    );
                });
            }
            let required: &[&str] = match page {
                SettingsPage::General => &["Refresh status"],
                SettingsPage::SpeechAndVoices => &["Manage models", "Custom", "Preview changes"],
                SettingsPage::SpeechModels => &["All models"],
                SettingsPage::SummariesAndAi => &["Preview summaries"],
                SettingsPage::SummaryTemplates => &[
                    "Edit Meeting notes",
                    "Duplicate Meeting notes",
                    "Run after automatic summaries: Meeting notes",
                    "New template…",
                ],
                SettingsPage::Notifications => &[
                    "One of your actions is due or overdue",
                    "Play a sound with notifications",
                ],
                SettingsPage::Storage => &["Preview retention"],
                SettingsPage::Privacy => &["Uninstall BroScribe…"],
                SettingsPage::About => &["Third-party licenses"],
                SettingsPage::Dictation => &[
                    "Hold to talk",
                    "Mute the computer while dictating",
                    "Remove hesitations",
                ],
                _ => &[],
            };
            crate::ui::kit::assert_tab_region(
                visual,
                &format!("{} at {size:?}", page.title()),
                "settings-page-content",
                required,
            );
        }
    }

    #[gpui::test]
    fn settings_tab_reveals_controls_in_every_pane_at_standard(cx: &mut TestAppContext) {
        settings_tab_reveals_controls_in_every_pane(cx, ReadingSize::Standard);
    }

    #[gpui::test]
    fn settings_tab_reveals_controls_in_every_pane_at_largest(cx: &mut TestAppContext) {
        settings_tab_reveals_controls_in_every_pane(cx, ReadingSize::Largest);
    }

    /// Round 13: the uninstall dialog's body and its list of steps scroll in
    /// the kit; with many steps in a short window at both sizes, Tab reveals
    /// every choice and action and never lands in the text-only list. The
    /// pane list scrolls too, and its one Tab stop stays in view.
    /// Round 15, self-attack on K7's class (a dialog's static text that
    /// contradicts its state): when the removal could not be checked or
    /// run, the dialog still asked "Uninstall BroScribe?" over the failure,
    /// with only Close to answer. Failed, it is titled for what happened.
    #[gpui::test]
    fn r15_a_failed_removal_no_longer_asks_to_uninstall(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, view, vcx) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("no-such-cli"),
        );
        view.update_in(vcx, |view, window, cx| view.open_uninstall(window, cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes.iter().any(|node| node.role == "Alert"),
                "the check failed: {:?}",
                tree.nodes.iter().map(|node| &node.name).collect::<Vec<_>>()
            );
            let dialog = tree
                .nodes
                .iter()
                .find(|node| node.role == "AlertDialog")
                .expect("the removal dialog");
            assert_eq!(dialog.name, "BroScribe removal");
        });
    }

    /// Round 15, self-attack on K5's class (content wider than its frame at
    /// Largest): the days to keep recordings sat in a 72 px field while its
    /// digits and padding grow with the text, so at Largest "365" did not
    /// fit. The field is as wide in rems: room for three digits at both
    /// sizes.
    #[gpui::test]
    fn r15_retention_days_fit_their_field_at_largest(cx: &mut TestAppContext) {
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            let dir = tempfile::tempdir().unwrap();
            let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
            let mut config = Config::default();
            config.retention = Retention::DeleteAfterDays { days: 365 };
            config.appearance.reading_size = size;
            let (_, view, vcx) = settings_root_window_with(cx, dir.path(), config, cli);
            crate::ui::kit::resize(vcx, 1440., 900.);
            view.update_in(vcx, |view, window, cx| {
                view.set_page(SettingsPage::Storage, window, cx)
            });
            crate::ui::kit::use_text_size(vcx, size);
            vcx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let field = gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| node.label() == Some("Days to keep recordings"))
                    .expect("the days field")
                    .bounds();
                // Three digits and the field's padding.
                assert!(
                    field.size.width >= window.rem_size() * 4.,
                    "{size:?}: the days field is {:?} wide at rem {:?}",
                    field.size.width,
                    window.rem_size()
                );
            });
        }
    }

    /// Options in a horizontal `ChoiceGroup` stand clearly further apart
    /// than a circle from its label, at both Standard and Largest text sizes.
    #[gpui::test]
    fn r15_radios_in_a_row_stand_apart_from_the_previous_option(cx: &mut TestAppContext) {
        struct HorizontalRadios {
            labels: &'static [&'static str],
        }
        impl gpui::Render for HorizontalRadios {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                let mut group = kit::ChoiceGroup::new(kit::choice_row(), "r15-radios", "Text size");
                for &label in self.labels {
                    group =
                        group.option(kit::choice(label, label, label == "Standard", |_, _, _| {}));
                }
                div().w_full().p_4().child(group)
            }
        }

        const LABELS: &[&str] = &["Small", "Standard", "Large", "Larger", "Largest"];
        cx.update(crate::ui::theme::init);
        let mut in_a_row = 0usize;
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            let window = cx.add_window(|_, _| HorizontalRadios { labels: LABELS });
            let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
            crate::ui::kit::resize(vcx, 1440., 900.);
            crate::ui::kit::use_text_size(vcx, size);
            let rem = vcx.update(|window, _| window.rem_size());
            let radios: Vec<_> = vcx.update(|window, _| {
                let nodes = gpui::base::test_support::snapshots(window);
                LABELS
                    .iter()
                    .map(|label| {
                        nodes
                            .iter()
                            .find(|node| {
                                node.role() == Some(Role::RadioButton)
                                    && node.label() == Some(*label)
                            })
                            .unwrap_or_else(|| panic!("{size:?}: the {label} radio"))
                            .bounds()
                    })
                    .collect()
            });
            for (pair, bounds) in LABELS.windows(2).zip(radios.windows(2)) {
                if (bounds[0].top() - bounds[1].top()).abs() * 2. > rem {
                    continue;
                }
                in_a_row += 1;
                let apart = bounds[1].left() - bounds[0].right();
                assert!(
                    apart >= rem,
                    "{size:?}: {:?} starts {apart:?} after {:?}, no further than a circle \
                     from its label",
                    pair[1],
                    pair[0]
                );
            }
        }
        assert!(
            in_a_row > 0,
            "horizontal ChoiceGroup has options side by side at some size: {in_a_row}"
        );
    }

    #[gpui::test]
    fn r13_uninstall_dialog_and_pane_list_tab_reveal_their_controls(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let steps = (0..14)
            .map(|i| {
                serde_json::json!({"action": format!("Remove synthetic item {i}"),
                    "path": format!("/synthetic/{i}"), "status": "pending", "detail": null})
            })
            .collect::<Vec<_>>();
        let preview = serde_json::json!({
            "ready": true, "confirmation": "synthetic-preview", "manual_steps": [], "steps": steps
        });
        let cli = TestCli::fake(move |_, _| Ok(preview.clone()));
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Privacy, window, cx);
                let opener = this.uninstall_focus.clone();
                opener.focus(window, cx);
                this.open_uninstall(window, cx);
            })
        });
        vcx.run_until_parked();
        crate::ui::kit::assert_tab_region_at_both_sizes(
            vcx,
            "Uninstall",
            "uninstall-body",
            &[
                "Delete BroScribe-created data and settings",
                "Delete the meeting library",
                "Cancel",
                "Uninstall BroScribe",
            ],
        );
        let mut overflowed = false;
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            crate::ui::kit::use_text_size(vcx, size);
            overflowed |= crate::ui::kit::assert_text_region(
                vcx,
                &format!("Uninstall steps at {size:?}"),
                "uninstall-steps",
                "Uninstall steps",
            );
        }
        assert!(overflowed, "the steps overflow at Largest");
    }

    #[gpui::test]
    fn largest_general_shows_all_text_size_choices_clear_of_the_lower_edge(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.appearance.reading_size = ReadingSize::Largest;
        let (_, view, visual) =
            settings_root_window_with(cx, dir.path(), config, dir.path().join("synthetic-cli"));
        let [width, height] = [1440., 900.].map(gpui::Pixels::from);
        visual.simulate_resize(gpui::size(width, height));
        let choices = visual.update(|window, cx| {
            window.set_rem_size(gpui::Pixels::from(32.));
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::General, window, cx);
                view.login.value = Some(false);
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let picker = &tree.nodes[tree.find("settings-reading-size")];
            assert_eq!(picker.role, "ComboBox");
            assert_eq!(picker.name, "Text size");
            let snapshot = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::ComboBox)
                        && node
                            .path()
                            .last()
                            .is_some_and(|part| part.to_string() == "settings-reading-size")
                })
                .expect("settings-reading-size picker");
            assert_eq!(snapshot.value(), Some("Largest"));
            snapshot.bounds()
        });
        let viewport = visual.debug_bounds("settings-page-content").unwrap();
        assert!(choices.right() <= viewport.right() && choices.left() >= viewport.left());
        assert!(
            choices.bottom() + gpui::Pixels::from(32.) <= viewport.bottom(),
            "{choices:?}, {viewport:?}"
        );
        kit::dialog_gate::click(visual, "settings-reading-size", Role::ComboBox);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let options: Vec<_> = tree
                .nodes
                .iter()
                .filter(|node| node.role == "ListItem")
                .map(|node| node.name.as_str())
                .collect();
            let expected: Vec<_> = ReadingSize::ALL
                .into_iter()
                .map(|size| super::general::reading_size_label_in(crate::i18n::Locale::EnUs, size))
                .collect();
            assert_eq!(options, expected);
            let list_ix = tree
                .nodes
                .iter()
                .position(|node| node.role == "List")
                .expect("text-size list should open");
            let subtree = tree.subtree(list_ix);
            assert!(
                !subtree.iter().any(|&ix| tree.nodes[ix].role == "TextInput"),
                "text-size picker should not be searchable"
            );
            assert!(
                !tree.nodes.iter().any(|node| node.role == "TextInput"),
                "text-size picker should not render a search box"
            );
        });
    }

    #[gpui::test]
    fn largest_settings_sidebar_shows_privacy_updates_and_help(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.appearance.reading_size = ReadingSize::Largest;
        let (_, main, view, visual) =
            settings_host_window_with(cx, dir.path(), config, dir.path().join("synthetic-cli"));
        let [width, height] = [2200., 1400.].map(gpui::Pixels::from);
        visual.simulate_resize(gpui::size(width, height));
        let last_pages = [
            ("settings-page-11", SettingsPage::Privacy),
            ("settings-page-12", SettingsPage::Updates),
            ("settings-page-13", SettingsPage::About),
        ];
        visual.update(|window, cx| {
            crate::ui::apply_reading_size(ReadingSize::Largest, cx);
            window.set_rem_size(cx.theme().font_size);
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::About, window, cx)
            });
            main.update(cx, |main, _| {
                main.scroll_settings_sidebar_to(SettingsPage::About)
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(window.viewport_size(), gpui::size(width, height));
            assert_eq!(window.rem_size(), gpui::Pixels::from(32.));
            let list = &tree.nodes[tree.find("settings-sidebar-owner")];
            assert!(
                list.description
                    .starts_with("Switches and choices apply at once.")
            );
            for (selector, page) in last_pages {
                assert_eq!(
                    tree.read(tree.find(selector)),
                    ("ListBoxOption", page.title())
                );
            }
        });
        let viewport = visual.debug_bounds("settings-sidebar-pages").unwrap();
        for (selector, page) in last_pages {
            let row = visual.debug_bounds(selector).unwrap();
            assert!(
                viewport.top() <= row.top() && row.bottom() <= viewport.bottom(),
                "{} falls outside the Settings list: {row:?} in {viewport:?}",
                page.title(),
            );
        }
    }

    #[gpui::test]
    fn calendar_update_and_ai_tool_panes_scroll_at_largest_text(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = TestCli::fake(agents::tests::synthetic_agents_fake(dir.path()));
        let (state, window) =
            settings_window_with(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)), cli);
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.appearance.reading_size = ReadingSize::Largest;
            state.set_config(config, cx);
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(640.), px(440.)));
        for page in [
            SettingsPage::Calendars,
            SettingsPage::Updates,
            SettingsPage::AiTools,
        ] {
            window
                .update(&mut visual, |view, window, cx| {
                    view.set_page(page, window, cx)
                })
                .unwrap();
            visual.run_until_parked();
            let scroll = window
                .update(&mut visual, |view, _, _| view.page_scroll.clone())
                .unwrap();
            visual.update(|window, cx| {
                window.set_rem_size(px(21.));
                window.draw(cx).clear(cx);
                let viewport = scroll.bounds();
                assert!(
                    viewport.size.width > px(480.),
                    "{page:?} uses the full-width pane: {viewport:?}"
                );
                assert!(
                    viewport.right() <= window.viewport_size().width,
                    "{page:?}: {viewport:?}"
                );
                assert_eq!(scroll.offset().y, px(0.));
                assert!(scroll.max_offset().y > px(0.), "{page:?} must scroll");
                scroll.set_offset(gpui::point(px(0.), -scroll.max_offset().y));
                window.refresh();
                window.draw(cx).clear(cx);
                assert!(scroll.offset().y < px(0.));
            });
        }
    }

    #[gpui::test]
    fn providers_refresh_on_entry_and_after_the_assistant_drafts_go_on_leave(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (_state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let listings = || {
            std::fs::read_to_string(dir.path().join("args.log"))
                .unwrap_or_default()
                .lines()
                .filter(|l| l.ends_with("providers list"))
                .count()
        };
        assert_eq!(listings(), 0, "General shows no provider");
        let go = |page, cx: &mut TestAppContext| {
            window
                .update(cx, |this, window, cx| this.set_page(page, window, cx))
                .unwrap();
            cx.run_until_parked();
        };
        go(SettingsPage::SummariesAndAi, cx);
        assert_eq!(listings(), 1);
        let pending = |window: gpui::WindowHandle<SettingsView>, cx: &mut TestAppContext| {
            window
                .update(cx, |this, _, cx| {
                    let (form, consent) = this.providers.read(cx).open_drafts();
                    (form.map(str::to_owned), consent.map(str::to_owned))
                })
                .unwrap()
        };
        let open_drafts = |window: gpui::WindowHandle<SettingsView>, cx: &mut TestAppContext| {
            window
                .update(cx, |this, window, cx| {
                    this.providers.update(cx, |p, cx| {
                        p.type_api_key("remote", "sk-synthetic", window, cx);
                        p.request_consent("remote".into(), cx);
                    })
                })
                .unwrap();
        };
        open_drafts(window, cx);
        assert_eq!(
            pending(window, cx),
            (Some("remote".into()), Some("remote".into()))
        );
        go(SettingsPage::General, cx);
        assert_eq!(pending(window, cx), (None, None));
        assert_eq!(listings(), 1);
        // Entering the provider pane refreshes detection and key state.
        go(SettingsPage::SummariesAndAi, cx);
        assert_eq!(listings(), 2);
        // The assistant replaces the page (Settings' drafts go) and its
        // close relists Settings' providers.
        open_drafts(window, cx);
        window
            .update(cx, |this, window, cx| this.open_setup(window, cx))
            .unwrap();
        assert_eq!(
            pending(window, cx),
            (Some("remote".into()), Some("remote".into()))
        );
        cx.run_until_parked();
        let before_close = listings();
        window
            .update(cx, |this, _, cx| {
                let setup = this.setup.clone().unwrap();
                setup.update(cx, |setup, cx| setup.close(cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| assert!(this.setup.is_none()))
            .unwrap();
        assert_eq!(listings(), before_close + 1);
    }

    /// A saved key or the assistant's close starts nothing for a closed
    /// Settings; opening it reads its page.
    #[gpui::test]
    fn closed_settings_reads_nothing_until_it_opens_again(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        for page in [
            SettingsPage::Privacy,
            SettingsPage::SpeechModels,
            SettingsPage::SummariesAndAi,
        ] {
            window
                .update(cx, |this, window, cx| this.set_page(page, window, cx))
                .unwrap();
            cx.run_until_parked();
        }
        let reads = |cx: &mut TestAppContext| {
            let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
            let count = |command: &str| log.lines().filter(|l| l.ends_with(command)).count();
            let voices = window
                .update(cx, |this, _, _| this.enrollment.generation)
                .unwrap();
            (
                count("providers list"),
                count("agents status"),
                count("models list"),
                voices,
            )
        };
        let before = reads(cx);
        window
            .update(cx, |this, window, cx| {
                this.providers
                    .update(cx, |providers, cx| providers.disable("remote".into(), cx));
                this.on_leave_embedded(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(reads(cx), before, "a change that ends after closing");
        state.update(cx, |state, cx| {
            state.invalidate_model_lists_for_provider_if("remote", true, cx);
        });
        cx.run_until_parked();
        assert_eq!(reads(cx), before, "a saved key");

        // A key saved while a closed page's list is still running lists nothing again.
        window
            .update(cx, |this, window, cx| {
                this.on_enter_embedded(None, SettingsPageFollowUp::None, false, window, cx);
                this.on_leave_embedded(window, cx);
            })
            .unwrap();
        state.update(cx, |state, cx| {
            state.invalidate_model_lists_for_provider_if("remote", true, cx);
        });
        cx.run_until_parked();
        assert_eq!(reads(cx).0, before.0 + 1, "a key saved during the list");

        window
            .update(cx, |this, window, cx| this.open_setup(window, cx))
            .unwrap();
        cx.run_until_parked();
        let before = reads(cx);
        window
            .update(cx, |this, _, cx| {
                let setup = this.setup.clone().unwrap();
                setup.update(cx, |setup, cx| setup.close(cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(reads(cx), before, "the assistant closed");

        window
            .update(cx, |this, window, cx| {
                this.on_enter_embedded(None, SettingsPageFollowUp::None, false, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            reads(cx),
            (before.0 + 1, before.1, before.2, before.3),
            "opened again on Summaries and AI"
        );

        // General shows no models, so it doesn't list them after the assistant.
        window
            .update(cx, |this, window, cx| {
                this.set_page(SettingsPage::General, window, cx);
                this.open_setup(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        let before = reads(cx);
        window
            .update(cx, |this, _, cx| {
                let setup = this.setup.clone().unwrap();
                setup.update(cx, |setup, cx| setup.close(cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(reads(cx), before, "the assistant closed over General");
    }

    #[gpui::test]
    fn r71_settings_explains_why_quit_waits_for_a_library_switch(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (handle, settings) = open_settings_for_close_tests(dir.path(), cx);
        for state in [
            LibrarySwitch::Opening,
            LibrarySwitch::Switching {
                path: dir.path().join("other-library"),
                gate: broscribe_platform_native::library_switch::SwitchPhaseGate::new_committing_for_test(),
            },
            LibrarySwitch::Cancelling,
        ] {
            cx.update(|cx| {
                settings.update(cx, |view, cx| {
                    view.library_switch = state;
                    cx.notify();
                });
                assert!(!crate::ui::settings_window::prepare_to_quit(
                    |_, _| panic!("Quit resumed while the switch was busy"),
                    cx,
                ));
            });
            handle
                .update(cx, |_, window, cx| {
                    window.activate_a11y_for_tests();
                    window.draw(cx).clear(cx);
                    assert!(
                        window
                            .debug_a11y_tree_json()
                            .unwrap()
                            .contains("You can quit when it finishes.")
                    );
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn r68_settings_stays_open_until_confirmed_library_switch_restarts(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (handle, settings) = open_settings_for_close_tests(dir.path(), cx);
        let invalid = dir.path().join("not-a-folder");
        std::fs::write(&invalid, b"synthetic file").unwrap();
        handle
            .update(cx, |_, window, cx| {
                settings.update(cx, |this, cx| {
                    this.select_library(invalid, cx);
                    assert_eq!(this.library_switch, LibrarySwitch::Opening);
                });
                crate::ui::windows::close_window_checked(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.windows().contains(&handle));
        settings.read_with(cx, |this, _| {
            assert_eq!(this.library_switch, LibrarySwitch::Idle);
            assert!(this.setting_notices["library"].is_error());
        });

        let state = settings.read_with(cx, |this, _| this.state.clone());
        let target = dir.path().join("other-library");
        std::fs::create_dir(&target).unwrap();
        let imports = cx.update(ImportRuns::global);
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));
        let _main = cx.add_empty_window();
        let request = crate::views::import_sheet::ImportRequest {
            kind: broscribe_core::schema::ImportKind::Meeting,
            path: dir.path().join("synthetic.wav"),
            handling: Handling::Copy,
            language: None,
            title: None,
            date: None,
            participants: Vec::new(),
            manifest: false,
        };
        let old = state.read_with(cx, |state, _| state.library().root().to_path_buf());
        handle
            .update(cx, |_, window, cx| {
                state.update(cx, |state, cx| {
                    state.start_imports(vec![request], &imports, cx)
                });
                settings.update(cx, |this, cx| {
                    this.library_chosen(None, old.clone(), target.clone(), cx);
                    assert_eq!(this.library_switch, LibrarySwitch::Waiting(target.clone()));
                });
                crate::ui::windows::close_window_checked(window, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let (role, words) = tree.read(tree.find("settings-library-switching"));
                assert_eq!(role, "Status");
                assert!(words.contains("Keep Settings open."));
            })
            .unwrap();
        drop(settings);
        wait_until_test(cx, "deferred switch finishes", || restarts.get() == 1);

        assert!(cx.windows().contains(&handle));
        assert!(!imports.read_with(cx, |runs, _| runs.is_busy()));
        assert_eq!(restarts.get(), 1);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );
    }

    fn wait_until_test(cx: &mut TestAppContext, label: &str, mut done: impl FnMut() -> bool) {
        wait_until_cx(cx, label, |_| done());
    }

    fn wait_until_cx(
        cx: &mut TestAppContext,
        label: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for: {label}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[gpui::test]
    fn library_switch_waits_for_sheet_imports(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let runs = cx.update(ImportRuns::global);
        let request = crate::views::import_sheet::ImportRequest {
            kind: broscribe_core::schema::ImportKind::Meeting,
            path: dir.path().join("synthetic.wav"),
            handling: Handling::Copy,
            language: None,
            title: None,
            date: None,
            participants: Vec::new(),
            manifest: false,
        };
        state.update(cx, |s, cx| s.start_imports(vec![request], &runs, cx));
        let other = dir.path().join("other-lib");
        std::fs::create_dir(&other).unwrap();
        window
            .update(cx, |this, _, cx| {
                assert!(jobs_busy(this.state.read(cx), this.imports.read(cx)));
                this.library_switch = LibrarySwitch::Waiting(other.clone());
                this.maybe_switch_library(cx);
                assert_eq!(this.library_switch, LibrarySwitch::Waiting(other.clone()));
            })
            .unwrap();
        // The import finished: the deferred switch went ahead on its own.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let idle = window
                .update(cx, |this, _, _| this.library_switch == LibrarySwitch::Idle)
                .unwrap();
            if idle {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for deferred sheet-import switch"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[gpui::test]
    fn library_switch_waits_for_active_dictation_and_model_downloads(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        use crate::test_support::{FakeOverlay, attach_dictation};
        use broscribe_platform::HotkeyAction;

        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                synthetic_cli(dir.path()).into_init(
                    crate::test_support::test_paths(dir.path()),
                    Config::default(),
                    Library::open(dir.path().join("lib")).unwrap(),
                ),
                cx,
            )
        });
        let fakes = attach_dictation(&state, std::rc::Rc::new(FakeOverlay::default()), cx);
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| {
            SettingsView::open_for_test(state.clone(), deps, SettingsPage::Storage, window, cx)
        });
        cx.run_until_parked();
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        // Start both a dictation session and an in-flight catalog pull.
        assert!(fakes.monitor.emit(HotkeyAction::Toggle));
        cx.run_until_parked();
        let catalog = state.read_with(cx, |s, _| s.model_catalog().clone());
        catalog.update(cx, |c, cx| {
            c.pulls_mut_for_tests()
                .insert("synthetic-asr".into(), PullState::Running(None));
            cx.notify();
        });
        let other = dir.path().join("dictation-target");
        std::fs::create_dir(&other).unwrap();
        let fake_deps: LibrarySwitchDepsFactory = Arc::new(|| OwnedSwitchDeps {
            autostart: Box::new(broscribe_platform::fakes::FakeAutostart::default()),
            agent_instance: Box::new(broscribe_platform::fakes::FakeAgentInstanceProbe::default()),
            process: Box::new(broscribe_platform::fakes::FakeProcessProbe::new(1)),
            timeout: std::time::Duration::from_secs(15),
        });
        window
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(fake_deps);
                this.select_library(other.clone(), cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert!(library_activity_busy(
                    this.state.read(cx),
                    this.imports.read(cx),
                    cx
                ));
                assert_eq!(this.library_switch, LibrarySwitch::Waiting(other.clone()));
            })
            .unwrap();
        assert_eq!(restarts.get(), 0);

        // Release the catalog pull first: active dictation alone still holds the switch.
        catalog.update(cx, |c, cx| {
            c.pulls_mut_for_tests().clear();
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(restarts.get(), 0);
        window
            .update(cx, |this, _, cx| {
                assert!(library_activity_busy(
                    this.state.read(cx),
                    this.imports.read(cx),
                    cx
                ));
                assert_eq!(this.library_switch, LibrarySwitch::Waiting(other.clone()));
            })
            .unwrap();

        // Start a fresh pull, end dictation, verify pull alone still holds the switch.
        catalog.update(cx, |c, cx| {
            c.pulls_mut_for_tests()
                .insert("synthetic-asr".into(), PullState::Running(None));
            cx.notify();
        });
        fakes.controller.update(cx, |ctl, cx| ctl.cancel(cx));
        cx.run_until_parked();
        assert_eq!(restarts.get(), 0);
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.library_switch, LibrarySwitch::Waiting(other.clone()));
            })
            .unwrap();

        // Finish the model pull: observer triggers maybe_switch_library and restarts.
        catalog.update(cx, |c, cx| {
            c.pulls_mut_for_tests().clear();
            cx.notify();
        });
        wait_until_test(cx, "dictation+pull switch restarts", || restarts.get() == 1);
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &other.canonicalize().unwrap()
            ))
        );
    }

    #[gpui::test]
    fn library_switch_coordinates_agent_restart_and_surfaces_partial_failure(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use broscribe_ipc::Call;
        use broscribe_platform::fakes::FakeAgentInstanceProbe;
        use broscribe_platform::{AgentServiceStatus, Autostart};
        use broscribe_platform_native::ipc::Endpoint;
        use broscribe_platform_native::library_switch::test_support::spawn_fake_switch_agent;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        struct FakeAgentAutostart {
            on_start: Arc<dyn Fn() -> Result<()> + Send + Sync>,
        }
        impl Autostart for FakeAgentAutostart {
            fn is_enabled(&self) -> Result<bool> {
                Ok(true)
            }
            fn set_enabled(&self, _: bool) -> Result<()> {
                Ok(())
            }
            fn agent_status(&self) -> Result<AgentServiceStatus> {
                Ok(AgentServiceStatus::Running)
            }
            fn start(&self) -> Result<()> {
                (self.on_start)()
            }
        }
        struct AliveFlag {
            pid: u32,
            alive: Arc<AtomicBool>,
        }
        impl broscribe_platform::ProcessProbe for AliveFlag {
            fn current_pid(&self) -> u32 {
                1
            }
            fn is_alive(&self, pid: u32) -> bool {
                pid == self.pid && self.alive.load(Ordering::Acquire)
            }
        }

        // Case 1: running agent on A acquires switch lease, restarts on B, verifies root, then UI restarts.
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old_lib = state.read_with(cx, |s, _| s.library().root().to_path_buf());
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive_a = Arc::new(AtomicBool::new(true));
        let agent_a = spawn_fake_switch_agent(
            data.clone(),
            old_lib.clone(),
            51_001,
            false,
            Arc::clone(&calls),
            Arc::clone(&alive_a),
        );
        let agent_b_slot: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let alive_b = Arc::new(AtomicBool::new(true));
        let deps_factory: LibrarySwitchDepsFactory = Arc::new({
            let data = data.clone();
            let calls = Arc::clone(&calls);
            let alive_a = Arc::clone(&alive_a);
            let alive_b = Arc::clone(&alive_b);
            let agent_b_slot = Arc::clone(&agent_b_slot);
            move || {
                let data = data.clone();
                let calls = Arc::clone(&calls);
                let alive_b = Arc::clone(&alive_b);
                let agent_b_slot = Arc::clone(&agent_b_slot);
                OwnedSwitchDeps {
                    autostart: Box::new(FakeAgentAutostart {
                        on_start: Arc::new(move || {
                            let saved = Config::load(&data)?.library.unwrap();
                            *agent_b_slot.lock().unwrap() = Some(spawn_fake_switch_agent(
                                data.clone(),
                                saved,
                                51_002,
                                false,
                                Arc::clone(&calls),
                                Arc::clone(&alive_b),
                            ));
                            Ok(())
                        }),
                    }),
                    agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                    process: Box::new(AliveFlag {
                        pid: 51_001,
                        alive: Arc::clone(&alive_a),
                    }),
                    timeout: Duration::from_secs(15),
                }
            }
        });
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));
        window
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            })
            .unwrap();
        wait_until_test(cx, "agent switch restarts UI", || restarts.get() == 1);
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );
        let seen_calls = calls.lock().unwrap().clone();
        assert!(seen_calls.iter().any(|m| m == "library.switch_acquire"));
        assert!(seen_calls.iter().any(|m| m == "daemon.stop"));
        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        agent_a.join().unwrap();
        if let Some(h) = agent_b_slot.lock().unwrap().take() {
            h.join().unwrap();
        }

        // Case 2: partial failure (config saved, agent restart fails) does NOT restart UI and reports alert.
        let dir2 = tempfile::tempdir().unwrap();
        let (state2, window2) =
            settings_window(cx, dir2.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data2 = state2.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old2 = state2.read_with(cx, |s, _| s.library().root().to_path_buf());
        Config::update(&data2, |c| {
            c.library = Some(old2.clone());
            Ok(())
        })
        .unwrap();
        let target2 = dir2.path().join("lib-b");
        std::fs::create_dir(&target2).unwrap();
        let calls2 = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive2 = Arc::new(AtomicBool::new(true));
        let agent2 = spawn_fake_switch_agent(
            data2.clone(),
            old2,
            52_001,
            false,
            calls2,
            Arc::clone(&alive2),
        );
        let fail_deps: LibrarySwitchDepsFactory = Arc::new(move || OwnedSwitchDeps {
            autostart: Box::new(FakeAgentAutostart {
                on_start: Arc::new(|| Err(broscribe_core::Error::Internal("start failed".into()))),
            }),
            agent_instance: Box::new(FakeAgentInstanceProbe::default()),
            process: Box::new(AliveFlag {
                pid: 52_001,
                alive: Arc::clone(&alive2),
            }),
            timeout: Duration::from_secs(15),
        });
        let restarts2 = std::rc::Rc::new(Cell::new(0));
        let seen2 = restarts2.clone();
        let _watch2 = cx.update(|cx| cx.on_app_restart(move |_| seen2.set(seen2.get() + 1)));
        window2
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(fail_deps);
                this.select_library(target2.clone(), cx);
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let done = window2
                .update(cx, |this, _, _| {
                    this.library_switch == LibrarySwitch::Idle
                        && this.setting_notices.contains_key("library")
                })
                .unwrap();
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for partial-failure notice"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(restarts2.get(), 0, "partial failure must not restart UI");
        assert_eq!(
            Config::load(&data2).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target2.canonicalize().unwrap()
            ))
        );
        window2
            .update(cx, |this, _, _| {
                assert_eq!(this.library_switch, LibrarySwitch::Idle);
                assert!(this.setting_notices["library"].is_error());
                let text = this.setting_notices["library"].text_in(Locale::EnUs);
                assert!(text.contains("The new library was saved"), "{text}");
                assert!(text.contains("Restart BroScribe Agent"), "{text}");
            })
            .unwrap();
        agent2.join().unwrap();
    }

    #[gpui::test]
    fn library_switch_retries_after_admission_timeout_and_respects_queued_agent_jobs(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use broscribe_ipc::{Call, StoppedRecording, StoppedRecordingState};
        use broscribe_platform::fakes::FakeAgentInstanceProbe;
        use broscribe_platform::{AgentServiceStatus, Autostart};
        use broscribe_platform_native::ipc::Endpoint;
        use broscribe_platform_native::library_switch::test_support::{
            spawn_fake_switch_agent, spawn_fake_switch_agent_with_busy,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::Duration;

        struct ScriptedAutostart(Arc<dyn Fn() -> Result<()> + Send + Sync>);
        impl Autostart for ScriptedAutostart {
            fn is_enabled(&self) -> Result<bool> {
                Ok(true)
            }
            fn set_enabled(&self, _: bool) -> Result<()> {
                Ok(())
            }
            fn agent_status(&self) -> Result<AgentServiceStatus> {
                Ok(AgentServiceStatus::Running)
            }
            fn start(&self) -> Result<()> {
                (self.0)()
            }
        }
        struct AliveFlag {
            pid: u32,
            alive: Arc<AtomicBool>,
        }
        impl broscribe_platform::ProcessProbe for AliveFlag {
            fn current_pid(&self) -> u32 {
                1
            }
            fn is_alive(&self, pid: u32) -> bool {
                pid == self.pid && self.alive.load(Ordering::Acquire)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let transport =
            crate::test_support::FakeTransport::with_handler(|_| Ok(serde_json::json!({})));
        let daemon = cx.update(|cx| crate::daemon::DaemonClient::detached(transport, cx));
        state.update(cx, |s, cx| s.attach_daemon(daemon.clone(), cx));
        cx.run_until_parked();

        // Queued/deferred jobs and pending-save stopped recordings mark activity busy.
        daemon.update(cx, |d, cx| {
            d.panel.jobs_queued = true;
            cx.notify();
        });
        window
            .update(cx, |this, _, cx| {
                assert!(library_activity_busy(
                    this.state.read(cx),
                    this.imports.read(cx),
                    cx
                ));
            })
            .unwrap();
        daemon.update(cx, |d, cx| {
            d.panel.jobs_queued = false;
            d.panel.stopped.push(StoppedRecording {
                session_id: "s-pending".into(),
                title: Some("Synthetic".into()),
                tags: Vec::new(),
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Queued { ahead: 0 },
            });
            cx.notify();
        });
        window
            .update(cx, |this, _, cx| {
                assert!(library_activity_busy(
                    this.state.read(cx),
                    this.imports.read(cx),
                    cx
                ));
            })
            .unwrap();
        daemon.update(cx, |d, cx| {
            d.panel.stopped.clear();
            cx.notify();
        });

        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old_lib = state.read_with(cx, |s, _| s.library().root().to_path_buf());
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive_a = Arc::new(AtomicBool::new(true));
        let busy = Arc::new(AtomicUsize::new(usize::MAX));
        let agent_a = spawn_fake_switch_agent_with_busy(
            data.clone(),
            old_lib.clone(),
            53_001,
            Arc::clone(&busy),
            Arc::clone(&calls),
            Arc::clone(&alive_a),
        );
        let agent_b_slot: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let alive_b = Arc::new(AtomicBool::new(true));
        let attempt = Arc::new(AtomicUsize::new(0));
        let deps_factory: LibrarySwitchDepsFactory = Arc::new({
            let data = data.clone();
            let calls = Arc::clone(&calls);
            let alive_a = Arc::clone(&alive_a);
            let alive_b = Arc::clone(&alive_b);
            let agent_b_slot = Arc::clone(&agent_b_slot);
            let attempt = Arc::clone(&attempt);
            move || {
                let n = attempt.fetch_add(1, Ordering::SeqCst);
                let data = data.clone();
                let calls = Arc::clone(&calls);
                let alive_b = Arc::clone(&alive_b);
                let agent_b_slot = Arc::clone(&agent_b_slot);
                OwnedSwitchDeps {
                    autostart: Box::new(ScriptedAutostart(Arc::new(move || {
                        let saved = Config::load(&data)?.library.unwrap();
                        *agent_b_slot.lock().unwrap() = Some(spawn_fake_switch_agent(
                            data.clone(),
                            saved,
                            53_002,
                            false,
                            Arc::clone(&calls),
                            Arc::clone(&alive_b),
                        ));
                        Ok(())
                    }))),
                    agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                    process: Box::new(AliveFlag {
                        pid: 53_001,
                        alive: Arc::clone(&alive_a),
                    }),
                    timeout: if n == 0 {
                        Duration::from_millis(900)
                    } else {
                        Duration::from_secs(15)
                    },
                }
            }
        });
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        window
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            })
            .unwrap();

        // First attempt times out pre-commit: returns to Waiting with no error and old root preserved.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let returned_to_waiting = window
                .update(cx, |this, _, _| {
                    attempt.load(Ordering::SeqCst) >= 1
                        && this.library_switch == LibrarySwitch::Waiting(target.clone())
                        && this.library_switch_retry_waiting
                })
                .unwrap();
            if returned_to_waiting {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for admission timeout to return to Waiting"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(restarts.get(), 0);
        assert_eq!(Config::load(&data).unwrap().library, Some(old_lib.clone()));
        window
            .update(cx, |this, _, _| {
                assert!(!this.setting_notices.contains_key("library"));
                assert!(this.library_switch_old.is_some());
            })
            .unwrap();

        // Agent becomes idle and daemon notifies: switch retries and completes.
        busy.store(0, Ordering::SeqCst);
        daemon.update(cx, |_, cx| cx.notify());
        wait_until_test(cx, "retry after timeout completes", || restarts.get() == 1);
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );

        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        agent_a.join().unwrap();
        if let Some(h) = agent_b_slot.lock().unwrap().take() {
            h.join().unwrap();
        }
    }

    #[gpui::test]
    fn library_switch_withdraws_on_pre_commit_draft_and_waits_for_post_commit_draft(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use broscribe_ipc::Call;
        use broscribe_platform::fakes::FakeAgentInstanceProbe;
        use broscribe_platform::{AgentServiceStatus, Autostart};
        use broscribe_platform_native::ipc::Endpoint;
        use broscribe_platform_native::library_switch::test_support::{
            spawn_fake_switch_agent, spawn_fake_switch_agent_with_busy,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::Duration;

        struct ScriptedAutostart(Arc<dyn Fn() -> Result<()> + Send + Sync>);
        impl Autostart for ScriptedAutostart {
            fn is_enabled(&self) -> Result<bool> {
                Ok(true)
            }
            fn set_enabled(&self, _: bool) -> Result<()> {
                Ok(())
            }
            fn agent_status(&self) -> Result<AgentServiceStatus> {
                Ok(AgentServiceStatus::Running)
            }
            fn start(&self) -> Result<()> {
                (self.0)()
            }
        }
        struct AliveFlag {
            pid: u32,
            alive: Arc<AtomicBool>,
        }
        impl broscribe_platform::ProcessProbe for AliveFlag {
            fn current_pid(&self) -> u32 {
                1
            }
            fn is_alive(&self, pid: u32) -> bool {
                pid == self.pid && self.alive.load(Ordering::Acquire)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old_lib = state.read_with(cx, |s, _| s.library().root().to_path_buf());
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive_a = Arc::new(AtomicBool::new(true));
        let busy = Arc::new(AtomicUsize::new(usize::MAX));
        let agent_a = spawn_fake_switch_agent_with_busy(
            data.clone(),
            old_lib.clone(),
            54_001,
            Arc::clone(&busy),
            Arc::clone(&calls),
            Arc::clone(&alive_a),
        );
        let agent_b_slot: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let alive_b = Arc::new(AtomicBool::new(true));
        let entered_post_commit = Arc::new(AtomicBool::new(false));
        let release_post_commit = Arc::new(AtomicBool::new(false));
        let deps_factory: LibrarySwitchDepsFactory = Arc::new({
            let data = data.clone();
            let calls = Arc::clone(&calls);
            let alive_a = Arc::clone(&alive_a);
            let alive_b = Arc::clone(&alive_b);
            let agent_b_slot = Arc::clone(&agent_b_slot);
            let entered_post_commit = Arc::clone(&entered_post_commit);
            let release_post_commit = Arc::clone(&release_post_commit);
            move || {
                let data = data.clone();
                let calls = Arc::clone(&calls);
                let alive_b = Arc::clone(&alive_b);
                let agent_b_slot = Arc::clone(&agent_b_slot);
                let entered_post_commit = Arc::clone(&entered_post_commit);
                let release_post_commit = Arc::clone(&release_post_commit);
                OwnedSwitchDeps {
                    autostart: Box::new(ScriptedAutostart(Arc::new(move || {
                        entered_post_commit.store(true, Ordering::Release);
                        let deadline = std::time::Instant::now() + Duration::from_secs(10);
                        while !release_post_commit.load(Ordering::Acquire) {
                            assert!(std::time::Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        let saved = Config::load(&data)?.library.unwrap();
                        *agent_b_slot.lock().unwrap() = Some(spawn_fake_switch_agent(
                            data.clone(),
                            saved,
                            54_002,
                            false,
                            Arc::clone(&calls),
                            Arc::clone(&alive_b),
                        ));
                        Ok(())
                    }))),
                    agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                    process: Box::new(AliveFlag {
                        pid: 54_001,
                        alive: Arc::clone(&alive_a),
                    }),
                    timeout: Duration::from_secs(15),
                }
            }
        });
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        window
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            })
            .unwrap();

        // Wait until worker is actively polling admission.
        wait_until_test(cx, "worker entered admission wait", || {
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|m| m == "library.switch_acquire")
        });

        // Pre-commit: dirtying a draft withdraws the worker without committing.
        window
            .update(cx, |this, window, cx| {
                let input = this.summary_instructions.clone();
                input.update(cx, |i, cx| i.set_value("Unsaved draft", window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        busy.store(0, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let waiting = window
                .update(cx, |this, _, _| {
                    this.library_switch == LibrarySwitch::Waiting(target.clone())
                })
                .unwrap();
            if waiting {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for pre-commit withdrawal to return to Waiting"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(restarts.get(), 0);
        assert_eq!(Config::load(&data).unwrap().library, Some(old_lib.clone()));
        assert!(!calls.lock().unwrap().iter().any(|m| m == "daemon.stop"));

        // Clear draft: switch commits and pauses in autostart.start() (post-commit).
        window
            .update(cx, |this, window, cx| {
                this.revert_instructions(window, cx);
            })
            .unwrap();
        wait_until_test(cx, "worker reached post-commit autostart", || {
            entered_post_commit.load(Ordering::Acquire)
        });

        // Dirty a draft while post-commit agent restart is underway, then let agent finish.
        window
            .update(cx, |this, window, cx| {
                assert!(this.library_switch_committing());
                let input = this.summary_instructions.clone();
                input.update(cx, |i, cx| i.set_value("Post-commit draft", window, cx));
            })
            .unwrap();
        release_post_commit.store(true, Ordering::Release);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let restarting = window
                .update(cx, |this, _, _| {
                    this.library_switch == LibrarySwitch::Restarting(target.clone())
                })
                .unwrap();
            if restarting {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for Restarting state"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            restarts.get(),
            0,
            "must not restart over a draft started during commit/agent restart"
        );
        let rev_after_commit = Config::load(&data).unwrap().revision();
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );
        // Cancel cannot undo an already-committed switch.
        window
            .update(cx, |this, _, cx| {
                this.cancel_library_switch(cx);
                assert_eq!(
                    this.library_switch,
                    LibrarySwitch::Restarting(target.clone())
                );
            })
            .unwrap();

        // Resolving the draft triggers UI restart without rewriting config again.
        window
            .update(cx, |this, window, cx| {
                this.revert_instructions(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(restarts.get(), 1);
        assert_eq!(Config::load(&data).unwrap().revision(), rev_after_commit);

        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        agent_a.join().unwrap();
        if let Some(h) = agent_b_slot.lock().unwrap().take() {
            h.join().unwrap();
        }
    }

    #[gpui::test]
    fn library_switch_ui_cancel_stops_delayed_admission_without_committing(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use broscribe_ipc::Call;
        use broscribe_platform::fakes::FakeAgentInstanceProbe;
        use broscribe_platform::{AgentServiceStatus, Autostart};
        use broscribe_platform_native::ipc::Endpoint;
        use broscribe_platform_native::library_switch::test_support::spawn_fake_switch_agent_with_busy;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::Duration;

        struct RunningAutostart;
        impl Autostart for RunningAutostart {
            fn is_enabled(&self) -> Result<bool> {
                Ok(true)
            }
            fn set_enabled(&self, _: bool) -> Result<()> {
                Ok(())
            }
            fn agent_status(&self) -> Result<AgentServiceStatus> {
                Ok(AgentServiceStatus::Running)
            }
            fn start(&self) -> Result<()> {
                Ok(())
            }
        }
        struct AliveFlag {
            pid: u32,
            alive: Arc<AtomicBool>,
        }
        impl broscribe_platform::ProcessProbe for AliveFlag {
            fn current_pid(&self) -> u32 {
                1
            }
            fn is_alive(&self, pid: u32) -> bool {
                pid == self.pid && self.alive.load(Ordering::Acquire)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        let data = state.read_with(visual, |s, _| s.paths().data_dir.clone());
        let old_lib = state.read_with(visual, |s, _| s.library().root().to_path_buf());
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let busy = Arc::new(AtomicUsize::new(usize::MAX));
        let agent = spawn_fake_switch_agent_with_busy(
            data.clone(),
            old_lib.clone(),
            55_001,
            Arc::clone(&busy),
            Arc::clone(&calls),
            Arc::clone(&alive),
        );
        let deps_factory: LibrarySwitchDepsFactory = Arc::new({
            let alive = Arc::clone(&alive);
            move || OwnedSwitchDeps {
                autostart: Box::new(RunningAutostart),
                agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                process: Box::new(AliveFlag {
                    pid: 55_001,
                    alive: Arc::clone(&alive),
                }),
                timeout: Duration::from_secs(15),
            }
        });
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = visual.update(|_, cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Storage, window, cx);
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            });
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            visual.run_until_parked();
            if calls
                .lock()
                .unwrap()
                .iter()
                .any(|m| m == "library.switch_acquire")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for admission wait"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Click the real inline Cancel button rendered beside the Switching status line.
        draw_twice(visual);
        crate::test_support::click_id(visual, "settings-library-switch-cancel");
        busy.store(0, Ordering::SeqCst);

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            visual.run_until_parked();
            let idle = view.read_with(visual, |this, _| this.library_switch == LibrarySwitch::Idle);
            if idle {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for UI cancel to finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(restarts.get(), 0);
        assert_eq!(Config::load(&data).unwrap().library, Some(old_lib));
        assert!(!calls.lock().unwrap().iter().any(|m| m == "daemon.stop"));
        view.read_with(visual, |this, _| {
            assert_eq!(
                this.setting_notices.get("library"),
                Some(&SettingNotice::Done(Key::SettingsLibraryCanceled))
            );
        });

        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        agent.join().unwrap();
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn library_switch_dir_sync_failure_reports_partial_outcome_without_restarting(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old_lib = state.read_with(cx, |s, _| s.library().root().to_path_buf());
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        let deps_factory: LibrarySwitchDepsFactory = Arc::new(|| {
            broscribe_core::fsutil::fail_next_dir_sync_for(Some(
                broscribe_core::config::CONFIG_FILE,
            ));
            OwnedSwitchDeps {
                autostart: Box::new(broscribe_platform::fakes::FakeAutostart::default()),
                agent_instance: Box::new(
                    broscribe_platform::fakes::FakeAgentInstanceProbe::default(),
                ),
                process: Box::new(broscribe_platform::fakes::FakeProcessProbe::new(1)),
                timeout: Duration::from_secs(15),
            }
        });
        window
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            })
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let done = window
                .update(cx, |this, _, _| {
                    this.library_switch == LibrarySwitch::Idle
                        && this.setting_notices.contains_key("library")
                })
                .unwrap();
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for sync_dir partial failure"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(restarts.get(), 0);
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );
        window
            .update(cx, |this, _, _| {
                let text = this.setting_notices["library"].text_in(Locale::EnUs);
                assert!(text.contains("The new library was saved"), "{text}");
                assert!(text.contains("Restart BroScribe Agent"), "{text}");
                assert!(!text.contains("Couldn't open that folder"), "{text}");
            })
            .unwrap();
    }

    #[gpui::test]
    fn library_switch_ignores_own_install_hold_and_waits_for_external_install_hold(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use broscribe_ipc::Call;
        use broscribe_platform::fakes::FakeAgentInstanceProbe;
        use broscribe_platform::{AgentServiceStatus, Autostart};
        use broscribe_platform_native::ipc::Endpoint;
        use broscribe_platform_native::library_switch::test_support::{
            FakeSwitchAgentControls, spawn_fake_switch_agent, spawn_fake_switch_agent_controlled,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::Duration;

        struct ScriptedAutostart(Arc<dyn Fn() -> Result<()> + Send + Sync>);
        impl Autostart for ScriptedAutostart {
            fn is_enabled(&self) -> Result<bool> {
                Ok(true)
            }
            fn set_enabled(&self, _: bool) -> Result<()> {
                Ok(())
            }
            fn agent_status(&self) -> Result<AgentServiceStatus> {
                Ok(AgentServiceStatus::Running)
            }
            fn start(&self) -> Result<()> {
                (self.0)()
            }
        }
        struct AliveFlag {
            pid: u32,
            alive: Arc<AtomicBool>,
        }
        impl broscribe_platform::ProcessProbe for AliveFlag {
            fn current_pid(&self) -> u32 {
                1
            }
            fn is_alive(&self, pid: u32) -> bool {
                pid == self.pid && self.alive.load(Ordering::Acquire)
            }
        }

        // Part 1: Real daemon publishes `install: Some(InstallHold { fence: 1, durable: false })`
        // for our own LibrarySwitchAcquire lease before replying. Settings must NOT withdraw
        // its own switch: assert exactly 1 acquire, 1 commit, and 1 restart.
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let transport =
            crate::test_support::FakeTransport::with_handler(|_| Ok(serde_json::json!({})));
        let daemon = cx.update(|cx| crate::daemon::DaemonClient::detached(transport, cx));
        state.update(cx, |s, cx| s.attach_daemon(daemon.clone(), cx));
        cx.run_until_parked();

        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old_lib = state.read_with(cx, |s, _| s.library().root().to_path_buf());
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive_a = Arc::new(AtomicBool::new(true));
        let acquired = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let agent_a = spawn_fake_switch_agent_controlled(
            data.clone(),
            old_lib.clone(),
            56_001,
            FakeSwitchAgentControls {
                hold_after_acquire: Some((Arc::clone(&acquired), Arc::clone(&release))),
                ..Default::default()
            },
            Arc::clone(&calls),
            Arc::clone(&alive_a),
        );
        let agent_b_slot: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let alive_b = Arc::new(AtomicBool::new(true));
        let deps_factory: LibrarySwitchDepsFactory = Arc::new({
            let data = data.clone();
            let calls = Arc::clone(&calls);
            let alive_a = Arc::clone(&alive_a);
            let alive_b = Arc::clone(&alive_b);
            let agent_b_slot = Arc::clone(&agent_b_slot);
            move || {
                let data = data.clone();
                let calls = Arc::clone(&calls);
                let alive_b = Arc::clone(&alive_b);
                let agent_b_slot = Arc::clone(&agent_b_slot);
                OwnedSwitchDeps {
                    autostart: Box::new(ScriptedAutostart(Arc::new(move || {
                        let saved = Config::load(&data)?.library.unwrap();
                        *agent_b_slot.lock().unwrap() = Some(spawn_fake_switch_agent(
                            data.clone(),
                            saved,
                            56_002,
                            false,
                            Arc::clone(&calls),
                            Arc::clone(&alive_b),
                        ));
                        Ok(())
                    }))),
                    agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                    process: Box::new(AliveFlag {
                        pid: 56_001,
                        alive: Arc::clone(&alive_a),
                    }),
                    timeout: Duration::from_secs(15),
                }
            }
        });
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        window
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            })
            .unwrap();

        wait_until_test(cx, "agent entered granted acquire hold", || {
            acquired.load(Ordering::Acquire)
        });
        let own_hold_state: broscribe_ipc::DaemonState =
            serde_json::from_value(serde_json::json!({
                "pid": 56_001,
                "version": "0.6.0",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": old_lib,
                "recording": null,
                "preview": { "state": "off" },
                "stopped": [],
                "saved": [],
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "index": { "state": "current" },
                "install": { "fence": 1, "durable": false },
                "journal_issues": [],
                "pending_notifications": []
            }))
            .unwrap();
        daemon.update(cx, |d, cx| {
            d.received(broscribe_ipc::Event::State(Box::new(own_hold_state)), cx);
        });
        cx.run_until_parked();
        release.store(true, Ordering::Release);

        wait_until_test(cx, "switch completes without self-withdrawal", || {
            restarts.get() == 1
        });
        let acquire_count = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.as_str() == "library.switch_acquire")
            .count();
        assert_eq!(
            acquire_count,
            1,
            "switch must acquire once without withdrawing its own lease: {:?}",
            calls.lock().unwrap()
        );
        assert_eq!(restarts.get(), 1);
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );
        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        agent_a.join().unwrap();
        if let Some(h) = agent_b_slot.lock().unwrap().take() {
            h.join().unwrap();
        }

        // Part 2: An external installer hold refuses/delays switch admission (RetryableBusy ->
        // Waiting) and completes cleanly once the external hold clears.
        let dir2 = tempfile::tempdir().unwrap();
        let (state2, window2) =
            settings_window(cx, dir2.path(), Arc::new(FakeMicCapture::new(16_000)));
        let transport2 =
            crate::test_support::FakeTransport::with_handler(|_| Ok(serde_json::json!({})));
        let daemon2 = cx.update(|cx| crate::daemon::DaemonClient::detached(transport2, cx));
        state2.update(cx, |s, cx| s.attach_daemon(daemon2.clone(), cx));
        cx.run_until_parked();
        let data2 = state2.read_with(cx, |s, _| s.paths().data_dir.clone());
        let old2 = state2.read_with(cx, |s, _| s.library().root().to_path_buf());
        Config::update(&data2, |c| {
            c.library = Some(old2.clone());
            Ok(())
        })
        .unwrap();
        let target2 = dir2.path().join("lib-b");
        std::fs::create_dir(&target2).unwrap();

        let calls2 = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive2_a = Arc::new(AtomicBool::new(true));
        let external_install = Arc::new(AtomicBool::new(true));
        let agent2_a = spawn_fake_switch_agent_controlled(
            data2.clone(),
            old2.clone(),
            56_101,
            FakeSwitchAgentControls {
                external_install: Arc::clone(&external_install),
                ..Default::default()
            },
            Arc::clone(&calls2),
            Arc::clone(&alive2_a),
        );
        let agent2_b_slot: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let alive2_b = Arc::new(AtomicBool::new(true));
        let attempt2 = Arc::new(AtomicUsize::new(0));
        let deps2: LibrarySwitchDepsFactory = Arc::new({
            let data2 = data2.clone();
            let calls2 = Arc::clone(&calls2);
            let alive2_a = Arc::clone(&alive2_a);
            let alive2_b = Arc::clone(&alive2_b);
            let agent2_b_slot = Arc::clone(&agent2_b_slot);
            let attempt2 = Arc::clone(&attempt2);
            move || {
                let n = attempt2.fetch_add(1, Ordering::SeqCst);
                let data2 = data2.clone();
                let calls2 = Arc::clone(&calls2);
                let alive2_b = Arc::clone(&alive2_b);
                let agent2_b_slot = Arc::clone(&agent2_b_slot);
                OwnedSwitchDeps {
                    autostart: Box::new(ScriptedAutostart(Arc::new(move || {
                        let saved = Config::load(&data2)?.library.unwrap();
                        *agent2_b_slot.lock().unwrap() = Some(spawn_fake_switch_agent(
                            data2.clone(),
                            saved,
                            56_102,
                            false,
                            Arc::clone(&calls2),
                            Arc::clone(&alive2_b),
                        ));
                        Ok(())
                    }))),
                    agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                    process: Box::new(AliveFlag {
                        pid: 56_101,
                        alive: Arc::clone(&alive2_a),
                    }),
                    timeout: if n == 0 {
                        Duration::from_millis(900)
                    } else {
                        Duration::from_secs(15)
                    },
                }
            }
        });
        let restarts2 = std::rc::Rc::new(Cell::new(0));
        let seen2 = restarts2.clone();
        let _watch2 = cx.update(|cx| cx.on_app_restart(move |_| seen2.set(seen2.get() + 1)));

        window2
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(deps2);
                this.select_library(target2.clone(), cx);
            })
            .unwrap();
        wait_until_cx(cx, "external install delays into Waiting", |cx| {
            window2
                .update(cx, |this, _, _| {
                    attempt2.load(Ordering::SeqCst) >= 1
                        && this.library_switch == LibrarySwitch::Waiting(target2.clone())
                        && this.library_switch_retry_waiting
                })
                .unwrap()
        });
        assert_eq!(restarts2.get(), 0);
        assert_eq!(Config::load(&data2).unwrap().library, Some(old2));

        external_install.store(false, Ordering::Release);
        daemon2.update(cx, |_, cx| cx.notify());
        wait_until_test(cx, "switch completes after external install clears", || {
            restarts2.get() == 1
        });
        assert_eq!(
            Config::load(&data2).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target2.canonicalize().unwrap()
            ))
        );
        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data2),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        agent2_a.join().unwrap();
        if let Some(h) = agent2_b_slot.lock().unwrap().take() {
            h.join().unwrap();
        }
    }

    #[gpui::test]
    fn library_switch_withdraws_on_unobserved_meeting_notes_draft_before_commit(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use broscribe_ipc::Call;
        use broscribe_platform::fakes::FakeAgentInstanceProbe;
        use broscribe_platform::{AgentServiceStatus, Autostart};
        use broscribe_platform_native::ipc::Endpoint;
        use broscribe_platform_native::library_switch::test_support::{
            FakeSwitchAgentControls, spawn_fake_switch_agent, spawn_fake_switch_agent_controlled,
        };
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        struct ScriptedAutostart(Arc<dyn Fn() -> Result<()> + Send + Sync>);
        impl Autostart for ScriptedAutostart {
            fn is_enabled(&self) -> Result<bool> {
                Ok(true)
            }
            fn set_enabled(&self, _: bool) -> Result<()> {
                Ok(())
            }
            fn agent_status(&self) -> Result<AgentServiceStatus> {
                Ok(AgentServiceStatus::Running)
            }
            fn start(&self) -> Result<()> {
                (self.0)()
            }
        }
        struct AliveFlag {
            pid: u32,
            alive: Arc<AtomicBool>,
        }
        impl broscribe_platform::ProcessProbe for AliveFlag {
            fn current_pid(&self) -> u32 {
                1
            }
            fn is_alive(&self, pid: u32) -> bool {
                pid == self.pid && self.alive.load(Ordering::Acquire)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let lib = state.read_with(cx, |s, _| s.library().clone());
        let old_lib = lib.root().to_path_buf();
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let meeting = broscribe_core::schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        let meeting_id = meeting.id.clone();
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let meeting_win = cx.add_window(|window, cx| {
            crate::views::meeting::MeetingView::new(state.clone(), meeting_id.clone(), window, cx)
        });
        wait_until_cx(cx, "meeting view loaded", |cx| {
            meeting_win
                .update(cx, |view, _, _| view.data().is_some())
                .unwrap()
        });

        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let alive_a = Arc::new(AtomicBool::new(true));
        let acquired = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let agent_a = spawn_fake_switch_agent_controlled(
            data.clone(),
            old_lib.clone(),
            57_001,
            FakeSwitchAgentControls {
                hold_after_acquire: Some((Arc::clone(&acquired), Arc::clone(&release))),
                ..Default::default()
            },
            Arc::clone(&calls),
            Arc::clone(&alive_a),
        );
        let agent_b_slot: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let alive_b = Arc::new(AtomicBool::new(true));
        let deps_factory: LibrarySwitchDepsFactory = Arc::new({
            let data = data.clone();
            let calls = Arc::clone(&calls);
            let alive_a = Arc::clone(&alive_a);
            let alive_b = Arc::clone(&alive_b);
            let agent_b_slot = Arc::clone(&agent_b_slot);
            move || {
                let data = data.clone();
                let calls = Arc::clone(&calls);
                let alive_b = Arc::clone(&alive_b);
                let agent_b_slot = Arc::clone(&agent_b_slot);
                OwnedSwitchDeps {
                    autostart: Box::new(ScriptedAutostart(Arc::new(move || {
                        let saved = Config::load(&data)?.library.unwrap();
                        *agent_b_slot.lock().unwrap() = Some(spawn_fake_switch_agent(
                            data.clone(),
                            saved,
                            57_002,
                            false,
                            Arc::clone(&calls),
                            Arc::clone(&alive_b),
                        ));
                        Ok(())
                    }))),
                    agent_instance: Box::new(FakeAgentInstanceProbe::default()),
                    process: Box::new(AliveFlag {
                        pid: 57_001,
                        alive: Arc::clone(&alive_a),
                    }),
                    timeout: Duration::from_secs(15),
                }
            }
        });
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        window
            .update(cx, |this, _, cx| {
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            })
            .unwrap();
        wait_until_test(cx, "worker paused pre-commit", || {
            acquired.load(Ordering::Acquire)
        });

        // Dirty Meeting Notes WITHOUT advancing the 100 ms watcher clock and
        // WITHOUT notifying SettingsView directly: the pre-commit handshake must withdraw.
        meeting_win
            .update(cx, |view, window, cx| {
                view.set_notes_for_test("Unsaved meeting notes", window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| crate::views::meeting::pending_notes(cx).is_some()));
        release.store(true, Ordering::Release);

        wait_until_cx(
            cx,
            "unobserved meeting notes draft withdraws before commit",
            |cx| {
                window
                    .update(cx, |this, _, _| {
                        this.library_switch == LibrarySwitch::Waiting(target.clone())
                    })
                    .unwrap()
            },
        );
        assert_eq!(restarts.get(), 0);
        assert_eq!(Config::load(&data).unwrap().library, Some(old_lib));
        assert!(!calls.lock().unwrap().iter().any(|m| m == "daemon.stop"));

        // Resolve the Meeting Notes draft and advance the 200 ms draft watcher:
        // switch resumes, commits, and restarts cleanly.
        meeting_win
            .update(cx, |view, window, cx| {
                view.set_notes_for_test("", window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(Duration::from_millis(250));
        wait_until_test(
            cx,
            "switch completes once meeting notes draft resolves",
            || restarts.get() == 1,
        );
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );
        if let Some(mut client) = broscribe_platform_native::ipc::Client::connect_daemon(
            &Endpoint::new(&data),
            Duration::from_secs(1),
        )
        .unwrap()
        {
            let _ = client.call(Call::Shutdown);
        }
        agent_a.join().unwrap();
        if let Some(h) = agent_b_slot.lock().unwrap().take() {
            h.join().unwrap();
        }
    }

    #[gpui::test]
    fn library_switch_foreground_reply_claims_commit_and_defers_late_notes_draft(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        use broscribe_core::config::CONFIG_LOCK_FILE;
        use broscribe_platform::fakes::{FakeAgentInstanceProbe, FakeAutostart, FakeProcessProbe};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        let data = state.read_with(visual, |s, _| s.paths().data_dir.clone());
        let lib = state.read_with(visual, |s, _| s.library().clone());
        let old_lib = lib.root().to_path_buf();
        Config::update(&data, |c| {
            c.library = Some(old_lib.clone());
            Ok(())
        })
        .unwrap();
        let meeting = broscribe_core::schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        let meeting_id = meeting.id.clone();
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let meeting_win = visual.add_window(|window, cx| {
            crate::views::meeting::MeetingView::new(state.clone(), meeting_id.clone(), window, cx)
        });
        wait_until_cx(visual, "meeting view loaded", |cx| {
            meeting_win
                .update(cx, |view, _, _| view.data().is_some())
                .unwrap()
        });

        let target = dir.path().join("lib-b");
        std::fs::create_dir(&target).unwrap();

        // Hold the config lock so the worker pauses immediately after GPUI's
        // foreground readiness reply and before `Config::update_tracked` writes.
        let config_lock = std::fs::OpenOptions::new()
            .write(true)
            .open(data.join(CONFIG_LOCK_FILE))
            .unwrap();
        config_lock.try_lock().unwrap();

        let deps_factory: LibrarySwitchDepsFactory = Arc::new(|| OwnedSwitchDeps {
            autostart: Box::new(FakeAutostart::default()),
            agent_instance: Box::new(FakeAgentInstanceProbe::default()),
            process: Box::new(FakeProcessProbe::new(1)),
            timeout: Duration::from_secs(15),
        });
        let restarts = std::rc::Rc::new(Cell::new(0));
        let seen = restarts.clone();
        let _watch = visual.update(|_, cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));

        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Storage, window, cx);
                this.library_switch_deps = Some(deps_factory);
                this.select_library(target.clone(), cx);
            });
        });

        // Wait until the foreground readiness reply has atomically claimed commit
        // while the config lock is STILL held (config.toml not yet rewritten).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            visual.run_until_parked();
            if view.read_with(visual, |this, _| this.library_switch_committing()) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for foreground readiness reply to claim commit"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(old_lib),
            "config lock must still hold the write while commit is already claimed"
        );
        view.read_with(visual, |this, _| {
            assert!(this.library_switch_committing());
            assert!(this.library_switch_blocks_leave());
        });
        // Cancel button is already hidden and status copy reflects committing phase.
        draw_twice(visual);
        assert!(
            crate::test_support::bounds_of(visual, "settings-library-switch-cancel").is_none(),
            "Cancel must disappear immediately once foreground turn claims commit"
        );
        visual.update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            let a11y = window.debug_a11y_tree_json().unwrap();
            assert!(
                a11y.contains("You can quit when it finishes."),
                "expected committing status copy once foreground turn claimed commit: {a11y}"
            );
        });
        view.update(visual, |this, cx| {
            this.cancel_library_switch(cx);
            assert!(this.library_switch_committing());
        });

        // Dirty Meeting Notes while commit is in flight, then release the config lock:
        // commit completes and restart defers in non-cancellable Restarting until draft clears.
        meeting_win
            .update(visual, |view, window, cx| {
                view.set_notes_for_test("Late draft during commit", window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        assert!(visual.update(|_, cx| crate::views::meeting::pending_notes(cx).is_some()));
        config_lock.unlock().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            visual.run_until_parked();
            if view.read_with(visual, |this, _| {
                this.library_switch == LibrarySwitch::Restarting(target.clone())
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for committed switch to defer restart in Restarting"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(restarts.get(), 0, "must not restart over late Notes draft");
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(broscribe_platform::plain_verbatim(
                &target.canonicalize().unwrap()
            ))
        );
        view.update(visual, |this, cx| {
            this.cancel_library_switch(cx);
            assert_eq!(
                this.library_switch,
                LibrarySwitch::Restarting(target.clone())
            );
        });

        // Clearing the Notes draft allows UI restart to proceed cleanly.
        meeting_win
            .update(visual, |view, window, cx| {
                view.set_notes_for_test("", window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        visual
            .background_executor
            .advance_clock(Duration::from_millis(250));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            visual.run_until_parked();
            if restarts.get() == 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for deferred restart after Notes draft cleared"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[gpui::test]
    fn setup_stays_open_across_main_navigation_and_closing_it_stops_its_capture(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let (state, window) = settings_window(cx, dir.path(), mic.clone());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let config = Config::update(&data, |config| {
            config.setup.defer_assistant = true;
            config.setup.completed_steps = vec!["languages".into(), "permissions".into()];
            Ok(())
        })
        .unwrap()
        .0;
        state.update(cx, |state, cx| state.set_config(config, cx));
        window
            .update(cx, |this, window, cx| {
                this.open_setup(window, cx);
                let setup = this.setup.clone().unwrap();
                this.open_setup(window, cx);
                assert_eq!(cx.windows().len(), 2);
                assert_eq!(this.setup.as_ref(), Some(&setup));
                assert_eq!(setup.read(cx).step(), crate::views::setup::Step::Models);
                setup.update(cx, |setup, cx| setup.start_native_capture_for_test(cx));
            })
            .unwrap();
        cx.run_until_parked();
        let saved = Config::load(&data).unwrap();
        assert!(!saved.setup.defer_assistant);
        assert_eq!(saved.setup.completed_steps, ["languages", "permissions"]);
        assert_eq!(mic.stopped.load(Ordering::SeqCst), 0);
        state.update(cx, |s, cx| s.navigate(Route::Meetings, cx));
        cx.run_until_parked();
        assert_eq!(mic.stopped.load(Ordering::SeqCst), 0);
        window
            .update(cx, |this, _, cx| {
                let setup = this.setup.clone().unwrap();
                setup.update(cx, |setup, cx| setup.close(cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert!(this.setup.is_none());
                assert_eq!(cx.windows().len(), 1);
            })
            .unwrap();
        assert_eq!(mic.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pull_progress_lines() {
        assert_eq!(
            parse_pull_line("silero-vad: 45% of 1.7 MiB", "silero-vad"),
            Some(45)
        );
        assert_eq!(
            parse_pull_line("silero-vad: 100% of 1.7 MiB", "silero-vad"),
            Some(100)
        );
        assert_eq!(parse_pull_line("other: 45% of 1 MiB", "silero-vad"), None);
        assert_eq!(parse_pull_line("silero-vad: verifying", "silero-vad"), None);
    }

    #[test]
    fn models_list_parsing_reads_profiles() {
        let v = serde_json::json!({"models":[{"id":"silero-vad","roles":["vad"],"license":"MIT",
            "license_verified":true,"bytes":2048,"state":"installed","active_for":["vad"]}]});
        let list = parse_models_list(&v);
        assert!(list.profiles.is_empty());
        assert_eq!(list.rows.len(), 1);
        assert!(list.rows[0].installed());
        let v = serde_json::json!({"models":[], "profiles":[
            {"id":"synthetic-a","description":"Model A","asr":"asr-a","languages":["en","pt"],"active":true},
            {"id":"synthetic-b","description":"Model B","asr":"asr-b","languages":["*"]},
            {"description":"no id"}
        ]});
        let profiles = parse_models_list(&v).profiles;
        assert_eq!(
            profiles,
            [
                ProfileChoice {
                    id: "synthetic-a".into(),
                    description: "Model A".into(),
                    asr: "asr-a".into(),
                    languages: vec!["en".into(), "pt".into()],
                    active: true,
                },
                ProfileChoice {
                    id: "synthetic-b".into(),
                    description: "Model B".into(),
                    asr: "asr-b".into(),
                    languages: vec!["*".into()],
                    active: false,
                },
            ]
        );
    }

    #[test]
    fn models_list_takes_the_profile_models_the_registry_resolved_and_never_guesses() {
        let list = parse_models_list(&serde_json::json!({"models": [],
            "profile_models": ["synthetic-vad", "synthetic-asr", "synthetic-live",
                               "synthetic-diar", "synthetic-emb"]}));
        assert_eq!(
            list.profile_models.unwrap(),
            [
                "synthetic-vad",
                "synthetic-asr",
                "synthetic-live",
                "synthetic-diar",
                "synthetic-emb"
            ]
        );
        let list = parse_models_list(&serde_json::json!({"models": [],
            "profile_models_error": "ASR model synthetic-asr declares no live_model"}));
        assert_eq!(
            list.profile_models.unwrap_err(),
            crate::model_catalog::ProfileModelsError::Unknown(
                "ASR model synthetic-asr declares no live_model".into()
            )
        );
        // Not reported at all: an error, never a list rebuilt from the config.
        let list = parse_models_list(&serde_json::json!({"models": []}));
        let error = required_profile_models(&list).unwrap_err();
        for locale in Locale::ALL {
            assert_eq!(
                error.text_in(locale),
                i18n::t_in(locale, Key::SetupStepsModelsUnreported)
            );
        }
    }

    #[test]
    fn language_tags() {
        let max_len = format!("en{}-abcde", "-abcdefg".repeat(7));
        let too_long = format!("en{}", "-abcdefgh".repeat(7));
        for ok in [
            "en",
            "pt-BR",
            "pt-PT",
            "zh-Hant-TW",
            "yue",
            max_len.as_str(),
        ] {
            assert!(valid_recording_language_tag(ok), "{ok}");
        }
        for bad in ["", "e", "english", "pt_BR", "pt-", "-BR", too_long.as_str()] {
            assert!(!valid_recording_language_tag(bad), "{bad}");
        }
    }

    #[test]
    fn config_edits_apply_to_the_fresh_file_and_preserve_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let mut c = Config::default();
        c.hotwords.push("Kubernetes".into());
        c.save(&data).unwrap();
        let read_before = Config::load(&data).unwrap();
        // Another writer (a terminal `setup`) changes a field meanwhile.
        edit_config(&data, |c| c.default_language = Some("pt-BR".into())).unwrap();
        let saved = edit_config(&data, |c| {
            c.retention = Retention::DeleteAfterDays { days: 7 };
        })
        .unwrap();
        assert_eq!(saved.hotwords, ["Kubernetes"]);
        assert_eq!(saved.default_language.as_deref(), Some("pt-BR"));
        assert!(saved.revision() > read_before.revision() + 1);
        assert_eq!(Config::load(&data).unwrap(), saved);
    }

    /// Settings › General › Appearance: System is the default; Dark and
    /// Light save to `[appearance] theme` and every window follows.
    #[gpui::test]
    fn appearance_saves_and_the_theme_follows(cx: &mut TestAppContext) {
        use gpui::component::ThemeMode;
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        state.read_with(cx, |s, _| {
            assert_eq!(s.config().appearance.theme, ThemeChoice::System)
        });
        cx.update(|cx| crate::ui::follow_reading_size(&state, cx));
        for (choice, mode) in [
            (ThemeChoice::Dark, ThemeMode::Dark),
            (ThemeChoice::Light, ThemeMode::Light),
        ] {
            window
                .update(cx, |this, _, cx| this.set_theme_choice(choice, cx))
                .unwrap();
            cx.run_until_parked();
            assert_eq!(Config::load(&data).unwrap().appearance.theme, choice);
            cx.update(|cx| {
                assert_eq!(crate::ui::theme::theme_choice(cx), choice);
                assert_eq!(cx.theme().mode, mode, "{choice:?}");
            });
        }
        window
            .update(cx, |this, _, cx| {
                this.set_theme_choice(ThemeChoice::System, cx)
            })
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(crate::ui::theme::theme_choice(cx), ThemeChoice::System);
            assert_eq!(cx.theme().mode, ThemeMode::from(cx.window_appearance()));
        });
        // The three choices are named radios under one Appearance group.
        cx.update_window(window.into(), |_, window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for name in ["System", "Light", "Dark"] {
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "RadioButton" && node.name == name),
                    "{name}"
                );
            }
        })
        .unwrap();
    }

    #[gpui::test]
    fn reading_size_saves_and_untouched_fields_follow_newer_saves(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, window) =
            settings_window(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)));
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        window
            .update(cx, |this, window, cx| {
                // A language draft is being typed; retention days are untouched.
                this.language
                    .update(cx, |input, cx| input.set_value("pt-PT", window, cx));
                this.set_reading_size(ReadingSize::Larger, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            Config::load(&data).unwrap().appearance.reading_size,
            ReadingSize::Larger
        );
        state.read_with(cx, |s, _| {
            assert_eq!(s.config().appearance.reading_size, ReadingSize::Larger)
        });
        // A terminal saves other values as a newer revision.
        let saved = edit_config(&data, |c| {
            c.default_language = Some("en".into());
            c.retention = Retention::DeleteAfterDays { days: 9 };
        })
        .unwrap();
        state.update(cx, |s, cx| s.set_config(saved, cx));
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                assert_eq!(this.language.read(cx).value().to_string(), "pt-PT");
                assert_eq!(this.retention_days.read(cx).value().to_string(), "9");
            })
            .unwrap();
        let config = Config::load(&data).unwrap();
        assert_eq!(config.appearance.reading_size, ReadingSize::Larger);
        assert_eq!(config.default_language.as_deref(), Some("en"));
    }

    #[gpui::test]
    fn cancelling_a_download_closes_stdin_and_shows_the_cli_answer(cx: &mut TestAppContext) {
        use crate::test_support::{ps_str, write_cli};
        let dir = tempfile::tempdir().unwrap();
        let cancelled = r#"{"error":{"code":"cancelled","message":"the pull was cancelled"}}"#;
        let cli = write_cli(
            &dir.path().join("synthetic-cli"),
            "case \"$*\" in\n\
             *'models pull synthetic-model --pause-on-stdin-eof'*)\n\
             cat >/dev/null\n\
             echo '{\"error\":{\"code\":\"cancelled\",\"message\":\"the pull was cancelled\"}}'\n\
             exit 1;;\n\
             *) echo '{}';;\nesac\n",
            &format!(
                "if($all -clike '*models pull synthetic-model --pause-on-stdin-eof*')\
                 {{fx_drain_stdin;fx_echo {};exit 1}}else{{fx_echo '{{}}'}}",
                ps_str(cancelled)
            ),
        );
        let (_state, window) =
            settings_window_with(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)), cli);
        window
            .update(cx, |this, _, cx| {
                this.pull("synthetic-model".into(), cx);
                this.cancel_pull("synthetic-model", cx);
                assert_eq!(
                    this.state
                        .read(cx)
                        .model_catalog()
                        .read(cx)
                        .pulls()
                        .get("synthetic-model"),
                    Some(&PullState::Cancelling)
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                let catalog = this.state.read(cx).model_catalog().read(cx);
                assert_eq!(
                    catalog.pulls().get("synthetic-model"),
                    Some(&PullState::Cancelled)
                );
                assert!(catalog.pull_cancels_empty_for_tests());
            })
            .unwrap();
    }

    /// A synthetic `broscribe` that runs `sh` (Unix) or the PowerShell
    /// fixture body `ps` (Windows) for any command, through a runner on a
    /// synthetic library folder.
    fn pull_cli(dir: &Path, sh: &str, ps: &str) -> CliRunner {
        let cli =
            crate::test_support::write_cli(&dir.join("synthetic-pull-cli"), &format!("{sh}\n"), ps);
        crate::test_support::runner(cli, dir.join("lib"))
    }

    /// `{"installed":"synthetic-model"}` for a PowerShell fixture body.
    fn installed_ps() -> String {
        crate::test_support::ps_str(r#"{"installed":"synthetic-model"}"#)
    }

    #[gpui::test]
    async fn a_progress_flood_while_the_ui_is_busy_holds_only_the_newest_percent(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = crate::test_support::fake_runner(dir.path().join("lib"), |_, on_stderr| {
            for i in 0..5000 {
                let line = format!("synthetic-model: {}% of 1 MB", i % 100);
                on_stderr(line.as_bytes());
            }
            on_stderr(b"synthetic-model: 100% of 1 MB");
            Ok(serde_json::json!({"installed": "synthetic-model"}))
        });
        let (task, mut progress, _cancel) =
            spawn_pull(cli, "synthetic-model".into(), None, &cx.executor());
        // The UI reads no progress until the pull has ended.
        let result = task.await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(progress.next().await, Some(100));
        assert_eq!(progress.next().await, None, "nothing else was queued");
    }

    #[gpui::test]
    async fn malformed_and_over_long_stderr_never_stops_the_pull_or_its_progress(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        // Invalid UTF-8, one line far past the limit, then more stderr than
        // a pipe holds, then progress and the answer.
        let cli = pull_cli(
            dir.path(),
            r#"printf '\377\376 synthetic\n' >&2
head -c 200000 /dev/zero | tr '\0' 'y' >&2
printf '\n' >&2
head -c 300000 /dev/zero | tr '\0' 'z' | fold -w 100 >&2
printf '\n' >&2
echo 'synthetic-model: 42% of 1 MB' >&2
echo '{"installed":"synthetic-model"}'"#,
            &format!(
                "fx_ebytes 255,254;fx_eprint (' synthetic'+[char]10);\
                 fx_eprint ('y'*200000);fx_eprint ([string][char]10);\
                 fx_eprint ((@('z'*100)*3000) -join [string][char]10);fx_eprint ([string][char]10);\
                 fx_eecho 'synthetic-model: 42% of 1 MB';fx_echo {}",
                installed_ps()
            ),
        );
        let (task, mut progress, _cancel) =
            spawn_pull(cli, "synthetic-model".into(), None, &cx.executor());
        let result = task.await;
        assert_eq!(result.unwrap()["installed"], "synthetic-model");
        assert_eq!(progress.next().await, Some(42));
        assert_eq!(progress.next().await, None);
    }

    #[gpui::test]
    async fn stdout_filling_its_pipe_before_stderr_closes_is_read_at_once(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        // More stdout than a pipe holds while stderr is still open: read
        // one after the other, neither would ever end.
        let mut cli = pull_cli(
            dir.path(),
            r#"head -c 300000 /dev/zero | tr '\0' 'x'
echo 'synthetic-model: 50% of 1 MB' >&2"#,
            "fx_print ('x'*300000);fx_eecho 'synthetic-model: 50% of 1 MB'",
        );
        cli.set_output_limit(1024);
        let (task, mut progress, _cancel) =
            spawn_pull(cli, "synthetic-model".into(), None, &cx.executor());
        let error = task.await.unwrap_err();
        assert_eq!(error.code, "output_too_large");
        assert_eq!(progress.next().await, Some(50));
    }

    /// Cancel closes stdin while the pull runs; the result is the CLI's own
    /// answer, whichever it gives: `cancelled`, or an install it had
    /// already committed (never relabelled cancelled).
    #[test]
    fn a_running_pull_ends_with_the_clis_own_answer_to_its_cancellation() {
        let refusal = r#"{"error":{"code":"cancelled","message":"the pull was cancelled"}}"#;
        for (answer, answer_ps, cancelled) in [
            (
                format!("echo '{refusal}'; exit 1"),
                format!("fx_echo {};exit 1", crate::test_support::ps_str(refusal)),
                true,
            ),
            (
                r#"echo '{"installed":"synthetic-model"}'"#.to_owned(),
                format!("fx_echo {}", installed_ps()),
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cli = pull_cli(
                dir.path(),
                &format!("echo 'synthetic-model: 10% of 1 MB' >&2\ncat >/dev/null\n{answer}"),
                &format!("fx_eecho 'synthetic-model: 10% of 1 MB';fx_drain_stdin;{answer_ps}"),
            );
            let mut progress = PullProgress::new();
            let slot = Arc::clone(&progress.shared);
            let cancel = PullCancel::default();
            let run = std::thread::spawn({
                let cancel = cancel.clone();
                move || {
                    let result = run_pull(&cli, "synthetic-model", None, &cancel, &slot);
                    slot.close();
                    result
                }
            });
            // The child runs and reported progress; only stdin closing ends it.
            assert_eq!(futures::executor::block_on(progress.next()), Some(10));
            cancel.cancel();
            let result = run.join().unwrap();
            let state = PullState::finished(Some("synthetic-model"), &result);
            if cancelled {
                assert_eq!(state, PullState::Cancelled, "{result:?}");
            } else {
                assert_eq!(state, PullState::Done, "{result:?}");
            }
        }
    }

    pub(super) fn open_settings_for_close_tests(
        dir: &Path,
        cx: &mut TestAppContext,
    ) -> (gpui::AnyWindowHandle, Entity<SettingsView>) {
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(dir),
                    Config::default(),
                    Library::open(dir.join("lib")).unwrap(),
                    dir.join("no-cli"),
                ),
                cx,
            )
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let opened = cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::menu::install_app_menu(Some(&state), |_, _| {}, cx);
            crate::ui::settings_window::show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx)
                .unwrap();
            let handle = cx.windows()[0];
            let settings = handle
                .update(cx, |root, window, cx| {
                    window.activate_window();
                    root.downcast::<gpui::component::Root>()
                        .unwrap()
                        .read(cx)
                        .view()
                        .clone()
                        .downcast::<crate::ui::MainWindow>()
                        .unwrap()
                        .read(cx)
                        .settings_entity()
                        .unwrap()
                })
                .unwrap();
            (handle, settings)
        });
        cx.run_until_parked();
        opened
    }

    #[gpui::test]
    fn r21_settings_close_guards_unsaved_summary_instructions(cx: &mut TestAppContext) {
        assert_settings_close_guard(cx, false);
    }

    #[gpui::test]
    fn r22_linux_settings_close_paths(cx: &mut TestAppContext) {
        use broscribe_platform::HostPlatform;
        cx.set_platform_info(gpui::PlatformInfo {
            os: gpui::OperatingSystem::Linux,
            target: gpui::PlatformTarget::Native,
        });
        cx.update(|cx| cx.bind_keys(crate::ui::keymap::key_bindings_for(HostPlatform::Linux, cx)));
        assert_settings_close_guard(cx, true);
    }

    fn assert_settings_close_guard(cx: &mut TestAppContext, linux: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (handle, settings) = open_settings_for_close_tests(dir.path(), cx);
        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        visual.update(|window, cx| {
            settings.update(cx, |this, cx| {
                this.summary_instructions.update(cx, |input, cx| {
                    input.set_value("Unsaved synthetic instructions".to_owned(), window, cx);
                });
            });
        });
        let close_key = if linux {
            visual.update(|window, cx| {
                let main = window
                    .root::<gpui::component::Root>()
                    .flatten()
                    .unwrap()
                    .read(cx)
                    .view()
                    .clone()
                    .downcast::<crate::ui::MainWindow>()
                    .unwrap();
                main.update(cx, |main, cx| {
                    main.set_host_for_test(broscribe_platform::HostPlatform::Linux, cx);
                });
                settings.read(cx).pane_focus().clone().focus(window, cx);
                let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            });
            visual.simulate_keystrokes("f10");
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(!tree.assert_menu("Main menu").is_empty());
            });
            visual.simulate_keystrokes("escape");
            visual.simulate_keystrokes("ctrl-w");
            "ctrl-w"
        } else {
            cx.update(crate::menu::select_file_close);
            "secondary-w"
        };
        assert!(
            cx.windows().contains(&handle),
            "Settings must ask before closing"
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
        });
        visual.simulate_keystrokes(close_key);
        visual.update(|window, cx| {
            use gpui::component::WindowExt as _;
            assert!(!window.has_active_dialog(cx));
            assert!(settings.read(cx).instructions_dirty(cx));
        });
        if linux {
            assert!(!visual.simulate_close(), "the window close must ask first");
        } else {
            cx.update(crate::menu::select_file_close);
        }
        let discard = visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.label() == Some("Don't save"))
                .expect("discard button")
                .bounds()
                .center()
        });
        visual.simulate_click(discard, gpui::Modifiers::none());
        assert!(!cx.windows().contains(&handle));
    }

    #[gpui::test]
    fn r27_settings_repair_counts_and_lists_current_removals(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};
        use maintenance::{RepairScope, Request};
        let dir = tempfile::tempdir().unwrap();
        let repair_reply: Value = serde_json::json!({
            "status": "partly_done",
            "scopes": {"deletions": {"status": "partly_done", "finished": 0, "pending": 1, "meeting_ids": ["m-000001"]}}
        });
        let retry = "cleanup retry recording:m-000001";
        let pending_path = FakePaths::new(dir.path())
            .default_library_dir()
            .join(cleanup::PENDING_FILE);
        let log = dir.path().join("args.log");
        let cli = {
            let log = log.clone();
            let pending_path = pending_path.clone();
            TestCli::fake(move |req, _| {
                let full = req.full_joined();
                crate::test_support::append_log_line(&log, &full);
                if full.contains(retry) {
                    let _ = std::fs::remove_file(&pending_path);
                    Ok(serde_json::json!({"state": "deleted"}))
                } else {
                    Ok(repair_reply.clone())
                }
            })
        };
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        visual.update(|window, cx| {
            let lib = state.read(cx).library().clone();
            lib.write(|tx| {
                cleanup::put_pending(
                    tx,
                    &PendingEntry {
                        target: Target::Recording(broscribe_core::MeetingId::parse("m-000001")?),
                        title: Some("Synthetic sync".into()),
                        items: vec![PendingItem {
                            path: lib.root().join("audio.wav"),
                            reason: Doubt::InUse,
                        }],
                        advice: cleanup::ADVICE.into(),
                        at: broscribe_core::schema::now(),
                        profile: None,
                        origin_profile: None,
                        dismissed_at: None,
                        identity: Default::default(),
                        capture_files: None,
                        delete_now: false,
                        untouched: true,
                        preview_only: false,
                    },
                )
            })
            .unwrap();
            state.update(cx, AppState::refresh_all);
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::About, window, cx);
                view.run_maintenance(Request::Repair(vec![RepairScope::Deletions]), cx);
            });
        });
        visual.run_until_parked();
        let spoken = spoken_now(visual);
        assert!(
            spoken
                .iter()
                .any(|(_, _, words)| words.contains("Pending removals · 1"))
                && !spoken
                    .iter()
                    .any(|(_, _, words)| words.contains("Still pending ·")),
            "{spoken:?}"
        );
        assert!(
            spoken
                .iter()
                .any(|(_, _, words)| words.contains("Synthetic sync")),
            "{spoken:?}"
        );
        visual
            .executor()
            .advance_clock(std::time::Duration::from_secs(3));
        let waiting_has_clock = visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            !tree.all("pending-elapsed").is_empty()
        });
        let previous_list = std::fs::read(&pending_path).unwrap();
        std::fs::write(&pending_path, "synthetic unreadable list").unwrap();
        visual.update(|_, cx| state.update(cx, |state, cx| state.refresh_activity(cx)));
        visual.run_until_parked();
        let unreadable = spoken_now(visual);
        std::fs::write(&pending_path, previous_list).unwrap();
        visual.update(|window, cx| {
            view.read(cx).page_scroll.scroll_to_top_of_item(4);
            window.refresh();
        });
        crate::ui::kit::dialog_gate::click(visual, "settings-cleanup-refresh", Role::Button);
        visual.run_until_parked();

        assert_eq!(
            (
                waiting_has_clock,
                unreadable.iter().any(|(_, _, words)| {
                    words.contains("move the damaged file aside")
                        && words.contains("requests it contains")
                }),
                unreadable
                    .iter()
                    .any(|(_, _, words)| words.contains("Pending removals · Unknown")),
            ),
            (false, true, true),
            "{unreadable:?}",
        );
        let no_pending = |visual: &mut gpui::VisualTestContext| {
            let spoken = spoken_now(visual);
            assert!(
                !spoken.iter().any(|(id, _, words)| {
                    id == "settings-cleanup-item-0"
                        || words.contains("Pending removals ·")
                        || words.contains("Still pending ·")
                }),
                "{spoken:?}"
            );
        };
        let (id, original, mut entry) = visual.update(|_, cx| {
            let app = state.read(cx);
            let lib = app.library().clone();
            let row = app.activity().read(cx).pending_removals().next().unwrap();
            let id = row.id.clone();
            let original = row.actions[0].clone();
            let entry = cleanup::pending_entries(lib.root()).unwrap().remove(0);
            lib.write(|tx| cleanup::dismiss(tx, &entry)).unwrap();
            state.update(cx, |state, cx| state.refresh_activity(cx));
            (id, original, entry)
        });
        visual.run_until_parked();
        no_pending(visual);

        entry.at += std::time::Duration::from_secs(2);
        let replacement = visual.update(|_, cx| {
            let replacement = state
                .read(cx)
                .library()
                .write(|tx| cleanup::put_pending(tx, &entry))
                .unwrap();
            state.update(cx, |state, cx| state.refresh_activity(cx));
            replacement
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.retry_pending_removal(&id, &original, None, window, cx)
            });
        });
        visual.run_until_parked();
        assert!(!cli_log(dir.path()).contains(retry));
        visual.update(|window, cx| {
            view.read(cx).page_scroll.scroll_to_top_of_item(4);
            window.refresh();
        });
        crate::ui::kit::dialog_gate::click(visual, "settings-cleanup-retry-0", Role::Button);
        visual.run_until_parked();
        assert!(cli_log(dir.path()).contains(&format!(
            "{retry} --expect-entry {}",
            replacement.retry_token()
        )));
        no_pending(visual);
    }

    #[gpui::test]
    fn r31_settings_retry_opens_recording_confirmation_after_an_existing_dialog(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::cleanup::{self, Target};

        let dir = tempfile::tempdir().unwrap();
        let id = broscribe_core::MeetingId::parse("m-000001").unwrap();
        let target = Target::Recording(id.clone());
        let reply = serde_json::json!({
            "target": target.key(),
            "state": "confirm_recording",
            "recording_preview": {
                "verdict": "delete", "reason": "override", "recording_fence": "synthetic",
                "meeting_started_at": broscribe_core::schema::now(),
            },
        });
        let cli = TestCli::fake(move |_, _| Ok(reply.clone()));
        let mut config = Config::default();
        config.setup.defer_assistant = true;
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), config, cli);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        visual.update(|window, cx| {
            let app = state.read(cx);
            let lib = app.library();
            let entries = serde_json::json!([{
                "target": target,
                "items": [{"path": lib.root().join("synthetic"), "reason": "unreadable"}],
                "advice": cleanup::ADVICE, "at": broscribe_core::schema::now(),
                "profile": broscribe_core::lifecycle::journal_root(&app.paths().data_dir.canonicalize().unwrap()),
                "untouched": true, "preview_only": true,
            }]);
            std::fs::write(lib.root().join(cleanup::PENDING_FILE), entries.to_string()).unwrap();
            state.update(cx, |state, cx| state.refresh_activity(cx));
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::About, window, cx)
            });
        });
        visual.run_until_parked();
        let main = Rc::new(RefCell::new(None));
        let reopened = main.clone();
        let _shell_subscription = visual.update(|_, cx| {
            cx.subscribe(&state, move |state, event: &crate::state::AppEvent, cx| {
                if matches!(event, crate::state::AppEvent::OpenMainWindow) {
                    let deps = SetupDeps {
                        mic: Arc::new(FakeMicCapture::new(16_000)),
                        system: Arc::new(FakeSystemInfo::default()),
                    };
                    crate::ui::show_main_window(&mut reopened.borrow_mut(), &state, &deps, cx);
                }
            })
        });
        for attempt in 1..=2 {
            if attempt == 2 {
                let window = main.borrow().expect("main window already open");
                let mut main_window = gpui::VisualTestContext::from_window(window.into(), visual);
                main_window.update(|window, cx| {
                    window.open_alert_dialog(cx, |dialog, _, _| {
                        dialog.title(crate::ui::heading("r31-existing-dialog", "Existing dialog"))
                    });
                });
            }
            visual.update(|window, cx| {
                view.read(cx).page_scroll.scroll_to_top_of_item(4);
                window.refresh();
            });
            crate::ui::kit::dialog_gate::click(visual, "settings-cleanup-retry-0", Role::Button);
            visual.run_until_parked();
            let window = main.borrow().expect("main window opened");
            let mut main_window = gpui::VisualTestContext::from_window(window.into(), visual);
            if attempt == 2 {
                main_window.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    tree.find("r31-existing-dialog");
                    assert!(tree.all("delete-recording-confirm").is_empty());
                    window.close_dialog(cx);
                });
            }
            crate::ui::kit::dialog_gate::draw(&mut main_window);
            main_window.run_until_parked();
            main_window.update(|window, cx| {
                assert_eq!(state.read(cx).route(), &Route::meeting(id.clone()));
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(window.has_active_dialog(cx), "retry attempt {attempt}");
                assert_eq!(
                    tree.read(tree.find("delete-recording-confirm")).1,
                    "Delete recording"
                );
            });
            crate::ui::kit::dialog_gate::click(
                &mut main_window,
                "delete-recording-cancel",
                Role::Button,
            );
        }
    }

    #[gpui::test]
    fn r47_settings_confirms_keep_exemption_without_deletions(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let reply = dry_run_reply(deletes(0, 0), 0).replace(
            "\"recordings\":0",
            "\"recordings\":0,\"recordings_left_in_place\":1",
        );
        let cli = retention_cli(dir.path(), &reply, false);
        let (state, view, visual) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data = state.read_with(visual, |s, _| s.paths().data_dir.clone());
        choose(visual, &view, PROCESSED, RetentionTrigger::Immediate);
        visual.run_until_parked();
        assert_eq!(saved_retention(&data), Retention::KeepForever);
        assert!(has_dialog(visual));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let (_, words) = tree.read(tree.find("retention-confirm-kept"));
        assert!(
            words.contains("1 recording") && words.contains("Stop keeping"),
            "{words}"
        );
    }

    #[gpui::test]
    fn r54_storage_retention_keeps_failure_paths_in_copy_details(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::json!({
            "recordings": 1, "recordings_left_in_place": 1,
            "interruption": {"reason": {"failed": {"code": "io", "message": "Permission denied: /synthetic/private/meeting.json"}}, "untouched_targets": ["recording:m-000003"]}, "enrollment_files_removed": 0, "leftovers_removed": 0,
            "due_dates_updated": 0, "kept_for_live_jobs": 0, "unreadable": 0,
            "deleted": [
                {"title": "Synthetic observatory planning and volunteer rehearsal",
                 "recording_outcome": "left_in_place",
                 "left_in_place": [{"path": "/synthetic/workshop-recording.m4a", "reason": "changed"}]},
                {"title": "Synthetic community workshop and accessibility briefing",
                 "recording_outcome": "removed",
                 "left_in_place": [{"path": "/synthetic/community-recording.m4a", "reason": "shared"}]}
            ]
        });
        let cli = TestCli::fake(move |_, _| Ok(report.clone()));
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        kit::resize(visual, 1440., 900.);
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::Storage, window, cx);
            let policy = view.state.read(cx).config().retention;
            view.run_maintenance(maintenance::Request::Retention(policy), cx);
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            let view = view.read(cx);
            let feed = view.state.read(cx).activity().read(cx);
            assert!(feed.items().iter().any(|item| {
                item.state == broscribe_core::activity::ActivityState::DoneWithProblems
                    && item.progress.words.contains("couldn’t finish the pass")
                    && !item.progress.words.contains("/synthetic/private")
                    && item.progress.words.contains("Recordings deleted · 1")
                    && item
                        .progress
                        .words
                        .contains("1 recording was left untouched.")
            }));
        });
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            kit::use_text_size(visual, size);
            visual.update(|window, cx| {
                let scroll = view.read(cx).page_scroll.clone();
                scroll.set_offset(gpui::point(gpui::Pixels::ZERO, -scroll.max_offset().y));
                window.refresh();
            });
            draw_twice(visual);
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(
                tree.nodes
                    .iter()
                    .all(|node| !node.name.contains("/synthetic/private"))
            );
            assert!(tree.nodes.iter().any(|node| {
                node.name.contains("Synthetic observatory") && node.name.contains("Stop keeping")
            }));
            let card = visual.debug_bounds("settings-retention-card").unwrap();
            let result = visual
                .debug_bounds("settings-retention-apply-feedback-0")
                .unwrap();
            assert!(
                result.right() < card.right(),
                "{size:?}: {result:?} exceeds {card:?}"
            );
            let rem = visual.update(|window, _| window.rem_size());
            assert!(result.size.height >= rem * 5., "{size:?}: {result:?}");
            let copy = settings_button_bounds(visual, "settings-retention-copy").center();
            let pane = visual.debug_bounds("settings-page-content").unwrap();
            let result_box = visual.debug_bounds("settings-retention-result").unwrap();
            assert!(
                pane.top() <= result_box.top()
                    && result_box.bottom() < copy.y
                    && copy.y < pane.bottom()
            );
        }
        click_button(visual, "settings-retention-copy");
        visual.update(|_, cx| {
            assert!(
                cx.read_from_clipboard()
                    .unwrap()
                    .text()
                    .unwrap()
                    .contains("/synthetic/private/meeting.json")
            );
            let view = view.read(cx);
            let feed = view.state.read(cx).activity().read(cx);
            let row = feed
                .items()
                .iter()
                .find(|row| row.id.starts_with("settings-retention-apply"))
                .unwrap();
            assert!(
                feed.cleanup_details(&row.id)
                    .unwrap()
                    .contains("/synthetic/private/meeting.json")
            );
        });
    }

    #[gpui::test]
    fn r47_settings_reviews_legacy_discard_with_the_entry_token(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, Target};

        let dir = tempfile::tempdir().unwrap();
        let session = "s-20240718-154000-abcd";
        let target = Target::Session(session.into());
        let started = chrono::NaiveDate::from_ymd_opt(2024, 7, 18)
            .unwrap()
            .and_hms_opt(15, 40, 0)
            .unwrap();
        let file = "synthetic/journal/mic/000000.f32";
        let reply = serde_json::json!({
            "target": target.key(),
            "discard_preview": {"files": [file], "token": "synthetic-preview-token"},
        });
        let log_path = dir.path().join("args.log");
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            crate::test_support::append_log_line(&log_path, &full);
            if full.contains("--confirm-discard") {
                Ok(serde_json::json!({"state": "deleted"}))
            } else {
                Ok(reply.clone())
            }
        });
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        kit::resize(visual, 880., 720.);
        kit::use_text_size(visual, ReadingSize::Largest);
        let entry_token = visual.update(|window, cx| {
            let lib = state.read(cx).library();
            let entry = serde_json::json!({
                "target": target,
                "items": [{"path": file, "reason": Doubt::ConfirmDiscard}],
                "advice": cleanup::ADVICE, "at": broscribe_core::schema::now(),
            });
            let entry = lib
                .write(|tx| cleanup::put_pending(tx, &serde_json::from_value(entry).unwrap()))
                .unwrap();
            state.update(cx, |state, cx| state.refresh_activity(cx));
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::About, window, cx)
            });
            entry.retry_token()
        });
        visual.run_until_parked();
        for locale in Locale::ALL {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                view.read(cx).page_scroll.scroll_to_top_of_item(4);
                window.refresh();
            });
            draw_twice(visual);
            let pane = visual.debug_bounds("settings-page-content").unwrap();
            let status = visual.debug_bounds("settings-cleanup-item-0").unwrap();
            let retry = settings_button_bounds(visual, "settings-cleanup-retry-0");
            assert!(
                status.size.width > pane.size.width * 0.5 && status.size.height < pane.size.height,
                "collapsed removal notice ({locale:?})"
            );
            assert!(retry.right() <= pane.right(), "clipped retry ({locale:?})");
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let title = crate::ui::format::recording_from_local_in(locale, started);
                for (id, action) in [
                    ("settings-cleanup-retry-0", Key::ActivityActionReviewDiscard),
                    ("settings-cleanup-copy-0", Key::CommonCopyDetails),
                ] {
                    let verb = i18n::fmt_in(
                        locale,
                        Key::MaintenanceCleanupFor,
                        &[("action", i18n::t_in(locale, action)), ("name", &title)],
                    );
                    let status = i18n::t_in(locale, Key::CleanupConfirmDiscard);
                    assert_eq!(
                        tree.read(tree.find(id)).1,
                        format!("{verb}, {status}"),
                        "{id} ({locale:?})"
                    );
                }
            });
        }
        kit::use_text_size(visual, ReadingSize::Standard);
        kit::resize(visual, 1440., 900.);
        for confirm in [false, true] {
            visual.update(|window, cx| {
                view.read(cx).page_scroll.scroll_to_top_of_item(4);
                window.refresh();
            });
            click_button(visual, "settings-cleanup-retry-0");
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(window.has_active_dialog(cx));
                let title = crate::ui::format::recording_from_local_in(i18n::locale(cx), started);
                assert!(
                    tree.read(tree.find("cleanup-dismiss-title"))
                        .1
                        .contains(&title)
                );
                assert_eq!(tree.read(tree.find("cleanup-discard-file-0")).1, file);
                let json: Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                let focus = json["gpui_focus"].as_str().unwrap();
                assert_eq!(
                    json["nodes"][focus]["element_id"],
                    "Name(\"cleanup-dismiss-cancel\")"
                );
            });
            assert!(!cli_log(dir.path()).contains("--confirm-discard"));
            click_button(
                visual,
                if confirm {
                    "cleanup-dismiss-confirm"
                } else {
                    "cleanup-dismiss-cancel"
                },
            );
        }
        let command = format!(
            "cleanup retry session:{session} --expect-entry {entry_token} --confirm-discard synthetic-preview-token"
        );
        assert!(cli_log(dir.path()).contains(&command));
    }

    #[gpui::test]
    fn r47_storage_partial_receipt_wraps_and_scrolls_into_view(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::json!({
            "recordings": 2, "enrollment_files_removed": 0, "leftovers_removed": 0,
            "due_dates_updated": 0, "kept_for_live_jobs": 0, "unreadable": 0,
            "deleted": [
                {"title": "Synthetic observatory planning and volunteer rehearsal",
                 "left_in_place": [{"path": "/synthetic/workshop-recording.m4a", "reason": "changed"}]},
                {"title": "Synthetic community workshop and accessibility briefing",
                 "left_in_place": [{"path": "/synthetic/community-recording.m4a", "reason": "shared"}]}
            ],
            "interruption": {"changed_target": "m-000003", "untouched_targets": ["m-000004"]},
        });
        let cli = TestCli::fake(move |_, _| Ok(report.clone()));
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        kit::resize(visual, 1440., 900.);
        let op = maintenance::Operation::Retention;
        let focus = view.read_with(visual, |view, _| {
            view.maintenance.focus(op).unwrap().clone()
        });
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            kit::use_text_size(visual, size);
            view.update_in(visual, |view, window, cx| {
                view.set_page(SettingsPage::Storage, window, cx);
                view.maintenance.feedback.remove(&op);
                view.maintenance.retention_details.clear();
                view.page_scroll.scroll_to_bottom();
                focus.focus(window, cx);
                cx.notify();
            });
            draw_twice(visual);
            view.update_in(visual, |view, _, cx| {
                let policy = view.state.read(cx).config().retention;
                view.run_maintenance(maintenance::Request::Retention(policy), cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            });
            draw_twice(visual);
            assert!(visual.update(|window, _| focus.is_focused(window)));
            let card = visual.debug_bounds("settings-retention-card").unwrap();
            let result = visual
                .debug_bounds("settings-retention-apply-feedback-0")
                .unwrap();
            assert!(
                result.right() < card.right(),
                "{size:?}: {result:?} exceeds {card:?}"
            );
            let rem = visual.update(|window, _| window.rem_size());
            assert!(result.size.height >= rem * 5., "{size:?}: {result:?}");
            let copy = settings_button_bounds(visual, "settings-retention-copy").center();
            let pane = visual.debug_bounds("settings-page-content").unwrap();
            let result_box = visual.debug_bounds("settings-retention-result").unwrap();
            assert!(
                pane.top() <= result_box.top()
                    && result_box.bottom() < copy.y
                    && copy.y < pane.bottom()
            );
        }
    }

    #[gpui::test]
    fn r32_settings_offers_retry_for_a_legacy_request_owned_here(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, Target};

        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("unused-cli"),
        );
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        visual.update(|window, cx| {
            let lib = state.read(cx).library();
            let entry = serde_json::json!({
                "target": Target::Meeting(broscribe_core::MeetingId::parse("m-000001").unwrap()),
                "items": [{"path": lib.root().join(".deleting/m-000001.json"), "reason": Doubt::Legacy}],
                "advice": cleanup::ADVICE, "at": broscribe_core::schema::now(),
            });
            lib.write(|tx| cleanup::put_pending(tx, &serde_json::from_value(entry).unwrap()))
                .unwrap();
            state.update(cx, |state, cx| state.refresh_activity(cx));
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::About, window, cx);
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, row) = tree.read(tree.find("settings-cleanup-item-0"));
            assert!(row.contains("Try again"), "{row}");
            assert!(!row.contains("only be retried"), "{row}");
            assert_eq!(
                tree.read(tree.find("settings-cleanup-retry-0")).1,
                "Try again, Meeting deletion needs attention · Untitled meeting"
            );
            assert!(
                tree.read(tree.find("settings-cleanup-dismiss-foreign-0"))
                    .1
                    .starts_with("Dismiss older request")
            );
        });
    }

    #[gpui::test]
    fn r31_settings_warns_about_a_foreign_interrupted_removal(cx: &mut TestAppContext) {
        r33_settings_removal_action(cx, false);
    }

    #[gpui::test]
    fn r33_settings_offers_retry_for_an_owned_legacy_removal(cx: &mut TestAppContext) {
        r33_settings_removal_action(cx, true);
    }

    fn r33_settings_removal_action(cx: &mut TestAppContext, owns: bool) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("unused-cli"),
        );
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        visual.update(|window, cx| {
            let mut lib = state.read(cx).library().clone();
            let (target, reason) = if owns {
                (
                    Target::Meeting(broscribe_core::MeetingId::parse("m-000001").unwrap()),
                    Doubt::Legacy,
                )
            } else {
                lib = lib.with_cleanup_profile(&dir.path().join("other-profile"));
                (
                    Target::Person(broscribe_core::PersonId::parse("p-000001").unwrap()),
                    Doubt::InUse,
                )
            };
            lib.write(|tx| {
                cleanup::put_pending(
                    tx,
                    &PendingEntry {
                        target,
                        title: Some("Synthetic person".into()),
                        items: vec![PendingItem {
                            path: lib.root().join("synthetic"),
                            reason,
                        }],
                        advice: cleanup::ADVICE.into(),
                        at: broscribe_core::schema::now(),
                        profile: None,
                        origin_profile: None,
                        dismissed_at: None,
                        identity: Default::default(),
                        capture_files: None,
                        delete_now: false,
                        untouched: false,
                        preview_only: false,
                    },
                )
            })
            .unwrap();
            state.update(cx, |state, cx| state.refresh_activity(cx));
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::About, window, cx);
            });
        });
        visual.run_until_parked();
        if owns {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                tree.find("settings-cleanup-retry-0");
                assert_eq!(
                    tree.read(tree.find("settings-cleanup-dismiss-foreign-0")).1,
                    "Dismiss older request for Synthetic person, Meeting deletion needs attention"
                );
            });
            return;
        }
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, row) = tree.read(tree.find("settings-cleanup-item-0"));
            for words in [
                "Person removal waiting",
                "Synthetic person",
                cleanup::OTHER_PROFILE,
                "You can only dismiss this request here. Dismissing this request deletes nothing.",
                "Waiting for the job to finish.",
                "Some items may already have been removed.",
            ] {
                assert_eq!(row.matches(words).count(), 1, "{row}");
            }
            assert!(!row.contains("Try again"), "{row}");
            assert_eq!(
                tree.read(tree.find("settings-cleanup-copy-0")).1,
                "Copy details for Synthetic person, Person removal waiting"
            );
            assert!(tree.all("settings-cleanup-retry-0").is_empty());
            assert_eq!(
                tree.read(tree.find("settings-cleanup-dismiss-foreign-0")).1,
                "Dismiss request from another profile for Synthetic person, Person removal waiting"
            );
        });
        visual.update(|window, cx| {
            view.read(cx).page_scroll.scroll_to_top_of_item(4);
            window.refresh();
        });
        crate::ui::kit::dialog_gate::click(
            visual,
            "settings-cleanup-dismiss-foreign-0",
            Role::Button,
        );
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("cleanup-dismiss-title")).1,
                "Dismiss the person removal request for “Synthetic person”?"
            );
            assert_eq!(
                tree.read(tree.find("cleanup-dismiss-confirm")).1,
                "Dismiss request from another profile"
            );
            assert!(
                tree.read(tree.find("cleanup-request-interrupted"))
                    .1
                    .contains("Some items may already have been removed.")
            );
        });
    }

    #[gpui::test]
    fn summary_instructions_are_saved_through_stdin(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let args_log = dir.path().join("args.log");
        let stdin_log = dir.path().join("stdin.log");
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            crate::test_support::append_log_line(&args_log, &full);
            if full.contains("--stdin") {
                std::fs::write(&stdin_log, req.stdin.unwrap_or_default())
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            }
            Ok(serde_json::json!({}))
        });
        let (_state, window) =
            settings_window_with(cx, dir.path(), Arc::new(FakeMicCapture::new(16_000)), cli);
        let text = "Focus on the synthetic risks, in three bullet points.";
        window
            .update(cx, |this, window, cx| {
                this.summary_instructions
                    .update(cx, |i, cx| i.set_value(text.to_owned(), window, cx));
                this.save_summary_instructions(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert!(log.contains(" enrich instructions set --stdin\n"), "{log}");
        assert!(
            !log.contains("synthetic risks"),
            "instructions leaked into argv"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("stdin.log")).unwrap(),
            text
        );
        window
            .update(cx, |this, window, cx| {
                assert!(matches!(
                    this.instructions_notice,
                    Some(Ok(Key::SettingsSummariesInstructionsSaved))
                ));
                this.summary_instructions
                    .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                this.save_summary_instructions(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert!(log.contains(" enrich instructions clear\n"), "{log}");
    }

    /// Opens `MainWindow` with embedded Settings mounted in a
    /// `gpui::component::Root` window so sidebar and chrome match the app.
    pub(super) fn settings_host_window_with<'a>(
        cx: &'a mut TestAppContext,
        dir: &Path,
        mut initial: Config,
        cli: impl Into<TestCli>,
    ) -> (
        Entity<AppState>,
        Entity<crate::ui::MainWindow>,
        Entity<SettingsView>,
        &'a mut gpui::VisualTestContext,
    ) {
        let cli = cli.into();
        let paths = crate::test_support::test_paths(dir);
        let library = initial
            .library
            .clone()
            .unwrap_or_else(|| FakePaths::new(dir).default_library_dir());
        initial.save(&paths.data_dir).unwrap();
        let data = paths.data_dir.clone();
        let state = cx.new(|cx| {
            AppState::new(
                cli.into_init(paths, initial, Library::open(library).unwrap()),
                cx,
            )
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });
        let main_slot: Rc<RefCell<Option<Entity<crate::ui::MainWindow>>>> = Rc::default();
        let slot = main_slot.clone();
        let state_for_win = state.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let main = cx.new(|cx| crate::ui::MainWindow::new(state_for_win, deps, window, cx));
            main.update(cx, |main, cx| {
                main.open_settings_with_follow_up(
                    Some(SettingsPage::General),
                    false,
                    SettingsPageFollowUp::None,
                    window,
                    cx,
                )
            });
            *slot.borrow_mut() = Some(main.clone());
            gpui::component::Root::new(main, window, cx)
        });
        vcx.simulate_resize(gpui::size(px(1280.), px(720.)));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        let main = main_slot.borrow().clone().unwrap();
        let view = main.read_with(vcx, |main, _| main.settings_entity().unwrap());
        (state, main, view, vcx)
    }

    /// Opens `SettingsView` inside a `gpui::component::Root` window so modal
    /// `AlertDialog`s mount, paint and restore focus identically to the app,
    /// on the library `initial` names (the default one when unset).
    pub(super) fn settings_root_window_with<'a>(
        cx: &'a mut TestAppContext,
        dir: &Path,
        initial: Config,
        cli: impl Into<TestCli>,
    ) -> (
        Entity<AppState>,
        Entity<SettingsView>,
        &'a mut gpui::VisualTestContext,
    ) {
        let library = initial
            .library
            .clone()
            .unwrap_or_else(|| FakePaths::new(dir).default_library_dir());
        settings_root_window_on(cx, dir, initial, cli, library, false)
    }

    /// [`settings_root_window_with`], then the Storage page.
    fn storage_window_with<'a>(
        cx: &'a mut TestAppContext,
        dir: &Path,
        initial: Config,
        cli: impl Into<TestCli>,
    ) -> (
        Entity<AppState>,
        Entity<SettingsView>,
        &'a mut gpui::VisualTestContext,
    ) {
        let (state, view, vcx) = settings_root_window_with(cx, dir, initial, cli);
        view.update_in(vcx, |view, window, cx| {
            view.set_page(SettingsPage::Storage, window, cx)
        });
        vcx.run_until_parked();
        draw_twice(vcx);
        (state, view, vcx)
    }

    /// [`settings_root_window_with`] with the app started on `library`
    /// whatever `initial` names (as `--library` does, or
    /// `BROSCRIBE_LIBRARY` when `from_env`).
    fn settings_root_window_on<'a>(
        cx: &'a mut TestAppContext,
        dir: &Path,
        mut initial: Config,
        cli: impl Into<TestCli>,
        library: PathBuf,
        from_env: bool,
    ) -> (
        Entity<AppState>,
        Entity<SettingsView>,
        &'a mut gpui::VisualTestContext,
    ) {
        let cli = cli.into();
        let mut paths = crate::test_support::test_paths(dir);
        paths.library_from_env = from_env.then(|| library.clone());
        initial.save(&paths.data_dir).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                cli.into_init(paths, initial, Library::open(library).unwrap()),
                cx,
            )
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(crate::ui::theme::init);
        let view_slot: Rc<RefCell<Option<Entity<SettingsView>>>> = Rc::default();
        let slot = view_slot.clone();
        let state_for_win = state.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                SettingsView::open_for_test(state_for_win, deps, SettingsPage::General, window, cx)
            });
            *slot.borrow_mut() = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        vcx.simulate_resize(gpui::size(px(960.), px(720.)));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        let view = view_slot.borrow().clone().unwrap();
        (state, view, vcx)
    }

    /// A complete `retention apply --dry-run --policy` answer: `@POLICY@` is
    /// replaced by the policy the synthetic CLI was asked about.
    fn dry_run_reply(preview: RetentionPreview, unreadable: u64) -> String {
        let RetentionPreview {
            recordings,
            bytes,
            held,
            held_bytes,
            voice_readings,
            waiting: _,
            related_files,
            recordings_kept: _,
        } = preview;
        let recording_files = recordings + related_files;
        format!(
            r#"{{"dry_run":true,"preview_confirmation":"synthetic-retention-plan","policy":"@POLICY@","checked":3,"recordings":{recordings},"recording_files":{recording_files},"bytes":{bytes},"kept_for_live_jobs":{held},"kept_for_live_jobs_bytes":{held_bytes},"due_dates_updated":0,"leftovers_removed":0,"enrollment_files_removed":{voice_readings},"unreadable":{unreadable},"unreadable_people":0,"unreadable_jobs":0}}"#
        )
    }

    fn deletes(recordings: u64, bytes: u64) -> RetentionPreview {
        RetentionPreview {
            recordings,
            bytes,
            ..RetentionPreview::default()
        }
    }

    /// An in-process fake CLI that logs argv and answers `retention apply --dry-run`
    /// with `reply_json`, its `@POLICY@` replaced by the `--policy` value (or
    /// fails with exit 1 when `fail` is true).
    fn retention_cli(dir: &Path, reply_json: &str, fail: bool) -> TestCli {
        let log = dir.join("args.log");
        let reply_json = reply_json.to_owned();
        TestCli::fake(move |req, _| {
            let full = req.full_joined();
            crate::test_support::append_log_line(&log, &full);
            if full.contains("retention apply --dry-run") {
                let words = req.words();
                let policy = words
                    .iter()
                    .position(|w| w.as_ref() == "--policy")
                    .and_then(|i| words.get(i + 1))
                    .map(|w| w.as_ref())
                    .unwrap_or("");
                let body = reply_json.replace("@POLICY@", policy);
                crate::test_support::cli_result_raw(if fail { 1 } else { 0 }, body.as_bytes())
            } else {
                Ok(serde_json::json!({}))
            }
        })
    }

    fn cli_log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("args.log")).unwrap_or_default()
    }

    fn dry_runs(dir: &Path) -> usize {
        cli_log(dir).matches("retention apply --dry-run").count()
    }

    pub(super) fn draw_twice(vcx: &mut gpui::VisualTestContext) {
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        vcx.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// What one frame says, after a frame that lets a new dialog settle.
    fn spoken_now(vcx: &mut gpui::VisualTestContext) -> Vec<(String, Role, String)> {
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        crate::ui::spoken_log::while_building(|| {
            vcx.update(|window, cx| window.draw(cx).clear(cx));
        })
        .1
    }

    fn has_dialog(vcx: &mut gpui::VisualTestContext) -> bool {
        vcx.update(|window, cx| window.has_active_dialog(cx))
    }

    fn saved_retention(data_dir: &Path) -> Retention {
        Config::load(data_dir).unwrap().retention
    }

    fn choose(
        vcx: &mut gpui::VisualTestContext,
        view: &Entity<SettingsView>,
        retention: Retention,
        trigger: RetentionTrigger,
    ) {
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_retention(retention, trigger, window, cx)
            });
        });
    }

    fn settings_button_bounds(
        vcx: &mut gpui::VisualTestContext,
        id: &str,
    ) -> gpui::Bounds<gpui::Pixels> {
        vcx.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::Button)
                        && node
                            .path()
                            .last()
                            .is_some_and(|last| last.to_string() == id)
                })
                .unwrap_or_else(|| panic!("button {id} not painted"))
                .bounds()
        })
    }

    pub(super) fn click_button(vcx: &mut gpui::VisualTestContext, id: &str) {
        draw_twice(vcx);
        let center = settings_button_bounds(vcx, id).center();
        vcx.simulate_click(center, gpui::Modifiers::none());
        vcx.run_until_parked();
        draw_twice(vcx);
    }

    /// The spoken name of button `id` as painted.
    fn button_label(vcx: &mut gpui::VisualTestContext, id: &str) -> Option<String> {
        draw_twice(vcx);
        vcx.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::Button)
                        && node
                            .path()
                            .last()
                            .is_some_and(|last| last.to_string() == id)
                })
                .and_then(|node| node.label().map(str::to_owned))
        })
    }

    /// Whether radio `id` is painted as selected.
    fn radio_checked(vcx: &mut gpui::VisualTestContext, id: &str) -> Option<bool> {
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::RadioButton)
                        && node
                            .path()
                            .last()
                            .is_some_and(|last| last.to_string() == id)
                })
                .and_then(|node| node.checked())
        })
    }

    const PROCESSED: Retention = Retention::DeleteImmediately {
        wait_until_named: false,
    };
    const PROCESSED_AND_NAMED: Retention = Retention::DeleteImmediately {
        wait_until_named: true,
    };

    #[test]
    fn retention_dry_run_answers_must_be_complete_and_for_the_proposed_policy() {
        let full = |policy: &str| {
            serde_json::from_str::<Value>(
                &dry_run_reply(
                    RetentionPreview {
                        recordings: 2,
                        recordings_kept: 0,
                        bytes: 20,
                        held: 1,
                        held_bytes: 5,
                        voice_readings: 1,
                        related_files: 0,
                        waiting: Vec::new(),
                    },
                    0,
                )
                .replace("@POLICY@", policy),
            )
            .unwrap()
        };
        assert_eq!(
            parse_retention_dry_run(&full("processed"), PROCESSED),
            Ok(RetentionPreview {
                recordings: 2,
                recordings_kept: 0,
                bytes: 20,
                held: 1,
                held_bytes: 5,
                voice_readings: 1,
                related_files: 0,
                waiting: Vec::new(),
            })
        );
        let unexpected = Err(Key::FeedbackSettingsRetentionUnexpected);
        // An answer about another policy proves nothing about this one.
        assert_eq!(
            parse_retention_dry_run(&full("keep"), PROCESSED),
            unexpected
        );
        // Neither does the legacy `deleted` list, a real run or a missing count.
        assert_eq!(
            parse_retention_dry_run(
                &serde_json::json!({"dry_run": true, "policy": "processed", "deleted": []}),
                PROCESSED
            ),
            unexpected
        );
        let mut not_dry = full("processed");
        not_dry["dry_run"] = false.into();
        assert_eq!(parse_retention_dry_run(&not_dry, PROCESSED), unexpected);
        for key in [
            "recordings",
            "bytes",
            "kept_for_live_jobs",
            "kept_for_live_jobs_bytes",
            "enrollment_files_removed",
            "unreadable",
            "unreadable_people",
        ] {
            let mut partial = full("processed");
            partial.as_object_mut().unwrap().remove(key);
            assert_eq!(
                parse_retention_dry_run(&partial, PROCESSED),
                unexpected,
                "{key}"
            );
        }
        // What the check couldn't prove is listed by name with the one
        // instruction; it never fails the check (Fable r20).
        let mut pending = full("processed");
        pending["pending"] = serde_json::json!([{
            "heading": "Recording deletion needs attention",
            "title": "Synthetic sync",
            "summary": "1 item is damaged.",
            "advice": broscribe_core::cleanup::ADVICE,
        }]);
        pending["unreadable"] = 1.into();
        let parsed = parse_retention_dry_run(&pending, PROCESSED).unwrap();
        assert_eq!(parsed.recordings, 2);
        assert_eq!(
            parsed.waiting_in(Locale::EnUs).collect::<Vec<_>>(),
            [
                "Synthetic sync: 1 item is damaged.",
                "1 meeting folder couldn't be read.",
            ]
        );
        // Nothing goes but something waits: still confirmed, by name.
        let preview = RetentionPreview {
            waiting: pending_retention_items(&pending, false).collect(),
            ..RetentionPreview::default()
        };
        assert!(!preview.needs_no_confirmation());
        let text = retention_confirm_text_in(Locale::EnUs, &preview);
        assert_eq!(text.waiting, ["Synthetic sync: 1 item is damaged."]);
    }

    #[test]
    fn retention_waiting_lines_localize_reasons_and_advice_separately() {
        use crate::views::activity::removal_words_in;
        use broscribe_core::cleanup::ADVICE;

        let summary = "1 item is damaged.";
        let pending = serde_json::json!({"pending": [
            {"title": "   ", "summary": summary, "advice": ADVICE},
            {"title": "Orbit {words}", "summary": summary},
        ]});
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            let reason = removal_words_in(summary, locale);
            let advice = removal_words_in(ADVICE, locale);
            if locale != Locale::EnUs {
                assert_ne!(reason, summary);
                assert_ne!(advice, ADVICE);
            }
            let unnamed = i18n::t_in(locale, Key::RetentionUntitled);
            let colon = if locale == Locale::FrFr { " : " } else { ": " };
            let short = pending_retention_lines_in(locale, &pending, false).collect::<Vec<_>>();
            let full = pending_retention_lines_in(locale, &pending, true).collect::<Vec<_>>();
            assert_eq!(short[0], format!("{unnamed}{colon}{reason}"));
            assert_eq!(full[0], format!("{} {advice}", short[0]));
            assert_eq!(full[1], format!("Orbit {{words}}{colon}{reason}"));
            assert_eq!(short[1], full[1]);
        }
    }

    #[gpui::test]
    fn retention_dialog_tracks_locale_without_rechecking_or_saving(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut reply: Value =
            serde_json::from_str(&dry_run_reply(deletes(1, 2_500_000), 2)).unwrap();
        reply["pending"] = serde_json::json!([{"summary":"1 item is damaged."}]);
        reply["recording_files"] = 3.into();
        reply["recordings_left_in_place"] = 2.into();
        let cli = retention_cli(dir.path(), &reply.to_string(), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data = state.read_with(vcx, |state, _| state.paths().data_dir.clone());
        choose(vcx, &view, PROCESSED_AND_NAMED, RetentionTrigger::Named);
        vcx.run_until_parked();

        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx.run_until_parked();
            assert!(has_dialog(vcx));
            let t = |key| i18n::t_in(locale, key);
            assert_eq!(
                button_label(vcx, "retention-confirm-delete").as_deref(),
                Some(t(Key::RetentionSave))
            );
            assert_eq!(
                button_label(vcx, "retention-confirm-cancel").as_deref(),
                Some(t(Key::CommonCancel))
            );
            let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
            let dialog = tree
                .nodes
                .iter()
                .find(|node| node.role == "AlertDialog")
                .unwrap();
            assert_eq!(dialog.name, t(Key::RetentionTitle));
            let expected = [
                t(Key::RetentionWarningAudio).to_owned(),
                t(Key::SettingsStorageRetentionNamed).to_owned(),
                t(Key::RetentionScope).to_owned(),
                t(Key::RetentionStaysOlder).to_owned(),
                t(Key::RetentionPending).to_owned(),
                t(Key::RetentionUntitled).to_owned(),
                crate::views::activity::removal_words_in("1 item is damaged.", locale),
                i18n::plural_in(locale, i18n::PluralKey::RetentionUnreadableFolders, 2),
                i18n::plural_in(locale, i18n::PluralKey::RetentionDismissed, 10),
                i18n::plural_in(locale, i18n::PluralKey::RetentionSchedule, 6),
                crate::ui::format::bytes_in(locale, 2_500_000),
                related_retention_files_in(locale, 2),
                kept_recordings_change_in(locale, 2),
                ssd_caveat_in(locale).to_owned(),
            ];
            for text in expected {
                assert!(
                    dialog.description.contains(&text),
                    "{locale:?}: missing {text:?} in {:?}",
                    dialog.description
                );
            }
            assert_eq!(dry_runs(dir.path()), 1);
            assert_eq!(saved_retention(&data), Retention::KeepForever);
        }
        click_button(vcx, "retention-confirm-cancel");
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data), Retention::KeepForever);
    }

    fn retention_check_cause_in(locale: Locale, err: &CliError) -> &'static str {
        i18n::t_in(locale, retention_check_cause(err))
    }

    #[test]
    fn retention_translates_wire_causes_without_echoing_unknown_text() {
        let wire = PreviewFailure::LibraryUnreadable.text();
        let error = CliError::answered("io", wire);
        let unsafe_error = CliError::new("io", "/synthetic/private");
        for locale in [Locale::PtBr, Locale::FrFr] {
            assert_eq!(
                retention_check_cause_in(locale, &error),
                i18n::t_in(locale, Key::FeedbackSettingsRetentionLibrary)
            );
            assert_ne!(retention_check_cause_in(locale, &error), wire);
            assert_eq!(
                retention_check_cause_in(locale, &unsafe_error),
                i18n::t_in(locale, Key::FeedbackSettingsRetentionInterrupted)
            );
        }
    }

    #[test]
    fn retention_check_causes_are_path_free() {
        let err = |code: &str, message: &str| CliError::new(code, message);
        assert_eq!(
            retention_check_cause_in(Locale::EnUs, &err("io", "Library folder is unreadable")),
            "Library folder is unreadable"
        );
        assert_eq!(
            retention_check_cause_in(
                Locale::EnUs,
                &err(
                    "schema",
                    "/synthetic/library/people/p-c3c3c3/voiceprints.json: expected value"
                )
            ),
            "A file in the library folder is damaged"
        );
        assert_eq!(
            retention_check_cause_in(
                Locale::EnUs,
                &err("spawn", "/synthetic/bin/broscribe: not found")
            ),
            "BroScribe's command-line tool didn't start"
        );
        assert_eq!(
            retention_check_cause_in(
                Locale::EnUs,
                &err("io", "waiting for the CLI: /synthetic: gone")
            ),
            "The check didn't finish"
        );
        assert_eq!(
            retention_check_cause_in(Locale::EnUs, &err("maintenance", "maintenance is enabled")),
            "BroScribe is in maintenance mode"
        );
        assert_eq!(
            retention_check_cause_in(Locale::EnUs, &err("bad_output", "the CLI printed no JSON")),
            UNEXPECTED_ANSWER
        );
        // A failure before the check ran, as the CLI words it.
        assert_eq!(
            retention_check_cause_in(
                Locale::EnUs,
                &err("io", "BroScribe's data folder is unreadable")
            ),
            "BroScribe's data folder is unreadable"
        );
    }

    #[test]
    fn retention_confirmation_words_count_held_recordings_and_the_voice_reading() {
        let retention_confirm_text = |preview| retention_confirm_text_in(Locale::EnUs, &preview);
        let text = retention_confirm_text(RetentionPreview {
            recordings_kept: 0,
            recordings: 2,
            bytes: 2_000_000,
            held: 1,
            held_bytes: 1_000_000,
            voice_readings: 1,
            related_files: 0,
            waiting: Vec::new(),
        });
        assert_eq!(
            text.goes,
            [
                "The recordings of 3 meetings already in your library (3.0 MB)",
                "Of those, 1 recording can go after processing finishes",
                "Later recordings, once they qualify",
                "Your kept voice reading",
            ]
        );
        assert!(text.warning.starts_with("Without the audio"));

        let held_only = retention_confirm_text(RetentionPreview {
            held: 1,
            held_bytes: 9,
            ..RetentionPreview::default()
        });
        assert_eq!(
            held_only.goes,
            [
                "The recordings of 1 meeting already in your library (9 B)",
                "Of those, 1 recording can go after processing finishes",
                "Later recordings, once they qualify",
            ]
        );
        let all_held = retention_confirm_text(RetentionPreview {
            held: 2,
            ..RetentionPreview::default()
        });
        assert_eq!(
            all_held.goes[1],
            "Of those, 2 recordings can go after processing finishes"
        );
        let some_held = retention_confirm_text(RetentionPreview {
            recordings: 1,
            held: 2,
            ..RetentionPreview::default()
        });
        assert_eq!(
            some_held.goes[1],
            "Of those, 2 recordings can go after processing finishes"
        );

        let reading = retention_confirm_text(RetentionPreview {
            voice_readings: 1,
            ..RetentionPreview::default()
        });
        assert_eq!(
            reading.goes,
            [
                "Later recordings, once they qualify",
                "Your kept voice reading"
            ]
        );
        assert!(reading.warning.starts_with("Without it"));
        let readings = retention_confirm_text(RetentionPreview {
            voice_readings: 2,
            ..RetentionPreview::default()
        });
        assert_eq!(readings.goes[1], "Your 2 kept voice readings");
    }

    #[gpui::test]
    fn retention_looser_or_equal_policy_saves_without_dry_run(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut initial = Config::default();
        initial.retention = PROCESSED;
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(99, 9999), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), initial, cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // Equal policy (`processed` -> `processed`), then looser
        // (`processed` -> `processed-and-named` -> `keep`).
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        choose(vcx, &view, PROCESSED_AND_NAMED, RetentionTrigger::Named);
        vcx.run_until_parked();
        assert_eq!(saved_retention(&data_dir), PROCESSED_AND_NAMED);
        choose(vcx, &view, Retention::KeepForever, RetentionTrigger::Keep);
        vcx.run_until_parked();

        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(
            dry_runs(dir.path()),
            0,
            "looser/equal policy must not run a dry run: {}",
            cli_log(dir.path())
        );
        assert!(!has_dialog(vcx));
    }

    /// WRT-04, WRT-08: a choice whose save fails says so in words, on the
    /// retention group's own line (a Failed `Alert` beside the choice, as a
    /// failed check is), never beside the page's title: an unreadable
    /// `config.toml` (a folder in its place) and a malformed one whose
    /// parser error quotes a private value. Neither the file's absolute path
    /// nor the parser's words reach the line, and nothing is written.
    #[gpui::test]
    fn retention_save_failure_is_said_in_words(cx: &mut TestAppContext) {
        for malformed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut initial = Config::default();
            initial.retention = PROCESSED;
            let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
            let (state, view, vcx) = storage_window_with(cx, dir.path(), initial, cli);
            let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
            let config = Config::path(&data_dir);
            let cause = if malformed {
                std::fs::write(
                    &config,
                    "[user]\nemails = [\"zq7-private@example.invalid\"\nretention = \"\n",
                )
                .unwrap();
                crate::jobs::SETTINGS_FILE_UNREADABLE
            } else {
                std::fs::remove_file(&config).unwrap();
                std::fs::create_dir(&config).unwrap();
                match std::fs::read_to_string(&config).unwrap_err().kind() {
                    std::io::ErrorKind::PermissionDenied => "BroScribe isn't allowed to open it.",
                    std::io::ErrorKind::IsADirectory => "BroScribe couldn't read or write a file.",
                    kind => panic!("unexpected error reading a settings directory: {kind:?}"),
                }
            };

            choose(vcx, &view, Retention::KeepForever, RetentionTrigger::Keep);
            vcx.run_until_parked();

            let line = format!("Couldn't save the retention choice. {cause}");
            assert_eq!(
                view.read_with(vcx, |view, _| view
                    .retention
                    .status()
                    .map(|status| status.text_in(Locale::EnUs))),
                Some(line.clone())
            );
            let spoken = spoken_now(vcx);
            assert!(
                spoken
                    .iter()
                    .any(|(id, role, text)| id == "storage-retention-status"
                        && *role == Role::Alert
                        && *text == line),
                "the failure is the retention group's own alert: {spoken:?}"
            );
            assert!(
                !spoken.iter().any(|(id, ..)| id == "settings-notice"),
                "nothing beside the title: {spoken:?}"
            );
            let data = data_dir.to_string_lossy().into_owned();
            for (_, _, text) in &spoken {
                for raw in [
                    data.as_str(),
                    "zq7-private",
                    "TOML",
                    "line 2",
                    "config.toml:",
                ] {
                    assert!(!text.contains(raw), "{raw} rendered: {text}");
                }
            }
            for locale in [Locale::PtBr, Locale::FrFr] {
                vcx.update(|_, cx| i18n::apply_locale(locale, cx));
                vcx.run_until_parked();
                let prefix = i18n::t_in(locale, Key::FeedbackSettingsRetentionSave);
                assert!(spoken_now(vcx).iter().any(|(id, role, text)| {
                    id == "storage-retention-status"
                        && *role == Role::Alert
                        && text.starts_with(prefix)
                        && !text.contains(cause)
                        && !text.contains(&data)
                        && !text.contains("zq7-private")
                }));
            }
            vcx.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
            if malformed {
                assert!(
                    std::fs::read_to_string(&config)
                        .unwrap()
                        .contains("zq7-private"),
                    "the file is left as it was"
                );
            }
        }
    }

    /// WRT-04: any settings change ([`update_config`], here the reading
    /// size) over a malformed `config.toml` says so in words: neither the
    /// file's absolute path nor its parser's excerpt (a private address)
    /// reaches the line, and the file is left as it was.
    #[gpui::test]
    fn a_settings_change_over_a_malformed_config_shows_no_path(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        let config = Config::path(&data_dir);
        let malformed = "[user]\nemails = [\"zq7-private@example.invalid\"\n";
        std::fs::write(&config, malformed).unwrap();

        view.update(vcx, |view, cx| {
            view.set_reading_size(ReadingSize::Large, cx)
        });
        vcx.run_until_parked();

        let line = format!(
            "Couldn't save the settings. {}",
            crate::jobs::SETTINGS_FILE_UNREADABLE
        );
        let spoken = spoken_now(vcx);
        assert!(
            spoken
                .iter()
                .any(|(id, role, text)| id == "status-reading-size"
                    && *role == Role::Alert
                    && *text == line),
            "{spoken:?}"
        );
        let data = data_dir.to_string_lossy().into_owned();
        for (_, _, text) in &spoken {
            for raw in [
                data.as_str(),
                "zq7-private",
                "TOML",
                "line 2",
                "config.toml:",
            ] {
                assert!(!text.contains(raw), "{raw} rendered: {text}");
            }
        }
        assert_eq!(std::fs::read_to_string(&config).unwrap(), malformed);
    }

    #[gpui::test]
    fn retention_stricter_policy_stays_pending_then_saves_when_nothing_goes(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // Immediately after clicking a stricter option, nothing is saved yet,
        // the saved radio stays selected and the Pending status line renders
        // under the retention group.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_retention(PROCESSED, RetentionTrigger::Immediate, window, cx);
                assert!(matches!(
                    this.retention.status(),
                    Some(RetentionStatus::Pending)
                ));
            });
        });
        assert_eq!(
            saved_retention(&data_dir),
            Retention::KeepForever,
            "config must stay untouched while dry run is pending"
        );
        assert_eq!(radio_checked(vcx, "retention-keep"), Some(true));
        assert_eq!(radio_checked(vcx, "retention-immediate"), Some(false));
        let pending_spoken = spoken_now(vcx);
        assert!(
            pending_spoken.iter().any(|(id, role, text)| {
                id == "storage-retention-status"
                    && *role == Role::Status
                    && text == "Checking which recordings this deletes…"
            }),
            "expected Pending status line: {pending_spoken:?}"
        );

        // Once the dry run finds nothing to delete, it saves at once with no
        // dialog.
        vcx.run_until_parked();
        assert_eq!(saved_retention(&data_dir), PROCESSED);
        assert!(!has_dialog(vcx));
        assert_eq!(radio_checked(vcx, "retention-immediate"), Some(true));
        let log = cli_log(dir.path());
        assert!(
            log.contains("--json") && log.contains("retention apply --dry-run --policy processed"),
            "{log}"
        );
    }

    /// Opens Settings on a synthetic CLI answering every dry run with
    /// `reply` (exit 1 when `fail`), chooses `processed-and-named` and
    /// returns what the retention status line says once the answer is in.
    fn failed_check_line(
        cx: &mut TestAppContext,
        dir: &Path,
        reply: &str,
        fail: bool,
        cause: Key,
    ) -> String {
        let cli = retention_cli(dir, reply, fail);
        let (state, view, vcx) = storage_window_with(cx, dir, Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        choose(vcx, &view, PROCESSED_AND_NAMED, RetentionTrigger::Named);
        vcx.run_until_parked();

        assert_eq!(dry_runs(dir), 1);
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert!(!has_dialog(vcx));
        let spoken = spoken_now(vcx);
        let lines: Vec<_> = spoken
            .iter()
            .filter(|(id, role, _)| id == "storage-retention-status" && *role == Role::Alert)
            .map(|(_, _, text)| text.clone())
            .collect();
        assert_eq!(lines.len(), 1, "expected one Failed Alert line: {spoken:?}");
        for locale in [Locale::PtBr, Locale::FrFr] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx.run_until_parked();
            let expected = i18n::fmt_in(
                locale,
                Key::FeedbackSettingsRetentionPreview,
                &[("cause", i18n::t_in(locale, cause))],
            );
            assert!(
                spoken_now(vcx)
                    .iter()
                    .any(|(id, role, text)| id == "storage-retention-status"
                        && *role == Role::Alert
                        && *text == expected),
                "retained failure did not follow {locale:?}"
            );
            assert_eq!(dry_runs(dir), 1);
            assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        }
        lines[0].clone()
    }

    #[gpui::test]
    fn retention_dry_run_failure_shows_the_cli_cause_and_changes_nothing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            failed_check_line(
                cx,
                dir.path(),
                r#"{"error":{"code":"io","message":"Library folder is unreadable"}}"#,
                true,
                Key::FeedbackSettingsRetentionLibrary,
            ),
            "Couldn't check which recordings this deletes. Library folder is unreadable. \
             Nothing changed."
        );
    }

    #[gpui::test]
    fn retention_dry_run_failure_never_shows_a_path_or_an_id(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let line = failed_check_line(
            cx,
            dir.path(),
            r#"{"error":{"code":"schema","message":"/synthetic/library/people/p-c3c3c3/voiceprints.json: expected value"}}"#,
            true,
            Key::FeedbackSettingsRetentionDamaged,
        );
        assert_eq!(
            line,
            "Couldn't check which recordings this deletes. A file in the library folder is \
             damaged. Nothing changed."
        );
        assert!(!line.contains("p-c3c3c3") && !line.contains('/'), "{line}");
    }

    /// Fable r20: a meeting the check can't prove never blocks a stricter
    /// rule. The confirmation lists it by name with the one instruction,
    /// and confirming saves the rule.
    #[gpui::test]
    fn retention_check_lists_what_waits_by_name_and_still_saves(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        // (The synthetic CLI answers from a shell string: an advice without
        // an apostrophe.)
        let advice = "Move the listed items out of the library folder, then choose Try again.";
        let waiting = format!(
            r#","pending":[{{"heading":"Recording deletion needs attention","title":"Synthetic sync","summary":"1 item is damaged.","advice":"{advice}"}}]}}"#
        );
        let reply = dry_run_reply(deletes(0, 0), 0);
        let reply = format!("{}{waiting}", reply.strip_suffix('}').unwrap());
        let cli = retention_cli(dir.path(), &reply, false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        choose(vcx, &view, PROCESSED_AND_NAMED, RetentionTrigger::Named);
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        let spoken = spoken_now(vcx);
        let said = |role: Role, needle: &str| {
            spoken
                .iter()
                .any(|(_, r, text)| *r == role && text.contains(needle))
        };
        assert!(
            said(Role::Heading, "Save this retention rule?"),
            "{spoken:?}"
        );
        assert!(
            said(Role::Label, "Until transcribed and every speaker is named")
                && said(
                    Role::Label,
                    "dismissed from review count as named after 10 minutes"
                )
                && said(Role::Label, "about every 6 hours")
                && said(
                    Role::Label,
                    "Activity shows items a removal pass leaves pending"
                ),
            "{spoken:?}"
        );
        assert!(
            said(
                Role::Label,
                "Couldn't be checked — Synthetic sync: 1 item is damaged."
            ),
            "{spoken:?}"
        );
        assert!(said(
            Role::Alert,
            "A later pass may delete them if the problem clears."
        ));
        click_button(vcx, "retention-confirm-delete");
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), PROCESSED_AND_NAMED);
    }

    #[gpui::test]
    fn retention_check_answering_another_policy_fails(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            failed_check_line(
                cx,
                dir.path(),
                &dry_run_reply(deletes(0, 0), 0).replace("@POLICY@", "keep"),
                false,
                Key::FeedbackSettingsRetentionUnexpected,
            ),
            "Couldn't check which recordings this deletes. The check gave an unexpected \
             answer. Nothing changed."
        );
    }

    #[gpui::test]
    fn retention_check_with_a_legacy_answer_fails(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            failed_check_line(
                cx,
                dir.path(),
                r#"{"dry_run":true,"deleted":[]}"#,
                false,
                Key::FeedbackSettingsRetentionUnexpected
            ),
            "Couldn't check which recordings this deletes. The check gave an unexpected \
             answer. Nothing changed."
        );
    }

    #[gpui::test]
    fn retention_voice_reading_alone_asks_first_whatever_the_policy(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let reply = dry_run_reply(
            RetentionPreview {
                voice_readings: 1,
                ..RetentionPreview::default()
            },
            0,
        );
        let cli = retention_cli(dir.path(), &reply, false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        for (policy, trigger) in [
            (PROCESSED_AND_NAMED, RetentionTrigger::Named),
            (
                Retention::DeleteAfterDays { days: 30 },
                RetentionTrigger::Days,
            ),
        ] {
            choose(vcx, &view, policy, trigger);
            vcx.run_until_parked();
            assert!(has_dialog(vcx), "{policy:?}: the voice reading alone asks");
            assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
            let spoken = spoken_now(vcx);
            let said = |role: Role, needle: &str| {
                spoken
                    .iter()
                    .any(|(_, r, text)| *r == role && text == needle)
            };
            assert!(
                said(Role::Heading, "Save this retention rule?"),
                "{policy:?}: {spoken:?}"
            );
            assert!(
                said(Role::Label, "Your kept voice reading"),
                "{policy:?}: {spoken:?}"
            );
            assert!(
                !spoken
                    .iter()
                    .any(|(_, _, text)| text.starts_with("The recordings of")),
                "{policy:?}: no meeting goes: {spoken:?}"
            );
            assert_eq!(
                button_label(vcx, "retention-confirm-delete").as_deref(),
                Some("Save rule"),
                "{policy:?}"
            );
            click_button(vcx, "retention-confirm-cancel");
            assert!(!has_dialog(vcx));
            assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        }

        // Confirming saves.
        choose(vcx, &view, PROCESSED_AND_NAMED, RetentionTrigger::Named);
        vcx.run_until_parked();
        click_button(vcx, "retention-confirm-delete");
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), PROCESSED_AND_NAMED);
    }

    #[gpui::test]
    fn retention_recordings_held_for_a_job_ask_first(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let reply = dry_run_reply(
            RetentionPreview {
                recordings: 2,
                bytes: 2_000_000,
                held: 1,
                held_bytes: 1_000_000,
                voice_readings: 0,
                ..RetentionPreview::default()
            },
            0,
        );
        let cli = retention_cli(dir.path(), &reply, false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        let spoken = spoken_now(vcx);
        let said = |role: Role, needle: &str| {
            spoken
                .iter()
                .any(|(_, r, text)| *r == role && text == needle)
        };
        assert!(
            said(Role::Heading, "Save this retention rule?"),
            "{spoken:?}"
        );
        assert_eq!(
            button_label(vcx, "retention-confirm-delete").as_deref(),
            Some("Save rule")
        );
        assert!(
            said(
                Role::Label,
                "The recordings of 3 meetings already in your library (3.0 MB)"
            ),
            "{spoken:?}"
        );
        assert!(
            said(
                Role::Label,
                "Of those, 1 recording can go after processing finishes"
            ),
            "{spoken:?}"
        );
        assert!(
            !spoken
                .iter()
                .any(|(_, _, text)| text == "Your kept voice reading"),
            "no voice reading goes: {spoken:?}"
        );
        click_button(vcx, "retention-confirm-cancel");
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
    }

    #[gpui::test]
    fn retention_confirmation_dialog_content_order_cancel_escape_secondary_dot_and_confirm(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::DialogButtonOrder;
        use broscribe_platform::fakes::FakeDialogButtonOrder;

        let dir = tempfile::tempdir().unwrap();
        let reply = dry_run_reply(
            RetentionPreview {
                recordings: 3,
                bytes: 3_100_000_000,
                voice_readings: 1,
                ..RetentionPreview::default()
            },
            0,
        );
        let cli = retention_cli(dir.path(), &reply, false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // 1. `processed` (Until transcribed) opens the AlertDialog.
        let trigger_immediate = view.read_with(vcx, |this, _| {
            this.retention
                .focus_for(RetentionTrigger::Immediate)
                .clone()
        });
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        assert_eq!(
            saved_retention(&data_dir),
            Retention::KeepForever,
            "config must stay untouched before confirmation"
        );

        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let dialogs: Vec<_> = tree
                .nodes
                .iter()
                .filter(|node| node.role == "AlertDialog")
                .collect();
            let [dialog] = dialogs.as_slice() else {
                panic!("one retention alert: {dialogs:?}")
            };
            assert_eq!(dialog.name, "Save this retention rule?");
            for line in [
                "Later recordings, once they qualify",
                "Your kept voice reading",
                "Files left in place at import",
            ] {
                assert!(dialog.description.contains(line));
            }
            assert_eq!(
                tree.read(tree.find("retention-confirm-goes-0")),
                (
                    "Label",
                    "The recordings of 3 meetings already in your library (3.1 GB)"
                )
            );
        });

        let spoken = {
            let _order = FakeDialogButtonOrder::new(DialogButtonOrder::ActionFirst);
            spoken_now(vcx)
        };
        let has_spoken = |role: Role, needle: &str| {
            spoken
                .iter()
                .any(|(_, r, text)| *r == role && text == needle)
        };
        assert!(
            has_spoken(Role::Heading, "Save this retention rule?"),
            "{spoken:?}"
        );
        assert!(
            has_spoken(
                Role::Alert,
                "Without the audio you can't replay these meetings or transcribe them again with another model."
            ),
            "{spoken:?}"
        );
        assert!(has_spoken(Role::Heading, "What goes"), "{spoken:?}");
        assert!(
            has_spoken(
                Role::Label,
                "The recordings of 3 meetings already in your library (3.1 GB)"
            ),
            "{spoken:?}"
        );
        assert!(
            has_spoken(Role::Label, "Later recordings, once they qualify"),
            "{spoken:?}"
        );
        assert!(
            has_spoken(Role::Label, "Your kept voice reading"),
            "{spoken:?}"
        );
        assert!(has_spoken(Role::Heading, "What stays"), "{spoken:?}");
        assert!(
            has_spoken(Role::Label, "Transcripts, summaries, names and voice data"),
            "{spoken:?}"
        );
        assert!(
            has_spoken(Role::Label, "Files left in place at import"),
            "{spoken:?}"
        );
        assert!(
            has_spoken(Role::Label, ssd_caveat_in(Locale::EnUs)),
            "{spoken:?}"
        );
        assert!(
            has_spoken(Role::Label, "This can't be undone."),
            "{spoken:?}"
        );

        // ActionFirst places delete before Cancel, and Cancel holds focus on open.
        let (delete_x, cancel_x, cancel_focused) = vcx.update(|window, _| {
            let snapshots = gpui::base::test_support::snapshots(window);
            let find = |id: &str| {
                snapshots
                    .iter()
                    .find(|n| {
                        n.role() == Some(Role::Button)
                            && n.path().last().is_some_and(|l| l.to_string() == id)
                    })
                    .unwrap_or_else(|| panic!("missing {id}"))
            };
            let delete = find("retention-confirm-delete");
            let cancel = find("retention-confirm-cancel");
            (
                delete.bounds().origin.x,
                cancel.bounds().origin.x,
                cancel.focused(),
            )
        });
        assert!(
            delete_x < cancel_x,
            "ActionFirst must place Delete before Cancel: delete_x={delete_x:?} cancel_x={cancel_x:?}"
        );
        assert_eq!(
            cancel_focused,
            Some(true),
            "Cancel must be focused when the dialog opens"
        );

        // Pressing Enter does NOT confirm deletion (no Return default).
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);

        // Pressing Escape cancels without saving and returns focus to the
        // clicked radio; the dialog is still open until then.
        draw_twice(vcx);
        assert!(has_dialog(vcx), "Enter must leave the dialog open");
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        draw_twice(vcx);
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert!(
            vcx.update(|window, _| trigger_immediate.is_focused(window)),
            "Escape must return focus to the clicked retention radio"
        );

        // 2. Re-open for `days:30`: the voice reading the check counted is
        // listed there too, and ⌘. (Ctrl+. on Windows and Linux) cancels.
        let trigger_days = view.read_with(vcx, |this, _| {
            this.retention.focus_for(RetentionTrigger::Days).clone()
        });
        choose(
            vcx,
            &view,
            Retention::DeleteAfterDays { days: 30 },
            RetentionTrigger::Days,
        );
        vcx.run_until_parked();
        let spoken_days = {
            let _order = FakeDialogButtonOrder::new(DialogButtonOrder::CancelFirst);
            spoken_now(vcx)
        };
        assert!(
            spoken_days
                .iter()
                .any(|(_, _, text)| text == "Your kept voice reading"),
            "days policy lists the voice reading the check counted: {spoken_days:?}"
        );
        let (delete_x, cancel_x) = vcx.update(|window, _| {
            let snapshots = gpui::base::test_support::snapshots(window);
            let find_x = |id: &str| {
                snapshots
                    .iter()
                    .find(|n| {
                        n.role() == Some(Role::Button)
                            && n.path().last().is_some_and(|l| l.to_string() == id)
                    })
                    .unwrap_or_else(|| panic!("missing {id}"))
                    .bounds()
                    .origin
                    .x
            };
            (
                find_x("retention-confirm-delete"),
                find_x("retention-confirm-cancel"),
            )
        });
        assert!(
            cancel_x < delete_x,
            "CancelFirst must place Cancel before Delete: cancel_x={cancel_x:?} delete_x={delete_x:?}"
        );
        vcx.simulate_keystrokes("secondary-.");
        vcx.run_until_parked();
        draw_twice(vcx);
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert!(
            vcx.update(|window, _| trigger_days.is_focused(window)),
            "⌘. must return focus to the clicked retention radio"
        );

        // 3. Re-open and click the danger confirm button: saves ONLY after confirm.
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        click_button(vcx, "retention-confirm-delete");
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), PROCESSED);
    }

    /// ⌘. belongs to the retention confirmation only (U03): any other
    /// dialog still closes with Escape alone until U18.
    #[gpui::test]
    fn secondary_dot_leaves_other_dialogs_open(cx: &mut TestAppContext) {
        use gpui::component::WindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), "{}", false);
        let (_, _, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let focus = vcx.update(|_, cx| cx.focus_handle());
        let anchor = focus.clone();
        vcx.update(|window, cx| {
            window.open_alert_dialog(cx, move |alert, _, _| {
                alert.keyboard(true).title("Synthetic dialog").footer(
                    div()
                        .id("synthetic-footer")
                        .track_focus(&anchor)
                        .child("Synthetic"),
                )
            });
        });
        draw_twice(vcx);
        vcx.update(|window, cx| focus.focus(window, cx));
        draw_twice(vcx);
        vcx.simulate_keystrokes("secondary-.");
        vcx.run_until_parked();
        assert!(has_dialog(vcx), "⌘. must not close another dialog");
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!has_dialog(vcx));
    }

    #[gpui::test]
    fn retention_singular_recording_copy_and_stale_dry_run_guard(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(1, 512_000), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // Start a stricter dry run, then immediately supersede with KeepForever:
        // the stale dry run must not open a dialog.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_retention(PROCESSED, RetentionTrigger::Immediate, window, cx);
                this.set_retention(Retention::KeepForever, RetentionTrigger::Keep, window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);

        // Singular wording check ("1 meeting").
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        let spoken = spoken_now(vcx);
        assert!(
            spoken.iter().any(
                |(_, role, text)| *role == Role::Heading && text == "Save this retention rule?"
            ),
            "{spoken:?}"
        );
        assert!(
            spoken.iter().any(|(_, role, text)| {
                *role == Role::Label
                    && text == "The recordings of 1 meeting already in your library (512 KB)"
            }),
            "{spoken:?}"
        );
        click_button(vcx, "retention-confirm-cancel");
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
    }

    #[gpui::test]
    fn retention_policy_changed_elsewhere_is_never_overwritten_unchecked(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(2, 18), 0), false);
        let mut initial = Config::default();
        initial.retention = PROCESSED;
        let (state, view, vcx) = storage_window_with(cx, dir.path(), initial, cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // A terminal (or another window) saves `keep`; this view still shows
        // `processed`, so `processed-and-named` looks looser here.
        edit_config(&data_dir, |c| c.retention = Retention::KeepForever).unwrap();
        assert_eq!(state.read_with(vcx, |s, _| s.config().retention), PROCESSED);
        choose(vcx, &view, PROCESSED_AND_NAMED, RetentionTrigger::Named);
        vcx.run_until_parked();

        // Nothing was written over `keep`: the view took the saved policy,
        // said so and checked the choice against it, which asks first.
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(
            state.read_with(vcx, |s, _| s.config().retention),
            Retention::KeepForever
        );
        assert!(has_dialog(vcx));
        assert!(
            cli_log(dir.path()).contains("retention apply --dry-run --policy processed-and-named")
        );
        let spoken = spoken_now(vcx);
        assert!(
            spoken.iter().any(|(id, _, text)| {
                id == "storage-retention-changed" && text == RETENTION_CHANGED_ELSEWHERE
            }),
            "{spoken:?}"
        );

        // The policy changes again while the confirmation is open: Delete
        // writes nothing and the choice is checked once more.
        edit_config(&data_dir, |c| {
            c.retention = Retention::DeleteAfterDays { days: 7 }
        })
        .unwrap();
        click_button(vcx, "retention-confirm-delete");
        assert_eq!(
            saved_retention(&data_dir),
            Retention::DeleteAfterDays { days: 7 }
        );
        assert!(has_dialog(vcx), "checked again against `days:7`, it asks");
        assert_eq!(dry_runs(dir.path()), 2);
        click_button(vcx, "retention-confirm-delete");
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), PROCESSED_AND_NAMED);
    }

    #[gpui::test]
    fn retention_library_changed_elsewhere_saves_nothing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(2, 18), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        // Another library is saved while the confirmation, which counted the
        // open one, is still on screen.
        let other = dir.path().join("other-lib");
        edit_config(&data_dir, |c| c.library = Some(other.clone())).unwrap();
        click_button(vcx, "retention-confirm-delete");

        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert!(!has_dialog(vcx));
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            Some(OtherLibrary::SwitchPending)
        );
        assert_eq!(dry_runs(dir.path()), 1, "no check runs on the old library");
        let spoken = spoken_now(vcx);
        assert!(
            spoken.iter().any(|(id, role, text)| {
                id == "storage-retention-status" && *role == Role::Alert && text == SWITCH_PENDING
            }),
            "{spoken:?}"
        );
    }

    #[gpui::test]
    fn retention_deferred_library_switch_voids_the_check(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(2, 18), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        // A running worker defers the switch.
        state.update(vcx, |s, _| s.set_worker_state(WorkerState::Running));

        let other = dir.path().join("other-lib");
        let old = state.read_with(vcx, |s, _| s.library().root().to_path_buf());
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_retention(PROCESSED, RetentionTrigger::Immediate, window, cx);
                // The library switch is queued while the check runs.
                this.library_chosen(None, old.clone(), other.clone(), cx);
                assert_eq!(this.library_switch, LibrarySwitch::Waiting(other.clone()));
                assert!(this.retention.status().is_none());
            });
        });
        vcx.run_until_parked();

        // The answer about the old library opens nothing and saves nothing.
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(dry_runs(dir.path()), 1);

        // While the switch waits, a stricter choice isn't checked on the old
        // library at all.
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert!(!has_dialog(vcx));
        assert_eq!(dry_runs(dir.path()), 1);
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        let status = view.read_with(vcx, |this, _| {
            this.retention
                .status()
                .map(|status| status.text_in(Locale::EnUs))
        });
        assert_eq!(status, Some(SWITCH_PENDING.into()));
    }

    #[gpui::test]
    fn opening_setup_voids_a_pending_settings_check(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(2, 18), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // Setup opens before the Settings check answers.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_retention(PROCESSED, RetentionTrigger::Immediate, window, cx);
                this.open_setup(window, cx);
                assert!(this.retention.status().is_none());
            });
        });
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 1);
        assert!(!has_dialog(vcx), "the late answer opens no dialog");
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
    }

    #[gpui::test]
    fn retention_delete_in_an_outlived_confirmation_saves_nothing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(2, 18), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        // The view moved on (another route, Setup) under the dialog.
        view.update(vcx, |this, _| this.retention.invalidate());
        click_button(vcx, "retention-confirm-delete");
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
    }

    const SWITCH_PENDING: &str = "Couldn't check which recordings this deletes. BroScribe opens \
        the other library when it restarts. Nothing changed. Restart BroScribe, then choose again.";
    const LAUNCH_OVERRIDE: &str = "Couldn't check which recordings this deletes. BroScribe opened \
        a different library at startup. Nothing changed. Restart BroScribe normally, then choose again.";
    const AGENT_ELSEWHERE: &str = "Couldn't check which recordings this deletes. BroScribe Agent \
        is running on another library. Nothing changed. Restart BroScribe Agent, then choose again.";

    /// Starts the app on `override-lib` while its settings name the default
    /// library (what `--library` does, or `BROSCRIBE_LIBRARY` when
    /// `from_env`), the synthetic check answering `open_reply` for the open
    /// library; a stricter choice from `saved` runs no check, saves nothing
    /// and says what to do.
    fn launch_override_blocks_a_stricter_choice(
        cx: &mut TestAppContext,
        saved: Retention,
        open_reply: &str,
        from_env: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), open_reply, false);
        let mut initial = Config::default();
        initial.retention = saved;
        let (state, view, vcx) = settings_root_window_on(
            cx,
            dir.path(),
            initial,
            cli,
            dir.path().join("override-lib"),
            from_env,
        );
        view.update_in(vcx, |view, window, cx| {
            view.set_page(SettingsPage::Storage, window, cx)
        });
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        let (other, line) = if from_env {
            (OtherLibrary::LaunchEnv, LAUNCH_OVERRIDE)
        } else {
            (OtherLibrary::LaunchFlag, LAUNCH_OVERRIDE)
        };
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            Some(other)
        );

        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 0, "{}", cli_log(dir.path()));
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), saved);
        let spoken = spoken_now(vcx);
        assert!(
            spoken.iter().any(|(id, role, text)| {
                id == "storage-retention-status" && *role == Role::Alert && text == line
            }),
            "{spoken:?}"
        );

        // A looser choice deletes nothing more anywhere: it still saves.
        choose(vcx, &view, Retention::KeepForever, RetentionTrigger::Keep);
        vcx.run_until_parked();
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(dry_runs(dir.path()), 0);
    }

    #[gpui::test]
    fn retention_launch_on_an_empty_library_never_vouches_for_the_configured_one(
        cx: &mut TestAppContext,
    ) {
        // The open library has nothing to delete; the configured one, where
        // the policy applies at the next normal launch, may have plenty.
        launch_override_blocks_a_stricter_choice(
            cx,
            PROCESSED_AND_NAMED,
            &dry_run_reply(deletes(0, 0), 0),
            false,
        );
    }

    #[gpui::test]
    fn retention_launch_on_a_populated_library_never_asks_about_the_wrong_one(
        cx: &mut TestAppContext,
    ) {
        // The open library has recordings to delete; the configured one may
        // have none, or others: a dialog here would count the wrong ones.
        launch_override_blocks_a_stricter_choice(
            cx,
            PROCESSED_AND_NAMED,
            &dry_run_reply(deletes(2, 18), 0),
            false,
        );
    }

    #[gpui::test]
    fn retention_launch_with_the_library_variable_says_so(cx: &mut TestAppContext) {
        launch_override_blocks_a_stricter_choice(
            cx,
            PROCESSED_AND_NAMED,
            &dry_run_reply(deletes(0, 0), 0),
            true,
        );
    }

    /// The idle agent's state, as it reports running on `library`.
    fn agent_state(library: &Path) -> broscribe_ipc::Event {
        let state = serde_json::from_value(serde_json::json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": library.to_string_lossy(),
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        broscribe_ipc::Event::State(Box::new(state))
    }

    /// Attaches a recording agent to `state` and has it report `library`.
    fn agent_on(
        vcx: &mut gpui::VisualTestContext,
        state: &Entity<AppState>,
        library: &Path,
    ) -> Entity<crate::daemon::DaemonClient> {
        let daemon = vcx.update(|_, cx| {
            crate::daemon::DaemonClient::detached(
                crate::test_support::FakeTransport::silent_ok(serde_json::Value::Null),
                cx,
            )
        });
        state.update(vcx, |s, cx| s.attach_daemon(daemon.clone(), cx));
        let event = agent_state(library);
        daemon.update(vcx, |d, cx| d.received(event, cx));
        daemon
    }

    #[gpui::test]
    fn retention_an_agent_on_another_library_blocks_a_stricter_choice(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        // The open library (and the one Settings names) has nothing to
        // delete: a check there would save `processed` at once, and the
        // agent would apply it to its own library.
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
        let mut initial = Config::default();
        initial.retention = PROCESSED_AND_NAMED;
        let (state, view, vcx) = storage_window_with(cx, dir.path(), initial, cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        let open = state.read_with(vcx, |s, _| s.library().root().to_path_buf());
        let daemon = agent_on(vcx, &state, &dir.path().join("agent-lib"));
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            Some(OtherLibrary::AgentElsewhere)
        );

        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 0, "{}", cli_log(dir.path()));
        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), PROCESSED_AND_NAMED);
        let spoken = spoken_now(vcx);
        assert!(
            spoken.iter().any(|(id, role, text)| {
                id == "storage-retention-status" && *role == Role::Alert && text == AGENT_ELSEWHERE
            }),
            "{spoken:?}"
        );

        // A looser choice deletes nothing more anywhere: it still saves.
        choose(vcx, &view, Retention::KeepForever, RetentionTrigger::Keep);
        vcx.run_until_parked();
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(dry_runs(dir.path()), 0);

        // The agent on the open library: the choice is checked as usual.
        let event = agent_state(&open);
        daemon.update(vcx, |d, cx| d.received(event, cx));
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            None
        );
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 1, "{}", cli_log(dir.path()));
        assert_eq!(saved_retention(&data_dir), PROCESSED);

        // The agent moves to another library again, then disconnects: the
        // next one opens the library in Settings, so a stricter choice is
        // checked on the open one and saved.
        let event = agent_state(&dir.path().join("agent-lib"));
        daemon.update(vcx, |d, cx| d.received(event, cx));
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            Some(OtherLibrary::AgentElsewhere)
        );
        daemon.update(vcx, |d, cx| d.lost(None, cx));
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            None
        );
        let days = Retention::DeleteAfterDays { days: 30 };
        assert!(days.may_delete_more_than(PROCESSED));
        choose(vcx, &view, days, RetentionTrigger::DaysSave);
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 2, "{}", cli_log(dir.path()));
        assert!(cli_log(dir.path()).contains("--policy days:30"));
        assert_eq!(saved_retention(&data_dir), days);
    }

    #[gpui::test]
    fn retention_an_agent_reconnecting_on_another_library_voids_the_confirmation(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(2, 18), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        let open = state.read_with(vcx, |s, _| s.library().root().to_path_buf());
        let daemon = agent_on(vcx, &state, &open);

        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        // The agent restarts on another library while the confirmation,
        // which counted the open one, is on screen.
        daemon.update(vcx, |d, cx| d.lost(None, cx));
        let event = agent_state(&dir.path().join("agent-lib"));
        daemon.update(vcx, |d, cx| d.received(event, cx));
        click_button(vcx, "retention-confirm-delete");

        assert!(!has_dialog(vcx));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(dry_runs(dir.path()), 1);
        let status = view.read_with(vcx, |this, _| {
            this.retention
                .status()
                .map(|status| status.text_in(Locale::EnUs))
        });
        assert_eq!(status, Some(AGENT_ELSEWHERE.into()));
    }

    #[gpui::test]
    fn retention_an_agent_reconnecting_on_another_library_during_the_write_saves_nothing(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(2, 18), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        let open = state.read_with(vcx, |s, _| s.library().root().to_path_buf());
        let daemon = agent_on(vcx, &state, &open);

        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert!(has_dialog(vcx));
        // Delete is confirmed while the agent still runs on the open
        // library; the write waits before it takes the config lock.
        let release = hold_next_retention_write();
        click_button(vcx, "retention-confirm-delete");
        vcx.run_until_parked();
        assert!(!has_dialog(vcx));
        assert!(
            HOLD_NEXT_RETENTION_WRITE.with(|next| next.borrow().is_none()),
            "the confirmed save is the one held"
        );
        assert!(view.read_with(vcx, |this, _| this.retention.is_in_progress()));
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);

        // Meanwhile the agent restarts on another library.
        daemon.update(vcx, |d, cx| d.lost(None, cx));
        let event = agent_state(&dir.path().join("agent-lib"));
        daemon.update(vcx, |d, cx| d.received(event, cx));
        release.send(()).unwrap();
        vcx.run_until_parked();

        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(
            state.read_with(vcx, |s, _| s.config().retention),
            Retention::KeepForever
        );
        assert_eq!(radio_checked(vcx, "retention-keep"), Some(true));
        assert_eq!(dry_runs(dir.path()), 1);
        assert_eq!(
            view.read_with(vcx, |this, _| this
                .retention
                .status()
                .map(|status| status.text_in(Locale::EnUs))),
            Some(AGENT_ELSEWHERE.into())
        );
        let spoken = spoken_now(vcx);
        assert!(
            spoken.iter().any(|(id, role, text)| {
                id == "storage-retention-status" && *role == Role::Alert && text == AGENT_ELSEWHERE
            }),
            "{spoken:?}"
        );
    }

    #[gpui::test]
    fn retention_the_default_library_named_explicitly_is_the_open_one(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
        // Started on the default library with no `library` setting.
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // The setting now names the same folder explicitly (as setup saves
        // it): no switch is pending.
        let default = FakePaths::new(dir.path()).default_library_dir();
        let named = edit_config(&data_dir, |c| c.library = Some(default.clone())).unwrap();
        state.update(vcx, |s, cx| s.set_config(named, cx));
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            None
        );
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 1, "{}", cli_log(dir.path()));
        assert_eq!(saved_retention(&data_dir), PROCESSED);

        // Started with that explicit setting, the same holds.
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
        let mut initial = Config::default();
        initial.library = Some(FakePaths::new(dir.path()).default_library_dir());
        let (state, view, vcx) = storage_window_with(cx, dir.path(), initial, cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
        assert_eq!(
            state.read_with(vcx, |s, _| s.settings_library_mismatch()),
            None
        );
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 1, "{}", cli_log(dir.path()));
        assert_eq!(saved_retention(&data_dir), PROCESSED);
    }

    #[gpui::test]
    fn retention_a_newer_choice_wins_over_an_older_save_still_waiting(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = retention_cli(dir.path(), &dry_run_reply(deletes(0, 0), 0), false);
        let (state, view, vcx) = storage_window_with(cx, dir.path(), Config::default(), cli);
        let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());

        // `processed` finds nothing to delete, so it saves at once; its write
        // is held back before it takes the config lock.
        let release = hold_next_retention_write();
        choose(vcx, &view, PROCESSED, RetentionTrigger::Immediate);
        vcx.run_until_parked();
        assert_eq!(dry_runs(dir.path()), 1);
        assert!(
            HOLD_NEXT_RETENTION_WRITE.with(|next| next.borrow().is_none()),
            "the `processed` save is the one held"
        );
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);

        // Forever, still the saved policy, is chosen and its save finishes.
        choose(vcx, &view, Retention::KeepForever, RetentionTrigger::Keep);
        vcx.run_until_parked();
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);

        // Then the older save goes on: it writes nothing and says nothing.
        release.send(()).unwrap();
        vcx.run_until_parked();
        assert_eq!(saved_retention(&data_dir), Retention::KeepForever);
        assert_eq!(
            state.read_with(vcx, |s, _| s.config().retention),
            Retention::KeepForever
        );
        assert_eq!(radio_checked(vcx, "retention-keep"), Some(true));
        assert!(!view.read_with(vcx, |this, _| this.retention.changed_elsewhere()));
        assert!(view.read_with(vcx, |this, _| this.retention.status().is_none()));
        assert!(!has_dialog(vcx));
    }

    #[gpui::test]
    fn r94_ai_tools_focuses_install_at_largest(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let status = serde_json::json!({
            "cli": {
                "path": "/synthetic/.local/bin/broscribe",
                "link": {
                    "state": "missing",
                    "path": "/synthetic/.local/bin/broscribe"
                }
            },
            "skills": [{
                "target": "agents",
                "state": "missing",
                "path": "/synthetic/.agents/skills/broscribe/SKILL.md"
            }],
            "agents": [],
            "mcp": { "enabled": false }
        });
        let cli = TestCli::fake(move |_, _| Ok(status.clone()));
        let mut config = Config::default();
        config.appearance.reading_size = ReadingSize::Largest;
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), config, cli);
        kit::resize(visual, 760., 600.);
        kit::use_text_size(visual, ReadingSize::Largest);
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::AiTools, window, cx);
            view.focus_first_control(window, cx);
        });
        visual.run_until_parked();
        for _ in 0..3 {
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            });
            visual.run_until_parked();
        }
        draw_twice(visual);
        let pane = visual
            .debug_bounds("settings-page-content")
            .expect("settings-page-content bounds");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let json: Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let focus = json["gpui_focus"]
                .as_str()
                .expect("AI tools should focus its first control");
            assert_eq!(
                json["nodes"][focus]["element_id"], "Name(\"agents-skill-switch\")",
                "{tree:?}"
            );
            let install = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == "agents-skill-switch")
                })
                .expect("agents-skill-switch laid out")
                .bounds();
            assert!(
                pane.top() <= install.top() && install.bottom() <= pane.bottom(),
                "focused agents-install ({install:?}) should be scrolled into {pane:?}"
            );
        });
        crate::ui::kit::assert_tab_region(
            visual,
            "AI tools at Largest",
            "settings-page-content",
            &["Use the skill in this computer's agents"],
        );
    }

    #[gpui::test]
    fn p4_8_ai_tools_choose_tools_escape_returns_to_ai_tools_before_leaving_settings(
        cx: &mut TestAppContext,
    ) {
        use crate::views::agents::tests::synthetic_agents_fake;
        let dir = tempfile::tempdir().unwrap();
        let handler = synthetic_agents_fake(dir.path());
        let mut status: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("status.json")).unwrap())
                .unwrap();
        status["mcp"]["enabled"] = true.into();
        std::fs::write(dir.path().join("status.json"), status.to_string()).unwrap();

        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    crate::test_support::test_paths(dir.path()),
                    Config::default(),
                    Library::open(dir.path().join("lib")).unwrap(),
                    handler,
                ),
                cx,
            )
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let (handle, main_window, settings) = cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::menu::install_app_menu(Some(&state), |_, _| {}, cx);
            crate::ui::settings_window::show(&state, &deps, Some(SettingsPage::AiTools), cx)
                .unwrap();
            let handle = cx.windows()[0];
            let (main_window, settings) = handle
                .update(cx, |root, window, cx| {
                    window.activate_window();
                    let main_window = root
                        .downcast::<gpui::component::Root>()
                        .unwrap()
                        .read(cx)
                        .view()
                        .clone()
                        .downcast::<crate::ui::MainWindow>()
                        .unwrap();
                    let settings = main_window.read(cx).settings_entity().unwrap();
                    (main_window, settings)
                })
                .unwrap();
            (handle, main_window, settings)
        });
        cx.run_until_parked();

        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        kit::resize(&mut visual, 1000., 900.);
        draw_twice(&mut visual);
        let choose_center = visual
            .debug_bounds("mcp-choose-tools")
            .expect("mcp-choose-tools laid out")
            .center();
        visual.simulate_click(choose_center, Default::default());
        visual.run_until_parked();

        assert!(visual.update(|_, cx| settings.read(cx).agents.read(cx).is_choosing_tools()));
        assert!(visual.update(|_, cx| main_window.read(cx).is_settings_open()));

        // First Escape leaves Choose tools back to AI tools and restores focus on Choose tools.
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.update(|_, cx| !settings.read(cx).agents.read(cx).is_choosing_tools()));
        assert!(visual.update(|_, cx| main_window.read(cx).is_settings_open()));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let json: Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let focus = json["gpui_focus"].as_str().expect("focused element");
            assert_eq!(
                json["nodes"][focus]["element_id"], "Name(\"mcp-choose-tools\")",
                "{tree:?}"
            );
        });

        // Second Escape leaves Settings altogether.
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.update(|_, cx| !main_window.read(cx).is_settings_open()));
    }

    #[gpui::test]
    fn r93_storage_two_result_receipt_reaches_start_and_both_rows_at_largest(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::json!({
            "recordings": 0, "enrollment_files_removed": 0, "leftovers_removed": 0,
            "due_dates_updated": 0, "kept_for_live_jobs": 0, "unreadable": 0,
            "deleted": [
                {"title": "Volunteer stand-up",
                 "recording_outcome": "left_in_place",
                 "left_in_place": [{"path": "/synthetic/volunteer-audio.m4a", "reason": "changed"}]},
                {"title": "Observatory Night rehearsal planning for the telescope demonstration, volunteer briefing, accessibility walk-through and closing announcements",
                 "recording_outcome": "left_in_place",
                 "left_in_place": [{"path": "/synthetic/audio.m4a", "reason": "changed"}]}
            ],
        });
        let cli = TestCli::fake(move |_, _| Ok(report.clone()));
        let mut config = Config::default();
        config.appearance.reading_size = ReadingSize::Largest;
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), config, cli);
        kit::resize(visual, 760., 600.);
        kit::use_text_size(visual, ReadingSize::Largest);
        let op = maintenance::Operation::Retention;
        let focus = view.read_with(visual, |view, _| {
            view.maintenance.focus(op).unwrap().clone()
        });
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::Storage, window, cx);
            view.page_scroll.scroll_to_bottom();
            focus.focus(window, cx);
            cx.notify();
        });
        draw_twice(visual);
        view.update_in(visual, |view, _, cx| {
            let policy = view.state.read(cx).config().retention;
            view.run_maintenance(maintenance::Request::Retention(policy), cx);
        });
        visual.run_until_parked();
        for _ in 0..3 {
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            });
            visual.run_until_parked();
        }
        draw_twice(visual);
        // The Storage result overflows at Largest and is a keyboard-scrollable
        // text region so the person can scroll to both rows and back to the start.
        assert!(
            crate::ui::kit::assert_text_region(
                visual,
                "Storage two-result receipt at Largest",
                "settings-retention-result",
                "Retention result",
            ),
            "expected the two-result receipt to overflow at Largest"
        );
        // After Copy details is revealed, the result box's top stays inside
        // the viewport so the start of the result is not clipped away.
        assert!(
            crate::ui::kit::tab_to(visual, "Copy details"),
            "Tab should reach Copy details"
        );
        draw_twice(visual);
        let pane = visual.debug_bounds("settings-page-content").unwrap();
        let result_box = visual.debug_bounds("settings-retention-result").unwrap();
        let copy = settings_button_bounds(visual, "settings-retention-copy").center();
        assert!(
            pane.top() <= result_box.top()
                && result_box.bottom() < copy.y
                && copy.y < pane.bottom(),
            "pane={pane:?}, result_box={result_box:?}, copy={copy:?}"
        );
    }

    #[gpui::test]
    fn r95_every_summary_section_shortcut_focuses_its_card(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("synthetic-cli");
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        for (index, section) in [
            SummarySettingsSection::Providers,
            SummarySettingsSection::AutomaticSummaries,
            SummarySettingsSection::Templates,
            SummarySettingsSection::BulkSummaries,
        ]
        .into_iter()
        .enumerate()
        {
            view.update_in(visual, |view, window, cx| {
                view.set_page(SettingsView::page_for_summary_section(section), window, cx);
                view.focus_summary_section(section, window, cx);
            });
            for _ in 0..2 {
                visual.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
                visual.run_until_parked();
            }
            let focused = view.update_in(visual, |view, window, _| {
                view.summary_section_focus[index].is_focused(window)
            });
            assert!(focused, "{section:?} shortcut should focus its card");
        }
    }

    #[gpui::test]
    fn r94_privacy_and_open_voices_settings_keep_initial_focus(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.appearance.reading_size = ReadingSize::Largest;
        let cli = TestCli::fake(|_, _| {
            Ok(serde_json::json!({"models": [{"id": "synthetic-asr", "roles": ["asr"]}]}))
        });
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), config, cli);
        kit::resize(visual, 760., 600.);
        kit::use_text_size(visual, ReadingSize::Largest);

        let focused_element_id = |visual: &mut gpui::VisualTestContext| -> Option<String> {
            visual.update(|window, cx| {
                let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
                let json: Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                let focus = json["gpui_focus"].as_str()?;
                json["nodes"][focus]["element_id"]
                    .as_str()
                    .map(str::to_owned)
            })
        };
        let step_frame = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
            visual.run_until_parked();
        };

        // The models are known, as they are once the main window has read them.
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::SpeechAndVoices, window, cx)
        });
        visual.run_until_parked();

        // 1. Privacy at Largest keeps its first control focused in the arrival
        // frame and after one more frame.
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::Privacy, window, cx);
            view.focus_first_control(window, cx);
        });
        visual.update(|window, cx| window.draw(cx).clear(cx));
        step_frame(visual);
        assert!(
            view.read_with(visual, |view, _| view.page_scroll.offset().y
                < gpui::Pixels::ZERO),
            "Privacy at Largest should scroll to reveal its first control"
        );
        assert_eq!(
            focused_element_id(visual).as_deref(),
            Some("Name(\"privacy-open-providers\")"),
            "Privacy at Largest should focus its first control"
        );
        step_frame(visual);
        assert_eq!(
            focused_element_id(visual).as_deref(),
            Some("Name(\"privacy-open-providers\")"),
            "Privacy at Largest should keep its first control focused after one more frame"
        );

        // 2. "Open voice settings" (show_your_voice: Voices + focus_first_control +
        // scroll_to_your_voice) keeps the Your voice scroll and speaker-model
        // picker focus at both Standard and Largest, in the arrival frame and
        // after one more frame.
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            kit::use_text_size(visual, size);
            view.update_in(visual, |view, window, cx| {
                view.set_page(SettingsPage::General, window, cx);
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
                view.focus_your_voice(window, cx);
            });
            visual.update(|window, cx| window.draw(cx).clear(cx));
            step_frame(visual);
            let y_first = view.read_with(visual, |view, _| view.page_scroll.offset().y);
            assert!(
                y_first < gpui::Pixels::ZERO,
                "{size:?}: Open voice settings should scroll to Your voice (got y={y_first:?})"
            );
            assert_eq!(
                focused_element_id(visual).as_deref(),
                Some("Name(\"settings-speaker-model-picker\")"),
                "{size:?}: Open voice settings should focus the speaker-model picker"
            );
            step_frame(visual);
            let y_next = view.read_with(visual, |view, _| view.page_scroll.offset().y);
            assert_eq!(
                y_next, y_first,
                "{size:?}: Open voice settings should keep Your voice scroll after one more frame"
            );
            assert_eq!(
                focused_element_id(visual).as_deref(),
                Some("Name(\"settings-speaker-model-picker\")"),
                "{size:?}: Open voice settings should keep picker focus after one more frame"
            );
        }
    }

    #[gpui::test]
    fn unrelated_settings_save_preserves_effective_retired_model_migration(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let data = state.read_with(vcx, |state, _| state.paths().data_dir.clone());
        Config::update(&data, |config| {
            config.profile.speaker_embedding = "nemo-titanet-small".into();
            Ok(())
        })
        .unwrap();
        let effective = Config::load_effective(&data).unwrap().0;
        assert_eq!(effective.profile.speaker_embedding, "nemo-titanet-large");
        state.update(vcx, |state, cx| state.set_config(effective, cx));

        view.update(vcx, |view, cx| {
            view.set_reading_size(ReadingSize::Large, cx);
        });
        vcx.run_until_parked();

        state.read_with(vcx, |state, _| {
            assert_eq!(state.config().appearance.reading_size, ReadingSize::Large);
            assert_eq!(
                state.config().profile.speaker_embedding,
                "nemo-titanet-large"
            );
        });
        let raw = Config::load(&data).unwrap();
        assert_eq!(raw.appearance.reading_size, ReadingSize::Large);
        assert_eq!(raw.profile.speaker_embedding, "nemo-titanet-small");
    }

    #[gpui::test]
    fn a_failed_check_after_download_all_leaves_settings_usable(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let list_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_c = Arc::clone(&list_count);
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("models list") {
                let n = count_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Ok(serde_json::json!({
                        "profile_models": ["acorn"],
                        "models": [{"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "missing", "license_verified": true}]
                    }));
                }
                return Err(CliError::answered("io", "registry temporarily unreadable"));
            }
            Ok(serde_json::json!({"installed": "acorn"}))
        });
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        view.update_in(vcx, |this, window, cx| {
            this.set_page(SettingsPage::SpeechModels, window, cx)
        });
        vcx.run_until_parked();
        view.update_in(vcx, |this, window, cx| {
            this.start_batch_download(window, cx)
        });
        vcx.run_until_parked();

        assert!(!view.read_with(vcx, |this, cx| this.model_actions_busy(cx)));
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("speech-model-list-error");
            assert!(tree.all("transcription-models-ready").is_empty());
        });
    }

    #[gpui::test]
    fn a_profile_switched_elsewhere_during_download_all_reloads_the_config(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let data_for_cli = crate::test_support::test_paths(dir.path()).data_dir;
        std::fs::create_dir_all(&data_for_cli).unwrap();
        let mut initial_cfg = Config::default();
        initial_cfg.profile.asr = "parakeet-tdt-0.6b-v3".into();
        initial_cfg.save(&data_for_cli).unwrap();
        let fp_a = initial_cfg.profile.speech_profile_fingerprint();

        let mut external_cfg = initial_cfg.clone();
        external_cfg.profile.asr = "whisper-small".into();
        let fp_b = external_cfg.profile.speech_profile_fingerprint();
        assert_ne!(fp_a, fp_b);

        let list_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_c = Arc::clone(&list_count);
        let data_c = data_for_cli.clone();
        let fp_a_c = fp_a.clone();
        let fp_b_c = fp_b.clone();
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("models list") {
                let n = count_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Ok(serde_json::json!({
                        "active_speech_profile": { "speech_profile_fingerprint": fp_a_c },
                        "profile_models": ["parakeet-tdt-0.6b-v3"],
                        "models": [{"id": "parakeet-tdt-0.6b-v3", "display_name": "Parakeet", "roles": ["asr"], "state": "missing", "license_verified": true}]
                    }));
                }
                // Simulate external CLI switch A -> B (no watcher) before post-pull confirmation returns.
                let mut switched = Config::load(&data_c).unwrap();
                switched.profile.asr = "whisper-small".into();
                switched.save(&data_c).unwrap();
                return Ok(serde_json::json!({
                    "active_speech_profile": { "speech_profile_fingerprint": fp_b_c },
                    "profile_models": ["whisper-small"],
                    "models": [
                        {"id": "parakeet-tdt-0.6b-v3", "display_name": "Parakeet", "roles": ["asr"], "state": "installed", "license_verified": true},
                        {"id": "whisper-small", "display_name": "Whisper Small", "roles": ["asr"], "state": "missing", "license_verified": true}
                    ]
                }));
            }
            Ok(serde_json::json!({"installed": "parakeet-tdt-0.6b-v3"}))
        });

        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), initial_cfg, cli);
        view.update_in(vcx, |this, window, cx| {
            this.set_page(SettingsPage::SpeechModels, window, cx)
        });
        vcx.run_until_parked();
        view.update_in(vcx, |this, window, cx| {
            this.start_batch_download(window, cx)
        });
        vcx.run_until_parked();

        // The check saw fp_b != fp_a: nothing is called ready, and the config is
        // read again without a window activation.
        view.read_with(vcx, |this, cx| {
            assert!(!this.model_actions_busy(cx));
            assert_eq!(state.read(cx).config().profile.asr, "whisper-small");
        });
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("transcription-models-ready").is_empty());
        });
    }

    #[gpui::test]
    fn ready_is_hidden_on_a_catalog_error_and_on_a_newly_missing_dependency(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, view, vcx) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        view.update_in(vcx, |this, window, cx| {
            this.set_page(SettingsPage::SpeechModels, window, cx)
        });
        vcx.run_until_parked();
        let fp = state.read_with(vcx, |s, _| s.config().profile.speech_profile_fingerprint());

        // Everything is there.
        vcx.update(|_, cx| {
                let list = parse_models_list(&serde_json::json!({
                    "active_speech_profile": { "speech_profile_fingerprint": fp },
                    "profile_models": ["acorn"],
                    "models": [{"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "installed", "license_verified": true}]
                }));
                state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
        });

        // Catalog error arrives: must render catalog error and NEVER simultaneously render Done.
        state.update(vcx, |s, cx| {
            s.model_catalog().update(cx, |c, cx| {
                c.set_error_for_tests("disk read failed".into(), cx)
            });
        });
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("speech-model-list-error");
            assert!(tree.all("transcription-download-result").is_empty());
            assert!(tree.all("transcription-models-ready").is_empty());
        });

        // Recovery with same fingerprint but newly missing live_model dependency clears stale Done.
        let missing_live = parse_models_list(&serde_json::json!({
            "active_speech_profile": { "speech_profile_fingerprint": fp },
            "profile_models": ["acorn", "acorn-live"],
            "models": [
                {"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "installed", "license_verified": true},
                {"id": "acorn-live", "display_name": "Acorn Live", "roles": ["live"], "state": "missing", "license_verified": true}
            ]
        }));
        state.update(vcx, |s, cx| {
            s.model_catalog()
                .update(cx, |c, cx| c.set_list_for_tests(missing_live, cx));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("transcription-download-all");
            assert!(tree.all("transcription-download-result").is_empty());
            assert!(tree.all("transcription-models-ready").is_empty());
        });
    }

    #[gpui::test]
    fn pull_survives_closing_settings_and_deduplicates_picker_progress(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let gate_c = Arc::clone(&gate);
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("models pull")
                && let Some(rx) = gate_c.lock().unwrap().take()
            {
                let _ = rx.recv();
            }
            Ok(serde_json::json!({
                "models": [
                    {"id": "acorn-asr", "display_name": "Acorn ASR", "roles": ["asr"], "state": "missing", "license_verified": true},
                    {"id": "acorn-vad", "display_name": "Acorn VAD", "roles": ["vad"], "state": "missing", "license_verified": true}
                ],
                "profile_models": ["acorn-asr", "acorn-vad"]
            }))
        });
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        view.update_in(vcx, |this, window, cx| {
            this.set_page(SettingsPage::SpeechModels, window, cx)
        });
        vcx.run_until_parked();

        // Start "Download and use" on ASR: render_model_switch("asr") shows progress, NOT speech_model_status.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.request_model(
                    "acorn-asr".into(),
                    Some("asr".into()),
                    cx.focus_handle(),
                    window,
                    cx,
                );
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("asr-model-switching");
            assert!(
                tree.all("transcription-download-progress").is_empty(),
                "ASR picker pull must not duplicate progress in render_speech_model_status"
            );
        });

        // Close Settings window while pull is in flight: catalog keeps pull alive!
        vcx.update(|window, _| window.remove_window());
        assert!(state.read_with(vcx, |s, cx| {
            s.model_catalog().read(cx).any_pull_in_progress()
        }));

        // Reopen Settings on the same AppState and cancel through the catalog.
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(broscribe_platform::fakes::FakeSystemInfo::default()),
        };
        let reopened = cx.add_window(|window, cx| {
            SettingsView::open_for_test(state.clone(), deps, SettingsPage::General, window, cx)
        });
        reopened
            .update(cx, |this, window, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                assert!(this.model_actions_busy(cx));
                this.cancel_pull("acorn-asr", cx);
            })
            .unwrap();
        release_tx.send(()).unwrap();
        cx.run_until_parked();
        assert!(!state.read_with(cx, |s, cx| {
            s.model_catalog().read(cx).any_pull_in_progress()
        }));
    }

    #[gpui::test]
    fn transcription_language_picker_reorders_live_and_keeps_model_warning(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.profile.asr = "parakeet-en".into();
        cfg.default_language = Some("fr".into());
        let listing = serde_json::json!({
            "models": [
                {
                    "id": "parakeet-en",
                    "display_name": "Parakeet English",
                    "roles": ["asr"],
                    "languages": ["en"],
                    "state": "installed",
                    "active_for": ["asr"],
                    "license": "CC-BY-4.0",
                    "license_verified": true,
                    "platform_supported": true
                }
            ],
            "profiles": [
                {
                    "id": "parakeet-en",
                    "description": "Parakeet English",
                    "asr": "parakeet-en",
                    "languages": ["en"],
                    "active": true
                }
            ]
        });
        let list_for_cli = listing.clone();
        let cli = TestCli::fake(move |req, _| {
            if req.full_joined().contains("models list") {
                return Ok(list_for_cli.clone());
            }
            Ok(serde_json::json!({}))
        });
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), cfg, cli);
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechAndVoices, window, cx);
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });
        visual.run_until_parked();

        // Update preferred_languages live and verify the warning stays and the picker reorders.
        state.update(visual, |s, cx| {
            let mut next = s.config().clone();
            next.set_preferred_languages(["fr", "ja"]).unwrap();
            s.set_config(next, cx);
        });
        visual.run_until_parked();

        let trigger = visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, warning) = tree.read(tree.find("settings-language-support"));
            assert!(
                warning.contains("doesn’t list Français · French"),
                "expected SET-F25 warning to survive P6-2: {warning:?}"
            );
            let picker_ix = tree.find("settings-language-picker");
            assert_eq!(tree.nodes[picker_ix].name, "Meeting language");
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ComboBox)
                        && node.value() == Some("Français · French")
                })
                .expect("settings-language-picker ComboBox")
                .bounds()
        });
        visual.simulate_click(
            gpui::point(trigger.center().x, trigger.top() + gpui::px(12.)),
            Default::default(),
        );
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list_ix = tree
                .nodes
                .iter()
                .position(|node| node.role == "List" && node.name == "Meeting language")
                .expect("open settings language list");
            let items: Vec<_> = tree
                .subtree(list_ix)
                .into_iter()
                .filter(|&ix| tree.nodes[ix].role == "ListItem")
                .map(|ix| {
                    (
                        tree.nodes[ix].name.clone(),
                        tree.nodes[ix].description.clone(),
                    )
                })
                .collect();
            assert_eq!(items[0], ("Automatic".into(), String::new()));
            assert_eq!(
                items[1],
                ("Français · French".into(), "In Your languages".into())
            );
            assert_eq!(
                items[2],
                ("日本語 · Japanese".into(), "In Your languages".into())
            );
            assert_eq!(items[3].1, "");
        });
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.language
                    .update(cx, |input, cx| input.set_value("yue-Hant", window, cx));
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, warning) = tree.read(tree.find("settings-language-support"));
            assert!(
                warning.contains("doesn’t list yue-Hant."),
                "expected custom tag in SET-F25 warning instead of Other language: {warning:?}"
            );
        });
    }

    #[gpui::test]
    fn p4_6c_speech_and_voices_enter_saves_word_keeps_hotword_note_and_updates_placeholder(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.profile.asr = "parakeet-en".into();
        let listing = serde_json::json!({
            "models": [
                {
                    "id": "parakeet-en",
                    "display_name": "Parakeet English",
                    "roles": ["asr"],
                    "languages": ["en"],
                    "accepts_hotwords": false,
                    "state": "installed",
                    "active_for": ["asr"],
                    "license": "CC-BY-4.0",
                    "license_verified": true,
                    "platform_supported": true
                },
                {
                    "id": "clover-asr",
                    "display_name": "Clover Voice",
                    "roles": ["asr"],
                    "languages": ["en"],
                    "accepts_hotwords": true,
                    "state": "available",
                    "license": "MIT",
                    "license_verified": true,
                    "platform_supported": true
                }
            ],
            "profiles": [
                {
                    "id": "parakeet-en",
                    "description": "Parakeet English",
                    "asr": "parakeet-en",
                    "languages": ["en"],
                    "active": true
                },
                {
                    "id": "clover-asr",
                    "description": "Clover Voice",
                    "asr": "clover-asr",
                    "languages": ["en"]
                }
            ]
        });
        let list_for_cli = listing.clone();
        let cli = TestCli::fake(move |req, _| {
            let joined = req.full_joined();
            if joined.contains("models list") {
                return Ok(list_for_cli.clone());
            }
            Ok(serde_json::json!({}))
        });
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), cfg, cli);
        visual.simulate_resize(gpui::size(px(1000.), px(900.)));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechAndVoices, window, cx);
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
                this.page_scroll
                    .scroll_to_top_of_item(SpeechAndVoicesCard::WordList.scroll_index());
                let words = this.words.clone();
                words.focus_handle(cx).focus(window, cx);
                words.update(cx, |input, cx| input.set_value("Juniper", window, cx));
            });
        });
        visual.run_until_parked();
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();

        visual.update(|window, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(Config::load(data_dir).unwrap().hotwords, ["Juniper"]);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("settings-word-model"))
                    .1
                    .contains("Parakeet English doesn’t use your word list. Clover Voice does.")
            );
            assert_eq!(tree.read(tree.find("settings-saved-word-0")).1, "Juniper");
            assert_eq!(
                tree.read(tree.find("settings-word-count")).1,
                "1 word saved"
            );
            assert_eq!(tree.read(tree.find("status-word-list")).1, "1 word added.");
            assert_eq!(view.read(cx).words.read(cx).value(), "");
        });

        // A pasted list is one word per item, and none is taken for a comment.
        for (pasted, saved) in [
            (
                "Acorn Labs\nKite, Quill;Juniper\u{2028}#ops\tInfra",
                "5 words added.",
            ),
            ("Kite, #OPS", "Already in the word list."),
        ] {
            visual.update(|window, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(pasted.into()));
                let words = view.read(cx).words.clone();
                words.focus_handle(cx).focus(window, cx);
            });
            visual.simulate_keystrokes("secondary-v enter");
            visual.run_until_parked();
            visual.update(|window, cx| {
                let data_dir = &state.read(cx).paths().data_dir;
                assert_eq!(
                    Config::load(data_dir).unwrap().hotwords,
                    ["Juniper", "Acorn Labs", "Kite", "Quill", "#ops", "Infra"]
                );
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("status-word-list")).1, saved);
            });
        }

        visual.update(|window, cx| {
            crate::i18n::apply_locale(crate::i18n::Locale::PtBr, cx);
            window.refresh();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let pt_placeholder = crate::i18n::t_in(
                crate::i18n::Locale::PtBr,
                crate::i18n::Key::SettingsSpeechWordPlaceholder,
            );
            assert!(
                tree.nodes.iter().any(|node| node.name == pt_placeholder),
                "expected localized PT-BR words placeholder {pt_placeholder:?}"
            );
            crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx);
        });
    }

    #[gpui::test]
    fn p4_6c_calendars_in_meetings_toggles_invitees_and_opens_notifications(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        visual.simulate_resize(gpui::size(px(1200.), px(900.)));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Calendars, window, cx)
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let scroll = view.read(cx).page_scroll.clone();
            scroll.set_offset(gpui::point(px(0.), -scroll.max_offset().y));
            window.refresh();
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-calendars-in-meetings-heading"))
                    .1,
                "In meetings"
            );
        });
        crate::ui::kit::dialog_gate::click(visual, "settings-calendar-invitees", Role::Switch);
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir)
                    .unwrap()
                    .calendar
                    .use_invitees_for_suggestions,
                Some(false)
            );
        });
        crate::ui::kit::dialog_gate::click(
            visual,
            "settings-calendar-open-notifications",
            Role::Button,
        );
        visual.update(|_, cx| {
            assert_eq!(view.read(cx).window_page, SettingsPage::Notifications);
        });
    }

    /// Clicks the element `selector` names without running background
    /// work, so a child the click starts has not run yet.
    fn click_without_running(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.update(|window, cx| {
            for input in [
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    position: at,
                    modifiers: gpui::Modifiers::none(),
                    button: gpui::MouseButton::Left,
                    click_count: 1,
                    first_mouse: false,
                }),
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    position: at,
                    modifiers: gpui::Modifiers::none(),
                    button: gpui::MouseButton::Left,
                    click_count: 1,
                }),
            ] {
                window.dispatch_event(input, cx);
            }
        });
    }

    /// A browser sign-in started on the Calendars page is cancelled, under
    /// its own attempt, when the user opens another page or leaves Settings.
    #[gpui::test]
    fn leaving_calendars_or_settings_cancels_its_running_sign_in(cx: &mut TestAppContext) {
        for leave_settings in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("args.log");
            let log_for_fake = log.clone();
            let cli = TestCli::fake(move |req, _| {
                crate::test_support::append_log_line(&log_for_fake, &req.full_joined());
                let joined = req.joined();
                if joined.contains("integrations cancel-login google") {
                    Ok(serde_json::json!({"cancelled": true}))
                } else if joined.contains("integrations login google") {
                    crate::test_support::cli_result_raw(
                        1,
                        br#"{"error":{"code":"login_cancelled","message":"Nothing from it was saved"}}"#,
                    )
                } else if joined.contains("integrations status") {
                    Ok(serde_json::json!({
                        "integrations": [{
                            "integration": "google",
                            "configured": true,
                            "state": {"status": "signed_out"}
                        }]
                    }))
                } else {
                    Ok(serde_json::json!({}))
                }
            });
            let (_, view, cx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
            cx.simulate_resize(gpui::size(px(1200.), px(2400.)));
            view.update_in(cx, |this, window, cx| {
                this.set_page(SettingsPage::Calendars, window, cx)
            });
            cx.run_until_parked();
            crate::ui::kit::dialog_gate::draw(cx);
            // Linux and Windows show direct sign-in without a disclosure.
            if let Some(advanced) = cx.debug_bounds("integrations-advanced") {
                cx.simulate_click(advanced.center(), gpui::Modifiers::none());
                crate::ui::kit::dialog_gate::draw(cx);
            }
            click_without_running(cx, "integration-login-google");
            view.update_in(cx, |this, window, cx| {
                if leave_settings {
                    this.on_leave_embedded(window, cx);
                } else {
                    this.set_page(SettingsPage::AiTools, window, cx);
                }
            });
            cx.run_until_parked();

            let log = std::fs::read_to_string(&log).unwrap();
            let login = log
                .lines()
                .find(|line| line.contains("integrations login google --attempt "))
                .expect("the sign-in started");
            let attempt = login.rsplit(' ').next().unwrap();
            let cancel = format!("integrations cancel-login google --attempt {attempt}");
            assert_eq!(
                log.lines().filter(|line| line.ends_with(&cancel)).count(),
                1,
                "leave Settings: {leave_settings}\n{log}"
            );
        }
    }

    #[gpui::test]
    fn p4_6c_notifications_renders_d5_always_on_disk_and_persists_lead_and_switches(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        visual.simulate_resize(gpui::size(px(1200.), px(1200.)));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Notifications, window, cx)
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("notif-system-status");
            assert_eq!(
                tree.read(tree.find("notif-actions-due-title")).1,
                "One of your actions is due or overdue"
            );
            assert_eq!(
                tree.read(tree.find("notif-low-disk-state")).1,
                "Low disk space · Always on"
            );
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.role == "Switch" && node.name.contains("Low disk space"))
            );
        });

        for (id, check) in [
            (
                "notif-meeting-started-switch",
                Box::new(|n: &broscribe_core::config::NotificationsSettings| !n.meeting_started_ask)
                    as Box<dyn Fn(&broscribe_core::config::NotificationsSettings) -> bool>,
            ),
            (
                "notif-actions-due-switch",
                Box::new(|n| !n.actions_due_today),
            ),
            ("notif-sound-switch", Box::new(|n| !n.sound)),
            (
                "notif-show-title-switch",
                Box::new(|n| !n.show_meeting_title),
            ),
        ] {
            visual.update(|window, cx| {
                let scroll = view.read(cx).page_scroll.clone();
                if id == "notif-sound-switch" || id == "notif-show-title-switch" {
                    scroll.set_offset(gpui::point(px(0.), -scroll.max_offset().y));
                } else {
                    scroll.set_offset(gpui::point(px(0.), px(0.)));
                }
                window.refresh();
            });
            crate::ui::kit::dialog_gate::click(visual, id, Role::Switch);
            visual.update(|_, cx| {
                let data_dir = &state.read(cx).paths().data_dir;
                let saved = Config::load(data_dir).unwrap().notifications;
                assert!(check(&saved), "switch {id} failed to persist");
            });
        }

        // Scroll back to calendar lead picker, choose "5 min before", toggle calendar switch Off -> On.
        visual.update(|window, cx| {
            view.read(cx)
                .page_scroll
                .set_offset(gpui::point(px(0.), px(0.)));
            window.refresh();
        });
        crate::ui::kit::dialog_gate::click(visual, "notif-calendar-lead", Role::ComboBox);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let options: Vec<&str> = tree
                .nodes
                .iter()
                .filter(|node| node.role == "ListItem")
                .map(|node| node.name.as_str())
                .collect();
            assert_eq!(options, ["At start time", "1 min before", "5 min before"]);
        });
        let five_min = visual
            .debug_bounds("option-row-box-2")
            .expect("5 min before option row bounds")
            .center();
        visual.simulate_click(five_min, gpui::Modifiers::none());
        visual.run_until_parked();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir)
                    .unwrap()
                    .notifications
                    .calendar_lead_minutes,
                Some(5)
            );
            assert_eq!(view.read(cx).calendar_lead_last, 5);
        });

        crate::ui::kit::dialog_gate::click(visual, "notif-calendar-switch", Role::Switch);
        visual.update(|window, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir)
                    .unwrap()
                    .notifications
                    .calendar_lead_minutes,
                None
            );
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            let lead = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ComboBox)
                        && node
                            .path()
                            .last()
                            .is_some_and(|p| p.to_string() == "notif-calendar-lead")
                })
                .expect("notif-calendar-lead ComboBox when disabled");
            assert_eq!(lead.disabled(), Some(true));
        });

        crate::ui::kit::dialog_gate::click(visual, "notif-calendar-switch", Role::Switch);
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir)
                    .unwrap()
                    .notifications
                    .calendar_lead_minutes,
                Some(5)
            );
        });
    }

    #[gpui::test]
    fn p4_6c_privacy_badges_hydrate_on_direct_entry_and_distinguish_loopback_and_cloud(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut cloud_cfg = Config::default();
        cloud_cfg.providers.insert(
            "remote".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("https://api.example.com/v1".into()),
                model: Some("example-model".into()),
                ..Default::default()
            },
        );
        let log_path = dir.path().join("args.log");
        let mode_file = dir.path().join("privacy_mode");
        std::fs::write(&mode_file, "cloud").unwrap();
        let cli = {
            let log_path = log_path.clone();
            let mode_file = mode_file.clone();
            TestCli::fake(move |req, _| {
                let full = req.full_joined();
                crate::test_support::append_log_line(&log_path, &full);
                let mode = std::fs::read_to_string(&mode_file).unwrap_or_default();
                let mode = mode.trim();
                if full.contains("providers list") {
                    return Ok(serde_json::json!({"providers": [
                        {
                            "id": "remote",
                            "name": "Example AI",
                            "runtime": "openai-compatible-http",
                            "purpose": "llm",
                            "enabled": true,
                            "consented": true,
                            "location": "cloud",
                            "has_key": true
                        }
                    ]}));
                }
                if full.contains("agents status") {
                    let link_state = if mode == "skill" { "missing" } else { "ours" };
                    let skills = if matches!(mode, "skill" | "both") {
                        serde_json::json!([{
                            "target": "claude",
                            "path": "/synthetic/.claude",
                            "state": "current"
                        }])
                    } else {
                        serde_json::json!([])
                    };
                    return Ok(serde_json::json!({
                        "cli": {"path": "/synthetic/bin/broscribe", "link": {"state": link_state, "path": "/synthetic/link"}},
                        "agents": [],
                        "skills": skills,
                        "mcp": {"enabled": mode == "cloud"}
                    }));
                }
                if full.contains("integrations status") {
                    return Ok(serde_json::json!({
                        "integrations": if mode == "cloud" {
                            serde_json::json!([{
                                "integration": "google",
                                "configured": true,
                                "state": {"generation": 1, "selection_generation": 1, "status": "active", "native_calendar_ids": []}
                            }])
                        } else {
                            serde_json::json!([{
                                "integration": "system-calendar",
                                "configured": true,
                                "state": {"generation": 1, "status": "active", "native_calendar_ids": []},
                                "system_calendar": {"authorization": "granted", "helper_required": false, "calendars": []}
                            }])
                        }
                    }));
                }
                if full.contains("update status") {
                    return Ok(serde_json::json!({
                        "settings": {"enabled": mode == "cloud", "feed_configured": true, "trusted_keys": 1},
                        "update": {"state": if mode == "cloud" { "idle" } else { "off" }},
                        "agent": {"running": true},
                        "runner": null
                    }));
                }
                Ok(serde_json::json!({"models": [], "profiles": []}))
            })
        };

        let (state, view, visual) = settings_root_window_with(cx, dir.path(), cloud_cfg, cli);
        visual.simulate_resize(gpui::size(px(1200.), px(900.)));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Privacy, window, cx)
            });
        });
        visual.run_until_parked();

        let log = cli_log(dir.path());
        for cmd in [
            "providers list",
            "agents status",
            "integrations status",
            "update status",
        ] {
            assert!(
                log.contains(cmd),
                "direct Privacy open must reload {cmd}: {log}"
            );
        }
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("privacy-badge-providers")).1,
                "Cloud AI · On"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-tools")).1,
                "AI tools · On"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-calendars")).1,
                "Calendars · Connected"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-updates")).1,
                "Updates · Automatic"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-downloads")).1,
                "Model downloads · When you ask"
            );
        });

        // Switch to loopback Ollama + command-only agent + local calendar + updates off.
        std::fs::write(&mode_file, "local").unwrap();
        let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
        let (local_cfg, ()) = Config::update(&data_dir, |cfg| {
            cfg.providers.get_mut("remote").unwrap().base_url =
                Some("http://127.0.0.1:11434/v1".into());
            Ok(())
        })
        .unwrap();
        visual.update(|window, cx| {
            state.update(cx, |s, cx| s.set_config(local_cfg, cx));
            view.update(cx, |this, cx| {
                this.refresh_page_data(SettingsPage::Privacy, cx)
            });
            window.refresh();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("privacy-badge-providers")).1,
                "Cloud AI · Off"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-tools")).1,
                "AI tools · Command only"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-calendars")).1,
                "Calendars · This computer only"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-updates")).1,
                "Updates · Off"
            );
        });

        // Skill only and Command and skill are also distinguished accurately.
        for (mode, expected) in [
            ("skill", "AI tools · Skill only"),
            ("both", "AI tools · Command and skill"),
        ] {
            std::fs::write(&mode_file, mode).unwrap();
            visual.update(|window, cx| {
                view.update(cx, |this, cx| {
                    this.refresh_page_data(SettingsPage::Privacy, cx)
                });
                window.refresh();
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("privacy-badge-tools")).1, expected);
            });
        }
    }

    #[gpui::test]
    fn p4_6c_about_shows_facts_omits_signing_shows_mismatches_expands_licences_and_k51(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::about::{
            FakeAboutReader, INVENTORY_FILE, InspectedInstallation, LICENCE_FILE, LocationNote,
            NOTICES_FILE, Packaging, SealState, SignatureFacts, SignatureKind, collect_about,
        };
        use broscribe_platform::update::BUILD_INFO_FILE;

        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join("install");
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::write(
            install_dir.join(BUILD_INFO_FILE),
            serde_json::json!({
                "schema": 1, "product": "BroScribe", "version": "9.9.9", "build": 42, "target": "aarch64-apple-darwin"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(install_dir.join(LICENCE_FILE), "synthetic licence").unwrap();
        std::fs::write(install_dir.join(NOTICES_FILE), "synthetic notices").unwrap();
        std::fs::write(
            install_dir.join(INVENTORY_FILE),
            serde_json::json!({
                "schema": 1, "target": "synthetic-target", "complete": false,
                "unresolved": ["synthetic-c 1.0.0: no text"],
                "packages": [
                    { "name": "synthetic-a", "version": "1.0.0", "license": "MIT" },
                    { "name": "synthetic-c", "version": "1.0.0", "license": null },
                ],
                "native": [],
            })
            .to_string(),
        )
        .unwrap();
        let facts = collect_about(
            crate::views::about::APP_VERSION,
            InspectedInstallation {
                packaging: Packaging::InstallFolder,
                resources: Some(install_dir),
                location_notes: vec![LocationNote::Temporary],
                bundle: None,
                signature: SignatureFacts::without_notarization(
                    SignatureKind::ManifestOnly,
                    SealState::NotChecked,
                ),
                translated: Some(false),
            },
        );

        let log_path = dir.path().join("args.log");
        let cli = {
            let log_path = log_path.clone();
            TestCli::fake(move |req, _| {
                let full = req.full_joined();
                crate::test_support::append_log_line(&log_path, &full);
                if full.contains("diagnostics") {
                    return Ok(serde_json::json!({
                        "report": "synthetic-diagnostics-report"
                    }));
                }
                Ok(serde_json::json!({}))
            })
        };
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let daemon = visual.update(|_, cx| {
            crate::daemon::DaemonClient::detached(
                crate::test_support::FakeTransport::silent_ok(serde_json::Value::Null),
                cx,
            )
        });
        visual.simulate_resize(gpui::size(px(1440.), px(900.)));
        visual.update(|window, cx| {
            state.update(cx, |s, cx| s.attach_daemon(daemon.clone(), cx));
            daemon.update(cx, |d, cx| {
                d.incompatible_agent = Some(Some(1));
                cx.notify();
            });
            view.update(cx, |this, cx| {
                this.set_about_reader_for_test(Arc::new(FakeAboutReader::new(facts.clone())), cx);
                this.set_page(SettingsPage::About, window, cx);
            });
        });
        visual.run_until_parked();

        // K51: opening About never runs diagnostics automatically.
        assert!(!cli_log(dir.path()).contains("diagnostics"));

        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("about-architecture");
            assert_eq!(
                tree.read(tree.find("about-translation")).1,
                "Translation: Running natively"
            );
            assert_eq!(tree.read(tree.find("about-build")).1, "Build: 42");
            assert!(
                tree.read(tree.find("about-installation"))
                    .1
                    .contains("Install folder")
            );
            assert!(tree.all("about-signing").is_empty());
            assert!(tree.all("about-notarization").is_empty());
            tree.find("about-mismatch-0");
            assert_eq!(tree.nodes[tree.find("about-agent-protocol")].role, "Alert");
            tree.find("about-licences");
            tree.find("about-licences-incomplete");
            assert!(tree.all("about-licence-0").is_empty());
        });

        visual.update(|window, cx| {
            view.read(cx).page_scroll.scroll_to_top_of_item(2);
            window.refresh();
        });
        click_button(visual, "about-licence-toggle");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("about-licence-0");
            view.read(cx).page_scroll.scroll_to_top_of_item(5);
            window.refresh();
        });
        click_button(visual, "settings-copy-diagnostics");
        assert!(cli_log(dir.path()).contains("diagnostics"));
    }

    #[gpui::test]
    fn p4_6c_secondary_settings_render_in_pt_br_and_fr_fr(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        for locale in [crate::i18n::Locale::PtBr, crate::i18n::Locale::FrFr] {
            visual.update(|_, cx| {
                crate::i18n::apply_locale(locale, cx);
            });
            for (page, heading_id, key) in [
                (
                    SettingsPage::SpeechAndVoices,
                    "settings-word-list",
                    crate::i18n::Key::SettingsSpeechWordListHeading,
                ),
                (
                    SettingsPage::Calendars,
                    "settings-calendars-in-meetings-heading",
                    crate::i18n::Key::SettingsCalendarsInMeetingsHeading,
                ),
                (
                    SettingsPage::Notifications,
                    "settings-notif-when-heading",
                    crate::i18n::Key::SettingsNotificationsWhenHeading,
                ),
                (
                    SettingsPage::Privacy,
                    "privacy-local",
                    crate::i18n::Key::SettingsPrivacyLocalHeading,
                ),
                (
                    SettingsPage::About,
                    "about-build-heading",
                    crate::i18n::Key::SettingsAboutBuildHeading,
                ),
            ] {
                visual.update(|window, cx| {
                    view.update(cx, |this, cx| this.set_page(page, window, cx));
                });
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert_eq!(
                        tree.read(tree.find(heading_id)).1,
                        crate::i18n::t_in(locale, key),
                        "{locale:?} {page:?}"
                    );
                });
            }
        }
        visual.update(|_, cx| {
            crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx);
        });
    }

    #[gpui::test]
    fn p4_6c_privacy_failed_refresh_replaces_stale_badges_with_unknown(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let fail_flag = dir.path().join("fail_refresh");
        let native_err_flag = dir.path().join("native_helper_err");
        let native_signed_out_flag = dir.path().join("native_signed_out");
        let fail_for_cli = fail_flag.clone();
        let native_err_for_cli = native_err_flag.clone();
        let native_out_for_cli = native_signed_out_flag.clone();
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            let failing = fail_for_cli.exists();
            if full.contains("integrations status") {
                if failing {
                    return Err(crate::jobs::CliError::new("failed", "synthetic error"));
                }
                if native_err_for_cli.exists() {
                    let status = if native_out_for_cli.exists() {
                        "signed_out"
                    } else {
                        "active"
                    };
                    return Ok(serde_json::json!({
                        "integrations": [{
                            "integration": "system-calendar",
                            "configured": true,
                            "state": {"generation": 1, "selection_generation": 1, "status": status, "native_calendar_ids": []},
                            "helper_error": {"code": "helper_required", "message": "synthetic helper missing"}
                        }]
                    }));
                }
                return Ok(serde_json::json!({
                    "integrations": [{
                        "integration": "google",
                        "configured": true,
                        "state": {"generation": 1, "selection_generation": 1, "status": "active", "native_calendar_ids": []}
                    }]
                }));
            }
            if full.contains("update status") {
                if failing {
                    return Err(crate::jobs::CliError::new("failed", "synthetic error"));
                }
                return Ok(serde_json::json!({
                    "settings": {"enabled": true, "feed_configured": true, "trusted_keys": 1},
                    "update": {"state": "idle"},
                    "agent": {"running": true},
                    "runner": null
                }));
            }
            Ok(serde_json::json!({"providers": [], "models": [], "profiles": []}))
        });

        let (_state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.simulate_resize(gpui::size(px(1200.), px(900.)));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Privacy, window, cx)
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("privacy-badge-calendars")).1,
                "Calendars · Connected"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-updates")).1,
                "Updates · Automatic"
            );
        });

        std::fs::write(&fail_flag, b"1").unwrap();
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.refresh_page_data(SettingsPage::Privacy, cx)
            });
            window.refresh();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("privacy-badge-calendars")).1,
                "Calendars · Unknown"
            );
            assert_eq!(
                tree.read(tree.find("privacy-badge-updates")).1,
                "Updates · Unknown"
            );
        });

        // Astra M4: opted-in native calendar with helper_error shows Unknown; signed_out with helper_error stays Off.
        std::fs::remove_file(&fail_flag).unwrap();
        std::fs::write(&native_err_flag, b"1").unwrap();
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.refresh_page_data(SettingsPage::Privacy, cx)
            });
            window.refresh();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("privacy-badge-calendars")).1,
                "Calendars · Unknown"
            );
        });

        std::fs::write(&native_signed_out_flag, b"1").unwrap();
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.refresh_page_data(SettingsPage::Privacy, cx)
            });
            window.refresh();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("privacy-badge-calendars")).1,
                "Calendars · Off"
            );
        });
    }

    #[gpui::test]
    fn p4_6c_about_retry_shows_loading_and_hero_licences_scrolls_focuses_and_uses_fr_nbsp(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::about::{
            FakeAboutReader, INVENTORY_FILE, InspectedInstallation, LICENCE_FILE, Packaging,
            SealState, SignatureFacts, SignatureKind, collect_about,
        };
        use broscribe_platform::update::BUILD_INFO_FILE;

        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join("install");
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::write(
            install_dir.join(BUILD_INFO_FILE),
            serde_json::json!({
                "schema": 1, "product": "BroScribe", "version": crate::views::about::APP_VERSION,
                "build": 77, "target": "aarch64-apple-darwin"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(install_dir.join(LICENCE_FILE), "synthetic licence").unwrap();
        std::fs::write(
            install_dir.join(INVENTORY_FILE),
            serde_json::json!({
                "schema": 1, "target": "synthetic-target", "complete": true,
                "unresolved": [],
                "packages": [{ "name": "synthetic-a", "version": "1.0.0", "license": "MIT" }],
                "native": []
            })
            .to_string(),
        )
        .unwrap();
        let facts = collect_about(
            crate::views::about::APP_VERSION,
            InspectedInstallation {
                packaging: Packaging::InstallFolder,
                resources: Some(install_dir),
                location_notes: vec![],
                bundle: None,
                signature: SignatureFacts::without_notarization(
                    SignatureKind::ManifestOnly,
                    SealState::NotChecked,
                ),
                translated: Some(false),
            },
        );

        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        let daemon = visual.update(|_, cx| {
            crate::daemon::DaemonClient::detached(
                crate::test_support::FakeTransport::silent_ok(serde_json::Value::Null),
                cx,
            )
        });
        visual.simulate_resize(gpui::size(px(1000.), px(600.)));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_about_reader_for_test(
                    Arc::new(FakeAboutReader::failing("synthetic failure")),
                    cx,
                );
                this.set_page(SettingsPage::About, window, cx);
            });
        });
        visual.run_until_parked();

        // Astra M6 / Neon N1: attaching daemon while About is open observes protocol mismatch without calling load_about_facts.
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("about-unavailable");
            assert!(tree.all("about-agent-protocol").is_empty());
            state.update(cx, |s, cx| s.attach_daemon(daemon.clone(), cx));
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            daemon.update(cx, |d, cx| {
                d.incompatible_agent = Some(Some(1));
                cx.notify();
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.nodes[tree.find("about-agent-protocol")].role, "Alert");
            daemon.update(cx, |d, cx| {
                d.incompatible_agent = None;
                cx.notify();
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("about-agent-protocol").is_empty());
            daemon.update(cx, |d, cx| {
                d.incompatible_agent = Some(Some(1));
                cx.notify();
            });
            // Astra Minor #4: setup failure notice renders on About Hero.
            view.update(cx, |this, cx| {
                this.setting_notices.insert(
                    "setup",
                    SettingNotice::Failed(Key::SettingsGeneralSetupOpenFailed),
                );
                this.about_reader = Arc::new(FakeAboutReader::new(facts.clone()));
                cx.notify();
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("status-setup");
        });
        click_button(visual, "about-unavailable-retry");
        // Actually run load_about_facts cleanly before settling to observe about-loading right after reset.
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.about_facts = Some(Err(broscribe_core::Error::Internal(
                    "synthetic failure".into(),
                )));
                this.load_about_facts(cx);
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("about-loading");
            assert_eq!(tree.nodes[tree.find("about-agent-protocol")].role, "Alert");
        });
        visual.run_until_parked();

        // Clicking Hero Third-party licenses without ThirdPartyNotices expands counts, scrolls, and focuses.
        click_button(visual, "settings-licences");
        for _ in 0..2 {
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            });
            visual.run_until_parked();
        }
        visual.update(|window, cx| {
            assert!(view.read(cx).about_licence_counts_open);
            assert!(view.read(cx).about_licences_focus.is_focused(window));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("about-licence-0");

            // Astra N3: French fact_row spoken label uses U+00A0 NBSP before ':'.
            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, build_spoken) = tree.read(tree.find("about-build"));
            assert!(
                build_spoken.contains("\u{00a0}: "),
                "expected French NBSP colon in spoken fact_row: {build_spoken:?}"
            );
            crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx);
        });
    }

    #[gpui::test]
    fn second_transcription_language_choice_blocked_while_first_save_is_in_flight(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.profile.asr = "parakeet-en-fr".into();
        cfg.default_language = Some("en".into());
        cfg.set_preferred_languages(["en", "fr", "pt"]).unwrap();
        let listing = serde_json::json!({
            "models": [{
                "id": "parakeet-en-fr",
                "display_name": "Parakeet EN/FR",
                "roles": ["asr"],
                "languages": ["en", "fr"],
                "state": "installed",
                "active_for": ["asr"],
                "license": "CC-BY-4.0",
                "license_verified": true,
                "platform_supported": true
            }],
            "profiles": [{
                "id": "parakeet-en-fr",
                "description": "Parakeet EN/FR",
                "asr": "parakeet-en-fr",
                "languages": ["en", "fr"],
                "active": true
            }]
        });
        let list_for_cli = listing.clone();
        let cli = TestCli::fake(move |req, _| {
            if req.full_joined().contains("models list") {
                return Ok(list_for_cli.clone());
            }
            Ok(serde_json::json!({}))
        });
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), cfg, cli);
        let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechAndVoices, window, cx);
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });
        visual.run_until_parked();

        // Open the language picker and select French, then before the first write settles
        // attempt to open the picker and select Portuguese.
        let trigger = visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ComboBox) && node.value() == Some("English")
                })
                .expect("settings-language-picker ComboBox")
                .bounds()
        });
        visual.simulate_click(
            gpui::point(trigger.center().x, trigger.top() + gpui::px(12.)),
            Default::default(),
        );
        visual.run_until_parked();
        let fr_center = visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ListItem)
                        && node.label() == Some("Français · French")
                })
                .expect("French option")
                .bounds()
                .center()
        });
        let click_without_parking =
            |visual: &mut gpui::VisualTestContext, pos: gpui::Point<gpui::Pixels>| {
                visual.update(|window, cx| {
                    window.dispatch_event(
                        gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                            position: pos,
                            button: gpui::MouseButton::Left,
                            click_count: 1,
                            ..Default::default()
                        }),
                        cx,
                    );
                    window.dispatch_event(
                        gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                            position: pos,
                            button: gpui::MouseButton::Left,
                            click_count: 1,
                            ..Default::default()
                        }),
                        cx,
                    );
                });
            };
        // Click French without parking so the first config write is in flight.
        click_without_parking(visual, fr_center);
        assert!(view.read_with(visual, |this, _| this.saving.contains("language")));

        // While saving, clicking the picker must not open a second selection for Portuguese.
        let trigger_during_save = visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ComboBox)
                        && node.label() == Some("Meeting language")
                })
                .expect("settings-language-picker while saving")
                .bounds()
        });
        click_without_parking(
            visual,
            gpui::point(
                trigger_during_save.center().x,
                trigger_during_save.top() + gpui::px(12.),
            ),
        );
        let pt_option = visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ListItem)
                        && node.label() == Some("Português · Portuguese")
                })
                .map(|node| node.bounds().center())
        });
        if let Some(pt_center) = pt_option {
            click_without_parking(visual, pt_center);
        }
        assert!(
            pt_option.is_none(),
            "picker must stay disabled while language write is in flight"
        );
        visual.run_until_parked();
        assert_eq!(
            Config::load(&data_dir).unwrap().default_language.as_deref(),
            Some("fr")
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(view.read(cx).language.read(cx).value().as_ref(), "fr");
            assert!(tree.all("settings-language-support").is_empty());
        });

        // A failed write still rolls back both the selected language and unsupported warning.
        std::fs::remove_file(data_dir.join("config.toml")).unwrap();
        std::fs::create_dir_all(data_dir.join("config.toml")).unwrap();
        let trigger_after = visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ComboBox)
                        && node.label() == Some("Meeting language")
                })
                .expect("settings-language-picker after save")
                .bounds()
        });
        visual.simulate_click(
            gpui::point(
                trigger_after.center().x,
                trigger_after.top() + gpui::px(12.),
            ),
            Default::default(),
        );
        visual.run_until_parked();
        let pt_center = visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(gpui::Role::ListItem)
                        && node.label() == Some("Português · Portuguese")
                })
                .expect("Portuguese option")
                .bounds()
                .center()
        });
        visual.simulate_click(pt_center, Default::default());
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(view.read(cx).language.read(cx).value().as_ref(), "fr");
            assert!(tree.all("settings-language-support").is_empty());
        });
    }
}
