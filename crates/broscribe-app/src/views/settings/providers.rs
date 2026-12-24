//! AI providers: the one place a provider is enabled (only after the human
//! accepts the registry's own consent text), disabled (which withdraws that
//! consent), tested, or given an API key. Settings shows every purpose; the
//! setup assistant's Summaries step shows the LLM providers only
//! ([`ProviderScope`]).
//!
//! Every action is a `broscribe providers …` CLI child. An API key goes to
//! `providers set-key` on stdin only (never argv or logs) from a masked draft
//! bound to its provider; opening another form, saving, cancelling and
//! [`ProvidersView::reset_drafts`] drop the draft. When a command ends,
//! [`AppState`] re-reads `config.toml` whether or not this view still exists,
//! so a command finishing after its view closed never leaves stale policy in
//! memory. Commands are tracked per provider and operation
//! ([`ProviderOp::may_start`]): one provider's command never disables
//! another provider's controls. Each control of a row (consent, API key,
//! test) shows its wait and last outcome on its own line
//! ([`ProviderControl`]), so one control's command never hides another's.
//!
//! Mounting: `cx.new(|cx| ProvidersView::new(state, scope, cx))`, then
//! [`ProvidersView::reload`] whenever it is shown.

use std::collections::BTreeMap;
use std::ffi::OsString;

use crate::ui::kit::Button;
use crate::ui::kit::DialogBody as _;
use crate::ui::kit::Input;
use broscribe_core::config::{Config, normalize_provider_name, validate_model_name};
use broscribe_core::provider_address::{normalized_origin, validate_provider_address};
use gpui::assets::IconName;
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::component::{Disableable as _, Sizable as _, WindowExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div,
};
use serde_json::Value;

use crate::i18n::{self, Key, Locale};
use crate::jobs::{ChildKind, CliError, failure_text};
use crate::state::AppState;
use crate::ui::Spoken as _;
use crate::ui::kit::{self, BadgeTone, StatusKind};
use crate::ui::select::{OptionItem, Picker};
use crate::ui::text_line;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::views::generate::{ModelCacheKey, ModelList, model_cache_key, parse_model_list};

use super::render::{
    settings_card, settings_card_row, settings_list_row, settings_row_list, settings_section,
};
use crate::views::settings::{args, muted, outcome, reload_config, row};

const MODEL_CHOICE_DEFAULT: &str = " broscribe:default";
const MODEL_CHOICE_OTHER: &str = " broscribe:other";
const PURPOSE_LLM: &str = "llm";
const PURPOSE_SEARCH: &str = "text_embedding";
const MODEL_SOURCE_NONE: &str = "none";

fn is_llm_provider(row: &ProviderRow) -> bool {
    row.purpose.as_deref() == Some(PURPOSE_LLM)
}

fn is_search_provider(row: &ProviderRow) -> bool {
    row.purpose.as_deref() == Some(PURPOSE_SEARCH)
}

fn configured_model<'a>(config: &'a Config, id: &str) -> Option<&'a str> {
    config
        .provider(id)
        .and_then(|p| p.model.as_deref())
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

fn resolved_last_run_model<'a>(
    config: &Config,
    provider: &ProviderRow,
    list: &'a ModelList,
) -> Option<&'a str> {
    match configured_model(config, &provider.id) {
        Some(model) => list
            .models
            .iter()
            .find(|item| item.id == model)
            .and_then(|item| item.resolved.as_deref()),
        None => list.default_resolved.as_deref(),
    }
}

fn list_providers_command() -> Vec<OsString> {
    args(["providers", "list"])
}

/// Provider IDs may start with a hyphen, including the literal ID `--`.
/// Keep every option in front of the positional terminator in that case.
fn provider_command(verb: &str, id: &str, options: &[&str]) -> Vec<OsString> {
    let mut command = args(["providers", verb]);
    if id.starts_with('-') {
        command.extend(options.iter().copied().map(OsString::from));
        command.extend(["--".into(), id.into()]);
    } else {
        command.push(id.into());
        command.extend(options.iter().copied().map(OsString::from));
    }
    command
}

fn prefer_provider_command(id: &str) -> Vec<OsString> {
    provider_command("prefer", id, &[])
}

pub(crate) fn provider_models_command(id: &str) -> Vec<OsString> {
    provider_command("models", id, &[])
}

fn set_provider_model_command(id: &str, model: Option<&str>) -> Vec<OsString> {
    match model {
        Some(model) => provider_command("set-model", id, &["--model", model]),
        None => provider_command("set-model", id, &["--default"]),
    }
}

fn add_provider_command(name: Option<&str>, address: &str, model: &str) -> Vec<OsString> {
    let mut cmd = args(["providers", "add", "--base-url", address, "--model", model]);
    if let Some(name) = name {
        cmd.push(format!("--name={name}").into());
    }
    cmd
}

fn configure_provider_command(id: &str, address: &str, model: &str) -> Vec<OsString> {
    provider_command("configure", id, &["--base-url", address, "--model", model])
}

fn strip_inference_returned<'a>(cause: &'a str, id: &str) -> Option<&'a str> {
    cause
        .strip_prefix(id)
        .and_then(|rest| rest.strip_prefix(" returned "))
}

/// Only BroScribe's known verdicts may become UI copy. Provider text can
/// contain paths, service responses or credentials, even after "returned".
fn test_verdict(detail: &str) -> Key {
    match detail {
        "a vector of 0 values" => Key::FeedbackSettingsProviderEmptyVector,
        detail if detail.starts_with("an unusable reply (") => {
            Key::FeedbackSettingsProviderInvalidReply
        }
        _ => Key::SettingsProvidersTestUnusable,
    }
}

const INFERENCE_ERROR: &str = "inference";

fn inference_detail<'a>(e: &'a crate::jobs::CliError, id: &str) -> Option<&'a str> {
    // raw-text-allowed: match the CLI verdict, never display the wire text.
    let message = e.message.as_str();
    let answered = message.strip_prefix("inference error: ").unwrap_or(message);
    strip_inference_returned(answered, id)
}

const VERB_ENABLE: &str = "enable";
const VERB_SET_KEY: &str = "set-key";

fn extract_non_empty_field(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v[*k].as_str().map(str::trim).filter(|d| !d.is_empty()))
        .map(str::to_owned)
}

fn extract_test_model(v: &Value) -> Option<String> {
    extract_non_empty_field(v, &["model"])
}

fn extract_test_failure(v: &Value) -> String {
    extract_non_empty_field(v, &["message", "detail"]).unwrap_or_default()
}

/// Which providers a [`ProvidersView`] lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderScope {
    /// Every provider, plus configured ones the registry no longer lists.
    All,
    /// Summary (LLM) providers; text-embedding providers are chosen with
    /// the models.
    Llm,
    /// Remote providers used for search by meaning.
    Search,
}

impl ProviderScope {
    fn includes(self, row: &ProviderRow) -> bool {
        match self {
            Self::All => true,
            Self::Llm => is_llm_provider(row),
            Self::Search => is_search_provider(row),
        }
    }
}

/// One provider from `broscribe providers list --json` (fields read
/// leniently).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ProviderLocation {
    Local,
    Cloud,
    Cli,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRow {
    pub id: String,
    /// The registry's display name (the id when it has none).
    pub name: String,
    /// Registry vendor used to recognize the exact terms shown for this provider.
    pub vendor: Option<String>,
    /// `llm` or `text_embedding`; `None` when unknown.
    pub purpose: Option<String>,
    pub enabled: bool,
    pub consented: bool,
    /// Detection of an agent CLI (`ready`, `not_installed`, …), if any.
    pub status: Option<String>,
    /// The registry's consent text; enabling is refused without it.
    pub consent_text: Option<String>,
    /// An OpenAI-compatible HTTP provider, which needs an API key.
    pub http: bool,
    pub location: ProviderLocation,
    pub origin: Option<String>,
    pub provider_confirmation: Option<String>,
    /// Whether the secret store holds its API key (`None`: unknown).
    pub has_key: Option<bool>,
    /// User-added OpenAI-compatible HTTP provider (`providers add`).
    pub custom: bool,
}

impl ProviderRow {
    fn not_installed(&self) -> bool {
        !self.http && matches!(self.status.as_deref(), Some("not_installed" | "not_found"))
    }
}

/// The server dialog of one HTTP provider. Opening it (for any provider),
/// saving or cancelling drops what was typed, so a key typed for one provider
/// can never be stored for another and no undo history keeps it.
struct HttpForm {
    /// Empty when adding a new custom server; otherwise the edited provider ID.
    provider: String,
    /// Monotonic token so a cancelled Add task never closes or mutates a later dialog.
    generation: u64,
    /// Once `providers add` created a server and the follow-up `set-key` failed,
    /// binds Save retries to `(created_id, expected_origin, add_warning)` instead of adding a duplicate.
    created: Option<(String, Option<String>, bool)>,
    name: Option<Entity<InputState>>,
    address: Entity<InputState>,
    model: Entity<InputState>,
    key: Entity<InputState>,
    baseline_address: String,
    baseline_model: String,
    invalid_address: bool,
    /// In-dialog error for Add mode, separate from card-level notices (e.g. "Server removed.").
    error: Option<ProviderText>,
    _validation: gpui::Subscription,
}

struct OtherModelDraft {
    provider: String,
    input: Entity<InputState>,
    saving: bool,
    error: Option<ProviderText>,
    _submit: Subscription,
}

#[derive(Clone, PartialEq)]
struct ProvidersStateSnapshot {
    providers: u64,
    profile_llm: Vec<String>,
    reading_size: broscribe_core::config::ReadingSize,
    /// The default provider's list: its key, whether it is cached, and its revisions.
    active_model_list: Option<(ModelCacheKey, bool, u64, u64)>,
    provider_key_revision: u64,
    writing_providers: std::collections::BTreeSet<String>,
}

fn is_escape_key(event: &gpui::KeyDownEvent) -> bool {
    event.keystroke.key == "escape" && !event.keystroke.modifiers.modified()
}

pub(crate) fn http_configured(config: Option<&broscribe_core::config::ProviderConfig>) -> bool {
    config.is_some_and(|provider| {
        provider.base_url.as_deref().is_some_and(|address| {
            broscribe_core::provider_address::validate_provider_address(address).is_ok()
        }) && provider
            .model
            .as_deref()
            .is_some_and(|model| broscribe_core::config::validate_model_name(model).is_ok())
    })
}

fn summary_rows<'a>(rows: &'a [ProviderRow], config: &Config) -> Vec<&'a ProviderRow> {
    let mut rows: Vec<_> = rows
        .iter()
        .filter(|row| {
            is_llm_provider(row) && config.provider(&row.id).is_some_and(|p| p.is_consented())
        })
        .collect();
    rows.sort_by(|a, b| {
        let priority = |row: &ProviderRow| {
            config
                .profile
                .llm
                .iter()
                .position(|id| id == &row.id)
                .unwrap_or(usize::MAX)
        };
        (priority(a), &a.id).cmp(&(priority(b), &b.id))
    });
    rows
}

fn key_store_note(locale: Locale) -> String {
    let store = i18n::secret_store_name_in(
        locale,
        broscribe_platform_native::NativePlatform::host_platform(),
    );
    i18n::fmt_in(
        locale,
        Key::SettingsProvidersKeyStoreNote,
        &[("store", store)],
    )
}

/// One `providers <verb> <id>` command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderOp {
    Enable,
    Disable,
    Test,
    DeleteKey,
    Remove,
}

/// A control of a provider row. Each shows its wait and last outcome on a
/// line of its own, so a newer outcome of one control is never replaced by
/// another control's wait or older outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderControl {
    /// Enable (after consent) and Disable: `provider-consent-result-<id>`.
    Consent,
    /// The server dialog's Save and Remove key: `provider-key-result-<id>`.
    Key,
    /// Test: `provider-result-<id>`.
    Test,
}

impl ProviderControl {
    /// The ID of this control's line on provider `id`'s row.
    fn line_id(self, id: &str) -> SharedString {
        match self {
            Self::Consent => format!("provider-consent-result-{id}"),
            Self::Key => format!("provider-key-result-{id}"),
            Self::Test => format!("provider-result-{id}"),
        }
        .into()
    }
}

impl ProviderOp {
    /// The control whose line shows this command's wait and outcome.
    pub fn control(self) -> ProviderControl {
        match self {
            Self::Enable | Self::Disable | Self::Remove => ProviderControl::Consent,
            Self::DeleteKey => ProviderControl::Key,
            Self::Test => ProviderControl::Test,
        }
    }

    /// The Pending words on its control's line while it runs for the
    /// provider shown as `name`.
    fn waiting(self, locale: Locale, name: &str) -> String {
        use Key::*;
        let key = match self {
            Self::Enable => SettingsProvidersWaitEnable,
            Self::Disable => SettingsProvidersWaitDisable,
            Self::Test => SettingsProvidersWaitTest,
            Self::Remove => SettingsProvidersWaitRemove,
            Self::DeleteKey => {
                return i18n::t_in(locale, SettingsProvidersWaitDeleteKey).to_owned();
            }
        };
        i18n::fmt_in(locale, key, &[("provider", name)])
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Enable => VERB_ENABLE,
            Self::Disable => "disable",
            Self::Test => "test",
            Self::DeleteKey => "delete-key",
            Self::Remove => "remove",
        }
    }

    /// The first sentence of its failure line.
    fn failed(self) -> Key {
        match self {
            Self::Enable => Key::SettingsProvidersFailEnable,
            Self::Disable => Key::SettingsProvidersFailDisable,
            Self::Test => Key::SettingsProvidersFailTest,
            Self::DeleteKey => Key::SettingsProvidersFailDeleteKey,
            Self::Remove => Key::SettingsProvidersFailRemove,
        }
    }

    /// It changes the provider's config or stored key.
    fn changes(self) -> bool {
        self != Self::Test
    }

    /// Whether it may start while `running` run for the same provider: a
    /// change waits for the provider's other changes; a test waits for
    /// every command of that provider (it uses the settled config and runs
    /// once at a time). Other providers never matter.
    pub fn may_start(self, running: &[ProviderOp]) -> bool {
        if self.changes() {
            !running.iter().any(|op| op.changes())
        } else {
            running.is_empty()
        }
    }
}

pub struct ProvidersView {
    state: Entity<AppState>,
    scope: ProviderScope,
    loaded: bool,
    show_missing: bool,
    hide_unavailable: bool,
    http_form: Option<HttpForm>,
    form_generation: u64,
    enable_focus: BTreeMap<String, FocusHandle>,
    setup_focus: BTreeMap<String, FocusHandle>,
    remove_focus: BTreeMap<(String, bool), FocusHandle>,
    add_server_focus: FocusHandle,
    configuring: std::collections::BTreeSet<String>,
    rows: Vec<ProviderRow>,
    error: Option<ProviderCause>,
    /// Bumped by every list; an older list's late answer is dropped.
    generation: u64,
    models_generation: u64,
    models_loading_for: Option<(ModelCacheKey, u64, u64)>,
    models_error: Option<(ModelCacheKey, u64, u64, ProviderCause)>,
    default_models_enabled: bool,
    /// No page shows this view; [`Self::reload`] catches up when one does.
    hidden: bool,
    model_save_generation: u64,
    model_saving: Option<(u64, String)>,
    model_notice: Option<(String, ProviderResult)>,
    prefer_notice: Option<(String, ProviderResult)>,
    other_model: Option<OtherModelDraft>,
    default_model_picker_focus: std::rc::Rc<std::cell::RefCell<Option<FocusHandle>>>,
    last_reloaded_key_revision: u64,
    last_state_snapshot: ProvidersStateSnapshot,
    /// The provider whose consent text is shown, awaiting an explicit answer.
    consent_for: Option<String>,
    consent_origin: Option<String>,
    /// The registry's text as the open question shows it.
    consent_text: Option<String>,
    /// The commands running, by provider.
    running: BTreeMap<String, Vec<ProviderOp>>,
    /// The last outcome of each control, by provider.
    results: BTreeMap<(String, ProviderControl), ProviderResult>,
    _state_observer: Subscription,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloudAiPrivacyState {
    Loading,
    Unknown,
    On,
    Off,
}

pub(crate) fn is_cloud_destination(
    row: &ProviderRow,
    config: Option<&broscribe_core::config::ProviderConfig>,
) -> bool {
    if let Some(url) = config.and_then(|p| p.base_url.as_deref())
        && let Ok(addr) = broscribe_core::provider_address::parse_provider_address(url)
    {
        return !broscribe_core::provider_address::loopback_host(addr.host);
    }
    if row.http {
        return matches!(row.location, ProviderLocation::Cloud);
    }
    !matches!(row.location, ProviderLocation::Local)
}

fn effective_origin(provider: &ProviderRow, config: &Config) -> Option<String> {
    if provider.http
        && let Some(url) = config
            .provider(&provider.id)
            .and_then(|p| p.base_url.as_deref())
        && let Ok(origin) = broscribe_core::provider_address::normalized_origin(url)
    {
        return Some(origin);
    }
    provider.origin.clone()
}

/// The cloud AI badge on Privacy and the page that changes it. `providers`
/// lists every purpose, so one read answers for summaries and search.
pub(crate) fn cloud_ai_privacy(
    config: &Config,
    providers: &ProvidersView,
) -> (CloudAiPrivacyState, super::SettingsPage) {
    use super::SettingsPage::{SpeechModels, SummariesAndAi};
    use broscribe_core::config::is_text_embedding_off;
    if providers.has_error() {
        return (CloudAiPrivacyState::Unknown, SummariesAndAi);
    }
    if !providers.is_loaded() {
        return (CloudAiPrivacyState::Loading, SummariesAndAi);
    }
    let rows = providers.visible_rows(config);
    let cloud_on = |row: &&ProviderRow| {
        let saved = config.provider(&row.id);
        saved.is_some_and(|p| p.is_consented())
            && (!row.http || http_configured(saved))
            && is_cloud_destination(row, saved)
    };
    let mut on = rows.iter().filter(cloud_on);
    if on.clone().any(|row| !is_search_provider(row)) {
        return (CloudAiPrivacyState::On, SummariesAndAi);
    }
    if !is_text_embedding_off(&config.profile.text_embedding)
        && on.any(|row| row.id == config.profile.text_embedding)
    {
        return (CloudAiPrivacyState::On, SpeechModels);
    }
    (CloudAiPrivacyState::Off, SummariesAndAi)
}

impl ProvidersView {
    /// An empty view; [`Self::reload`] lists the providers.
    pub fn new(state: Entity<AppState>, scope: ProviderScope, cx: &mut Context<Self>) -> Self {
        let (last_reloaded_key_revision, last_state_snapshot) = {
            let state = state.read(cx);
            let config = state.config();
            let key_rev = state.provider_key_revision();
            (
                key_rev,
                ProvidersStateSnapshot {
                    providers: state.providers_revision(),
                    profile_llm: config.profile.llm.clone(),
                    reading_size: config.appearance.reading_size,
                    active_model_list: None,
                    provider_key_revision: key_rev,
                    writing_providers: state.writing_providers().clone(),
                },
            )
        };
        let _state_observer = cx.observe(&state, |this, _, cx| {
            if this.hidden {
                return;
            }
            let snapshot = this.state_snapshot(cx);
            if snapshot == this.last_state_snapshot {
                return;
            }
            this.last_state_snapshot = snapshot.clone();
            this.prune_stale_model_state(cx);
            this.reconcile_other_draft(cx);
            this.ensure_default_models_loaded(cx);
            if this.loaded && this.last_reloaded_key_revision < snapshot.provider_key_revision {
                this.reload(cx);
            }
            cx.notify();
            if this.http_form.is_some() {
                cx.refresh_windows();
            }
        });
        Self {
            state,
            scope,
            loaded: false,
            show_missing: false,
            hide_unavailable: false,
            http_form: None,
            form_generation: 0,
            enable_focus: BTreeMap::new(),
            setup_focus: BTreeMap::new(),
            remove_focus: BTreeMap::new(),
            add_server_focus: cx.focus_handle(),
            configuring: Default::default(),
            rows: Vec::new(),
            error: None,
            generation: 0,
            models_generation: 0,
            models_loading_for: None,
            models_error: None,
            default_models_enabled: true,
            hidden: false,
            model_save_generation: 0,
            model_saving: None,
            model_notice: None,
            prefer_notice: None,
            other_model: None,
            default_model_picker_focus: std::rc::Rc::new(std::cell::RefCell::new(None)),
            last_reloaded_key_revision,
            last_state_snapshot,
            consent_for: None,
            consent_origin: None,
            consent_text: None,
            running: BTreeMap::new(),
            results: BTreeMap::new(),
            _state_observer,
        }
    }

    pub(crate) fn in_setup(mut self) -> Self {
        self.hide_unavailable = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn scope(&self) -> ProviderScope {
        self.scope
    }

    /// The listed providers in this view's scope.
    pub fn rows(&self) -> impl Iterator<Item = &ProviderRow> {
        let scope = self.scope;
        self.rows.iter().filter(move |r| scope.includes(r))
    }

    /// Whether the provider list has finished loading at least once.
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Whether the last provider listing failed.
    pub fn has_error(&self) -> bool {
        self.error.is_some()
    }

    /// The commands running for `id`.
    pub fn running(&self, id: &str) -> &[ProviderOp] {
        self.running.get(id).map_or(&[], Vec::as_slice)
    }

    /// The last outcome of `control` for `id`.
    #[cfg(test)]
    pub fn result(&self, id: &str, control: ProviderControl) -> Option<Result<String, String>> {
        self.results
            .get(&(id.to_owned(), control))
            .map(|result| provider_outcome(Locale::EnUs, result))
    }

    /// Records the outcome of `control` for `id`, replacing only that
    /// control's last outcome.
    fn tell(&mut self, id: String, control: ProviderControl, outcome: ProviderResult) {
        self.results.insert((id, control), outcome);
    }

    pub(crate) fn summary_rows(&self, config: &Config) -> Vec<&ProviderRow> {
        summary_rows(&self.rows, config)
    }

    fn shows_default_card(&self) -> bool {
        !self.hide_unavailable
            && self.scope == ProviderScope::All
            && !(self.error.is_some() && self.rows.is_empty())
    }

    pub(crate) fn defer_default_models(mut self) -> Self {
        self.default_models_enabled = false;
        self
    }

    pub(crate) fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }

    pub(crate) fn set_default_models_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.default_models_enabled == enabled {
            return;
        }
        self.default_models_enabled = enabled;
        if enabled {
            self.ensure_default_models_loaded(cx);
        }
    }

    fn state_snapshot(&self, cx: &App) -> ProvidersStateSnapshot {
        let state = self.state.read(cx);
        let config = state.config();
        let active_model_list = self.active_default_provider(config).map(|provider| {
            let key = model_cache_key(&provider.id, config);
            let cached = state.model_list(&key).is_some();
            let cache_revision = state.model_list_cache_revision(&provider.id);
            (
                key,
                cached,
                cache_revision,
                state.model_list_revision(&provider.id),
            )
        });
        ProvidersStateSnapshot {
            providers: state.providers_revision(),
            profile_llm: config.profile.llm.clone(),
            reading_size: config.appearance.reading_size,
            active_model_list,
            provider_key_revision: state.provider_key_revision(),
            writing_providers: state.writing_providers().clone(),
        }
    }

    fn prune_stale_model_state(&mut self, cx: &App) {
        let state = self.state.read(cx);
        if self
            .models_loading_for
            .as_ref()
            .is_some_and(|(k, rev, cache_rev)| {
                state.model_list_revision(&k.0) != *rev
                    || state.model_list_cache_revision(&k.0) != *cache_rev
            })
        {
            self.models_generation += 1;
            self.models_loading_for = None;
        }
        if self
            .models_error
            .as_ref()
            .is_some_and(|(k, rev, cache_rev, _)| {
                state.model_list_revision(&k.0) != *rev
                    || state.model_list_cache_revision(&k.0) != *cache_rev
            })
        {
            self.models_error = None;
        }
    }

    fn default_summary_selection<'a>(
        &'a self,
        config: &Config,
    ) -> (Vec<&'a ProviderRow>, Option<&'a ProviderRow>, bool) {
        let enabled = self.summary_rows(config);
        if enabled.is_empty() {
            return (enabled, None, false);
        }
        if !config.profile.llm.is_empty()
            && !enabled
                .iter()
                .any(|row| config.profile.llm.contains(&row.id))
        {
            return (enabled, None, true);
        }
        let active = enabled.first().copied();
        (enabled, active, false)
    }

    fn active_default_provider(&self, config: &Config) -> Option<&ProviderRow> {
        self.default_summary_selection(config).1
    }

    pub(crate) fn has_active_summary_provider(&self, config: &Config) -> bool {
        self.active_default_provider(config).is_some()
    }

    fn reconcile_other_draft(&mut self, cx: &App) {
        let config = self.state.read(cx).config();
        let enabled = self.summary_rows(config);
        let enabled_empty = enabled.is_empty();
        let active_id: Option<String> = self.active_default_provider(config).map(|r| r.id.clone());
        let drop_prefer = self.prefer_notice.as_ref().is_some_and(|(notice_id, res)| {
            enabled_empty
                || (res.is_ok() && active_id.as_deref() != Some(notice_id.as_str()))
                || (res.is_err() && !enabled.iter().any(|r| r.id == *notice_id))
        });
        if self
            .other_model
            .as_ref()
            .is_some_and(|draft| active_id.as_deref() != Some(draft.provider.as_str()))
        {
            self.other_model = None;
        }
        if self
            .model_notice
            .as_ref()
            .is_some_and(|(notice_id, _)| active_id.as_deref() != Some(notice_id.as_str()))
        {
            self.model_notice = None;
        }
        if drop_prefer {
            self.prefer_notice = None;
        }
    }

    pub fn ensure_default_models_loaded(&mut self, cx: &mut Context<Self>) {
        self.prune_stale_model_state(cx);
        if !self.default_models_enabled || !self.shows_default_card() || !self.loaded {
            return;
        }
        let (provider_id, key, revision, cache_revision, cached) = {
            let state = self.state.read(cx);
            let config = state.config();
            let Some(active) = self.active_default_provider(config) else {
                self.models_loading_for = None;
                self.models_error = None;
                return;
            };
            let key = model_cache_key(&active.id, config);
            let revision = state.model_list_revision(&active.id);
            let cache_revision = state.model_list_cache_revision(&active.id);
            let cached = state.model_list(&key).is_some();
            (active.id.clone(), key, revision, cache_revision, cached)
        };
        if cached {
            return;
        }
        if self.models_loading_for.as_ref() == Some(&(key.clone(), revision, cache_revision))
            || self
                .models_error
                .as_ref()
                .is_some_and(|(k, r, cr, _)| k == &key && *r == revision && *cr == cache_revision)
        {
            return;
        }
        self.fetch_models(provider_id, cx);
    }

    pub fn refresh_default_models(&mut self, cx: &mut Context<Self>) {
        let Some(provider_id) = self
            .active_default_provider(self.state.read(cx).config())
            .map(|r| r.id.clone())
        else {
            return;
        };
        if self.model_saving.is_some() || self.is_provider_busy_for_model(&provider_id, cx) {
            return;
        }
        self.fetch_models(provider_id, cx);
    }

    fn fetch_models(&mut self, provider_id: String, cx: &mut Context<Self>) {
        let (key, start_revision, start_cache_revision) = {
            let state = self.state.read(cx);
            (
                model_cache_key(&provider_id, state.config()),
                state.model_list_revision(&provider_id),
                state.model_list_cache_revision(&provider_id),
            )
        };
        self.models_generation += 1;
        let generation = self.models_generation;
        self.models_loading_for = Some((key.clone(), start_revision, start_cache_revision));
        self.models_error = None;
        cx.notify();
        let state = self.state.clone();
        let task = state.read(cx).run_cli(
            provider_models_command(&provider_id),
            ChildKind::Command,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let parsed = match result {
                Ok(val) => parse_model_list(&val)
                    .map_err(|_| ProviderCause::Label(Key::CommonCommandUnexpectedAnswer)),
                Err(e) => Err(ProviderCause::command(e)),
            };
            let _ = this.update(cx, |this, cx| {
                if this.models_generation != generation {
                    return;
                }
                let current = {
                    let state = state.read(cx);
                    (
                        state.model_list_revision(&provider_id),
                        state.model_list_cache_revision(&provider_id),
                    )
                };
                // Another key, or a list a meeting read meanwhile, is newer than this one.
                if current != (start_revision, start_cache_revision) {
                    if this.models_loading_for.as_ref()
                        == Some(&(key.clone(), start_revision, start_cache_revision))
                    {
                        this.models_loading_for = None;
                    }
                    this.ensure_default_models_loaded(cx);
                    this.last_state_snapshot = this.state_snapshot(cx);
                    cx.notify();
                    return;
                }
                this.models_loading_for = None;
                let still_matches = {
                    let s = state.read(cx);
                    let config = s.config();
                    this.active_default_provider(config).map(|r| r.id.as_str())
                        == Some(provider_id.as_str())
                        && model_cache_key(&provider_id, config) == key
                };
                if !still_matches {
                    cx.notify();
                    return;
                }
                match parsed {
                    Ok(list) => {
                        this.models_error = None;
                        state.update(cx, |s, cx| s.cache_model_list(key, list, cx));
                    }
                    Err(err) => {
                        this.models_error = Some((key, start_revision, start_cache_revision, err));
                    }
                }
                this.last_state_snapshot = this.state_snapshot(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn select_default_model(
        &mut self,
        provider_id: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model_saving.is_some() || self.is_provider_busy_for_model(provider_id, cx) {
            return;
        }
        if value == MODEL_CHOICE_OTHER {
            self.open_other_model(provider_id.to_owned(), window, cx);
            return;
        }
        self.other_model = None;
        let model = (value != MODEL_CHOICE_DEFAULT).then(|| value.to_owned());
        let same_as_configured =
            configured_model(self.state.read(cx).config(), provider_id) == model.as_deref();
        if same_as_configured {
            cx.notify();
            return;
        }
        self.set_default_model(provider_id.to_owned(), model, cx);
    }

    fn set_default_model(
        &mut self,
        provider_id: String,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.model_saving.is_some() || self.is_provider_busy_for_model(&provider_id, cx) {
            return;
        }
        if let Some(m) = model.as_deref()
            && broscribe_core::config::validate_model_name(m).is_err()
        {
            self.model_notice = Some((
                provider_id,
                Err(ProviderText::Label(Key::SettingsProvidersModelInvalid)),
            ));
            cx.notify();
            return;
        }
        if !self
            .state
            .update(cx, |s, cx| s.try_begin_provider_write(&provider_id, cx))
        {
            return;
        }
        self.model_save_generation += 1;
        let save_gen = self.model_save_generation;
        self.model_saving = Some((save_gen, provider_id.clone()));
        self.model_notice = None;
        self.prefer_notice = None;
        cx.notify();
        let state = self.state.clone();
        let task = state.read(cx).run_cli(
            set_provider_model_command(&provider_id, model.as_deref()),
            ChildKind::Command,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            cx.update(|cx| reload_config(&state, cx)).await;
            cx.update(|cx| {
                state.update(cx, |s, cx| s.end_provider_write(&provider_id, cx));
            });
            let _ = this.update(cx, |this, cx| {
                if this
                    .model_saving
                    .as_ref()
                    .is_some_and(|(gen_id, _)| *gen_id == save_gen)
                {
                    this.model_saving = None;
                }
                let still_active = this
                    .active_default_provider(this.state.read(cx).config())
                    .map(|r| r.id.as_str())
                    == Some(provider_id.as_str());
                if still_active {
                    this.model_notice = Some((
                        provider_id,
                        result
                            .map(|_| ProviderText::Label(Key::SettingsProvidersModelSaved))
                            .map_err(|e| {
                                ProviderText::Failed(
                                    Key::SettingsProvidersModelSaveFailed,
                                    ProviderCause::command(e),
                                )
                            }),
                    ));
                }
                this.ensure_default_models_loaded(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn open_other_model(
        &mut self,
        provider_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model_saving.is_some() || self.is_provider_busy_for_model(&provider_id, cx) {
            return;
        }
        let initial = configured_model(self.state.read(cx).config(), &provider_id)
            .unwrap_or_default()
            .to_owned();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(provider_placeholder(
                    Key::SettingsProvidersModelNamePlaceholder,
                    window,
                    cx,
                ))
                .default_value(initial)
        });
        input.focus_handle(cx).focus(window, cx);
        let submit = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_other_model(window, cx);
            }
        });
        self.model_notice = None;
        self.prefer_notice = None;
        self.other_model = Some(OtherModelDraft {
            provider: provider_id,
            input,
            saving: false,
            error: None,
            _submit: submit,
        });
        cx.notify();
    }

    fn close_other_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.other_model.as_ref().is_some_and(|draft| draft.saving) {
            return;
        }
        self.other_model = None;
        if let Some(focus) = self.default_model_picker_focus.borrow().clone() {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn submit_other_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = &self.other_model else {
            return;
        };
        if draft.saving || self.model_saving.is_some() {
            return;
        }
        let provider_id = draft.provider.clone();
        if self.is_provider_busy_for_model(&provider_id, cx) {
            return;
        }
        let active_id = self
            .active_default_provider(self.state.read(cx).config())
            .map(|r| r.id.clone());
        if active_id.as_deref() != Some(provider_id.as_str()) {
            self.other_model = None;
            cx.notify();
            return;
        }
        let trimmed = draft.input.read(cx).value().trim().to_owned();
        if broscribe_core::config::validate_model_name(&trimmed).is_err() {
            if let Some(draft) = &mut self.other_model {
                draft.error = Some(ProviderText::Label(Key::SettingsProvidersModelInvalid));
            }
            cx.notify();
            return;
        }
        if !self
            .state
            .update(cx, |s, cx| s.try_begin_provider_write(&provider_id, cx))
        {
            return;
        }
        if let Some(draft) = &mut self.other_model {
            draft.saving = true;
            draft.error = None;
        }
        self.model_save_generation += 1;
        let save_gen = self.model_save_generation;
        self.model_saving = Some((save_gen, provider_id.clone()));
        self.model_notice = None;
        self.prefer_notice = None;
        cx.notify();
        let window_handle = window.window_handle();
        let focus_target = self.default_model_picker_focus.clone();
        let state = self.state.clone();
        let task = state.read(cx).run_cli(
            set_provider_model_command(&provider_id, Some(&trimmed)),
            ChildKind::Command,
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            cx.update(|cx| reload_config(&state, cx)).await;
            cx.update(|cx| {
                state.update(cx, |s, cx| s.end_provider_write(&provider_id, cx));
            });
            let closed = this
                .update(cx, |this, cx| {
                    if this
                        .model_saving
                        .as_ref()
                        .is_some_and(|(gen_id, _)| *gen_id == save_gen)
                    {
                        this.model_saving = None;
                    }
                    let still_active = this
                        .active_default_provider(this.state.read(cx).config())
                        .map(|r| r.id.as_str())
                        == Some(provider_id.as_str());
                    let mut closed = false;
                    match result {
                        Ok(_) => {
                            if let Some(draft) = &mut this.other_model
                                && draft.provider == provider_id
                            {
                                if draft.input.read(cx).value().trim() == trimmed {
                                    this.other_model = None;
                                    closed = true;
                                } else {
                                    draft.saving = false;
                                }
                            }
                            if still_active {
                                this.model_notice = Some((
                                    provider_id,
                                    Ok(ProviderText::Label(Key::SettingsProvidersModelSaved)),
                                ));
                            }
                        }
                        Err(e) => {
                            let msg = ProviderText::Failed(
                                Key::SettingsProvidersModelSaveFailed,
                                ProviderCause::command(e),
                            );
                            if let Some(draft) = &mut this.other_model
                                && draft.provider == provider_id
                            {
                                draft.saving = false;
                                draft.error = Some(msg);
                            } else if still_active {
                                this.model_notice = Some((provider_id, Err(msg)));
                            }
                        }
                    }
                    this.ensure_default_models_loaded(cx);
                    cx.notify();
                    closed
                })
                .unwrap_or(false);
            if closed {
                let _ = window_handle.update(cx, |_, window, cx| {
                    if let Some(focus) = focus_target.borrow().clone() {
                        focus.focus(window, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn prefer(&mut self, id: String, cx: &mut Context<Self>) {
        if self.model_saving.is_some()
            || self.is_provider_busy_for_model(&id, cx)
            || !self
                .state
                .update(cx, |s, cx| s.try_begin_provider_write(&id, cx))
        {
            return;
        }
        self.configuring.insert(id.clone());
        self.results.remove(&(id.clone(), ProviderControl::Consent));
        self.other_model = None;
        self.model_notice = None;
        self.prefer_notice = None;
        self.models_error = None;
        cx.notify();
        let state = self.state.clone();
        let name = self
            .rows
            .iter()
            .find(|r| r.id == id)
            .map_or_else(|| id.clone(), |r| r.name.clone());
        let task = state
            .read(cx)
            .run_cli(prefer_provider_command(&id), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            cx.update(|cx| reload_config(&state, cx)).await;
            cx.update(|cx| {
                state.update(cx, |s, cx| s.end_provider_write(&id, cx));
            });
            let _ = this.update(cx, |this, cx| {
                this.configuring.remove(&id);
                let outcome = result
                    .map(|_| ProviderText::Provider(Key::SettingsProvidersPreferUpdated, name))
                    .map_err(|e| {
                        ProviderText::Failed(
                            Key::SettingsProvidersPreferSaveFailed,
                            ProviderCause::command(e),
                        )
                    });
                if this.shows_default_card() {
                    this.prefer_notice = Some((id, outcome));
                } else {
                    this.tell(id, ProviderControl::Consent, outcome);
                }
                this.ensure_default_models_loaded(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn is_configuring(&self, id: &str) -> bool {
        self.configuring.contains(id)
    }

    pub(crate) fn is_saving_model_for(&self, id: &str) -> bool {
        self.model_saving
            .as_ref()
            .is_some_and(|(_, saving_id)| saving_id == id)
    }

    pub(crate) fn is_provider_busy_for_model(&self, id: &str, cx: &App) -> bool {
        self.is_configuring(id)
            || self.state.read(cx).is_provider_writing(id)
            || !self.running(id).is_empty()
    }

    fn show_terms(
        &mut self,
        provider: &ProviderRow,
        opener: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_drafts(cx);
        let id = provider.id.clone();
        self.ask_consent(provider, cx);
        let consent_origin = self.consent_origin.clone();
        let provider = provider.clone();
        let cancel = cx.weak_entity();
        let accept = cancel.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let locale = i18n::locale(cx);
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line(
                        "provider-terms-title",
                        i18n::fmt_in(
                            locale,
                            Key::SettingsProvidersConsentTitle,
                            &[("provider", &provider.name)],
                        ),
                    ),
                    "provider-terms",
                    "provider-terms-actions",
                    "provider-terms-cancel",
                    kit::confirm_line(
                        "provider-terms-accept",
                        i18n::t_in(locale, Key::SettingsProvidersConsentAccept),
                    ),
                );
                spec.primary_action = true;
                spec.irreversible = false;
                if let Some(terms) = &provider.consent_text {
                    let terms = consent_words_in(locale, &provider, terms);
                    let terms = match consent_origin.as_deref() {
                        Some(origin) => i18n::fmt_in(
                            locale,
                            Key::SettingsProvidersConsentServer,
                            &[("terms", &terms), ("origin", origin)],
                        ),
                        None => terms,
                    };
                    spec.caveat = Some(kit::confirm_line("provider-terms-text", terms));
                } else {
                    spec.status = Some((
                        kit::confirm_line(
                            "provider-terms-missing",
                            i18n::t_in(locale, Key::SettingsProvidersConsentMissing),
                        ),
                        StatusKind::Failed,
                    ));
                    spec.action_visible = false;
                }
                spec.goes_key = Key::SettingsProvidersConsentSentHeading;
                spec.goes.push(kit::confirm_line(
                    "provider-terms-sent",
                    if is_search_provider(&provider) {
                        i18n::t_in(locale, Key::SettingsProvidersConsentSentSearch)
                    } else {
                        i18n::t_in(locale, Key::SettingsProvidersConsentSentSummary)
                    },
                ));
                spec.stays.push(kit::confirm_line(
                    "provider-terms-kept",
                    i18n::t_in(locale, Key::SettingsProvidersConsentKept),
                ));
                Some(spec)
            },
            move |_, cx| {
                let _ = cancel.update(cx, |this, cx| this.decline_consent(cx));
                true
            },
            move |_, cx| {
                let _ = accept.update(cx, |this, cx| this.accept_consent(id.clone(), cx));
                true
            },
        );
    }

    fn confirm_provider_action(
        &self,
        provider: &ProviderRow,
        remove_provider: bool,
        opener: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use Key::*;
        let (id, name) = (provider.id.clone(), provider.name.clone());
        let origin = remove_provider
            .then(|| effective_origin(provider, self.state.read(cx).config()))
            .flatten();
        let (success, p, actions, cancel, title_k, ok_k) = if remove_provider {
            (
                Some(self.add_server_focus.clone()),
                "provider-remove",
                "provider-remove-actions",
                "provider-remove-cancel",
                SettingsProvidersRemoveTitle,
                SettingsProvidersRemoveConfirm,
            )
        } else {
            (
                self.setup_focus.get(&id).cloned(),
                "provider-remove-key",
                "provider-remove-key-actions",
                "provider-remove-key-cancel",
                SettingsProvidersRemoveKeyTitle,
                SettingsProvidersRemoveKeyConfirm,
            )
        };
        let view = cx.weak_entity();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let l = i18n::locale(cx);
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line(
                        format!("{p}-title"),
                        i18n::fmt_in(l, title_k, &[("provider", &name)]),
                    ),
                    p,
                    actions,
                    cancel,
                    kit::confirm_line(format!("{p}-confirm"), i18n::t_in(l, ok_k)),
                );
                spec.success_focus = success.clone();
                let body = if remove_provider {
                    match origin.as_deref() {
                        Some(origin) => i18n::fmt_in(
                            l,
                            SettingsProvidersRemoveBodyOrigin,
                            &[("origin", origin)],
                        ),
                        None => i18n::t_in(l, SettingsProvidersRemoveBody).to_owned(),
                    }
                } else {
                    i18n::t_in(l, SettingsProvidersRemoveKeyBody).to_owned()
                };
                spec.caveat = Some(kit::confirm_line(format!("{p}-consequence"), body));
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = view.update(cx, |this, cx| {
                    if remove_provider {
                        this.run(ProviderOp::Remove, id.clone(), cx)
                    } else {
                        this.remove_api_key(id.clone(), cx)
                    }
                });
                true
            },
        );
    }

    fn open_http_form<'a>(
        &mut self,
        provider: impl Into<Option<&'a ProviderRow>>,
        opener: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let provider = provider.into();
        let id = provider.map_or("", |p| p.id.as_str());
        if self.is_saving_model_for(id)
            || self.is_configuring(id)
            || self.state.read(cx).is_provider_writing(id)
        {
            return;
        }
        self.reset_drafts(cx);
        // The dialog never opens beside its last save's outcome (for Edit mode;
        // Add mode keeps its in-dialog errors separate from card-level notices).
        if !id.is_empty() {
            self.results.remove(&(id.to_owned(), ProviderControl::Key));
        }
        let config = provider
            .and_then(|p| self.state.read(cx).config().provider(&p.id).cloned())
            .unwrap_or_default();
        let baseline_address = config
            .base_url
            .filter(|a| validate_provider_address(a).is_ok())
            .map(|a| a.trim().to_owned())
            .unwrap_or_default();
        let baseline_model = config
            .model
            .map(|m| m.trim().to_owned())
            .unwrap_or_default();
        let mut field = |key: Key, val: String, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(provider_placeholder(key, window, cx))
                    .default_value(val)
            })
        };
        let name_input = provider.is_none().then(|| {
            field(
                Key::SettingsProvidersSetupNamePlaceholder,
                String::new(),
                cx,
            )
        });
        let address = field(
            Key::SettingsProvidersSetupServerPlaceholder,
            baseline_address.clone(),
            cx,
        );
        let model = field(
            Key::SettingsProvidersSetupModelPlaceholder,
            baseline_model.clone(),
            cx,
        );
        let key = masked_key_input(window, cx);
        let validation = cx.subscribe_in(&address, window, |this, input, event, _, cx| {
            if matches!(event, InputEvent::Blur)
                && let Some(form) = this.http_form.as_mut()
                && form.address == *input
            {
                form.invalid_address =
                    validate_provider_address(input.read(cx).value().as_ref()).is_err();
                cx.refresh_windows();
            }
        });
        let first_focus = name_input.clone().unwrap_or_else(|| address.clone());
        self.form_generation += 1;
        self.http_form = Some(HttpForm {
            provider: id.to_owned(),
            generation: self.form_generation,
            created: None,
            name: name_input,
            address,
            model,
            key,
            baseline_address,
            baseline_model,
            invalid_address: false,
            error: None,
            _validation: validation,
        });
        if window.root::<gpui::component::Root>().flatten().is_none() {
            return;
        }
        opener.focus(window, cx);
        let view = cx.entity();
        let title_name = provider.map(|p| p.name.clone());
        let initial = std::cell::Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            let locale = i18n::locale(cx);
            let title = title_name.as_deref().map_or_else(
                || i18n::t_in(locale, Key::SettingsProvidersAddTitle).to_owned(),
                |n| i18n::fmt_in(locale, Key::SettingsProvidersSetupTitle, &[("provider", n)]),
            );
            // BroScribe's dialogs stand on the popover ground, not the desk.
            let dialog = dialog.bg(gpui::component::ActiveTheme::theme(cx).popover);
            if initial.replace(false) {
                first_focus.focus_handle(cx).focus(window, cx);
            }
            let this = view.read(cx);
            let Some(form) = &this.http_form else {
                return dialog;
            };
            let key_label = match this
                .rows
                .iter()
                .find(|row| row.id == form.provider)
                .and_then(|row| row.has_key)
            {
                Some(true) => i18n::t_in(locale, Key::SettingsProvidersSetupKeyLabelChange),
                _ => i18n::t_in(locale, Key::SettingsProvidersSetupKeyLabelOptional),
            };
            let saving = this.is_configuring(&form.provider);
            let locked = saving || form.created.is_some();
            let dialog_status = if form.provider.is_empty() {
                if saving {
                    Some(kit::status_line(
                        "provider-add-dialog-status",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsProvidersWaitAdd),
                        cx,
                    ))
                } else {
                    form.error.as_ref().map(|err| {
                        kit::status_line(
                            "provider-add-dialog-error",
                            StatusKind::Failed,
                            err.text_in(locale),
                            cx,
                        )
                    })
                }
            } else {
                this.control_line(&form.provider, &title, ProviderControl::Key, cx)
            };
            let cancel = view.downgrade();
            let save = cancel.clone();
            let finish = cancel.clone();
            dialog
                .title(kit::dialog_heading("provider-setup-title", title.clone()))
                .width(window.rem_size() * 30.)
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .on_cancel(move |_, _, cx| {
                    let _ = cancel.update(cx, |this, cx| this.reset_drafts(cx));
                    true
                })
                .on_close({
                    let opener = opener.clone();
                    move |_, window, cx| opener.focus(window, cx)
                })
                .scroll_body(
                    "provider-setup-body",
                    kit::stack()
                        .w_full()
                        .items_stretch()
                        .when_some(form.name.as_ref(), |el, name_input| {
                            el.child(kit::field(
                                "provider-name-title",
                                i18n::t_in(locale, Key::SettingsProvidersSetupNameLabel),
                                None,
                                |label| Input::new(name_input).aria_label(label).disabled(locked),
                                cx,
                            ))
                        })
                        .child(kit::field(
                            "provider-address-title",
                            i18n::t_in(locale, Key::SettingsProvidersSetupServerLabel),
                            None,
                            |label| Input::new(&form.address).aria_label(label).disabled(locked),
                            cx,
                        ))
                        .when(form.invalid_address, |form| {
                            form.child(kit::status_line(
                                "provider-address-error",
                                StatusKind::Failed,
                                i18n::t_in(locale, Key::SettingsProvidersSetupServerHint),
                                cx,
                            ))
                        })
                        .child(kit::field(
                            "provider-model-title",
                            i18n::t_in(locale, Key::SettingsProvidersSetupModelLabel),
                            None,
                            |label| Input::new(&form.model).aria_label(label).disabled(locked),
                            cx,
                        ))
                        .child(kit::field(
                            "provider-key-title",
                            key_label,
                            Some((
                                "provider-secret-store".into(),
                                key_store_note(locale).into(),
                            )),
                            |label| Input::new(&form.key).aria_label(label).disabled(saving),
                            cx,
                        ))
                        .children(dialog_status),
                )
                .footer(kit::confirm_actions(
                    Button::new("provider-setup-cancel")
                        .label(i18n::t_in(locale, Key::CommonCancel))
                        .outline()
                        .on_click(move |_, window, cx| {
                            let _ = finish.update(cx, |this, cx| this.reset_drafts(cx));
                            window.close_dialog(cx);
                        }),
                    Button::new("provider-setup-save")
                        .label(i18n::t_in(locale, Key::SettingsProvidersSetupSave))
                        .map(|button| kit::primary(button, false, cx))
                        .disabled(
                            this.is_configuring(&form.provider)
                                || this.is_saving_model_for(&form.provider)
                                || this.state.read(cx).is_provider_writing(&form.provider),
                        )
                        .on_click(move |_, window, cx| {
                            let _ = save.update(cx, |this, cx| this.save_http_form(window, cx));
                        }),
                    cx,
                ))
        });
    }

    fn save_http_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.http_form else {
            return;
        };
        let id = form.provider.clone();
        let adding = id.is_empty();
        let form_gen = form.generation;
        let pre_created = form.created.clone();
        let name_value = form
            .name
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_owned());
        let address = form.address.read(cx).value().trim().to_owned();
        let model = form.model.read(cx).value().trim().to_owned();
        let key_input = form.key.clone();
        let (address_changed, model_changed) = (
            address != form.baseline_address,
            model != form.baseline_model,
        );
        if pre_created.is_none() {
            if validate_provider_address(&address).is_err() {
                if let Some(form) = &mut self.http_form {
                    form.invalid_address = true;
                    form.error = None;
                }
                if !adding {
                    self.results.remove(&(id, ProviderControl::Key));
                }
                cx.refresh_windows();
                return;
            }
            if let Some(form) = &mut self.http_form {
                form.invalid_address = false;
            }
            let invalid = name_value
                .as_deref()
                .is_some_and(|r| normalize_provider_name(r).is_err())
                .then_some(Key::SettingsProvidersSetupNameInvalid)
                .or_else(|| {
                    validate_model_name(&model)
                        .is_err()
                        .then_some(Key::SettingsProvidersSetupModelInvalid)
                });
            if let Some(err_key) = invalid {
                if adding {
                    if let Some(form) = &mut self.http_form {
                        form.error = Some(ProviderText::Label(err_key));
                    }
                } else {
                    self.tell(id, ProviderControl::Key, Err(ProviderText::Label(err_key)));
                }
                cx.refresh_windows();
                return;
            }
        }
        // The key goes to `providers set-key` on stdin, never into argv.
        let key = key_input.read(cx).value().trim().as_bytes().to_vec();
        let key = (!key.is_empty()).then_some(key);
        if self.is_saving_model_for(&id)
            || self.is_configuring(&id)
            || self.state.read(cx).is_provider_writing(&id)
        {
            return;
        }
        let primary_cmd = if adding {
            if let Some((_, _, add_warning)) = &pre_created {
                if key.is_none() {
                    let saved_key = if *add_warning {
                        Key::SettingsProvidersAddSavedWarning
                    } else {
                        Key::SettingsProvidersAddSaved
                    };
                    self.reset_drafts(cx);
                    window.close_dialog(cx);
                    self.tell(
                        String::new(),
                        ProviderControl::Key,
                        Ok(ProviderText::Label(saved_key)),
                    );
                    cx.notify();
                    return;
                }
                None
            } else {
                Some(add_provider_command(
                    name_value.as_deref().filter(|s| !s.is_empty()),
                    &address,
                    &model,
                ))
            }
        } else {
            let (live_address, live_model) = {
                let live = self.state.read(cx).config().provider(&id);
                let live_address = live
                    .and_then(|p| p.base_url.as_deref())
                    .filter(|a| validate_provider_address(a).is_ok())
                    .map(|a| a.trim().to_owned());
                let live_model = live
                    .and_then(|p| p.model.as_deref())
                    .filter(|m| validate_model_name(m).is_ok())
                    .map(|m| m.trim().to_owned());
                (live_address, live_model)
            };
            if !address_changed
                && let Some(updated_address) = live_address
                    .as_ref()
                    .filter(|l| l.as_str() != address.as_str())
            {
                let updated_address = updated_address.clone();
                let updated_model = (!model_changed)
                    .then(|| live_model.clone())
                    .flatten()
                    .filter(|l| l.as_str() != model.as_str());
                if let Some(form) = &mut self.http_form {
                    form.address
                        .update(cx, |i, cx| i.set_value(updated_address.clone(), window, cx));
                    form.baseline_address = updated_address;
                    form.invalid_address = false;
                    if let Some(updated_model) = updated_model {
                        form.model
                            .update(cx, |i, cx| i.set_value(updated_model.clone(), window, cx));
                        form.baseline_model = updated_model;
                    }
                }
                self.tell(
                    id,
                    ProviderControl::Key,
                    Err(ProviderText::Label(
                        Key::SettingsProvidersSetupAddressChanged,
                    )),
                );
                cx.refresh_windows();
                return;
            }
            let effective_model = if model_changed {
                model
            } else {
                live_model.clone().unwrap_or(model)
            };
            let need_configure = live_address.as_deref() != Some(address.as_str())
                || live_model.as_deref() != Some(effective_model.as_str());
            if !need_configure && key.is_none() {
                self.reset_drafts(cx);
                window.close_dialog(cx);
                cx.notify();
                return;
            }
            if !self
                .state
                .update(cx, |s, cx| s.try_begin_provider_write(&id, cx))
            {
                return;
            }
            need_configure.then(|| configure_provider_command(&id, &address, &effective_model))
        };
        self.configuring.insert(id.clone());
        let window_handle = window.window_handle();
        if adding {
            if let Some(form) = &mut self.http_form {
                form.error = None;
            }
            cx.refresh_windows();
        } else {
            self.reset_drafts(cx);
            window.close_dialog(cx);
            self.results.remove(&(id.clone(), ProviderControl::Key));
        }
        let expected_origin = pre_created
            .as_ref()
            .map(|(_, o, _)| o.clone())
            .unwrap_or_else(|| normalized_origin(&address).ok());
        let state = self.state.clone();
        let cli = state.read(cx).cli().clone();
        let primary_task =
            primary_cmd.map(|cmd| state.read(cx).run_cli(cmd, ChildKind::Command, cx));
        cx.spawn(async move |this, cx| {
            let mut result = match primary_task {
                Some(task) => task.await,
                None => Ok(serde_json::Value::Null),
            };
            let add_warning = adding
                && (pre_created.as_ref().is_some_and(|(_, _, w)| *w)
                    || result
                        .as_ref()
                        .ok()
                        .is_some_and(|v| v["warning"].as_str().is_some_and(|w| !w.is_empty())));
            let created_id = if adding {
                if let Some((cid, _, _)) = &pre_created {
                    Some(cid.clone())
                } else if result.is_ok() {
                    let parsed = result
                        .as_ref()
                        .ok()
                        .and_then(|v| v["id"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if parsed.is_none() {
                        result = Err(crate::jobs::CliError::new(
                            "invalid_reply",
                            "missing provider id",
                        ));
                    }
                    parsed
                } else {
                    None
                }
            } else {
                None
            };
            let target = created_id.clone().unwrap_or_else(|| id.clone());
            // If the user dismissed the Add dialog while `providers add` was in
            // flight, skip `set-key` and drop the key immediately while still
            // reconciling the newly created server row.
            let allow_set_key = !adding
                || this
                    .read_with(cx, |this, _| {
                        this.http_form
                            .as_ref()
                            .is_some_and(|f| f.generation == form_gen)
                    })
                    .unwrap_or(false);
            let mut key_changed = false;
            if let Some(key) = key
                && allow_set_key
                && result.is_ok()
                && !target.is_empty()
            {
                key_changed = true;
                let args = provider_args(VERB_SET_KEY, &target, expected_origin.as_deref(), None);
                result = cli
                    .run_with_stdin(args, ChildKind::Command, key, cx.background_executor())
                    .await;
            }
            let rev_before = cx.update(|cx| state.read(cx).provider_key_revision());
            let persisted = !adding || result.is_ok() || created_id.is_some();
            if persisted {
                cx.update(|cx| reload_config(&state, cx)).await;
            }
            let key_invalidated = key_changed && result.is_ok() && !target.is_empty();
            cx.update(|cx| {
                state.update(cx, |s, cx| {
                    if key_invalidated {
                        let bump = s.provider_key_revision() == rev_before;
                        s.invalidate_model_lists_for_provider_if(&target, bump, cx);
                    }
                    if !adding {
                        s.end_provider_write(&id, cx);
                    }
                });
            });
            let _ = this.update(cx, |this, cx| {
                this.configuring.remove(&id);
                if key_invalidated {
                    this.prune_stale_model_state(cx);
                }
                if adding {
                    let same_dialog = this
                        .http_form
                        .as_ref()
                        .is_some_and(|f| f.generation == form_gen);
                    match result {
                        Ok(_) => {
                            if same_dialog {
                                this.reset_drafts(cx);
                                let _ = window_handle
                                    .update(cx, |_, window, cx| window.close_dialog(cx));
                            }
                            let saved_key = if add_warning {
                                Key::SettingsProvidersAddSavedWarning
                            } else {
                                Key::SettingsProvidersAddSaved
                            };
                            this.tell(
                                String::new(),
                                ProviderControl::Key,
                                Ok(ProviderText::Label(saved_key)),
                            );
                        }
                        Err(e) => {
                            if created_id.is_some() && add_warning {
                                this.tell(
                                    String::new(),
                                    ProviderControl::Key,
                                    Ok(ProviderText::Label(Key::SettingsProvidersAddSavedWarning)),
                                );
                            }
                            let err_k = if created_id.is_some() {
                                Key::SettingsProvidersSetupSaveFailed
                            } else {
                                Key::SettingsProvidersAddFailed
                            };
                            let err_text = ProviderText::Failed(err_k, ProviderCause::command(e));
                            if same_dialog {
                                if let Some(form) = &mut this.http_form {
                                    if let Some(cid) = created_id.clone() {
                                        form.created = Some((cid, expected_origin, add_warning));
                                    }
                                    form.error = Some(err_text);
                                }
                                cx.refresh_windows();
                            } else {
                                let tell_id = created_id.clone().unwrap_or_default();
                                this.tell(tell_id, ProviderControl::Key, Err(err_text));
                            }
                        }
                    }
                } else {
                    this.tell(
                        id,
                        ProviderControl::Key,
                        result
                            .map(|_| ProviderText::Label(Key::SettingsProvidersSetupSaved))
                            .map_err(|e| {
                                ProviderText::Failed(
                                    Key::SettingsProvidersSetupSaveFailed,
                                    ProviderCause::command(e),
                                )
                            }),
                    );
                }
                let current_rev = this.state.read(cx).provider_key_revision();
                let already_reloaded =
                    current_rev > rev_before && this.last_reloaded_key_revision == current_rev;
                if persisted && !already_reloaded {
                    this.reload(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Lists the providers again (detection, consent and key state). A hidden
    /// view starts nothing: the page that shows it lists them when it is entered.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if self.hidden {
            return;
        }
        let start_key_revision = self.state.read(cx).provider_key_revision();
        self.last_reloaded_key_revision = start_key_revision;
        self.generation += 1;
        let generation = self.generation;
        if self.error.take().is_some() {
            self.loaded = false;
            cx.notify();
        }
        let task = self
            .state
            .read(cx)
            .run_cli(list_providers_command(), ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loaded = true;
                match result {
                    Ok(v) => {
                        this.rows = parse_providers(&v);
                        this.error = None;
                    }
                    Err(e) => this.error = Some(ProviderCause::command(e)),
                }
                this.reconcile_other_draft(cx);
                this.ensure_default_models_loaded(cx);
                this.last_state_snapshot = this.state_snapshot(cx);
                if this.state.read(cx).provider_key_revision() != start_key_revision {
                    this.reload(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Drops the API-key draft and the open consent question (leaving the
    /// page or closing the assistant); nothing typed or pending survives it.
    pub fn reset_drafts(&mut self, cx: &mut Context<Self>) {
        self.http_form = None;
        self.consent_for = None;
        self.other_model = None;
        self.prefer_notice = None;
        cx.notify();
    }

    /// Asks for consent to what `row` shows (or why it cannot be enabled);
    /// nothing is enabled until [`Self::accept_consent`].
    fn ask_consent(&mut self, row: &ProviderRow, cx: &mut Context<Self>) {
        // A new action on the consent control: its last outcome goes, so
        // the dialog never sits above an older line with its own words.
        (self.results).remove(&(row.id.clone(), ProviderControl::Consent));
        self.consent_origin = effective_origin(row, self.state.read(cx).config());
        self.consent_text = row.consent_text.clone();
        self.consent_for = Some(row.id.clone());
        cx.notify();
    }

    #[cfg(test)]
    pub fn request_consent(&mut self, id: String, cx: &mut Context<Self>) {
        let row = self.rows.iter().find(|row| row.id == id).unwrap().clone();
        self.ask_consent(&row, cx);
    }

    pub fn decline_consent(&mut self, cx: &mut Context<Self>) {
        self.consent_for = None;
        cx.notify();
    }

    /// The human's "I agree" on the consent text open for `id`: runs
    /// `providers enable <id> --accept`. Refused unless that text is open
    /// and came from the registry.
    pub fn accept_consent(&mut self, id: String, cx: &mut Context<Self>) {
        if self.consent_for.as_deref() != Some(id.as_str()) {
            return;
        }
        self.consent_for = None;
        let Some(consent) = self.consent_text.take() else {
            self.tell(
                id,
                ProviderControl::Consent,
                Err(ProviderText::Label(Key::SettingsProvidersConsentMissing)),
            );
            cx.notify();
            return;
        };
        let origin = self.consent_origin.take();
        if origin.is_none() && self.rows.iter().any(|row| row.id == id && row.http) {
            self.tell(
                id,
                ProviderControl::Consent,
                Err(ProviderText::Label(
                    Key::SettingsProvidersSetupConfigureFirst,
                )),
            );
            cx.notify();
            return;
        }
        let command = provider_args(VERB_ENABLE, &id, origin.as_deref(), Some(&consent));
        self.run_command(ProviderOp::Enable, id, command, cx);
    }

    /// `providers disable`, which also withdraws consent (`consented_at`).
    pub fn disable(&mut self, id: String, cx: &mut Context<Self>) {
        self.run(ProviderOp::Disable, id, cx);
    }

    pub fn test(&mut self, id: String, cx: &mut Context<Self>) {
        self.run(ProviderOp::Test, id, cx);
    }

    /// Runs `providers <verb> <id>`. Refused while a conflicting command of
    /// the same provider runs ([`ProviderOp::may_start`]); other providers
    /// stay usable.
    fn run(&mut self, op: ProviderOp, id: String, cx: &mut Context<Self>) {
        let command = provider_args(op.verb(), &id, None, None);
        self.run_command(op, id, command, cx);
    }

    fn run_command(
        &mut self,
        op: ProviderOp,
        id: String,
        command: Vec<OsString>,
        cx: &mut Context<Self>,
    ) {
        if !op.may_start(self.running(&id))
            || self.is_configuring(&id)
            || self.is_saving_model_for(&id)
        {
            return;
        }
        if op.changes() {
            if !self
                .state
                .update(cx, |s, cx| s.try_begin_provider_write(&id, cx))
            {
                return;
            }
        } else if self.state.read(cx).is_provider_writing(&id) {
            return;
        }
        self.consent_for = None;
        // The control's earlier outcome goes: its line shows this command's
        // wait, then its outcome. Other controls keep theirs.
        self.results.remove(&(id.clone(), op.control()));
        self.running.entry(id.clone()).or_default().push(op);
        cx.notify();
        let task = self.state.read(cx).run_cli(command, ChildKind::Command, cx);
        let state = self.state.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let rev_before = cx.update(|cx| state.read(cx).provider_key_revision());
            // The child may have changed `config.toml`: the app takes it in
            // even when this view (or the assistant showing it) is gone.
            cx.update(|cx| reload_config(&state, cx)).await;
            let key_invalidated =
                matches!(op, ProviderOp::DeleteKey | ProviderOp::Remove) && result.is_ok();
            if op.changes() {
                cx.update(|cx| {
                    state.update(cx, |s, cx| {
                        if key_invalidated {
                            let bump = s.provider_key_revision() == rev_before;
                            s.invalidate_model_lists_for_provider_if(&id, bump, cx);
                        }
                        s.end_provider_write(&id, cx);
                    });
                });
            }
            this.update(cx, |this, cx| {
                if let Some(ops) = this.running.get_mut(&id) {
                    if let Some(ix) = ops.iter().position(|o| *o == op) {
                        ops.remove(ix);
                    }
                    if ops.is_empty() {
                        this.running.remove(&id);
                    }
                }
                let name = this
                    .rows
                    .iter()
                    .find(|r| r.id == id)
                    .map_or_else(|| id.clone(), |r| r.name.clone());
                let tested = Tested {
                    id: &id,
                    name: &name,
                };
                let committed = result.is_ok();
                let text = match result {
                    Ok(v) => provider_summary(op, &tested, &v),
                    // A test the CLI refused or that the provider failed:
                    // the CLI exits with an error, never `ok: false`.
                    Err(e) if op == ProviderOp::Test => {
                        Err(tested.rejected(Some(test_failure_cause(e, &id))))
                    }
                    Err(e) => Err(ProviderText::Failed(op.failed(), ProviderCause::command(e))),
                };
                if op == ProviderOp::Disable && text.is_ok() {
                    // The Test button goes with the provider: so does its
                    // last outcome.
                    this.results.remove(&(id.clone(), ProviderControl::Test));
                }
                if key_invalidated {
                    this.prune_stale_model_state(cx);
                }
                if op == ProviderOp::Remove && committed {
                    this.rows.retain(|r| r.id != id);
                    this.results.retain(|(row_id, _), _| row_id != &id);
                    this.enable_focus.remove(&id);
                    this.setup_focus.remove(&id);
                    this.remove_focus.retain(|(row_id, _), _| row_id != &id);
                    this.tell(String::new(), ProviderControl::Key, text);
                } else {
                    this.tell(id, op.control(), text);
                }
                let current_rev = this.state.read(cx).provider_key_revision();
                let already_reloaded =
                    current_rev > rev_before && this.last_reloaded_key_revision == current_rev;
                if !already_reloaded {
                    this.reload(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Deletes the stored key for `id`.
    pub fn remove_api_key(&mut self, id: String, cx: &mut Context<Self>) {
        if !ProviderOp::DeleteKey.may_start(self.running(&id))
            || self.is_configuring(&id)
            || self.is_saving_model_for(&id)
            || self.state.read(cx).is_provider_writing(&id)
        {
            return;
        }
        self.run(ProviderOp::DeleteKey, id, cx);
    }

    /// The rows to show: the scope's listed providers, then (all purposes
    /// only) configured providers the list does not have.
    fn visible_rows(&self, config: &Config) -> Vec<ProviderRow> {
        let mut rows: Vec<ProviderRow> = self.rows().cloned().collect();
        if self.scope == ProviderScope::All {
            for (id, pc) in &config.providers {
                if pc.custom {
                    // Wait for `providers list` so newly added custom servers never flash
                    // as unknown non-HTTP rows without consent text.
                    continue;
                }
                if !self.rows.iter().any(|r| &r.id == id) {
                    rows.push(ProviderRow {
                        id: id.clone(),
                        name: pc
                            .name
                            .as_deref()
                            .and_then(|s| normalize_provider_name(s).ok().flatten())
                            .map_or_else(|| id.clone(), str::to_owned),
                        purpose: None,
                        enabled: pc.enabled,
                        consented: pc.consented_at.is_some(),
                        status: None,
                        vendor: None,
                        consent_text: None,
                        http: false,
                        location: ProviderLocation::Unknown,
                        origin: None,
                        provider_confirmation: None,
                        has_key: None,
                        custom: false,
                    });
                }
            }
        }
        rows
    }

    /// The line of `control` on provider `id`'s row (shown as `name`): a
    /// Pending wait while its command runs, else its last outcome (Done or
    /// Failed), else nothing. Outcomes are words and a role (Status when
    /// done, Alert when failed), not only a colour, and stay until the next
    /// action on the same control; another control's wait or outcome never
    /// replaces them.
    fn control_line(
        &self,
        id: &str,
        name: &str,
        control: ProviderControl,
        cx: &App,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let line = control.line_id(id);
        if let Some(op) = self.running(id).iter().find(|op| op.control() == control) {
            return Some(kit::status_line(
                line,
                StatusKind::Pending,
                op.waiting(i18n::locale(cx), name),
                cx,
            ));
        }
        let result = self.results.get(&(id.to_owned(), control))?;
        let (kind, text) = outcome(provider_outcome(i18n::locale(cx), result));
        Some(kit::status_line(line, kind, text, cx))
    }
}

pub(crate) fn parse_providers(v: &Value) -> Vec<ProviderRow> {
    let rows = v["providers"].as_array().or_else(|| v.as_array());
    rows.map(|rows| {
        rows.iter()
            .filter_map(|r| {
                let id = r["id"].as_str()?.to_owned();
                Some(ProviderRow {
                    name: r["name"]
                        .as_str()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .unwrap_or(&id)
                        .to_owned(),
                    purpose: r["purpose"].as_str().map(str::to_owned),
                    enabled: r["enabled"].as_bool().unwrap_or(false),
                    consented: r["consented"].as_bool().unwrap_or(false)
                        || r["consented_at"].is_string(),
                    status: r["detection"]["status"].as_str().map(str::to_owned),
                    vendor: r["vendor"]
                        .as_str()
                        .filter(|v| !v.trim().is_empty())
                        .map(str::to_owned),
                    consent_text: r["consent_text"]
                        .as_str()
                        .filter(|t| !t.trim().is_empty())
                        .map(str::to_owned),
                    http: r["runtime"].as_str() == Some("openai-compatible-http"),
                    location: match r["location"].as_str() {
                        Some("local") => ProviderLocation::Local,
                        Some("cloud") => ProviderLocation::Cloud,
                        Some("cli") => ProviderLocation::Cli,
                        _ => ProviderLocation::Unknown,
                    },
                    has_key: r["has_key"].as_bool(),
                    custom: r["custom"].as_bool().unwrap_or(false),
                    origin: r["origin"].as_str().map(str::to_owned),
                    provider_confirmation: r["provider_confirmation"].as_str().map(str::to_owned),
                    id,
                })
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Translate only a complete match for the registry's consent text. Unknown
/// clauses, including any from a newer CLI, must reach the user verbatim.
fn consent_words_in(locale: Locale, provider: &ProviderRow, terms: &str) -> String {
    let Some(vendor) = provider.vendor.as_deref() else {
        return terms.to_owned();
    };
    let key = if provider.http {
        Key::SettingsProvidersTermsHttp
    } else {
        Key::SettingsProvidersTermsAgent
    };
    // The HTTP entries describe their destination instead of naming a
    // company. Preserve all proper names and custom registry values.
    let server = Key::SettingsProvidersTermsServer;
    let wording = |lang| {
        let destination = if i18n::t_in(Locale::EnUs, server) == vendor {
            i18n::t_in(lang, server)
        } else {
            vendor
        };
        let mut text = i18n::fmt_in(
            lang,
            key,
            &[("provider", &provider.name), ("destination", destination)],
        );
        if is_llm_provider(provider) {
            text.push(' ');
            text.push_str(i18n::t_in(lang, Key::SettingsProvidersTermsSummaries));
        }
        text
    };
    let expected = wording(Locale::EnUs);
    let Some(rest) = terms.strip_prefix(&expected) else {
        return terms.to_owned();
    };
    if rest.is_empty() {
        return wording(locale);
    }
    let url_key = Key::SettingsProvidersTermsUrl;
    let prefix = i18n::fmt_in(Locale::EnUs, url_key, &[("url", "")]);
    let Some(url) = rest
        .strip_prefix(' ')
        .and_then(|s| s.strip_prefix(&prefix))
        .filter(|url| !url.is_empty() && !url.contains(char::is_whitespace))
    else {
        return terms.to_owned();
    };
    format!(
        "{} {}",
        wording(locale),
        i18n::fmt_in(locale, url_key, &[("url", url)])
    )
}

/// `providers <verb> <id>`; enabling states which text the human accepted.
fn provider_args(
    verb: &str,
    id: &str,
    origin: Option<&str>,
    accepted: Option<&str>,
) -> Vec<OsString> {
    let mut options = Vec::new();
    if let Some(text) = accepted {
        options.extend(["--accept", "--expect-consent", text]);
    }
    if let Some(origin) = origin {
        options.extend(["--expect-origin", origin]);
    }
    provider_command(verb, id, &options)
}

/// Relabel the hint in place, leaving draft text, selection and masking alone.
fn provider_placeholder(
    key: Key,
    window: &mut Window,
    cx: &mut Context<InputState>,
) -> &'static str {
    cx.observe_global_in::<i18n::ActiveLocale>(window, move |input, window, cx| {
        input.set_placeholder(i18n::t(key, cx), window, cx);
    })
    .detach();
    i18n::t(key, cx)
}

/// A fresh masked field for an API key.
fn masked_key_input(window: &mut Window, cx: &mut App) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(provider_placeholder(
                Key::SettingsProvidersSetupKeyPlaceholder,
                window,
                cx,
            ))
            .masked(true)
    })
}

/// The provider a command ran for: its id and the name it is shown by.
struct Tested<'a> {
    id: &'a str,
    name: &'a str,
}

impl Tested<'_> {
    fn rejected(&self, cause: Option<ProviderCause>) -> ProviderText {
        ProviderText::Rejected {
            id: self.id.to_owned(),
            name: self.name.to_owned(),
            cause,
        }
    }

    /// A failed provider test, with a privacy-safe cause.
    fn failure(&self, locale: Locale, cause: &str) -> String {
        let cause = cause.trim();
        let keep_case = first_word(cause) == self.id;
        match sentence(cause, keep_case) {
            Some(cause) => i18n::fmt_in(
                locale,
                Key::SettingsProvidersCannotUseCause,
                &[("provider", self.name), ("cause", &cause)],
            ),
            None => i18n::fmt_in(
                locale,
                Key::SettingsProvidersCannotUse,
                &[("provider", self.name)],
            ),
        }
    }
}

/// Inference errors may contain arbitrary text from a service. Translate
/// the recognized verdict, otherwise give a fixed, path-free explanation.
fn test_failure_cause(e: CliError, id: &str) -> ProviderCause {
    if e.code != INFERENCE_ERROR {
        return ProviderCause::command(e);
    }
    ProviderCause::Label(
        inference_detail(&e, id)
            .map(test_verdict)
            .unwrap_or(Key::SettingsProvidersTestUnusable),
    )
}

/// Only fixed command outcomes belong in a provider row. A refusal or
/// service reply can include the server address, a key or private paths.
#[derive(Clone, Debug)]
enum ProviderCause {
    Label(Key),
    Command(CliError),
}

impl ProviderCause {
    fn command(error: CliError) -> Self {
        // raw-text-allowed: compare fixed CLI refusals and discard the diagnostic.
        let message = error.message.as_str();
        if error.code == "internal" && !message.trim().is_empty() {
            return Self::Label(Key::FeedbackCauseInternal);
        }
        if error.from_cli
            && matches!(error.code.as_str(), "invalid_input" | "consent_required")
            && let Some(key) = crate::jobs::known_refusal(message)
        {
            return Self::Label(key);
        }
        if error.from_cli && error.code == "invalid_input" {
            let refusal = message.strip_prefix("invalid input: ").unwrap_or(message);
            for key in [
                Key::SettingsProvidersRemoveKeyFirst,
                Key::SettingsProvidersModelRequired,
                Key::SettingsProvidersServerRequired,
                Key::SettingsProvidersServerChanged,
            ] {
                if refusal == i18n::t_in(Locale::EnUs, key) {
                    return Self::Label(key);
                }
            }
        }
        if error.from_cli && error.code == "consent_required" {
            let refusal = message
                .strip_prefix("consent required: ")
                .unwrap_or(message);
            return Self::Label(match refusal {
                "the provider server changed; review its consent again" => {
                    Key::SettingsProvidersReviewConsent
                }
                "what the provider receives changed; review its consent again" => {
                    Key::FeedbackCauseProviderChanged
                }
                _ => Key::FeedbackCauseConsent,
            });
        }
        // Keep only the code and origin for the shared, localized causes.
        Self::Command(CliError {
            message: String::new(),
            ..error
        })
    }

    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Label(key) => i18n::t_in(locale, *key).to_owned(),
            Self::Command(error) => {
                let text = error.user_text_in(locale);
                if text.is_empty() {
                    i18n::t_in(locale, Key::FeedbackCauseRefusal).to_owned()
                } else {
                    text
                }
            }
        }
    }
}

/// Keep outcomes independent of the language in which a command finished.
/// The provider and model names are literal data.
#[derive(Clone, Debug)]
enum ProviderText {
    Label(Key),
    Provider(Key, String),
    PassedModel(String),
    Failed(Key, ProviderCause),
    Rejected {
        id: String,
        name: String,
        cause: Option<ProviderCause>,
    },
}

impl ProviderText {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Label(key) => i18n::t_in(locale, *key).to_owned(),
            Self::Provider(key, name) => i18n::fmt_in(locale, *key, &[("provider", name)]),
            Self::PassedModel(model) => i18n::fmt_in(
                locale,
                Key::SettingsProvidersTestPassedModel,
                &[("model", model)],
            ),
            Self::Failed(key, cause) => {
                failure_text(i18n::t_in(locale, *key), &cause.text_in(locale), "")
            }
            Self::Rejected { id, name, cause } => Tested { id, name }.failure(
                locale,
                &cause
                    .as_ref()
                    .map(|c| c.text_in(locale))
                    .unwrap_or_default(),
            ),
        }
    }
}

type ProviderResult = Result<ProviderText, ProviderText>;

fn provider_outcome(locale: Locale, result: &ProviderResult) -> Result<String, String> {
    result
        .as_ref()
        .map(|text| text.text_in(locale))
        .map_err(|text| text.text_in(locale))
}

/// The outcome of `providers <verb>` for the provider `tested`. A passed
/// test names a model only when the reply does: `providers test` gives the
/// one the provider reported, else the one it was told to use, and none
/// when it ran its own default (an agent CLI whose help lacks the model
/// flag is never given the configured model). The configured model is
/// never assumed. A test that answers `ok: false` is a failure (SET-63):
/// its row shows a Failed line, announced as an alert, never a status like
/// a pass.
fn provider_summary(op: ProviderOp, tested: &Tested<'_>, v: &Value) -> ProviderResult {
    let key = match op {
        ProviderOp::Enable => Key::SettingsProvidersEnabledOk,
        ProviderOp::Disable => Key::SettingsProvidersDisabledOk,
        ProviderOp::DeleteKey if v["deleted"].as_bool() == Some(false) => {
            Key::SettingsProvidersKeyNoneStored
        }
        ProviderOp::DeleteKey => Key::SettingsProvidersKeyRemovedOk,
        ProviderOp::Remove if v["warning"].as_str().is_some_and(|w| !w.is_empty()) => {
            Key::SettingsProvidersRemovedWarning
        }
        ProviderOp::Remove => Key::SettingsProvidersRemovedOk,
        ProviderOp::Test => match v["ok"].as_bool() {
            Some(true) => {
                if let Some(model) = extract_test_model(v) {
                    return Ok(ProviderText::PassedModel(model));
                }
                Key::SettingsProvidersTestPassed
            }
            Some(false) => {
                let detail = extract_test_failure(v);
                return Err(tested.rejected(
                    (!detail.is_empty()).then(|| ProviderCause::Label(test_verdict(&detail))),
                ));
            }
            None => Key::SettingsProvidersTestFinished,
        },
    };
    Ok(ProviderText::Label(key))
}

/// The first word of `text`, without the punctuation closing it.
fn first_word(text: &str) -> &str {
    text.split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_end_matches([':', ',', ';', '.', '!', '?', '…'])
}

/// `cause` as a sentence: capitalised and closed with a full stop; `None`
/// when there is nothing to say.
fn cause_sentence(cause: &str) -> Option<String> {
    sentence(cause, false)
}

/// `text` closed with a full stop, its first letter capitalised unless
/// `keep_case` or it starts with an identifier (a word with a digit or a
/// sign such as `-`, `_`, `/` or `.`), whose case is part of it; `None` when
/// there is nothing to say.
fn sentence(text: &str, keep_case: bool) -> Option<String> {
    let text = text.trim();
    let mut chars = text.chars();
    let first = chars.next()?;
    let identifier = first_word(text)
        .chars()
        .any(|c| !c.is_alphabetic() && !matches!(c, '\'' | '’'));
    let mut sentence: String = if keep_case || identifier {
        text.to_owned()
    } else {
        first.to_uppercase().chain(chars).collect()
    };
    if !sentence.ends_with(['.', '!', '?', '…']) {
        sentence.push('.');
    }
    Some(sentence)
}

/// The Failed line when the provider list can't be read (`cause` is
/// [`CliError::user_text`]'s words).
///
/// [`CliError::user_text`]: crate::jobs::CliError::user_text
fn list_failure(locale: Locale, scope: ProviderScope, cause: &str) -> String {
    match scope {
        ProviderScope::All => failure_text(
            i18n::t_in(locale, Key::SettingsProvidersDetectFailed),
            &cause_sentence(cause).unwrap_or_default(),
            i18n::t_in(locale, Key::SettingsProvidersDetectPartial),
        ),
        ProviderScope::Llm | ProviderScope::Search => failure_text(
            i18n::t_in(locale, Key::SettingsProvidersListFailed),
            &cause_sentence(cause).unwrap_or_default(),
            "",
        ),
    }
}

impl Render for ProvidersView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config().clone();
        let mut group = kit::stack()
            .items_stretch()
            .min_w_0()
            .w_full()
            .gap(if self.hide_unavailable {
                kit::SPACE_2
            } else {
                kit::SPACE_6
            })
            .id("providers")
            .role(Role::Group)
            .aria_label(i18n::t_in(locale, Key::SettingsProvidersAriaLabel));
        if let Some(cause) = &self.error {
            group = group.child(kit::retry_line(
                "providers-error",
                list_failure(locale, self.scope, &cause.text_in(locale)),
                cx,
                |this, _, cx| this.reload(cx),
            ));
        }
        if !self.loaded && self.error.is_none() {
            if !self.hide_unavailable && self.scope == ProviderScope::All {
                group = group.child(settings_section(
                    "provider-summaries",
                    i18n::t_in(locale, Key::SettingsProvidersSummariesHeading),
                    Some((
                        "settings-providers-note",
                        i18n::t_in(locale, Key::SettingsProvidersNote).into(),
                    )),
                    settings_card(cx).child(settings_card_row(false, cx).child(kit::status_line(
                        "providers-loading",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsProvidersLooking),
                        cx,
                    ))),
                    cx,
                ));
                return group;
            }
            return group.child(kit::status_line(
                "providers-loading",
                StatusKind::Pending,
                i18n::t_in(locale, Key::SettingsProvidersLooking),
                cx,
            ));
        }
        let rows = self.visible_rows(&config);
        let (missing, available): (Vec<_>, Vec<_>) = (rows.iter())
            .filter(|row| !is_search_provider(row))
            .partition(|row| row.not_installed());

        if self.shows_default_card() {
            group = group.child(self.render_default_summary_card(locale, &config, cx));
        }

        if self.scope != ProviderScope::Search {
            if self.hide_unavailable {
                let mut llm =
                    kit::stack()
                        .items_stretch()
                        .w_full()
                        .when(!available.is_empty(), |el| {
                            el.child(settings_row_list(cx).children(
                                available.into_iter().enumerate().map(|(index, provider)| {
                                    settings_list_row(index != 0, cx).child(kit::focus_target(
                                        self.provider_row(provider, &config, cx),
                                    ))
                                }),
                            ))
                        });
                if !missing.is_empty() {
                    let count_str = missing.len().to_string();
                    llm = llm.child(kit::disclosure(
                        "provider-not-installed",
                        i18n::fmt_in(
                            locale,
                            Key::SettingsProvidersNotFoundGroup,
                            &[("count", &count_str)],
                        ),
                        self.show_missing,
                        cx,
                        |this, _, cx| {
                            this.show_missing = !this.show_missing;
                            cx.notify();
                        },
                    ));
                    if self.show_missing {
                        llm = llm
                            .children(missing.into_iter().map(|provider| {
                                muted(
                                    format!("provider-unavailable-{}", provider.id),
                                    provider.name.clone(),
                                    cx,
                                )
                            }))
                            .child(muted(
                                "providers-install-help",
                                i18n::t_in(locale, Key::SettingsProvidersNotInstalledHint),
                                cx,
                            ));
                    }
                }
                group = group.child(llm);
            } else {
                let mut card = settings_card(cx);
                let has_available = !available.is_empty();
                let available_len = available.len();
                let missing_len = missing.len();
                card = card.children(available.into_iter().enumerate().map(|(index, provider)| {
                    settings_card_row(index != 0, cx)
                        .child(kit::focus_target(self.provider_row(provider, &config, cx)))
                }));
                if missing_len > 0 {
                    let count_str = missing_len.to_string();
                    card = card.child(settings_card_row(has_available, cx).child(kit::disclosure(
                        "provider-not-installed",
                        i18n::fmt_in(
                            locale,
                            Key::SettingsProvidersNotInstalledGroup,
                            &[("count", &count_str)],
                        ),
                        self.show_missing,
                        cx,
                        |this, _, cx| {
                            this.show_missing = !this.show_missing;
                            cx.notify();
                        },
                    )));
                    if self.show_missing {
                        card = card.children(missing.into_iter().map(|provider| {
                            settings_card_row(true, cx)
                                .child(kit::focus_target(self.provider_row(provider, &config, cx)))
                        }));
                    }
                } else if available_len == 0 {
                    card = card.child(settings_card_row(false, cx).child(muted(
                        "providers-none",
                        i18n::t_in(locale, Key::SettingsProvidersNone),
                        cx,
                    )));
                }
                let add_focus = self.add_server_focus.clone();
                let adding = self.is_configuring("");
                let add_dialog_open = self
                    .http_form
                    .as_ref()
                    .is_some_and(|f| f.provider.is_empty());
                let add_status = if adding && !add_dialog_open {
                    Some(kit::status_line(
                        "provider-add-status",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsProvidersWaitAdd),
                        cx,
                    ))
                } else if !adding {
                    self.control_line("", "", ProviderControl::Key, cx)
                } else {
                    None
                };
                let add_btn = kit::wrapping_action(
                    Button::new("provider-add-server").small().outline(),
                    i18n::t_in(locale, Key::SettingsProvidersAddServer),
                    kit::CONTROL_SM,
                )
                .self_start()
                .track_focus(&add_focus)
                .disabled(adding)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_http_form(None, add_focus.clone(), window, cx)
                }));
                card = card.child(
                    settings_card_row(true, cx)
                        .gap(kit::SPACE_1)
                        .child(add_btn)
                        .children(add_status),
                );
                group = group.child(settings_section(
                    "provider-summaries",
                    i18n::t_in(locale, Key::SettingsProvidersSummariesHeading),
                    Some((
                        "settings-providers-note",
                        i18n::t_in(locale, Key::SettingsProvidersNote).into(),
                    )),
                    card,
                    cx,
                ));
            }
        }
        if matches!(self.scope, ProviderScope::All | ProviderScope::Search) {
            let search_rows: Vec<_> = rows.iter().filter(|row| is_search_provider(row)).collect();
            if self.scope == ProviderScope::Search || !search_rows.is_empty() {
                let mut card = settings_card(cx);
                if search_rows.is_empty() {
                    card = card.child(settings_card_row(false, cx).child(muted(
                        "providers-none",
                        i18n::t_in(locale, Key::SettingsProvidersNone),
                        cx,
                    )));
                } else {
                    card = card.children(search_rows.into_iter().enumerate().map(
                        |(index, provider)| {
                            settings_card_row(index != 0, cx)
                                .child(kit::focus_target(self.provider_row(provider, &config, cx)))
                        },
                    ));
                }
                group = group.child(settings_section(
                    "provider-search",
                    i18n::t_in(locale, Key::SettingsProvidersSearchHeading),
                    Some((
                        "provider-search-help",
                        i18n::t_in(locale, Key::SettingsProvidersSearchHelp).into(),
                    )),
                    card,
                    cx,
                ));
            }
        }
        if self.hide_unavailable && rows.is_empty() {
            group = group.child(muted(
                "providers-none",
                i18n::t_in(locale, Key::SettingsProvidersNone),
                cx,
            ));
        }
        group
    }
}

impl ProvidersView {
    fn render_default_summary_card(
        &self,
        locale: Locale,
        config: &Config,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (enabled, active, none_selected) = self.default_summary_selection(config);
        let vertical = matches!(
            config.appearance.reading_size,
            broscribe_core::config::ReadingSize::Larger
                | broscribe_core::config::ReadingSize::Largest
        );

        let card = if enabled.is_empty() {
            settings_card(cx).child(settings_card_row(false, cx).child(muted(
                "provider-default-empty",
                i18n::t_in(locale, Key::SettingsProvidersDefaultEmpty),
                cx,
            )))
        } else {
            let provider_options: Vec<OptionItem> = enabled
                .iter()
                .map(|r| OptionItem::new(&r.id, r.name.clone()).detail(effective_origin(r, config)))
                .collect();
            let selected_provider = active.map_or("", |r| r.id.as_str()).to_owned();
            let any_configuring = enabled.iter().any(|r| self.is_configuring(&r.id));
            let any_provider_busy = enabled
                .iter()
                .any(|r| self.is_provider_busy_for_model(&r.id, cx));
            let model_saving = self.model_saving.is_some();
            let active_id = active.map(|r| r.id.clone());

            let provider_row = settings_card_row(false, cx)
                .gap(kit::SPACE_1)
                .child(kit::field_row(
                    "provider-default-provider-label",
                    i18n::t_in(locale, Key::SettingsProvidersDefaultProviderLabel),
                    None,
                    vertical,
                    |label| {
                        div().min_w_0().w(gpui::rems(16.)).max_w_full().child(
                            Picker::new(
                                "provider-default-provider",
                                label,
                                provider_options,
                                selected_provider,
                                cx,
                                |this, id, _, cx| this.prefer(id.to_owned(), cx),
                            )
                            .searchable(false)
                            .placeholder(i18n::t_in(
                                locale,
                                Key::SettingsProvidersDefaultNoneSelected,
                            ))
                            .disabled(any_configuring || model_saving || any_provider_busy),
                        )
                    },
                    cx,
                ))
                .when(any_configuring, |el| {
                    el.child(kit::status_line(
                        "provider-default-saving",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsProvidersSaving),
                        cx,
                    ))
                })
                .when(!any_configuring, |el| {
                    el.when_some(self.prefer_notice.as_ref(), |el, (_, outcome_result)| {
                        let (kind, msg) = outcome(provider_outcome(locale, outcome_result));
                        el.child(kit::status_line(
                            "provider-default-prefer-result",
                            kind,
                            msg,
                            cx,
                        ))
                    })
                })
                .when(none_selected, |el| {
                    el.child(kit::status_line(
                        "provider-default-none-hint",
                        StatusKind::Attention,
                        i18n::t_in(locale, Key::SettingsProvidersDefaultNoneHint),
                        cx,
                    ))
                });

            let model_row = if let Some(provider) = active {
                let key = model_cache_key(&provider.id, config);
                let (revision, cache_revision, list) = {
                    let state = self.state.read(cx);
                    (
                        state.model_list_revision(&provider.id),
                        state.model_list_cache_revision(&provider.id),
                        state.model_list(&key).cloned(),
                    )
                };
                let configured = configured_model(config, &provider.id).map(str::to_owned);
                let loading_models = self.models_loading_for.as_ref()
                    == Some(&(key.clone(), revision, cache_revision));
                let models_err = self
                    .models_error
                    .as_ref()
                    .filter(|(k, r, cr, _)| k == &key && *r == revision && *cr == cache_revision)
                    .map(|(_, _, _, e)| e.text_in(locale));
                let other_open = self
                    .other_model
                    .as_ref()
                    .is_some_and(|d| d.provider == provider.id);

                let mut model_options = Vec::new();
                if !provider.http {
                    model_options.push(OptionItem::new(
                        MODEL_CHOICE_DEFAULT,
                        i18n::t_in(locale, Key::SettingsProvidersModelDefaultOption),
                    ));
                }
                if let Some(m) = configured.as_deref()
                    && !list
                        .as_ref()
                        .is_some_and(|l| l.models.iter().any(|item| item.id == m))
                {
                    model_options.push(OptionItem::new(
                        m,
                        i18n::fmt_in(
                            locale,
                            Key::SettingsProvidersModelConfiguredOption,
                            &[("model", m)],
                        ),
                    ));
                }
                if let Some(l) = &list {
                    for item in &l.models {
                        let label = item.name.clone().unwrap_or_else(|| item.id.clone());
                        let detail = item
                            .name
                            .as_ref()
                            .filter(|n| *n != &item.id)
                            .map(|_| item.id.clone());
                        model_options.push(OptionItem::new(&item.id, label).detail(detail));
                    }
                }
                model_options.push(OptionItem::new(
                    MODEL_CHOICE_OTHER,
                    i18n::t_in(locale, Key::SettingsProvidersModelOtherOption),
                ));

                let selected_model = if other_open {
                    MODEL_CHOICE_OTHER.to_owned()
                } else if let Some(m) = configured.clone() {
                    m
                } else if !provider.http {
                    MODEL_CHOICE_DEFAULT.to_owned()
                } else {
                    String::new()
                };

                let select_provider = provider.id.clone();
                let active_provider_busy = self.is_provider_busy_for_model(&provider.id, cx);
                let mut row_el =
                    settings_card_row(true, cx)
                        .gap(kit::SPACE_1)
                        .child(kit::field_row(
                            "provider-default-model-label",
                            i18n::t_in(locale, Key::SettingsProvidersDefaultModelLabel),
                            None,
                            vertical,
                            |label| {
                                row()
                                    .min_w_0()
                                    .w(gpui::rems(18.))
                                    .max_w_full()
                                    .gap(kit::SPACE_1)
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Picker::new(
                                                "provider-default-model",
                                                label,
                                                model_options,
                                                selected_model,
                                                cx,
                                                move |this, value, window, cx| {
                                                    this.select_default_model(
                                                        &select_provider,
                                                        value,
                                                        window,
                                                        cx,
                                                    )
                                                },
                                            )
                                            .track_control_focus(
                                                self.default_model_picker_focus.clone(),
                                            )
                                            .disabled(
                                                any_configuring
                                                    || model_saving
                                                    || active_provider_busy,
                                            ),
                                        ),
                                    )
                                    .child(
                                        Button::new("provider-default-models-refresh")
                                            .icon(IconName::RotateCcw)
                                            .small()
                                            .ghost()
                                            .disabled(
                                                loading_models
                                                    || model_saving
                                                    || active_provider_busy,
                                            )
                                            .accessibility_label(i18n::t_in(
                                                locale,
                                                Key::SettingsProvidersRefreshModels,
                                            ))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_default_models(cx)
                                            })),
                                    )
                            },
                            cx,
                        ));

                if let Some(draft) = &self.other_model
                    && draft.provider == provider.id
                {
                    let saving = draft.saving;
                    let input = draft.input.clone();
                    let error = draft.error.as_ref().map(|message| message.text_in(locale));
                    let use_btn = Button::new("provider-default-other-use")
                        .small()
                        .outline()
                        .disabled(saving || model_saving || active_provider_busy)
                        .label(i18n::t_in(locale, Key::SettingsProvidersModelUseAction))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.submit_other_model(window, cx)),
                        );
                    let cancel_btn = Button::new("provider-default-other-cancel")
                        .small()
                        .ghost()
                        .disabled(saving)
                        .label(i18n::t_in(locale, Key::CommonCancel))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_other_model(window, cx)),
                        );
                    row_el = row_el.child(
                        div()
                            .id("provider-default-other-form")
                            .pt(kit::SPACE_1)
                            .on_key_down(cx.listener(
                                |this, event: &gpui::KeyDownEvent, window, cx| {
                                    if is_escape_key(event) {
                                        this.close_other_model(window, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(kit::field(
                                "provider-default-other-label",
                                i18n::t_in(locale, Key::SettingsProvidersModelNameLabel),
                                None,
                                move |label| {
                                    row()
                                        .gap(kit::SPACE_1)
                                        .flex_wrap()
                                        .child(div().flex_1().min_w(gpui::rems(12.)).child(
                                            Input::new(&input).aria_label(label).disabled(saving),
                                        ))
                                        .child(use_btn)
                                        .child(cancel_btn)
                                },
                                cx,
                            ))
                            .when_some(error, |el, err| {
                                el.child(kit::status_line(
                                    "provider-default-other-error",
                                    StatusKind::Failed,
                                    err,
                                    cx,
                                ))
                            }),
                    );
                }

                if loading_models {
                    row_el = row_el.child(kit::status_line(
                        "provider-default-models-status",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsProvidersListingModels),
                        cx,
                    ));
                } else if let Some(err) = models_err {
                    row_el = row_el.child(kit::retry_line(
                        "provider-default-models-error",
                        i18n::fmt_in(
                            locale,
                            Key::SettingsProvidersModelsError,
                            &[("provider", &provider.name), ("error", &err)],
                        ),
                        cx,
                        |this, _, cx| this.refresh_default_models(cx),
                    ));
                } else if let Some(l) = &list {
                    if let Some(model) = resolved_last_run_model(config, provider, l) {
                        row_el = row_el.child(muted(
                            "provider-default-last-run",
                            i18n::fmt_in(
                                locale,
                                Key::SettingsProvidersLastRunModel,
                                &[("model", model)],
                            ),
                            cx,
                        ));
                    }
                    if l.source == MODEL_SOURCE_NONE {
                        row_el = row_el.child(muted(
                            "provider-default-models-source-note",
                            i18n::t_in(locale, Key::SettingsProvidersModelsHintNone),
                            cx,
                        ));
                    }
                }

                if model_saving {
                    row_el = row_el.child(kit::status_line(
                        "provider-default-model-saving",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsProvidersSaving),
                        cx,
                    ));
                } else if let Some((_, outcome_result)) = self
                    .model_notice
                    .as_ref()
                    .filter(|(id, _)| active_id.as_deref() == Some(id.as_str()))
                {
                    let (kind, msg) = outcome(provider_outcome(locale, outcome_result));
                    row_el = row_el.child(kit::status_line(
                        "provider-default-model-result",
                        kind,
                        msg,
                        cx,
                    ));
                }

                row_el
            } else {
                settings_card_row(true, cx).child(kit::field_row(
                    "provider-default-model-label",
                    i18n::t_in(locale, Key::SettingsProvidersDefaultModelLabel),
                    None,
                    vertical,
                    |label| {
                        row()
                            .min_w_0()
                            .w(gpui::rems(18.))
                            .max_w_full()
                            .gap(kit::SPACE_1)
                            .child(
                                div().flex_1().min_w_0().child(
                                    Picker::new(
                                        "provider-default-model",
                                        label,
                                        Vec::new(),
                                        "",
                                        cx,
                                        |_, _, _, _| {},
                                    )
                                    .disabled(true),
                                ),
                            )
                            .child(
                                Button::new("provider-default-models-refresh")
                                    .icon(IconName::RotateCcw)
                                    .small()
                                    .ghost()
                                    .disabled(true)
                                    .accessibility_label(i18n::t_in(
                                        locale,
                                        Key::SettingsProvidersRefreshModels,
                                    )),
                            )
                    },
                    cx,
                ))
            };

            settings_card(cx).child(provider_row).child(model_row)
        };

        settings_section(
            "provider-default-heading",
            i18n::t_in(locale, Key::SettingsProvidersDefaultHeading),
            None,
            card,
            cx,
        )
    }

    fn provider_row(
        &mut self,
        provider: &ProviderRow,
        config: &Config,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let locale = i18n::locale(cx);
        let id = provider.id.as_str();
        let pc = config.provider(id);
        let on = pc.map_or(provider.enabled && provider.consented, |p| p.is_consented());
        let missing = provider.not_installed();
        let needs_setup = provider.http && !http_configured(pc);
        let running = self.running(id);
        let configuring = self.is_configuring(id);
        let writing = self.state.read(cx).is_provider_writing(id);
        let changing = writing
            || configuring
            || self.is_saving_model_for(id)
            || !ProviderOp::Disable.may_start(running);
        let (state_tone, state_text): (BadgeTone, &'static str) = match (
            on,
            missing,
            needs_setup,
            self.hide_unavailable && provider.has_key == Some(true),
        ) {
            (true, true, _, _) => (
                BadgeTone::Attention,
                i18n::t_in(locale, Key::SettingsProvidersBadgeOnNotInstalled),
            ),
            (true, false, _, true) => (
                BadgeTone::Named,
                i18n::t_in(locale, Key::SettingsProvidersBadgeOnKeyStored),
            ),
            (true, false, _, false) => (
                BadgeTone::Named,
                i18n::t_in(locale, Key::SettingsProvidersBadgeOn),
            ),
            (false, true, _, _) => (
                BadgeTone::Quiet,
                i18n::t_in(locale, Key::SettingsProvidersBadgeOffNotInstalled),
            ),
            (false, false, true, _) if !self.hide_unavailable => (
                BadgeTone::Attention,
                i18n::t_in(locale, Key::SettingsProvidersBadgeNeedsSetup),
            ),
            (false, false, _, _) => (
                BadgeTone::Quiet,
                i18n::t_in(locale, Key::SettingsProvidersBadgeOff),
            ),
        };
        let mut actions = div()
            .flex()
            .items_center()
            .gap(kit::SPACE_1)
            .flex_wrap()
            .flex_none()
            .max_w_full()
            .justify_end();
        if on {
            let id = id.to_owned();
            let test_id = id.clone();
            actions = actions
                .child(
                    Button::new(format!("provider-disable-{id}"))
                        .small()
                        .ghost()
                        .label(i18n::t_in(locale, Key::SettingsProvidersTurnOff))
                        .disabled(changing)
                        .on_click(cx.listener(move |this, _, _, cx| this.disable(id.clone(), cx))),
                )
                .child(
                    Button::new(format!("provider-test-{test_id}"))
                        .small()
                        .outline()
                        .label(i18n::t_in(locale, Key::SettingsProvidersTest))
                        .disabled(needs_setup || changing || !ProviderOp::Test.may_start(running))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.test(test_id.clone(), cx)),
                        ),
                );
        } else {
            let opener = self
                .enable_focus
                .entry(id.to_owned())
                .or_insert_with(|| cx.focus_handle())
                .clone();
            let terms_provider = provider.clone();
            actions = actions.child(
                Button::new(format!("provider-enable-{id}"))
                    .small()
                    .outline()
                    .label(i18n::t_in(locale, Key::SettingsProvidersTurnOn))
                    .track_focus(&opener)
                    .disabled(changing || needs_setup || missing)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_terms(&terms_provider, opener.clone(), window, cx)
                    })),
            );
        }
        if provider.http {
            let setup = provider.clone();
            let opener = self
                .setup_focus
                .entry(id.to_owned())
                .or_insert_with(|| cx.focus_handle())
                .clone();
            actions = actions.child(
                Button::new(format!("provider-key-{id}"))
                    .small()
                    .ghost()
                    .label(i18n::t_in(locale, Key::SettingsProvidersSetUp))
                    .track_focus(&opener)
                    .disabled(changing)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_http_form(Some(&setup), opener.clone(), window, cx)
                    })),
            );
        }
        for (show, rm, prefix, label_k) in [
            (
                provider.http && provider.has_key == Some(true),
                false,
                "provider-key-delete",
                Key::SettingsProvidersRemoveKey,
            ),
            (
                provider.custom && !self.hide_unavailable,
                true,
                "provider-remove",
                Key::SettingsProvidersRemove,
            ),
        ] {
            if !show {
                continue;
            }
            let target = provider.clone();
            let focus = self
                .remove_focus
                .entry((id.to_owned(), rm))
                .or_insert_with(|| cx.focus_handle())
                .clone();
            actions = actions.child(
                Button::new(format!("{prefix}-{id}"))
                    .label(i18n::t_in(locale, label_k))
                    .small()
                    .ghost()
                    .track_focus(&focus)
                    .disabled(changing)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_provider_action(&target, rm, focus.clone(), window, cx)
                    })),
            );
        }
        let show_key_pill =
            provider.http && !(self.hide_unavailable && on && provider.has_key == Some(true));
        let (key_tone, key_text) = match provider.has_key {
            Some(true) => (
                BadgeTone::Quiet,
                i18n::t_in(locale, Key::SettingsProvidersKeyStored),
            ),
            Some(false) => (
                BadgeTone::Attention,
                i18n::t_in(locale, Key::SettingsProvidersKeyMissing),
            ),
            None => (
                BadgeTone::Quiet,
                i18n::t_in(locale, Key::SettingsProvidersKeyUnknown),
            ),
        };
        let line = div()
            .id(format!("provider-row-{id}"))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .w_full()
            .tooltip(kit::title_tooltip(provider.name.clone()))
            .child(
                kit::stack()
                    .items_stretch()
                    .gap(kit::SPACE_HALF)
                    .flex_1()
                    .min_w(gpui::rems(11.))
                    .max_w_full()
                    .child(
                        row()
                            .flex_wrap()
                            .gap(kit::SPACE_1)
                            .child(
                                text_line(
                                    format!("provider-name-{id}"),
                                    Role::Label,
                                    provider.name.clone(),
                                )
                                .min_w_0()
                                .max_w_full()
                                .whitespace_normal()
                                .text_role(TextRole::Label),
                            )
                            .child(if self.hide_unavailable {
                                muted(format!("provider-state-{id}"), state_text, cx)
                            } else {
                                kit::badge(state_tone, state_text, cx)
                                    .id(format!("provider-state-{id}"))
                                    .spoken(Role::Label, state_text)
                            })
                            .when(show_key_pill, |el| {
                                el.child(if self.hide_unavailable {
                                    muted(format!("provider-key-state-{id}"), key_text, cx)
                                } else {
                                    kit::badge(key_tone, key_text, cx)
                                        .id(format!("provider-key-state-{id}"))
                                        .spoken(Role::Label, key_text)
                                })
                            }),
                    )
                    .when_some(
                        (!self.hide_unavailable)
                            .then(|| effective_origin(provider, config))
                            .flatten(),
                        |el, origin| {
                            el.child(
                                muted(format!("provider-origin-{id}"), origin, cx)
                                    .min_w_0()
                                    .max_w_full()
                                    .whitespace_normal(),
                            )
                        },
                    ),
            )
            .child(actions.ml_auto());
        let preferred = id.to_owned();
        kit::stack()
            .items_stretch()
            .min_w_0()
            .w_full()
            .id(format!("provider-settings-{id}"))
            .child(line)
            .when(needs_setup, |el| {
                el.child(kit::status_line(
                    format!("provider-setup-needed-{id}"),
                    StatusKind::Attention,
                    i18n::t_in(locale, Key::SettingsProvidersHttpNeedsServerAndModel),
                    cx,
                ))
            })
            .when(
                on && is_llm_provider(provider)
                    && !config.profile.llm.is_empty()
                    && !config.profile.llm.iter().any(|entry| entry == id),
                |el| {
                    el.child(kit::status_line(
                        format!("provider-preference-{id}"),
                        StatusKind::Attention,
                        i18n::t_in(locale, Key::SettingsProvidersAutoSummaryNotUsed),
                        cx,
                    ))
                    .child(
                        kit::wrapping_action(
                            Button::new(format!("provider-use-for-summaries-{id}"))
                                .ghost()
                                .small(),
                            i18n::t_in(locale, Key::SettingsProvidersUseForAutomatic),
                            kit::CONTROL_SM,
                        )
                        .self_start()
                        .disabled(
                            changing
                                || self.model_saving.is_some()
                                || self.is_provider_busy_for_model(id, cx),
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.prefer(preferred.clone(), cx)),
                        ),
                    )
                },
            )
            .when(configuring, |el| {
                el.child(kit::status_line(
                    format!("provider-saving-{id}"),
                    StatusKind::Pending,
                    i18n::t_in(locale, Key::SettingsProvidersSaving),
                    cx,
                ))
            })
            .children(
                [
                    ProviderControl::Key,
                    ProviderControl::Consent,
                    ProviderControl::Test,
                ]
                .into_iter()
                .filter_map(|control| self.control_line(id, &provider.name, control, cx)),
            )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use broscribe_core::Library;
    use broscribe_core::config::ProviderConfig;
    use broscribe_platform::fakes::FakePaths;
    use broscribe_platform::resolve_paths;
    use gpui::TestAppContext;

    use super::*;

    #[test]
    fn only_exact_registry_terms_are_translated() {
        use broscribe_models::llm::{ProviderRegistry, ProviderRuntime};
        for entry in ProviderRegistry::builtin().unwrap().providers {
            let terms = entry.consent_text();
            let runtime = match entry.runtime {
                ProviderRuntime::AgentCli => "agent-cli",
                ProviderRuntime::OpenaiCompatibleHttp => "openai-compatible-http",
            };
            let mut rows = parse_providers(&serde_json::json!([{
                "id": entry.id, "name": entry.name, "vendor": entry.vendor,
                "runtime": runtime, "purpose": entry.purpose, "consent_text": terms,
            }]));
            let row = &mut rows[0];
            assert_eq!(consent_words_in(Locale::EnUs, row, &terms), terms);
            for locale in [Locale::PtBr, Locale::FrFr] {
                let shown = consent_words_in(locale, row, &terms);
                assert_ne!(shown, terms);
                assert!(shown.contains(&entry.name));
                let recipient = if entry.runtime == ProviderRuntime::OpenaiCompatibleHttp {
                    i18n::t_in(locale, Key::SettingsProvidersTermsServer)
                } else {
                    &entry.vendor
                };
                assert!(shown.contains(recipient));
                if let Some(url) = &entry.terms_url {
                    assert!(shown.contains(url));
                }
                let changed = format!("{terms} Additional conditions apply.");
                assert_eq!(consent_words_in(locale, row, &changed), changed);
            }
            row.vendor = None;
            assert_eq!(consent_words_in(Locale::FrFr, row, &terms), terms);
        }
    }

    /// The synthetic agent CLI the fake registry lists with consent text.
    pub(crate) const AGENT: &str = "synthetic-agent";

    /// A synthetic `broscribe` (argv logged to `args.log`, a `set-key` stdin
    /// to `stdin.bin`) whose registry lists [`AGENT`] (LLM, registry consent
    /// text, not found), `remote` (LLM over HTTP, no consent text) and `embed`
    /// (text embedding). `enable` installs `staged/config.toml` (when
    /// present) as the app's config, as the real CLI saves its consent.
    /// `configure` and `models use` can do the same with `staged-setup` and
    /// `staged-selection`, respectively.
    /// `test` answers `test-reply.json`, or fails with `test-error.json`,
    /// when present. Nothing reaches a vendor.
    pub(in crate::views::settings) fn synthetic_providers_cli(
        dir: &Path,
        data_dir: &Path,
    ) -> super::super::tests::TestCli {
        let list = dir.join("providers.json");
        std::fs::write(
            &list,
            serde_json::json!({"providers": [
                {"id": AGENT, "name": "Synthetic Agent", "runtime": "agent-cli",
                 "purpose": "llm", "enabled": false, "detection": {"status": "not_found"},
                 "consent_text": "Synthetic registry terms.", "has_key": null},
                {"id": "remote", "runtime": "openai-compatible-http", "purpose": "llm",
                 "enabled": false, "has_key": false},
                {"id": "embed", "name": "Synthetic Embeddings",
                 "runtime": "openai-compatible-http", "purpose": "text_embedding",
                 "enabled": false, "origin": "https://embedding.example.test",
                 "consent_text": "Embedding terms.", "has_key": false}
            ]})
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(data_dir).unwrap();
        let log = dir.join("args.log");
        let stdin_path = dir.join("stdin.bin");
        let staged = Config::path(&dir.join("staged"));
        let setup = Config::path(&dir.join("staged-setup"));
        let selection = Config::path(&dir.join("staged-selection"));
        let config = Config::path(data_dir);
        let reply = dir.join("test-reply.json");
        let error = dir.join("test-error.json");
        let models = dir.join("models.json");
        super::super::tests::TestCli::fake(move |req, _| {
            crate::test_support::append_log_line(&log, &req.full_joined());
            let words = req.words();
            let first = words.first().map(|w| w.as_ref()).unwrap_or("");
            let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
            if second == "set-key" {
                std::fs::write(&stdin_path, req.stdin.unwrap_or_default())
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            }
            if second == "enable" && staged.is_file() {
                std::fs::copy(&staged, &config)
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            }
            if second == "configure" && setup.is_file() {
                std::fs::copy(&setup, &config)
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            }
            if first == "models" && second == "use" && selection.is_file() {
                std::fs::copy(&selection, &config)
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            }
            if first == "providers" && second == "models" {
                if models.is_file() {
                    let bytes = std::fs::read(&models)
                        .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                let empty = serde_json::json!({"source": "none", "models": []}).to_string();
                return crate::test_support::cli_result_raw(0, empty.as_bytes());
            }
            if second == "test" && reply.is_file() {
                let bytes = std::fs::read(&reply)
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                return crate::test_support::cli_result_raw(0, &bytes);
            }
            if second == "test" && error.is_file() {
                let bytes = std::fs::read(&error)
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                return crate::test_support::cli_result_raw(1, &bytes);
            }
            let bytes = std::fs::read(&list)
                .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            crate::test_support::cli_result_raw(0, &bytes)
        })
    }

    /// The config the synthetic CLI saves when [`AGENT`] is enabled.
    pub(crate) fn stage_enabled_agent(dir: &Path) {
        let mut config = Config::default();
        config.providers.insert(
            AGENT.into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00+00:00".parse().unwrap()),
                ..Default::default()
            },
        );
        config.save(&dir.join("staged")).unwrap();
    }

    pub(crate) fn args_log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("args.log")).unwrap_or_default()
    }

    /// An [`AppState`] whose CLI is [`synthetic_providers_cli`].
    pub(crate) fn providers_state(cx: &mut TestAppContext, dir: &Path) -> Entity<AppState> {
        providers_state_with(cx, dir, None)
    }

    /// [`providers_state`] starting from `config` when given, also saved as
    /// the data directory's config.
    fn providers_state_with(
        cx: &mut TestAppContext,
        dir: &Path,
        mut config: Option<Config>,
    ) -> Entity<AppState> {
        let paths = resolve_paths(&FakePaths::new(dir)).unwrap();
        let cli = synthetic_providers_cli(dir, &paths.data_dir);
        if let Some(config) = &mut config {
            config.save(&paths.data_dir).unwrap();
        }
        let config = config.unwrap_or_default();
        let library = Library::open(dir.join("lib")).unwrap();
        cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx))
    }

    pub(crate) fn agent_consented(state: &Entity<AppState>, cx: &TestAppContext) -> bool {
        state.read_with(cx, |s, _| {
            s.config()
                .provider(AGENT)
                .is_some_and(ProviderConfig::is_consented)
        })
    }

    fn providers_window(
        cx: &mut TestAppContext,
        state: &Entity<AppState>,
        scope: ProviderScope,
    ) -> gpui::WindowHandle<ProvidersView> {
        cx.update(gpui::init);
        let state = state.clone();
        let window = cx.add_window(move |_, cx| ProvidersView::new(state, scope, cx));
        window.update(cx, |this, _, cx| this.reload(cx)).unwrap();
        cx.run_until_parked();
        window
    }

    impl ProvidersView {
        /// Opens the server dialog of HTTP provider `id` and types `key`.
        pub(crate) fn type_api_key(
            &mut self,
            id: &str,
            key: &str,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            let row = synthetic_provider_row(id, Some("llm"), true, ProviderLocation::Local);
            self.open_http_form(&row, cx.focus_handle(), window, cx);
            let input = self.http_form.as_ref().unwrap().key.clone();
            input.update(cx, |input, cx| input.set_value(key.to_owned(), window, cx));
        }

        /// The providers whose server dialog and consent text are open.
        pub(crate) fn open_drafts(&self) -> (Option<&str>, Option<&str>) {
            (
                self.http_form.as_ref().map(|form| form.provider.as_str()),
                self.consent_for.as_deref(),
            )
        }
    }

    fn providers_root(
        cx: &mut TestAppContext,
        state: Entity<AppState>,
    ) -> (
        Entity<ProvidersView>,
        gpui::WindowHandle<gpui::component::Root>,
    ) {
        cx.update(crate::ui::theme::init);
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ProvidersView::new(state, ProviderScope::All, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        view.update(cx, |view, cx| view.reload(cx));
        cx.run_until_parked();
        (view, window)
    }

    #[gpui::test]
    fn provider_terms_and_key_removal_wait_for_explicit_confirmation(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let (view, window) = providers_root(cx, state);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let open = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                view.update(cx, |this, cx| {
                    let row = this.rows().find(|row| row.id == AGENT).unwrap().clone();
                    this.show_terms(&row, cx.focus_handle(), window, cx);
                });
            })
        };
        open(&mut visual);
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "AlertDialog"
                        && node.name == "Turn on Synthetic Agent?")
            );
            tree.find("provider-terms-text");
            assert!(
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| node.label() == Some("Cancel") && node.focused() == Some(true))
            );
        });
        for (locale, template_text, instructions) in [
            (Locale::EnUs, "template text", "instructions"),
            (Locale::PtBr, "texto do modelo", "instruções"),
            (Locale::FrFr, "texte du modèle", "consignes"),
        ] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            draw(&mut visual);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let title = i18n::fmt_in(
                    locale,
                    Key::SettingsProvidersConsentTitle,
                    &[("provider", "Synthetic Agent")],
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.role == "AlertDialog" && n.name == title)
                );
                assert_eq!(
                    tree.read(tree.find("what-goes")),
                    (
                        "Heading",
                        i18n::t_in(locale, Key::SettingsProvidersConsentSentHeading)
                    )
                );
                assert_eq!(
                    tree.read(tree.find("provider-terms-text")).1,
                    "Synthetic registry terms."
                );
                let sent = tree.read(tree.find("provider-terms-sent")).1;
                for disclosure in [sent, i18n::t_in(locale, Key::SettingsProvidersNote)] {
                    assert!(
                        disclosure.contains(template_text) && disclosure.contains(instructions)
                    );
                }
                assert_eq!(
                    tree.read(tree.find("provider-terms-accept")).1,
                    i18n::t_in(locale, Key::SettingsProvidersConsentAccept)
                );
            });
        }
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(!args_log(dir.path()).contains("providers enable"));
        open(&mut visual);
        click(&mut visual, "provider-terms-accept", Role::Button);
        assert!(args_log(dir.path()).contains("providers enable synthetic-agent --accept"));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                let row = this.rows().find(|row| row.id == "remote").unwrap().clone();
                this.confirm_provider_action(&row, false, cx.focus_handle(), window, cx);
            });
        });
        visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("provider-remove-key-consequence")).1,
                i18n::t_in(Locale::PtBr, Key::SettingsProvidersRemoveKeyBody)
            );
        });
        assert!(!args_log(dir.path()).contains("providers delete-key remote"));
        click(&mut visual, "provider-remove-key-confirm", Role::Button);
        assert!(args_log(dir.path()).contains("providers delete-key remote"));
        assert!(
            key_store_note(Locale::EnUs).contains(i18n::secret_store_name_in(
                Locale::EnUs,
                broscribe_platform_native::NativePlatform::host_platform()
            ))
        );
    }

    #[gpui::test]
    fn provider_dialog_cancellation_restores_the_rendered_opener(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let (view, window) = providers_root(cx, state);
        view.update(cx, |this, cx| {
            let agent = this.rows.iter_mut().find(|row| row.id == AGENT).unwrap();
            agent.status = Some("ready".into());
            let remote = this.rows.iter_mut().find(|row| row.id == "remote").unwrap();
            remote.has_key = Some(true);
            cx.notify();
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        for (opener, cancel) in [
            ("provider-enable-synthetic-agent", None),
            (
                "provider-key-delete-remote",
                Some("provider-remove-key-cancel"),
            ),
        ] {
            click(&mut visual, opener, Role::Button);
            draw(&mut visual);
            if let Some(cancel) = cancel {
                click(&mut visual, cancel, Role::Button);
            } else {
                visual.simulate_keystrokes("escape");
            }
            draw(&mut visual);
            visual.update(|window, _| {
                let nodes = gpui::base::test_support::snapshots(window);
                let button = nodes
                    .iter()
                    .find(|node| {
                        node.role() == Some(Role::Button)
                            && node
                                .path()
                                .last()
                                .is_some_and(|part| part.to_string() == opener)
                    })
                    .unwrap();
                assert_eq!(button.focused(), Some(true), "{opener}");
            });
        }
    }

    /// Round 13: the provider setup dialog scrolls its body in the kit; at
    /// both sizes in a short window, Tab reveals every field and action.
    #[gpui::test]
    fn r13_provider_setup_dialog_tab_reveals_every_field(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let (view, window) = providers_root(cx, state);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        crate::ui::kit::resize(&mut visual, 800., 420.);
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                let row = this.rows().find(|row| row.id == "remote").unwrap().clone();
                this.open_http_form(&row, cx.focus_handle(), window, cx);
            })
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            &mut visual,
            "Provider setup",
            "provider-setup-body",
            &["Server address", "Model", "Cancel", "Save"],
        );
    }

    #[gpui::test]
    fn provider_setup_fields_fit_at_largest(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let (view, window) = providers_root(cx, state);
        let visual = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        kit::resize(visual, 1440., 900.);
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        view.update_in(visual, |this, window, cx| {
            let row = this.rows().find(|row| row.id == "remote").unwrap().clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
        });
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| {
            let form = view.read(cx).http_form.as_ref().unwrap();
            for input in [&form.address, &form.model, &form.key] {
                let input = input.read(cx);
                let bounds = input.input_bounds();
                let line_height = input.line_height().unwrap();
                assert!(
                    bounds.size.width >= window.rem_size() * 26.,
                    "{bounds:?} in the 30 rem dialog"
                );
                assert!(
                    bounds.size.height >= line_height,
                    "{bounds:?}, line height {line_height:?}"
                );
            }
        });
    }

    #[gpui::test]
    fn http_setup_rejects_remote_http_and_keeps_the_key_on_stdin(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let (view, window) = providers_root(cx, state);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("provider-summaries");
            tree.find("provider-search");
            assert!(tree.nodes.iter().all(|node| node.name != "Synthetic Agent"));
            view.update(cx, |this, cx| {
                let row = this.rows().find(|row| row.id == "remote").unwrap().clone();
                this.open_http_form(&row, cx.focus_handle(), window, cx);
                let form = this.http_form.as_ref().unwrap();
                form.address.update(cx, |input, cx| {
                    input.set_value("http://example.invalid/v1", window, cx)
                });
                form.key.update(cx, |input, cx| {
                    input.set_value(" synthetic-stdin-key ", window, cx)
                });
                this.save_http_form(window, cx);
                assert!(this.http_form.as_ref().unwrap().invalid_address);
            });
        });
        draw(&mut visual);
        assert!(!args_log(dir.path()).contains("providers configure"));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                let form = this.http_form.as_ref().unwrap();
                form.address.update(cx, |input, cx| {
                    input.set_value("http://localhost:11434/v1", window, cx)
                });
                form.model.update(cx, |input, cx| {
                    input.set_value("invented-model", window, cx)
                });
                this.save_http_form(window, cx);
            })
        });
        visual.run_until_parked();
        let log = args_log(dir.path());
        assert!(log.contains(
            "providers configure remote --base-url http://localhost:11434/v1 --model invented-model"
        ));
        assert!(log.contains("providers set-key remote"));
        assert!(!log.contains("synthetic-stdin-key"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("stdin.bin")).unwrap(),
            "synthetic-stdin-key"
        );
    }

    #[test]
    fn summary_choices_only_list_enabled_llm_providers_and_follow_profile_order() {
        let rows = parse_providers(&serde_json::json!({"providers": [
            {"id":"a", "name":"Acorn", "purpose":"llm"},
            {"id":"b", "name":"Beech", "purpose":"llm"},
            {"id":"c", "name":"Clover", "purpose":"text_embedding"},
            {"id":"d", "name":"Daisy", "purpose":"llm"}
        ]}));
        let mut config = Config::default();
        for id in ["a", "b", "c"] {
            config.providers.insert(
                id.into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some(broscribe_core::schema::now()),
                    ..Default::default()
                },
            );
        }
        config.profile.llm = vec!["b".into(), "c".into(), "d".into(), "a".into()];
        assert_eq!(
            summary_rows(&rows, &config)
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
    }

    #[test]
    fn providers_list_parsing_keeps_registry_consent_name_status_and_key_state() {
        let v = serde_json::json!({"providers":[
            {"id":"agent","name":"Synthetic Agent","runtime":"agent-cli","purpose":"llm",
             "vendor":"Synthetic Vendor", "consent_text":"Registry terms for agent.","has_key":null,
             "detection":{"status":"not_found"}},
            {"id":"remote","runtime":"openai-compatible-http","purpose":"llm","has_key":true,
             "consent":"ignored","consented_at":"2026-11-14T00:00:00+00:00"},
            {"id":"blank","name":" ","purpose":"text_embedding","consent_text":"  "}
        ]});
        let rows = parse_providers(&v);
        assert_eq!(
            rows[0].consent_text.as_deref(),
            Some("Registry terms for agent.")
        );
        assert_eq!(rows[0].name, "Synthetic Agent");
        assert_eq!(rows[0].vendor.as_deref(), Some("Synthetic Vendor"));
        assert_eq!(rows[0].status.as_deref(), Some("not_found"));
        assert!(!rows[0].http && rows[0].has_key.is_none());
        // No registry text: no consent can be given.
        assert_eq!(rows[1].consent_text, None);
        assert!(rows[1].http && rows[1].consented && !rows[1].enabled);
        assert_eq!(rows[1].has_key, Some(true));
        // A blank display name falls back to the id.
        assert_eq!(rows[2].name, "blank");
        assert_eq!(rows[2].consent_text, None);
        // Summaries list LLM providers only; Settings lists every purpose.
        let llm: Vec<_> = rows
            .iter()
            .filter(|r| ProviderScope::Llm.includes(r))
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(llm, ["agent", "remote"]);
        assert!(rows.iter().all(|r| ProviderScope::All.includes(r)));

        // Only an accepted enable states acceptance.
        assert_eq!(
            provider_args("enable", "agent", None, Some("Terms.")),
            args([
                "providers",
                "enable",
                "agent",
                "--accept",
                "--expect-consent",
                "Terms."
            ])
        );
        assert_eq!(
            provider_args("disable", "agent", None, None),
            args(["providers", "disable", "agent"])
        );
        assert_eq!(
            provider_args("enable", "--", Some("https://example.test"), Some("Terms.")),
            args([
                "providers",
                "enable",
                "--accept",
                "--expect-consent",
                "Terms.",
                "--expect-origin",
                "https://example.test",
                "--",
                "--"
            ])
        );
        let remote = Tested {
            id: "remote",
            name: "Remote",
        };
        assert!(
            provider_outcome(
                Locale::EnUs,
                &provider_summary(ProviderOp::Disable, &remote, &Value::Null)
            )
            .unwrap()
            .contains("consent")
        );
    }

    #[test]
    fn test_rejections_translate_the_verdict_without_returning_service_details() {
        let raw = "an unusable reply (/synthetic/private/service)";
        let error = CliError::answered("inference", format!("{AGENT} returned {raw}"));
        let verdict = test_failure_cause(error, AGENT);
        let tested = Tested {
            id: AGENT,
            name: "Synthetic Agent",
        };
        let result = provider_summary(
            ProviderOp::Test,
            &tested,
            &serde_json::json!({"ok": false, "detail": raw}),
        );
        let unknown = ProviderCause::command(CliError::answered(
            "provider_failed",
            "sk-private /synthetic/path",
        ));
        let blocked = ProviderCause::command(CliError::answered(
            "invalid_input",
            "invalid input: Remove the current API key before changing servers.",
        ));
        for locale in Locale::ALL {
            for (code, message, key) in [
                (
                    "internal",
                    "synthetic diagnostic",
                    Key::FeedbackCauseInternal,
                ),
                (
                    "invalid_input",
                    "invalid input: /synthetic/config.toml: private",
                    Key::FeedbackCauseSettings,
                ),
                (
                    "consent_required",
                    broscribe_core::publication::PROVIDER_APPROVAL_CHANGED,
                    Key::FeedbackCauseProviderChanged,
                ),
                (
                    "consent_required",
                    "consent required: what the provider receives changed; review its consent again",
                    Key::FeedbackCauseProviderChanged,
                ),
            ] {
                let cause = ProviderCause::command(CliError::answered(code, message));
                assert_eq!(cause.text_in(locale), i18n::t_in(locale, key));
            }
            let cause = i18n::t_in(locale, Key::FeedbackSettingsProviderInvalidReply);
            assert_eq!(verdict.text_in(locale), cause);
            assert_eq!(
                provider_outcome(locale, &result),
                Err(tested.failure(locale, cause))
            );
            assert_eq!(
                unknown.text_in(locale),
                i18n::t_in(locale, Key::FeedbackCauseRefusal)
            );
            assert_eq!(
                blocked.text_in(locale),
                i18n::t_in(locale, Key::SettingsProvidersRemoveKeyFirst)
            );
        }
    }

    /// SET-63: a failed test is an error, read as “Couldn't use <provider>.
    /// {Cause}.”, the provider named once and an identifier never
    /// capitalised; a pass names a model only when the reply names the one
    /// that ran.
    #[test]
    fn a_failed_provider_test_is_an_error_and_a_pass_says_what_answered() {
        let agent = Tested {
            id: AGENT,
            name: "Synthetic Agent",
        };
        let summary = |v: Value| {
            provider_outcome(
                Locale::EnUs,
                &provider_summary(ProviderOp::Test, &agent, &v),
            )
        };
        // An agent CLI that ran its own default: `providers test` names no
        // model, whatever model is configured.
        let pass = serde_json::json!({"id": AGENT, "ok": true, "detail": "a valid reply",
            "model": null, "requested_model": null, "model_reported": false,
            "elapsed_ms": 5});
        assert_eq!(summary(pass), Ok("Test passed.".to_owned()));
        assert_eq!(
            summary(serde_json::json!({"ok": true, "model": "  "})),
            Ok("Test passed.".to_owned())
        );
        // A model in the reply is the one that ran.
        assert_eq!(
            summary(serde_json::json!({"ok": true, "model": "synthetic-model",
                "requested_model": "synthetic-model", "model_reported": false})),
            Ok("Test passed: synthetic-model".to_owned())
        );
        // An `ok: false` answer is still a failure.
        assert_eq!(
            summary(
                serde_json::json!({"ok": false, "detail": "an unusable reply (actions[1]: empty text)"})
            ),
            Err("Couldn't use Synthetic Agent. It returned an unusable reply.".to_owned())
        );
        assert_eq!(
            summary(serde_json::json!({"ok": false})),
            Err("Couldn't use Synthetic Agent.".to_owned())
        );
        assert_eq!(summary(Value::Null), Ok("Test finished.".to_owned()));

        // The real CLI fails a test as `inference` with “<id> returned …”:
        // its verdict on the reply is kept, without the prefix.
        let refused = |code: &str, message: &str| crate::jobs::CliError::answered(code, message);
        let cause = |code: &str, message: &str| {
            test_failure_cause(refused(code, message), AGENT).text_in(Locale::EnUs)
        };
        assert_eq!(
            agent.failure(
                Locale::EnUs,
                &cause(
                    "inference",
                    &format!("inference error: {AGENT} returned an unusable reply (actions[1]: empty text)")
                )
            ),
            "Couldn't use Synthetic Agent. It returned an unusable reply."
        );
        // Any other model failure is a fixed sentence: its words (a binary,
        // a status, a path) never reach the row.
        assert_eq!(
            agent.failure(
                Locale::EnUs,
                &cause(
                    "inference",
                    "inference error: /Users/synthetic/bin/agent failed (exit status: 9)"
                )
            ),
            "Couldn't use Synthetic Agent. It didn't give a usable answer."
        );
        // Command failures use fixed wording, never a path.
        assert_eq!(
            agent.failure(
                Locale::EnUs,
                &cause(
                    "io",
                    "/Users/synthetic/Library/BroScribe/config.toml: permission denied"
                )
            ),
            "Couldn't use Synthetic Agent. BroScribe couldn't read or write a file."
        );
        assert_eq!(
            agent.failure(
                Locale::EnUs,
                &cause("consent_required", "the agent timed out")
            ),
            "Couldn't use Synthetic Agent. The provider isn't turned on."
        );
        // A cause keeps an identifier's case and is otherwise a sentence.
        assert_eq!(
            agent.failure(Locale::EnUs, &format!("{AGENT} is not installed")),
            format!("Couldn't use Synthetic Agent. {AGENT} is not installed.")
        );
        assert_eq!(
            agent.failure(Locale::EnUs, "gpt-synthetic refused the request"),
            "Couldn't use Synthetic Agent. gpt-synthetic refused the request."
        );
        assert_eq!(
            agent.failure(Locale::EnUs, "can't reach the provider"),
            "Couldn't use Synthetic Agent. Can't reach the provider."
        );
        assert_eq!(
            list_failure(Locale::EnUs, ProviderScope::All, "synthetic cause"),
            "Couldn't detect providers. Synthetic cause. Only configured providers are listed."
        );
        assert_eq!(
            list_failure(Locale::EnUs, ProviderScope::Llm, ""),
            "Couldn't list the providers."
        );
    }

    /// SET-05 and SET-63: each provider row's texts are named nodes; the
    /// wait for the list is a status, a list or test failure an alert beside
    /// its row, a pass a status.
    #[gpui::test]
    fn provider_lines_are_named_and_failures_are_alerts(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{self, assert_distinct, has, node};

        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let window = providers_window(cx, &state, ProviderScope::All);
        let named = |cx: &mut TestAppContext, change: &dyn Fn(&mut ProvidersView)| {
            window
                .update(cx, |this, window, cx| {
                    change(this);
                    spoken_log::while_building(|| Render::render(this, window, cx)).1
                })
                .unwrap()
        };

        let loading = named(cx, &|this| this.loaded = false);
        assert_eq!(
            node(&loading, "providers-loading"),
            (Role::Status, "Looking for providers…")
        );

        // The fields that repeat word for word across rows.
        let rows = [
            "provider-state-*",
            "provider-key-state-*",
            "provider-setup-needed-*",
            "provider-saving-*",
        ];
        let loaded = named(cx, &|this| {
            this.loaded = true;
            this.show_missing = true;
        });
        assert_distinct(&loaded, &rows);
        assert!(!has(&loaded, "providers-loading"));
        assert_eq!(
            node(&loaded, &format!("provider-name-{AGENT}")),
            (Role::Label, "Synthetic Agent")
        );
        assert_eq!(
            node(&loaded, "provider-key-state-remote"),
            (Role::Label, "No API key")
        );

        let unlisted = named(cx, &|this| {
            this.error = Some(ProviderCause::Label(Key::FeedbackCauseCanceled))
        });
        assert_eq!(
            node(&unlisted, "providers-error"),
            (
                Role::Alert,
                "Couldn't detect providers. It was canceled. Only configured providers are \
                 listed."
            )
        );
        named(cx, &|this| this.error = None);

        // The provider's reply is rejected: like the real CLI, the fixture
        // exits with an `inference` error. An alert on its row.
        let result_id = format!("provider-result-{AGENT}");
        let error = dir.path().join("test-error.json");
        std::fs::write(
            &error,
            serde_json::json!({"error": {"code": "inference", "message": format!(
                "inference error: {AGENT} returned an unusable reply (actions[1]: empty text)"
            )}})
            .to_string(),
        )
        .unwrap();
        window
            .update(cx, |this, _, cx| this.test(AGENT.into(), cx))
            .unwrap();
        cx.run_until_parked();
        let failed = named(cx, &|_| {});
        assert_eq!(
            node(&failed, &result_id),
            (
                Role::Alert,
                "Couldn't use Synthetic Agent. It returned an unusable reply."
            )
        );

        // Testing again: while the reply is held, the same line is a wait,
        // never the previous failure.
        std::fs::remove_file(&error).unwrap();
        let reply = dir.path().join("test-reply.json");
        let pass = |model: Option<&str>| {
            serde_json::json!({"id": AGENT, "ok": true, "detail": "a valid reply",
                "model": model, "requested_model": model, "model_reported": false,
                "elapsed_ms": 5})
            .to_string()
        };
        std::fs::write(&reply, pass(None)).unwrap();
        let testing = window
            .update(cx, |this, window, cx| {
                this.test(AGENT.into(), cx);
                spoken_log::while_building(|| Render::render(this, window, cx)).1
            })
            .unwrap();
        assert_distinct(&testing, &rows);
        assert_eq!(
            node(&testing, &result_id),
            (Role::Status, "Testing Synthetic Agent…")
        );
        assert_eq!(
            testing.iter().filter(|(id, ..)| *id == result_id).count(),
            1
        );

        // The pass replaces the wait on the same line, as a status; the
        // reply names no model.
        cx.run_until_parked();
        let passed = named(cx, &|_| {});
        assert_eq!(node(&passed, &result_id), (Role::Status, "Test passed."));
        // Another provider's row never shows this outcome.
        assert!(!has(&passed, "provider-result-remote"));

        // A model is configured, but the agent CLI can't be given it and
        // runs its own default: the reply names no model, so neither does
        // the line.
        let data_dir = resolve_paths(&FakePaths::new(dir.path())).unwrap().data_dir;
        let mut config = Config::default();
        config.providers.insert(
            AGENT.into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00+00:00".parse().unwrap()),
                model: Some("synthetic-model".into()),
                ..Default::default()
            },
        );
        config.save(&data_dir).unwrap();
        window
            .update(cx, |this, _, cx| this.test(AGENT.into(), cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            state.read_with(cx, |s, _| s
                .config()
                .provider(AGENT)
                .and_then(|p| p.model.clone())),
            Some("synthetic-model".to_owned()),
            "the configured model was taken in"
        );
        let default_model = named(cx, &|_| {});
        assert_eq!(
            node(&default_model, &result_id),
            (Role::Status, "Test passed.")
        );

        // The reply names the model that ran: the line names it.
        std::fs::write(&reply, pass(Some("synthetic-model"))).unwrap();
        window
            .update(cx, |this, _, cx| this.test(AGENT.into(), cx))
            .unwrap();
        cx.run_until_parked();
        let named_model = named(cx, &|_| {});
        assert_eq!(
            node(&named_model, &result_id),
            (Role::Status, "Test passed: synthetic-model")
        );
    }

    /// Each control keeps its own line: a server refused while a test runs is
    /// shown and announced on the key control's line at once, and the test's
    /// wait and later outcome never replace it.
    #[gpui::test]
    fn a_running_test_never_hides_the_key_controls_outcome(cx: &mut TestAppContext) {
        use broscribe_platform::AnnouncementPriority::{High, Medium};
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::spoken_log::{self, assert_distinct, node};

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "remote".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00+00:00".parse().unwrap()),
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("invented-model".into()),
                ..Default::default()
            },
        );
        let state = providers_state_with(cx, dir.path(), Some(config));
        std::fs::write(
            dir.path().join("test-reply.json"),
            serde_json::json!({"id": "remote", "ok": true, "detail": "a valid reply",
                "model": null, "requested_model": null, "model_reported": false,
                "elapsed_ms": 5})
            .to_string(),
        )
        .unwrap();
        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| {
            gpui::init(cx);
            crate::ui::install_announcer(announcer.clone(), cx);
        });
        let window = cx.add_window({
            let state = state.clone();
            move |_, cx| ProvidersView::new(state, ProviderScope::All, cx)
        });
        window.update(cx, |this, _, cx| this.reload(cx)).unwrap();
        cx.run_until_parked();
        // Draws a frame (live lines are announced when it ends) and returns
        // the nodes it named.
        let draw = |cx: &mut TestAppContext| {
            spoken_log::while_building(|| {
                cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap()
            })
            .1
        };
        draw(cx);
        announcer.take();
        let rows = [
            "provider-state-*",
            "provider-key-state-*",
            "provider-setup-needed-*",
            "provider-saving-*",
        ];
        let (test_line, key_line) = ("provider-result-remote", "provider-key-result-remote");
        let refused = i18n::t_in(Locale::EnUs, Key::SettingsProvidersSetupModelInvalid);

        // Test starts; then Save without a model is refused while the test
        // still runs.
        window
            .update(cx, |this, window, cx| {
                this.test("remote".into(), cx);
                this.type_api_key("remote", "sk-synthetic", window, cx);
                let model = this.http_form.as_ref().unwrap().model.clone();
                model.update(cx, |input, cx| input.set_value("", window, cx));
                this.save_http_form(window, cx);
                assert_eq!(this.running("remote"), [ProviderOp::Test]);
            })
            .unwrap();
        let both = draw(cx);
        assert_distinct(&both, &rows);
        assert_eq!(node(&both, test_line), (Role::Status, "Testing remote…"));
        assert_eq!(node(&both, key_line), (Role::Alert, refused));
        assert_eq!(
            announcer.take(),
            [
                (refused.to_owned(), High),
                ("Testing remote…".to_owned(), Medium)
            ]
        );

        // The test's reply: its line passes, the key's alert stays (and is
        // not announced again).
        cx.run_until_parked();
        let passed = draw(cx);
        assert_distinct(&passed, &rows);
        assert_eq!(node(&passed, test_line), (Role::Status, "Test passed."));
        assert_eq!(node(&passed, key_line), (Role::Alert, refused));
        assert_eq!(announcer.take(), [("Test passed.".to_owned(), Medium)]);
        window
            .update(cx, |this, _, _| {
                assert_eq!(
                    this.result("remote", ProviderControl::Key),
                    Some(Err(refused.to_owned()))
                );
                assert_eq!(
                    this.result("remote", ProviderControl::Test),
                    Some(Ok("Test passed.".to_owned()))
                );
            })
            .unwrap();
    }

    /// The server dialog opens without its provider's last outcome; another
    /// provider's stays.
    #[gpui::test]
    fn opening_the_server_dialog_drops_its_last_outcome(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let (view, window) = providers_root(cx, state);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        view.update_in(&mut visual, |this, window, cx| {
            for id in ["remote", "embed"] {
                let saved = Ok(ProviderText::Label(Key::SettingsProvidersSetupSaved));
                this.tell(id.into(), ProviderControl::Key, saved);
            }
            let row = this.rows().find(|row| row.id == "remote").unwrap().clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
            assert_eq!(this.result("remote", ProviderControl::Key), None);
            assert!(this.result("embed", ProviderControl::Key).is_some());
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("provider-setup-title");
            assert!(tree.all("provider-key-result-remote").is_empty());
        });
    }

    /// An outcome goes when its control goes: a disabled provider loses its
    /// Test button and the last test's line. Other controls keep theirs.
    #[gpui::test]
    fn disable_drops_the_test_line_it_outdates(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{self, has};

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "remote".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00+00:00".parse().unwrap()),
                ..Default::default()
            },
        );
        let state = providers_state_with(cx, dir.path(), Some(config));
        std::fs::write(
            dir.path().join("test-reply.json"),
            serde_json::json!({"id": "remote", "ok": true, "detail": "a valid reply",
                "model": null, "requested_model": null, "model_reported": false,
                "elapsed_ms": 5})
            .to_string(),
        )
        .unwrap();
        let window = providers_window(cx, &state, ProviderScope::All);
        let named = |cx: &mut TestAppContext| {
            window
                .update(cx, |this, window, cx| {
                    spoken_log::while_building(|| Render::render(this, window, cx)).1
                })
                .unwrap()
        };
        let refused = Err(ProviderText::Label(Key::SettingsProvidersSetupModelInvalid));

        // A passed test and a refused server.
        window
            .update(cx, |this, _, cx| {
                this.test("remote".into(), cx);
                this.tell("remote".into(), ProviderControl::Key, refused.clone());
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                this.disable("remote".into(), cx);
                // Until the disable succeeds, the test's line stays.
                assert_eq!(
                    this.result("remote", ProviderControl::Test),
                    Some(Ok("Test passed.".to_owned()))
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.result("remote", ProviderControl::Test), None);
                assert_eq!(
                    this.result("remote", ProviderControl::Consent),
                    Some(Ok(
                        "Disabled; enabling it again asks for consent again.".to_owned()
                    ))
                );
                assert_eq!(
                    this.result("remote", ProviderControl::Key),
                    Some(provider_outcome(Locale::EnUs, &refused))
                );
            })
            .unwrap();
        let disabled = named(cx);
        assert!(!has(&disabled, "provider-result-remote"), "{disabled:?}");
        assert!(has(&disabled, "provider-consent-result-remote"));
        assert!(has(&disabled, "provider-key-result-remote"));
    }

    #[gpui::test]
    fn provider_actions_go_through_the_cli(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let window = providers_window(cx, &state, ProviderScope::All);
        let log = || args_log(dir.path());
        window
            .update(cx, |this, _, cx| {
                let ids: Vec<_> = this.rows().map(|r| r.id.as_str()).collect();
                assert_eq!(ids, [AGENT, "remote", "embed"]);
                assert!(this.rows[1].http);
                // No consent question open: accepting does nothing.
                this.accept_consent("remote".into(), cx);
                assert_eq!(this.result("remote", ProviderControl::Consent), None);
                // Open, but the registry has no text for it: refused.
                this.request_consent("remote".into(), cx);
                this.accept_consent("remote".into(), cx);
                assert_eq!(
                    this.result("remote", ProviderControl::Consent),
                    Some(Err(i18n::t_in(
                        Locale::EnUs,
                        Key::SettingsProvidersConsentMissing
                    )
                    .to_owned()))
                );
                assert!(this.running("remote").is_empty());
                assert_eq!(this.consent_for, None);
                this.disable("remote".into(), cx);
                assert_eq!(this.running("remote"), [ProviderOp::Disable]);
                // Another provider's commands are not held up by it.
                assert!(this.running(AGENT).is_empty());
                this.test(AGENT.into(), cx);
                assert_eq!(this.running(AGENT), [ProviderOp::Test]);
                // The same provider's other changes wait; its test may not
                // start while a change runs either.
                this.remove_api_key("remote".into(), cx);
                this.test("remote".into(), cx);
                assert_eq!(this.running("remote"), [ProviderOp::Disable]);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!log().contains("providers enable"), "{}", log());
        assert!(log().contains("providers disable remote"), "{}", log());
        window
            .update(cx, |this, _, cx| {
                assert!(this.running("remote").is_empty() && this.running(AGENT).is_empty());
                this.remove_api_key("remote".into(), cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(log().contains("providers delete-key remote"), "{}", log());
    }

    #[gpui::test]
    fn another_form_and_reset_drafts_drop_the_key_and_the_consent_question(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let window = providers_window(cx, &state, ProviderScope::Llm);
        window
            .update(cx, |this, window, cx| {
                // A key typed for `remote` never reaches another provider's form.
                this.type_api_key("remote", "sk-for-remote", window, cx);
                let other =
                    synthetic_provider_row("other", Some("llm"), true, ProviderLocation::Local);
                this.open_http_form(&other, cx.focus_handle(), window, cx);
                assert_eq!(this.open_drafts(), (Some("other"), None));
                assert_eq!(this.http_form.as_ref().unwrap().key.read(cx).value(), "");
                this.type_api_key("remote", "sk-left-behind", window, cx);
                this.request_consent(AGENT.into(), cx);
                this.reset_drafts(cx);
                assert_eq!(this.open_drafts(), (None, None));
                // Neither the dropped draft nor the dropped question can act.
                this.save_http_form(window, cx);
                this.accept_consent(AGENT.into(), cx);
                assert!(this.running("remote").is_empty() && this.running(AGENT).is_empty());
            })
            .unwrap();
        cx.run_until_parked();
        let log = args_log(dir.path());
        assert!(
            !log.contains("set-key") && !log.contains("providers enable"),
            "{log}"
        );
        assert!(!dir.path().join("stdin.bin").exists());
    }

    #[gpui::test]
    fn enable_needs_the_accepted_registry_text_then_reloads_config(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        stage_enabled_agent(dir.path());
        let state = providers_state(cx, dir.path());
        let window = providers_window(cx, &state, ProviderScope::Llm);
        window
            .update(cx, |this, _, cx| {
                // Summaries keep the display name and detection status, and
                // leave text-embedding providers to the models.
                let rows: Vec<_> = this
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
                this.accept_consent(AGENT.into(), cx);
                this.request_consent(AGENT.into(), cx);
                this.decline_consent(cx);
                this.accept_consent(AGENT.into(), cx);
                assert!(this.running(AGENT).is_empty());
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!args_log(dir.path()).contains("providers enable"));
        assert!(!agent_consented(&state, cx), "off until accepted");
        window
            .update(cx, |this, _, cx| {
                this.request_consent(AGENT.into(), cx);
                // The registry changes while the question is open. The human
                // answers what it shows, and the command line compares.
                let row = this.rows.iter_mut().find(|row| row.id == AGENT);
                row.unwrap().consent_text = Some("Other terms.".into());
                this.accept_consent(AGENT.into(), cx);
                assert_eq!(this.running(AGENT), [ProviderOp::Enable]);
            })
            .unwrap();
        cx.run_until_parked();
        let log = args_log(dir.path());
        assert_eq!(
            log.matches(&format!(
                "--json providers enable {AGENT} --accept --expect-consent Synthetic registry terms.\n"
            ))
            .count(),
            1,
            "{log}"
        );
        assert!(
            agent_consented(&state, cx),
            "AppState took in the new config"
        );
        window
            .update(cx, |this, _, _| {
                assert_eq!(
                    this.result(AGENT, ProviderControl::Consent),
                    Some(Ok("Enabled.".to_owned()))
                );
                assert!(this.running(AGENT).is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn command_finishing_after_the_view_is_gone_still_reloads_config(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        stage_enabled_agent(dir.path());
        let state = providers_state(cx, dir.path());
        let view = cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::Llm, cx));
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();
        view.update(cx, |this, cx| {
            this.request_consent(AGENT.into(), cx);
            this.accept_consent(AGENT.into(), cx);
        });
        let weak = view.downgrade();
        drop(view);
        // The view is released before the child runs.
        cx.update(|_| {});
        assert!(weak.upgrade().is_none());
        assert!(!args_log(dir.path()).contains("providers enable"));
        cx.run_until_parked();
        assert!(args_log(dir.path()).contains(&format!("providers enable {AGENT} --accept")));
        assert!(agent_consented(&state, cx));
    }

    fn synthetic_provider_row(
        id: &str,
        purpose: Option<&str>,
        http: bool,
        location: ProviderLocation,
    ) -> ProviderRow {
        ProviderRow {
            id: id.into(),
            name: id.into(),
            purpose: purpose.map(str::to_owned),
            enabled: false,
            consented: false,
            status: None,
            vendor: None,
            consent_text: None,
            http,
            location,
            origin: None,
            provider_confirmation: None,
            has_key: None,
            custom: false,
        }
    }

    #[gpui::test]
    fn cloud_ai_privacy_state_distinguishes_loopback_http_remote_search_and_legacy_summary(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = providers_state(cx, dir.path());
        let providers = cx.new(|cx| ProvidersView::new(state, ProviderScope::All, cx));

        // Loading until the list was read.
        cx.update(|cx| {
            let cfg = Config::default();
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Loading
            );
        });

        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let http_row =
            synthetic_provider_row("local-http", Some("llm"), true, ProviderLocation::Cloud);
        assert!(is_cloud_destination(&http_row, None));

        // Loopback HTTP (localhost and 127.0.0.1) is local even when consented.
        for addr in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:11434/v1",
        ] {
            let pcfg = ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some(addr.into()),
                model: Some("synthetic-local".into()),
                ..Default::default()
            };
            assert!(
                !is_cloud_destination(&http_row, Some(&pcfg)),
                "{addr} should classify as loopback local"
            );
            cx.update(|cx| {
                providers.update(cx, |v, _| {
                    v.loaded = true;
                    v.error = None;
                    v.rows = vec![http_row.clone()];
                });
                let mut cfg = Config::default();
                cfg.providers.insert("local-http".into(), pcfg);
                assert_eq!(
                    cloud_ai_privacy(&cfg, providers.read(cx)).0,
                    CloudAiPrivacyState::Off
                );
            });
        }

        // Unlisted / legacy summary provider (purpose: None, location: Cloud) with consent -> On.
        let legacy_row =
            synthetic_provider_row("legacy-cloud", None, false, ProviderLocation::Cloud);
        cx.update(|cx| {
            providers.update(cx, |v, _| v.rows = vec![legacy_row]);
            let mut cfg = Config::default();
            cfg.providers.insert(
                "legacy-cloud".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at,
                    ..Default::default()
                },
            );
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::On
            );
            // Without consent -> Off.
            cfg.providers.get_mut("legacy-cloud").unwrap().consented_at = None;
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Off
            );
        });

        // Configured + consented remote search embedding -> On when selected, Off when disabled.
        let embed_row = synthetic_provider_row(
            "remote-embed",
            Some("text_embedding"),
            true,
            ProviderLocation::Cloud,
        );
        cx.update(|cx| {
            providers.update(cx, |v, _| v.rows = vec![embed_row]);
            let mut cfg = Config::default();
            cfg.profile.text_embedding = "remote-embed".into();
            cfg.providers.insert(
                "remote-embed".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at,
                    base_url: Some("https://api.example.com/v1".into()),
                    model: Some("embed-1".into()),
                    ..Default::default()
                },
            );
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::On
            );
            cfg.profile.text_embedding = "off".into();
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Off
            );
        });

        // A failed list with no cloud AI active -> Unknown.
        cx.update(|cx| {
            providers.update(cx, |v, _| {
                v.error = Some(ProviderCause::Label(Key::FeedbackCauseCanceled))
            });
            let cfg = Config::default();
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Unknown
            );
        });

        // Astra M1 + Opus Minor #2: empty registry with config-only consented provider
        // classifies by config base_url, and unconfigured HTTP summary rows stay Off.
        cx.update(|cx| {
            providers.update(cx, |v, _| {
                v.loaded = true;
                v.error = None;
                v.rows = Vec::new();
            });
            let mut cfg = Config::default();
            cfg.providers.insert(
                "legacy-unlisted".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at,
                    base_url: Some("https://api.example.com/v1".into()),
                    model: None,
                    ..Default::default()
                },
            );
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::On
            );

            // Config-only with loopback base_url -> Off.
            cfg.providers.get_mut("legacy-unlisted").unwrap().base_url =
                Some("http://127.0.0.1:11434/v1".into());
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Off
            );

            // Listed HTTP summary provider consented without base_url/model -> Off.
            providers.update(cx, |v, _| {
                v.rows = vec![synthetic_provider_row(
                    "remote-unconfigured",
                    Some("llm"),
                    true,
                    ProviderLocation::Cloud,
                )];
            });
            let mut http_cfg = Config::default();
            http_cfg.providers.insert(
                "remote-unconfigured".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at,
                    base_url: None,
                    model: None,
                    ..Default::default()
                },
            );
            assert_eq!(
                cloud_ai_privacy(&http_cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Off
            );

            // Routing target: search-only Cloud AI routes to SpeechModels; summary Cloud AI routes to SummariesAndAi.
            let embed_row = synthetic_provider_row(
                "remote-embed",
                Some("text_embedding"),
                true,
                ProviderLocation::Cloud,
            );
            providers.update(cx, |v, _| v.rows = vec![embed_row]);
            let mut search_only_cfg = Config::default();
            search_only_cfg.profile.text_embedding = "remote-embed".into();
            search_only_cfg.providers.insert(
                "remote-embed".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at,
                    base_url: Some("https://api.example.com/v1".into()),
                    model: Some("embed-1".into()),
                    ..Default::default()
                },
            );
            assert_eq!(
                cloud_ai_privacy(&search_only_cfg, providers.read(cx)).1,
                crate::state::SettingsPage::SpeechModels
            );
            assert_eq!(
                cloud_ai_privacy(&cfg, providers.read(cx)).1,
                crate::state::SettingsPage::SummariesAndAi
            );

            // Neon M1 / Opus m-2: loading or error never misclassifies config-only rows as On.
            let mut mixed_cfg = Config::default();
            mixed_cfg.profile.text_embedding = "off".into();
            mixed_cfg.providers.insert(
                "remote-embed".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at,
                    base_url: Some("https://api.example.com/v1".into()),
                    model: Some("embed-1".into()),
                    ..Default::default()
                },
            );
            mixed_cfg.providers.insert(
                "remote-unconfigured".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at,
                    base_url: None,
                    model: None,
                    ..Default::default()
                },
            );
            providers.update(cx, |v, _| {
                v.loaded = false;
                v.error = None;
                v.rows = Vec::new();
            });
            assert_eq!(
                cloud_ai_privacy(&mixed_cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Loading
            );
            providers.update(cx, |v, _| {
                v.error = Some(ProviderCause::Label(Key::FeedbackCauseCanceled))
            });
            assert_eq!(
                cloud_ai_privacy(&mixed_cfg, providers.read(cx)).0,
                CloudAiPrivacyState::Unknown
            );
            assert_eq!(
                cloud_ai_privacy(&search_only_cfg, providers.read(cx)).1,
                crate::state::SettingsPage::SummariesAndAi
            );
        });
    }

    fn write_models_file(dir: &Path, json: serde_json::Value) {
        std::fs::write(dir.join("models.json"), json.to_string()).unwrap();
    }

    #[gpui::test]
    fn default_summary_card_states_model_picker_and_refresh(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "cli-a".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("https://llm.example.test/v1".into()),
                model: Some("pinned-legacy".into()),
                ..Default::default()
            },
        );
        // profile.llm points to a disabled provider -> none_selected attention state.
        config.profile.llm = vec!["disabled-c".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "cli-a", "name": "CLI Alpha", "runtime": "agent-cli", "purpose": "llm",
             "enabled": true, "consented": true, "detection": {"status": "ready"},
             "consent_text": "Terms A.", "has_key": null},
            {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http", "purpose": "llm",
             "enabled": true, "consented": true, "origin": "https://llm.example.test",
             "consent_text": "Terms B.", "has_key": true}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let cli = synthetic_providers_cli(dir.path(), &paths.data_dir);
        std::fs::write(dir.path().join("providers.json"), list_payload.to_string()).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({
                "source": "cli",
                "default_resolved": "alpha-v1",
                "models": [
                    {"id": "alpha", "name": "Alpha", "default": true, "resolved": "alpha-v1"},
                    {"id": "beta", "name": "Beta", "default": false, "resolved": null}
                ]
            }),
        );
        config.save(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state =
            cx.new(|cx| AppState::new(cli.into_init(paths.clone(), config.clone(), library), cx));

        let (view, window) = providers_root(cx, state.clone());
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);

        // None-selected attention state when profile.llm excludes all enabled providers.
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("provider-default-none-hint")).1,
                "Automatic summaries won't run until a default provider is chosen."
            );
            let snapshots = gpui::base::test_support::snapshots(window);
            let model_combo = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-default-model")
                })
                .unwrap();
            assert_eq!(model_combo.disabled(), Some(true));
        });

        // Activate cli-a as default -> loads models & shows Last run hint.
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            cfg.profile.llm = vec!["cli-a".into(), "http-b".into()];
            cfg.save(&paths.data_dir).unwrap();
            s.set_config(cfg, cx);
        });
        visual.run_until_parked();
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("provider-default-none-hint").is_empty());
            assert_eq!(
                tree.read(tree.find("provider-default-last-run")).1,
                "Last run: alpha-v1"
            );
        });
        assert!(args_log(dir.path()).contains("providers models cli-a"));

        // Selecting a listed model runs `providers set-model cli-a --model beta`.
        view.update_in(&mut visual, |this, window, cx| {
            this.select_default_model("cli-a", "beta", window, cx);
        });
        // Keep disk config in sync with simulated `set-model` before `reload_config`.
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            cfg.providers.get_mut("cli-a").unwrap().model = Some("beta".into());
            cfg.save(&paths.data_dir).unwrap();
            s.set_config(cfg, cx);
        });
        visual.run_until_parked();
        assert!(args_log(dir.path()).contains("providers set-model cli-a --model beta"));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("provider-default-last-run").is_empty());
        });

        // Selecting Provider default runs `--default`.
        view.update_in(&mut visual, |this, window, cx| {
            this.select_default_model("cli-a", MODEL_CHOICE_DEFAULT, window, cx);
        });
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            cfg.providers.get_mut("cli-a").unwrap().model = None;
            cfg.save(&paths.data_dir).unwrap();
            s.set_config(cfg, cx);
        });
        visual.run_until_parked();
        assert!(args_log(dir.path()).contains("providers set-model cli-a --default"));

        // Refresh clears cache & re-fetches with source == "none" hint.
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "none", "models": []}),
        );
        click(&mut visual, "provider-default-models-refresh", Role::Button);
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("provider-default-models-source-note"))
                    .1,
                "This provider doesn't list models here; type a model name if you want to pin one."
            );
        });

        // Switch default to HTTP provider: omits Provider default & includes Configured model (pinned-legacy).
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            cfg.profile.llm = vec!["http-b".into(), "cli-a".into()];
            cfg.save(&paths.data_dir).unwrap();
            s.set_config(cfg, cx);
        });
        visual.run_until_parked();
        click(&mut visual, "provider-default-model", Role::ComboBox);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let item_labels: Vec<_> = tree
                .nodes
                .iter()
                .filter(|n| n.role == "ListItem")
                .map(|n| n.name.as_str())
                .collect();
            assert!(!item_labels.contains(&"Provider default"));
            assert!(item_labels.contains(&"Configured model (pinned-legacy)"));
            assert!(item_labels.contains(&"Other…"));
        });
        visual.simulate_keystrokes("escape");

        // Disable all providers -> empty state.
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            for p in cfg.providers.values_mut() {
                p.enabled = false;
                p.consented_at = None;
            }
            s.set_config(cfg, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("provider-default-empty")).1,
                "Turn on an AI provider below first."
            );
        });
    }

    #[gpui::test]
    fn default_summary_other_model_flow_and_stale_generation_guard(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "cli-a".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.providers.insert(
            "cli-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.profile.llm = vec!["cli-a".into(), "cli-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "cli-a", "name": "CLI Alpha", "runtime": "agent-cli", "purpose": "llm",
             "enabled": true, "consented": true, "detection": {"status": "ready"},
             "consent_text": "Terms A.", "has_key": null},
            {"id": "cli-b", "name": "CLI Beta", "runtime": "agent-cli", "purpose": "llm",
             "enabled": true, "consented": true, "detection": {"status": "ready"},
             "consent_text": "Terms B.", "has_key": null}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let log = dir.path().join("args.log");
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let fail_set_model = dir.path().join("fail-set-model");
        std::fs::write(&list_path, list_payload.to_string()).unwrap();
        std::fs::write(
            &models_path,
            serde_json::json!({"source": "cli", "models": [{"id": "stale-1"}]}).to_string(),
        )
        .unwrap();
        config.save(&paths.data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let log = log.clone();
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let fail_set_model = fail_set_model.clone();
            move |req, _| {
                crate::test_support::append_log_line(&log, &req.full_joined());
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "models" {
                    let bytes = std::fs::read(&models_path).unwrap();
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                if second == "set-model" && fail_set_model.is_file() {
                    return Err(crate::jobs::CliError::answered(
                        "io",
                        "synthetic write refusal",
                    ));
                }
                let bytes = std::fs::read(&list_path).unwrap();
                crate::test_support::cli_result_raw(0, &bytes)
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (view, window) = providers_root(cx, state.clone());
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);

        // Stale generation reply is dropped: bump generation before first finishes.
        std::fs::write(
            &models_path,
            serde_json::json!({"source": "cli", "models": [{"id": "fresh-2"}]}).to_string(),
        )
        .unwrap();
        view.update_in(&mut visual, |this, _, cx| {
            this.fetch_models("cli-a".into(), cx);
        });
        std::fs::write(
            &models_path,
            serde_json::json!({"source": "cli", "models": [{"id": "newest-3"}]}).to_string(),
        )
        .unwrap();
        view.update_in(&mut visual, |this, _, cx| {
            this.refresh_default_models(cx);
        });
        visual.run_until_parked();
        view.read_with(cx, |this, cx| {
            assert!(this.models_loading_for.is_none());
            let key = model_cache_key("cli-a", this.state.read(cx).config());
            let list = this.state.read(cx).model_list(&key).unwrap();
            assert_eq!(list.models[0].id, "newest-3");
        });

        // Escape closes Other… and returns focus to the model picker.
        view.update_in(&mut visual, |this, window, cx| {
            this.open_other_model("cli-a".into(), window, cx);
        });
        draw(&mut visual);
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let this = view.read(cx);
            assert!(this.other_model.is_none());
            assert!(
                this.default_model_picker_focus
                    .borrow()
                    .as_ref()
                    .expect("model picker focus captured")
                    .is_focused(window)
            );
        });

        // Open Other… -> invalid model keeps draft and shows inline error.
        view.update_in(&mut visual, |this, window, cx| {
            this.open_other_model("cli-a".into(), window, cx);
        });
        draw(&mut visual);
        click(&mut visual, "provider-default-other-use", Role::Button);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("provider-default-other-error")).1,
                "Enter a valid model name."
            );
        });

        // Valid name but failed CLI save keeps draft and shows failure.
        std::fs::write(&fail_set_model, b"1").unwrap();
        view.update_in(&mut visual, |this, window, cx| {
            this.other_model
                .as_ref()
                .unwrap()
                .input
                .update(cx, |i, cx| i.set_value("custom-v2", window, cx));
        });
        click(&mut visual, "provider-default-other-use", Role::Button);
        visual.run_until_parked();
        view.read_with(cx, |this, cx| {
            let draft = this.other_model.as_ref().expect("draft kept on failure");
            assert_eq!(draft.input.read(cx).value(), "custom-v2");
            for locale in Locale::ALL {
                assert!(
                    draft
                        .error
                        .as_ref()
                        .unwrap()
                        .text_in(locale)
                        .starts_with(i18n::t_in(locale, Key::SettingsProvidersModelSaveFailed))
                );
            }
        });

        // Clear failure -> succeeds, closes draft, and returns focus to the model picker.
        std::fs::remove_file(&fail_set_model).unwrap();
        click(&mut visual, "provider-default-other-use", Role::Button);
        visual.run_until_parked();
        assert!(args_log(dir.path()).contains("providers set-model cli-a --model custom-v2"));
        visual.update(|window, cx| {
            let this = view.read(cx);
            assert!(this.other_model.is_none());
            assert_eq!(
                this.model_notice
                    .as_ref()
                    .map(|(id, notice)| (id.as_str(), provider_outcome(Locale::EnUs, notice))),
                Some(("cli-a", Ok("Model updated.".to_owned())))
            );
            assert!(
                this.default_model_picker_focus
                    .borrow()
                    .as_ref()
                    .expect("model picker focus captured")
                    .is_focused(window)
            );
        });

        // Mid-save input edit is preserved across Ok(_) and input renders disabled while saving.
        view.update_in(&mut visual, |this, window, cx| {
            this.open_other_model("cli-a".into(), window, cx);
            this.other_model
                .as_ref()
                .unwrap()
                .input
                .update(cx, |i, cx| i.set_value("custom-v3", window, cx));
            this.submit_other_model(window, cx);
        });
        draw(&mut visual);
        visual.update(|window, cx| {
            let input = {
                let draft = view
                    .read(cx)
                    .other_model
                    .as_ref()
                    .expect("draft while saving");
                assert!(draft.saving);
                draft.input.clone()
            };
            let snapshots = gpui::base::test_support::snapshots(window);
            let use_btn = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-default-other-use")
                })
                .expect("use button snapshot");
            assert_eq!(use_btn.disabled(), Some(true));
            let cancel_btn = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-default-other-cancel")
                })
                .expect("cancel button snapshot");
            assert_eq!(cancel_btn.disabled(), Some(true));
            input.update(cx, |i, cx| i.set_value("custom-v4", window, cx));
        });
        visual.run_until_parked();
        view.read_with(cx, |this, cx| {
            let draft = this
                .other_model
                .as_ref()
                .expect("draft with mid-save edits must stay open");
            assert!(!draft.saving);
            assert_eq!(draft.input.read(cx).value(), "custom-v4");
        });

        // Switching provider while Other… is open reconciles & drops stale draft.
        view.update_in(&mut visual, |this, window, cx| {
            this.open_other_model("cli-a".into(), window, cx);
        });
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            cfg.profile.llm = vec!["cli-b".into(), "cli-a".into()];
            s.set_config(cfg, cx);
        });
        visual.run_until_parked();
        view.read_with(cx, |this, _| {
            assert!(this.other_model.is_none());
        });
    }

    #[gpui::test]
    fn http_key_change_invalidates_model_cache_and_error_and_list_error_hides_default_card(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("gpt-4o-mini".into()),
                ..Default::default()
            },
        );
        config.profile.llm = vec!["http-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
             "purpose": "llm", "enabled": true, "consented": true,
             "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
             "has_key": true, "detection": {"status": "ready"}}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let fail_list = dir.path().join("fail-list");
        let fail_models = dir.path().join("fail-models");
        std::fs::write(&list_path, list_payload.to_string()).unwrap();
        std::fs::write(&fail_list, b"1").unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "old-key-model"}]}),
        );
        config.save(&paths.data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let fail_list = fail_list.clone();
            let fail_models = fail_models.clone();
            move |req, _| {
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "list" && fail_list.is_file() {
                    return Err(crate::jobs::CliError::answered(
                        "io",
                        "synthetic list error",
                    ));
                }
                if second == "models" {
                    if fail_models.is_file() {
                        return Err(crate::jobs::CliError::answered("io", "401 invalid API key"));
                    }
                    let bytes = std::fs::read(&models_path).unwrap();
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                let bytes = std::fs::read(&list_path).unwrap();
                crate::test_support::cli_result_raw(0, &bytes)
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (view, window) = providers_root(cx, state.clone());
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);

        // Failed initial `providers list` hides Default for summaries (avoids false "turn on below" flash).
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("providers-error");
            assert!(tree.all("provider-default-heading").is_empty());
        });

        // Recover `providers list` -> loads `old-key-model`.
        std::fs::remove_file(&fail_list).unwrap();
        view.update_in(&mut visual, |this, _, cx| {
            this.reload(cx);
        });
        visual.run_until_parked();
        view.read_with(cx, |this, cx| {
            let key = model_cache_key("http-b", this.state.read(cx).config());
            assert_eq!(
                this.state.read(cx).model_list(&key).unwrap().models[0].id,
                "old-key-model"
            );
        });

        // Update the API key with unchanged base_url & model -> invalidates cache & fetches new list.
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "new-key-model"}]}),
        );
        view.update_in(&mut visual, |this, window, cx| {
            this.type_api_key("http-b", "sk-fresh-123", window, cx);
            this.save_http_form(window, cx);
        });
        visual.run_until_parked();
        view.read_with(cx, |this, cx| {
            let key = model_cache_key("http-b", this.state.read(cx).config());
            assert!(this.models_error.is_none());
            assert_eq!(
                this.state.read(cx).model_list(&key).unwrap().models[0].id,
                "new-key-model"
            );
        });

        // Auth failure caches models_error -> `save_http_form` with a new key clears error & reloads.
        std::fs::write(&fail_models, b"1").unwrap();
        view.update_in(&mut visual, |this, _, cx| {
            this.refresh_default_models(cx);
        });
        visual.run_until_parked();
        view.read_with(cx, |this, _| {
            assert!(this.models_error.is_some());
        });

        std::fs::remove_file(&fail_models).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "recovered-model"}]}),
        );
        view.update_in(&mut visual, |this, window, cx| {
            let row = this.rows[0].clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
            this.http_form
                .as_ref()
                .unwrap()
                .key
                .update(cx, |i, cx| i.set_value("sk-recovered", window, cx));
            this.save_http_form(window, cx);
        });
        visual.run_until_parked();
        view.read_with(cx, |this, cx| {
            let key = model_cache_key("http-b", this.state.read(cx).config());
            assert!(this.models_error.is_none());
            assert_eq!(
                this.state.read(cx).model_list(&key).unwrap().models[0].id,
                "recovered-model"
            );
        });
    }

    #[gpui::test]
    fn model_saving_blocks_provider_switch_and_other_submit_and_prefer_shows_card_feedback(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "cli-a".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.providers.insert(
            "cli-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.profile.llm = vec!["cli-a".into(), "cli-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "cli-a", "name": "CLI Alpha", "runtime": "agent-cli", "purpose": "llm",
             "enabled": true, "consented": true, "detection": {"status": "ready"},
             "consent_text": "Terms A.", "has_key": null},
            {"id": "cli-b", "name": "CLI Beta", "runtime": "agent-cli", "purpose": "llm",
             "enabled": true, "consented": true, "detection": {"status": "ready"},
             "consent_text": "Terms B.", "has_key": null}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let cli = synthetic_providers_cli(dir.path(), &paths.data_dir);
        std::fs::write(dir.path().join("providers.json"), list_payload.to_string()).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "cli", "models": [{"id": "alpha"}, {"id": "beta"}]}),
        );
        config.save(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (view, window) = providers_root(cx, state.clone());
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);

        // `prefer()` reports its outcome directly inside Default for summaries (without duplicating it on the row).
        view.update_in(&mut visual, |this, _, cx| {
            this.prefer("cli-b".into(), cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("provider-default-prefer-result")).1,
                "CLI Beta is now used for automatic summaries."
            );
            assert!(tree.all("provider-consent-result-cli-b").is_empty());
        });

        // Switch active back to cli-a (excluding cli-b so cli-b shows `Use for automatic summaries`),
        // verify stale prefer_notice cleared, then start a model save and inspect in-flight gating.
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            cfg.profile.llm = vec!["cli-a".into()];
            s.set_config(cfg, cx);
        });
        visual.run_until_parked();

        view.update_in(&mut visual, |this, window, cx| {
            this.select_default_model("cli-a", "alpha", window, cx);
            assert!(this.model_saving.is_some());
        });
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("provider-default-prefer-result").is_empty());
            assert_eq!(
                tree.read(tree.find("provider-default-model-saving")).1,
                "Saving…"
            );
            let snapshots = gpui::base::test_support::snapshots(window);
            for id in [
                "provider-default-provider",
                "provider-default-model",
                "provider-default-models-refresh",
                "provider-use-for-summaries-cli-b",
            ] {
                let snap = snapshots
                    .iter()
                    .find(|n| n.path().last().is_some_and(|p| p.to_string() == id))
                    .unwrap_or_else(|| panic!("missing snapshot for {id}"));
                assert_eq!(
                    snap.disabled(),
                    Some(true),
                    "{id} must be disabled while saving"
                );
            }
        });

        // External switch to cli-b during cli-a's in-flight save keeps controls gated and drops B's picks.
        state.update(cx, |s, cx| {
            let mut cfg = s.config().clone();
            cfg.profile.llm = vec!["cli-b".into(), "cli-a".into()];
            s.set_config(cfg, cx);
        });
        draw(&mut visual);
        view.update_in(&mut visual, |this, window, cx| {
            this.select_default_model("cli-b", "beta", window, cx);
            this.open_other_model("cli-b".into(), window, cx);
            assert!(this.other_model.is_none());
        });

        visual.run_until_parked();
        let log = args_log(dir.path());
        assert!(log.contains("providers set-model cli-a --model alpha"));
        assert!(!log.contains("set-model cli-b"));
        visual.update(|window, cx| {
            assert!(view.read(cx).model_saving.is_none());
            let snapshots = gpui::base::test_support::snapshots(window);
            for id in ["provider-default-provider", "provider-default-model"] {
                let snap = snapshots
                    .iter()
                    .find(|n| n.path().last().is_some_and(|p| p.to_string() == id))
                    .unwrap();
                assert_ne!(snap.disabled(), Some(true), "{id} should unlock after save");
            }
        });
    }

    #[gpui::test]
    fn http_setup_is_blocked_during_model_save(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("old-model".into()),
                ..Default::default()
            },
        );
        config.profile.llm = vec!["http-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
             "purpose": "llm", "enabled": true, "consented": true,
             "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
             "has_key": true, "detection": {"status": "ready"}}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let cli = synthetic_providers_cli(dir.path(), &paths.data_dir);
        std::fs::write(dir.path().join("providers.json"), list_payload.to_string()).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "old-model"}, {"id": "new-model"}]}),
        );
        config.save(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (view, window) = providers_root(cx, state);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);

        view.update_in(&mut visual, |this, window, cx| {
            this.select_default_model("http-b", "new-model", window, cx);
            assert!(this.is_saving_model_for("http-b"));
            let row = this.rows[0].clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
            assert!(
                this.http_form.is_none(),
                "HTTP setup dialog must not open while a model save for http-b is in flight"
            );
        });
        draw(&mut visual);
        visual.update(|window, _| {
            let snapshots = gpui::base::test_support::snapshots(window);
            let setup_btn = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-key-http-b")
                })
                .expect("provider-key-http-b snapshot");
            assert_eq!(setup_btn.disabled(), Some(true));
        });

        visual.run_until_parked();
        let log = args_log(dir.path());
        assert!(log.contains("providers set-model http-b --model new-model"));
        assert!(!log.contains("providers configure"));
        visual.update(|window, cx| {
            assert!(!view.read(cx).is_saving_model_for("http-b"));
            let snapshots = gpui::base::test_support::snapshots(window);
            let setup_btn = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-key-http-b")
                })
                .expect("provider-key-http-b snapshot");
            assert_ne!(setup_btn.disabled(), Some(true));
        });
    }

    #[gpui::test]
    fn cross_view_api_key_change_invalidates_settings_model_error_and_inflight_fetch(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("gpt-4o-mini".into()),
                ..Default::default()
            },
        );
        config.profile.llm = vec!["http-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
             "purpose": "llm", "enabled": true, "consented": true,
             "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
             "has_key": true, "detection": {"status": "ready"}}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let fail_models = dir.path().join("fail-models");
        std::fs::write(&list_path, list_payload.to_string()).unwrap();
        std::fs::write(&fail_models, b"1").unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "pre-key-stale"}]}),
        );
        config.save(&paths.data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let fail_models = fail_models.clone();
            move |req, _| {
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "models" {
                    if fail_models.is_file() {
                        return Err(crate::jobs::CliError::answered("io", "401 invalid API key"));
                    }
                    let bytes = std::fs::read(&models_path).unwrap();
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                let bytes = std::fs::read(&list_path).unwrap();
                crate::test_support::cli_result_raw(0, &bytes)
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (settings_view, window) = providers_root(cx, state.clone());
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let setup_view = visual
            .update(|_, cx| cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::Llm, cx)));
        draw(&mut visual);

        // Settings caches 401 failure on initial load.
        settings_view.read_with(cx, |this, _| {
            assert!(this.models_error.is_some());
        });

        // Setup updates the API key -> shared revision clears Settings' stale error and fetches fresh models.
        std::fs::remove_file(&fail_models).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "fresh-after-setup-key"}]}),
        );
        setup_view.update_in(&mut visual, |view, window, cx| {
            view.type_api_key("http-b", "sk-from-setup", window, cx);
            view.save_http_form(window, cx);
        });
        visual.run_until_parked();
        settings_view.read_with(cx, |this, cx| {
            let key = model_cache_key("http-b", this.state.read(cx).config());
            assert!(this.models_error.is_none());
            assert_eq!(
                this.state.read(cx).model_list(&key).unwrap().models[0].id,
                "fresh-after-setup-key"
            );
        });

        // An in-flight pre-key fetch in Settings is dropped when Setup invalidates the provider.
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "pre-key-stale"}]}),
        );
        settings_view.update_in(&mut visual, |this, _, cx| {
            this.fetch_models("http-b".into(), cx);
        });
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "post-key-fresh"}]}),
        );
        state.update(cx, |s, cx| {
            s.invalidate_model_lists_for_provider_if("http-b", true, cx);
        });
        visual.run_until_parked();
        settings_view.read_with(cx, |this, cx| {
            let key = model_cache_key("http-b", this.state.read(cx).config());
            assert_eq!(
                this.state.read(cx).model_list(&key).unwrap().models[0].id,
                "post-key-fresh"
            );
        });

        // Settings closes while it reads the list; a meeting reads a newer one first.
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "older-late-answer"}]}),
        );
        settings_view.update_in(&mut visual, |this, _, cx| {
            this.fetch_models("http-b".into(), cx);
            this.set_hidden(true);
        });
        let key = state.read_with(cx, |s, _| model_cache_key("http-b", s.config()));
        state.update(cx, |s, cx| {
            let newer =
                serde_json::json!({"source": "api", "models": [{"id": "newer-in-meeting"}]});
            s.cache_model_list(key.clone(), parse_model_list(&newer).unwrap(), cx);
        });
        visual.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(s.model_list(&key).unwrap().models[0].id, "newer-in-meeting");
        });
    }

    #[gpui::test]
    fn cross_window_http_setup_preserves_newer_model_and_shares_write_lock(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("model-a".into()),
                ..Default::default()
            },
        );
        config.profile.llm = vec!["http-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
             "purpose": "llm", "enabled": true, "consented": true,
             "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
             "has_key": true, "detection": {"status": "ready"}}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let data_dir = paths.data_dir.clone();
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let log_path = dir.path().join("args.log");
        let stdin_path = dir.path().join("stdin.bin");
        std::fs::write(&list_path, list_payload.to_string()).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "model-a"}, {"id": "model-b"}]}),
        );
        config.save(&data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let log_path = log_path.clone();
            let stdin_path = stdin_path.clone();
            let data_dir = data_dir.clone();
            move |req, _| {
                crate::test_support::append_log_line(&log_path, &req.full_joined());
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                match second {
                    "models" => {
                        let bytes = std::fs::read(&models_path).unwrap();
                        crate::test_support::cli_result_raw(0, &bytes)
                    }
                    "set-model" => {
                        let id = words[2].to_string();
                        let model_ix = words
                            .iter()
                            .position(|w| w.as_ref() == "--model")
                            .expect("--model flag");
                        let model = words[model_ix + 1].to_string();
                        let mut cfg = Config::load(&data_dir).unwrap();
                        cfg.providers.get_mut(&id).unwrap().model = Some(model);
                        cfg.save(&data_dir).unwrap();
                        crate::test_support::cli_result_raw(0, b"{}")
                    }
                    "configure" => {
                        let id = words[2].to_string();
                        let url_ix = words
                            .iter()
                            .position(|w| w.as_ref() == "--base-url")
                            .expect("--base-url flag");
                        let model_ix = words
                            .iter()
                            .position(|w| w.as_ref() == "--model")
                            .expect("--model flag");
                        let mut cfg = Config::load(&data_dir).unwrap();
                        let entry = cfg.providers.entry(id).or_default();
                        entry.base_url = Some(words[url_ix + 1].to_string());
                        entry.model = Some(words[model_ix + 1].to_string());
                        cfg.save(&data_dir).unwrap();
                        crate::test_support::cli_result_raw(0, b"{}")
                    }
                    "set-key" => {
                        std::fs::write(&stdin_path, req.stdin.unwrap_or_default()).unwrap();
                        crate::test_support::cli_result_raw(0, b"{}")
                    }
                    _ => {
                        let bytes = std::fs::read(&list_path).unwrap();
                        crate::test_support::cli_result_raw(0, &bytes)
                    }
                }
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (settings_view, settings_window) = providers_root(cx, state.clone());
        let mut settings_visual = gpui::VisualTestContext::from_window(settings_window.into(), cx);
        let mut setup_entity = None;
        let setup_window = cx.add_window(|window, cx| {
            let view =
                cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::Llm, cx).in_setup());
            setup_entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let setup_view = setup_entity.unwrap();
        setup_view.update(cx, |v, cx| v.reload(cx));
        cx.run_until_parked();
        let mut setup_visual = gpui::VisualTestContext::from_window(setup_window.into(), cx);
        draw(&mut settings_visual);
        draw(&mut setup_visual);

        // Open HTTP setup form in Setup window (`model-a` captured as baseline),
        // then start saving `model-b` in Settings window.
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            let row = this.rows[0].clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
            this.http_form
                .as_ref()
                .unwrap()
                .key
                .update(cx, |i, cx| i.set_value("sk-key-only", window, cx));
        });
        draw(&mut setup_visual);

        settings_view.update_in(&mut settings_visual, |this, window, cx| {
            this.select_default_model("http-b", "model-b", window, cx);
        });
        assert!(state.read_with(cx, |s, _| s.is_provider_writing("http-b")));
        draw(&mut setup_visual);
        setup_visual.update(|window, cx| {
            let snapshots = gpui::base::test_support::snapshots(window);
            for id in ["provider-key-http-b", "provider-setup-save"] {
                let snap = snapshots
                    .iter()
                    .find(|n| n.path().last().is_some_and(|p| p.to_string() == id))
                    .unwrap_or_else(|| panic!("missing snapshot for {id}"));
                assert_eq!(
                    snap.disabled(),
                    Some(true),
                    "{id} must disable while another window writes http-b"
                );
            }
            // Programmatic save in Setup is also blocked during Settings write.
            setup_view.update(cx, |this, cx| {
                this.save_http_form(window, cx);
                assert!(this.http_form.is_some());
            });
        });

        // Finish Settings save -> `model-b` is now saved and shared lock clears.
        cx.run_until_parked();
        assert!(!state.read_with(cx, |s, _| s.is_provider_writing("http-b")));
        assert_eq!(
            state
                .read_with(cx, |s, _| s
                    .config()
                    .provider("http-b")
                    .unwrap()
                    .model
                    .clone())
                .as_deref(),
            Some("model-b")
        );
        draw(&mut setup_visual);
        setup_visual.update(|window, _| {
            let snapshots = gpui::base::test_support::snapshots(window);
            let save_btn = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-setup-save")
                })
                .unwrap();
            assert_ne!(save_btn.disabled(), Some(true));
        });

        // Submit Setup's stale form (which still holds `model-a` in its model field)
        // with only an API key typed -> only `set-key` runs, `configure` is skipped, `model-b` stays.
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        let log = args_log(dir.path());
        assert!(log.contains("providers set-key http-b"));
        assert!(!log.contains("providers configure"));
        assert_eq!(
            state
                .read_with(cx, |s, _| s
                    .config()
                    .provider("http-b")
                    .unwrap()
                    .model
                    .clone())
                .as_deref(),
            Some("model-b")
        );

        // Open fresh HTTP form in Setup (`model-b` baseline), switch Settings back to `model-a`,
        // then edit ONLY server address in Setup -> `configure` submits live `model-a`, not stale `model-b`.
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            let row = this.rows[0].clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
        });
        settings_view.update_in(&mut settings_visual, |this, window, cx| {
            this.select_default_model("http-b", "model-a", window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            state
                .read_with(cx, |s, _| s
                    .config()
                    .provider("http-b")
                    .unwrap()
                    .model
                    .clone())
                .as_deref(),
            Some("model-a")
        );

        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            this.http_form
                .as_ref()
                .unwrap()
                .address
                .update(cx, |i, cx| {
                    i.set_value("http://127.0.0.1:11435/v1".to_owned(), window, cx)
                });
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        let log = args_log(dir.path());
        assert!(log.contains(
            "providers configure http-b --base-url http://127.0.0.1:11435/v1 --model model-a"
        ));
        assert_eq!(
            state
                .read_with(cx, |s, _| s
                    .config()
                    .provider("http-b")
                    .unwrap()
                    .model
                    .clone())
                .as_deref(),
            Some("model-a")
        );
    }

    #[gpui::test]
    fn closing_setup_mid_key_save_still_invalidates_settings_models_and_releases_lock(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("gpt-4o-mini".into()),
                ..Default::default()
            },
        );
        config.profile.llm = vec!["http-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
             "purpose": "llm", "enabled": true, "consented": true,
             "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
             "has_key": true, "detection": {"status": "ready"}}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let fail_models = dir.path().join("fail-models");
        std::fs::write(&list_path, list_payload.to_string()).unwrap();
        std::fs::write(&fail_models, b"1").unwrap();
        config.save(&paths.data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let fail_models = fail_models.clone();
            move |req, _| {
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "models" {
                    if fail_models.is_file() {
                        return Err(crate::jobs::CliError::answered("io", "401 invalid API key"));
                    }
                    let bytes = std::fs::read(&models_path).unwrap();
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                let bytes = std::fs::read(&list_path).unwrap();
                crate::test_support::cli_result_raw(0, &bytes)
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (settings_view, window) = providers_root(cx, state.clone());
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);
        settings_view.read_with(cx, |this, _| {
            assert!(this.models_error.is_some());
        });
        let initial_rev = state.read_with(cx, |s, _| s.model_list_revision("http-b"));

        let setup_view = visual.update(|_, cx| {
            cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::Llm, cx).in_setup())
        });
        setup_view.update_in(&mut visual, |view, window, cx| {
            view.type_api_key("http-b", "sk-after-close", window, cx);
            view.save_http_form(window, cx);
        });
        assert!(state.read_with(cx, |s, _| s.is_provider_writing("http-b")));

        // Swap to valid models for the reload, then close/drop the Setup view before the CLI completes.
        std::fs::remove_file(&fail_models).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "fresh-after-drop"}]}),
        );
        let weak = setup_view.downgrade();
        drop(setup_view);
        cx.update(|_| {});
        assert!(
            weak.upgrade().is_none(),
            "Setup view must be released before completion"
        );

        visual.run_until_parked();
        assert!(!state.read_with(cx, |s, _| s.is_provider_writing("http-b")));
        assert!(
            state.read_with(cx, |s, _| s.model_list_revision("http-b")) > initial_rev,
            "key invalidation must still bump shared revision when Setup closes early"
        );
        settings_view.read_with(cx, |this, cx| {
            let key = model_cache_key("http-b", this.state.read(cx).config());
            assert!(this.models_error.is_none());
            assert_eq!(
                this.state.read(cx).model_list(&key).unwrap().models[0].id,
                "fresh-after-drop"
            );
        });
    }

    #[gpui::test]
    fn setup_prefer_shows_row_feedback_and_running_op_blocks_model_save(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "cli-a".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.providers.insert(
            "cli-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.profile.llm = vec!["cli-a".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "cli-a", "name": "CLI Alpha", "runtime": "agent-cli", "purpose": "llm",
             "enabled": true, "consented": true, "detection": {"status": "ready"},
             "consent_text": "Terms A.", "has_key": null},
            {"id": "cli-b", "name": "CLI Beta", "runtime": "agent-cli", "purpose": "llm",
             "enabled": true, "consented": true, "detection": {"status": "ready"},
             "consent_text": "Terms B.", "has_key": null}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let log_path = dir.path().join("args.log");
        std::fs::write(&list_path, list_payload.to_string()).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "cli", "models": [{"id": "alpha"}, {"id": "beta"}]}),
        );
        config.save(&paths.data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let log_path = log_path.clone();
            move |req, _| {
                crate::test_support::append_log_line(&log_path, &req.full_joined());
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "prefer" {
                    return Err(crate::jobs::CliError::answered("io", "prefer failed"));
                }
                if second == "models" {
                    let bytes = std::fs::read(&models_path).unwrap();
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                let bytes = std::fs::read(&list_path).unwrap();
                crate::test_support::cli_result_raw(0, &bytes)
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        // Part A: Setup (no default card) reports failed `prefer` on `ProviderControl::Consent`.
        cx.update(crate::ui::theme::init);
        let mut setup_entity = None;
        let setup_window = cx.add_window(|window, cx| {
            let view =
                cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::Llm, cx).in_setup());
            setup_entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let setup_view = setup_entity.unwrap();
        setup_view.update(cx, |v, cx| v.reload(cx));
        cx.run_until_parked();
        let mut setup_visual = gpui::VisualTestContext::from_window(setup_window.into(), cx);
        setup_view.update_in(&mut setup_visual, |this, _, cx| {
            assert!(!this.shows_default_card());
            this.prefer("cli-b".into(), cx);
        });
        cx.run_until_parked();
        setup_visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (role, text) = tree.read(tree.find("provider-consent-result-cli-b"));
            assert_eq!(role, "Alert");
            assert_eq!(
                text,
                "Couldn't save the default provider. BroScribe couldn't read or write a file."
            );
        });

        // Part B: An in-flight `disable` on cli-a blocks model actions & disables pickers for cli-a.
        let (settings_view, settings_window) = providers_root(cx, state);
        let mut settings_visual = gpui::VisualTestContext::from_window(settings_window.into(), cx);
        draw(&mut settings_visual);

        settings_view.update_in(&mut settings_visual, |this, window, cx| {
            this.disable("cli-a".into(), cx);
            assert_eq!(this.running("cli-a"), [ProviderOp::Disable]);
            this.select_default_model("cli-a", "beta", window, cx);
            this.open_other_model("cli-a".into(), window, cx);
            this.refresh_default_models(cx);
            assert!(this.model_saving.is_none());
            assert!(this.other_model.is_none());
        });
        draw(&mut settings_visual);
        settings_visual.update(|window, _| {
            let snapshots = gpui::base::test_support::snapshots(window);
            let picker = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-default-model")
                })
                .unwrap();
            assert_eq!(picker.disabled(), Some(true));
        });

        cx.run_until_parked();
        assert!(!args_log(dir.path()).contains("providers set-model cli-a"));
    }

    #[gpui::test]
    fn stale_http_form_rejects_key_save_after_server_change_and_cross_window_key_refreshes_badges(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("model-a".into()),
                ..Default::default()
            },
        );
        config.profile.llm = vec!["http-b".into()];

        let list_payload = |has_key: bool| {
            serde_json::json!({"providers": [
                {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
                 "purpose": "llm", "enabled": true, "consented": true,
                 "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
                 "has_key": has_key, "detection": {"status": "ready"}}
            ]})
        };

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let data_dir = paths.data_dir.clone();
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let log_path = dir.path().join("args.log");
        let stdin_path = dir.path().join("stdin.bin");
        std::fs::write(&list_path, list_payload(false).to_string()).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "model-a"}, {"id": "model-b"}]}),
        );
        config.save(&data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let log_path = log_path.clone();
            let stdin_path = stdin_path.clone();
            let data_dir = data_dir.clone();
            move |req, _| {
                crate::test_support::append_log_line(&log_path, &req.full_joined());
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                match second {
                    "models" => {
                        let bytes = std::fs::read(&models_path).unwrap();
                        crate::test_support::cli_result_raw(0, &bytes)
                    }
                    "configure" => {
                        let id = words[2].to_string();
                        let url_ix = words
                            .iter()
                            .position(|w| w.as_ref() == "--base-url")
                            .expect("--base-url flag");
                        let model_ix = words
                            .iter()
                            .position(|w| w.as_ref() == "--model")
                            .expect("--model flag");
                        let mut cfg = Config::load(&data_dir).unwrap();
                        let entry = cfg.providers.entry(id).or_default();
                        entry.base_url = Some(words[url_ix + 1].to_string());
                        entry.model = Some(words[model_ix + 1].to_string());
                        cfg.save(&data_dir).unwrap();
                        crate::test_support::cli_result_raw(0, b"{}")
                    }
                    "set-key" => {
                        let id = words[2].to_string();
                        if let Some(origin_ix) =
                            words.iter().position(|w| w.as_ref() == "--expect-origin")
                        {
                            let expected = words[origin_ix + 1].as_ref();
                            let cfg = Config::load(&data_dir).unwrap();
                            let live_origin = cfg
                                .provider(&id)
                                .and_then(|p| p.base_url.as_deref())
                                .and_then(|u| {
                                    broscribe_core::provider_address::normalized_origin(u).ok()
                                });
                            if live_origin.as_deref() != Some(expected) {
                                return Err(crate::jobs::CliError::answered(
                                    "invalid_input",
                                    "The provider’s server changed. Check the address and try again.",
                                ));
                            }
                        }
                        std::fs::write(&stdin_path, req.stdin.unwrap_or_default()).unwrap();
                        std::fs::write(&list_path, list_payload(true).to_string()).unwrap();
                        crate::test_support::cli_result_raw(0, b"{}")
                    }
                    _ => {
                        let bytes = std::fs::read(&list_path).unwrap();
                        crate::test_support::cli_result_raw(0, &bytes)
                    }
                }
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (settings_view, settings_window) = providers_root(cx, state.clone());
        let mut settings_visual = gpui::VisualTestContext::from_window(settings_window.into(), cx);
        let mut setup_entity = None;
        let setup_window = cx.add_window(|window, cx| {
            let view =
                cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::Llm, cx).in_setup());
            setup_entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let setup_view = setup_entity.unwrap();
        setup_view.update(cx, |v, cx| v.reload(cx));
        cx.run_until_parked();
        let mut setup_visual = gpui::VisualTestContext::from_window(setup_window.into(), cx);
        draw(&mut settings_visual);
        draw(&mut setup_visual);

        // Open HTTP setup dialog in Setup window capturing baseline address `11434` and `model-a`.
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            let row = this.rows[0].clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
        });
        draw(&mut setup_visual);

        // Meanwhile in Settings window, change server address to `11435` and model to `model-b`.
        settings_view.update_in(&mut settings_visual, |this, window, cx| {
            let row = this.rows[0].clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
            let form = this.http_form.as_ref().unwrap();
            form.address.update(cx, |i, cx| {
                i.set_value("http://127.0.0.1:11435/v1".to_owned(), window, cx)
            });
            form.model
                .update(cx, |i, cx| i.set_value("model-b".to_owned(), window, cx));
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();

        // Return to Setup's stale dialog (still showing `11434`), type an API key, and attempt Save.
        // Must reject saving against the stale address, refresh the displayed address/model, keep the
        // dialog open and typed key intact, and announce the changed address.
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            this.http_form.as_ref().unwrap().key.update(cx, |i, cx| {
                i.set_value("sk-review-first".to_owned(), window, cx)
            });
            this.save_http_form(window, cx);
        });
        assert!(!args_log(dir.path()).contains("providers set-key"));
        setup_visual.update(|window, cx| {
            let this = setup_view.read(cx);
            let form = this.http_form.as_ref().expect("dialog stays open for review");
            assert_eq!(form.address.read(cx).value(), "http://127.0.0.1:11435/v1");
            assert_eq!(form.baseline_address, "http://127.0.0.1:11435/v1");
            assert_eq!(form.model.read(cx).value(), "model-b");
            assert_eq!(form.baseline_model, "model-b");
            assert_eq!(form.key.read(cx).value(), "sk-review-first");

            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let alerts = tree.all("provider-key-result-http-b");
            assert!(!alerts.is_empty());
            for node in alerts {
                assert_eq!(
                    tree.read(node),
                    (
                        "Alert",
                        "The server address changed in another window. Review the updated address and save again."
                    )
                );
            }
        });

        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            setup_visual.update(|_, cx| i18n::apply_locale(locale, cx));
            setup_visual.run_until_parked();
            setup_visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let title = i18n::fmt_in(
                    locale,
                    Key::SettingsProvidersSetupTitle,
                    &[("provider", "HTTP Beta")],
                );
                assert_eq!(tree.read(tree.find("provider-setup-title")).1, title);
                let alerts = tree.all("provider-key-result-http-b");
                assert!(!alerts.is_empty());
                assert!(alerts.iter().all(|node| tree.read(*node).1
                    == i18n::t_in(locale, Key::SettingsProvidersSetupAddressChanged)));
                assert!(
                    !tree
                        .nodes
                        .iter()
                        .any(|n| n.name.contains("sk-review-first"))
                );
                let form = setup_view.read(cx).http_form.as_ref().unwrap();
                assert_eq!(form.key.read(cx).value(), "sk-review-first");
                assert_eq!(form.model.read(cx).value(), "model-b");
            });
        }
        assert!(!args_log(dir.path()).contains("providers set-key"));
        // After reviewing the updated address, saving again stores the key without re-configuring
        // and updates key badges/controls in Settings automatically.
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        let log = args_log(dir.path());
        assert!(log.contains("providers set-key http-b --expect-origin http://127.0.0.1:11435"));
        assert_eq!(log.matches("providers configure ").count(), 1);
        setup_view.read_with(cx, |this, _| {
            assert!(this.http_form.is_none());
        });
        settings_visual.update(|window, cx| {
            assert_eq!(settings_view.read(cx).rows[0].has_key, Some(true));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("provider-key-delete-http-b");
        });

        // If on-disk config changes without AppState noticing first, key-only save sends the
        // reviewed `--expect-origin` and the CLI refuses to overwrite the secret.
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            let row = this.rows[0].clone();
            this.open_http_form(&row, cx.focus_handle(), window, cx);
            this.http_form.as_ref().unwrap().key.update(cx, |i, cx| {
                i.set_value("sk-stale-disk".to_owned(), window, cx)
            });
        });
        {
            let mut disk_cfg = Config::load(&data_dir).unwrap();
            disk_cfg.providers.get_mut("http-b").unwrap().base_url =
                Some("http://127.0.0.1:11436/v1".into());
            disk_cfg.save(&data_dir).unwrap();
        }
        setup_view.update_in(&mut setup_visual, |this, window, cx| {
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            std::fs::read_to_string(&stdin_path).unwrap().trim(),
            "sk-review-first"
        );
        setup_view.read_with(cx, |this, _| {
            assert!(
                this.result("http-b", ProviderControl::Key)
                    .is_some_and(|r| r.is_err())
            );
        });
        assert_eq!(
            state
                .read_with(cx, |s, _| {
                    s.config()
                        .provider("http-b")
                        .and_then(|p| p.base_url.clone())
                })
                .as_deref(),
            Some("http://127.0.0.1:11436/v1")
        );
    }

    #[gpui::test]
    fn failed_settings_model_refresh_keeps_shared_list_for_generate_panel(cx: &mut TestAppContext) {
        use crate::generation::GenerationTarget;
        use crate::ui::kit::dialog_gate::draw;
        use crate::views::generate::{GeneratePanel, ModelChoice};

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("alpha-1".into()),
                ..Default::default()
            },
        );
        config.profile.llm = vec!["http-b".into()];

        let list_payload = serde_json::json!({"providers": [
            {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
             "purpose": "llm", "enabled": true, "consented": true,
             "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
             "has_key": true, "provider_confirmation": "http-b-grant",
             "detection": {"status": "ready"}}
        ]});

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let list_path = dir.path().join("providers.json");
        let models_path = dir.path().join("models.json");
        let fail_models = dir.path().join("fail-models");
        std::fs::write(&list_path, list_payload.to_string()).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "alpha-1"}, {"id": "beta-2"}]}),
        );
        config.save(&paths.data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let list_path = list_path.clone();
            let models_path = models_path.clone();
            let fail_models = fail_models.clone();
            move |req, _| {
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "models" {
                    if fail_models.is_file() {
                        return Err(crate::jobs::CliError::answered(
                            "provider_failed",
                            "temporary server error",
                        ));
                    }
                    let bytes = std::fs::read(&models_path).unwrap();
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                let bytes = std::fs::read(&list_path).unwrap();
                crate::test_support::cli_result_raw(0, &bytes)
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let s = crate::views::person_picker::fixtures::seed(&library);
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        let (settings_view, settings_window) = providers_root(cx, state.clone());
        let mut settings_visual = gpui::VisualTestContext::from_window(settings_window.into(), cx);
        draw(&mut settings_visual);

        let panel_window = cx.add_window(|window, cx| {
            GeneratePanel::new(
                state.clone(),
                s.meeting,
                GenerationTarget::Summary,
                window,
                cx,
            )
        });
        panel_window
            .update(cx, |p, _, cx| p.ensure_loaded(cx))
            .unwrap();
        cx.run_until_parked();
        panel_window
            .update(cx, |p, _, cx| {
                p.choose_model(ModelChoice::Listed("alpha-1".into()), cx);
                assert!(p.can_generate());
            })
            .unwrap();

        // A failed Settings refresh keeps the shared list cached so GeneratePanel keeps both
        // options and an actionable Listed choice.
        std::fs::write(&fail_models, b"1").unwrap();
        settings_view.update_in(&mut settings_visual, |this, _, cx| {
            this.refresh_default_models(cx);
        });
        cx.run_until_parked();
        settings_view.read_with(cx, |this, cx| {
            assert!(this.models_error.is_some());
            let key = model_cache_key("http-b", this.state.read(cx).config());
            assert!(this.state.read(cx).model_list(&key).is_some());
        });
        panel_window
            .update(cx, |p, _, cx| {
                assert_eq!(p.choice(), Some(&ModelChoice::Listed("alpha-1".into())));
                assert!(p.can_generate());
                let list = p
                    .model_list(cx)
                    .expect("shared list preserved across failure");
                let ids: Vec<&str> = list.models.iter().map(|m| m.id.as_str()).collect();
                assert_eq!(ids, ["alpha-1", "beta-2"]);
            })
            .unwrap();

        // Once the refresh succeeds with a new list dropping `alpha-1`, Settings clears its error
        // and GeneratePanel reconciles away the removed selection.
        std::fs::remove_file(&fail_models).unwrap();
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "api", "models": [{"id": "beta-2"}]}),
        );
        settings_view.update_in(&mut settings_visual, |this, _, cx| {
            this.refresh_default_models(cx);
        });
        cx.run_until_parked();
        settings_view.read_with(cx, |this, _| {
            assert!(this.models_error.is_none());
        });
        panel_window
            .update(cx, |p, _, cx| {
                assert_eq!(p.choice(), None);
                assert!(!p.can_generate());
                let list = p.model_list(cx).expect("updated list propagated");
                let ids: Vec<&str> = list.models.iter().map(|m| m.id.as_str()).collect();
                assert_eq!(ids, ["beta-2"]);
            })
            .unwrap();
    }

    #[gpui::test]
    fn initial_reload_rechecks_key_revision_and_test_disables_row_prefer_button(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::ui::kit::dialog_gate::draw;

        let dir = tempfile::tempdir().unwrap();
        let consented_at = Some("2026-11-14T00:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        config.providers.insert(
            "http-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("model-a".into()),
                ..Default::default()
            },
        );
        config.providers.insert(
            "cli-a".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.providers.insert(
            "cli-b".into(),
            ProviderConfig {
                enabled: true,
                consented_at,
                ..Default::default()
            },
        );
        config.profile.llm = vec!["cli-a".into()];

        let list_payload = |has_key: bool| {
            serde_json::json!({"providers": [
                {"id": "http-b", "name": "HTTP Beta", "runtime": "openai-compatible-http",
                 "purpose": "llm", "enabled": true, "consented": true,
                 "origin": "http://127.0.0.1:11434", "consent_text": "Terms B.",
                 "has_key": has_key, "detection": {"status": "ready"}},
                {"id": "cli-a", "name": "CLI Alpha", "runtime": "agent-cli", "purpose": "llm",
                 "enabled": true, "consented": true, "detection": {"status": "ready"},
                 "consent_text": "Terms A.", "has_key": null},
                {"id": "cli-b", "name": "CLI Beta", "runtime": "agent-cli", "purpose": "llm",
                 "enabled": true, "consented": true, "detection": {"status": "ready"},
                 "consent_text": "Terms B.", "has_key": null}
            ]})
        };

        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let log_path = dir.path().join("args.log");
        let list_calls = Arc::new(AtomicUsize::new(0));
        let models_path = dir.path().join("models.json");
        write_models_file(
            dir.path(),
            serde_json::json!({"source": "cli", "models": [{"id": "alpha"}]}),
        );
        config.save(&paths.data_dir).unwrap();

        let cli = super::super::tests::TestCli::fake({
            let log_path = log_path.clone();
            let list_calls = list_calls.clone();
            let models_path = models_path.clone();
            move |req, _| {
                crate::test_support::append_log_line(&log_path, &req.full_joined());
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "models" {
                    let bytes = std::fs::read(&models_path).unwrap();
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                if second == "test" {
                    return crate::test_support::cli_result_raw(
                        0,
                        serde_json::json!({"ok": true}).to_string().as_bytes(),
                    );
                }
                let call = list_calls.fetch_add(1, Ordering::Relaxed);
                let payload = list_payload(call > 0);
                crate::test_support::cli_result_raw(0, payload.to_string().as_bytes())
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));

        // Part A: key invalidation while initial `reload` is still in flight triggers a follow-up reload.
        cx.update(crate::ui::theme::init);
        let mut settings_entity = None;
        let settings_window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::All, cx));
            settings_entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let settings_view = settings_entity.unwrap();
        settings_view.update(cx, |this, cx| {
            assert!(!this.is_loaded());
            this.reload(cx);
        });
        state.update(cx, |s, cx| {
            s.invalidate_model_lists_for_provider_if("http-b", true, cx);
        });
        cx.run_until_parked();
        assert!(list_calls.load(Ordering::Relaxed) >= 2);
        settings_view.read_with(cx, |this, _| {
            assert!(this.is_loaded());
            assert_eq!(this.rows[0].has_key, Some(true));
        });

        // Part B: active `Test` on cli-b disables its row-level `Use for automatic summaries` button
        // and rejects programmatic `prefer("cli-b")`.
        let mut visual = gpui::VisualTestContext::from_window(settings_window.into(), cx);
        draw(&mut visual);
        settings_view.update_in(&mut visual, |this, _, cx| {
            this.test("cli-b".into(), cx);
            this.prefer("cli-b".into(), cx);
            assert!(!this.is_configuring("cli-b"));
        });
        draw(&mut visual);
        visual.update(|window, _| {
            let snapshots = gpui::base::test_support::snapshots(window);
            let prefer_btn = snapshots
                .iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-use-for-summaries-cli-b")
                })
                .expect("provider-use-for-summaries-cli-b snapshot");
            assert_eq!(prefer_btn.disabled(), Some(true));
        });
        cx.run_until_parked();
        assert!(!args_log(dir.path()).contains("providers prefer cli-b"));
    }

    #[gpui::test]
    fn custom_http_providers_add_list_consent_and_remove_in_settings(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        use broscribe_models::llm::ProviderRegistry;

        let dir = tempfile::tempdir().unwrap();
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let data_dir = paths.data_dir.clone();
        let custom_id = "openai-http-0123456789ab";
        let added_id = "openai-http-abcdef012345";
        let mut config = Config::default();
        config.providers.insert(
            custom_id.into(),
            ProviderConfig {
                custom: true,
                name: Some("Local Ollama".into()),
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("llama3.2".into()),
                ..Default::default()
            },
        );
        config.save(&data_dir).unwrap();

        let ollama_terms = ProviderRegistry::load(&data_dir)
            .unwrap()
            .require(custom_id)
            .unwrap()
            .consent_text();
        let list_payload = serde_json::json!({
            "providers": [
                {
                    "id": "openai-http",
                    "name": "OpenAI-compatible API",
                    "vendor": "the server at the configured base URL",
                    "runtime": "openai-compatible-http",
                    "purpose": "llm",
                    "enabled": false,
                    "has_key": false,
                    "custom": false,
                    "consent_text": ProviderRegistry::builtin().unwrap().require("openai-http").unwrap().consent_text()
                },
                {
                    "id": custom_id,
                    "name": "Local Ollama",
                    "vendor": "the server at the configured base URL",
                    "runtime": "openai-compatible-http",
                    "purpose": "llm",
                    "location": "local",
                    "origin": "http://127.0.0.1:11434",
                    "enabled": false,
                    "has_key": false,
                    "custom": true,
                    "consent_text": ollama_terms
                }
            ]
        });
        let log = Arc::new(std::sync::Mutex::new(
            Vec::<(Vec<String>, Option<String>)>::new(),
        ));
        let log_c = log.clone();
        let payload_c = list_payload.clone();
        let removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let removed_c = removed.clone();
        let data_for_cli = data_dir.clone();
        let cli = super::super::tests::TestCli::fake(move |req, _| {
            let argv: Vec<String> = req.words().into_iter().map(|w| w.into_owned()).collect();
            let stdin_s = req.stdin.map(|b| String::from_utf8_lossy(b).into_owned());
            log_c.lock().unwrap().push((argv.clone(), stdin_s));
            if argv.iter().any(|a| a == "add") {
                Config::update(&data_for_cli, |c| {
                    c.providers.insert(
                        added_id.into(),
                        ProviderConfig {
                            custom: true,
                            name: Some("Cloud API".into()),
                            base_url: Some("https://api.example.invalid/v1".into()),
                            model: Some("synthetic-chat".into()),
                            ..Default::default()
                        },
                    );
                    Ok(())
                })
                .unwrap();
                return crate::test_support::cli_result_raw(
                    0,
                    serde_json::json!({"id": added_id, "name": "Cloud API", "enabled": false})
                        .to_string()
                        .as_bytes(),
                );
            }
            if argv.iter().any(|a| a == "remove") {
                removed_c.store(true, std::sync::atomic::Ordering::SeqCst);
                Config::update(&data_for_cli, |c| {
                    c.providers.remove(custom_id);
                    Ok(())
                })
                .unwrap();
                return crate::test_support::cli_result_raw(
                    0,
                    serde_json::json!({
                        "id": custom_id,
                        "removed": true,
                        "key_deleted": false,
                        "warning": "dictation offline"
                    })
                    .to_string()
                    .as_bytes(),
                );
            }
            if argv.iter().any(|a| a == "set-key") {
                return crate::test_support::cli_result_raw(
                    0,
                    br#"{"provider":"openai-http-abcdef012345","stored":true}"#,
                );
            }
            let mut body = payload_c.clone();
            if removed_c.load(std::sync::atomic::Ordering::SeqCst) {
                body["providers"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|r| r["id"] != custom_id);
            }
            crate::test_support::cli_result_raw(0, body.to_string().as_bytes())
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));
        cx.update(crate::ui::theme::init);
        cx.update(|cx| cx.bind_keys(crate::menu::key_bindings(cx)));
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::All, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();

        // Translated consent text keeps the custom server's name and translates the generic server vendor.
        view.read_with(cx, |this, _| {
            let ollama = this.rows.iter().find(|r| r.id == custom_id).unwrap();
            assert!(ollama.custom);
            for locale in [Locale::PtBr, Locale::FrFr] {
                let text = consent_words_in(locale, ollama, &ollama_terms);
                assert!(text.contains("Local Ollama"), "{text}");
                assert!(
                    text.contains(i18n::t_in(locale, Key::SettingsProvidersTermsServer)),
                    "{text}"
                );
            }
        });

        // Settings shows "Add server…" and "Remove…" only for custom rows (not built-in openai-http).
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);
        visual.update(|window, _| {
            let ids: Vec<String> = gpui::base::test_support::snapshots(window)
                .into_iter()
                .filter_map(|n| n.path().last().map(|p| p.to_string()))
                .collect();
            assert!(ids.iter().any(|id| id == "provider-add-server"));
            assert!(
                ids.iter()
                    .any(|id| id == &format!("provider-remove-{custom_id}"))
            );
            assert!(!ids.iter().any(|id| id == "provider-remove-openai-http"));
        });

        // Add dialog stays open while saving, sends API key only on stdin with --expect-origin,
        // closes on success, and reloads `providers list` only once.
        let list_before_add = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(a, _)| a.iter().any(|x| x == "list"))
            .count();
        view.update_in(&mut visual, |this, window, cx| {
            let opener = this.add_server_focus.clone();
            this.open_http_form(None, opener, window, cx);
            let form = this.http_form.as_ref().unwrap();
            form.name
                .as_ref()
                .unwrap()
                .update(cx, |i, cx| i.set_value("a".repeat(81), window, cx));
            form.address.update(cx, |i, cx| {
                i.set_value("https://api.example.invalid/v1", window, cx)
            });
            form.model
                .update(cx, |i, cx| i.set_value("synthetic-chat", window, cx));
            this.save_http_form(window, cx);
            assert!(this.http_form.is_some(), "oversized name keeps dialog open");

            let form = this.http_form.as_ref().unwrap();
            form.name
                .as_ref()
                .unwrap()
                .update(cx, |i, cx| i.set_value("Cloud API", window, cx));
            form.key
                .update(cx, |i, cx| i.set_value("sk-synthetic-secret", window, cx));
            this.save_http_form(window, cx);
            assert!(
                this.http_form.is_some(),
                "dialog stays open until CLI succeeds"
            );
        });
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            assert!(this.http_form.is_none(), "dialog closes after CLI succeeds");
        });
        {
            let calls = log.lock().unwrap();
            assert!(calls.iter().any(|(a, s)| {
                a.iter().any(|x| x == "add")
                    && a.iter().any(|x| x == "--name=Cloud API")
                    && !a.iter().any(|x| x.contains("sk-synthetic-secret"))
                    && s.is_none()
            }));
            assert!(calls.iter().any(|(a, s)| {
                a.iter().any(|x| x == "set-key")
                    && a.iter().any(|x| x == added_id)
                    && a.iter().any(|x| x == "https://api.example.invalid")
                    && s.as_deref() == Some("sk-synthetic-secret")
                    && !a.iter().any(|x| x.contains("sk-synthetic-secret"))
            }));
            let list_after_add = calls
                .iter()
                .filter(|(a, _)| a.iter().any(|x| x == "list"))
                .count();
            assert_eq!(
                list_after_add - list_before_add,
                1,
                "Add+key must trigger `providers list` once, not twice"
            );
        }

        // Open Remove confirmation via the real button, verify it shows origin,
        // press Escape and confirm focus returns to `provider-remove-{custom_id}`.
        let remove_btn_id = format!("provider-remove-{custom_id}");
        draw(&mut visual);
        click(&mut visual, &remove_btn_id, Role::Button);
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let body = &tree.nodes[tree.find("provider-remove-consequence")].name;
            assert!(
                body.contains("http://127.0.0.1:11434"),
                "Remove dialog must identify server origin: {body}"
            );
        });
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        visual.update(|window, _| {
            let focused = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.role() == Some(Role::Button)
                        && n.path()
                            .last()
                            .is_some_and(|p| p.to_string() == remove_btn_id)
                })
                .expect("remove opener snapshot");
            assert_eq!(
                focused.focused(),
                Some(true),
                "Escape on Remove confirmation must return focus to the opener"
            );
        });

        // Reopen Remove confirmation and confirm: row disappears, non-fatal unload
        // warning shows beside Add server, `providers list` runs once, and focus lands
        // on `provider-add-server`.
        let list_before_remove = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(a, _)| a.iter().any(|x| x == "list"))
            .count();
        click(&mut visual, &remove_btn_id, Role::Button);
        draw(&mut visual);
        click(&mut visual, "provider-remove-confirm", Role::Button);
        cx.run_until_parked();
        draw(&mut visual);
        view.read_with(cx, |this, _| {
            assert!(!this.rows.iter().any(|r| r.id == custom_id));
            assert_eq!(
                this.result("", ProviderControl::Key),
                Some(Ok(i18n::t_in(
                    Locale::EnUs,
                    Key::SettingsProvidersRemovedWarning
                )
                .into()))
            );
        });
        visual.update(|window, _| {
            let add_btn = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.role() == Some(Role::Button)
                        && n.path()
                            .last()
                            .is_some_and(|p| p.to_string() == "provider-add-server")
                })
                .expect("add server button snapshot");
            assert_eq!(
                add_btn.focused(),
                Some(true),
                "confirming Remove must move focus to Add server"
            );
        });
        let list_after_remove = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(a, _)| a.iter().any(|x| x == "list"))
            .count();
        assert_eq!(
            list_after_remove - list_before_remove,
            1,
            "Remove must trigger `providers list` once, not twice"
        );
    }

    #[gpui::test]
    fn add_dialog_keeps_draft_on_failure_and_binds_set_key_retry_to_created_id(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let added_id = "openai-http-000000123456";
        let mut config = Config::default();
        config.save(&paths.data_dir).unwrap();

        let add_calls = Arc::new(AtomicUsize::new(0));
        let set_key_calls = Arc::new(AtomicUsize::new(0));
        let add_c = add_calls.clone();
        let key_c = set_key_calls.clone();
        let cli = super::super::tests::TestCli::fake(move |req, _| {
            let argv: Vec<String> = req.words().into_iter().map(|w| w.into_owned()).collect();
            if argv.iter().any(|a| a == "add") {
                let n = add_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Attempt 1: transient CLI error.
                    return crate::test_support::cli_result_raw(
                        1,
                        br#"{"error":{"code":"config_busy","message":"busy"}}"#,
                    );
                }
                if n == 1 {
                    // Attempt 2: malformed reply missing "id".
                    return crate::test_support::cli_result_raw(0, br#"{"enabled":false}"#);
                }
                // Attempt 3: succeeds and creates server.
                return crate::test_support::cli_result_raw(
                    0,
                    serde_json::json!({"id": added_id, "name": "Cloud API", "enabled": false})
                        .to_string()
                        .as_bytes(),
                );
            }
            if argv.iter().any(|a| a == "set-key") {
                let k = key_c.fetch_add(1, Ordering::SeqCst);
                if k == 0 {
                    return crate::test_support::cli_result_raw(
                        1,
                        br#"{"error":{"code":"internal","message":"keychain locked"}}"#,
                    );
                }
                assert!(argv.iter().any(|a| a == added_id));
                assert!(argv.iter().any(|a| a == "https://api.example.invalid"));
                return crate::test_support::cli_result_raw(
                    0,
                    serde_json::json!({"provider": added_id, "stored": true})
                        .to_string()
                        .as_bytes(),
                );
            }
            crate::test_support::cli_result_raw(0, br#"{"providers":[]}"#)
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));
        cx.update(crate::ui::theme::init);
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::All, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);

        view.update_in(&mut visual, |this, window, cx| {
            let opener = this.add_server_focus.clone();
            this.open_http_form(None, opener, window, cx);
            let form = this.http_form.as_ref().unwrap();
            form.name
                .as_ref()
                .unwrap()
                .update(cx, |i, cx| i.set_value("Cloud API", window, cx));
            form.address.update(cx, |i, cx| {
                i.set_value("https://api.example.invalid/v1", window, cx)
            });
            form.model
                .update(cx, |i, cx| i.set_value("synthetic-chat", window, cx));
            form.key
                .update(cx, |i, cx| i.set_value("sk-synthetic-retry", window, cx));
            // Attempt 1: `providers add` fails -> typed fields remain in open dialog.
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |this, cx| {
            let form = this
                .http_form
                .as_ref()
                .expect("dialog stays open on add error");
            assert!(form.created.is_none());
            assert!(form.error.is_some());
            assert_eq!(form.name.as_ref().unwrap().read(cx).value(), "Cloud API");
            assert_eq!(
                form.address.read(cx).value(),
                "https://api.example.invalid/v1"
            );
            assert_eq!(form.model.read(cx).value(), "synthetic-chat");
            assert_eq!(form.key.read(cx).value(), "sk-synthetic-retry");
        });

        // Attempt 2: missing "id" is rejected instead of silently skipping set-key.
        view.update_in(&mut visual, |this, window, cx| {
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let form = this
                .http_form
                .as_ref()
                .expect("dialog stays open on missing id");
            assert!(form.created.is_none());
            assert!(form.error.is_some());
        });
        assert_eq!(set_key_calls.load(Ordering::SeqCst), 0);

        // Attempt 3: `providers add` succeeds, `set-key` fails -> dialog binds to created ID.
        view.update_in(&mut visual, |this, window, cx| {
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(add_calls.load(Ordering::SeqCst), 3);
        assert_eq!(set_key_calls.load(Ordering::SeqCst), 1);
        view.read_with(cx, |this, cx| {
            let form = this
                .http_form
                .as_ref()
                .expect("dialog stays open on set-key failure");
            assert_eq!(
                form.created,
                Some((
                    added_id.to_owned(),
                    Some("https://api.example.invalid".to_owned()),
                    false,
                ))
            );
            assert_eq!(form.key.read(cx).value(), "sk-synthetic-retry");
        });

        // Attempt 4: Save retries ONLY `set-key`, never calling `providers add` again.
        view.update_in(&mut visual, |this, window, cx| {
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            add_calls.load(Ordering::SeqCst),
            3,
            "retrying failed set-key must not invoke `providers add` again"
        );
        assert_eq!(set_key_calls.load(Ordering::SeqCst), 2);
        view.read_with(cx, |this, _| {
            assert!(
                this.http_form.is_none(),
                "dialog closes once set-key succeeds"
            );
            assert_eq!(
                this.result("", ProviderControl::Key),
                Some(Ok(
                    i18n::t_in(Locale::EnUs, Key::SettingsProvidersAddSaved).into()
                ))
            );
        });
    }

    #[gpui::test]
    fn colliding_unnamed_servers_render_distinct_labels_without_leaking_paths(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};
        use broscribe_models::llm::ProviderRegistry;

        let dir = tempfile::tempdir().unwrap();
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let id_a = "openai-http-000001aaaaaa";
        let id_b = "openai-http-000002aaaaaa";
        let long_name = "L".repeat(80);
        let consented_at = Some("2026-12-01T10:00:00+00:00".parse().unwrap());
        let mut config = Config::default();
        for (id, team) in [(id_a, "team-a"), (id_b, "team-b")] {
            config.providers.insert(
                id.into(),
                ProviderConfig {
                    custom: true,
                    enabled: true,
                    consented_at,
                    word_list: true,
                    name: Some(long_name.clone()),
                    base_url: Some(format!("https://gateway.example/{team}/v1")),
                    model: Some("synthetic-chat".into()),
                },
            );
        }
        config.save(&paths.data_dir).unwrap();
        let reg = ProviderRegistry::load_with_config(&paths.data_dir, &config).unwrap();
        let name_a = reg.display_name(&config, id_a);
        let name_b = reg.display_name(&config, id_b);
        let terms_a = reg.consent_text(&config, id_a).unwrap();
        let terms_b = reg.consent_text(&config, id_b).unwrap();
        let list_payload = serde_json::json!({
            "providers": [
                {
                    "id": id_a,
                    "name": name_a,
                    "vendor": "the server at the configured base URL",
                    "runtime": "openai-compatible-http",
                    "purpose": "llm",
                    "location": "cloud",
                    "origin": "https://gateway.example",
                    "enabled": true,
                    "consented": true,
                    "has_key": false,
                    "custom": true,
                    "provider_confirmation": "grant-a",
                    "consent_text": terms_a
                },
                {
                    "id": id_b,
                    "name": name_b,
                    "vendor": "the server at the configured base URL",
                    "runtime": "openai-compatible-http",
                    "purpose": "llm",
                    "location": "cloud",
                    "origin": "https://gateway.example",
                    "enabled": true,
                    "consented": true,
                    "has_key": false,
                    "custom": true,
                    "provider_confirmation": "grant-b",
                    "consent_text": terms_b
                }
            ]
        });
        let cli = super::super::tests::TestCli::fake(move |req, _| {
            let argv: Vec<String> = req.words().into_iter().map(|w| w.into_owned()).collect();
            if argv.iter().any(|a| a == "models") {
                return crate::test_support::cli_result_raw(
                    0,
                    br#"{"provider":"openai-http-000001aaaaaa","source":"http","models":[],"default_resolved":null}"#,
                );
            }
            crate::test_support::cli_result_raw(0, list_payload.to_string().as_bytes())
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));
        cx.update(crate::ui::theme::init);
        cx.update(|cx| cx.bind_keys(crate::menu::key_bindings(cx)));
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::All, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();

        // Both rows, translated consent texts, Settings default picker, and Generate
        // picker start with widened distinguishing prefixes (`#1aaaaaa ·` vs `#2aaaaaa ·`)
        // so right-truncating narrow pickers never hide the difference, and never leak paths.
        view.read_with(cx, |this, cx| {
            let row_a = this.rows.iter().find(|r| r.id == id_a).unwrap();
            let row_b = this.rows.iter().find(|r| r.id == id_b).unwrap();
            assert_ne!(row_a.name, row_b.name);
            assert!(row_a.name.starts_with("#1aaaaaa · "), "{}", row_a.name);
            assert!(row_b.name.starts_with("#2aaaaaa · "), "{}", row_b.name);
            assert_ne!(&row_a.name[..20], &row_b.name[..20]);
            assert!(!row_a.name.contains("team-a") && !row_b.name.contains("team-b"));
            for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
                let ca = consent_words_in(locale, row_a, &terms_a);
                let cb = consent_words_in(locale, row_b, &terms_b);
                assert_ne!(ca, cb);
                assert!(ca.contains("#1aaaaaa · ") && cb.contains("#2aaaaaa · "));
                assert!(!ca.contains("team-a") && !cb.contains("team-b"));
            }
            let opts: Vec<_> = this
                .summary_rows(state.read(cx).config())
                .into_iter()
                .map(|r| (r.name.clone(), effective_origin(r, state.read(cx).config())))
                .collect();
            assert_eq!(opts.len(), 2);
            assert_ne!(&opts[0].0[..20], &opts[1].0[..20]);
            // Generate picker options and destination disclosure also preserve leading tags
            // under narrow truncation without exposing `/team-a` or `/team-b`.
            let gen_opt_a = crate::views::generate::provider_option(Locale::EnUs, row_a);
            let gen_opt_b = crate::views::generate::provider_option(Locale::EnUs, row_b);
            assert!(gen_opt_a.label.starts_with("#1aaaaaa · "));
            assert!(gen_opt_b.label.starts_with("#2aaaaaa · "));
            assert_ne!(&gen_opt_a.label[..20], &gen_opt_b.label[..20]);
            assert!(!gen_opt_a.label.contains("team-a") && !gen_opt_b.label.contains("team-b"));
            let gen_dest_a = crate::views::generate::destination_summary(Locale::EnUs, row_a);
            let gen_dest_b = crate::views::generate::destination_summary(Locale::EnUs, row_b);
            assert_ne!(gen_dest_a, gen_dest_b);
            assert!(gen_dest_a.contains("#1aaaaaa · ") && gen_dest_b.contains("#2aaaaaa · "));
            assert!(!gen_dest_a.contains("team-a") && !gen_dest_b.contains("team-b"));
        });

        // Opening and cancelling Remove for server B keeps an unrelated `other_model` draft for A
        // and renders server B's disambiguated name and origin without leaking `/team-b`.
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);
        visual.update(|window, _| {
            let picker_value = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "provider-default-provider")
                })
                .and_then(|n| n.value().map(str::to_owned))
                .expect("provider-default-provider value");
            assert!(
                picker_value.starts_with("#1aaaaaa · "),
                "narrow Settings default picker must preserve leading prefix: {picker_value}"
            );
        });
        view.update_in(&mut visual, |this, window, cx| {
            this.open_other_model(id_a.to_owned(), window, cx);
            this.other_model
                .as_ref()
                .unwrap()
                .input
                .update(cx, |i, cx| i.set_value("unsaved-model", window, cx));
        });
        draw(&mut visual);
        click(
            &mut visual,
            &format!("provider-remove-{id_b}"),
            Role::Button,
        );
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let title = &tree.nodes[tree.find("provider-remove-title")].name;
            let body = &tree.nodes[tree.find("provider-remove-consequence")].name;
            assert!(title.contains("#2aaaaaa · "), "{title}");
            assert!(body.contains("https://gateway.example"), "{body}");
            assert!(!title.contains("team-b") && !body.contains("team-b"));
        });
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        view.read_with(cx, |this, cx| {
            let draft = this
                .other_model
                .as_ref()
                .expect("cancelling Remove must not clear unrelated Other model draft");
            assert_eq!(draft.input.read(cx).value(), "unsaved-model");
        });
    }

    #[gpui::test]
    fn dismissed_add_in_flight_skips_set_key_and_add_sync_warning_surfaces(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let data_dir = paths.data_dir.clone();
        let mut config = Config::default();
        config.save(&data_dir).unwrap();

        let (release_add, add_gate) = futures::channel::oneshot::channel::<()>();
        let add_gate = Arc::new(Mutex::new(Some(add_gate)));
        let set_key_calls = Arc::new(AtomicUsize::new(0));
        let add_calls = Arc::new(AtomicUsize::new(0));
        let first_added = Arc::new(AtomicBool::new(false));
        let second_added = Arc::new(AtomicBool::new(false));
        let first_id = "openai-http-000000111111";
        let second_id = "openai-http-000000222222";

        let set_key_c = set_key_calls.clone();
        let add_c = add_calls.clone();
        let first_c = first_added.clone();
        let second_c = second_added.clone();
        let data_c = data_dir.clone();
        let cli = super::super::tests::TestCli::fake(move |req, _| {
            let argv: Vec<String> = req.words().into_iter().map(|w| w.into_owned()).collect();
            if argv.iter().any(|a| a == "add") {
                let n = add_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    first_c.store(true, Ordering::SeqCst);
                    Config::update(&data_c, |c| {
                        c.providers.insert(
                            first_id.into(),
                            ProviderConfig {
                                custom: true,
                                name: Some("Dismissed Server".into()),
                                base_url: Some("https://dismissed.example.invalid/v1".into()),
                                model: Some("m".into()),
                                ..Default::default()
                            },
                        );
                        Ok(())
                    })
                    .unwrap();
                    return crate::test_support::cli_result_raw(
                        0,
                        serde_json::json!({
                            "id": first_id,
                            "name": "Dismissed Server",
                            "enabled": false
                        })
                        .to_string()
                        .as_bytes(),
                    );
                }
                second_c.store(true, Ordering::SeqCst);
                Config::update(&data_c, |c| {
                    c.providers.insert(
                        second_id.into(),
                        ProviderConfig {
                            custom: true,
                            name: Some("Warn Server".into()),
                            base_url: Some("https://warn.example.invalid/v1".into()),
                            model: Some("m".into()),
                            ..Default::default()
                        },
                    );
                    Ok(())
                })
                .unwrap();
                return crate::test_support::cli_result_raw(
                    0,
                    serde_json::json!({
                        "id": second_id,
                        "name": "Warn Server",
                        "enabled": false,
                        "warning": "/private/data/dir: injected dir sync error"
                    })
                    .to_string()
                    .as_bytes(),
                );
            }
            if argv.iter().any(|a| a == "set-key") {
                let k = set_key_c.fetch_add(1, Ordering::SeqCst);
                if k == 0 {
                    return crate::test_support::cli_result_raw(
                        1,
                        br#"{"error":{"code":"internal","message":"keychain locked"}}"#,
                    );
                }
                return crate::test_support::cli_result_raw(
                    0,
                    serde_json::json!({"provider": second_id, "stored": true})
                        .to_string()
                        .as_bytes(),
                );
            }
            let mut rows = Vec::new();
            if first_c.load(Ordering::SeqCst) {
                rows.push(serde_json::json!({
                    "id": first_id,
                    "name": "Dismissed Server",
                    "vendor": "the server at the configured base URL",
                    "runtime": "openai-compatible-http",
                    "purpose": "llm",
                    "location": "cloud",
                    "origin": "https://dismissed.example.invalid",
                    "enabled": false,
                    "has_key": false,
                    "custom": true
                }));
            }
            if second_c.load(Ordering::SeqCst) {
                rows.push(serde_json::json!({
                    "id": second_id,
                    "name": "Warn Server",
                    "vendor": "the server at the configured base URL",
                    "runtime": "openai-compatible-http",
                    "purpose": "llm",
                    "location": "cloud",
                    "origin": "https://warn.example.invalid",
                    "enabled": false,
                    "has_key": true,
                    "custom": true
                }));
            }
            crate::test_support::cli_result_raw(
                0,
                serde_json::json!({"providers": rows})
                    .to_string()
                    .as_bytes(),
            )
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let mut init = cli.into_init(paths, config, library);
        let gate_c = add_gate.clone();
        init.cli = init.cli.with_test_gate(move |args| {
            if args.iter().any(|a| a == "add") {
                gate_c.lock().unwrap().take()
            } else {
                None
            }
        });
        let state = cx.new(|cx| AppState::new(init, cx));
        cx.update(crate::ui::theme::init);
        cx.update(|cx| cx.bind_keys(crate::menu::key_bindings(cx)));
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::All, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();

        // Part A: Open Add dialog with an API key, start Save, press Escape
        // while `providers add` is in flight, then release `providers add`.
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);
        view.update_in(&mut visual, |this, window, cx| {
            let opener = this.add_server_focus.clone();
            this.open_http_form(None, opener, window, cx);
            let form = this.http_form.as_ref().unwrap();
            form.name
                .as_ref()
                .unwrap()
                .update(cx, |i, cx| i.set_value("Dismissed Server", window, cx));
            form.address.update(cx, |i, cx| {
                i.set_value("https://dismissed.example.invalid/v1", window, cx)
            });
            form.model.update(cx, |i, cx| i.set_value("m", window, cx));
            form.key.update(cx, |i, cx| {
                i.set_value("sk-must-not-be-stored-after-cancel", window, cx)
            });
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        draw(&mut visual);
        // `providers add` is genuinely in flight; dismiss the Add dialog via Escape.
        view.read_with(cx, |this, _| {
            assert!(this.is_configuring(""));
            assert!(this.http_form.is_some());
        });
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        view.read_with(cx, |this, _| {
            assert!(this.http_form.is_none());
            assert!(this.is_configuring(""));
        });
        // Release successful `providers add` reply.
        release_add.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(
            set_key_calls.load(Ordering::SeqCst),
            0,
            "dismissed Add dialog must skip `providers set-key`"
        );
        view.read_with(cx, |this, _| {
            assert!(
                this.rows.iter().any(|r| r.id == first_id),
                "newly created server must still reconcile in the list"
            );
            assert_eq!(
                this.result("", ProviderControl::Key),
                Some(Ok(
                    i18n::t_in(Locale::EnUs, Key::SettingsProvidersAddSaved).into()
                ))
            );
        });

        // Part B: Committed `providers add` with `"warning"` preserves the
        // warning across a `set-key` retry without calling `add` a second time,
        // and never leaks raw paths in UI copy.
        view.update_in(&mut visual, |this, window, cx| {
            let opener = this.add_server_focus.clone();
            this.open_http_form(None, opener, window, cx);
            let form = this.http_form.as_ref().unwrap();
            form.name
                .as_ref()
                .unwrap()
                .update(cx, |i, cx| i.set_value("Warn Server", window, cx));
            form.address.update(cx, |i, cx| {
                i.set_value("https://warn.example.invalid/v1", window, cx)
            });
            form.model.update(cx, |i, cx| i.set_value("m", window, cx));
            form.key
                .update(cx, |i, cx| i.set_value("sk-warn-retry", window, cx));
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(add_calls.load(Ordering::SeqCst), 2);
        assert_eq!(set_key_calls.load(Ordering::SeqCst), 1);
        // Even before retrying (or if the user cancels the key retry), the sync
        // warning from `providers add` is already surfaced beside Add server.
        view.read_with(cx, |this, _| {
            let notice = this.result("", ProviderControl::Key).unwrap().unwrap();
            assert_eq!(
                notice,
                i18n::t_in(Locale::EnUs, Key::SettingsProvidersAddSavedWarning)
            );
            assert!(!notice.contains("/private/data/dir"));
        });
        view.update_in(&mut visual, |this, window, cx| {
            this.save_http_form(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            add_calls.load(Ordering::SeqCst),
            2,
            "retrying set-key after add warning must never duplicate the server"
        );
        assert_eq!(set_key_calls.load(Ordering::SeqCst), 2);
        view.read_with(cx, |this, _| {
            let notice = this.result("", ProviderControl::Key).unwrap().unwrap();
            assert_eq!(
                notice,
                i18n::t_in(Locale::EnUs, Key::SettingsProvidersAddSavedWarning)
            );
            assert!(!notice.contains("/private/data/dir"));
        });
    }

    #[gpui::test]
    fn overlapping_delete_key_reloads_later_provider_after_earlier_list_refresh(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        let mut config = Config::default();
        for (id, port) in [("http-a", 11434), ("http-b", 11435)] {
            config.providers.insert(
                id.into(),
                ProviderConfig {
                    base_url: Some(format!("http://127.0.0.1:{port}/v1")),
                    model: Some("m".into()),
                    ..Default::default()
                },
            );
        }
        config.save(&paths.data_dir).unwrap();

        let (release_b, b_gate) = futures::channel::oneshot::channel::<()>();
        let b_gate = Arc::new(Mutex::new(Some(b_gate)));
        let a_has_key = Arc::new(AtomicBool::new(true));
        let b_has_key = Arc::new(AtomicBool::new(true));
        let list_calls = Arc::new(AtomicUsize::new(0));

        let a_c = a_has_key.clone();
        let b_c = b_has_key.clone();
        let lists_c = list_calls.clone();
        let cli = super::super::tests::TestCli::fake(move |req, _| {
            let argv: Vec<String> = req.words().into_iter().map(|w| w.into_owned()).collect();
            if argv.iter().any(|a| a == "delete-key") {
                if argv.iter().any(|a| a == "http-a") {
                    a_c.store(false, Ordering::SeqCst);
                    return crate::test_support::cli_result_raw(
                        0,
                        br#"{"provider":"http-a","deleted":true}"#,
                    );
                }
                if argv.iter().any(|a| a == "http-b") {
                    b_c.store(false, Ordering::SeqCst);
                    return crate::test_support::cli_result_raw(
                        0,
                        br#"{"provider":"http-b","deleted":true}"#,
                    );
                }
            }
            lists_c.fetch_add(1, Ordering::SeqCst);
            let payload = serde_json::json!({
                "providers": [
                    {
                        "id": "http-a",
                        "name": "Server A",
                        "vendor": "the server at the configured base URL",
                        "runtime": "openai-compatible-http",
                        "purpose": "llm",
                        "location": "local",
                        "origin": "http://127.0.0.1:11434",
                        "enabled": false,
                        "has_key": a_c.load(Ordering::SeqCst),
                        "custom": false
                    },
                    {
                        "id": "http-b",
                        "name": "Server B",
                        "vendor": "the server at the configured base URL",
                        "runtime": "openai-compatible-http",
                        "purpose": "llm",
                        "location": "local",
                        "origin": "http://127.0.0.1:11435",
                        "enabled": false,
                        "has_key": b_c.load(Ordering::SeqCst),
                        "custom": false
                    }
                ]
            });
            crate::test_support::cli_result_raw(0, payload.to_string().as_bytes())
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let mut init = cli.into_init(paths, config, library);
        let gate_c = b_gate.clone();
        init.cli = init.cli.with_test_gate(move |args| {
            if args.iter().any(|a| a == "delete-key") && args.iter().any(|a| a == "http-b") {
                gate_c.lock().unwrap().take()
            } else {
                None
            }
        });
        let state = cx.new(|cx| AppState::new(init, cx));
        cx.update(crate::ui::theme::init);
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ProvidersView::new(state.clone(), ProviderScope::All, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        view.update(cx, |this, cx| this.reload(cx));
        cx.run_until_parked();

        // Start overlapping DeleteKey on both A and B; A finishes and refreshes
        // the provider list while B is still in flight with its key stored.
        view.update(cx, |this, cx| {
            this.remove_api_key("http-a".into(), cx);
            this.remove_api_key("http-b".into(), cx);
            assert_eq!(this.running("http-a"), [ProviderOp::DeleteKey]);
            assert_eq!(this.running("http-b"), [ProviderOp::DeleteKey]);
        });
        cx.run_until_parked();
        let lists_after_a = list_calls.load(Ordering::SeqCst);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);
        view.read_with(cx, |this, _| {
            assert_eq!(
                this.rows.iter().find(|r| r.id == "http-a").unwrap().has_key,
                Some(false)
            );
            assert_eq!(
                this.rows.iter().find(|r| r.id == "http-b").unwrap().has_key,
                Some(true)
            );
            assert_eq!(this.running("http-b"), [ProviderOp::DeleteKey]);
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let stored = i18n::t_in(Locale::EnUs, Key::SettingsProvidersKeyStored);
            assert!(
                tree.nodes.iter().any(|n| n.name.contains(stored)),
                "Server B should still show API key stored before its delete completes"
            );
        });

        // Now complete B's DeleteKey; snapshotting `rev_before` after CLI completion
        // guarantees B triggers a fresh list reload and clears "API key stored".
        release_b.send(()).unwrap();
        cx.run_until_parked();
        draw(&mut visual);
        assert!(
            list_calls.load(Ordering::SeqCst) > lists_after_a,
            "completing overlapping DeleteKey B must trigger a fresh providers list reload"
        );
        view.read_with(cx, |this, _| {
            assert_eq!(
                this.rows.iter().find(|r| r.id == "http-b").unwrap().has_key,
                Some(false)
            );
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let stored = i18n::t_in(Locale::EnUs, Key::SettingsProvidersKeyStored);
            assert!(
                !tree.nodes.iter().any(|n| n.name.contains(stored)),
                "Server B must no longer show API key stored after its delete finishes"
            );
        });
    }
}
