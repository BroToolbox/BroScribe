//! Generate / Regenerate inside a meeting (design §4 meeting view, §8.4):
//! the Overview hosts one [`GeneratePanel`] for the summary;
//! the Templates tab has one per template
//! ([`GenerationTarget`]).
//!
//! - Providers come from `broscribe providers list --json`, filtered to LLM
//!   providers that are enabled and consented; consent is never given here
//!   (with none, a button opens Settings → AI providers).
//! - The model picker offers "Configured model (X)" (the provider's `model`
//!   in config) or, for CLI providers without one, "Provider default"; then
//!   the list `broscribe providers models <id> --json` returned, fetched when
//!   the provider is chosen and cached in [`AppState`] for the app session,
//!   keyed by the provider and its config (consent, endpoint, model), so a
//!   config change refetches; Refresh drops the entry. Choosing another
//!   provider invalidates a list still being fetched for the previous one,
//!   so its late answer never changes the new choice. "Other…" takes free
//!   text checked with [`validate_model_name`]. Options show what an alias
//!   or the provider default resolved to last time (`resolved` and
//!   `default_resolved` in the list, read from the index); after a finished
//!   generation the list is fetched again, keeping the old options shown
//!   until the new one arrives.
//! - Generate hands the run to the app ([`AppState::submit_generation`]),
//!   which reserves it, reads the target's current result from the meeting
//!   file (the run's baseline, returned in its receipt) and runs `broscribe
//!   --json enrich <m> --queue --provider <id> [--model <m>]
//!   [--instructions-stdin]` (a template: `templates run <m> <template> …`)
//!   on the background executor, one at a time; per-run instructions go on
//!   stdin, never in argv. The app's [`crate::generation::GenerationWatcher`]
//!   follows exactly that run (and notifies
//!   when it ends if the user is elsewhere), and the panel follows it through
//!   the app's job events, reading the job from the queue when they move:
//!   "Queued · N jobs ahead", then "Generating with <provider> · <model> ·
//!   m:ss" counted from the job's `updated_at`, repainted by a 1 Hz timer that
//!   runs only while the job is queued or running. A job started elsewhere
//!   (another panel before the view was reopened, the CLI, auto-summaries) is
//!   followed the same way.
//! - A followed run is bound to its own follow token and baseline, not to
//!   the job ID (one per meeting and target, reused by every run): a read
//!   started for an earlier run is dropped, and a result newer than the
//!   baseline ends the run as generated even when the job was queued again
//!   meanwhile. Events can be lost (a dropped agent connection, a lost CLI
//!   answer), so while a run is shown the queue and the meeting file are
//!   read again every few seconds, and when the panel is shown again: the
//!   durable outcome ends it, never an endless "Generating". The outcome
//!   says only what the files show; the model that actually ran is the one
//!   the result records (see the meeting's credit line).
//!   [`GenerateEvent::Finished`] makes the meeting reload.
//! - The summary panel's "Instructions" disclosure is prefilled with the
//!   saved default (`[enrichment] instructions`) the first time it opens; a
//!   changed text applies to that run only (also while the disclosure is
//!   collapsed, which then says so), or is saved with "Save as default"
//!   (`enrich instructions set --stdin`). Collapsing never drops the draft.
//!   A template panel takes optional extra instructions for the run.
//!
//! Mounting: [`crate::views::meeting::MeetingView`] owns the summary panel
//! and renders it at the top of the enrichment tabs; the Templates tab owns
//! the template panels.

use std::collections::HashMap;
use std::ffi::OsString;
#[cfg(test)]
use std::rc::Rc;
use std::time::Duration;

use crate::ui::kit::Button;
use crate::ui::kit::DialogBody as _;
use crate::ui::kit::Input;
use crate::ui::kit::Textarea;
use broscribe_core::config::{
    Config, INSTRUCTIONS_MAX_CHARS, validate_instructions, validate_model_name,
};
use broscribe_core::queue::{JobId, JobState, Queue};
use broscribe_core::{Error, MeetingId, Result};
use chrono::{DateTime, FixedOffset};
use futures::FutureExt as _;
use futures::future::Shared;
use gpui::base::SelectableText;
use gpui::component::ActiveTheme as _;
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState, TextareaState};
use gpui::component::popover::Popover;
use gpui::component::{Sizable as _, WindowExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Div, Entity, EventEmitter, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, rems,
};
use serde_json::Value;

use crate::generation::{
    GenerationTarget, JobRead, PendingJob, TemplateName, WatchedJob, generation_recovery_in,
    missing_result_in, read_job,
};
use crate::i18n::{self, Key, Locale, PluralKey};
use crate::jobs::{ChildKind, CliError, failure_text, sentence};
use crate::state::AppState;
#[cfg(test)]
use crate::state::Route;
use crate::ui::kit::{self, StatusKind, button, status_line};
use crate::ui::select::{OptionItem, Picker};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{heading, text_line, timer_line};
use crate::views::providers::{
    ProviderLocation, ProviderRow, parse_providers, provider_models_command,
};
use crate::views::settings::{args, reload_config};

/// How often the elapsed time of a queued or running job is repainted.
pub const GENERATION_TICK: Duration = Duration::from_secs(1);

// ---- pure helpers (tested) ----

/// The meeting's enrichment job (one per meeting, keyed by its ID).
pub fn enrich_job_id(meeting: &MeetingId) -> JobId {
    GenerationTarget::Summary.job_id(meeting)
}

/// State and error of job `id` in the queue; `None` when there is no such
/// job. Reads `job.json`: background executor only.
pub fn job_state_in(
    queue: Option<&Queue>,
    id: &JobId,
) -> Result<Option<(JobState, Option<String>)>> {
    let Some(queue) = queue else {
        return Ok(None);
    };
    match queue.get(id) {
        Ok(job) => Ok(Some((job.state, job.error))),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `enrich <meeting> --queue --provider <id> [--model <m>]
/// [--instructions-stdin]`, or for a template `templates run <meeting>
/// <template> --queue …` (the runner adds `--library <lib> --json`). Only
/// IDs and a validated model name: no meeting text or instructions in argv.
pub fn generate_args(
    meeting: &MeetingId,
    target: &GenerationTarget,
    provider: &str,
    model: Option<&str>,
    instructions_stdin: bool,
) -> Vec<OsString> {
    let mut out = match target {
        GenerationTarget::Summary => args(["enrich", meeting.as_str()]),
        GenerationTarget::Template { id, .. } if id.starts_with('-') => {
            args(["templates", "run", meeting.as_str()])
        }
        GenerationTarget::Template { id, .. } => {
            args(["templates", "run", meeting.as_str(), id.as_str()])
        }
    };
    if provider.starts_with('-') {
        out.extend(args(["--queue", &format!("--provider={provider}")]));
    } else {
        out.extend(args(["--queue", "--provider", provider]));
    }
    if let Some(model) = model {
        out.extend(args(["--model", model]));
    }
    if instructions_stdin {
        out.push("--instructions-stdin".into());
    }
    if let GenerationTarget::Template { id, .. } = target
        && id.starts_with('-')
    {
        out.extend(args(["--", id.as_str()]));
    }
    out
}

/// The command that saves `text` as the default summary instructions
/// (`enrich instructions set --stdin`, the text on stdin), or clears them
/// when it is blank (`enrich instructions clear`).
pub fn save_instructions_command(text: &str) -> (Vec<OsString>, Option<Vec<u8>>) {
    if text.trim().is_empty() {
        (args(["enrich", "instructions", "clear"]), None)
    } else {
        (
            args(["enrich", "instructions", "set", "--stdin"]),
            Some(text.as_bytes().to_vec()),
        )
    }
}

/// The saved default summary instructions, if any.
pub fn saved_instructions(config: &Config) -> &str {
    config
        .enrichment
        .instructions
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
}

/// `m:ss`, or `h:mm:ss` from an hour on.
pub fn elapsed_text(seconds: i64) -> String {
    let s = seconds.max(0);
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// "Queued · N jobs ahead".
fn queued_text_in(locale: Locale, ahead: usize) -> String {
    if ahead == 0 {
        i18n::t_in(locale, Key::FeedbackGenerationNext).to_owned()
    } else {
        i18n::plural_in(locale, PluralKey::FeedbackGenerationAhead, ahead as u64)
    }
}

/// "Generating with <provider> · <model>" (live status, without the 1 Hz
/// elapsed timer so screen readers are not interrupted every second).
fn running_status_text_in(locale: Locale, provider: &str, model: &str) -> String {
    i18n::fmt_in(
        locale,
        Key::FeedbackGenerationRunningWith,
        &[("provider", provider), ("model", model)],
    )
}

/// The model a run uses as shown: the requested one, else the provider's
/// configured model, else "provider default".
fn run_model_label<'a>(
    locale: Locale,
    config: &'a Config,
    provider: &str,
    requested: Option<&'a str>,
) -> &'a str {
    requested
        .or_else(|| configured_model(config, provider))
        .unwrap_or_else(|| i18n::t_in(locale, Key::FeedbackGenerationDefault))
}

/// LLM providers generation may use: enabled and consented.
pub fn usable_providers(rows: Vec<ProviderRow>) -> Vec<ProviderRow> {
    rows.into_iter().filter(is_usable_provider).collect()
}

pub(crate) fn is_usable_provider(row: &ProviderRow) -> bool {
    row.purpose.as_deref() == Some("llm") && row.enabled && row.consented
}

/// A model the provider listed.
#[derive(Clone, Debug, PartialEq)]
pub struct ListedModel {
    pub id: String,
    pub name: Option<String>,
    /// The provider marks it as its own default.
    pub default: bool,
    /// The model the provider reported when this one was last requested
    /// (from the index; `None` when unknown).
    pub resolved: Option<String>,
}

impl ListedModel {
    /// The name without the last-run hint.
    fn label(&self, locale: Locale) -> String {
        let label = match &self.name {
            Some(name) if name != &self.id => format!("{name} ({})", self.id),
            _ => self.id.clone(),
        };
        if self.default {
            i18n::fmt_in(locale, Key::GenerateListedDefault, &[("model", &label)])
        } else {
            label
        }
    }
}

/// `broscribe providers models <id> --json`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelList {
    /// `cli`, `api`, `help` or `none` (the provider cannot list).
    pub source: String,
    pub models: Vec<ListedModel>,
    /// The model the provider reported when none was requested, if known.
    pub default_resolved: Option<String>,
}

/// A non-empty trimmed string field.
fn text_field(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Parses a model list; entries without an `id` are skipped.
pub fn parse_model_list(v: &Value) -> std::result::Result<ModelList, String> {
    let models = v["models"].as_array().ok_or_else(|| {
        i18n::t_in(Locale::EnUs, Key::FeedbackGenerationModelsUnreadable).to_owned()
    })?;
    Ok(ModelList {
        source: v["source"].as_str().unwrap_or("none").to_owned(),
        models: models
            .iter()
            .filter_map(|m| {
                let id = text_field(&m["id"])?;
                Some(ListedModel {
                    id,
                    name: text_field(&m["name"]),
                    default: m["default"].as_bool().unwrap_or(false),
                    resolved: text_field(&m["resolved"]),
                })
            })
            .collect(),
        default_resolved: text_field(&v["default_resolved"]),
    })
}

/// Cache key of a provider's model list: its ID and its config, so enabling,
/// consent, endpoint or model changes fetch again.
pub type ModelCacheKey = (String, String);

pub fn model_cache_key(provider: &str, config: &Config) -> ModelCacheKey {
    let entry = config
        .providers
        .get(provider)
        .and_then(|pc| serde_json::to_string(pc).ok())
        .unwrap_or_default();
    (provider.to_owned(), entry)
}

/// The provider's configured model, if any.
fn configured_model<'a>(config: &'a Config, provider: &str) -> Option<&'a str> {
    config
        .providers
        .get(provider)
        .and_then(|pc| pc.model.as_deref())
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

/// The first model option: the configured model, else the provider's own
/// default for CLI providers; `None` for HTTP providers without a model
/// (they need one chosen).
fn default_option(locale: Locale, config: &Config, provider: &ProviderRow) -> Option<String> {
    match configured_model(config, &provider.id) {
        Some(model) => Some(i18n::fmt_in(
            locale,
            Key::SettingsProvidersModelConfiguredOption,
            &[("model", model)],
        )),
        None if !provider.http => {
            Some(i18n::t_in(locale, Key::SettingsProvidersModelDefaultOption).to_owned())
        }
        None => None,
    }
}

/// What the first model option resolved to last time: with a configured
/// model, the listed entry's hint for it; else the provider default's.
pub fn default_resolved<'a>(
    config: &Config,
    provider: &ProviderRow,
    list: &'a ModelList,
) -> Option<&'a str> {
    match configured_model(config, &provider.id) {
        Some(model) => list
            .models
            .iter()
            .find(|m| m.id == model)
            .and_then(|m| m.resolved.as_deref())
            .filter(|r| *r != model),
        None => list.default_resolved.as_deref(),
    }
}

/// Model IDs stay stable. The picker exposes each last-run detail as its
/// option's accessible description as well as a second line.
fn model_options(
    locale: Locale,
    config: &Config,
    provider: &ProviderRow,
    list: Option<&ModelList>,
) -> Vec<OptionItem> {
    let last_run = |model: &str| {
        i18n::fmt_in(
            locale,
            Key::SettingsProvidersLastRunModel,
            &[("model", model)],
        )
    };
    let mut options = Vec::new();
    if let Some(label) = default_option(locale, config, provider) {
        let detail = list
            .and_then(|list| default_resolved(config, provider, list))
            .map(last_run);
        options.push(OptionItem::new("default", label).detail(detail));
    }
    if let Some(list) = list {
        options.extend(list.models.iter().map(|model| {
            let detail = model
                .resolved
                .as_deref()
                .filter(|value| *value != model.id)
                .map(last_run);
            OptionItem::new(format!("model:{}", model.id), model.label(locale)).detail(detail)
        }));
    }
    options.push(OptionItem::new(
        "other",
        i18n::t_in(locale, Key::SettingsProvidersModelOtherOption),
    ));
    options
}

/// The model the run uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelChoice {
    /// No `--model`: configured model or the provider's default.
    Default,
    Listed(String),
    /// Free text from the "Other…" field.
    Other,
}

impl ModelChoice {
    fn from_picker(id: &str) -> Self {
        match id {
            "default" => Self::Default,
            "other" => Self::Other,
            id => Self::Listed(id.strip_prefix("model:").unwrap_or(id).to_owned()),
        }
    }
}

/// Where a generation stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Idle,
    /// `enrich --queue` is running.
    Submitting,
    Queued(JobId),
    Running(JobId),
    Done,
    Cancelled,
    Restored,
    Failed(GenerationFailure),
}

/// A job can finish with the panel hidden. Keep the inputs to its feedback
/// until render time so changing the app language updates existing failures.
#[derive(Clone, Debug, PartialEq)]
pub enum GenerationFailure {
    Refused { error: CliError, provider: String },
    Stored(String),
    NoResult,
    LostAnswer,
}

impl GenerationFailure {
    fn text_in(&self, locale: Locale, target: &GenerationTarget) -> String {
        match self {
            Self::Refused { error, provider } => refusal_text_in(locale, error, target, provider),
            Self::Stored(stored) => generation_failure_in(
                locale,
                target,
                &generation_recovery_in(locale, stored, target.kind()),
            ),
            Self::NoResult => {
                generation_failure_in(locale, target, &missing_result_in(locale, target))
            }
            Self::LostAnswer => i18n::t_in(locale, Key::FeedbackGenerationLostAnswer).to_owned(),
        }
    }
}

impl Phase {
    pub fn in_flight(&self) -> bool {
        matches!(self, Self::Submitting | Self::Queued(_) | Self::Running(_))
    }

    fn job(&self) -> Option<&JobId> {
        match self {
            Self::Queued(job) | Self::Running(job) => Some(job),
            _ => None,
        }
    }
}

// Enrich uses the shared preview token. Template runs report a consent
// refusal instead. Only interpret preview_changed in the submit context.
fn approval_changed(error: &CliError, target: &GenerationTarget) -> bool {
    error.provider_approval_changed()
        || (matches!(target, GenerationTarget::Summary)
            && error.code == broscribe_core::confirmation::CHANGED_CODE)
}

/// What a refusal of the queueing command means to the user.
fn refusal_text_in(
    locale: Locale,
    e: &CliError,
    target: &GenerationTarget,
    provider: &str,
) -> String {
    match e.code.as_str() {
        "library_busy" => match target {
            GenerationTarget::Summary => {
                i18n::t_in(locale, Key::FeedbackGenerationSummaryBusy).to_owned()
            }
            GenerationTarget::Template { name, .. } => i18n::fmt_in(
                locale,
                Key::FeedbackGenerationTemplateBusy,
                &[("name", name.text_in(locale))],
            ),
        },
        _ if approval_changed(e, target) => {
            i18n::t_in(locale, Key::FeedbackCauseProviderChanged).to_owned()
        }
        "consent_required" => generation_failure_in(
            locale,
            target,
            &i18n::fmt_in(
                locale,
                Key::FeedbackGenerationProviderOff,
                &[("provider", provider)],
            ),
        ),
        _ => generation_failure_in(locale, target, &e.user_text_in(locale)),
    }
}

pub(super) fn generation_failure_in(
    locale: Locale,
    target: &GenerationTarget,
    cause: &str,
) -> String {
    let what = match target {
        GenerationTarget::Summary => {
            i18n::t_in(locale, Key::FeedbackGenerationSummaryFailed).to_owned()
        }
        GenerationTarget::Template { name, .. } => i18n::fmt_in(
            locale,
            Key::FeedbackGenerationTemplateFailed,
            &[("name", name.text_in(locale))],
        ),
    };
    failure_text(&what, &sentence(cause), "")
}

// ---- view ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenerateEvent {
    /// The generation job finished; the meeting should reload.
    Finished,
    CopySummary,
    CatalogChanged,
}

/// The fetch of one provider's model list.
#[derive(Clone, Debug, Default)]
struct ModelFetch {
    key: Option<ModelCacheKey>,
    loading: bool,
    error: Option<ModelListFailure>,
    generation: u64,
    /// The list shown while a re-fetch after a generation is in flight (its
    /// cache entry is gone), so the options do not disappear meanwhile.
    previous: Option<ModelList>,
}

#[derive(Clone, Debug)]
enum ModelListFailure {
    Cli(CliError),
    Unreadable,
}

impl ModelListFailure {
    fn text_in(&self, locale: Locale) -> String {
        let cause = match self {
            Self::Cli(error) => error.user_text_in(locale),
            Self::Unreadable => {
                i18n::t_in(locale, Key::FeedbackGenerationModelsUnreadable).to_owned()
            }
        };
        failure_text(
            i18n::t_in(locale, Key::FeedbackGenerationModelsFailed),
            &cause,
            i18n::t_in(locale, Key::FeedbackGenerationModelsHint),
        )
    }
}

impl ModelFetch {
    /// Drops whatever fetch is in flight (its answer is ignored) and the
    /// state shown for it; the generation counter keeps counting.
    fn invalidate(&mut self) {
        self.generation += 1;
        self.key = None;
        self.loading = false;
        self.error = None;
        self.previous = None;
    }
}

/// How [`GeneratePanel::fetch_models`] treats the cached list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fetch {
    /// Only when nothing is cached (or already loading) for the key.
    IfMissing,
    /// Drops the cached list first (the Refresh button).
    Refresh,
    /// After a generation: drops the cached list but keeps showing it, and
    /// the chosen model, until the new one arrives (with fresh hints).
    Revalidate,
}

/// Job-event signature watched while a generation is followed.
type JobsSignature = (u64, usize, Option<String>, bool);

/// One catalog lookup shared by every generation panel with this provider configuration.
pub(crate) type ProviderLookup = Shared<Task<Result<Vec<ProviderRow>, CliError>>>;

pub(crate) fn provider_failure_in(locale: Locale, error: &CliError) -> String {
    failure_text(
        i18n::t_in(locale, Key::FeedbackGenerationProvidersFailed),
        &error.user_text_in(locale),
        "",
    )
}

pub(crate) fn list_providers(state: &AppState, cx: &App) -> ProviderLookup {
    let task = state.run_cli(args(["providers", "list"]), ChildKind::Command, cx);
    cx.background_executor()
        .spawn(async move { task.await.map(|v| parse_providers(&v)) })
        .shared()
}

/// Who receives the text of an automatic summary, as the command line resolves
/// it, the confirmation of exactly those providers and what an approval for
/// recorded meetings names them by. None without consent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SummaryReceivers {
    pub names: String,
    pub confirmation: String,
    pub recipients: String,
}

pub(crate) type ReceiversAnswer = Result<Option<SummaryReceivers>, CliError>;

pub(crate) fn read_summary_receivers(state: &AppState, cx: &App) -> Task<ReceiversAnswer> {
    let task = state.run_cli(
        args(["settings", "automatic-summaries"]),
        ChildKind::Command,
        cx,
    );
    cx.background_executor().spawn(async move {
        let answer = task.await?;
        if let Some(code) = answer["providers_error"].as_str() {
            return Err(CliError::answered(code, ""));
        }
        Ok(answer["providers"].as_array().and_then(|names| {
            Some(SummaryReceivers {
                names: names
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                confirmation: answer["provider_confirmation"].as_str()?.to_owned(),
                recipients: answer["recorded_recipients"].as_str()?.to_owned(),
            })
        }))
    })
}

#[derive(Clone)]
pub(crate) struct GenerationSelection {
    provider: String,
    choice: ModelChoice,
    model: Option<String>,
}

#[derive(Clone)]
struct Submission {
    template: Option<String>,
    explicit_template: bool,
    selection: GenerationSelection,
    provider_confirmation: String,
    instructions: Option<String>,
}

#[derive(Clone)]
struct SummaryCredit {
    provider: String,
    model: Option<String>,
    requested: Option<String>,
    reported: bool,
    created: DateTime<FixedOffset>,
    instructions: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OptionsAnchor {
    Header,
    Failure,
    Stale,
}

/// What the meeting looked like when the followed run began: the worker
/// removes a finished job before reporting it, so the outcome is read from
/// the meeting (a new result) and from failures reported since.
#[derive(Clone, Debug, PartialEq)]
struct Request {
    generation_run: Option<String>,
    /// The provider the generation runs with (`None`: a job this panel
    /// did not start; its input names it).
    provider: Option<String>,
    /// The model requested, if any.
    model: Option<String>,
    /// `created_at` of the result then, if any, read from the meeting file.
    baseline: Option<DateTime<FixedOffset>>,
    /// Failures already reported for the job then.
    failures_before: usize,
    /// The queueing command's answer was lost: whether it queued anything
    /// is known only from the queue and the meeting.
    lost_answer: bool,
}

/// While a run is shown, the queue and the meeting are read again every this
/// many repaints, whether or not job events arrived.
const RECONCILE_TICKS: u32 = 5;

/// The last verified `meeting.json` directory/version paired with the target's
/// `created_at` read from that exact file, letting bound pending polls skip
/// reparsing the meeting while the file version is unchanged.
#[derive(Clone)]
struct CheckedMeeting {
    dir: std::path::PathBuf,
    version: broscribe_core::cleanup::FileVersion,
    result_created: Option<DateTime<FixedOffset>>,
}

/// The instructions disclosure.
struct Instructions {
    open: bool,
    input: Entity<TextareaState>,
    /// The saved default the field was last filled with; `None` until the
    /// disclosure first opens (the field holds no draft yet).
    seeded: Option<String>,
    /// The result of "Save as default".
    notice: Option<Result<(), CliError>>,
    saving: bool,
}

pub struct GeneratePanel {
    state: Entity<AppState>,
    meeting_id: MeetingId,
    target: GenerationTarget,
    /// `None` until listed.
    providers: Option<std::result::Result<Vec<ProviderRow>, CliError>>,
    providers_loading: bool,
    providers_generation: u64,
    seen_providers: u64,
    provider: Option<String>,
    choice: Option<ModelChoice>,
    pending_choice: Option<ModelChoice>,
    refreshed_choice: bool,
    last_submission: Option<Submission>,
    consent_refusal: bool,
    result_selection: Option<(String, Option<String>)>,
    selection_edited: bool,
    summary_credit: Option<SummaryCredit>,
    // None uses Settings, an empty ID asks for a standard summary.
    template_override: Option<String>,
    templates: Vec<(String, TemplateName)>,
    template_load: Option<gpui::Task<()>>,
    template_error: bool,
    options_width: gpui::Pixels,
    options: Option<OptionsAnchor>,
    options_dialog: bool,
    focus_provider: bool,
    focus_invalid: Option<gpui::FocusHandle>,
    header_focus: gpui::FocusHandle,
    options_opener: Option<gpui::FocusHandle>,
    options_focus_out: Option<Subscription>,
    copied: bool,
    other: Entity<InputState>,
    other_error: Option<Key>,
    preselected_other: Option<String>,
    models: ModelFetch,
    seen_model_revision: Option<(String, u64, u64)>,
    phase: Phase,
    /// The followed job as last read (queue position, start, provider).
    pending: Option<PendingJob>,
    /// Repaints the elapsed time while the job is queued or running.
    ticker: Option<Task<()>>,
    /// `created_at` of the meeting's result for the target as last loaded.
    result_created: Option<DateTime<FixedOffset>>,
    checked_meeting: Option<CheckedMeeting>,
    can_restore: bool,
    editing_generation: bool,
    edit_error: Option<CliError>,
    /// The run this panel follows: what the meeting held when it began.
    request: Option<Request>,
    /// Bumped whenever a new run is submitted or followed; answers and
    /// reads started for another run are dropped (the job ID is reused by
    /// every run of the target, so it cannot tell runs apart).
    run: u64,
    stale: bool,
    /// A job for the target is queued or running (not ours).
    meeting_busy: bool,
    /// The template's definition is gone: its result stays, Run does not.
    definition_missing: bool,
    seen_jobs: Option<JobsSignature>,
    /// On screen (the owning tab is shown): gates the timer.
    visible: bool,
    /// The last attempt failed and the scheduler will run it again.
    retrying: Option<String>,
    /// A job read is in flight; `recheck` asks for another after it.
    checking: bool,
    recheck: bool,
    instructions: Instructions,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<GenerateEvent> for GeneratePanel {}

impl GeneratePanel {
    pub fn new(
        state: Entity<AppState>,
        meeting_id: MeetingId,
        target: GenerationTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hint = match target {
            GenerationTarget::Summary => Key::GenerateInstructionsHint,
            GenerationTarget::Template { .. } => Key::GenerateExtraHint,
        };
        let other = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::SettingsProvidersModelNameLabel, cx))
        });
        let instructions =
            cx.new(|cx| TextareaState::new(window, cx).placeholder(i18n::t(hint, cx)));
        let subscriptions = vec![
            cx.observe_global_in::<i18n::ActiveLocale>(window, move |this, window, cx| {
                this.other.update(cx, |input, cx| {
                    input.set_placeholder(
                        i18n::t(Key::SettingsProvidersModelNameLabel, cx),
                        window,
                        cx,
                    )
                });
                this.instructions.input.update(cx, |input, cx| {
                    input.set_placeholder(i18n::t(hint, cx), window, cx)
                });
                cx.notify();
            }),
            cx.observe_in(&state, window, |this, _, window, cx| {
                this.state_changed(window, cx)
            }),
            cx.subscribe(&other, |this, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.other_error = None;
                    cx.notify();
                }
            }),
            cx.subscribe(&instructions, |this, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.instructions.notice = None;
                    cx.notify();
                }
            }),
        ];
        let seen_providers = state.read(cx).providers_revision();
        Self {
            state,
            meeting_id,
            target,
            providers: None,
            providers_loading: false,
            providers_generation: 0,
            seen_providers,
            provider: None,
            choice: None,
            pending_choice: None,
            refreshed_choice: false,
            last_submission: None,
            consent_refusal: false,
            result_selection: None,
            selection_edited: false,
            summary_credit: None,
            template_override: None,
            templates: Vec::new(),
            template_load: None,
            template_error: false,
            options_width: gpui::px(0.),
            options: None,
            options_dialog: false,
            focus_provider: false,
            focus_invalid: None,
            header_focus: cx.focus_handle(),
            options_opener: None,
            options_focus_out: None,
            copied: false,
            other,
            other_error: None,
            preselected_other: None,
            models: ModelFetch::default(),
            seen_model_revision: None,
            phase: Phase::Idle,
            pending: None,
            ticker: None,
            result_created: None,
            checked_meeting: None,
            can_restore: false,
            editing_generation: false,
            edit_error: None,
            request: None,
            run: 0,
            stale: false,
            meeting_busy: false,
            definition_missing: false,
            seen_jobs: None,
            visible: false,
            retrying: None,
            checking: false,
            recheck: false,
            instructions: Instructions {
                open: false,
                input: instructions,
                seeded: None,
                notice: None,
                saving: false,
            },
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn set_summary(
        &mut self,
        result: Option<&broscribe_core::schema::Enrichment>,
        cx: &mut Context<Self>,
    ) {
        self.summary_credit = result.map(|result| SummaryCredit {
            provider: result.provider.clone(),
            model: result.model.clone(),
            requested: result.requested_model.clone(),
            reported: result.model_reported,
            created: result.created_at,
            instructions: result.instructions.clone(),
        });
        self.set_result_selection(
            result.map(|result| (result.provider.as_str(), result.requested_model.as_deref())),
            cx,
        );
    }

    pub(crate) fn set_result_selection(
        &mut self,
        result: Option<(&str, Option<&str>)>,
        cx: &mut Context<Self>,
    ) {
        let result_just_loaded = self.result_selection.is_none() && result.is_some();
        self.result_selection = result.map(|(id, model)| (id.to_owned(), model.map(str::to_owned)));
        if result_just_loaded
            && !self.selection_edited
            && self.last_submission.is_none()
            && let Some((id, model)) = self.result_selection.clone()
            && self.row(&id).is_some()
        {
            self.select_provider(id, model.map(ModelChoice::Listed), cx);
        } else if self.provider.is_none() {
            self.preselect(cx);
        }
    }

    pub(crate) fn set_options_width(&mut self, width: gpui::Pixels, cx: &mut Context<Self>) {
        if self.options_width != width {
            self.options_width = width;
            cx.notify();
        }
    }

    pub(crate) fn summary_copied(&mut self, cx: &mut Context<Self>) {
        self.copied = true;
        cx.notify();
    }

    /// Whether the 1 Hz repaint of the elapsed time runs (tests observe it).
    #[cfg(test)]
    pub(crate) fn ticking(&self) -> bool {
        self.ticker.is_some()
    }

    pub(crate) fn set_template_name(&mut self, name: &TemplateName) {
        if let GenerationTarget::Template { name: current, .. } = &mut self.target
            && current != name
        {
            current.clone_from(name);
        }
    }

    /// A template's options belong to its row and tab.
    pub(crate) fn dismiss_template_options(
        &mut self,
        window: Option<gpui::AnyWindowHandle>,
        cx: &mut Context<Self>,
    ) {
        if self.options.take().is_none() {
            return;
        }
        self.options_opener = None;
        self.options_focus_out = None;
        self.focus_provider = false;
        if std::mem::take(&mut self.options_dialog)
            && let Some(window) = window
        {
            cx.defer(move |cx| {
                window
                    .update(cx, |_, window, cx| window.close_dialog(cx))
                    .ok();
            });
        }
        cx.notify();
    }

    /// The template's definition was deleted: Run is disabled.
    pub fn set_definition_missing(&mut self, missing: bool, cx: &mut Context<Self>) {
        if self.definition_missing != missing {
            self.definition_missing = missing;
            cx.notify();
        }
    }

    /// Whether the panel is on screen (its tab shown); the elapsed-time
    /// timer runs only then. Shown again while
    /// a run is followed, the run is read again at once (events may have
    /// been missed meanwhile).
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            if !visible {
                self.options = None;
                self.options_opener = None;
                self.options_focus_out = None;
            }
            self.update_ticker(cx);
            if visible {
                self.check_job(cx);
            }
        }
    }

    /// Moves to `phase`.
    fn set_phase(&mut self, phase: Phase, cx: &mut Context<Self>) {
        self.phase = phase;
        if !matches!(self.phase, Phase::Queued(_) | Phase::Running(_)) {
            self.pending = None;
            self.retrying = None;
        }
        self.update_ticker(cx);
        cx.notify();
    }

    /// Follows a new run of the target's job from `phase` (queued or
    /// running) against `request`, under a fresh follow token.
    fn follow(&mut self, phase: Phase, request: Request, cx: &mut Context<Self>) {
        self.run += 1;
        self.request = Some(request);
        self.seen_jobs = None;
        self.set_phase(phase, cx);
        self.check_job(cx);
    }

    /// Runs the 1 Hz repaint only while the panel is visible and a job is
    /// queued or running; stops it otherwise. Every [`RECONCILE_TICKS`]
    /// repaints the run is read again, so a lost event cannot leave it
    /// "Generating" for ever.
    fn update_ticker(&mut self, cx: &mut Context<Self>) {
        let wanted = self.visible && matches!(self.phase, Phase::Queued(_) | Phase::Running(_));
        if !wanted {
            self.ticker = None;
        } else if self.ticker.is_none() {
            self.ticker = Some(cx.spawn(async move |this, cx| {
                let mut ticks = 0u32;
                loop {
                    cx.background_executor().timer(GENERATION_TICK).await;
                    ticks = (ticks + 1) % RECONCILE_TICKS;
                    let alive = this
                        .update(cx, |this, cx| {
                            let shown = this.visible
                                && matches!(this.phase, Phase::Queued(_) | Phase::Running(_));
                            if shown {
                                cx.notify();
                                if ticks == 0 {
                                    this.check_job(cx);
                                }
                            }
                            shown
                        })
                        .unwrap_or(false);
                    if !alive {
                        break;
                    }
                }
            }));
        }
    }

    pub(crate) fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn providers(&self) -> Option<&std::result::Result<Vec<ProviderRow>, CliError>> {
        self.providers.as_ref()
    }

    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn choice(&self) -> Option<&ModelChoice> {
        self.choice.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn other_error(&self) -> Option<Key> {
        self.other_error
    }

    #[cfg(test)]
    pub(crate) fn model_error(&self) -> Option<String> {
        self.models
            .error
            .as_ref()
            .map(|error| error.text_in(Locale::EnUs))
    }

    #[cfg(test)]
    pub(crate) fn models_loading(&self) -> bool {
        self.models.loading
    }

    /// The chosen provider's list as shown: the cached one under its current
    /// config, else the previous one while it is fetched again after a
    /// generation.
    pub fn model_list(&self, cx: &gpui::App) -> Option<ModelList> {
        let provider = self.provider.as_deref()?;
        let state = self.state.read(cx);
        state
            .model_list(&model_cache_key(provider, state.config()))
            .or(self.models.previous.as_ref())
            .cloned()
    }

    /// Whether Generate can run now (ignores the model validation).
    pub fn can_generate(&self) -> bool {
        !self.phase.in_flight()
            && !self.editing_generation
            && !self.meeting_busy
            && !self.definition_missing
            && self
                .provider
                .as_deref()
                .is_some_and(|id| self.row(id).is_some())
            && self.choice.is_some()
            && !self.refreshed_choice
            && self.pending_choice.is_none()
            && !(self.models.loading
                && self.models.previous.is_none()
                && matches!(self.choice, Some(ModelChoice::Listed(_))))
    }

    /// Whether the meeting has a result for the target (Regenerate).
    pub fn has_enrichment(&self) -> bool {
        self.result_created.is_some()
    }

    pub(crate) fn set_meeting_version(
        &mut self,
        dir: Option<&std::path::Path>,
        version: Option<broscribe_core::cleanup::FileVersion>,
        result_created: Option<DateTime<FixedOffset>>,
    ) {
        self.checked_meeting = dir.zip(version).map(|(dir, version)| CheckedMeeting {
            dir: dir.to_path_buf(),
            version,
            result_created,
        });
    }

    /// What the meeting view knows: when the target's result was created
    /// (if any), whether it is stale, and the state of the target's job. A
    /// job queued or running while this panel follows none (started before
    /// the view was opened, or elsewhere) is followed from now on. A result
    /// that moved while a run is followed makes the run be read again.
    pub fn set_meeting(
        &mut self,
        result_created: Option<DateTime<FixedOffset>>,
        stale: bool,
        job: Option<JobState>,
        cx: &mut Context<Self>,
    ) {
        let busy = matches!(
            job,
            Some(JobState::Queued | JobState::Running | JobState::Analyzed)
        );
        let moved = result_created != self.result_created;
        if (result_created, stale, busy) != (self.result_created, self.stale, self.meeting_busy) {
            self.result_created = result_created;
            self.stale = stale;
            self.meeting_busy = busy;
            cx.notify();
        }
        if busy && !self.phase.in_flight() {
            // Followed from now on: what the meeting held when following
            // started (read with the job's state) is the baseline, kept to
            // the end, so a reload that delivers the new result before the
            // job's end is not mistaken for "no new result".
            let id = self.target.job_id(&self.meeting_id);
            let request = Request {
                generation_run: None,
                provider: None,
                model: None,
                baseline: result_created,
                failures_before: self.failures_of(&id, cx).0,
                lost_answer: false,
            };
            let phase = if job == Some(JobState::Queued) {
                Phase::Queued(id)
            } else {
                Phase::Running(id)
            };
            self.follow(phase, request, cx);
        } else if moved && self.phase.job().is_some() {
            self.check_job(cx);
        }
    }

    /// Lists the providers once (and again after their config changed).
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.template_load.is_none() {
            self.load_summary_templates(cx);
        }
        if self.providers.is_none() && !self.providers_loading {
            self.load_providers(cx);
        }
    }

    fn load_providers(&mut self, cx: &mut Context<Self>) {
        self.providers_generation += 1;
        let generation = self.providers_generation;
        self.providers_loading = true;
        self.providers = None;
        cx.notify();
        let task = self
            .state
            .update(cx, |state, cx| state.generation_providers(cx));
        cx.spawn(async move |this, cx| {
            let result = task.await.map(usable_providers);
            this.update(cx, |this, cx| {
                if this.providers_generation != generation {
                    return;
                }
                this.providers_loading = false;
                this.providers = Some(result);
                if this
                    .provider
                    .as_ref()
                    .is_some_and(|id| this.row(id).is_none())
                {
                    this.provider = None;
                    this.seen_model_revision = None;
                    this.choice = None;
                    this.pending_choice = None;
                    this.models.invalidate();
                }
                this.preselect(cx);
                if let Some(row) = this.selected_row() {
                    if this.choice == Some(ModelChoice::Default)
                        && default_option(i18n::locale(cx), this.state.read(cx).config(), row)
                            .is_none()
                    {
                        this.choice = None;
                    }
                    this.fetch_models(Fetch::IfMissing, cx);
                }
                cx.emit(GenerateEvent::CatalogChanged);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn retry_providers(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, _| state.retry_generation_providers());
        self.load_providers(cx);
    }

    fn preselect(&mut self, cx: &mut Context<Self>) {
        if self.provider.is_some() {
            return;
        }
        let Some(Ok(rows)) = &self.providers else {
            return;
        };
        let current = self
            .result_selection
            .as_ref()
            .filter(|(id, _)| self.row(id).is_some());
        let last = self
            .state
            .read(cx)
            .last_generation
            .as_ref()
            .filter(|selection| self.row(&selection.provider).is_some())
            .cloned();
        let (id, choice, custom) = if let Some((id, model)) = current {
            (id.clone(), model.clone().map(ModelChoice::Listed), None)
        } else if let Some(last) = last {
            (last.provider, Some(last.choice), last.model)
        } else if let Some(first) = rows.first() {
            (first.id.clone(), None, None)
        } else {
            return;
        };
        self.select_provider(id, choice, cx);
        if self.choice == Some(ModelChoice::Other)
            && let Some(model) = custom
        {
            self.preselected_other = Some(model);
        }
    }

    fn name(&self, id: &str, cx: &App) -> String {
        self.state
            .read(cx)
            .provider_name(id)
            .or_else(|| {
                self.row(id)
                    .filter(|row| row.name != row.id)
                    .map(|row| row.name.as_str())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| match &self.providers {
                Some(Ok(_)) => i18n::fmt(Key::ResultUnknownProvider, &[("id", id)], cx),
                _ => i18n::t(Key::ResultProvider, cx).to_owned(),
            })
    }

    fn row(&self, id: &str) -> Option<&ProviderRow> {
        self.providers
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|rows| rows.iter().find(|r| r.id == id))
    }

    /// Chooses the provider and fetches its models unless cached. Another
    /// provider's list still being fetched is invalidated: its answer can
    /// no longer change the choice, the error or the loading state.
    pub fn choose_provider(&mut self, id: String, cx: &mut Context<Self>) {
        self.selection_edited = true;
        self.select_provider(id, None, cx);
    }

    fn select_provider(
        &mut self,
        id: String,
        preferred: Option<ModelChoice>,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.row(&id).cloned() else {
            return;
        };
        if self.provider.as_deref() != Some(id.as_str()) {
            let revision = self.model_revisions(&id, cx);
            let config = self.state.read(cx).config();
            self.choice =
                default_option(i18n::locale(cx), config, &row).map(|_| ModelChoice::Default);
            self.pending_choice = preferred;
            self.other_error = None;
            self.preselected_other = None;
            self.refreshed_choice = false;
            self.seen_model_revision = Some(revision);
            self.provider = Some(id);
            self.models.invalidate();
        } else if preferred.is_some() {
            self.pending_choice = preferred;
        }
        self.apply_preferred_model(cx);
        self.fetch_models(Fetch::IfMissing, cx);
        cx.notify();
    }

    fn model_revisions(&self, provider: &str, cx: &App) -> (String, u64, u64) {
        let state = self.state.read(cx);
        (
            provider.to_owned(),
            state.model_list_revision(provider),
            state.model_list_cache_revision(provider),
        )
    }

    fn reconcile_choice_with_list(&mut self, list: &ModelList, cx: &App) {
        // A model the provider no longer lists is not kept.
        if let Some(ModelChoice::Listed(id)) = &self.choice
            && !list.models.iter().any(|m| &m.id == id)
        {
            self.choice = None;
            self.refreshed_choice = true;
        }
        self.apply_preferred_model(cx);
    }

    fn handle_model_revision_change(
        &mut self,
        provider: &str,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        let cache_rev = self.state.read(cx).model_list_cache_revision(provider);
        self.seen_model_revision = Some((provider.to_owned(), revision, cache_rev));
        self.models.invalidate();
        if self.selected_row().is_some() {
            self.fetch_models(Fetch::IfMissing, cx);
        }
        cx.notify();
    }

    fn apply_preferred_model(&mut self, cx: &App) {
        match self.pending_choice.as_ref() {
            Some(ModelChoice::Listed(id)) => {
                let Some(list) = self.model_list(cx) else {
                    return;
                };
                if list.models.iter().any(|model| &model.id == id) {
                    self.choice = self.pending_choice.take();
                }
            }
            Some(ModelChoice::Other) => self.choice = self.pending_choice.take(),
            _ => {}
        }
        self.pending_choice = None;
    }

    pub fn choose_model(&mut self, choice: ModelChoice, cx: &mut Context<Self>) {
        self.selection_edited = true;
        self.pending_choice = None;
        self.refreshed_choice = false;
        if self.choice.as_ref() != Some(&choice) {
            self.choice = Some(choice);
            self.other_error = None;
        }
        cx.notify();
    }

    /// Opens Settings, where AI providers are enabled with consent.
    pub fn open_provider_settings(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |_, cx| {
            cx.emit(crate::state::AppEvent::OpenSettings(Some(
                crate::state::SettingsPage::SummariesAndAi,
            )));
        });
    }

    /// Fetches the model list again, dropping the cached one.
    pub fn refresh_models(&mut self, cx: &mut Context<Self>) {
        self.fetch_models(Fetch::Refresh, cx);
    }

    /// A generation with `provider` finished: its cached list carries old
    /// last-run hints, so it is dropped, and the chosen provider's list is
    /// fetched again once (the panel renders inline, so nothing else would
    /// ask), keeping the old options shown until the new list arrives.
    fn models_after_generation(&mut self, provider: &str, cx: &mut Context<Self>) {
        if self.provider.as_deref() != Some(provider) {
            let key = model_cache_key(provider, self.state.read(cx).config());
            self.state.update(cx, |s, _| s.forget_model_list(&key));
        }
        self.fetch_models(Fetch::Revalidate, cx);
    }

    fn fetch_models(&mut self, mode: Fetch, cx: &mut Context<Self>) {
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let (key, start_revision, start_cache_revision) = {
            let state = self.state.read(cx);
            (
                model_cache_key(&provider, state.config()),
                state.model_list_revision(&provider),
                state.model_list_cache_revision(&provider),
            )
        };
        self.seen_model_revision = Some((provider.clone(), start_revision, start_cache_revision));
        match mode {
            Fetch::IfMissing => {
                if let Some(list) = self.state.read(cx).model_list(&key).cloned() {
                    self.models.previous = None;
                    self.models.error = None;
                    self.reconcile_choice_with_list(&list, cx);
                    return;
                }
                if self.models.loading && self.models.key.as_ref() == Some(&key) {
                    return;
                }
                self.models.previous = None;
            }
            Fetch::Refresh => {
                self.state.update(cx, |s, _| s.forget_model_list(&key));
                self.models.previous = None;
            }
            Fetch::Revalidate => {
                if let Some(list) = self.state.read(cx).model_list(&key).cloned() {
                    self.models.previous = Some(list);
                }
                self.state.update(cx, |s, _| s.forget_model_list(&key));
            }
        }
        self.models.generation += 1;
        let generation = self.models.generation;
        self.models.key = Some(key.clone());
        self.models.loading = true;
        self.models.error = None;
        cx.notify();
        let task =
            self.state
                .read(cx)
                .run_cli(provider_models_command(&provider), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.models.generation != generation {
                    return;
                }
                let current_revision = this.state.read(cx).model_list_revision(&provider);
                if current_revision != start_revision {
                    if this.provider.as_deref() == Some(provider.as_str()) {
                        this.handle_model_revision_change(&provider, current_revision, cx);
                    } else {
                        this.models.loading = false;
                        cx.notify();
                    }
                    return;
                }
                this.models.loading = false;
                match result
                    .map_err(ModelListFailure::Cli)
                    .and_then(|v| parse_model_list(&v).map_err(|_| ModelListFailure::Unreadable))
                {
                    Ok(list) => {
                        this.models.previous = None;
                        this.state.update(cx, |s, cx| {
                            s.cache_model_list(key.clone(), list.clone(), cx)
                        });
                        this.seen_model_revision = Some(this.model_revisions(&provider, cx));
                        this.reconcile_choice_with_list(&list, cx);
                    }
                    Err(cause) => {
                        this.pending_choice = None;
                        if this.models.previous.is_none()
                            && matches!(this.choice, Some(ModelChoice::Listed(_)))
                        {
                            this.choice = None;
                            this.refreshed_choice = true;
                        }
                        this.models.error = Some(cause);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The `--model` value for the current choice; `Err` explains an invalid
    /// "Other…" entry.
    fn model_arg(&self, cx: &gpui::App) -> std::result::Result<Option<String>, Key> {
        match &self.choice {
            None | Some(ModelChoice::Default) => Ok(None),
            Some(ModelChoice::Listed(id)) => Ok(Some(id.clone())),
            Some(ModelChoice::Other) => {
                let value = self.other.read(cx).value();
                let text = self
                    .preselected_other
                    .as_deref()
                    .unwrap_or(&value)
                    .trim()
                    .to_owned();
                validate_model_name(&text)
                    .map(|()| Some(text))
                    .map_err(|_| Key::SettingsProvidersModelInvalid)
            }
        }
    }

    fn instructions_error(&self, locale: Locale, cx: &gpui::App) -> Option<String> {
        let text = self.instructions_override(cx)?;
        if validate_instructions(&text).is_ok() {
            return None;
        }
        if text.chars().count() > INSTRUCTIONS_MAX_CHARS {
            Some(i18n::fmt_in(
                locale,
                Key::SettingsTemplatesErrBodyTooLong,
                &[(
                    "limit",
                    &crate::ui::format::integer_in(locale, INSTRUCTIONS_MAX_CHARS),
                )],
            ))
        } else {
            Some(i18n::t_in(locale, Key::SettingsTemplatesErrBodyControlChars).into())
        }
    }

    fn reveal_validation_error(
        &mut self,
        focus: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_loaded(cx);
        if self.options.is_none() {
            self.open_options(OptionsAnchor::Header, window, cx);
        }
        self.focus_provider = false;
        self.focus_invalid = Some(focus);
        cx.notify();
    }

    /// Queues the generation (`enrich --queue`, `templates run --queue`)
    /// through the app, which reserves the run, reads its baseline from the
    /// meeting file and watches (and announces) exactly that run; the panel
    /// follows the receipt's job against the receipt's baseline.
    pub fn generate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_generate() {
            return;
        }
        let (Some(provider), Some(choice)) = (self.provider.clone(), self.choice.clone()) else {
            return;
        };
        let instructions = self.instructions_override(cx);
        let invalid_instructions = instructions
            .as_deref()
            .is_some_and(|text| validate_instructions(text).is_err());
        let model = match self.model_arg(cx) {
            Ok(model) => {
                self.other_error = None;
                model
            }
            Err(message) => {
                self.other_error = Some(message);
                if invalid_instructions {
                    self.instructions.open = true;
                }
                self.reveal_validation_error(self.other.read(cx).focus_handle(cx), window, cx);
                return;
            }
        };
        if invalid_instructions {
            self.instructions.open = true;
            self.reveal_validation_error(
                self.instructions.input.read(cx).focus_handle(cx),
                window,
                cx,
            );
            return;
        }
        let Some(provider_confirmation) = self
            .row(&provider)
            .and_then(|row| row.provider_confirmation.clone())
        else {
            self.other_error = Some(Key::FeedbackGenerationProviderUnavailable);
            cx.notify();
            return;
        };
        let submission = Submission {
            // Pin the choice shown in the confirmation, including Standard.
            // A retry must not pick up a later change in Settings or the CLI.
            explicit_template: self.template_override.is_some(),
            template: self.template_override.take().or_else(|| {
                self.state
                    .read(cx)
                    .config()
                    .enrichment
                    .default_template
                    .clone()
            }),
            provider_confirmation,
            selection: GenerationSelection {
                provider,
                choice,
                model,
            },
            instructions: instructions.or_else(|| {
                (self.target == GenerationTarget::Summary)
                    .then(|| saved_instructions(self.state.read(cx).config()).to_owned())
            }),
        };
        self.submit(submission, window, cx);
    }

    fn retry_generation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(submission) = self.last_submission.clone() else {
            self.open_options(OptionsAnchor::Failure, window, cx);
            return;
        };
        if self.phase.in_flight()
            || self.meeting_busy
            || self.definition_missing
            || self.row(&submission.selection.provider).is_none()
        {
            return;
        }
        self.submit(submission, window, cx);
    }

    fn submit(&mut self, submission: Submission, _window: &Window, cx: &mut Context<Self>) {
        self.last_submission = Some(submission.clone());
        // An empty summary input opts out of any default saved after this click.
        let instructions = submission.instructions;
        self.consent_refusal = false;
        self.copied = false;
        let GenerationSelection {
            provider, model, ..
        } = submission.selection.clone();
        let job_id = self.target.job_id(&self.meeting_id);
        let failures_before = self.failures_of(&job_id, cx).0;
        self.run += 1;
        let run = self.run;
        self.request = None;
        self.set_phase(Phase::Submitting, cx);
        let mut command = generate_args(
            &self.meeting_id,
            &self.target,
            &provider,
            model.as_deref(),
            instructions.is_some(),
        );
        if self.target == GenerationTarget::Summary {
            match submission.template.as_deref() {
                None | Some("") => command.push("--no-template".into()),
                Some(id) if submission.explicit_template => {
                    command.push(format!("--template={id}").into())
                }
                // The worker falls back to Standard for a deleted default.
                Some(id) => command.push(format!("--retry-template={id}").into()),
            }
        }
        let options_end = command
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(command.len());
        command.splice(
            options_end..options_end,
            args(["--expect-providers", &submission.provider_confirmation]),
        );
        // The app owns the submission and watches its run after navigation.
        // The CLI reads the durable result baseline atomically with enqueue.
        let watched = WatchedJob {
            generation_run: None,
            meeting_id: self.meeting_id.clone(),
            target: self.target.clone(),
            baseline: None,
            failures_before,
        };
        let answer = self.state.update(cx, |state, cx| {
            state.last_generation = Some(submission.selection);
            state.submit_generation(command, instructions.map(String::into_bytes), watched, cx)
        });
        // Only for a lost answer: the result the view showed when pressed.
        let shown_baseline = self.result_created;
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            this.update(cx, |this, cx| {
                if this.run != run {
                    return;
                }
                let request = |baseline, failures_before, lost_answer, generation_run| Request {
                    generation_run,
                    provider: Some(provider.clone()),
                    model,
                    baseline,
                    failures_before,
                    lost_answer,
                };
                match answer {
                    // The receipt carries the baseline locked with enqueue.
                    Ok(Ok(receipt)) => this.follow(
                        Phase::Queued(receipt.job_id),
                        request(
                            receipt.baseline,
                            receipt.failures_before,
                            false,
                            receipt.generation_run,
                        ),
                        cx,
                    ),
                    Ok(Err(e)) => {
                        let changed = approval_changed(&e, &this.target);
                        this.consent_refusal = changed || e.code == "consent_required";
                        if changed {
                            this.last_submission = None;
                            this.state
                                .update(cx, |state, _| state.invalidate_generation_providers());
                            this.load_providers(cx);
                        }
                        let failure = GenerationFailure::Refused {
                            error: e,
                            provider: this.name(&provider, cx),
                        };
                        this.set_phase(Phase::Failed(failure), cx);
                    }
                    // The answer never came: the queue and the meeting say
                    // whether the run was queued and how it ended.
                    Err(_) => this.follow(
                        Phase::Queued(job_id),
                        request(shown_baseline, failures_before, true, None),
                        cx,
                    ),
                }
            })
            .ok();
        })
        .detach();
    }

    fn state_changed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let providers = self.state.read(cx).providers_revision();
        if providers != self.seen_providers {
            self.seen_providers = providers;
            self.seen_model_revision = self.provider.as_ref().map(|p| self.model_revisions(p, cx));
            self.models.invalidate();
            if self.providers.is_some() || self.providers_loading {
                self.load_providers(cx);
            }
            // A refreshed catalog and model list will reconcile the selection.
        } else if let Some(provider) = self.provider.clone() {
            let (_, inv_rev, cache_rev) = self.model_revisions(&provider, cx);
            match self.seen_model_revision.as_ref() {
                Some((seen_provider, seen_inv, seen_cache))
                    if seen_provider == &provider && *seen_inv == inv_rev =>
                {
                    if *seen_cache != cache_rev {
                        self.seen_model_revision = Some((provider.clone(), inv_rev, cache_rev));
                        let key = model_cache_key(&provider, self.state.read(cx).config());
                        if let Some(list) = self.state.read(cx).model_list(&key).cloned() {
                            self.models.generation += 1;
                            self.models.loading = false;
                            self.models.previous = None;
                            self.models.error = None;
                            self.reconcile_choice_with_list(&list, cx);
                            cx.notify();
                        }
                    }
                }
                _ => {
                    self.handle_model_revision_change(&provider, inv_rev, cx);
                }
            }
        }
        let Some(job) = self.phase.job().cloned() else {
            // A CLI or automatic template run may start while its row is already shown.
            let active = &self.state.read(cx).jobs().active;
            if self.visible
                && matches!(self.target, GenerationTarget::Template { .. })
                && !active.is_empty()
            {
                let job = self.target.job_id(&self.meeting_id);
                if active.iter().any(|active| active.job_id == job.as_str()) {
                    self.set_meeting(self.result_created, self.stale, Some(JobState::Running), cx);
                }
            }
            return;
        };
        let signature = {
            let jobs = self.state.read(cx).jobs();
            (
                jobs.completed,
                jobs.recent_failures.len(),
                jobs.recent_failures.back().map(|f| f.job_id.clone()),
                jobs.active.iter().any(|a| a.job_id == job.as_str()),
            )
        };
        if self.seen_jobs.as_ref() == Some(&signature) {
            return;
        }
        self.seen_jobs = Some(signature.clone());
        if signature.3 && matches!(self.phase, Phase::Queued(_)) {
            self.set_phase(Phase::Running(job), cx);
        }
        self.check_job(cx);
    }

    /// How many failures the app's job events reported for `job`, and the
    /// newest one's message.
    fn failures_of(&self, job: &JobId, cx: &gpui::App) -> (usize, Option<String>) {
        let jobs = self.state.read(cx).jobs();
        let mut failures = jobs
            .recent_failures
            .iter()
            .filter(|f| f.job_id == job.as_str());
        let count = failures.clone().count();
        // An unknown cause is left out of the failure line, never "unknown".
        let last = failures
            .next_back()
            .map(|f| f.message.clone().unwrap_or_default());
        (count, last)
    }

    /// Reads the followed run from the queue and the meeting file. The
    /// worker removes a job once it is done (before reporting it), so a done
    /// or vanished job is judged by the meeting: a result newer than the
    /// run's baseline is done (also when the job was queued again since, by
    /// another run), anything else failed (with the failure reported since,
    /// if any). A read started for another run is dropped.
    fn check_job(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.phase.job().cloned() else {
            return;
        };
        if self.checking {
            self.recheck = true;
            return;
        }
        self.checking = true;
        let run = self.run;
        let lib = self.state.read(cx).library().clone();
        let meeting = self.meeting_id.clone();
        let target = self.target.clone();
        let read = job.clone();
        let expected = self.request.as_ref().and_then(|r| r.generation_run.clone());
        let cached = self.checked_meeting.clone();
        let task = cx.background_executor().spawn(async move {
            let found = read_job(&lib, &read, &meeting, &target, expected.as_deref())?;
            let (current, new_cache) = match &found {
                JobRead::Cancelled | JobRead::Superseded => (None, None),
                JobRead::Finished(created) => (*created, None),
                JobRead::Pending(pending) => {
                    let bound = expected.is_some()
                        && pending.generation_run.as_deref() == expected.as_deref();
                    if bound
                        && let Some(cached) = &cached
                        && lib.meeting_json_version(&cached.dir) == Some(cached.version)
                    {
                        (cached.result_created, Some(cached.clone()))
                    } else {
                        let (dir, version, loaded) =
                            lib.find_meeting_without_segments_versioned(&meeting)?;
                        let created = target.result_created(&loaded);
                        (
                            created,
                            version.map(|version| CheckedMeeting {
                                dir,
                                version,
                                result_created: created,
                            }),
                        )
                    }
                }
                _ => (
                    target.result_created(&lib.load_meeting_without_segments(&meeting)?),
                    None,
                ),
            };
            Ok::<_, Error>((found, current, new_cache))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.checking = false;
                if let Ok((JobRead::Pending(_), _, next_cache)) = &result {
                    this.checked_meeting = next_cache.clone();
                }
                if this.run == run && this.phase.job() == Some(&job) {
                    this.apply_job_read(
                        &job,
                        result.map(|(found, current, _)| (found, current)),
                        cx,
                    );
                }
                // Events (or a new run) that arrived while reading are
                // checked again.
                if std::mem::take(&mut this.recheck) {
                    this.check_job(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Moves the followed run on from one read of `job`: the job as found
    /// and the target's result `created_at` in the meeting now.
    fn apply_job_read(
        &mut self,
        job: &JobId,
        result: Result<(JobRead, Option<DateTime<FixedOffset>>)>,
        cx: &mut Context<Self>,
    ) {
        let (count, last) = self.failures_of(job, cx);
        let (baseline, failures_before, lost_answer) = self
            .request
            .as_ref()
            .map_or((self.result_created, count, false), |r| {
                (r.baseline, r.failures_before, r.lost_answer)
            });
        let superseded = matches!(result, Ok((JobRead::Superseded, _)));
        let next = match result {
            Ok((JobRead::Cancelled, _)) => Phase::Cancelled,
            Ok((JobRead::Superseded, _)) => Phase::Idle,
            // A result newer than the baseline: this run (or, the job being
            // one at a time, a later one after it) published.
            Ok((_, Some(current))) if Some(current) != baseline => Phase::Done,
            Ok((JobRead::Pending(pending), _)) => {
                if let Some(request) = &mut self.request
                    && request.generation_run.is_none()
                {
                    request.generation_run.clone_from(&pending.generation_run);
                }
                let next = if pending.running {
                    self.retrying = None;
                    Phase::Running(job.clone())
                } else {
                    self.phase.clone()
                };
                if self.pending.as_ref() != Some(&pending) {
                    self.pending = Some(pending);
                    cx.notify();
                }
                next
            }
            // The scheduler runs it again: still followed.
            Ok((JobRead::Retrying(error), _)) => {
                let error = error.unwrap_or_default();
                if self.retrying.as_ref() != Some(&error) {
                    self.retrying = Some(error);
                    cx.notify();
                }
                Phase::Queued(job.clone())
            }
            // The stored error is the job's record: said in words here,
            // never shown as stored (WRT-04).
            Ok((JobRead::Failed(error), _)) => {
                Phase::Failed(GenerationFailure::Stored(error.unwrap_or_default()))
            }
            // The newer-result branch above has already handled success.
            Ok((JobRead::Finished(_), _)) => {
                Phase::Failed(match last.filter(|_| count > failures_before) {
                    Some(stored) => GenerationFailure::Stored(stored),
                    None if lost_answer => GenerationFailure::LostAnswer,
                    None => GenerationFailure::NoResult,
                })
            }
            Err(e) => {
                tracing::warn!(code = e.code(), "reading the generation job");
                self.phase.clone()
            }
        };
        if next == self.phase {
            return;
        }
        let finished = !next.in_flight();
        let done = next == Phase::Done;
        let pending = self.pending.take();
        self.set_phase(next, cx);
        if !finished {
            self.pending = pending;
        }
        let used = if finished {
            self.request.take().and_then(|r| r.provider)
        } else {
            None
        };
        if self.phase == Phase::Cancelled || superseded {
            cx.emit(GenerateEvent::Finished);
        }
        if done {
            if let Some(provider) = used.or_else(|| self.provider.clone()) {
                self.models_after_generation(&provider, cx);
            }
            cx.emit(GenerateEvent::Finished);
        }
    }

    // ---- instructions ----

    /// Whether the instructions disclosure is open.
    #[cfg(test)]
    pub(crate) fn instructions_open(&self) -> bool {
        self.instructions.open
    }

    #[cfg(test)]
    pub(crate) fn instructions_input(&self) -> &Entity<TextareaState> {
        &self.instructions.input
    }

    fn instructions_notice(&self, locale: Locale) -> Option<(String, bool)> {
        self.instructions
            .notice
            .as_ref()
            .map(|result| match result {
                Ok(()) => (
                    i18n::t_in(locale, Key::FeedbackGenerationInstructionsSaved).to_owned(),
                    false,
                ),
                Err(error) => (
                    failure_text(
                        i18n::t_in(locale, Key::SettingsSummariesInstructionsSaveFailed),
                        &error.user_text_in(locale),
                        i18n::t_in(locale, Key::SettingsSummariesInstructionsTextKept),
                    ),
                    true,
                ),
            })
    }

    /// Opens or closes the disclosure. The summary's is filled with the
    /// saved default the first time it opens, and again later only while
    /// the user has not changed that text; collapsing keeps the draft.
    pub fn toggle_instructions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.instructions.open = !self.instructions.open;
        self.instructions.notice = None;
        if self.instructions.open {
            let saved = match self.target {
                GenerationTarget::Summary => {
                    saved_instructions(self.state.read(cx).config()).to_owned()
                }
                GenerationTarget::Template { .. } => String::new(),
            };
            let untouched = match &self.instructions.seeded {
                None => true,
                Some(seeded) => self.instructions.input.read(cx).value().trim() == seeded.trim(),
            };
            if untouched && self.instructions.seeded.as_deref() != Some(saved.as_str()) {
                self.instructions
                    .input
                    .update(cx, |input, cx| input.set_value(saved.clone(), window, cx));
                self.instructions.seeded = Some(saved);
            }
        }
        cx.notify();
    }

    /// The draft override, if any, whether the
    /// disclosure is open or collapsed: for the summary, the draft when it
    /// differs from the saved default (an emptied field means none for this
    /// run); for a template, non-blank extra instructions. Nothing before
    /// the disclosure was first opened.
    pub fn instructions_override(&self, cx: &gpui::App) -> Option<String> {
        self.instructions.seeded.as_ref()?;
        let text = self.instructions.input.read(cx).value().to_string();
        match self.target {
            GenerationTarget::Summary => {
                (text.trim() != saved_instructions(self.state.read(cx).config())).then_some(text)
            }
            GenerationTarget::Template { .. } => (!text.trim().is_empty()).then_some(text),
        }
    }

    /// Saves the disclosure's text as the default summary instructions
    /// (`enrich instructions set --stdin`, or `clear` when blank).
    pub fn save_instructions_default(&mut self, cx: &mut Context<Self>) {
        if self.target != GenerationTarget::Summary || self.instructions.saving {
            return;
        }
        let text = self.instructions.input.read(cx).value().to_string();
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
        self.instructions.saving = true;
        self.instructions.notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let reload = this
                .update(cx, |this, cx| {
                    this.instructions.saving = false;
                    let saved = result.is_ok();
                    if saved {
                        this.instructions.seeded = Some(text.trim().to_owned());
                    }
                    this.instructions.notice = Some(result.map(|_| ()));
                    cx.notify();
                    saved.then(|| reload_config(&this.state, cx))
                })
                .ok()
                .flatten();
            if let Some(reload) = reload {
                reload.await;
            }
        })
        .detach();
    }

    // ---- rendering ----

    /// The status line: queue position or provider, model and elapsed time
    /// while the job is followed; the outcome after.
    pub fn status(&self, cx: &gpui::App) -> Option<(String, bool)> {
        let locale = i18n::locale(cx);
        match &self.phase {
            Phase::Idle => None,
            Phase::Submitting => Some((
                i18n::t_in(locale, Key::FeedbackGenerationSubmitting).into(),
                false,
            )),
            Phase::Queued(_) => {
                let position = self.pending.as_ref().map_or_else(
                    || i18n::t_in(locale, Key::ActivityBadgeQueued).to_owned(),
                    |p| queued_text_in(locale, p.ahead),
                );
                Some((
                    match &self.retrying {
                        // The attempt's stored error, in words.
                        Some(stored) => [
                            failure_text(
                                i18n::t_in(locale, Key::FeedbackGenerationRetryFailed),
                                &generation_recovery_in(locale, stored, self.target.kind()),
                                i18n::t_in(locale, Key::FeedbackGenerationRetryAgain),
                            ),
                            position,
                        ]
                        .join(" "),
                        None => position,
                    },
                    false,
                ))
            }
            Phase::Running(_) => {
                let Some(pending) = &self.pending else {
                    return Some((
                        i18n::t_in(locale, Key::FeedbackGenerationRunning).into(),
                        false,
                    ));
                };
                let provider = pending
                    .provider
                    .clone()
                    .or_else(|| self.request.as_ref().and_then(|r| r.provider.clone()));
                let Some(provider) = provider else {
                    return Some((
                        i18n::t_in(locale, Key::FeedbackGenerationRunning).into(),
                        false,
                    ));
                };
                let model = pending
                    .model
                    .clone()
                    .or_else(|| self.request.as_ref().and_then(|r| r.model.clone()));
                let label = run_model_label(
                    locale,
                    self.state.read(cx).config(),
                    &provider,
                    model.as_deref(),
                );
                Some((
                    running_status_text_in(locale, &self.name(&provider, cx), label),
                    false,
                ))
            }
            Phase::Done => Some((
                match &self.target {
                    GenerationTarget::Summary => {
                        i18n::t_in(locale, Key::FeedbackGenerationSummaryDone).into()
                    }
                    GenerationTarget::Template { name, .. } => i18n::fmt_in(
                        locale,
                        Key::FeedbackGenerationTemplateDone,
                        &[("name", name.text_in(locale))],
                    ),
                },
                false,
            )),
            Phase::Cancelled => Some((
                match self.target {
                    GenerationTarget::Summary => {
                        i18n::t_in(locale, Key::FeedbackGenerationSummaryCanceled)
                    }
                    GenerationTarget::Template { .. } => {
                        i18n::t_in(locale, Key::FeedbackGenerationTemplateCanceled)
                    }
                }
                .into(),
                false,
            )),
            Phase::Restored => Some((
                i18n::t_in(locale, Key::FeedbackGenerationRestored).into(),
                false,
            )),
            Phase::Failed(failure) => Some((failure.text_in(locale, &self.target), true)),
        }
    }

    /// Elapsed seconds of a running generation job, shown in a non-live
    /// `Role::Timer` beside the live status line (ACC-18).
    pub fn running_elapsed(&self) -> Option<i64> {
        if !matches!(self.phase, Phase::Running(_)) {
            return None;
        }
        let pending = self.pending.as_ref()?;
        Some(
            (chrono::Utc::now().fixed_offset() - pending.since)
                .num_seconds()
                .max(0),
        )
    }
}

impl Render for GeneratePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.target == GenerationTarget::Summary {
            return self.render_overview(window, cx).into_any_element();
        }
        kit::stack()
            .children(self.render_status(cx))
            .into_any_element()
    }
}

gpui::actions!(generation_options, [SubmitGeneration]);

pub(crate) const OPTIONS_CONTEXT: &str = "BroScribeGenerationOptions";

pub(crate) fn destination_summary(locale: Locale, row: &ProviderRow) -> String {
    let name = row.origin.as_ref().map_or_else(
        || row.name.clone(),
        |origin| format!("{} ({origin})", row.name),
    );
    let key = match row.location {
        ProviderLocation::Local => Key::GenerateSentLocal,
        ProviderLocation::Cloud => Key::GenerateSentCloud,
        ProviderLocation::Cli => Key::GenerateSentCli,
        ProviderLocation::Unknown => Key::GenerateSentUnknown,
    };
    i18n::fmt_in(locale, key, &[("provider", &name)])
}

fn destination(locale: Locale, row: &ProviderRow) -> String {
    let destination = destination_summary(locale, row);
    format!(
        "{destination} {}",
        i18n::t_in(locale, Key::GenerateSentData)
    )
}

pub(crate) fn provider_option(locale: Locale, row: &ProviderRow) -> OptionItem {
    let location = i18n::t_in(
        locale,
        match row.location {
            ProviderLocation::Local => Key::GenerateLocal,
            ProviderLocation::Cloud => Key::GenerateCloud,
            ProviderLocation::Cli => Key::StartupStageCliLocation,
            ProviderLocation::Unknown => Key::GenerateLocationUnknown,
        },
    );
    let destination = row.origin.as_deref().unwrap_or(location);
    OptionItem::new(&row.id, format!("{} · {destination}", row.name))
}

type ProviderFocus = std::rc::Rc<std::cell::RefCell<Option<gpui::FocusHandle>>>;

impl GeneratePanel {
    fn selected_row(&self) -> Option<&ProviderRow> {
        self.provider.as_deref().and_then(|id| self.row(id))
    }

    fn disabled_reason(&self, cx: &App) -> Option<String> {
        if self.can_generate() {
            return None;
        }
        Some(if self.phase.in_flight() {
            i18n::t(Key::FeedbackGenerationPending, cx).into()
        } else if self.meeting_busy {
            i18n::t(Key::FeedbackGenerationMeetingPending, cx).into()
        } else if self.definition_missing {
            i18n::t(Key::FeedbackGenerationTemplateDeleted, cx).into()
        } else if self.providers.is_none() {
            i18n::t(Key::FeedbackGenerationLookupProviders, cx).into()
        } else if let Some(row) = self.selected_row() {
            if self.pending_choice.is_some()
                || (self.models.loading
                    && self.models.previous.is_none()
                    && matches!(self.choice, Some(ModelChoice::Listed(_))))
            {
                i18n::t(Key::SettingsProvidersListingModels, cx).into()
            } else if self.refreshed_choice {
                i18n::t(Key::FeedbackGenerationChooseAgain, cx).into()
            } else {
                i18n::fmt(
                    Key::FeedbackGenerationChooseModel,
                    &[("provider", &row.name)],
                    cx,
                )
            }
        } else {
            i18n::t(Key::FeedbackGenerationChooseProvider, cx).into()
        })
    }

    fn seed_other(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(model) = self.preselected_other.take() {
            self.other
                .update(cx, |input, cx| input.set_value(model, window, cx));
        }
    }

    fn generation_fields(&self, provider_focus: Option<ProviderFocus>, cx: &Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let idle = !self.phase.in_flight();
        let rows = self.providers.as_ref().and_then(|v| v.as_ref().ok());
        // The design draws Provider and Model as dropdown selects, one
        // control each with the turned-on providers (and their models)
        // listed in it, not as radio groups; their open lists are named,
        // counted and placed through `ui::select::option_row`.
        let provider = Picker::new(
            "generate-provider",
            i18n::t(Key::SettingsProvidersDefaultProviderLabel, cx),
            rows.into_iter()
                .flatten()
                .map(|row| provider_option(locale, row))
                .collect(),
            self.provider.as_deref().unwrap_or_default(),
            cx,
            |this, id, _, cx| this.choose_provider(id.to_owned(), cx),
        )
        .disabled(!idle)
        .when_some(provider_focus, Picker::track_control_focus);
        // The options are narrow wherever they open (a 25 rem popover, or
        // the dialog in a narrow window): each label sits above its control,
        // so the control has the surface's width. Beside a 6 rem label the
        // provider's name was cut ("Local notes model · Command-li…") at
        // every text size.
        let field = |id, label, control: gpui::AnyElement| {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .child(text_line(id, Role::Label, label).flex_none())
                .child(div().w_full().flex_1().min_w_0().child(control))
        };
        let mut form = kit::stack().w_full().min_w_0().child(field(
            "generate-provider-label",
            i18n::t(Key::SettingsProvidersDefaultProviderLabel, cx),
            provider.into_any_element(),
        ));
        if let Some(row) = self.selected_row() {
            form = form.child(self.destination_line(row, cx));
            let list = self.model_list(cx);
            let config = self.state.read(cx).config();
            let options = model_options(locale, config, row, list.as_ref());
            let selected = match &self.choice {
                Some(ModelChoice::Default) => "default".into(),
                Some(ModelChoice::Other) => "other".into(),
                Some(ModelChoice::Listed(id)) => format!("model:{id}"),
                None => String::new(),
            };
            let listing = self.models.loading && self.models.previous.is_none();
            let model = Picker::new(
                "generate-model",
                i18n::t(Key::SettingsProvidersDefaultModelLabel, cx),
                options,
                if listing { String::new() } else { selected },
                cx,
                |this, id, _, cx| this.choose_model(ModelChoice::from_picker(id), cx),
            )
            .placeholder(if listing {
                i18n::t(Key::SettingsProvidersListingModels, cx)
            } else {
                i18n::t(Key::GenerateChooseModel, cx)
            })
            .disabled(!idle || listing);
            // The refresh action must not take space from the model name or
            // the list of models, which uses the field's measured width.
            form = form
                .child(field(
                    "generate-model-label",
                    i18n::t(Key::SettingsProvidersDefaultModelLabel, cx),
                    model.into_any_element(),
                ))
                .child(
                    button(
                        "models-refresh",
                        i18n::t(Key::PeopleSectionRefresh, cx),
                        idle && !self.models.loading,
                        cx,
                        |this, _, cx| this.refresh_models(cx),
                    )
                    .ghost()
                    .small()
                    .icon(gpui::component::IconName::RefreshCw)
                    .tooltip(i18n::t(Key::GenerateRefreshHint, cx)),
                );
            if self.models.loading {
                form = form.child(status_line(
                    self.live_id("models-loading"),
                    StatusKind::Pending,
                    i18n::t(Key::SettingsProvidersListingModels, cx),
                    cx,
                ));
            } else if list.as_ref().is_some_and(|list| list.models.is_empty()) {
                form = form.child(
                    text_line(
                        "models-unlisted",
                        Role::Label,
                        i18n::fmt(
                            Key::FeedbackGenerationModelsNone,
                            &[("provider", &row.name)],
                            cx,
                        ),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                );
            }
            if let Some(error) = &self.models.error {
                form = form.child(kit::retry_line_with_id(
                    self.live_id("models-error"),
                    self.live_id("models-retry"),
                    error.text_in(i18n::locale(cx)),
                    cx,
                    |this, _, cx| this.refresh_models(cx),
                ));
            }
            if self.choice == Some(ModelChoice::Other) {
                form = form.child(kit::field(
                    "model-other-label",
                    i18n::t(Key::SettingsProvidersModelNameLabel, cx),
                    None,
                    |label| Input::new(&self.other).aria_label(label).disabled(!idle),
                    cx,
                ));
                if let Some(error) = &self.other_error {
                    form = form.child(status_line(
                        self.live_id("model-other-error"),
                        StatusKind::Failed,
                        i18n::t(*error, cx),
                        cx,
                    ));
                }
            }
        }
        if let Some(reason) = self
            .disabled_reason(cx)
            .filter(|_| !self.models.loading || self.pending_choice.is_none())
        {
            form = form.child(status_line(
                self.live_id("disabled"),
                StatusKind::Info,
                reason,
                cx,
            ));
        }
        form = form.children(self.render_instructions(idle, cx));
        if self.target == GenerationTarget::Summary {
            let standard = i18n::t(Key::GenerateStandard, cx);
            let default = self
                .state
                .read(cx)
                .config()
                .enrichment
                .default_template
                .as_deref();
            let name = default
                .map(|id| {
                    self.templates
                        .iter()
                        .find(|(key, _)| key == id)
                        .map_or(id, |(_, name)| name.text_in(locale))
                })
                .unwrap_or(standard);
            let mut options = vec![
                OptionItem::new(
                    "default",
                    i18n::fmt(Key::GenerateSavedTemplate, &[("name", name)], cx),
                ),
                OptionItem::new("template:", standard),
            ];
            options.extend(
                self.templates.iter().map(|(id, name)| {
                    OptionItem::new(format!("template:{id}"), name.text_in(locale))
                }),
            );
            if let Some(id) = &self.template_override
                && !id.is_empty()
                && !self.templates.iter().any(|(key, _)| key == id)
            {
                options.push(OptionItem::new(format!("template:{id}"), id.clone()));
            }
            let selected = self
                .template_override
                .as_ref()
                .map_or_else(|| "default".to_owned(), |id| format!("template:{id}"));
            let label = i18n::t(Key::GenerateSummaryTemplate, cx);
            let picker = Picker::new(
                "generate-template",
                label,
                options,
                selected,
                cx,
                |this, id, _, cx| {
                    this.template_override = id.strip_prefix("template:").map(str::to_owned);
                    cx.notify();
                },
            )
            .disabled(!idle);
            form = form.child(field(
                "generate-template-label",
                label,
                picker.into_any_element(),
            ));
            if self.template_error {
                form = form.child(status_line(
                    "generate-template-error",
                    StatusKind::Failed,
                    i18n::t(Key::TemplatesLoadFailed, cx),
                    cx,
                ));
            }
        }
        form
    }

    fn destination_line(&self, row: &ProviderRow, cx: &App) -> gpui::Stateful<Div> {
        text_line(
            "generate-destination",
            Role::Label,
            destination(i18n::locale(cx), row),
        )
        .text_role(TextRole::Caption)
        .text_color(cx.theme().muted_foreground)
    }

    fn narrow_options(&self, window: &Window) -> bool {
        let width = if self.options_width > gpui::px(0.) {
            self.options_width
        } else {
            window.viewport_size().width
        };
        width < window.rem_size() * 30.
    }

    pub(crate) fn show_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_loaded(cx);
        self.open_options(OptionsAnchor::Header, window, cx);
    }

    fn load_summary_templates(&mut self, cx: &mut Context<Self>) {
        if self.target == GenerationTarget::Summary {
            let dir = self.state.read(cx).paths().data_dir.clone();
            let load = cx
                .background_executor()
                .spawn(async move { crate::views::template_catalog::list_templates(&dir) });
            self.template_load = Some(cx.spawn(async move |this, cx| {
                let result = load.await;
                this.update(cx, |this, cx| {
                    this.template_error = result.is_err();
                    this.templates = result
                        .unwrap_or_default()
                        .iter()
                        .map(|t| (t.id.clone(), TemplateName::from(t)))
                        .collect();
                    cx.notify();
                })
                .ok();
            }));
        }
    }

    fn open_options(&mut self, anchor: OptionsAnchor, window: &mut Window, cx: &mut Context<Self>) {
        if self.options.is_some() || self.phase.in_flight() {
            return;
        }
        self.load_summary_templates(cx);
        self.copied = false;
        self.options = Some(anchor);
        if anchor == OptionsAnchor::Header {
            self.header_focus.focus(window, cx);
        }
        self.options_opener = window.focused(cx);
        self.focus_provider = true;
        self.options_dialog = self.narrow_options(window)
            && window.root::<gpui::component::Root>().flatten().is_some();
        if self.options_dialog {
            let panel = cx.weak_entity();
            let close = panel.clone();
            window.open_dialog(cx, move |dialog, window, cx| {
                // Follow the text size and window, which can change while open.
                let width =
                    (window.rem_size() * 25.).min(window.viewport_size().width - gpui::px(24.));
                // BroScribe's dialogs stand on the popover ground, not the desk.
                let dialog = dialog.bg(cx.theme().popover);
                let Ok((body, actions)) =
                    panel.update(cx, |panel, cx| panel.options_content(window, cx))
                else {
                    return dialog;
                };
                let close = close.clone();
                dialog
                    .width(width)
                    .close_button(false)
                    .scroll_body("generate-options-dialog-body", body)
                    .footer(actions)
                    .on_close(move |_, _, cx| {
                        close
                            .update(cx, |panel, cx| {
                                panel.options = None;
                                panel.options_dialog = false;
                                panel.options_opener = None;
                                panel.focus_invalid = None;
                                cx.notify();
                            })
                            .ok();
                    })
            });
        }
        cx.notify();
    }

    fn close_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.options = None;
        self.options_focus_out = None;
        self.focus_invalid = None;
        if std::mem::take(&mut self.options_dialog) {
            window.close_dialog(cx);
        }
        if let Some(opener) = self.options_opener.take() {
            opener.focus(window, cx);
        }
        cx.notify();
    }

    fn submit_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.generate(window, cx);
        if self.phase.in_flight() {
            self.close_options(window, cx);
        }
    }

    fn settings_button(&self, cx: &Context<Self>) -> Button {
        button(
            "open-ai-providers",
            i18n::t(Key::TemplatesSetup, cx),
            true,
            cx,
            |this, _, cx| {
                this.open_provider_settings(cx);
            },
        )
        .outline()
        .small()
    }

    /// Both surfaces pin actions below the scrolling form.
    fn options_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> (Div, Div) {
        self.seed_other(window, cx);
        let (title, label, replace_note, no_provider) = match (&self.target, self.has_enrichment())
        {
            (GenerationTarget::Summary, false) => (
                i18n::t(Key::ShortcutsLabelGenerateSummary, cx).to_owned(),
                i18n::t(Key::GenerateSubmit, cx),
                None,
                i18n::t(Key::GenerateEnable, cx),
            ),
            (GenerationTarget::Summary, true) => (
                i18n::t(Key::GenerateRegenerateTitle, cx).to_owned(),
                i18n::t(Key::GenerateRegenerate, cx),
                Some(i18n::t(Key::GenerateReplace, cx)),
                i18n::t(Key::GenerateEnable, cx),
            ),
            (GenerationTarget::Template { name, .. }, has_result) => {
                let label = i18n::t(
                    if has_result {
                        Key::TemplatesRunAgain
                    } else {
                        Key::TemplatesRun
                    },
                    cx,
                );
                (
                    format!("{label} {}", name.text_in(i18n::locale(cx))),
                    label,
                    has_result.then(|| i18n::t(Key::TemplatesReplaces, cx)),
                    i18n::t(Key::TemplatesEnableProvider, cx),
                )
            }
        };
        // Both layouts put the actions outside the scrolling form. Keep
        // the submit shortcut active when focus moves to either button.
        let submit_region = |region: Div, cx: &Context<Self>| {
            region.key_context(OPTIONS_CONTEXT).on_action(cx.listener(
                |this, _: &SubmitGeneration, window, cx| {
                    this.submit_options(window, cx);
                },
            ))
        };
        let mut body = submit_region(kit::stack(), cx)
            // In a narrow panel the options are a toolkit dialog, which
            // takes its name from this heading; as a popover, its layer
            // names it.
            .child(if self.options_dialog {
                kit::dialog_heading("generate-title", title)
            } else {
                heading("generate-title", title)
            });
        if matches!(&self.providers, Some(Ok(rows)) if !rows.is_empty()) {
            let focus = if let Some(invalid) = self.focus_invalid.take() {
                self.focus_provider = false;
                window.defer(cx, move |window, cx| invalid.focus(window, cx));
                None
            } else {
                std::mem::take(&mut self.focus_provider).then(|| {
                    let focus =
                        std::rc::Rc::new(std::cell::RefCell::new(None::<gpui::FocusHandle>));
                    let target = focus.clone();
                    window.defer(cx, move |window, cx| {
                        if let Some(handle) = target.borrow().as_ref() {
                            handle.focus(window, cx);
                        }
                    });
                    focus
                })
            };
            body = body.child(self.generation_fields(focus, cx));
        } else if let Some(status) = self.provider_status(cx) {
            body = body.child(status);
        } else {
            body = body.child(text_line("options-no-provider", Role::Status, no_provider));
            body = body.child(self.settings_button(cx));
        }
        if let Some(note) = replace_note {
            body = body.child(
                text_line("generate-replace-note", Role::Label, note)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
            );
        }
        let instructions_error = self.instructions_error(i18n::locale(cx), cx);
        let can_submit = self.can_generate() && instructions_error.is_none();
        let hint = crate::ui::keymap::shortcuts(
            broscribe_platform_native::NativePlatform::host_platform(),
        )
        .into_iter()
        .find(|row| row.keys == "secondary-enter" && row.action.partial_eq(&SubmitGeneration))
        .and_then(|row| row.keystroke(cx));
        let actions = div()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap_2()
            .child(
                button(
                    "generation-cancel",
                    i18n::t(Key::CommonCancel, cx),
                    true,
                    cx,
                    |this, window, cx| this.close_options(window, cx),
                )
                .ghost(),
            )
            .child(
                kit::primary(
                    button("generate", label, can_submit, cx, |this, window, cx| {
                        this.submit_options(window, cx)
                    }),
                    !can_submit,
                    cx,
                )
                .when_some(
                    self.disabled_reason(cx).or(instructions_error),
                    |button, reason| kit::disable_with_reason(button, true, reason, cx),
                ),
            )
            .children(hint.map(|keystroke| {
                use gpui::base::TestTextExt as _;
                let label = gpui::component::kbd::Kbd::format(&keystroke);
                div()
                    .flex_none()
                    .self_center()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .test_text(label.clone())
                    .child(label)
            }));
        (body, submit_region(actions.flex_none(), cx))
    }

    fn provider_status(&self, cx: &Context<Self>) -> Option<gpui::AnyElement> {
        match &self.providers {
            None => Some(
                status_line(
                    self.live_id("providers-loading"),
                    StatusKind::Pending,
                    i18n::t(Key::FeedbackGenerationLookupProviders, cx),
                    cx,
                )
                .into_any_element(),
            ),
            Some(Err(error)) => Some(
                kit::retry_line_with_id(
                    self.live_id("providers-error"),
                    "providers-retry",
                    provider_failure_in(i18n::locale(cx), error),
                    cx,
                    |this, _, cx| this.retry_providers(cx),
                )
                .w_full()
                .min_w_0()
                .into_any_element(),
            ),
            Some(Ok(_)) => None,
        }
    }

    /// The tab owns catalog availability. The row loads models when Run opens.
    pub(crate) fn template_run_trigger(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let GenerationTarget::Template { id, name } = &self.target else {
            unreachable!("only templates have Run controls");
        };
        let name = name.text_in(i18n::locale(cx));
        let (verb, description) = if self.has_enrichment() {
            (
                i18n::t(Key::TemplatesRunAgain, cx),
                i18n::fmt(Key::TemplatesRerunHint, &[("name", name)], cx),
            )
        } else {
            (
                i18n::t(Key::TemplatesRun, cx),
                i18n::fmt(Key::TemplatesRunHint, &[("name", name)], cx),
            )
        };
        let enabled = !self.phase.in_flight();
        let trigger = kit::disable_action(
            Button::new(SharedString::from(format!("template-run-{id}")))
                .label(format!("{verb}…"))
                .accessibility_label(format!("{verb}… {name}"))
                .tooltip(description)
                .outline()
                .small()
                .track_focus(&self.header_focus),
            !enabled,
            cx,
        );
        self.options_trigger(trigger, enabled, window, cx)
    }

    fn options_trigger(
        &self,
        trigger: Button,
        enabled: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let open = self.options.is_some() && !self.options_dialog;
        if !open {
            if !enabled {
                return trigger.into_any_element();
            }
            if self.narrow_options(window)
                && window.root::<gpui::component::Root>().flatten().is_some()
            {
                return trigger
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_options(window, cx);
                    }))
                    .into_any_element();
            }
        }
        let entity = cx.weak_entity();
        Popover::new("generate-options")
            .anchor(gpui::Anchor::TopRight)
            .w(rems(25.))
            .p_4()
            .trigger(trigger)
            .open(open)
            .overlay_closable(true)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                if *open {
                    this.ensure_loaded(cx);
                    this.load_summary_templates(cx);
                    this.options = Some(OptionsAnchor::Header);
                    this.focus_provider = true;
                    this.options_opener = Some(this.header_focus.clone());
                    this.copied = false;
                } else {
                    this.close_options(window, cx);
                }
                cx.notify();
            }))
            .content(kit::layered(
                "generate-options-layer",
                i18n::t(
                    if self.target == GenerationTarget::Summary {
                        Key::GenerateSummaryOptions
                    } else {
                        Key::GenerateTemplateOptions
                    },
                    cx,
                ),
                move |popover, window, cx| {
                    entity
                        .update(cx, |this, cx| {
                            if this.options_focus_out.is_none() {
                                this.options_focus_out = Some(cx.on_focus_out(
                                    &popover.focus_handle(cx),
                                    window,
                                    |this, _, _, cx| {
                                        this.options = None;
                                        this.options_opener = None;
                                        this.options_focus_out = None;
                                        this.focus_invalid = None;
                                        cx.notify();
                                    },
                                ));
                            }
                            this.popover_form(window, cx)
                        })
                        .unwrap_or_else(|_| div())
                },
            ))
            .into_any_element()
    }

    fn popover_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (body, actions) = self.options_content(window, cx);
        // Reserve the popover padding, border and viewport margins.
        let height = window.viewport_size().height - window.rem_size() * 2. - gpui::px(18.);
        kit::stack()
            .w_full()
            .max_h(height.max(gpui::px(0.)))
            .child(
                kit::scroll_y("generate-options-popover-body")
                    .min_h_0()
                    .w_full()
                    .child(body.w_full()),
            )
            .child(actions)
    }

    fn summary_destination(&self, id: &str, row: &ProviderRow, locale: Locale) -> String {
        let template = if id.is_empty() {
            i18n::t_in(locale, Key::GenerateStandard)
        } else {
            self.templates
                .iter()
                .find(|(key, _)| key == id)
                .map_or(id, |(_, name)| name.text_in(locale))
        };
        let destination = destination_summary(locale, row);
        format!("{template} · {destination}")
    }

    fn retry_destination(&self, locale: Locale) -> Option<String> {
        let submission = self.last_submission.as_ref()?;
        let row = self.row(&submission.selection.provider)?;
        Some(self.summary_destination(
            submission.template.as_deref().unwrap_or_default(),
            row,
            locale,
        ))
    }

    pub(crate) fn summary_run_details(&self, cx: &App) -> Option<gpui::Stateful<Div>> {
        if self.phase.in_flight() {
            return None;
        }
        let row = self.selected_row()?;
        let locale = i18n::locale(cx);
        let default = self
            .state
            .read(cx)
            .config()
            .enrichment
            .default_template
            .as_deref();
        let id = self
            .template_override
            .as_deref()
            .or(default)
            .unwrap_or_default();
        Some(
            text_line(
                "summary-run-details",
                Role::Note,
                self.summary_destination(id, row, locale),
            )
            .text_role(TextRole::Caption)
            .min_w_0()
            .whitespace_normal()
            .tooltip(kit::title_tooltip(
                i18n::t(Key::GenerateSentData, cx).to_owned(),
            )),
        )
    }

    fn render_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        self.seed_other(window, cx);
        let has_result = self.summary_credit.is_some();
        let no_providers = matches!(&self.providers, Some(Ok(rows)) if rows.is_empty());
        let enabled = !self.phase.in_flight()
            && matches!(&self.providers, Some(Ok(rows)) if !rows.is_empty());
        let label = i18n::t(Key::GenerateSummaryOptions, cx);
        let trigger = kit::disable_action(
            Button::new("regenerate")
                .icon(gpui::component::IconName::ChevronDown)
                .accessibility_label(label)
                .tooltip(label)
                .outline()
                .small()
                .track_focus(&self.header_focus),
            !enabled,
            cx,
        );
        let mut header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .children(self.restore_control(cx))
            .when(has_result, |row| {
                row.child(
                    button(
                        "overview-copy",
                        i18n::t(Key::MenuEditCopy, cx),
                        true,
                        cx,
                        |_, _, cx| cx.emit(GenerateEvent::CopySummary),
                    )
                    .ghost()
                    .small()
                    .icon(gpui::component::IconName::Copy)
                    .accessibility_label(i18n::t(Key::GenerateCopySummary, cx)),
                )
            })
            .when(self.copied, |row| {
                row.child(status_line(
                    "overview-copied",
                    StatusKind::Done,
                    i18n::t(Key::TemplatesCopied, cx),
                    cx,
                ))
            });
        let has_open_popover = self.options.is_some() && !self.options_dialog;
        if has_result && no_providers && !has_open_popover && !self.phase.in_flight() {
            header = header
                .child(
                    text_line(
                        "summary-provider-needed",
                        Role::Status,
                        i18n::t(Key::GenerateEnableAgain, cx),
                    )
                    .min_w_0()
                    .max_w_full()
                    .whitespace_normal()
                    .text_role(TextRole::Caption),
                )
                .child(self.settings_button(cx).link());
        } else {
            let verb = if self.phase.in_flight() {
                Key::FeedbackGenerationRunning
            } else if has_result {
                Key::GenerateRegenerate
            } else {
                Key::ShortcutsLabelGenerateSummary
            };
            let mut primary = button(
                "generate-summary",
                i18n::t(verb, cx),
                self.can_generate(),
                cx,
                |this, window, cx| this.generate(window, cx),
            )
            .small();
            if let Some(reason) = self.disabled_reason(cx) {
                primary = primary.tooltip(reason);
            } else if has_result {
                primary = primary.tooltip(i18n::t(Key::GenerateReplace, cx));
            }
            header = header.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .max_w_full()
                    .child(kit::primary(primary, !self.can_generate(), cx))
                    .child(self.options_trigger(trigger, enabled, window, cx)),
            );
        }
        // Let long notices wrap to the card, including those inside a row
        // of actions. A start-aligned stack measures them at natural width.
        let mut panel = kit::stack()
            .items_stretch()
            .min_w_0()
            .w_full()
            .child(header);
        if !has_result && !self.phase.in_flight() && !matches!(self.phase, Phase::Failed(_)) {
            panel = panel.child(crate::ui::subheading(
                "summary-empty",
                i18n::t(Key::GenerateEmpty, cx),
            ));
        }
        if !has_result {
            panel = panel.children(self.summary_run_details(cx));
        }
        if has_result && self.stale {
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(status_line(
                        "summary-stale",
                        StatusKind::Attention,
                        i18n::t(Key::GenerateStale, cx),
                        cx,
                    ))
                    .when(enabled, |row| {
                        row.child(
                            button(
                                "stale-regenerate",
                                i18n::t(Key::MeetingAboutRegenerate, cx),
                                true,
                                cx,
                                |this, window, cx| {
                                    this.open_options(OptionsAnchor::Stale, window, cx);
                                },
                            )
                            .link()
                            .small(),
                        )
                    }),
            );
        }
        if let Some(line) = self.render_status(cx) {
            panel = panel.child(line);
        }
        if self.options.is_none() {
            panel = panel.children(self.provider_status(cx));
        }
        if has_result || self.phase.in_flight() || matches!(self.phase, Phase::Failed(_)) {
            return panel;
        }
        if no_providers {
            panel = panel.child(kit::empty_state(
                "summary-no-provider-title",
                i18n::t(Key::GenerateNeedsProvider, cx),
                text_line(
                    "providers-none",
                    Role::Status,
                    i18n::t(Key::GenerateProvidersOff, cx),
                ),
                false,
                None,
                Some(self.settings_button(cx)),
                cx,
            ));
        } else if let Some(reason) = self.disabled_reason(cx) {
            panel = panel.child(status_line(
                self.live_id("disabled"),
                StatusKind::Pending,
                reason,
                cx,
            ));
        }
        panel
    }

    pub(crate) fn summary_credit(&self, cx: &App) -> Option<Div> {
        let credit = self.summary_credit.as_ref()?;
        let locale = i18n::locale(cx);
        let (words, spoken) = crate::views::meeting::credit_text(
            locale,
            Key::ResultSummary,
            &self.name(&credit.provider, cx),
            credit.model.as_deref(),
            credit.requested.as_deref(),
            credit.reported,
            (
                &crate::ui::format::local_date_time_in(locale, &credit.created),
                &crate::ui::format::spoken_date_time_in(locale, &credit.created),
            ),
        );
        #[cfg(test)]
        let words = gpui::base::TestTextExt::test_text(words.clone(), words);
        Some(
            kit::stack()
                .w_full()
                .child(
                    div()
                        .id("enrichment-credit")
                        .aria_label(spoken)
                        .role(Role::Label)
                        .text_role(TextRole::Caption)
                        .debug_selector(|| "enrichment-credit".into())
                        .w_full()
                        .whitespace_normal()
                        .text_color(cx.theme().muted_foreground)
                        .child(words),
                )
                .children(
                    credit
                        .instructions
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(|instructions| credit_instructions(locale, instructions)),
                )
                .child(
                    text_line(
                        "summary-ai-note",
                        Role::Label,
                        i18n::t_in(locale, Key::ResultNote),
                    )
                    .w_full()
                    .whitespace_normal()
                    .text_role(TextRole::Caption)
                    .text_color(crate::ui::brand::brand(cx).ai_foreground),
                ),
        )
    }
}

fn credit_instructions(locale: Locale, instructions: &str) -> Popover {
    let title = i18n::t_in(locale, Key::ResultInstructionsTitle);
    let text: SharedString = instructions.to_owned().into();
    Popover::new("credit-instructions-popover")
        .anchor(gpui::Anchor::TopRight)
        .w(rems(25.))
        .overlay_closable(true)
        .trigger(
            Button::new("credit-instructions")
                .link()
                .xsmall()
                .label(i18n::t_in(locale, Key::ResultInstructions))
                .tooltip(text.clone()),
        )
        .child(kit::popover_layer(
            "credit-instructions-layer",
            title,
            kit::scroll_y("credit-instructions-text")
                .text_region(title)
                .max_h(rems(15.))
                .child(
                    div()
                        .id("credit-instructions-words")
                        .role(Role::Label)
                        .aria_label(text.clone())
                        .child(SelectableText::new("credit-instructions-run", text)),
                ),
        ))
}

impl GeneratePanel {
    /// The ID of one of the panel's live (Status or Alert) lines, with the
    /// target in it: the live announcer keys a window's lines by ID, so two
    /// panels open in one window (two templates) never share one, and one
    /// panel's text is never taken for a change of the other's (ACC-01).
    fn live_id(&self, part: &str) -> SharedString {
        match &self.target {
            GenerationTarget::Summary => format!("generate-summary-{part}"),
            GenerationTarget::Template { id, .. } => format!("generate-template-{id}-{part}"),
        }
        .into()
    }

    pub(crate) fn set_can_restore(&mut self, can_restore: bool, cx: &mut Context<Self>) {
        if self.can_restore != can_restore {
            self.can_restore = can_restore;
            cx.notify();
        }
    }

    pub(crate) fn restore_control(&self, cx: &Context<Self>) -> Option<Button> {
        let expected = self
            .result_created
            .filter(|_| self.can_restore && !self.phase.in_flight() && !self.meeting_busy)?;
        let label = match self.target {
            GenerationTarget::Summary => Key::FeedbackGenerationRestoreSummary,
            GenerationTarget::Template { .. } => Key::FeedbackGenerationRestoreResult,
        };
        Some(
            button(
                self.live_id("restore"),
                i18n::t(label, cx),
                !self.editing_generation,
                cx,
                move |this, _, cx| {
                    if this.result_created == Some(expected)
                        && this.can_restore
                        && !this.phase.in_flight()
                        && !this.meeting_busy
                    {
                        let meeting = this.meeting_id.as_str();
                        let date = expected.to_rfc3339();
                        let command = match &this.target {
                            GenerationTarget::Summary => {
                                args(["enrich", "restore", meeting, "--expect", &date])
                            }
                            GenerationTarget::Template { id, .. } if id.starts_with('-') => {
                                args(["templates", "restore", meeting, "--expect", &date, "--", id])
                            }
                            GenerationTarget::Template { id, .. } => {
                                args(["templates", "restore", meeting, id, "--expect", &date])
                            }
                        };
                        this.edit_generation(command, Phase::Restored, cx);
                    }
                },
            )
            .link()
            .small(),
        )
    }

    fn cancel_control(&self, cx: &Context<Self>) -> Option<Button> {
        let job = self.phase.job()?.clone();
        let token = self.request.as_ref()?.generation_run.clone()?;
        let follow = self.run;
        Some(
            button(
                self.live_id("cancel"),
                i18n::t(Key::CommonCancel, cx),
                !self.editing_generation,
                cx,
                move |this, _, cx| {
                    if this.run == follow && this.phase.job() == Some(&job) {
                        this.edit_generation(
                            args(["queue", "cancel", job.as_str(), "--run", &token]),
                            Phase::Cancelled,
                            cx,
                        );
                    }
                },
            )
            .ghost()
            .small(),
        )
    }

    fn edit_generation(
        &mut self,
        command: Vec<std::ffi::OsString>,
        outcome: Phase,
        cx: &mut Context<Self>,
    ) {
        if self.editing_generation {
            return;
        }
        self.edit_error = None;
        self.editing_generation = true;
        let follow = self.run;
        let task = self.state.read(cx).run_cli(command, ChildKind::Command, cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.editing_generation = false;
                if this.run == follow {
                    match result {
                        Ok(_) => {
                            if outcome == Phase::Restored {
                                this.can_restore = false;
                            }
                            this.meeting_busy = false;
                            this.request = None;
                            this.set_phase(outcome, cx);
                            cx.emit(GenerateEvent::Finished);
                        }
                        Err(error) => {
                            this.edit_error = Some(error);
                            this.check_job(cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The status line and, while a job is followed, the elapsed timer and hint.
    pub(crate) fn render_status(&self, cx: &Context<Self>) -> Option<Div> {
        let locale = i18n::locale(cx);
        let Some((mut text, error)) = self.status(cx) else {
            return self.edit_error.as_ref().map(|error| {
                div().w_full().child(status_line(
                    self.live_id("edit-error"),
                    StatusKind::Failed,
                    error.user_text_in(locale),
                    cx,
                ))
            });
        };
        let failed_attempt = self
            .retrying
            .as_ref()
            .filter(|_| matches!(self.phase, Phase::Queued(_)));
        if failed_attempt.is_some() {
            text = self.pending.as_ref().map_or_else(
                || i18n::t_in(locale, Key::ActivityBadgeQueued).to_owned(),
                |p| queued_text_in(locale, p.ahead),
            );
        }
        let elapsed = self.running_elapsed();
        let theme = cx.theme();
        Some(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .children(self.edit_error.as_ref().map(|error| {
                    status_line(
                        self.live_id("edit-error"),
                        StatusKind::Failed,
                        error.user_text_in(locale),
                        cx,
                    )
                }))
                .children(failed_attempt.map(|error| {
                    status_line(
                        self.live_id("retrying"),
                        StatusKind::Attention,
                        generation_failure_in(
                            locale,
                            &self.target,
                            &generation_recovery_in(locale, error, self.target.kind()),
                        ),
                        cx,
                    )
                }))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child({
                            let kind = if error {
                                StatusKind::Failed
                            } else if self.phase.in_flight() {
                                StatusKind::Pending
                            } else {
                                StatusKind::Done
                            };
                            if elapsed.is_some() {
                                crate::ui::kit::status_without_wait_clock(
                                    self.live_id("status"),
                                    kind,
                                    text,
                                    cx,
                                )
                            } else {
                                status_line(self.live_id("status"), kind, text, cx)
                            }
                        })
                        .children(self.cancel_control(cx))
                        .when_some(elapsed, |el, seconds| {
                            el.child(
                                timer_line(
                                    "generate-elapsed",
                                    i18n::t_in(locale, Key::FeedbackGenerationElapsed),
                                    crate::ui::format::spoken_duration_in(
                                        locale,
                                        seconds.max(0) as u64,
                                    ),
                                    elapsed_text(seconds),
                                )
                                .text_role(TextRole::Caption)
                                .text_color(theme.muted_foreground),
                            )
                        })
                        .when(error && self.target == GenerationTarget::Summary, |row| {
                            let retry = self
                                .retry_destination(locale)
                                .filter(|_| !self.meeting_busy && !self.consent_refusal);
                            row.when_some(retry, |row, destination| {
                                let label = i18n::t_in(locale, Key::CommonTryAgain);
                                row.child(
                                    button(
                                        "generation-retry",
                                        label,
                                        true,
                                        cx,
                                        |this, window, cx| this.retry_generation(window, cx),
                                    )
                                    .accessibility_label(format!("{label} · {destination}"))
                                    .tooltip(destination)
                                    .outline()
                                    .small(),
                                )
                            })
                            .child(
                                button(
                                    "generation-failure-options",
                                    i18n::t_in(locale, Key::FeedbackGenerationOptions),
                                    true,
                                    cx,
                                    |this, window, cx| {
                                        this.open_options(OptionsAnchor::Failure, window, cx)
                                    },
                                )
                                .ghost()
                                .small(),
                            )
                            .when(self.consent_refusal, |row| {
                                row.child(self.settings_button(cx).link())
                            })
                        }),
                )
                .children(self.phase.in_flight().then(|| {
                    text_line(
                        "generate-hint",
                        Role::Label,
                        i18n::t_in(locale, Key::FeedbackGenerationHint),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(theme.muted_foreground)
                })),
        )
    }

    fn add_instruction_example(
        &mut self,
        example: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = &self.instructions.input;
        let mut draft = input.read(cx).value().to_string();
        if draft.lines().any(|line| line == example) {
            return;
        }
        if !draft.is_empty() && !draft.ends_with('\n') {
            draft.push('\n');
        }
        draft.push_str(example);
        input.update(cx, |input, cx| input.set_value(draft, window, cx));
        cx.notify();
    }

    /// The "Instructions" disclosure (summary) or "Extra instructions"
    /// (template).
    fn render_instructions(&self, idle: bool, cx: &Context<Self>) -> Option<Div> {
        let summary = self.target == GenerationTarget::Summary;
        let locale = i18n::locale(cx);
        let title = i18n::t_in(
            locale,
            if summary {
                Key::SettingsTemplatesEditorBodyLabel
            } else {
                Key::GenerateExtra
            },
        );
        // A collapsed draft still applies. Keep that fact in the disclosure's title.
        let pending = !self.instructions.open && self.instructions_override(cx).is_some();
        let label = if pending {
            i18n::fmt_in(locale, Key::GenerateChanged, &[("title", title)])
        } else {
            title.to_owned()
        };
        let invalid_error = self.instructions_error(locale, cx);
        let mut el = crate::ui::kit::stack()
            .w_full()
            .child(crate::ui::kit::disclosure(
                "instructions-toggle",
                label,
                self.instructions.open,
                cx,
                |this, window, cx| this.toggle_instructions(window, cx),
            ));
        if !self.instructions.open {
            if let Some(error) = invalid_error {
                el = el.child(status_line(
                    self.live_id("instructions-error"),
                    StatusKind::Failed,
                    error,
                    cx,
                ));
            }
            return Some(el);
        }
        let help = if summary {
            i18n::t(Key::GenerateHelp, cx)
        } else {
            i18n::t(Key::GenerateExtraHelp, cx)
        };
        el = el.child(crate::ui::kit::field(
            "instructions-label",
            title,
            Some(("instructions-help".into(), help.into())),
            |label| {
                div().key_context("GenerationInstructions").child(
                    Textarea::new(&self.instructions.input)
                        .w_full()
                        .h(gpui::rems(6.))
                        .aria_label(label)
                        .disabled(!idle),
                )
            },
            cx,
        ));
        let length = self.instructions.input.read(cx).value().chars().count();
        let role = if length >= INSTRUCTIONS_MAX_CHARS * 9 / 10 {
            Role::Status
        } else {
            Role::Label
        };
        el = el
            .child(
                text_line(
                    "instructions-count",
                    role,
                    i18n::fmt_in(
                        locale,
                        Key::GenerateCharacters,
                        &[
                            ("n", &crate::ui::format::integer_in(locale, length)),
                            (
                                "limit",
                                &crate::ui::format::integer_in(locale, INSTRUCTIONS_MAX_CHARS),
                            ),
                        ],
                    ),
                )
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground),
            )
            .child(
                div().flex().flex_wrap().gap_2().children(
                    [
                        Key::GenerateBrief,
                        Key::GenerateDecisions,
                        Key::GenerateQuestions,
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(ix, key)| {
                        let example = i18n::t_in(locale, key);
                        button(
                            ("instructions-example", ix),
                            example,
                            idle,
                            cx,
                            move |this, window, cx| {
                                this.add_instruction_example(example, window, cx)
                            },
                        )
                        .ghost()
                        .small()
                    }),
                ),
            );
        if let Some(error) = &invalid_error {
            el = el.child(status_line(
                self.live_id("instructions-error"),
                StatusKind::Failed,
                error.clone(),
                cx,
            ));
        }
        if summary {
            el = el.child(button(
                "instructions-save",
                i18n::t(Key::GenerateSaveDefault, cx),
                idle && !self.instructions.saving && invalid_error.is_none(),
                cx,
                |this, _, cx| this.save_instructions_default(cx),
            ));
        }
        if let Some((text, error)) = self.instructions_notice(i18n::locale(cx)) {
            el = el.child(status_line(
                self.live_id("instructions-notice"),
                if error {
                    StatusKind::Failed
                } else {
                    StatusKind::Done
                },
                text,
                cx,
            ));
        }
        Some(el)
    }
}

/// Session cache of model lists, held by [`AppState`].
#[derive(Default)]
pub struct ModelLists {
    lists: HashMap<ModelCacheKey, ModelList>,
    revisions: HashMap<String, u64>,
    cache_revisions: HashMap<String, u64>,
}

impl ModelLists {
    pub fn get(&self, key: &ModelCacheKey) -> Option<&ModelList> {
        self.lists.get(key)
    }

    /// Stores `list`, dropping the provider's lists under older configs.
    /// Returns `true` when the cached list changed.
    pub fn insert(&mut self, key: ModelCacheKey, list: ModelList) -> bool {
        if self.lists.get(&key) == Some(&list) {
            return false;
        }
        self.lists.retain(|k, _| k.0 != key.0);
        *self.cache_revisions.entry(key.0.clone()).or_insert(0) += 1;
        self.lists.insert(key, list);
        true
    }

    pub fn remove(&mut self, key: &ModelCacheKey) {
        self.lists.remove(key);
    }

    pub fn revision(&self, provider: &str) -> u64 {
        self.revisions.get(provider).copied().unwrap_or(0)
    }

    pub fn cache_revision(&self, provider: &str) -> u64 {
        self.cache_revisions.get(provider).copied().unwrap_or(0)
    }

    pub fn invalidate_provider(&mut self, provider: &str) -> u64 {
        self.lists.retain(|k, _| k.0 != provider);
        let rev = self.revisions.entry(provider.to_owned()).or_insert(0);
        *rev += 1;
        *rev
    }
}

#[cfg(test)]
mod tests {
    use broscribe_core::config::ProviderConfig;
    use broscribe_core::queue::ENRICH_KIND;
    use broscribe_core::schema::Meeting;
    use broscribe_core::{Library, MeetingId};
    use broscribe_platform::fakes::FakeProcessProbe;
    use gpui::{TestAppContext, WindowHandle};
    use serde_json::json;
    use std::path::Path;

    use super::*;
    use crate::jobs::{ProgressEvent, ProgressEventKind, WorkerBatch, WorkerMsg};
    use crate::views::meeting::{MeetingTab, MeetingView};
    use crate::views::person_picker::fixtures::{self, Synthetic};

    fn row(id: &str, purpose: &str, enabled: bool, consented: bool, http: bool) -> ProviderRow {
        ProviderRow {
            vendor: None,
            id: id.into(),
            name: id.into(),
            purpose: Some(purpose.into()),
            enabled,
            consented,
            status: None,
            consent_text: None,
            http,
            location: ProviderLocation::Unknown,
            has_key: None,
            origin: None,
            provider_confirmation: Some("synthetic-grant".into()),
            custom: false,
        }
    }

    #[test]
    fn args_filtering_defaults_and_parsing() {
        let m = MeetingId::parse("m-0000a1").unwrap();
        let summary = GenerationTarget::Summary;
        assert_eq!(
            generate_args(&m, &summary, "synthetic-agent", Some("alpha-1"), false),
            args([
                "enrich",
                "m-0000a1",
                "--queue",
                "--provider",
                "synthetic-agent",
                "--model",
                "alpha-1"
            ])
        );
        assert_eq!(
            generate_args(&m, &summary, "synthetic-agent", None, true),
            args([
                "enrich",
                "m-0000a1",
                "--queue",
                "--provider",
                "synthetic-agent",
                "--instructions-stdin"
            ])
        );
        assert_eq!(
            generate_args(&m, &summary, "--", None, false),
            args(["enrich", "m-0000a1", "--queue", "--provider=--"])
        );
        let template = GenerationTarget::Template {
            id: "synthetic-notes".into(),
            name: "Synthetic notes".into(),
        };
        assert_eq!(
            generate_args(&m, &template, "synthetic-agent", None, false),
            args([
                "templates",
                "run",
                "m-0000a1",
                "synthetic-notes",
                "--queue",
                "--provider",
                "synthetic-agent"
            ])
        );

        let usable = usable_providers(vec![
            row("ready", "llm", true, true, false),
            row("off", "llm", false, true, false),
            row("no-consent", "llm", true, false, false),
            row("embed", "text_embedding", true, true, true),
            row("remote", "llm", true, true, true),
        ]);
        let ids: Vec<&str> = usable.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["ready", "remote"]);

        let mut config = Config::default();
        assert_eq!(
            default_option(Locale::EnUs, &config, &usable[0]).as_deref(),
            Some("Provider default")
        );
        // HTTP providers need a model: no default without a configured one.
        assert_eq!(default_option(Locale::EnUs, &config, &usable[1]), None);
        let before = model_cache_key("ready", &config);
        config.providers.insert(
            "ready".into(),
            ProviderConfig {
                model: Some("configured-x".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            default_option(Locale::EnUs, &config, &usable[0]).as_deref(),
            Some("Configured model (configured-x)")
        );
        assert_ne!(model_cache_key("ready", &config), before);

        let list = parse_model_list(&json!({
            "provider": "ready", "source": "cli", "configured_model": null,
            "models": [
                {"id": "alpha-1", "name": "Alpha One", "default": true},
                {"id": "beta-2", "name": null, "default": false},
                {"name": "no id"}
            ]
        }))
        .unwrap();
        assert_eq!(list.source, "cli");
        let labels: Vec<String> = list.models.iter().map(|m| m.label(Locale::EnUs)).collect();
        assert_eq!(labels, ["Alpha One (alpha-1) — provider default", "beta-2"]);
        assert!(parse_model_list(&json!({"provider": "ready"})).is_err());

        let busy = CliError::answered("library_busy", "x");
        assert!(
            refusal_text_in(Locale::EnUs, &busy, &GenerationTarget::Summary, "Synthetic")
                .contains("already being generated")
        );
    }

    #[test]
    fn generation_feedback_preserves_typed_refusals_and_localized_queue_counts() {
        let template = GenerationTarget::Template {
            id: "synthetic".into(),
            name: "Synthetic {title}".into(),
        };
        let approved = CliError::answered(
            "consent_required",
            broscribe_core::publication::PROVIDER_APPROVAL_CHANGED,
        );
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            assert_eq!(
                refusal_text_in(locale, &approved, &template, "Synthetic"),
                i18n::t_in(locale, Key::FeedbackCauseProviderChanged)
            );
            let changed = broscribe_core::Error::ConsentRequired(
                broscribe_core::publication::TEMPLATE_PROVIDER_CHANGED.into(),
            );
            let changed = CliError::answered(changed.code(), changed.to_string());
            assert_eq!(
                refusal_text_in(locale, &changed, &template, "Synthetic"),
                i18n::t_in(locale, Key::FeedbackCauseProviderChanged)
            );
            let stored = GenerationFailure::Stored(format!(
                "{} (stale_transcript)",
                broscribe_core::publication::TRANSCRIPT_CHANGED
            ));
            let message = stored.text_in(locale, &template);
            assert!(message.contains("Synthetic {title}"));
            assert!(message.ends_with(i18n::t_in(locale, Key::FeedbackGenerationTemplateChanged)));
            assert!(!message.contains("stale_transcript"));
            let provider =
                provider_failure_in(locale, &CliError::answered("io", "/private/synthetic.xml"));
            assert!(provider.ends_with(i18n::t_in(locale, Key::FeedbackCauseFile)));
            assert!(!provider.contains("synthetic.xml"));
        }
        assert_eq!(
            queued_text_in(Locale::PtBr, 1),
            "Na fila · 1 tarefa à frente"
        );
        assert_eq!(
            queued_text_in(Locale::FrFr, 2),
            "En attente · 2 tâches avant celle-ci"
        );
    }

    #[test]
    fn feedback_texts_and_instruction_commands() {
        assert_eq!(elapsed_text(0), "0:00");
        assert_eq!(elapsed_text(83), "1:23");
        assert_eq!(elapsed_text(-5), "0:00");
        assert_eq!(elapsed_text(3_725), "1:02:05");
        assert_eq!(queued_text_in(Locale::EnUs, 0), "Queued · next to run");
        assert_eq!(queued_text_in(Locale::EnUs, 1), "Queued · 1 job ahead");
        assert_eq!(queued_text_in(Locale::EnUs, 3), "Queued · 3 jobs ahead");
        assert_eq!(
            running_status_text_in(Locale::EnUs, "Synthetic Agent", "alpha-1"),
            "Generating with Synthetic Agent · alpha-1"
        );
        let mut config = Config::default();
        assert_eq!(
            run_model_label(Locale::EnUs, &config, "ready", None),
            "provider default"
        );
        assert_eq!(
            run_model_label(Locale::EnUs, &config, "ready", Some("beta-2")),
            "beta-2"
        );
        config.providers.insert(
            "ready".into(),
            ProviderConfig {
                model: Some("configured-x".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            run_model_label(Locale::EnUs, &config, "ready", None),
            "configured-x"
        );

        // Instructions never reach argv.
        let (set, stdin) = save_instructions_command("Focus on the synthetic budget.");
        assert_eq!(set, args(["enrich", "instructions", "set", "--stdin"]));
        assert_eq!(
            stdin.as_deref(),
            Some(&b"Focus on the synthetic budget."[..])
        );
        let (clear, stdin) = save_instructions_command("  \n");
        assert_eq!(clear, args(["enrich", "instructions", "clear"]));
        assert!(stdin.is_none());
    }

    #[test]
    fn picker_shows_what_aliases_and_the_default_resolved_to() {
        let list = parse_model_list(&json!({
            "provider": "ready", "source": "help",
            "models": [
                {"id": "large", "resolved": "synthetic-large-2"},
                {"id": "small"},
                {"id": "exact-1", "resolved": "exact-1"},
                {"id": "blank", "resolved": "  "},
                {"id": "model:foo"}
            ],
            "default_resolved": "synthetic-medium-3"
        }))
        .unwrap();
        assert_eq!(list.default_resolved.as_deref(), Some("synthetic-medium-3"));
        assert_eq!(
            list.models[0].resolved.as_deref(),
            Some("synthetic-large-2")
        );
        assert_eq!(list.models[3].resolved, None);

        let ready = row("ready", "llm", true, true, false);
        let mut config = Config::default();
        for (locale, hint) in [
            (Locale::EnUs, "Last run: "),
            (Locale::PtBr, "Última execução: "),
            (Locale::FrFr, "Dernière exécution : "),
        ] {
            let options = model_options(locale, &config, &ready, Some(&list));
            assert_eq!(
                ModelChoice::from_picker(&options[5].value),
                ModelChoice::Listed("model:foo".into())
            );
            assert!(
                options
                    == [
                        OptionItem::new(
                            "default",
                            i18n::t_in(locale, Key::SettingsProvidersModelDefaultOption)
                        )
                        .detail(Some(format!("{hint}synthetic-medium-3"))),
                        OptionItem::new("model:large", "large")
                            .detail(Some(format!("{hint}synthetic-large-2"))),
                        OptionItem::new("model:small", "small"),
                        // A hint that only repeats the ID is not shown.
                        OptionItem::new("model:exact-1", "exact-1"),
                        OptionItem::new("model:blank", "blank"),
                        OptionItem::new("model:model:foo", "model:foo"),
                        OptionItem::new(
                            "other",
                            i18n::t_in(locale, Key::SettingsProvidersModelOtherOption)
                        ),
                    ]
            );
        }
        // A configured model takes its listed entry's hint, not the default's.
        config.providers.insert(
            "ready".into(),
            ProviderConfig {
                model: Some("large".into()),
                ..Default::default()
            },
        );
        let first =
            |config: &Config, list| model_options(Locale::EnUs, config, &ready, list).remove(0);
        assert!(
            first(&config, Some(&list))
                == OptionItem::new("default", "Configured model (large)")
                    .detail(Some("Last run: synthetic-large-2".into()))
        );
        config.providers.get_mut("ready").unwrap().model = Some("unlisted".into());
        assert!(
            first(&config, Some(&list))
                == OptionItem::new("default", "Configured model (unlisted)")
        );
        assert!(first(&Config::default(), None) == OptionItem::new("default", "Provider default"));
    }

    /// In-process fake `broscribe` for generate tests: logs argv to `args.log`;
    /// `providers list` reads `providers.json`; `providers models <id>` logs
    /// the ID to `models.log` and reads `models.json` (or fails while
    /// `models-fail` exists); `enrich` answers queued with `job` (or
    /// `library_busy` while `busy` exists). Nothing reaches a vendor.
    fn fake_cli_handler(
        dir: &Path,
        job: &JobId,
        meeting_file: &Path,
    ) -> impl crate::test_support::FakeCliFn {
        std::fs::write(
            dir.join("providers.json"),
            json!({"providers": [
                {"id": "agent-a", "name": "Synthetic Agent", "purpose": "llm", "location":"cli",
                 "runtime": "agent-cli", "enabled": true, "consented": true, "provider_confirmation": "synthetic-agent-grant"},
                {"id": "agent-off", "name":"Disabled Synthetic Agent", "purpose": "llm", "runtime": "agent-cli",
                 "enabled": false, "consented": false},
                {"id": "remote", "name": "Synthetic Remote", "purpose": "llm",
                 "runtime": "openai-compatible-http", "enabled": true,
                 "consented_at": "2026-11-15T00:00:00+00:00", "provider_confirmation": "synthetic-remote-grant"},
                {"id": "embed", "purpose": "text_embedding",
                 "runtime": "openai-compatible-http", "enabled": true, "consented": true}
            ]})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("models.json"),
            json!({"provider": "agent-a", "source": "cli", "configured_model": null,
                   "models": [{"id": "alpha-1", "name": "Alpha One", "default": true},
                              {"id": "beta-2", "name": null, "default": false}]})
            .to_string(),
        )
        .unwrap();
        let dir = dir.to_path_buf();
        let job = job.to_string();
        let meeting_file = meeting_file.to_path_buf();
        move |req, _| {
            crate::test_support::append_log_line(&dir.join("args.log"), &req.full_joined());
            let words = req.words();
            match words.first().map(|w| w.as_ref()) {
                Some("providers") => match words.get(1).map(|w| w.as_ref()) {
                    Some("list") => {
                        let bytes = std::fs::read(dir.join("providers.json")).unwrap_or_default();
                        crate::test_support::cli_result_raw(0, &bytes)
                    }
                    Some("models") => {
                        crate::test_support::append_log_line(
                            &dir.join("models.log"),
                            words.get(2).map(|w| w.as_ref()).unwrap_or(""),
                        );
                        if dir.join("models-fail").exists() {
                            return Err(crate::jobs::CliError::answered(
                                "provider_failed",
                                "synthetic listing failed",
                            ));
                        }
                        let bytes = std::fs::read(dir.join("models.json")).unwrap_or_default();
                        crate::test_support::cli_result_raw(0, &bytes)
                    }
                    _ => crate::test_support::cli_result_raw(0, b""),
                },
                Some("enrich") => {
                    if words.get(1).map(|w| w.as_ref()) == Some("instructions") {
                        std::fs::write(dir.join("saved-stdin"), req.stdin.unwrap_or_default())
                            .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                        return Ok(json!({"instructions": null}));
                    }
                    if dir.join("changed").exists() {
                        return Err(CliError::from_core(&broscribe_core::confirmation::changed()));
                    }
                    if dir.join("busy").exists() {
                        return Err(crate::jobs::CliError::answered("library_busy", "busy"));
                    }
                    if words.iter().any(|w| w.as_ref() == "--instructions-stdin") {
                        std::fs::write(dir.join("enrich-stdin"), req.stdin.unwrap_or_default())
                            .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    }
                    let meeting_bytes = std::fs::read(&meeting_file)
                        .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    let meeting_json: serde_json::Value = serde_json::from_slice(&meeting_bytes)
                        .map_err(|e| crate::jobs::CliError::new("bad_output", e.to_string()))?;
                    let baseline = meeting_json
                        .get("enrichment")
                        .and_then(|e| e.get("created_at"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    Ok(json!({"queued": true, "job_id": job, "baseline": baseline}))
                }
                _ => crate::test_support::cli_result_raw(0, b""),
            }
        }
    }

    fn state_with_generate_cli(
        cx: &mut TestAppContext,
        dir: &Path,
    ) -> (Entity<AppState>, Library, fixtures::Synthetic, JobId) {
        let library = Library::open(dir.join("lib")).unwrap();
        let s = fixtures::seed(&library);
        let job = enrich_job_id(&s.meeting);
        let meeting_file = library
            .meeting_dir(&s.meeting)
            .unwrap()
            .join(broscribe_core::paths::MEETING_JSON);
        let handler = fake_cli_handler(dir, &job, &meeting_file);
        let lib = library.clone();
        let app = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    crate::test_support::test_paths(dir),
                    Default::default(),
                    library,
                    handler,
                ),
                cx,
            )
        });
        app.update(cx, |st, cx| st.set_local_jobs_allowed(false, cx));
        cx.update(gpui::init);
        (app, lib, s, job)
    }

    fn log(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    fn enrich_calls(dir: &Path) -> Vec<String> {
        log(dir, "args.log")
            .lines()
            .filter(|l| l.contains(" enrich "))
            .map(str::to_owned)
            .collect()
    }

    struct Fixture {
        window: WindowHandle<MeetingView>,
        panel: Entity<GeneratePanel>,
        app: Entity<AppState>,
        lib: Library,
        s: Synthetic,
        job: JobId,
        dir: tempfile::TempDir,
    }

    /// The seeded meeting open on its Summary tab with [`fake_cli_handler`].
    fn open(cx: &mut TestAppContext) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s, job) = state_with_generate_cli(cx, dir.path());
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.navigate(Route::meeting(id.clone()), cx));
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        let panel = window
            .update(cx, |view, _, cx| {
                view.set_tab(MeetingTab::Overview, cx);
                view.generate_panel().clone()
            })
            .unwrap();
        cx.run_until_parked();
        Fixture {
            window,
            panel,
            app,
            lib,
            s,
            job,
            dir,
        }
    }

    fn draw(f: &Fixture, cx: &mut TestAppContext) {
        cx.update_window(f.window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
    }

    fn event(kind: ProgressEventKind, job: &JobId) -> WorkerBatch {
        let mut batch = WorkerBatch::default();
        batch.push(WorkerMsg::Progress(ProgressEvent {
            event: kind,
            job_id: Some(job.to_string()),
            kind: Some(ENRICH_KIND.into()),
            meeting_id: None,
            fraction: None,
            failure_attempt: None,
            message: None,
            retention_stop: None,
        }));
        batch
    }

    fn enqueue_job(lib: &Library, meeting: &MeetingId) -> JobId {
        lib.write(|tx| {
            Queue::open(tx.root())?.enqueue(
                tx,
                ENRICH_KIND,
                meeting.as_str(),
                json!({ "meeting_id": meeting }),
            )
        })
        .unwrap()
    }

    fn set_other(f: &Fixture, cx: &mut TestAppContext, text: &str) {
        let input = f.panel.read_with(cx, |p, _| p.other.clone());
        f.window
            .update(cx, |_, window, cx| {
                input.update(cx, |i, cx| i.set_value(text.to_owned(), window, cx))
            })
            .unwrap();
    }

    fn generate(f: &Fixture, cx: &mut TestAppContext) {
        let panel = f.panel.clone();
        f.window
            .update(cx, |_, window, cx| {
                panel.update(cx, |p, cx| p.generate(window, cx))
            })
            .unwrap();
    }

    #[gpui::test]
    fn summary_template_override_is_scoped_to_the_request(cx: &mut TestAppContext) {
        for (id, flag) in [
            ("bant", "--template=bant"),
            ("-weekly", "--template=-weekly"),
            ("", "--no-template"),
        ] {
            let f = open(cx);
            let default = if id.is_empty() { "" } else { "Synthetic focus" };
            f.app.update(cx, |state, cx| {
                let mut config = state.config().clone();
                config.enrichment.instructions = (!default.is_empty()).then(|| default.into());
                state.set_config(config, cx);
            });
            f.panel
                .update(cx, |p, _| p.template_override = Some(id.to_owned()));
            generate(&f, cx);
            cx.run_until_parked();
            let calls = enrich_calls(f.dir.path());
            assert_eq!(calls.len(), 1);
            assert!(
                calls[0].contains(&format!(" --instructions-stdin {flag} --expect-providers "))
            );
            assert_eq!(
                std::fs::read(f.dir.path().join("enrich-stdin")).unwrap(),
                default.as_bytes()
            );
            f.panel.read_with(cx, |p, cx| {
                assert!(
                    p.template_override.is_none(),
                    "a fresh generation uses the saved default"
                );
                assert_eq!(
                    p.last_submission.as_ref().unwrap().template.as_deref(),
                    Some(id)
                );
                assert!(
                    p.state
                        .read(cx)
                        .config()
                        .enrichment
                        .default_template
                        .is_none()
                );
            });
        }
    }

    #[gpui::test]
    fn generate_queues_the_chosen_model_follows_the_job_and_reloads(cx: &mut TestAppContext) {
        let f = open(cx);
        draw(&f, cx);
        f.panel.read_with(cx, |p, _| {
            let ids: Vec<&str> = p
                .providers()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .map(|r| r.id.as_str())
                .collect();
            // Enabled and consented LLM providers only.
            assert_eq!(ids, ["agent-a", "remote"]);
            assert_eq!(p.provider(), Some("agent-a"));
            assert_eq!(p.choice(), Some(&ModelChoice::Default));
            assert!(p.can_generate());
        });
        assert_eq!(log(f.dir.path(), "models.log"), "agent-a\n");
        f.panel.update(cx, |p, cx| {
            let ids: Vec<String> = p
                .model_list(cx)
                .unwrap()
                .models
                .iter()
                .map(|m| m.id.clone())
                .collect();
            assert_eq!(ids, ["alpha-1", "beta-2"]);
            p.choose_model(ModelChoice::Listed("alpha-1".into()), cx);
        });
        draw(&f, cx);

        // The CLI enqueues the job; the script only answers.
        assert_eq!(enqueue_job(&f.lib, &f.s.meeting), f.job);
        generate(&f, cx);
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Submitting);
            assert!(!p.can_generate());
        });
        // One at a time: a second press while in flight does nothing.
        generate(&f, cx);
        cx.run_until_parked();
        assert_eq!(
            enrich_calls(f.dir.path()),
            [format!(
                "--library {} --json enrich {} --queue --provider agent-a --model alpha-1 --instructions-stdin --no-template --expect-providers synthetic-agent-grant",
                f.lib.root().display(),
                f.s.meeting
            )]
        );
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Queued(f.job.clone()))
        });
        draw(&f, cx);

        // The worker starts it…
        let queue = Queue::open(f.lib.root()).unwrap();
        let lease = queue
            .claim(&f.lib, &f.job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        f.app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobStarted, &f.job), cx)
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Running(f.job.clone()))
        });

        // …publishes, releases and removes the finished job, then reports
        // it (the real worker's order): the meeting's new enrichment says
        // done, and the meeting reloads.
        let meeting = f.s.meeting.clone();
        lease
            .commit(&f.lib, JobState::Done, |tx, _| {
                let mut m: Meeting = tx.library().load_meeting(&meeting)?;
                m.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                        "summary": "Synthetic summary."
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&m)
            })
            .unwrap();
        finish_like_the_worker(&f, lease);
        f.app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobDone, &f.job), cx)
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Done);
            assert!(p.has_enrichment() && p.can_generate());
        });
        f.window
            .update(cx, |view, _, _| {
                let enrichment = view.data().unwrap().meeting.enrichment.as_ref().unwrap();
                assert_eq!(enrichment.summary, "Synthetic summary.");
            })
            .unwrap();
        draw(&f, cx);

        // Regenerate, but the job finishes without publishing (skipped):
        // the same removal, no new enrichment, so it is not "done".
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        let lease = queue
            .claim(&f.lib, &f.job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        lease.commit(&f.lib, JobState::Done, |_, _| Ok(())).unwrap();
        finish_like_the_worker(&f, lease);
        f.app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobDone, &f.job), cx)
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| match p.phase() {
            Phase::Failed(GenerationFailure::NoResult) => {}
            other => panic!("expected a failure, got {other:?}"),
        });

        // A reported failure whose job is gone shows the event's message.
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        let job_path = queue.dir().join(f.job.as_str());
        if job_path.is_dir() {
            std::fs::remove_dir_all(&job_path).unwrap();
        } else {
            std::fs::remove_file(&job_path).unwrap();
        }
        let mut failed = WorkerBatch::default();
        failed.push(WorkerMsg::Progress(ProgressEvent {
            event: ProgressEventKind::JobFailed,
            job_id: Some(f.job.to_string()),
            kind: Some(ENRICH_KIND.into()),
            meeting_id: None,
            fraction: None,
            failure_attempt: None,
            message: Some("synthetic provider error".into()),
            retention_stop: None,
        }));
        f.app.update(cx, |s, cx| s.apply_worker_batch(failed, cx));
        cx.run_until_parked();
        // Words BroScribe can't classify are never shown as they are.
        f.panel.read_with(cx, |p, cx| {
            assert_eq!(
                p.status(cx),
                Some((
                    "Couldn't generate the summary. Something went wrong.".into(),
                    true
                ))
            )
        });
        draw(&f, cx);
    }

    /// WRT-04: a summary run's stored error (the queue's record and the
    /// job event's message, `e.to_string()`) is said in words where it is
    /// shown, the record left as it is: neither its path, its provider's id
    /// nor the system's words reach the panel or the meeting's nodes.
    #[gpui::test]
    fn a_stored_job_error_is_said_in_words(cx: &mut TestAppContext) {
        const PRIVATE: &str = "/Users/synthetic-private/Library/BroScribe";
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        let rendered = |cx: &mut TestAppContext| {
            cx.update_window(f.window.into(), |_, window, cx| {
                crate::ui::spoken_log::while_building(|| window.draw(cx).clear(cx)).1
            })
            .unwrap()
        };
        let assert_clean = |texts: &[String]| {
            for text in texts {
                for raw in ["synthetic-private", "zq8", "os error", "No space", "error:"] {
                    assert!(!text.contains(raw), "{raw} shown: {text}");
                }
            }
        };

        // An attempt fails with the system's words and a path; attempts
        // are left, so it is tried again.
        let queue = Queue::open(f.lib.root()).unwrap();
        let lease = queue
            .claim(&f.lib, &f.job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        let stored =
            format!("{PRIVATE}/meetings/zq8/meeting.json: No space left on device (os error 28)");
        lease.fail(&f.lib, stored.clone()).unwrap();
        lease.release(&f.lib).unwrap();
        assert_eq!(
            queue.get(&f.job).unwrap().error.as_deref(),
            Some(stored.as_str())
        );
        for _ in 0..RECONCILE_TICKS {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        let (status, _) = f.panel.read_with(cx, |p, cx| p.status(cx)).unwrap();
        assert!(
            status.starts_with(
                "An attempt failed. BroScribe couldn't read or write a file. It will be tried \
                 again."
            ),
            "{status}"
        );
        let nodes = rendered(cx);
        assert_clean(&[status]);
        assert_clean(&nodes.into_iter().map(|(_, _, t)| t).collect::<Vec<_>>());
        // The record is the job's, kept as it was.
        assert_eq!(
            queue.get(&f.job).unwrap().error.as_deref(),
            Some(stored.as_str())
        );

        // The run then ends on a provider's bad answer, reported by its event.
        let job_path = queue.dir().join(f.job.as_str());
        if job_path.is_dir() {
            std::fs::remove_dir_all(&job_path).unwrap();
        } else {
            std::fs::remove_file(&job_path).unwrap();
        }
        let mut failed = WorkerBatch::default();
        failed.push(WorkerMsg::Progress(ProgressEvent {
            event: ProgressEventKind::JobFailed,
            job_id: Some(f.job.to_string()),
            kind: Some(ENRICH_KIND.into()),
            meeting_id: None,
            fraction: None,
            failure_attempt: None,
            message: Some(format!(
                "inference error: synthetic-zq8 returned {PRIVATE}/reply.json (exit status: 9)"
            )),
            retention_stop: None,
        }));
        f.app.update(cx, |s, cx| s.apply_worker_batch(failed, cx));
        cx.run_until_parked();
        let line = "Couldn't generate the summary. The AI provider didn't give a usable answer.";
        f.panel.read_with(cx, |p, cx| {
            assert_eq!(p.status(cx), Some((line.to_owned(), true)))
        });
        let nodes = rendered(cx);
        assert!(nodes.iter().any(|(_, _, t)| t == line), "{nodes:?}");
        assert_clean(&nodes.into_iter().map(|(_, _, t)| t).collect::<Vec<_>>());
        let before = enrich_calls(f.dir.path());
        for (locale, expected) in [
            (
                Locale::PtBr,
                "Não foi possível gerar o resumo. O provedor de IA não deu uma resposta útil.",
            ),
            (
                Locale::FrFr,
                "Impossible de générer le résumé. La réponse du fournisseur d’IA est inutilisable.",
            ),
            (Locale::EnUs, line),
        ] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            let (status, error) = f.panel.read_with(cx, |panel, cx| panel.status(cx)).unwrap();
            assert!(error);
            assert_eq!(status, expected);
            let visible = rendered(cx);
            assert!(
                visible
                    .iter()
                    .any(|(_, role, text)| *role == Role::Alert && text == expected)
            );
            assert_clean(
                &visible
                    .into_iter()
                    .map(|(_, _, text)| text)
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(enrich_calls(f.dir.path()), before);
    }

    /// What the worker does after a job's commit: release the lease and
    /// remove the finished job, before any event is sent.
    fn finish_like_the_worker(f: &Fixture, lease: broscribe_core::queue::LeaseHandle) {
        lease.release(&f.lib).unwrap();
        f.lib
            .write(|tx| {
                Queue::open(tx.root())?.remove_finished(
                    tx,
                    ENRICH_KIND,
                    &FakeProcessProbe::new(4242),
                )
            })
            .unwrap();
        assert_eq!(
            job_state_in(Queue::open_existing(f.lib.root()).unwrap().as_ref(), &f.job).unwrap(),
            None
        );
    }

    #[gpui::test]
    fn a_finished_generation_refetches_the_models_keeping_them_shown(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        let f = open(cx);
        let models_log = || log(f.dir.path(), "models.log");
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        f.panel.update(cx, |p, cx| {
            p.choose_model(ModelChoice::Listed("alpha-1".into()), cx)
        });
        draw(&f, cx);
        assert_eq!(models_log(), "agent-a\n");

        // What the picker showed when the generation finished: whether a
        // fetch was running, and the listed model ids.
        type Seen = Vec<(bool, Option<Vec<String>>)>;
        let seen: Rc<RefCell<Seen>> = Rc::default();
        let _watch = cx.update({
            let seen = seen.clone();
            |cx| {
                cx.subscribe(&f.panel, move |panel, event: &GenerateEvent, cx| {
                    if *event != GenerateEvent::Finished {
                        return;
                    }
                    let p = panel.read(cx);
                    let ids = p
                        .model_list(cx)
                        .map(|l| l.models.into_iter().map(|m| m.id).collect());
                    seen.borrow_mut().push((p.models_loading(), ids));
                })
            }
        });

        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        let queue = Queue::open(f.lib.root()).unwrap();
        let lease = queue
            .claim(&f.lib, &f.job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        let meeting = f.s.meeting.clone();
        lease
            .commit(&f.lib, JobState::Done, |tx, _| {
                let mut m: Meeting = tx.library().load_meeting(&meeting)?;
                m.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "agent-a", "model": "alpha-1-2026",
                        "requested_model": "alpha-1", "model_reported": true,
                        "created_at": "2026-11-15T00:00:00Z", "summary": "Synthetic summary."
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&m)
            })
            .unwrap();
        finish_like_the_worker(&f, lease);
        // The CLI now knows what the alias resolved to (from the index).
        std::fs::write(
            f.dir.path().join("models.json"),
            json!({"provider": "agent-a", "source": "cli", "configured_model": null,
                   "models": [{"id": "alpha-1", "name": null, "resolved": "alpha-1-2026"},
                              {"id": "beta-2", "name": null}],
                   "default_resolved": null})
            .to_string(),
        )
        .unwrap();
        f.app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobDone, &f.job), cx)
        });
        cx.run_until_parked();

        // While the list was fetched again the old options stayed shown.
        assert_eq!(
            *seen.borrow(),
            [(true, Some(vec!["alpha-1".to_owned(), "beta-2".to_owned()]))]
        );
        // One listing, without Refresh or choosing the provider again; the
        // chosen model is kept and shows its new hint.
        assert_eq!(models_log(), "agent-a\nagent-a\n");
        f.panel.update(cx, |p, cx| {
            assert_eq!(p.phase(), &Phase::Done);
            assert!(!p.models_loading());
            assert_eq!(p.choice(), Some(&ModelChoice::Listed("alpha-1".into())));
            let list = p.model_list(cx).unwrap();
            let row = p.row("agent-a").unwrap().clone();
            let config = p.state.read(cx).config().clone();
            let options = model_options(i18n::locale(cx), &config, &row, Some(&list));
            assert!(options.iter().any(|option| {
                *option
                    == OptionItem::new("model:alpha-1", "alpha-1")
                        .detail(Some("Last run: alpha-1-2026".into()))
            }));
        });
        draw(&f, cx);
        // The summary names the provider and the reported model.
        f.window
            .update(cx, |view, _, cx| {
                let (text, _) = view.credit_line(cx).unwrap();
                assert!(
                    text.starts_with("AI summary · Synthetic Agent · alpha-1-2026 · "),
                    "{text}"
                );
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(models_log(), "agent-a\nagent-a\n");
    }

    #[gpui::test]
    fn changed_summary_destination_requires_reviewing_a_fresh_confirmation(
        cx: &mut TestAppContext,
    ) {
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        let providers = f.dir.path().join("providers.json");
        let list = std::fs::read_to_string(&providers).unwrap();
        std::fs::write(
            &providers,
            list.replace("synthetic-agent-grant", "new-grant"),
        )
        .unwrap();
        std::fs::write(f.dir.path().join("changed"), b"").unwrap();
        generate(&f, cx);
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            let Phase::Failed(failure) = p.phase() else {
                panic!("expected a refused confirmation")
            };
            assert_eq!(
                failure.text_in(Locale::FrFr, &p.target),
                i18n::t_in(Locale::FrFr, Key::FeedbackCauseProviderChanged)
            );
            assert!(p.last_submission.is_none());
            assert_eq!(
                p.selected_row().unwrap().provider_confirmation.as_deref(),
                Some("new-grant")
            );
        });
        assert_eq!(enrich_calls(f.dir.path()).len(), 1);
    }

    #[gpui::test]
    fn refusals_validation_and_busy_meetings_disable_generate(cx: &mut TestAppContext) {
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();

        // A busy library is reported, not retried.
        std::fs::write(f.dir.path().join("busy"), b"").unwrap();
        generate(&f, cx);
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| match p.phase() {
            Phase::Failed(failure) => assert!(
                failure
                    .text_in(Locale::EnUs, &p.target)
                    .contains("already being generated")
            ),
            other => panic!("expected a refusal, got {other:?}"),
        });
        assert_eq!(
            enrich_calls(f.dir.path()),
            [format!(
                "--library {} --json enrich {} --queue --provider agent-a --instructions-stdin --no-template --expect-providers synthetic-agent-grant",
                f.lib.root().display(),
                f.s.meeting
            )]
        );
        std::fs::remove_file(f.dir.path().join("busy")).unwrap();

        // "Other…" is validated before anything runs.
        f.panel
            .update(cx, |p, cx| p.choose_model(ModelChoice::Other, cx));
        draw(&f, cx);
        for bad in ["", "-flag", "two words", &"x".repeat(201)] {
            set_other(&f, cx, bad);
            generate(&f, cx);
            cx.run_until_parked();
            f.panel
                .read_with(cx, |p, _| assert!(p.other_error().is_some(), "{bad:?}"));
        }
        draw(&f, cx);
        assert_eq!(enrich_calls(f.dir.path()).len(), 1);
        set_other(&f, cx, "synthetic-model");
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        f.panel
            .read_with(cx, |p, _| assert!(p.other_error().is_none()));
        assert!(
            enrich_calls(f.dir.path())[1]
                .ends_with("--queue --provider agent-a --model synthetic-model --instructions-stdin --no-template --expect-providers synthetic-agent-grant")
        );

        // A meeting whose generation is already queued cannot start another.
        f.window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        f.panel.update(cx, |p, cx| {
            p.phase = Phase::Idle;
            assert!(p.meeting_busy && !p.can_generate());
            cx.notify();
        });
        draw(&f, cx);
    }

    #[gpui::test]
    fn model_lists_are_cached_refreshed_invalidated_and_errors_shown(cx: &mut TestAppContext) {
        let f = open(cx);
        let models_log = || log(f.dir.path(), "models.log");
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        // An HTTP provider without a configured model has no default.
        f.panel
            .update(cx, |p, cx| p.choose_provider("remote".into(), cx));
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.choice(), None);
            assert!(!p.can_generate());
        });
        // Back to a cached provider: no new listing.
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        assert_eq!(models_log(), "agent-a\nremote\n");
        // Refresh lists again.
        f.panel.update(cx, |p, cx| p.refresh_models(cx));
        cx.run_until_parked();
        assert_eq!(models_log(), "agent-a\nremote\nagent-a\n");
        // A config change (here: the configured model) is a new cache key.
        let mut config = f.app.read_with(cx, |s, _| s.config().clone());
        config.providers.insert(
            "agent-a".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-15T00:00:00+00:00".parse().unwrap()),
                model: Some("configured-x".into()),
                base_url: None,
                ..Default::default()
            },
        );
        f.app.update(cx, |s, cx| s.set_config(config, cx));
        cx.run_until_parked();
        assert_eq!(models_log(), "agent-a\nremote\nagent-a\nagent-a\n");
        f.panel
            .update(cx, |p, cx| assert!(p.model_list(cx).is_some()));
        draw(&f, cx);

        // A failed listing is shown; free text still works.
        std::fs::write(f.dir.path().join("models-fail"), b"").unwrap();
        f.panel.update(cx, |p, cx| p.refresh_models(cx));
        cx.run_until_parked();
        f.panel.update(cx, |p, cx| {
            assert!(
                p.model_error()
                    .unwrap()
                    .contains("Synthetic listing failed."),
                "{:?}",
                p.model_error()
            );
            assert!(p.model_list(cx).is_none());
            p.choose_model(ModelChoice::Other, cx);
            assert_eq!(p.choice(), Some(&ModelChoice::Other));
        });
        draw(&f, cx);
    }

    /// INS-01: every text of the generation controls is a named node, in
    /// each state: waits are Status, the listing failure an Alert, notes
    /// and help Labels, the title a heading.
    #[gpui::test]
    fn overview_provider_states_and_disabled_reasons_are_named(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{node, while_building};
        let f = open(cx);
        let render = |cx: &mut TestAppContext| {
            f.window
                .update(cx, |_, window, cx| {
                    f.panel.update(cx, |panel, cx| {
                        while_building(|| panel.render_overview(window, cx)).1
                    })
                })
                .unwrap()
        };
        let fields = |cx: &mut TestAppContext| {
            f.window
                .update(cx, |_, window, cx| {
                    f.panel.update(cx, |panel, cx| {
                        while_building(|| panel.options_content(window, cx)).1
                    })
                })
                .unwrap()
        };
        assert_eq!(
            node(&render(cx), "summary-empty"),
            (
                Role::Heading,
                "No summary. The meeting is complete without it."
            )
        );
        f.panel.update(cx, |p, _| p.providers = None);
        assert_eq!(
            node(&render(cx), "generate-summary-providers-loading"),
            (Role::Status, "Listing AI providers…")
        );
        f.panel.update(cx, |p, _| {
            p.providers = Some(Err(CliError::answered(
                "invalid_input",
                "Synthetic refusal.",
            )))
        });
        assert_eq!(
            node(&render(cx), "generate-summary-providers-error"),
            (
                Role::Alert,
                "Couldn't list the AI providers. Synthetic refusal."
            )
        );
        f.panel
            .update(cx, |p, _| p.providers = Some(Ok(Vec::new())));
        assert_eq!(
            node(&render(cx), "summary-no-provider-title"),
            (Role::Heading, "Summaries need an AI provider")
        );
        f.panel.update(cx, |p, cx| {
            p.set_summary(Some(&serde_json::from_value(json!({
                "provider":"agent-off","summary":"Synthetic copy.", "created_at":"2026-11-15T00:00:00Z"
            })).unwrap()), cx);
        });
        assert_eq!(
            node(&render(cx), "summary-provider-needed"),
            (Role::Status, "To regenerate, turn on an AI provider.")
        );

        f.panel.update(cx, |p, cx| p.summary_copied(cx));
        for (locale, prompt) in [
            (
                Locale::PtBr,
                "Para gerar novamente, ative um provedor de IA.",
            ),
            (
                Locale::FrFr,
                "Pour générer un nouveau résumé, activez un fournisseur d’IA.",
            ),
            (Locale::EnUs, "To regenerate, turn on an AI provider."),
        ] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            let shown = render(cx);
            assert_eq!(
                node(&shown, "summary-provider-needed"),
                (Role::Status, prompt)
            );
            assert_eq!(
                node(&shown, "overview-copied").1,
                i18n::t_in(locale, Key::TemplatesCopied)
            );
        }

        f.panel.update(cx, |p, cx| p.load_providers(cx));
        cx.run_until_parked();
        f.panel.update(cx, |p, _| p.provider = None);
        assert_eq!(
            node(&fields(cx), "generate-summary-disabled"),
            (Role::Status, "Choose a provider to generate.")
        );
        f.panel
            .update(cx, |p, cx| p.choose_provider("remote".into(), cx));
        assert_eq!(
            node(&fields(cx), "generate-summary-disabled"),
            (
                Role::Status,
                "Synthetic Remote has no configured model. Choose one."
            )
        );
        f.panel.update(cx, |p, _| p.refreshed_choice = true);
        assert_eq!(
            node(&fields(cx), "generate-summary-disabled"),
            (
                Role::Status,
                "The model list was refreshed. Choose a model again."
            )
        );
        let providers = f.dir.path().join("providers.json");
        let good = std::fs::read(&providers).unwrap();
        std::fs::write(&providers, "invalid synthetic response").unwrap();
        f.app.update(cx, |app, cx| {
            let mut config = app.config().clone();
            config.providers.entry("agent-a".into()).or_default().model = Some("changed".into());
            app.set_config(config, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            node(&render(cx), "generate-summary-providers-error").0,
            Role::Alert
        );
        std::fs::write(providers, good).unwrap();
        let mut visual = gpui::VisualTestContext::from_window(f.window.into(), cx);
        kit::dialog_gate::click(&mut visual, "providers-retry", Role::Button);
        assert!(f.panel.read_with(
            &visual,
            |panel, _| matches!(panel.providers(), Some(Ok(rows)) if rows.len() == 2)
        ));
    }

    #[gpui::test]
    fn overview_popover_uses_selects_and_returns_focus(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let f = open(cx);
        let mut visual = gpui::VisualTestContext::from_window(f.window.into(), cx);
        visual.update(|window, cx| {
            window.activate_window();
            gpui::init(cx);
            let keys = crate::ui::keymap::key_bindings(cx);
            cx.bind_keys(keys);
        });
        let snapshots = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, _| gpui::base::test_support::snapshots(window))
        };
        draw(&mut visual);
        assert!(
            !snapshots(&mut visual)
                .iter()
                .any(|node| node.label() == Some("Provider"))
        );
        click(&mut visual, "regenerate", Role::Button);
        let nodes = snapshots(&mut visual);
        let provider = nodes
            .iter()
            .find(|node| node.label() == Some("Provider"))
            .unwrap();
        let model = nodes
            .iter()
            .find(|node| node.label() == Some("Model"))
            .unwrap();
        assert_eq!(
            provider.value(),
            Some("Synthetic Agent · Command-line tool")
        );
        assert_eq!(provider.focused(), Some(true));
        assert_eq!(model.value(), Some("Provider default"));
        assert!(
            !nodes
                .iter()
                .any(|node| node.role() == Some(Role::RadioButton))
        );
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            draw(&mut visual);
            let nodes = snapshots(&mut visual);
            assert!(nodes.iter().any(|node| {
                node.label()
                    == Some(i18n::t_in(
                        locale,
                        Key::SettingsProvidersDefaultProviderLabel,
                    ))
                    && node.focused() == Some(true)
            }));
            assert!(nodes.iter().any(|node| {
                node.label() == Some(i18n::t_in(locale, Key::SettingsProvidersDefaultModelLabel))
                    && node.value()
                        == Some(i18n::t_in(locale, Key::SettingsProvidersModelDefaultOption))
            }));
        }
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        assert!(f.panel.read_with(&visual, |p, _| p.options.is_none()));
        visual.update(|window, cx| assert!(f.panel.read(cx).header_focus.is_focused(window)));
        click(&mut visual, "regenerate", Role::Button);
        click(&mut visual, "generation-cancel", Role::Button);
        visual.update(|window, cx| assert!(f.panel.read(cx).header_focus.is_focused(window)));
        click(&mut visual, "regenerate", Role::Button);
        visual.update(|window, cx| window.focus_prev(cx));
        draw(&mut visual);
        assert!(f.panel.read_with(&visual, |p, _| p.options.is_none()));
        assert!(enrich_calls(f.dir.path()).is_empty());
    }

    /// Round 13: the run options open as a dialog in a narrow panel and
    /// scroll in the kit; at both sizes in a short window, Tab reveals every
    /// option and passes through the multi-line instructions.
    #[gpui::test]
    fn r13_run_options_dialog_tab_reveals_every_option(cx: &mut TestAppContext) {
        let f = open(cx);
        // The main window's smallest size.
        let (panel, visual) = crate::ui::kit::root_window(cx, 600., 420., |window, cx| {
            cx.new(|cx| {
                let mut panel = GeneratePanel::new(
                    f.app.clone(),
                    f.s.meeting.clone(),
                    GenerationTarget::Summary,
                    window,
                    cx,
                );
                panel.set_options_width(gpui::px(420.), cx);
                panel.ensure_loaded(cx);
                panel
            })
        });
        crate::ui::kit::dialog_gate::click(visual, "regenerate", Role::Button);
        assert!(panel.read_with(visual, |panel, _| panel.options_dialog));
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            crate::ui::kit::dialog_gate::draw(visual);
            visual.update(|window, cx| {
                let primary = crate::ui::kit::painted_primary_actions(window, cx);
                let keys = if broscribe_platform_native::NativePlatform::host_platform()
                    == broscribe_platform::HostPlatform::MacOs
                {
                    "cmd-enter"
                } else {
                    "ctrl-enter"
                };
                let keys =
                    gpui::component::kbd::Kbd::format(&gpui::Keystroke::parse(keys).unwrap());
                assert!(primary.iter().any(|id| id == "generate"));
                assert!(
                    gpui::base::test_support::texts(window)
                        .iter()
                        .any(|text| text.text() == keys)
                );
            });
        }
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Run options",
            "generate-options-dialog-body",
            &["Provider"],
        );
    }

    /// Round 14, part 4 (K4): in a wide window the run options open as a
    /// popover, where the provider's field sat beside a 6 rem label and its
    /// name was cut. Labels sit above their fields there too: the provider
    /// and model fields take the popover's width at both sizes.
    #[gpui::test]
    fn run_options_popover_fits_both_pickers_and_keeps_submit_visible(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let f = open(cx);
        let (panel, visual) = crate::ui::kit::root_window(cx, 1440., 900., |window, cx| {
            cx.new(|cx| {
                let mut panel = GeneratePanel::new(
                    f.app.clone(),
                    f.s.meeting.clone(),
                    GenerationTarget::Summary,
                    window,
                    cx,
                );
                panel.ensure_loaded(cx);
                panel
            })
        });
        for size in [
            broscribe_core::config::ReadingSize::Standard,
            broscribe_core::config::ReadingSize::Largest,
        ] {
            crate::ui::kit::use_text_size(visual, size);
            click(visual, "regenerate", Role::Button);
            draw(visual);
            assert!(panel.read_with(visual, |panel, _| panel.options.is_some()));
            assert!(!panel.read_with(visual, |panel, _| panel.options_dialog));
            visual.update(|window, _| {
                let nodes = gpui::base::test_support::snapshots(window);
                // The popover is 25 rem wide with 1 rem of padding each side.
                for label in ["Provider", "Model"] {
                    let field = nodes
                        .iter()
                        .find(|node| {
                            node.label() == Some(label) && node.role() == Some(Role::ComboBox)
                        })
                        .expect("generation picker")
                        .bounds();
                    assert!(
                        field.size.width >= window.rem_size() * 22.,
                        "{size:?} {label} picker is narrower than 22 rem"
                    );
                }
            });
            // The translated destination and expanded instructions can
            // outgrow even a wide window. Keep the submit action reachable.
            click(visual, "instructions-toggle", Role::Button);
            visual.update(|window, _| {
                let submit = gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.role() == Some(Role::Button)
                            && node
                                .path()
                                .last()
                                .is_some_and(|id| id.to_string() == "generate")
                    })
                    .expect("generate action")
                    .bounds();
                assert!(
                    submit.bottom() <= window.viewport_size().height,
                    "{size:?} submit button extends below the window"
                );
            });
            assert!(crate::ui::kit::tab_to(visual, "Save as default"));
            panel.update(visual, |p, _| p.instructions.open = false);
            visual.simulate_keystrokes("escape");
            draw(visual);
        }
    }

    // The nonmodal popover closes on focus out. Mount the same form by
    // itself so the harness can leave and re-enter it for both Tab cycles.
    #[gpui::test]
    fn run_options_form_reveals_every_tab_stop(cx: &mut TestAppContext) {
        struct Form(Entity<GeneratePanel>);
        impl Render for Form {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w(rems(25.)).p_4().child(
                    self.0
                        .update(cx, |panel, cx| panel.popover_form(window, cx)),
                )
            }
        }
        let f = open(cx);
        let (_, visual) = crate::ui::kit::root_window(cx, 1440., 720., |window, cx| {
            let panel = cx.new(|cx| {
                let mut panel = GeneratePanel::new(
                    f.app.clone(),
                    f.s.meeting.clone(),
                    GenerationTarget::Summary,
                    window,
                    cx,
                );
                panel.ensure_loaded(cx);
                panel.toggle_instructions(window, cx);
                panel
            });
            cx.new(|_| Form(panel))
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Expanded run options",
            "generate-options-popover-body",
            &[
                "Provider",
                "Model",
                "Instructions",
                "Save as default",
                "Cancel",
                "Generate",
            ],
        );
    }

    #[gpui::test]
    fn overview_narrow_dialog_focuses_provider_and_preserves_instruction_enter(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};
        use gpui::{VisualTestContext, component::Root};
        let f = open(cx);
        let created = Rc::new(std::cell::RefCell::new(None));
        let panel_ref = created.clone();
        let root = cx.add_window(|window, cx| {
            gpui::init(cx);
            let keys = crate::ui::keymap::key_bindings(cx);
            cx.bind_keys(keys);
            let panel = cx.new(|cx| {
                let mut panel = GeneratePanel::new(
                    f.app.clone(),
                    f.s.meeting.clone(),
                    GenerationTarget::Summary,
                    window,
                    cx,
                );
                panel.set_options_width(gpui::px(420.), cx);
                panel.ensure_loaded(cx);
                panel
            });
            *panel_ref.borrow_mut() = Some(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = created.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(root.into(), cx);
        draw(&mut visual);
        click(&mut visual, "regenerate", Role::Button);
        let snapshots = |visual: &mut VisualTestContext| {
            visual.update(|window, _| gpui::base::test_support::snapshots(window))
        };
        assert!(panel.read_with(&visual, |panel, _| panel.options_dialog));
        assert!(
            snapshots(&mut visual)
                .iter()
                .any(|node| node.label() == Some("Provider") && node.focused() == Some(true))
        );
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        assert!(!panel.read_with(&visual, |panel, _| panel.options_dialog));
        visual.update(|window, cx| assert!(panel.read(cx).header_focus.is_focused(window)));
        click(&mut visual, "regenerate", Role::Button);
        click(&mut visual, "generate-model", Role::ComboBox);
        visual.simulate_input("beta-2");
        visual.simulate_keystrokes("enter");
        draw(&mut visual);
        assert_eq!(
            panel.read_with(&visual, |panel, _| panel.choice().cloned()),
            Some(ModelChoice::Listed("beta-2".into()))
        );
        click(&mut visual, "instructions-toggle", Role::Button);
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.instructions.input.update(cx, |input, cx| {
                    input.focus_handle(cx).focus(window, cx);
                    input.set_value("Synthetic one", window, cx);
                });
            });
        });
        for (locale, title) in [(Locale::PtBr, "Instruções"), (Locale::FrFr, "Instructions")] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            draw(&mut visual);
            assert!(
                snapshots(&mut visual)
                    .iter()
                    .any(|node| { node.label() == Some(title) && node.focused() == Some(true) })
            );
            assert_eq!(
                panel.read_with(&visual, |p, cx| p.instructions_override(cx)),
                Some("Synthetic one".into())
            );
        }
        visual.simulate_keystrokes("enter");
        assert!(enrich_calls(f.dir.path()).is_empty());
        let value = panel.read_with(&visual, |panel, cx| {
            panel.instructions.input.read(cx).value().to_string()
        });
        assert!(value.contains('\n'), "{value:?}");
        let shortcut = visual.update(|_, cx| {
            if gpui::Modifiers::secondary_key(cx).platform {
                "cmd-enter"
            } else {
                "ctrl-enter"
            }
        });
        visual.simulate_keystrokes(shortcut);
        visual.run_until_parked();
        draw(&mut visual);
        assert!(!panel.read_with(&visual, |panel, _| panel.options_dialog));
        assert!(enrich_calls(f.dir.path())[0].contains("--model beta-2 --instructions-stdin"));
        assert_eq!(log(f.dir.path(), "enrich-stdin").trim(), "Synthetic one");
        visual.update(|window, cx| assert!(panel.read(cx).header_focus.is_focused(window)));
    }

    #[gpui::test]
    fn overview_provider_preselection_shares_catalog_and_uses_retry_inputs(
        cx: &mut TestAppContext,
    ) {
        let f = open(cx);
        f.panel.update(cx, |p, cx| {
            p.provider = None;
            p.set_result_selection(Some(("agent-a", Some("beta-2"))), cx);
            assert_eq!(p.provider(), Some("agent-a"));
            assert_eq!(p.choice(), Some(&ModelChoice::Listed("beta-2".into())));
            assert_eq!(p.name("agent-off", cx), "Disabled Synthetic Agent");
            assert_eq!(p.name("missing", cx), "unknown provider (missing)");
        });
        f.window
            .update(cx, |_, window, cx| {
                f.panel
                    .update(cx, |p, cx| p.toggle_instructions(window, cx));
            })
            .unwrap();
        let set = |value: &str, cx: &mut TestAppContext| {
            f.window
                .update(cx, |_, window, cx| {
                    f.panel.update(cx, |p, cx| {
                        p.instructions.input.update(cx, |input, cx| {
                            input.set_value(value.to_owned(), window, cx)
                        });
                    })
                })
                .unwrap();
        };
        let set_default = |id: &str, cx: &mut TestAppContext| {
            f.app.update(cx, |state, cx| {
                let mut config = state.config().clone();
                config.enrichment.default_template = Some(id.to_owned());
                state.set_config(config, cx);
            });
        };
        set_default("-weekly", cx);
        set("Use synthetic notes.", cx);
        std::fs::write(f.dir.path().join("busy"), "").unwrap();
        generate(&f, cx);
        cx.run_until_parked();
        f.panel
            .read_with(cx, |p, _| assert!(matches!(p.phase(), Phase::Failed(_))));
        set_default("bant", cx);
        f.panel.read_with(cx, |p, _| {
            assert!(
                p.retry_destination(Locale::EnUs)
                    .unwrap()
                    .starts_with("-weekly · ")
            );
        });
        set("A different draft.", cx);
        f.panel
            .update(cx, |p, cx| p.choose_model(ModelChoice::Default, cx));
        std::fs::remove_file(f.dir.path().join("busy")).unwrap();
        let mut visual = gpui::VisualTestContext::from_window(f.window.into(), cx);
        kit::dialog_gate::click(&mut visual, "generation-retry", Role::Button);
        assert_eq!(log(f.dir.path(), "enrich-stdin"), "Use synthetic notes.");
        let calls = enrich_calls(f.dir.path());
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.contains("--model beta-2")
            && call.contains("--retry-template=-weekly")
            && !call.contains("synthetic notes")));
        let another = f
            .window
            .update(&mut visual, |_, window, cx| {
                let another = cx.new(|cx| {
                    GeneratePanel::new(
                        f.app.clone(),
                        f.s.meeting.clone(),
                        GenerationTarget::Summary,
                        window,
                        cx,
                    )
                });
                another.update(cx, |p, cx| p.ensure_loaded(cx));
                another
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            another.read_with(&visual, |p, _| p.choice().cloned()),
            Some(ModelChoice::Listed("beta-2".into()))
        );
        assert_eq!(
            log(f.dir.path(), "args.log")
                .lines()
                .filter(|line| line.contains(" providers list"))
                .count(),
            1
        );
    }

    #[gpui::test]
    fn provider_location_labels_and_captions_distinguish_every_destination(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::spoken_log::{node, while_building};
        let fixture = open(cx);
        let rows = parse_providers(&json!([
            {"id":"here","name":"Synthetic Local","location":"local"},
            {"id":"away","name":"Synthetic Cloud","location":"cloud"},
            {"id":"tool","name":"Synthetic CLI","location":"cli"},
            {"id":"unknown","name":"Synthetic Unknown"}
        ]));
        for (row, (label, caption)) in rows.iter().zip([
            (
                "Synthetic Local · Local",
                "Synthetic Local runs on this computer.",
            ),
            (
                "Synthetic Cloud · Cloud",
                "Synthetic Cloud runs in the cloud.",
            ),
            (
                "Synthetic CLI · Command-line tool",
                "Synthetic CLI may use its online service.",
            ),
            (
                "Synthetic Unknown · Location unknown",
                "The location of Synthetic Unknown is unknown.",
            ),
        ]) {
            use gpui::component::searchable_list::SearchableListItem as _;
            assert_eq!(provider_option(Locale::EnUs, row).title(), label);
            let text = fixture
                .window
                .update(cx, |_, window, cx| {
                    fixture.panel.update(cx, |panel, cx| {
                        panel.provider = Some(row.id.clone());
                        panel.providers = Some(Ok(vec![row.clone()]));
                        let (_, shown) = while_building(|| panel.options_content(window, cx));
                        let (role, caption) = node(&shown, "generate-destination");
                        assert_eq!(role, Role::Label);
                        caption.to_owned()
                    })
                })
                .unwrap();
            assert!(text.contains(caption), "{text}");
            assert!(text.ends_with("It receives the meeting date, transcript, timestamped notes, bookmarks, your word list, template text and applicable instructions. Speaker labels use numbers instead of names. Audio and voice data stay on this computer."));
        }
    }

    /// ACC-01 with INS-01: two template panels open in one window keep
    /// their live lines apart (the target is in each ID), so frames that
    /// change nothing announce nothing, and a change to one panel's line is
    /// announced once.
    #[gpui::test]
    fn two_open_panels_never_announce_each_others_lines(cx: &mut TestAppContext) {
        use std::sync::Arc;

        use broscribe_platform::fakes::FakeAnnouncer;

        struct TwoPanels(Entity<GeneratePanel>, Entity<GeneratePanel>);
        impl Render for TwoPanels {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().child(self.0.clone()).child(self.1.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cli = crate::test_support::native_cli_path(&dir.path().join("synthetic-cli"));
        let (app, _lib, s) = fixtures::state_with_cli(cx, dir.path(), cli);
        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| crate::ui::install_announcer(announcer.clone(), cx));
        let template = |id: &str, name: &str| GenerationTarget::Template {
            id: id.into(),
            name: name.into(),
        };
        let window = cx.add_window({
            let (app, meeting) = (app.clone(), s.meeting.clone());
            move |window, cx| {
                let mut panel = |target: GenerationTarget| {
                    cx.new(|cx| {
                        GeneratePanel::new(app.clone(), meeting.clone(), target, window, cx)
                    })
                };
                let notes = panel(template("meeting-notes", "Meeting notes"));
                let outline = panel(template("meeting-outline", "Meeting outline"));
                TwoPanels(notes, outline)
            }
        });
        cx.run_until_parked();
        let (notes, outline) = window
            .read_with(cx, |two, _| (two.0.clone(), two.1.clone()))
            .unwrap();
        let fail = |panel: &Entity<GeneratePanel>, text: &str, cx: &mut TestAppContext| {
            let text = text.to_owned();
            panel.update(cx, |p, cx| {
                p.set_phase(Phase::Failed(GenerationFailure::Stored(text)), cx);
            });
        };
        fail(&notes, "worker crashed", cx);
        fail(&outline, "interrupted", cx);
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx)
            })
            .unwrap();
            cx.run_until_parked();
        };
        draw(cx);
        announcer.take();
        draw(cx);
        draw(cx);
        assert!(
            announcer.take().is_empty(),
            "unchanged frames announce nothing"
        );

        fail(&notes, "interrupted", cx);
        draw(cx);
        draw(cx);
        let said: Vec<String> = announcer.take().into_iter().map(|(text, _)| text).collect();
        assert_eq!(
            said,
            ["Couldn't run Meeting notes. It was stopped before it finished."]
        );

        let ids = window
            .update(cx, |two, window, cx| {
                [&two.0, &two.1].map(|panel| {
                    panel.update(cx, |p, cx| {
                        crate::ui::spoken_log::while_building(|| Render::render(p, window, cx)).1
                    })
                })
            })
            .unwrap()
            .map(|named| {
                named
                    .into_iter()
                    .filter(|(_, role, _)| matches!(role, Role::Status | Role::Alert))
                    .map(|(id, ..)| id)
                    .collect::<Vec<_>>()
            });
        assert_eq!(
            ids,
            [
                ["generate-template-meeting-notes-status"],
                ["generate-template-meeting-outline-status"],
            ]
        );
    }

    #[gpui::test]
    fn without_a_usable_provider_settings_is_offered(cx: &mut TestAppContext) {
        let f = open(cx);
        std::fs::write(
            f.dir.path().join("providers.json"),
            json!({"providers": [
                {"id": "agent-off", "name":"Disabled Synthetic Agent", "purpose": "llm", "enabled": false, "consented": false}
            ]})
            .to_string(),
        )
        .unwrap();
        f.app.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config
                .providers
                .entry("agent-a".into())
                .or_default()
                .enabled = false;
            state.set_config(config, cx);
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            assert!(p.providers().unwrap().as_ref().unwrap().is_empty())
        });
        draw(&f, cx);
        let requested = Rc::new(std::cell::Cell::new(None));
        let _subscription = cx.update(|cx| {
            cx.subscribe(&f.app, {
                let requested = requested.clone();
                move |_, event: &crate::state::AppEvent, _| {
                    if let crate::state::AppEvent::OpenSettings(page) = event {
                        requested.set(*page);
                    }
                }
            })
        });
        f.panel.update(cx, |p, cx| p.open_provider_settings(cx));
        assert_eq!(
            requested.get(),
            Some(crate::state::SettingsPage::SummariesAndAi)
        );
    }

    #[gpui::test]
    fn panel_shows_queue_position_then_provider_model_and_elapsed_and_stops_ticking(
        cx: &mut TestAppContext,
    ) {
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        f.panel.update(cx, |p, cx| {
            p.choose_model(ModelChoice::Listed("alpha-1".into()), cx)
        });
        // Another meeting's summary was queued first: one job ahead.
        f.lib
            .write(|tx| {
                Queue::open(tx.root())?.enqueue(
                    tx,
                    ENRICH_KIND,
                    "m-0000ff",
                    json!({ "meeting_id": "m-0000ff" }),
                )
            })
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        enqueue_job(&f.lib, &f.s.meeting);
        f.panel.read_with(cx, |p, _| assert!(!p.ticking()));
        generate(&f, cx);
        cx.run_until_parked();
        f.panel.read_with(cx, |p, cx| {
            assert_eq!(p.phase(), &Phase::Queued(f.job.clone()));
            assert!(p.ticking());
            assert_eq!(p.status(cx).unwrap().0, "Queued · 1 job ahead");
        });
        // The user-started job is watched for its notification.
        f.app.read_with(cx, |s, _| {
            assert!(s.generations().is_watching(&f.job));
        });
        draw(&f, cx);

        let queue = Queue::open(f.lib.root()).unwrap();
        let lease = queue
            .claim(&f.lib, &f.job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        f.app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobStarted, &f.job), cx)
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, cx| {
            assert_eq!(p.phase(), &Phase::Running(f.job.clone()));
            assert!(p.ticking());
            let (text, error) = p.status(cx).unwrap();
            assert!(!error);
            assert_eq!(text, "Generating with Synthetic Agent · alpha-1");
            let elapsed = p
                .running_elapsed()
                .expect("running job reports elapsed time");
            assert!(
                elapsed_text(elapsed).starts_with("0:0"),
                "{}",
                elapsed_text(elapsed)
            );
        });
        draw(&f, cx);

        let meeting = f.s.meeting.clone();
        lease
            .commit(&f.lib, JobState::Done, |tx, _| {
                let mut m: Meeting = tx.library().load_meeting(&meeting)?;
                m.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                        "summary": "Synthetic summary."
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&m)
            })
            .unwrap();
        finish_like_the_worker(&f, lease);
        f.app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobDone, &f.job), cx)
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, cx| {
            assert_eq!(p.phase(), &Phase::Done);
            // The timer stops once nothing is queued or running.
            assert!(!p.ticking());
            assert_eq!(p.status(cx).unwrap().0, "Summary updated.");
        });
        f.app.read_with(cx, |s, _| {
            assert!(!s.generations().is_watching(&f.job));
        });
    }

    #[gpui::test]
    fn a_job_started_elsewhere_is_followed_when_the_view_opens(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s, job) = state_with_generate_cli(cx, dir.path());
        enqueue_job(&lib, &s.meeting);
        let id = s.meeting.clone();
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        let panel = window
            .update(cx, |view, _, _| view.generate_panel().clone())
            .unwrap();
        panel.read_with(cx, |p, cx| {
            assert_eq!(p.phase(), &Phase::Queued(job.clone()));
            assert!(!p.can_generate());
            assert_eq!(p.status(cx).unwrap().0, "Queued · next to run");
            // No saved summary yet. The initial transcript does not repaint a hidden panel.
            assert!(!p.ticking());
        });
        window
            .update(cx, |view, _, cx| {
                view.set_tab(crate::views::meeting::MeetingTab::Overview, cx)
            })
            .unwrap();
        panel.read_with(cx, |p, _| assert!(p.ticking()));
        let toggle_summary = |cx: &mut TestAppContext| {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            crate::ui::kit::dialog_gate::click(&mut visual, "about-summary", Role::Button);
        };
        toggle_summary(cx);
        panel.read_with(cx, |p, _| assert!(!p.ticking()));
        toggle_summary(cx);
        panel.read_with(cx, |p, _| assert!(p.ticking()));
        // Not started here: nothing to announce.
        app.read_with(cx, |s, _| assert!(!s.generations().is_watching(&job)));

        // The worker runs it and publishes; a reload of the meeting brings
        // the new summary (and no job) before the job's end is reported.
        // The moved result makes the run be read again: against the
        // baseline taken when following began it is new, so the durable
        // outcome ends the run without waiting for the event.
        let queue = Queue::open(lib.root()).unwrap();
        let lease = queue
            .claim(&lib, &job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        let meeting = s.meeting.clone();
        lease
            .commit(&lib, JobState::Done, |tx, _| {
                let mut m: Meeting = tx.library().load_meeting(&meeting)?;
                m.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                        "summary": "Synthetic summary."
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&m)
            })
            .unwrap();
        lease.release(&lib).unwrap();
        lib.write(|tx| {
            Queue::open(tx.root())?.remove_finished(tx, ENRICH_KIND, &FakeProcessProbe::new(4242))
        })
        .unwrap();
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            assert!(p.has_enrichment());
            assert_eq!(p.phase(), &Phase::Done);
            assert!(!p.ticking());
        });
        // The end reported late changes nothing.
        app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobDone, &job), cx)
        });
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Done);
            assert!(!p.ticking());
        });
    }

    #[gpui::test]
    fn a_generation_is_watched_and_announced_when_its_view_closes_before_queueing(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;
        let Fixture {
            window,
            panel,
            app,
            lib,
            s,
            job,
            dir: _dir,
        } = open(cx);
        let posted: Rc<RefCell<Vec<broscribe_ipc::NotificationRequest>>> = Rc::default();
        app.update(cx, |st, _| {
            let posted = posted.clone();
            st.set_generation_sink(Rc::new(move |notice, _, cx| {
                posted
                    .borrow_mut()
                    .push(notice.request_in(crate::i18n::locale(cx)))
            }))
        });
        panel.update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&lib, &s.meeting);
        window
            .update(cx, |_, window, cx| {
                panel.update(cx, |p, cx| p.generate(window, cx))
            })
            .unwrap();
        // The meeting closes before the CLI answers: view and panel go.
        let weak = panel.downgrade();
        drop(panel);
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(weak.upgrade().is_none(), "the panel outlived its view");
        app.read_with(cx, |st, _| assert!(st.generations().is_watching(&job)));

        let queue = Queue::open(lib.root()).unwrap();
        let lease = queue
            .claim(&lib, &job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        let meeting = s.meeting.clone();
        lease
            .commit(&lib, JobState::Done, |tx, _| {
                let mut m: Meeting = tx.library().load_meeting(&meeting)?;
                m.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                        "summary": "Synthetic summary."
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&m)
            })
            .unwrap();
        lease.release(&lib).unwrap();
        lib.write(|tx| {
            Queue::open(tx.root())?.remove_finished(tx, ENRICH_KIND, &FakeProcessProbe::new(4242))
        })
        .unwrap();
        app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobDone, &job), cx)
        });
        cx.run_until_parked();
        let posted = posted.borrow();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert_eq!(
            posted[0].title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Summary Ready",
                "Summary ready"
            )
        );
    }

    #[gpui::test]
    fn instructions_prefill_override_on_stdin_and_save_as_default(cx: &mut TestAppContext) {
        let f = open(cx);
        let mut config = f.app.read_with(cx, |s, _| s.config().clone());
        config.enrichment.instructions = Some("Synthetic default focus.".into());
        f.app.update(cx, |s, cx| s.set_config(config, cx));
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        let panel = f.panel.clone();
        f.window
            .update(cx, |_, window, cx| {
                panel.update(cx, |p, cx| p.toggle_instructions(window, cx))
            })
            .unwrap();
        f.panel.read_with(cx, |p, cx| {
            assert!(p.instructions_open());
            assert_eq!(
                p.instructions_input().read(cx).value().as_ref(),
                "Synthetic default focus."
            );
            // The unedited field uses the saved default at submission.
            assert_eq!(p.instructions_override(cx), None);
        });
        draw(&f, cx);
        let input = f.panel.read_with(cx, |p, _| p.instructions_input().clone());
        let custom = "Only the synthetic decisions, in two lines.";
        f.window
            .update(cx, |_, window, cx| {
                input.update(cx, |i, cx| i.set_value(custom.to_owned(), window, cx))
            })
            .unwrap();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        let call = enrich_calls(f.dir.path()).pop().unwrap();
        assert!(
            call.ends_with("--queue --provider agent-a --instructions-stdin --no-template --expect-providers synthetic-agent-grant"),
            "{call}"
        );
        assert!(
            !call.contains("synthetic decisions"),
            "instructions leaked into argv"
        );
        assert_eq!(log(f.dir.path(), "enrich-stdin"), custom);

        f.panel.update(cx, |p, cx| p.save_instructions_default(cx));
        cx.run_until_parked();
        assert!(log(f.dir.path(), "args.log").contains(" enrich instructions set --stdin\n"));
        assert_eq!(log(f.dir.path(), "saved-stdin"), custom);
        f.panel.read_with(cx, |p, _| {
            assert!(!p.instructions_notice(Locale::EnUs).unwrap().1);
        });
    }

    /// Publishes a new summary for the claimed job and finishes it the way
    /// the worker does, without reporting anything.
    fn publish_silently(f: &Fixture, created_at: &str) {
        let queue = Queue::open(f.lib.root()).unwrap();
        let lease = queue
            .claim(&f.lib, &f.job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        let meeting = f.s.meeting.clone();
        let created_at = created_at.to_owned();
        lease
            .commit(&f.lib, JobState::Done, |tx, _| {
                let mut m: Meeting = tx.library().load_meeting(&meeting)?;
                m.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "agent-a", "created_at": created_at,
                        "summary": "Synthetic summary."
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&m)
            })
            .unwrap();
        finish_like_the_worker(f, lease);
    }

    /// Counts the panel's `Finished` events.
    fn count_finished(
        f: &Fixture,
        cx: &mut TestAppContext,
    ) -> (Rc<std::cell::Cell<u32>>, Subscription) {
        let finished = Rc::new(std::cell::Cell::new(0));
        let seen = finished.clone();
        let sub = cx.update(|cx| {
            cx.subscribe(&f.panel, move |_, ev: &GenerateEvent, _| {
                if *ev == GenerateEvent::Finished {
                    seen.set(seen.get() + 1);
                }
            })
        });
        (finished, sub)
    }

    #[gpui::test]
    fn a_lost_job_event_still_ends_the_run_from_the_files(cx: &mut TestAppContext) {
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Queued(f.job.clone()));
            assert!(p.ticking());
        });
        // The worker finishes, but its events never reach the app.
        publish_silently(&f, "2026-11-15T00:00:00Z");
        for _ in 0..RECONCILE_TICKS {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Done, "not Generating for ever");
            assert!(!p.ticking());
        });
    }

    #[gpui::test]
    fn a_run_ends_on_its_own_result_even_when_the_job_is_queued_again(cx: &mut TestAppContext) {
        let f = open(cx);
        let (finished, _sub) = count_finished(&f, cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        // Our run publishes, and before the panel reads again another
        // surface queues the same job (same ID) for a new run.
        publish_silently(&f, "2026-11-15T00:00:00Z");
        assert_eq!(enqueue_job(&f.lib, &f.s.meeting), f.job);
        f.app.update(cx, |s, cx| {
            s.apply_worker_batch(event(ProgressEventKind::JobDone, &f.job), cx)
        });
        cx.run_until_parked();
        assert_eq!(finished.get(), 1, "our run is reported generated once");
        // The other run is then followed as one this panel did not start.
        f.panel.read_with(cx, |p, _| {
            assert!(p.phase().in_flight(), "{:?}", p.phase());
            assert!(p.has_enrichment());
        });
    }

    #[gpui::test]
    fn an_instructions_draft_survives_collapsing(cx: &mut TestAppContext) {
        let f = open(cx);
        let mut config = f.app.read_with(cx, |s, _| s.config().clone());
        config.enrichment.instructions = Some("Synthetic default focus.".into());
        f.app.update(cx, |s, cx| s.set_config(config, cx));
        let panel = f.panel.clone();
        let toggle = |cx: &mut TestAppContext| {
            f.window
                .update(cx, |_, window, cx| {
                    panel.update(cx, |p, cx| p.toggle_instructions(window, cx))
                })
                .unwrap();
        };
        toggle(cx);
        let input = f.panel.read_with(cx, |p, _| p.instructions_input().clone());
        let draft = "Only the synthetic risks.";
        f.window
            .update(cx, |_, window, cx| {
                input.update(cx, |i, cx| i.set_value(draft.to_owned(), window, cx))
            })
            .unwrap();
        // Collapsed: the draft is kept and still applies to the next run.
        toggle(cx);
        f.panel.read_with(cx, |p, cx| {
            assert!(!p.instructions_open());
            assert_eq!(p.instructions_override(cx).as_deref(), Some(draft));
        });
        draw(&f, cx);
        // Reopened: the draft, not the saved default.
        toggle(cx);
        f.panel.read_with(cx, |p, cx| {
            assert_eq!(p.instructions_input().read(cx).value().as_ref(), draft);
        });
    }

    #[gpui::test]
    fn switching_to_a_cached_provider_drops_the_old_lists_late_answer(cx: &mut TestAppContext) {
        let f = open(cx);
        // `remote`'s list is cached.
        f.panel
            .update(cx, |p, cx| p.choose_provider("remote".into(), cx));
        cx.run_until_parked();
        // Refresh the automatically preselected provider's cached list.
        // The request fails, but the user returns to `remote` before it answers.
        std::fs::write(f.dir.path().join("models-fail"), "").unwrap();
        f.panel.update(cx, |p, cx| {
            p.choose_provider("agent-a".into(), cx);
            assert!(!p.models_loading());
            p.refresh_models(cx);
            assert!(p.models_loading());
            p.choose_provider("remote".into(), cx);
            assert!(!p.models_loading());
            p.choose_model(ModelChoice::Listed("beta-2".into()), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            log(f.dir.path(), "models.log"),
            "agent-a\nremote\nagent-a\n"
        );
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.provider(), Some("remote"));
            assert_eq!(p.model_error(), None, "agent-a's failure is not remote's");
            assert!(!p.models_loading());
            assert_eq!(p.choice(), Some(&ModelChoice::Listed("beta-2".into())));
        });
    }

    #[gpui::test]
    fn key_invalidation_clears_stale_error_previous_and_refetches_and_reconciles_choice(
        cx: &mut TestAppContext,
    ) {
        let f = open(cx);
        f.panel.update(cx, |p, cx| {
            p.choose_model(ModelChoice::Listed("alpha-1".into()), cx)
        });

        // Cache a model-list error (e.g. pre-key 401 failure) on `agent-a`.
        std::fs::write(f.dir.path().join("models-fail"), "").unwrap();
        f.panel.update(cx, |p, cx| p.refresh_models(cx));
        cx.run_until_parked();
        f.panel.read_with(cx, |p, cx| {
            assert!(p.model_error().is_some());
            assert!(p.model_list(cx).is_none());
        });

        // Key invalidation without changing provider config fingerprint clears the cached error,
        // automatically refetches, and clears/flags the removed listed selection.
        std::fs::remove_file(f.dir.path().join("models-fail")).unwrap();
        std::fs::write(
            f.dir.path().join("models.json"),
            json!({"provider": "agent-a", "source": "cli", "configured_model": null,
                   "models": [{"id": "old-only"}, {"id": "shared"}]})
            .to_string(),
        )
        .unwrap();
        f.app.update(cx, |s, cx| {
            s.invalidate_model_lists_for_provider_if("agent-a", true, cx);
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, cx| {
            assert_eq!(p.model_error(), None);
            let list = p
                .model_list(cx)
                .expect("fresh list fetched after invalidation");
            let ids: Vec<&str> = list.models.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, ["old-only", "shared"]);
            assert_eq!(p.choice(), None);
            assert!(p.refreshed_choice);
        });

        // Select `old-only`, start a Revalidate fetch (which populates `models.previous`),
        // then invalidate the key before the fetch answers -> drops `previous`, blocks stale
        // `can_generate()`, refetches the new account's list, and reconciles `old-only` away.
        f.panel.update(cx, |p, cx| {
            p.choose_model(ModelChoice::Listed("old-only".into()), cx);
            assert!(p.can_generate());
            p.models_after_generation("agent-a", cx);
            assert!(p.models_loading());
            assert!(p.models.previous.is_some());
        });
        std::fs::write(
            f.dir.path().join("models.json"),
            json!({"provider": "agent-a", "source": "cli", "configured_model": null,
                   "models": [{"id": "new-only"}, {"id": "shared"}]})
            .to_string(),
        )
        .unwrap();
        f.app.update(cx, |s, cx| {
            s.invalidate_model_lists_for_provider_if("agent-a", true, cx);
        });
        f.panel.read_with(cx, |p, _| {
            assert!(p.models.previous.is_none());
            assert!(p.models_loading());
            assert!(!p.can_generate());
        });
        cx.run_until_parked();
        f.panel.read_with(cx, |p, cx| {
            assert!(!p.models_loading());
            let list = p.model_list(cx).expect("fresh account models");
            let ids: Vec<&str> = list.models.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, ["new-only", "shared"]);
            assert_eq!(p.choice(), None);
            assert!(p.refreshed_choice);
            assert!(!p.can_generate());
        });
        f.panel.update(cx, |p, cx| {
            p.choose_model(ModelChoice::Listed("shared".into()), cx);
            assert!(p.can_generate());
        });
    }

    #[gpui::test]
    fn settings_model_refresh_reconciles_generate_listed_choice_without_refetch(
        cx: &mut TestAppContext,
    ) {
        let f = open(cx);
        f.panel.update(cx, |p, cx| {
            p.choose_model(ModelChoice::Listed("alpha-1".into()), cx)
        });
        f.panel.read_with(cx, |p, _| assert!(p.can_generate()));

        let models_before = log(f.dir.path(), "models.log").lines().count();
        let key = f
            .app
            .read_with(cx, |s, _| model_cache_key("agent-a", s.config()));

        // Simulate Settings replacing the shared cache with a refreshed list that drops `alpha-1`.
        let replacement = parse_model_list(&json!({
            "provider": "agent-a",
            "source": "cli",
            "configured_model": null,
            "models": [{"id": "beta-2"}]
        }))
        .unwrap();
        f.app.update(cx, |s, cx| {
            s.forget_model_list(&key);
            s.cache_model_list(key.clone(), replacement, cx);
        });
        cx.run_until_parked();

        f.panel.read_with(cx, |p, cx| {
            assert_eq!(p.choice(), None);
            assert!(p.refreshed_choice);
            assert!(!p.can_generate());
            let list = p.model_list(cx).expect("replacement list present");
            let ids: Vec<&str> = list.models.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, ["beta-2"]);
        });
        assert_eq!(
            log(f.dir.path(), "models.log").lines().count(),
            models_before,
            "Settings cache replacement must not trigger redundant providers models fetches"
        );

        // Selecting a still-listed model survives a subsequent Settings refresh that keeps it.
        f.panel.update(cx, |p, cx| {
            p.choose_model(ModelChoice::Listed("beta-2".into()), cx)
        });
        let updated = parse_model_list(&json!({
            "provider": "agent-a",
            "source": "cli",
            "configured_model": null,
            "models": [{"id": "beta-2"}, {"id": "gamma-3"}]
        }))
        .unwrap();
        f.app.update(cx, |s, cx| {
            s.forget_model_list(&key);
            s.cache_model_list(key.clone(), updated, cx);
        });
        cx.run_until_parked();

        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.choice(), Some(&ModelChoice::Listed("beta-2".into())));
            assert!(!p.refreshed_choice);
            assert!(p.can_generate());
        });
        assert_eq!(
            log(f.dir.path(), "models.log").lines().count(),
            models_before
        );
    }

    #[gpui::test]
    fn pending_polls_reuse_file_version_and_terminal_reads_skip_meeting(cx: &mut TestAppContext) {
        // 1. Bound pending polls reuse the cached meeting FileVersion without rereading
        // meeting.json, yet still detect a silent publish on the next tick.
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Queued(f.job.clone()));
            assert!(
                p.request
                    .as_ref()
                    .and_then(|r| r.generation_run.as_deref())
                    .is_some(),
                "bound run token expected"
            );
        });
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        for _ in 0..(3 * RECONCILE_TICKS) {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        #[cfg(debug_assertions)]
        assert_eq!(
            broscribe_core::library::meeting_reads(),
            0,
            "unchanged pending polls must not reread meeting.json"
        );
        // Silent publish still ends the run on the next reconcile tick.
        publish_silently(&f, "2026-11-15T00:00:00Z");
        for _ in 0..RECONCILE_TICKS {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Done);
        });

        // 2. Cancelled run resolves to Phase::Cancelled even when meeting.json is unavailable.
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        let queue = Queue::open(f.lib.root()).unwrap();
        let run = queue.get(&f.job).unwrap().generation_run.unwrap();
        f.lib
            .write(|tx| queue.cancel_generation(tx, &f.job, &run))
            .unwrap();
        let meeting_json = f
            .lib
            .meeting_dir(&f.s.meeting)
            .unwrap()
            .join(broscribe_core::paths::MEETING_JSON);
        std::fs::remove_file(&meeting_json).unwrap();
        for _ in 0..RECONCILE_TICKS {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        f.panel.read_with(cx, |p, _| {
            assert_eq!(
                p.phase(),
                &Phase::Cancelled,
                "unreadable meeting must not mask Cancelled"
            );
        });

        // 3. Superseded run resolves to Phase::Idle even when meeting.json is unavailable.
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        let queue = Queue::open(f.lib.root()).unwrap();
        let run = queue.get(&f.job).unwrap().generation_run.unwrap();
        f.lib
            .write(|tx| {
                queue.cancel_generation(tx, &f.job, &run)?;
                queue.restart_finished(
                    tx,
                    ENRICH_KIND,
                    f.s.meeting.as_str(),
                    json!({ "meeting_id": f.s.meeting }),
                )
            })
            .unwrap();
        let meeting_json = f
            .lib
            .meeting_dir(&f.s.meeting)
            .unwrap()
            .join(broscribe_core::paths::MEETING_JSON);
        std::fs::remove_file(&meeting_json).unwrap();
        for _ in 0..RECONCILE_TICKS {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        f.panel.read_with(cx, |p, _| {
            assert_eq!(
                p.phase(),
                &Phase::Idle,
                "unreadable meeting must not mask Superseded"
            );
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn pending_poll_revalidates_changed_meeting_and_skips_symlinked_directory(
        cx: &mut TestAppContext,
    ) {
        let f = open(cx);
        f.panel
            .update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        enqueue_job(&f.lib, &f.s.meeting);
        generate(&f, cx);
        cx.run_until_parked();
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Queued(f.job.clone()));
        });

        // 1. An unrelated edit to meeting.json while the job stays pending forces one
        // revalidation read, keeps Phase::Queued, and caches the new FileVersion so
        // subsequent unchanged polls avoid rereading.
        f.lib
            .write(|tx| {
                let mut m = tx.load_meeting(&f.s.meeting)?;
                m.title = Some("Edited while pending".into());
                tx.save_meeting(&m)
            })
            .unwrap();
        for _ in 0..RECONCILE_TICKS {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        f.panel.read_with(cx, |p, _| {
            assert_eq!(p.phase(), &Phase::Queued(f.job.clone()));
        });
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        for _ in 0..(2 * RECONCILE_TICKS) {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        #[cfg(debug_assertions)]
        assert_eq!(
            broscribe_core::library::meeting_reads(),
            0,
            "revalidated pending meeting must cache its bracketed FileVersion"
        );

        // 2. Replace the cached meeting folder with a symlink to a backup holding the
        // same ID with a newer result timestamp: normal ID discovery skips symlinked
        // directories, so the panel must never follow the symlink and declare Phase::Done.
        let meeting_dir = f.lib.meeting_dir(&f.s.meeting).unwrap();
        let backup_dir = f.dir.path().join("backup-meeting");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let mut forged = f.lib.load_meeting(&f.s.meeting).unwrap();
        forged.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "agent-a",
                "created_at": "2026-11-16T00:00:00Z",
                "summary": "Forged backup summary."
            }))
            .unwrap(),
        );
        std::fs::write(
            backup_dir.join(broscribe_core::paths::MEETING_JSON),
            serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();
        std::fs::remove_dir_all(&meeting_dir).unwrap();
        std::os::unix::fs::symlink(&backup_dir, &meeting_dir).unwrap();

        for _ in 0..RECONCILE_TICKS {
            cx.executor().advance_clock(GENERATION_TICK);
            cx.run_until_parked();
        }
        f.panel.read_with(cx, |p, _| {
            assert_ne!(
                p.phase(),
                &Phase::Done,
                "pending poll must never follow a symlinked meeting directory"
            );
        });
    }

    #[gpui::test]
    fn overview_generate_reveals_hidden_invalid_instructions_and_other_model(
        cx: &mut TestAppContext,
    ) {
        let f = open(cx);
        let mut visual = gpui::VisualTestContext::from_window(f.window.into(), cx);
        f.panel
            .update(&mut visual, |p, cx| p.choose_provider("agent-a".into(), cx));
        visual.run_until_parked();

        // 1) Collapsed over-limit instructions: clicking Overview Generate opens Summary Options,
        //    expands Instructions, retains the draft, focuses the field, and exposes an Alert.
        let too_long = "x".repeat(INSTRUCTIONS_MAX_CHARS + 5);
        f.panel.update_in(&mut visual, |p, window, cx| {
            p.toggle_instructions(window, cx);
            p.instructions.input.update(cx, |input, cx| {
                input.set_value(too_long.clone(), window, cx)
            });
            p.toggle_instructions(window, cx);
            assert!(!p.instructions.open);
            assert!(p.options.is_none());
        });
        f.panel
            .update_in(&mut visual, |p, window, cx| p.generate(window, cx));
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        visual.run_until_parked();
        let expected_too_long = i18n::fmt_in(
            Locale::EnUs,
            Key::SettingsTemplatesErrBodyTooLong,
            &[(
                "limit",
                &crate::ui::format::integer_in(Locale::EnUs, INSTRUCTIONS_MAX_CHARS),
            )],
        );
        f.panel.update_in(&mut visual, |p, window, cx| {
            assert!(p.options.is_some(), "Options must open to show the error");
            assert!(p.instructions.open, "collapsed instructions must expand");
            assert_eq!(p.instructions.input.read(cx).value().as_str(), too_long);
            assert!(
                p.instructions
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "invalid instructions field must receive focus"
            );
            assert!(p.phase() == &Phase::Idle);
        });
        let err_id = f
            .panel
            .read_with(&visual, |p, _| p.live_id("instructions-error"));
        assert_eq!(
            tree.read(tree.find(err_id.as_ref())),
            ("Alert", expected_too_long.as_str())
        );
        assert!(enrich_calls(f.dir.path()).is_empty());

        // Control characters in collapsed instructions while Options is open + keyboard submit.
        let with_ctrl = "Synthetic\u{0007}note".to_owned();
        f.panel.update_in(&mut visual, |p, window, cx| {
            p.instructions.input.update(cx, |input, cx| {
                input.set_value(with_ctrl.clone(), window, cx)
            });
            p.toggle_instructions(window, cx);
            assert!(!p.instructions.open);
            p.submit_options(window, cx);
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        visual.run_until_parked();
        f.panel.update_in(&mut visual, |p, window, cx| {
            assert!(p.options.is_some());
            assert!(p.instructions.open);
            assert_eq!(p.instructions.input.read(cx).value().as_str(), with_ctrl);
            assert!(
                p.instructions
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "control-character instructions field must receive focus"
            );
            for locale in [Locale::EnUs, Locale::FrFr, Locale::PtBr] {
                assert_eq!(
                    p.instructions_error(locale, cx).as_deref(),
                    Some(i18n::t_in(
                        locale,
                        Key::SettingsTemplatesErrBodyControlChars
                    )),
                    "control-character error must be localized for {locale:?}"
                );
            }
        });
        assert_eq!(
            tree.read(tree.find(err_id.as_ref())),
            (
                "Alert",
                i18n::t_in(Locale::EnUs, Key::SettingsTemplatesErrBodyControlChars)
            )
        );

        // Close Options, clear invalid instructions, select invalid ModelChoice::Other,
        // and invoke Overview Generate: Options reopens with model-other-error Alert.
        f.panel.update_in(&mut visual, |p, window, cx| {
            p.instructions
                .input
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            p.choose_model(ModelChoice::Other, cx);
            p.other
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            p.close_options(window, cx);
            assert!(p.options.is_none());
            p.generate(window, cx);
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        visual.run_until_parked();
        f.panel.update_in(&mut visual, |p, window, cx| {
            assert!(
                p.options.is_some(),
                "Options must open for invalid Other model"
            );
            assert!(p.other_error().is_some());
            assert!(
                p.other.read(cx).focus_handle(cx).is_focused(window),
                "invalid Other model field must receive focus"
            );
            assert!(p.phase() == &Phase::Idle);
        });
        let other_err_id = f
            .panel
            .read_with(&visual, |p, _| p.live_id("model-other-error"));
        assert_eq!(
            tree.read(tree.find(other_err_id.as_ref())),
            (
                "Alert",
                i18n::t_in(Locale::EnUs, Key::SettingsProvidersModelInvalid)
            )
        );
        assert!(enrich_calls(f.dir.path()).is_empty());
    }
}
