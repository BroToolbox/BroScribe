//! Shared model catalog, pulls, switches, verification, and 5 s ASR test state.
//!
//! Owned by [`AppState`] as `Entity<ModelCatalog>` so Settings, Setup, and
//! Activity share one source of truth that survives closing any view and stays
//! synchronized with external CLI changes.

use std::collections::{BTreeMap, HashMap};
use std::process::ChildStdin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use broscribe_core::config::{ModelMigration, Profile, SearchDestination};
use futures::FutureExt as _;
use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use futures::future::Shared;
use gpui::{App, BackgroundExecutor, Context, Entity, Task, WeakEntity};
use serde_json::Value;

use crate::i18n::{self, Key, Locale};
use crate::jobs::activity::{ActivityFeed, DownloadActivity};
use crate::jobs::{ChildKind, CliError, CliRunner, failure_text, sentence};
use crate::state::AppState;
use crate::ui::format::bytes_in;
use crate::ui::kit::StatusKind;
use crate::views::settings::{args, role_label_in};
use crate::views::setup::ModelDownloads;

/// Debounce delay coalescing rapid watcher/activation refreshes.
pub(crate) const CATALOG_REFRESH_DEBOUNCE: Duration = Duration::from_millis(200);

// ---------------------------------------------------------------------------
// Registry view types & JSON parsing
// ---------------------------------------------------------------------------

pub(crate) const ROLE_VAD: &str = "vad";
pub(crate) const ROLE_ASR: &str = "asr";
pub(crate) const ROLE_DIARIZATION: &str = "diarization";
pub(crate) const ROLE_SPEAKER_EMBEDDING: &str = "speaker_embedding";
pub(crate) const ROLE_LIVE: &str = "live";
pub(crate) const ROLE_TEXT_EMBEDDING: &str = "text_embedding";
const INSTALLED: &str = "installed";
const MISSING: &str = "missing";
const CORRUPT_PREFIX: &str = "corrupt:";

/// Display order for Helper Models by category inside Settings › Transcription.
/// Kept separate from `MODEL_ROLES` so `role_usable("live")` stays false.
pub(crate) const HELPER_MODEL_ROLE_ORDER: [&str; 6] = [
    ROLE_VAD,
    ROLE_DIARIZATION,
    ROLE_SPEAKER_EMBEDDING,
    ROLE_LIVE,
    ROLE_TEXT_EMBEDDING,
    ROLE_ASR,
];

/// One registered model, from `broscribe models list --json`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelRow {
    pub id: String,
    pub display_name: Option<String>,
    pub roles: Vec<String>,
    pub runtime: String,
    pub runtime_label: Option<String>,
    pub accuracy: Option<u8>,
    pub speed: Option<u8>,
    pub language_scores: BTreeMap<String, u8>,
    pub score_proxy_note: Option<String>,
    pub is_built_in: bool,
    pub live_model: Option<String>,
    pub license: String,
    pub license_verified: bool,
    pub bytes: u64,
    pub resume_bytes: u64,
    pub partial_bytes: u64,
    pub disk_bytes: Option<u64>,
    /// `installed`, `missing` or `corrupt: …`.
    pub state: String,
    pub active_for: Vec<String>,
    /// Whether the speech model takes term hints (`None`: not reported).
    pub accepts_hotwords: Option<bool>,
    pub download_hosts: Vec<String>,
    pub languages: Vec<String>,
    /// The languages the speech model can be told to recognise; `None` when it
    /// ignores the choice.
    pub language_choices: Option<Vec<String>>,
    pub has_model_files: bool,
    pub platforms: Vec<String>,
    pub platform_supported: bool,
}

impl ModelRow {
    pub fn installed(&self) -> bool {
        self.state == INSTALLED
    }

    /// The runtime's label, or its ID where the registry gives none.
    pub(crate) fn runtime_name(&self) -> Option<&str> {
        (self.runtime_label.as_deref().filter(|s| !s.is_empty()))
            .or(Some(self.runtime.as_str()).filter(|s| !s.is_empty()))
    }

    /// Whether to show the model as a poor choice: it can't run here, or its
    /// [`fit_score`] for the user's languages is low.
    pub(crate) fn dimmed(&self, fit: Option<f32>) -> bool {
        !self.platform_supported || fit.is_some_and(|score| score < 2.0)
    }

    pub(crate) fn is_corrupt(&self) -> bool {
        self.state.starts_with(CORRUPT_PREFIX)
    }

    pub(crate) fn is_incomplete(&self) -> bool {
        self.state == MISSING && self.has_model_files
    }

    pub(crate) fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }

    pub(crate) fn state_label(&self, locale: crate::i18n::Locale) -> &'static str {
        model_state_label(&self.state, locale)
    }
}

impl broscribe_core::model_languages::LanguageProfile for ModelRow {
    fn model_id(&self) -> &str {
        &self.id
    }

    fn download_bytes(&self) -> u64 {
        self.bytes
    }

    fn languages(&self) -> &[String] {
        &self.languages
    }

    fn language_scores(&self) -> &BTreeMap<String, u8> {
        &self.language_scores
    }
}

pub(crate) fn model_state_label(state: &str, locale: crate::i18n::Locale) -> &'static str {
    use crate::i18n::{self, Key};
    let key = match state {
        INSTALLED => Key::SpeechModelsDownloaded,
        MISSING => Key::SpeechModelsNotDownloaded,
        state if state.starts_with(CORRUPT_PREFIX) => Key::SpeechModelsDamagedNote,
        _ => Key::SpeechModelsStatusUnavailable,
    };
    i18n::t_in(locale, key)
}

/// An orphaned model directory reported by `broscribe models list --json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrphanedModelRow {
    pub id: String,
    pub disk_bytes: Option<u64>,
}

/// A profile `models list` offers: a choice of speech models from the built-in registry.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ProfileChoice {
    pub id: String,
    /// Names the speech model.
    pub description: String,
    pub asr: String,
    /// The ASR model's registry languages (`*`: any).
    pub languages: Vec<String>,
    pub active: bool,
}

/// `models list --json`: rows, profiles, active profile requirements, orphans, and migrations.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelsList {
    pub rows: Vec<ModelRow>,
    pub profiles: Vec<ProfileChoice>,
    /// Every model the active profile needs (VAD, ASR, live preview,
    /// diarization, speaker embedding, each once), as the CLI resolved them
    /// through the registry's `profile_models`; the error when it could not.
    pub profile_models: std::result::Result<Vec<String>, ProfileModelsError>,
    pub orphaned_models: Vec<OrphanedModelRow>,
    pub orphaned_models_error: Option<String>,
    pub migrations: Vec<ModelMigration>,
    pub speech_profile_fingerprint: Option<String>,
    pub models_dir: Option<std::path::PathBuf>,
}

/// Keep only the display text for a completed action, never the CLI reply.
/// There is at most one selection per role and one removal for the catalog.
pub(crate) struct ModelOutcome {
    pub kind: StatusKind,
    words: HashMap<Locale, String>,
}

impl ModelOutcome {
    pub(crate) fn new(kind: StatusKind, render: impl Fn(Locale) -> String) -> Self {
        Self {
            kind,
            words: HashMap::from(Locale::ALL.map(|locale| (locale, render(locale)))),
        }
    }

    fn selected(role: &str, name: Option<&str>, is_search_off: bool, v: &Value) -> Self {
        Self::new(StatusKind::Done, |locale| {
            let mut text = if is_search_off {
                i18n::t_in(locale, Key::SpeechModelsSearchTurnedOff).to_owned()
            } else {
                let label = role_label_in(role, locale);
                let role_name = if role == "ocr" {
                    label.to_owned()
                } else {
                    label.to_lowercase()
                };
                let name = name.unwrap_or_else(|| i18n::t_in(locale, Key::SetupUnnamedModel));
                i18n::fmt_in(
                    locale,
                    Key::SpeechModelsRoleSelected,
                    &[("name", name), ("role", &role_name)],
                )
            };
            let mut append = |key| {
                text.push(' ');
                text.push_str(i18n::t_in(locale, key));
            };
            if !is_search_off && v["installed"].as_bool() == Some(false) {
                append(Key::SpeechModelsDownloadStillNeeded);
            }
            if v["live_model"]["platform_supported"].as_bool() == Some(false) {
                append(Key::SpeechModelsLiveUnavailable);
            } else if v["live_model"]["installed"].as_bool() == Some(false) {
                append(Key::SpeechModelsLiveNeeded);
            }
            if v["thresholds_calibrated"].as_bool() == Some(false) {
                append(Key::SpeechModelsCalibrationNeeded);
            }
            text
        })
    }

    pub(crate) fn words_in(&self, locale: Locale) -> String {
        self.words[&locale].clone()
    }
}

impl ModelsList {
    /// The name model `id` is shown by: the description of the profile whose
    /// speech model it is ("Parakeet TDT 0.6B v3") if its registry name is missing.
    pub(crate) fn model_name_in(&self, locale: Locale, id: &str) -> String {
        self.registry_name(id)
            .unwrap_or_else(|| i18n::t_in(locale, Key::SetupUnnamedModel))
            .to_owned()
    }

    /// Keep a missing name distinct from a literal registry name, including
    /// when a download outlives the language it was started in.
    pub(crate) fn registry_name(&self, id: &str) -> Option<&str> {
        self.rows
            .iter()
            .find(|row| row.id == id)
            .and_then(|row| row.display_name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                self.profiles
                    .iter()
                    .find(|p| p.asr == id)
                    .map(|p| p.description.as_str())
            })
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    /// An orphaned model folder has only an ID to show.
    pub(crate) fn model_name_or_id(&self, id: &str) -> String {
        self.registry_name(id).unwrap_or(id).to_owned()
    }

    pub(crate) fn missing_profile_models(&self) -> Vec<&ModelRow> {
        self.profile_models.as_ref().map_or_else(
            |_| Vec::new(),
            |ids| {
                ids.iter()
                    .filter_map(|id| {
                        self.rows
                            .iter()
                            .find(|row| row.id == *id && !row.installed())
                    })
                    .collect()
            },
        )
    }

    /// True ONLY when `required_profile_models` succeeds with a non-empty set
    /// and every required model is installed. Never treats a resolution error
    /// or missing row as installed.
    pub(crate) fn all_profile_models_installed(&self) -> bool {
        required_profile_models(self)
            .is_ok_and(|rows| !rows.is_empty() && rows.iter().all(|row| row.installed()))
    }

    fn same_doctor_state(&self, other: &Self) -> bool {
        self.rows.len() == other.rows.len()
            && self.rows.iter().zip(&other.rows).all(|(left, right)| {
                left.id == right.id
                    && left.state == right.state
                    && left.has_model_files == right.has_model_files
                    && left.disk_bytes == right.disk_bytes
                    && left.active_for == right.active_for
            })
            && self.profile_models == other.profile_models
            && self.orphaned_models == other.orphaned_models
            && self.orphaned_models_error == other.orphaned_models_error
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProfileModelsError {
    Unknown(String),
    Unreported,
    Missing,
}

impl ProfileModelsError {
    pub(crate) fn text_in(&self, locale: Locale) -> String {
        match self {
            // The registry supplies details only in English.
            Self::Unknown(detail) if locale == Locale::EnUs => failure_text(
                i18n::t_in(locale, Key::SetupStepsModelsUnknown),
                &sentence(detail),
                "",
            ),
            Self::Unknown(_) => i18n::t_in(locale, Key::SetupStepsModelsUnknown).into(),
            Self::Unreported => i18n::t_in(locale, Key::SetupStepsModelsUnreported).into(),
            Self::Missing => i18n::t_in(locale, Key::SetupStepsModelsMissing).into(),
        }
    }
}

/// Shared fallible resolver of every model the active speech profile requires.
pub(crate) fn required_profile_models(
    list: &ModelsList,
) -> std::result::Result<Vec<&ModelRow>, ProfileModelsError> {
    let ids = list.profile_models.as_ref().map_err(Clone::clone)?;
    ids.iter()
        .map(|id| {
            list.rows
                .iter()
                .find(|row| &row.id == id)
                .ok_or(ProfileModelsError::Missing)
        })
        .collect()
}

pub(crate) fn transcription_block_in(locale: Locale, missing: &[&ModelRow]) -> Option<String> {
    (!missing.is_empty()).then(|| {
        let size = bytes_in(locale, missing.iter().map(|row| row.bytes).sum());
        i18n::fmt_plural_in(
            locale,
            i18n::PluralKey::SettingsModelsTranscriptionBlock,
            missing.len() as u64,
            &[("size", &size)],
        )
    })
}

impl Default for ModelsList {
    /// The empty list (nothing listed yet): no rows, no profile models.
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            profiles: Vec::new(),
            profile_models: Ok(Vec::new()),
            orphaned_models: Vec::new(),
            orphaned_models_error: None,
            migrations: Vec::new(),
            speech_profile_fingerprint: None,
            models_dir: None,
        }
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_u8(v: &Value) -> Option<u8> {
    v.as_u64().and_then(|n| u8::try_from(n).ok())
}

pub(crate) fn parse_models_list(v: &Value) -> ModelsList {
    let rows = v["models"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let language_scores = r["language_scores"]
                        .as_object()
                        .map(|obj| {
                            obj.iter()
                                .filter_map(|(k, val)| Some((k.clone(), parse_u8(val)?)))
                                .collect()
                        })
                        .unwrap_or_default();
                    let bytes = r["bytes"].as_u64().unwrap_or(0);
                    Some(ModelRow {
                        id: r["id"].as_str()?.to_owned(),
                        display_name: r["display_name"].as_str().map(str::to_owned),
                        roles: strings(&r["roles"]),
                        runtime: r["runtime"].as_str().unwrap_or("").to_owned(),
                        runtime_label: r["runtime_label"].as_str().map(str::to_owned),
                        accuracy: parse_u8(&r["accuracy"]),
                        speed: parse_u8(&r["speed"]),
                        language_scores,
                        score_proxy_note: r["score_proxy_note"].as_str().map(str::to_owned),
                        is_built_in: r["is_built_in"].as_bool().unwrap_or(false),
                        live_model: r["live_model"].as_str().map(str::to_owned),
                        license: r["license"].as_str().unwrap_or("").to_owned(),
                        license_verified: r["license_verified"].as_bool().unwrap_or(false),
                        bytes,
                        resume_bytes: r["resume_bytes"].as_u64().unwrap_or(0).min(bytes),
                        partial_bytes: r["partial_bytes"].as_u64().unwrap_or(0).min(bytes),
                        disk_bytes: r["disk_bytes"].as_u64(),
                        state: r["state"].as_str().unwrap_or("").to_owned(),
                        active_for: strings(&r["active_for"]),
                        accepts_hotwords: r["accepts_hotwords"].as_bool(),
                        download_hosts: strings(&r["download_hosts"]),
                        languages: strings(&r["languages"]),
                        language_choices: r["language_choices"]
                            .is_array()
                            .then(|| strings(&r["language_choices"])),
                        has_model_files: r["has_model_files"].as_bool().unwrap_or_else(|| {
                            r["state"].as_str().is_some_and(|state| {
                                state == INSTALLED || state.starts_with(CORRUPT_PREFIX)
                            })
                        }),
                        platforms: strings(&r["platforms"]),
                        platform_supported: r["platform_supported"].as_bool().unwrap_or(true),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let profiles = v["profiles"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    Some(ProfileChoice {
                        id: p["id"].as_str()?.to_owned(),
                        description: p["description"].as_str().unwrap_or("").to_owned(),
                        asr: p["asr"].as_str().unwrap_or("").to_owned(),
                        languages: strings(&p["languages"]),
                        active: p["active"].as_bool().unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let profile_models = match (v["profile_models"].as_array(), &v["profile_models_error"]) {
        (Some(_), _) => Ok(strings(&v["profile_models"])),
        (None, Value::String(e)) => Err(ProfileModelsError::Unknown(e.clone())),
        (None, _) => Err(ProfileModelsError::Unreported),
    };
    let orphaned_models = v["orphaned_models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    Some(OrphanedModelRow {
                        id: o["id"].as_str()?.to_owned(),
                        disk_bytes: o["disk_bytes"].as_u64(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let orphaned_models_error = v["orphaned_models_error"].as_str().map(str::to_owned);
    let migrations = v["migrations"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| serde_json::from_value::<ModelMigration>(m.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let speech_profile_fingerprint = v["active_speech_profile"]["speech_profile_fingerprint"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let models_dir = v["models_dir"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    ModelsList {
        rows,
        profiles,
        profile_models,
        orphaned_models,
        orphaned_models_error,
        migrations,
        speech_profile_fingerprint,
        models_dir,
    }
}

/// The word list's note when the active speech model ignores term hints:
/// that model and the registry profiles whose speech model takes them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HotwordNote {
    pub model: String,
    pub profiles: Vec<String>,
}

/// [`HotwordNote`] from `models list`: the model active for `asr` (else
/// `configured_asr`), only when the list says it takes no hints.
pub(crate) fn hotword_note(
    locale: Locale,
    list: &ModelsList,
    configured_asr: &str,
) -> Option<HotwordNote> {
    let accepts = |id: &str| {
        list.rows
            .iter()
            .find(|r| r.id == id)
            .and_then(|r| r.accepts_hotwords)
    };
    let model = list
        .rows
        .iter()
        .find(|r| r.active_for.iter().any(|role| role == ROLE_ASR))
        .map_or(configured_asr, |r| r.id.as_str());
    if accepts(model) != Some(false) {
        return None;
    }
    Some(HotwordNote {
        model: list.model_name_in(locale, model),
        profiles: list
            .profiles
            .iter()
            .filter(|p| accepts(&p.asr) == Some(true))
            .map(|p| list.model_name_in(locale, &p.asr))
            .collect(),
    })
}

// ---------------------------------------------------------------------------
// Language-fit & speech-model ranking (shared with `broscribe-models` via `broscribe-core`)
// ---------------------------------------------------------------------------

pub(crate) use broscribe_core::model_languages::{
    LanguageSupport, dedup_normalized_langs, normalize_lang_tag,
};

/// Published FLEURS language score (`1..=5`), `Unsupported`, or `Unmeasured`.
pub(crate) fn language_score(row: &ModelRow, lang: &str) -> LanguageSupport {
    broscribe_core::model_languages::language_score(row, lang)
}

/// Average fit score (`0.0..=5.0`) over deduplicated user languages.
pub(crate) fn fit_score(row: &ModelRow, langs: &[String]) -> Option<f32> {
    broscribe_core::model_languages::fit_score(row, langs)
}

/// Whether `row` qualifies for the Recommended badge/filter.
pub(crate) fn is_recommended(row: &ModelRow, langs: &[String]) -> bool {
    broscribe_core::model_languages::is_recommended(row, langs)
}

/// Ranks speech models for `langs`.
/// When `langs` is empty (e.g., "Detect automatically"), preserves registry order.
/// When non-empty, delegates to `broscribe_core::model_languages::rank_speech_models`.
pub(crate) fn rank_speech_models<'a>(rows: &[&'a ModelRow], langs: &[String]) -> Vec<&'a ModelRow> {
    if dedup_normalized_langs(langs).is_empty() {
        return rows.to_vec();
    }
    broscribe_core::model_languages::rank_speech_models(rows, langs)
}

/// Returns the single top-ranked platform-supported recommended speech model
/// for `langs`, shared by Setup Step 1 and Settings › Transcription.
pub(crate) fn recommended_speech_model<'a>(
    ranked: &[&'a ModelRow],
    langs: &[String],
) -> Option<&'a str> {
    let norm_langs = dedup_normalized_langs(langs);
    if norm_langs.is_empty() {
        return None;
    }
    ranked
        .iter()
        .find(|row| row.platform_supported && is_recommended(row, &norm_langs))
        .map(|row| row.id.as_str())
}

// ---------------------------------------------------------------------------
// Pull primitives
// ---------------------------------------------------------------------------

/// Download state of one model.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PullState {
    /// Percent done, once the CLI reported it (`None` = starting).
    Running(Option<u8>),
    /// Cancel was asked; the CLI's own answer ends the pull.
    Cancelling,
    Done,
    /// The CLI confirmed the cancellation: nothing new was installed.
    Cancelled,
    Failed(DownloadFailure),
}

/// A download can outlive the window or the language it started in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DownloadFailure {
    Model(Option<String>, CliError),
    /// Nobody can tell which models the profile needs.
    Profile(ProfileModelsError),
}

impl DownloadFailure {
    pub(crate) fn new(name: Option<&str>, error: CliError) -> Self {
        Self::Model(name.map(str::to_owned), error)
    }

    pub(crate) fn words_in(&self, locale: Locale) -> String {
        match self {
            Self::Model(name, error) => {
                let unnamed = || i18n::t_in(locale, Key::SetupUnnamedModel);
                download_failure_in(locale, name.as_deref().unwrap_or_else(unnamed), error)
            }
            Self::Profile(error) => error.text_in(locale),
        }
    }
}

impl PullState {
    pub(crate) fn finished(
        name: Option<&str>,
        result: &std::result::Result<Value, CliError>,
    ) -> Self {
        match result {
            Ok(_) => PullState::Done,
            Err(e) if e.code == "cancelled" => PullState::Cancelled,
            Err(e) => PullState::Failed(DownloadFailure::new(name, e.clone())),
        }
    }

    pub(crate) fn in_progress(&self) -> bool {
        matches!(self, PullState::Running(_) | PullState::Cancelling)
    }
}

/// “Couldn't download {model name}. {Cause}. Check your connection, then
/// try again.” (WRT-08).
#[cfg(test)]
pub(crate) fn download_failure(name: &str, error: &CliError) -> String {
    download_failure_in(Locale::EnUs, name, error)
}

pub(crate) fn download_failure_in(locale: Locale, name: &str, error: &CliError) -> String {
    failure_text(
        &i18n::fmt_in(locale, Key::FeedbackModelDownload, &[("name", name)]),
        &error.download_text_in(locale),
        match &*error.code {
            "model_cache_has_other_files" | "disk_low" | "unsupported" | "models_changed" => "",
            _ => i18n::t_in(locale, Key::FeedbackModelConnection),
        },
    )
}

#[cfg(test)]
pub(crate) fn verify_failure(cause: &str) -> String {
    verify_failure_in(Locale::EnUs, cause)
}

pub(crate) fn verify_failure_in(locale: Locale, cause: &str) -> String {
    failure_text(i18n::t_in(locale, Key::FeedbackModelVerify), cause, "")
}

/// Only an explicit byte cancels. An unexpected EOF leaves a checkpoint.
#[derive(Clone, Default)]
pub(crate) struct PullCancel(Arc<PullCancelInner>);

#[derive(Default)]
struct PullCancelInner {
    requested: AtomicBool,
    disconnected: AtomicBool,
    stdin: Mutex<Option<ChildStdin>>,
}

impl PullCancel {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.requested.load(Ordering::SeqCst)
    }

    pub(crate) fn cancel(&self) {
        self.0.requested.store(true, Ordering::SeqCst);
        if let Some(mut stdin) = self.stdin().take() {
            let _ = std::io::Write::write_all(&mut stdin, b"C");
        }
    }

    pub(crate) fn disconnect(&self) {
        self.0.disconnected.store(true, Ordering::SeqCst);
        drop(self.stdin().take());
    }

    fn stdin(&self) -> std::sync::MutexGuard<'_, Option<ChildStdin>> {
        self.0.stdin.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn attach(&self, stdin: ChildStdin) {
        *self.stdin() = Some(stdin);
        if self.is_cancelled() {
            self.cancel();
        } else if self.0.disconnected.load(Ordering::SeqCst) {
            self.disconnect();
        }
    }
}

/// `<id>: <pct>% of <size>`, the progress line `models pull` writes to stderr.
pub(crate) fn parse_pull_line(line: &str, id: &str) -> Option<u8> {
    let rest = line.strip_prefix(id)?.strip_prefix(": ")?;
    let pct = rest.split('%').next()?.trim().parse::<u64>().ok()?;
    Some(pct.min(100) as u8)
}

const NO_PROGRESS: u8 = u8::MAX;

/// Coalesced percent stream for a running [`spawn_pull`].
pub(crate) struct PullProgress {
    #[cfg(test)]
    pub(crate) shared: Arc<PullProgressSlot>,
    #[cfg(not(test))]
    shared: Arc<PullProgressSlot>,
    wake: mpsc::Receiver<()>,
}

pub(crate) struct PullProgressSlot {
    latest: AtomicU8,
    wake: Mutex<Option<mpsc::Sender<()>>>,
}

impl PullProgressSlot {
    fn report(&self, pct: u8) {
        self.latest.store(pct, Ordering::SeqCst);
        if let Some(wake) = self.wake().as_mut() {
            let _ = wake.try_send(());
        }
    }

    pub(crate) fn close(&self) {
        self.wake().take();
    }

    fn wake(&self) -> std::sync::MutexGuard<'_, Option<mpsc::Sender<()>>> {
        self.wake.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PullProgress {
    pub(crate) fn new() -> Self {
        let (tx, wake) = mpsc::channel(0);
        Self {
            shared: Arc::new(PullProgressSlot {
                latest: AtomicU8::new(NO_PROGRESS),
                wake: Mutex::new(Some(tx)),
            }),
            wake,
        }
    }

    pub(crate) async fn next(&mut self) -> Option<u8> {
        loop {
            self.wake.next().await?;
            let pct = self.shared.latest.swap(NO_PROGRESS, Ordering::SeqCst);
            if pct != NO_PROGRESS {
                return Some(pct);
            }
        }
    }
}

/// `accepted_license`: the unverified licence the user accepted for `id`.
pub(crate) fn spawn_pull(
    cli: CliRunner,
    id: String,
    accepted_license: Option<String>,
    executor: &BackgroundExecutor,
) -> (
    Task<std::result::Result<Value, CliError>>,
    PullProgress,
    PullCancel,
) {
    let cancel = PullCancel::new();
    let (task, progress) =
        spawn_pull_with_cancel(cli, id, accepted_license, cancel.clone(), executor);
    (task, progress, cancel)
}

pub(crate) fn spawn_pull_with_cancel(
    cli: CliRunner,
    id: String,
    accepted_license: Option<String>,
    cancel: PullCancel,
    executor: &BackgroundExecutor,
) -> (Task<std::result::Result<Value, CliError>>, PullProgress) {
    let progress = PullProgress::new();
    let slot = Arc::clone(&progress.shared);
    #[cfg(test)]
    if cli.has_fake() {
        let task = executor.spawn(async move {
            let result = run_pull(&cli, &id, accepted_license.as_deref(), &cancel, &slot);
            slot.close();
            result
        });
        return (task, progress);
    }
    // Model downloads can run for minutes; keep them off GPUI's fixed
    // background worker pool so reads and agent commands never starve.
    let (tx, rx) = futures::channel::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("model-pull".into())
        .spawn(move || {
            struct CloseOnDrop(Arc<PullProgressSlot>);
            impl Drop for CloseOnDrop {
                fn drop(&mut self) {
                    self.0.close();
                }
            }
            let close = CloseOnDrop(slot);
            let result = run_pull(&cli, &id, accepted_license.as_deref(), &cancel, &close.0);
            drop(close);
            let _ = tx.send(result);
        });
    let task = match spawned {
        Ok(_) => executor.spawn(async move {
            rx.await.unwrap_or_else(|_| {
                Err(CliError::new(
                    "io",
                    "model download thread ended unexpectedly",
                ))
            })
        }),
        Err(error) => {
            progress.shared.close();
            let error = CliError::new("spawn", format!("starting model download thread: {error}"));
            executor.spawn(async move { Err(error) })
        }
    };
    (task, progress)
}

pub(crate) fn run_pull(
    cli: &CliRunner,
    id: &str,
    accepted_license: Option<&str>,
    cancel: &PullCancel,
    progress: &Arc<PullProgressSlot>,
) -> std::result::Result<Value, CliError> {
    let mut pull = args(["models", "pull", id, "--pause-on-stdin-eof"]);
    if let Some(license) = accepted_license {
        pull.push("--allow-unverified-license".into());
        pull.push(format!("--expect-license={license}").into());
    }
    let reader = Arc::clone(progress);
    let model = id.to_owned();
    let result = cli.run_blocking_cooperative(
        &pull,
        |stdin| cancel.attach(stdin),
        move |bytes| {
            let line = String::from_utf8_lossy(bytes);
            if let Some(pct) = parse_pull_line(&line, &model) {
                reader.report(pct);
            }
        },
    );
    drop(cancel.stdin().take());
    result
}

// ---------------------------------------------------------------------------
// Shared 5 s ASR test state
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AsrTestResult {
    pub model: String,
    pub transcript: String,
    pub transcribe_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum AsrTestState {
    #[default]
    Idle,
    Running {
        model: String,
    },
    Cancelled,
    Done(std::result::Result<AsrTestResult, CliError>),
}

// ---------------------------------------------------------------------------
// Requests & shared entity
// ---------------------------------------------------------------------------

pub(crate) struct PullRequest {
    pub id: String,
    /// The unverified licence the user accepted.
    pub accepted_license: Option<String>,
    pub use_after_role: Option<String>,
}

pub(crate) struct UseModelRequest {
    pub role: String,
    pub id: String,
    pub display_name: Option<String>,
    pub allow_unverified: bool,
    pub require_installed: bool,
    pub expected_search: Option<String>,
    /// The active model and ordered languages used to rank a recommendation.
    pub preselect_asr_from: Option<(String, Vec<String>)>,
    pub from_pull: bool,
}

pub(crate) struct ModelCatalog {
    cli: CliRunner,
    model_downloads: Entity<ModelDownloads>,
    activity: Entity<ActivityFeed>,
    /// Touched ONLY asynchronously after `.await`; NEVER synchronously inside
    /// any `ModelCatalog` method (prevents GPUI double-update panics).
    state: WeakEntity<AppState>,

    /// Shared, so a page draws from it without copying the catalogue.
    list: Rc<ModelsList>,
    loading: bool,
    loaded: bool,
    error: Option<CliError>,
    generation: u64,
    revision: u64,
    refresh_again: bool,
    pending_refresh: Option<Task<()>>,
    profile_change_seq: u64,
    list_profile_seq: u64,
    refresh_waiters: Vec<(
        u64,
        oneshot::Sender<std::result::Result<ModelsList, CliError>>,
    )>,

    pulls: BTreeMap<String, PullState>,
    pull_cancels: BTreeMap<String, (PullCancel, String)>,
    using: Option<(String, String)>,
    removing: Option<String>,
    removal: Option<(String, ModelOutcome)>,
    outcomes: BTreeMap<(String, String), ModelOutcome>,

    doctor: Option<std::result::Result<Value, CliError>>,
    doctor_running: bool,
    doctor_generation: u64,

    asr_test: AsrTestState,
    asr_test_cancelled: Option<Arc<AtomicBool>>,
    asr_test_ended: Option<oneshot::Receiver<()>>,
    asr_test_pending_cancel: Option<Shared<Task<()>>>,
}

impl ModelCatalog {
    pub(crate) fn new(
        cli: CliRunner,
        model_downloads: Entity<ModelDownloads>,
        activity: Entity<ActivityFeed>,
        state: WeakEntity<AppState>,
    ) -> Self {
        Self {
            cli,
            model_downloads,
            activity,
            state,
            list: Rc::default(),
            loading: false,
            loaded: false,
            error: None,
            generation: 0,
            revision: 0,
            refresh_again: false,
            pending_refresh: None,
            profile_change_seq: 0,
            list_profile_seq: 0,
            refresh_waiters: Vec::new(),
            pulls: BTreeMap::new(),
            pull_cancels: BTreeMap::new(),
            using: None,
            removing: None,
            removal: None,
            outcomes: BTreeMap::new(),
            doctor: None,
            doctor_running: false,
            doctor_generation: 0,
            asr_test: AsrTestState::Idle,
            asr_test_cancelled: None,
            asr_test_ended: None,
            asr_test_pending_cancel: None,
        }
    }

    // ---- read accessors ----

    pub(crate) fn list(&self) -> &ModelsList {
        &self.list
    }

    pub(crate) fn shared_list(&self) -> Rc<ModelsList> {
        Rc::clone(&self.list)
    }

    pub(crate) fn loading(&self) -> bool {
        self.loading
    }

    pub(crate) fn loaded(&self) -> bool {
        self.loaded
    }

    pub(crate) fn error(&self) -> Option<&CliError> {
        self.error.as_ref()
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn pulls(&self) -> &BTreeMap<String, PullState> {
        &self.pulls
    }

    pub(crate) fn using(&self) -> Option<&(String, String)> {
        self.using.as_ref()
    }

    pub(crate) fn removing(&self) -> Option<&str> {
        self.removing.as_deref()
    }

    pub(crate) fn removal(&self) -> Option<&(String, ModelOutcome)> {
        self.removal.as_ref()
    }

    pub(crate) fn clear_removal_for(&mut self, id: &str) {
        if self
            .removal
            .as_ref()
            .is_some_and(|(removed, _)| removed == id)
        {
            self.removal = None;
        }
    }

    pub(crate) fn outcomes(&self) -> &BTreeMap<(String, String), ModelOutcome> {
        &self.outcomes
    }

    pub(crate) fn role_outcome(&self, role: &str) -> Option<&ModelOutcome> {
        self.outcomes
            .iter()
            .find(|((saved, _), _)| saved == role)
            .map(|(_, value)| value)
    }

    pub(crate) fn doctor(&self) -> Option<&std::result::Result<Value, CliError>> {
        self.doctor.as_ref()
    }

    pub(crate) fn doctor_running(&self) -> bool {
        self.doctor_running
    }

    pub(crate) fn asr_test(&self) -> &AsrTestState {
        &self.asr_test
    }

    pub(crate) fn asr_test_running(&self) -> bool {
        matches!(self.asr_test, AsrTestState::Running { .. })
    }

    pub(crate) fn asr_test_running_for(&self, id: &str) -> bool {
        matches!(&self.asr_test, AsrTestState::Running { model } if model == id)
    }

    pub(crate) fn asr_test_pending_cancel(&self) -> Option<Shared<Task<()>>> {
        self.asr_test_pending_cancel.clone()
    }

    pub(crate) fn any_pull_in_progress(&self) -> bool {
        self.pulls.values().any(PullState::in_progress)
    }

    /// Whether a catalog-owned model action (switch, removal or pull) is
    /// currently in flight.
    ///
    /// Invariant: must NEVER read `self.model_downloads`, because
    /// `ModelDownloads::start` and `ModelDownloads::retry_save_completion`
    /// call this while `ModelDownloads` is mid-update.
    pub(crate) fn has_action_in_flight(&self) -> bool {
        self.using.is_some() || self.removing.is_some() || self.any_pull_in_progress()
    }

    pub(crate) fn is_busy(&self, cx: &App) -> bool {
        self.has_action_in_flight() || self.model_downloads.read(cx).busy()
    }

    pub(crate) fn list_matches_profile(&self, profile: &Profile) -> bool {
        if !self.loaded || self.error.is_some() || self.list_profile_seq < self.profile_change_seq {
            return false;
        }
        if let Some(fp) = &self.list.speech_profile_fingerprint {
            return fp == &profile.speech_profile_fingerprint();
        }
        true
    }

    // ---- doctor invalidation ----

    pub(crate) fn invalidate_doctor(&mut self, cx: &mut Context<Self>) {
        self.doctor_generation = self.doctor_generation.wrapping_add(1);
        let changed = self.doctor.take().is_some() || self.doctor_running;
        self.doctor_running = false;
        if changed {
            cx.notify();
        }
    }

    // ---- single-flight serialized refresh state machine ----

    pub(crate) fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if !self.loaded && !self.loading {
            self.refresh(cx);
        }
    }

    /// Cancels any pending debounce timer and always bumps `generation` so any
    /// in-flight pre-mutation run is superseded. Never spawns overlapping CLI
    /// processes; if already loading, marks `refresh_again = true`.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.pending_refresh = None;
        self.generation = self.generation.wrapping_add(1);
        if self.loading {
            self.refresh_again = true;
            return;
        }
        self.spawn_refresh(cx);
    }

    /// Incidental debounced refresh (window activation, profile change).
    /// When already loading, coalesces via `refresh_again` without bumping
    /// `generation` so incidental echoes never discard an in-flight confirmation.
    pub(crate) fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            self.refresh_again = true;
            return;
        }
        self.arm_debounce(cx);
    }

    /// Mutation-aware debounced refresh (`changes.models` watcher event).
    /// Immediately invalidates `doctor` (catching same-size file corruption).
    /// If already loading, bumps `generation` AND sets `refresh_again = true`
    /// so in-flight pre-mutation results are discarded and all waiters carry
    /// over to the fresh post-mutation run.
    pub(crate) fn schedule_refresh_for_model_mutation(&mut self, cx: &mut Context<Self>) {
        self.invalidate_doctor(cx);
        if self.loading {
            self.generation = self.generation.wrapping_add(1);
            self.refresh_again = true;
            return;
        }
        self.arm_debounce(cx);
    }

    fn arm_debounce(&mut self, cx: &mut Context<Self>) {
        let executor = cx.background_executor().clone();
        self.pending_refresh = Some(cx.spawn(async move |this, cx| {
            executor.timer(CATALOG_REFRESH_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.pending_refresh = None;
                this.refresh(cx);
            });
        }));
    }

    /// Starts (or schedules behind the current single-flight run) a fresh
    /// `models list --json` and resolves with that post-call result (or a
    /// superseding fresher result if another mutation occurs mid-flight).
    pub(crate) fn refresh_checked(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<std::result::Result<ModelsList, CliError>> {
        self.refresh(cx);
        let target_gen = self.generation;
        let (tx, rx) = oneshot::channel();
        self.refresh_waiters.push((target_gen, tx));
        cx.spawn(async move |_, _| {
            rx.await
                .unwrap_or_else(|_| Err(crate::jobs::cancelled_error()))
        })
    }

    fn spawn_refresh(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.refresh_again = false;
        let started_gen = self.generation;
        let started_profile_seq = self.profile_change_seq;
        cx.notify();
        let cli = self.cli.clone();
        let task = cli.run(
            args(["models", "list"]),
            ChildKind::Command,
            cx.background_executor(),
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                // Unconditionally clear loading before deciding whether to
                // apply or spawn a follow-up refresh.
                this.loading = false;
                if started_gen == this.generation {
                    this.loaded = true;
                    let mut ready = Vec::new();
                    let mut remaining = Vec::new();
                    for (waiter_gen, tx) in this.refresh_waiters.drain(..) {
                        if waiter_gen <= started_gen {
                            ready.push(tx);
                        } else {
                            remaining.push((waiter_gen, tx));
                        }
                    }
                    this.refresh_waiters = remaining;
                    match result {
                        Ok(v) => {
                            let next = parse_models_list(&v);
                            let was_loaded = this.revision > 0;
                            let snapshot_changed =
                                was_loaded && !next.same_doctor_state(&this.list);
                            if snapshot_changed {
                                this.invalidate_doctor(cx);
                            }
                            this.list = Rc::new(next);
                            this.list_profile_seq = started_profile_seq;
                            this.error = None;
                            this.revision = this.revision.wrapping_add(1);
                            this.reconcile_asr_test_after_refresh(cx);
                            let snapshot = this.list.clone();
                            for tx in ready {
                                let _ = tx.send(Ok(ModelsList::clone(&snapshot)));
                            }
                        }
                        Err(e) => {
                            for tx in ready {
                                let _ = tx.send(Err(e.clone()));
                            }
                            this.error = Some(e);
                        }
                    }
                    cx.notify();
                }
                // Unconditionally spawn a follow-up if another refresh or waiter
                // arrived while this run was in flight.
                if this.refresh_again || !this.refresh_waiters.is_empty() {
                    this.spawn_refresh(cx);
                }
            });
        })
        .detach();
    }

    fn reconcile_asr_test_after_refresh(&mut self, cx: &mut Context<Self>) {
        let model_installed =
            |rows: &[ModelRow], id: &str| rows.iter().any(|row| row.id == id && row.installed());
        match &self.asr_test {
            AsrTestState::Running { model } if !model_installed(&self.list.rows, model) => {
                let _ = self.cancel_asr_test(false, cx);
            }
            AsrTestState::Done(Ok(res)) if !model_installed(&self.list.rows, &res.model) => {
                self.asr_test = AsrTestState::Idle;
            }
            _ => {}
        }
    }

    /// Called by `AppState::set_config` whenever `config.profile` changes.
    pub(crate) fn reconcile_profile_change(
        &mut self,
        old: &Profile,
        new: &Profile,
        cx: &mut Context<Self>,
    ) {
        let changed_roles: [(&str, bool); 5] = [
            (ROLE_VAD, old.vad != new.vad),
            (ROLE_ASR, old.asr != new.asr),
            (ROLE_DIARIZATION, old.diarization != new.diarization),
            (
                ROLE_SPEAKER_EMBEDDING,
                old.speaker_embedding != new.speaker_embedding,
            ),
            (
                ROLE_TEXT_EMBEDDING,
                old.text_embedding != new.text_embedding,
            ),
        ];
        for (role, changed) in changed_roles {
            if changed {
                self.outcomes.retain(|(saved, _), _| saved != role);
            }
        }
        self.invalidate_doctor(cx);
        if old.asr != new.asr {
            let _ = self.cancel_asr_test(false, cx);
        }
        if old.speech_profile_fingerprint() != new.speech_profile_fingerprint() {
            self.profile_change_seq = self.profile_change_seq.wrapping_add(1);
        }
        self.schedule_refresh(cx);
        cx.notify();
    }

    // ---- pull / cancel ----

    pub(crate) fn pull_model(&mut self, req: PullRequest, cx: &mut Context<Self>) -> bool {
        if self.is_busy(cx) {
            return false;
        }
        let PullRequest {
            id,
            accepted_license,
            use_after_role,
        } = req;
        if let Some(role) = &use_after_role {
            self.outcomes.retain(|(saved, _), _| saved != role);
            self.using = Some((role.clone(), id.clone()));
        }
        self.clear_removal_for(&id);
        let cancel = PullCancel::new();
        self.pulls.insert(id.clone(), PullState::Running(None));
        let name = self.list.registry_name(&id).map(str::to_owned);
        let activity = self.activity.clone();
        let activity_id =
            activity.update(cx, |feed, cx| feed.start_download(&id, name.as_deref(), cx));
        self.pull_cancels
            .insert(id.clone(), (cancel.clone(), activity_id.clone()));

        let wait_reap = if self.asr_test_running_for(&id) {
            self.cancel_asr_test(false, cx)
        } else {
            self.asr_test_pending_cancel.clone()
        };

        let owner = cx.weak_entity();
        let cancel_model = id.clone();
        let cancel_activity_id = activity_id.clone();
        let weak_activity = activity.downgrade();
        let cancel_handle = cancel.clone();
        let cancel_action = Rc::new(move |cx: &mut App| {
            if owner
                .update(cx, |catalog, cx| catalog.cancel_pull(&cancel_model, cx))
                .is_err()
            {
                cancel_handle.cancel();
                let _ = weak_activity.update(cx, |feed, cx| {
                    feed.update_download(&cancel_activity_id, DownloadActivity::Cancelling, cx)
                });
            }
            true
        });
        let owner = cx.weak_entity();
        let retry_model = id.clone();
        let retry_role = use_after_role.clone();
        let retry_action = accepted_license.is_none().then(|| {
            Rc::new(move |cx: &mut App| {
                owner
                    .update(cx, |catalog, cx| {
                        catalog.pull_model(
                            PullRequest {
                                id: retry_model.clone(),
                                accepted_license: None,
                                use_after_role: retry_role.clone(),
                            },
                            cx,
                        )
                    })
                    .unwrap_or(false)
            }) as Rc<dyn Fn(&mut App) -> bool>
        });
        activity.update(cx, |feed, _| {
            feed.register_download_actions(activity_id.clone(), cancel_action, retry_action)
        });
        cx.notify();

        let cli = self.cli.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(wait_reap) = wait_reap {
                wait_reap.await;
            }
            let allow_unverified = accepted_license.is_some();
            let state = if cancel.is_cancelled() {
                PullState::Cancelled
            } else {
                let (task, mut progress) =
                    spawn_pull_with_cancel(cli, id.clone(), accepted_license, cancel, &executor);
                while let Some(pct) = progress.next().await {
                    activity.update(cx, |feed, cx| {
                        feed.update_download(&activity_id, DownloadActivity::Running(Some(pct)), cx)
                    });
                    let id = id.clone();
                    let _ = this.update(cx, |this, cx| {
                        if let Some(state @ PullState::Running(_)) = this.pulls.get_mut(&id)
                            && *state != PullState::Running(Some(pct))
                        {
                            *state = PullState::Running(Some(pct));
                            cx.notify();
                        }
                    });
                }
                PullState::finished(name.as_deref(), &task.await)
            };
            let status = match &state {
                PullState::Done => DownloadActivity::Done,
                PullState::Cancelled => DownloadActivity::Cancelled,
                PullState::Failed(words) => DownloadActivity::Failed(words.clone()),
                _ => unreachable!("a finished pull returns a terminal state"),
            };
            activity.update(cx, |feed, cx| {
                feed.update_download(&activity_id, status, cx)
            });

            let _ = this.update(cx, |this, cx| {
                this.finish_pull(id, state, allow_unverified, use_after_role, cx);
            });
        })
        .detach();
        true
    }

    fn finish_pull(
        &mut self,
        id: String,
        state: PullState,
        allow_unverified: bool,
        use_after_role: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.pull_cancels.remove(&id);
        self.pulls.insert(id.clone(), state.clone());
        // A failure can leave resumable bytes and a cancellation removes them.
        if state != PullState::Done {
            self.refresh(cx);
        }
        if state == PullState::Done {
            self.invalidate_doctor(cx);
            if let Some(row) = Rc::make_mut(&mut self.list)
                .rows
                .iter_mut()
                .find(|row| row.id == id)
            {
                row.state = INSTALLED.into();
                row.has_model_files = true;
            }
            if let Some(role) = use_after_role {
                let started = self.use_model(
                    UseModelRequest {
                        role,
                        id,
                        display_name: None,
                        allow_unverified,
                        require_installed: true,
                        expected_search: None,
                        preselect_asr_from: None,
                        from_pull: true,
                    },
                    cx,
                );
                if !started {
                    self.using = None;
                    self.refresh(cx);
                }
            } else {
                self.refresh(cx);
            }
        } else if let Some(role) = use_after_role {
            self.using = None;
            let previous = self
                .list
                .rows
                .iter()
                .find(|row| row.active_for.contains(&role));
            let feedback = ModelOutcome::new(StatusKind::Info, |locale| match previous {
                Some(row) => i18n::fmt_in(
                    locale,
                    Key::FeedbackModelStillUsing,
                    &[("name", &self.list.model_name_in(locale, &row.id))],
                ),
                None => i18n::t_in(locale, Key::FeedbackModelUnchanged).into(),
            });
            self.outcomes.insert((role, id), feedback);
        }
        cx.notify();
    }

    pub(crate) fn cancel_pull(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some((cancel, activity_id)) = self.pull_cancels.get(id) else {
            return;
        };
        cancel.cancel();
        let activity_id = activity_id.clone();
        self.activity.update(cx, |feed, cx| {
            feed.update_download(&activity_id, DownloadActivity::Cancelling, cx)
        });
        self.pulls.insert(id.to_owned(), PullState::Cancelling);
        cx.notify();
    }

    // ---- use model ----

    pub(crate) fn use_model(&mut self, req: UseModelRequest, cx: &mut Context<Self>) -> bool {
        if self.removing.is_some()
            || self.model_downloads.read(cx).busy()
            || self.any_pull_in_progress()
            || (!req.from_pull && self.using.is_some())
        {
            return false;
        }
        let UseModelRequest {
            role,
            id,
            display_name,
            allow_unverified,
            require_installed,
            expected_search,
            preselect_asr_from,
            from_pull: _,
        } = req;
        self.outcomes.retain(|(saved, _), _| saved != &role);
        self.using = Some((role.clone(), id.clone()));
        self.clear_removal_for(&id);
        let name = display_name.or_else(|| self.list.registry_name(&id).map(str::to_owned));
        let wait_reap = if role == ROLE_ASR {
            self.cancel_asr_test(false, cx)
        } else {
            None
        };
        cx.notify();

        let mut a = args(["models", "use", role.as_str(), id.as_str()]);
        if let Some((expected, languages)) = &preselect_asr_from {
            a.extend(args([
                "--preselect-asr-from",
                expected,
                "--preselect-languages",
                &languages.join(","),
            ]));
        }
        if require_installed {
            a.push("--require-installed".into());
        }
        if allow_unverified {
            a.push("--allow-unverified-license".into());
        }
        if role == ROLE_TEXT_EMBEDDING {
            let expected = expected_search.unwrap_or_else(|| {
                SearchDestination::local()
                    .preview()
                    .expect("the local Search destination is serializable")
                    .token
            });
            a.extend(args(["--expect-search", &expected]));
        }
        let is_search_off =
            role == ROLE_TEXT_EMBEDDING && broscribe_core::config::is_text_embedding_off(&id);
        let cli = self.cli.clone();
        let state_weak = self.state.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(wait_reap) = wait_reap {
                wait_reap.await;
            }
            let result = executor
                .spawn(async move { cli.run_blocking(&a, ChildKind::Command) })
                .await;

            let mut reload_error = None;
            let mut active_after: Option<String> = None;
            if let Ok(ref value) = result {
                if value["refresh_queued"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
                {
                    let _ = state_weak.update(cx, AppState::kick_jobs);
                }
                if let Ok(reload_task) =
                    state_weak.update(cx, |state, cx| state.reload_config_checked(cx))
                {
                    match reload_task.await {
                        Ok(cfg) => {
                            active_after =
                                profile_role_value(&cfg.profile, &role).map(str::to_owned);
                        }
                        Err(err) => {
                            reload_error = Some(err.into_cli_error());
                        }
                    }
                }
            }

            let _ = this.update(cx, |this, cx| {
                this.using = None;
                if reload_error.is_none()
                    && result
                        .as_ref()
                        .is_ok_and(|v| v["skipped"] == "selection_changed")
                {
                    this.refresh(cx);
                    cx.notify();
                    return;
                }
                let matches_target = |active: &str| {
                    if is_search_off {
                        broscribe_core::config::is_text_embedding_off(active)
                    } else {
                        active == id.as_str()
                    }
                };
                let feedback = match (&result, &reload_error) {
                    (Ok(v), None) => {
                        this.invalidate_doctor(cx);
                        active_after
                            .as_deref()
                            .is_some_and(matches_target)
                            .then(|| {
                                ModelOutcome::selected(&role, name.as_deref(), is_search_off, v)
                            })
                    }
                    (Err(error), _) | (_, Some(error)) => {
                        let heading = match (is_search_off, reload_error.is_some()) {
                            (true, true) => Key::FeedbackModelReloadSearch,
                            (true, false) => Key::FeedbackModelDisableSearch,
                            (false, true) => Key::FeedbackModelReload,
                            (false, false) => Key::FeedbackModelSwitch,
                        };
                        Some(ModelOutcome::new(StatusKind::Failed, |locale| {
                            let what = if is_search_off {
                                i18n::t_in(locale, heading).to_owned()
                            } else {
                                let name = name
                                    .as_deref()
                                    .unwrap_or_else(|| i18n::t_in(locale, Key::SetupUnnamedModel));
                                i18n::fmt_in(locale, heading, &[("name", name)])
                            };
                            failure_text(&what, &error.user_text_in(locale), "")
                        }))
                    }
                };
                if let Some(feedback) = feedback {
                    this.outcomes.insert((role, id), feedback);
                }
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
        true
    }

    // ---- remove model ----

    pub(crate) fn remove_model(&mut self, id: String, cx: &mut Context<Self>) -> bool {
        if self.is_busy(cx) {
            self.removal = Some((
                id,
                ModelOutcome::new(StatusKind::Info, |locale| {
                    i18n::t_in(locale, Key::SpeechModelsBusyWait).into()
                }),
            ));
            cx.notify();
            return false;
        }
        self.removing = Some(id.clone());
        self.removal = None;
        let name = self.list.model_name_or_id(&id);
        let wait_reap = if self.asr_test_running_for(&id) {
            self.cancel_asr_test(false, cx)
        } else {
            self.asr_test_pending_cancel.clone()
        };
        cx.notify();

        let cli = self.cli.clone();
        let executor = cx.background_executor().clone();
        let remove_id = id.clone();
        cx.spawn(async move |this, cx| {
            if let Some(wait_reap) = wait_reap {
                wait_reap.await;
            }
            let result = executor
                .spawn(async move {
                    cli.run_blocking(
                        &args(["models", "remove", "--yes", "--", &remove_id]),
                        ChildKind::Command,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.removing = None;
                let message = match result {
                    Ok(value) => {
                        if let Some(row) = Rc::make_mut(&mut this.list)
                            .rows
                            .iter_mut()
                            .find(|row| row.id == id)
                        {
                            row.state = MISSING.into();
                            row.has_model_files = false;
                        }
                        this.pulls.remove(&id);
                        this.outcomes.retain(|(_, saved), _| saved != &id);
                        this.invalidate_doctor(cx);
                        let key = if value["removed"].as_bool() == Some(true) {
                            Key::FeedbackModelDeleted
                        } else {
                            Key::FeedbackModelAbsent
                        };
                        ModelOutcome::new(StatusKind::Done, |locale| {
                            i18n::fmt_in(locale, key, &[("name", &name)])
                        })
                    }
                    Err(error) => ModelOutcome::new(StatusKind::Failed, |locale| {
                        failure_text(
                            &i18n::fmt_in(locale, Key::FeedbackModelDelete, &[("name", &name)]),
                            &error.user_text_in(locale),
                            "",
                        )
                    }),
                };
                this.removal = Some((id, message));
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
        true
    }

    // ---- doctor ----

    pub(crate) fn run_doctor(&mut self, cx: &mut Context<Self>) -> bool {
        if self.doctor_running || self.is_busy(cx) {
            return false;
        }
        self.doctor_generation = self.doctor_generation.wrapping_add(1);
        let doctor_gen = self.doctor_generation;
        self.doctor_running = true;
        cx.notify();
        let task = self.cli.run(
            args(["models", "doctor"]),
            ChildKind::Command,
            cx.background_executor(),
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_doctor(doctor_gen, result, cx);
            });
        })
        .detach();
        true
    }

    pub(crate) fn finish_doctor(
        &mut self,
        doctor_gen: u64,
        result: std::result::Result<Value, CliError>,
        cx: &mut Context<Self>,
    ) {
        if self.doctor_generation == doctor_gen {
            self.doctor_running = false;
            self.doctor = Some(result);
            cx.notify();
        }
    }

    // ---- shared 5 s ASR example test ----

    pub(crate) fn start_asr_test(
        &mut self,
        model: String,
        wait_for: Option<Shared<Task<()>>>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.is_busy(cx) || self.asr_test_running() {
            return false;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.asr_test_cancelled = Some(cancelled.clone());
        let (over, ended) = oneshot::channel::<()>();
        self.asr_test_ended = Some(ended);
        let child_cancelled = cancelled.clone();
        self.asr_test = AsrTestState::Running {
            model: model.clone(),
        };
        cx.notify();

        let previous_catalog = self.asr_test_pending_cancel.clone();
        let cli = self.cli.clone();
        let state_weak = self.state.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(previous) = previous_catalog {
                previous.await;
            }
            if let Some(wait_for) = wait_for {
                wait_for.await;
            }
            let result = if child_cancelled.load(Ordering::SeqCst) {
                drop(over);
                return;
            } else {
                executor
                    .spawn(async move {
                        let out = cli.run_blocking_cancellable(
                            &args(["setup", "try", "--model-example", "--asr-only"]),
                            ChildKind::Setup,
                            child_cancelled,
                        );
                        drop(over);
                        out.map(|v| AsrTestResult {
                            model: v["model"].as_str().unwrap_or("").to_owned(),
                            transcript: v["transcript"].as_str().unwrap_or("").to_owned(),
                            transcribe_ms: v["transcribe_ms"].as_u64(),
                        })
                    })
                    .await
            };
            let active_asr = state_weak
                .read_with(cx, |state, _| state.config().profile.asr.clone())
                .ok();
            let _ = this.update(cx, |this, cx| {
                if cancelled.load(Ordering::SeqCst) {
                    return;
                }
                this.asr_test_cancelled = None;
                this.asr_test_ended = None;
                let still_active = active_asr.as_deref() == Some(model.as_str());
                let still_installed = this
                    .list
                    .rows
                    .iter()
                    .any(|row| row.id == model && row.installed());
                if !still_active || !still_installed {
                    this.asr_test = AsrTestState::Idle;
                    cx.notify();
                    return;
                }
                match result {
                    Ok(res) if !res.model.is_empty() && res.model == model => {
                        this.asr_test = AsrTestState::Done(Ok(res));
                    }
                    Ok(_) => {
                        this.asr_test = AsrTestState::Idle;
                    }
                    Err(err) => {
                        this.asr_test = AsrTestState::Done(Err(err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// Cancels an active ASR test and returns a shared reap future (including
    /// any already-pending reap future when the test is already `Idle`).
    pub(crate) fn cancel_asr_test(
        &mut self,
        mark_cancelled: bool,
        cx: &mut Context<Self>,
    ) -> Option<Shared<Task<()>>> {
        let Some(cancelled) = self.asr_test_cancelled.take() else {
            if !mark_cancelled && !matches!(self.asr_test, AsrTestState::Idle) {
                self.asr_test = AsrTestState::Idle;
                cx.notify();
            }
            return self.asr_test_pending_cancel.clone();
        };
        cancelled.store(true, Ordering::SeqCst);
        self.asr_test = if mark_cancelled {
            AsrTestState::Cancelled
        } else {
            AsrTestState::Idle
        };
        let ended = self.asr_test_ended.take();
        let previous = self.asr_test_pending_cancel.clone();
        let task = cx
            .spawn(async move |_, _| {
                if let Some(previous) = previous {
                    previous.await;
                }
                if let Some(ended) = ended {
                    let _ = ended.await;
                }
            })
            .shared();
        self.asr_test_pending_cancel = Some(task.clone());
        cx.spawn(async move |_, _| task.await).detach();
        cx.notify();
        self.asr_test_pending_cancel.clone()
    }

    // ---- test helpers ----

    #[cfg(test)]
    pub(crate) fn set_list_for_tests(&mut self, list: ModelsList, cx: &mut Context<Self>) {
        self.list = Rc::new(list);
        self.loaded = true;
        self.loading = false;
        self.error = None;
        self.list_profile_seq = self.profile_change_seq;
        self.revision = self.revision.wrapping_add(1);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_error_for_tests(&mut self, error: String, cx: &mut Context<Self>) {
        self.loaded = true;
        self.loading = false;
        self.error = Some(CliError::answered("synthetic", error));
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn clear_for_tests(&mut self, cx: &mut Context<Self>) {
        self.list = Rc::default();
        self.loaded = false;
        self.loading = false;
        self.error = None;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn list_mut_for_tests(&mut self) -> &mut ModelsList {
        Rc::make_mut(&mut self.list)
    }

    #[cfg(test)]
    pub(crate) fn pulls_mut_for_tests(&mut self) -> &mut BTreeMap<String, PullState> {
        &mut self.pulls
    }

    #[cfg(test)]
    pub(crate) fn outcomes_mut_for_tests(
        &mut self,
    ) -> &mut BTreeMap<(String, String), ModelOutcome> {
        &mut self.outcomes
    }

    #[cfg(test)]
    pub(crate) fn doctor_mut_for_tests(
        &mut self,
    ) -> &mut Option<std::result::Result<Value, CliError>> {
        &mut self.doctor
    }

    #[cfg(test)]
    pub(crate) fn set_doctor_running_for_tests(&mut self, running: bool, cx: &mut Context<Self>) {
        self.doctor_running = running;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_asr_test_for_tests(&mut self, state: AsrTestState, cx: &mut Context<Self>) {
        self.asr_test = state;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn doctor_generation_for_tests(&self) -> u64 {
        self.doctor_generation
    }

    #[cfg(test)]
    pub(crate) fn generation_for_tests(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(crate) fn pull_cancels_empty_for_tests(&self) -> bool {
        self.pull_cancels.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn asr_test_cancelled_for_tests(&self) -> Option<Arc<AtomicBool>> {
        self.asr_test_cancelled.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_asr_test_running_for_tests(
        &mut self,
        model: String,
        cancelled: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        self.asr_test = AsrTestState::Running { model };
        self.asr_test_cancelled = Some(cancelled);
        cx.notify();
    }
}

fn profile_role_value<'a>(profile: &'a Profile, role: &str) -> Option<&'a str> {
    match role {
        ROLE_VAD => Some(profile.vad.as_str()),
        ROLE_ASR => Some(profile.asr.as_str()),
        ROLE_DIARIZATION => Some(profile.diarization.as_str()),
        ROLE_SPEAKER_EMBEDDING => Some(profile.speaker_embedding.as_str()),
        ROLE_TEXT_EMBEDDING => Some(profile.text_embedding.as_str()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::Library;
    use broscribe_core::config::Config;
    use broscribe_platform::fakes::FakePaths;
    use broscribe_platform::resolve_paths;
    use gpui::{AppContext as _, TestAppContext};
    use std::sync::atomic::AtomicUsize;

    fn state_with_cli(
        cx: &mut TestAppContext,
        root: &std::path::Path,
        handler: impl Fn(
            &crate::jobs::FakeCliRequest,
            &mut dyn FnMut(&[u8]),
        ) -> std::result::Result<Value, CliError>
        + Send
        + Sync
        + 'static,
    ) -> Entity<AppState> {
        let paths = resolve_paths(&FakePaths::new(root)).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let library = Library::open(root.join("lib")).unwrap();
        let mut init = crate::test_support::app_init(
            paths,
            Config::default(),
            library,
            root.join("broscribe"),
        );
        init.cli = crate::test_support::fake_runner(root.join("lib"), handler);
        cx.new(|cx| AppState::new(init, cx))
    }

    #[test]
    fn parses_p5_extended_models_list_and_legacy_defaults() {
        let p5 = parse_models_list(&serde_json::json!({
            "models": [{
                "id": "moonshine-base",
                "display_name": "Moonshine Base",
                "roles": ["asr"],
                "runtime": "onnx",
                "runtime_label": "ONNX Runtime",
                "accuracy": 3,
                "speed": 5,
                "language_scores": {"en": 4},
                "score_proxy_note": "Proxy note",
                "is_built_in": false,
                "live_model": "parakeet-tdt-0.6b-v3",
                "disk_bytes": 250_000_000,
                "resume_bytes": 100_000,
                "partial_bytes": 101_000,
                "platforms": ["macos", "linux", "windows"],
                "languages": ["en"],
                "license": "MIT",
                "license_verified": true,
                "bytes": 250_807_309,
                "state": "installed",
                "active_for": ["asr"]
            }],
            "profile_models": ["moonshine-base"],
            "active_speech_profile": {
                "speech_profile_fingerprint": "fp-abc123"
            },
            "orphaned_models": [{"id": "whisper-base", "disk_bytes": 1234}],
            "migrations": [{
                "role": "asr",
                "from": "whisper-base",
                "to": "whisper-small",
                "reason": "retired"
            }]
        }));
        assert_eq!(p5.speech_profile_fingerprint.as_deref(), Some("fp-abc123"));
        assert_eq!(p5.orphaned_models.len(), 1);
        assert_eq!(p5.orphaned_models[0].id, "whisper-base");
        assert_eq!(p5.orphaned_models[0].disk_bytes, Some(1234));
        assert_eq!(p5.migrations.len(), 1);
        let row = &p5.rows[0];
        assert_eq!(row.runtime, "onnx");
        assert_eq!(row.runtime_label.as_deref(), Some("ONNX Runtime"));
        assert_eq!(row.accuracy, Some(3));
        assert_eq!(row.speed, Some(5));
        assert_eq!(row.language_scores.get("en"), Some(&4));
        assert_eq!(row.score_proxy_note.as_deref(), Some("Proxy note"));
        assert_eq!(row.live_model.as_deref(), Some("parakeet-tdt-0.6b-v3"));
        assert_eq!(row.disk_bytes, Some(250_000_000));
        assert_eq!((row.resume_bytes, row.partial_bytes), (100_000, 101_000));
        assert_eq!(row.platforms, vec!["macos", "linux", "windows"]);
        assert!(p5.all_profile_models_installed());

        // Legacy minimal JSON defaults safely.
        let legacy = parse_models_list(&serde_json::json!({
            "models": [{"id": "acorn", "state": "installed"}],
            "profile_models": ["acorn"]
        }));
        assert_eq!(legacy.speech_profile_fingerprint, None);
        assert!(legacy.orphaned_models.is_empty());
        assert!(legacy.migrations.is_empty());
        assert!(legacy.rows[0].platform_supported);
        assert_eq!(legacy.rows[0].resume_bytes, 0);
        assert!(legacy.all_profile_models_installed());
    }

    /// Exact parity between `broscribe-app::model_catalog` and `broscribe-models`
    /// across all 6 ISO aliases, `_` separators, `*` wildcard, and the real
    /// built-in registry.
    #[test]
    fn language_fit_and_ranking_match_broscribe_models_exactly() {
        let tags = [
            "en", "en-US", "en_GB", "pt-BR", "pt_PT", "nb", "nn", "nb-NO", "fil", "fil-PH", "iw",
            "in", "ji", "jw", "zh-Hans", "ja", "ko", "th", "xx", "", "  ",
        ];
        for tag in tags {
            assert_eq!(
                normalize_lang_tag(tag),
                broscribe_models::normalize_lang_tag(tag),
                "normalize_lang_tag mismatch for {tag:?}"
            );
        }

        let reg = broscribe_models::Registry::builtin().unwrap();
        let asr_entries: Vec<&broscribe_models::ModelEntry> = reg
            .models
            .iter()
            .filter(|m| m.roles.contains(&broscribe_models::Role::Asr))
            .collect();
        let asr_rows: Vec<ModelRow> = asr_entries
            .iter()
            .map(|e| ModelRow {
                id: e.id.clone(),
                display_name: e.display_name.clone(),
                roles: vec!["asr".into()],
                runtime: format!("{:?}", e.runtime).to_lowercase(),
                runtime_label: e.runtime_label.clone(),
                accuracy: e.accuracy,
                speed: e.speed,
                language_scores: e.language_scores.clone(),
                score_proxy_note: e.score_proxy_note.clone(),
                is_built_in: false,
                live_model: e.live_model.clone(),
                resume_bytes: 0,
                partial_bytes: 0,
                disk_bytes: None,
                platforms: Vec::new(),
                languages: e.languages.clone(),
                language_choices: e.takes_language().then(|| e.recognised_languages()),
                license: e.license.clone(),
                license_verified: e.license_verified,
                download_hosts: Vec::new(),
                accepts_hotwords: Some(false),
                bytes: e.total_bytes(),
                state: "missing".into(),
                has_model_files: false,
                active_for: Vec::new(),
                platform_supported: true,
            })
            .collect();

        let lang_sets: &[&[&str]] = &[
            &["en"],
            &["pt-BR"],
            &["nb-NO"],
            &["fil"],
            &["iw"],
            &["in"],
            &["ji"],
            &["jw"],
            &["en-US", "pt_BR"],
            &["zh", "ja"],
            &["xx"],
        ];
        for set in lang_sets {
            let langs: Vec<String> = set.iter().map(|s| (*s).to_owned()).collect();
            for (entry, row) in asr_entries.iter().zip(&asr_rows) {
                for l in &langs {
                    let expected = match broscribe_models::language_score(entry, l) {
                        broscribe_models::LanguageSupport::Score(n) => LanguageSupport::Score(n),
                        broscribe_models::LanguageSupport::Unmeasured => {
                            LanguageSupport::Unmeasured
                        }
                        broscribe_models::LanguageSupport::Unsupported => {
                            LanguageSupport::Unsupported
                        }
                    };
                    assert_eq!(
                        language_score(row, l),
                        expected,
                        "language_score mismatch for {} / {}",
                        row.id,
                        l
                    );
                }
                assert_eq!(
                    fit_score(row, &langs),
                    broscribe_models::fit_score(entry, &langs),
                    "fit_score mismatch for {} / {:?}",
                    row.id,
                    langs
                );
                assert_eq!(
                    is_recommended(row, &langs),
                    broscribe_models::is_recommended(entry, &langs),
                    "is_recommended mismatch for {} / {:?}",
                    row.id,
                    langs
                );
            }
            let row_refs: Vec<&ModelRow> = asr_rows.iter().collect();
            let got_ids: Vec<&str> = rank_speech_models(&row_refs, &langs)
                .into_iter()
                .map(|r| r.id.as_str())
                .collect();
            let expected_ids: Vec<&str> =
                broscribe_models::rank_speech_models(&asr_entries, &langs)
                    .into_iter()
                    .map(|e| e.id.as_str())
                    .collect();
            assert_eq!(got_ids, expected_ids, "ranking mismatch for {langs:?}");
        }

        // Empty languages preserves registry order verbatim.
        let row_refs: Vec<&ModelRow> = asr_rows.iter().collect();
        let empty_order: Vec<&str> = rank_speech_models(&row_refs, &[])
            .into_iter()
            .map(|r| r.id.as_str())
            .collect();
        let registry_order: Vec<&str> = asr_rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(empty_order, registry_order);
    }

    #[gpui::test]
    fn first_load_sets_loaded_and_matches_profile_and_coalesces_single_flight_refreshes(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let list_calls = Arc::new(AtomicUsize::new(0));
        let active_calls = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let gate_first = Arc::new(Mutex::new(None::<std::sync::mpsc::Receiver<()>>));

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        *gate_first.lock().unwrap() = Some(release_rx);

        let calls_c = Arc::clone(&list_calls);
        let active_c = Arc::clone(&active_calls);
        let max_c = Arc::clone(&max_concurrent);
        let gate_c = Arc::clone(&gate_first);

        let state = state_with_cli(cx, dir.path(), move |req, _| {
            if req.full_joined().contains("models list") {
                let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                let now_active = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(now_active, Ordering::SeqCst);
                if n == 1
                    && let Some(rx) = gate_c.lock().unwrap().take()
                {
                    let _ = rx.recv();
                }
                active_c.fetch_sub(1, Ordering::SeqCst);
                let state_str = if n % 2 == 1 { "missing" } else { "installed" };
                return Ok(serde_json::json!({
                    "models": [{"id": "acorn", "roles": ["asr"], "state": state_str}],
                    "profile_models": ["acorn"]
                }));
            }
            Ok(serde_json::json!({}))
        });

        let profile = state.read_with(cx, |s, _| s.config().profile.clone());
        let catalog = state.read_with(cx, |s, _| s.model_catalog().clone());
        assert!(!catalog.read_with(cx, |c, _| c.loaded()));
        assert!(!catalog.read_with(cx, |c, _| c.list_matches_profile(&profile)));

        // Start a checked refresh (run #1 blocks on `release_tx`).
        let w1 = catalog.update(cx, |c, cx| c.refresh_checked(cx));
        // While run #1 is in flight, a model mutation supersedes it.
        catalog.update(cx, |c, cx| c.schedule_refresh_for_model_mutation(cx));
        // Release run #1; it must be discarded and run #2 must resolve w1 with "installed".
        release_tx.send(()).unwrap();
        cx.run_until_parked();

        let resolved = futures::executor::block_on(w1).unwrap();
        assert_eq!(resolved.rows[0].state, "installed");
        assert!(catalog.read_with(cx, |c, _| c.loaded()));
        assert!(catalog.read_with(cx, |c, _| c.list_matches_profile(&profile)));
        assert_eq!(list_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "single-flight refresh must never overlap models list processes"
        );

        // Debounced coalescing: multiple schedule_refresh calls collapse into 1 CLI run after 200 ms.
        catalog.update(cx, |c, cx| {
            c.schedule_refresh(cx);
            c.schedule_refresh(cx);
            c.schedule_refresh(cx);
        });
        cx.run_until_parked();
        assert_eq!(list_calls.load(Ordering::SeqCst), 2);
        cx.executor().advance_clock(CATALOG_REFRESH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(list_calls.load(Ordering::SeqCst), 3);

        // A direct refresh also supersedes a pending confirmation.
        let latest = catalog.update(cx, |c, cx| {
            let check = c.refresh_checked(cx);
            c.refresh(cx);
            check
        });
        cx.run_until_parked();
        assert_eq!(
            futures::executor::block_on(latest).unwrap().rows[0].state,
            "missing"
        );
        assert_eq!(list_calls.load(Ordering::SeqCst), 5);
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn doctor_survives_unchanged_incidental_refresh_and_invalidates_on_model_mutation(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_cli(cx, dir.path(), |req, _| {
            if req.full_joined().contains("models list") {
                return Ok(serde_json::json!({
                    "models": [{"id": "acorn", "roles": ["asr"], "state": "installed", "has_model_files": true}],
                    "profile_models": ["acorn"]
                }));
            }
            if req.full_joined().contains("models doctor") {
                return Ok(serde_json::json!({"ok": true, "models": []}));
            }
            Ok(serde_json::json!({}))
        });
        let catalog = state.read_with(cx, |s, _| s.model_catalog().clone());
        catalog.update(cx, |c, cx| c.refresh(cx));
        cx.run_until_parked();

        assert!(catalog.update(cx, |c, cx| c.run_doctor(cx)));
        cx.run_until_parked();
        assert!(catalog.read_with(cx, |c, _| c.doctor().is_some_and(Result::is_ok)));

        // Unchanged incidental refresh preserves doctor report.
        catalog.update(cx, |c, cx| c.schedule_refresh(cx));
        cx.executor().advance_clock(CATALOG_REFRESH_DEBOUNCE);
        cx.run_until_parked();
        assert!(
            catalog.read_with(cx, |c, _| c.doctor().is_some_and(Result::is_ok)),
            "unchanged incidental refresh must preserve doctor report"
        );

        // External model mutation invalidates doctor immediately even when file size/state is identical.
        catalog.update(cx, |c, cx| c.schedule_refresh_for_model_mutation(cx));
        assert!(catalog.read_with(cx, |c, _| c.doctor().is_none()));
        cx.executor().advance_clock(CATALOG_REFRESH_DEBOUNCE);
        cx.run_until_parked();
        assert!(catalog.read_with(cx, |c, _| c.doctor().is_none()));
    }

    #[gpui::test]
    fn cancel_during_reap_routes_through_finish_pull_without_spawning_child(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let pull_spawned = Arc::new(AtomicUsize::new(0));
        let spawned_c = Arc::clone(&pull_spawned);
        let state = state_with_cli(cx, dir.path(), move |req, _| {
            if req.full_joined().contains("models pull") {
                spawned_c.fetch_add(1, Ordering::SeqCst);
            }
            Ok(serde_json::json!({
                "models": [
                    {"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "missing"},
                    {"id": "clover", "display_name": "Clover", "roles": ["asr"], "state": "installed", "active_for": ["asr"]}
                ]
            }))
        });
        let catalog = state.read_with(cx, |s, _| s.model_catalog().clone());
        let list = parse_models_list(&serde_json::json!({
            "models": [
                {"id": "acorn", "display_name": "Acorn", "roles": ["asr"], "state": "missing"},
                {"id": "clover", "display_name": "Clover", "roles": ["asr"], "state": "installed", "active_for": ["asr"]}
            ]
        }));
        catalog.update(cx, |c, cx| c.set_list_for_tests(list, cx));

        // Hold an artificial pending reap future for an earlier cancelled ASR test.
        let (reap_tx, reap_rx) = oneshot::channel::<()>();
        catalog.update(cx, |c, cx| {
            let pending = cx
                .spawn(async move |_, _| {
                    let _ = reap_rx.await;
                })
                .shared();
            c.asr_test_pending_cancel = Some(pending);
        });

        let started = catalog.update(cx, |c, cx| {
            let ok = c.pull_model(
                PullRequest {
                    id: "acorn".into(),
                    accepted_license: None,
                    use_after_role: Some("asr".into()),
                },
                cx,
            );
            assert!(ok);
            // Synchronously Running(None) and `using` is set.
            assert_eq!(c.pulls().get("acorn"), Some(&PullState::Running(None)));
            assert_eq!(c.using(), Some(&("asr".into(), "acorn".into())));
            // Cancel immediately while still waiting on the reap future!
            c.cancel_pull("acorn", cx);
            assert_eq!(c.pulls().get("acorn"), Some(&PullState::Cancelling));
            ok
        });
        assert!(started);

        // Release reap wait and let task finish.
        reap_tx.send(()).unwrap();
        cx.run_until_parked();

        assert_eq!(
            pull_spawned.load(Ordering::SeqCst),
            0,
            "CLI pull child must never spawn when cancelled during reap wait"
        );
        catalog.read_with(cx, |c, _| {
            assert_eq!(c.pulls().get("acorn"), Some(&PullState::Cancelled));
            assert!(c.pull_cancels_empty_for_tests());
            assert_eq!(c.using(), None);
            for locale in Locale::ALL {
                let result = c.role_outcome("asr").unwrap();
                assert_eq!(result.kind, StatusKind::Info);
                assert_eq!(
                    result.words_in(locale),
                    i18n::fmt_in(locale, Key::FeedbackModelStillUsing, &[("name", "Clover")])
                );
            }
        });
    }

    #[gpui::test]
    fn a_reverted_model_switch_cannot_claim_success(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let data = resolve_paths(&FakePaths::new(dir.path())).unwrap().data_dir;
        let state = state_with_cli(cx, dir.path(), move |req, _| {
            if req.joined().starts_with("models use asr acorn") {
                let mut config = Config::default();
                let original = std::mem::replace(&mut config.profile.asr, "acorn".into());
                config.save(&data).unwrap();
                config.profile.asr = original;
                config.save(&data).unwrap();
            }
            Ok(serde_json::json!({}))
        });
        state.update(cx, |s, cx| {
            s.model_catalog().update(cx, |catalog, cx| {
                assert!(catalog.use_model(
                    UseModelRequest {
                        role: "asr".into(),
                        id: "acorn".into(),
                        display_name: None,
                        require_installed: false,
                        allow_unverified: false,
                        expected_search: None,
                        preselect_asr_from: None,
                        from_pull: false,
                    },
                    cx
                ));
            })
        });
        cx.run_until_parked();
        state.read_with(cx, |s, cx| {
            assert_eq!(s.config().revision(), 2);
            assert_eq!(s.config().profile, Config::default().profile);
            assert!(s.model_catalog().read(cx).role_outcome("asr").is_none());
        });
    }

    #[gpui::test]
    fn asr_example_requires_a_returned_model_id(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_cli(cx, dir.path(), |_, _| {
            Ok(serde_json::json!({"transcript": "example"}))
        });
        let model = Config::default().profile.asr;
        let catalog = state.read_with(cx, |s, _| s.model_catalog().clone());
        catalog.update(cx, |c, cx| {
            c.set_list_for_tests(
                parse_models_list(&serde_json::json!({
                    "models": [{"id": model, "state": "installed", "roles": ["asr"]}]
                })),
                cx,
            );
            assert!(c.start_asr_test(model, None, cx));
        });
        cx.run_until_parked();
        catalog.read_with(cx, |c, _| assert_eq!(c.asr_test(), &AsrTestState::Idle));
    }

    #[gpui::test]
    fn remote_search_provider_display_name_is_preserved_in_outcome(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let data = resolve_paths(&FakePaths::new(dir.path())).unwrap().data_dir;
        let state = state_with_cli(cx, dir.path(), move |req, _| {
            if req
                .joined()
                .starts_with("models use text_embedding remote-embed")
            {
                let mut config = Config::default();
                config.profile.text_embedding = "remote-embed".into();
                config.save(&data).unwrap();
            }
            Ok(serde_json::json!({}))
        });
        let catalog = state.read_with(cx, |s, _| s.model_catalog().clone());
        assert!(catalog.update(cx, |c, cx| {
            c.use_model(
                UseModelRequest {
                    role: "text_embedding".into(),
                    id: "remote-embed".into(),
                    display_name: Some("Acorn Cloud Embeddings".into()),
                    allow_unverified: false,
                    require_installed: true,
                    expected_search: None,
                    preselect_asr_from: None,
                    from_pull: false,
                },
                cx,
            )
        }));
        cx.run_until_parked();
        catalog.read_with(cx, |c, _| {
            for locale in Locale::ALL {
                let result = c.role_outcome("text_embedding").unwrap();
                let role = i18n::t_in(locale, Key::SettingsSpeechSearchHeading).to_lowercase();
                let expected = i18n::fmt_in(
                    locale,
                    Key::SpeechModelsRoleSelected,
                    &[("name", "Acorn Cloud Embeddings"), ("role", &role)],
                );
                assert_eq!(result.kind, StatusKind::Done);
                assert_eq!(result.words_in(locale), expected);
            }
        });
    }

    #[gpui::test]
    fn removal_after_asr_cancel_waits_for_the_child_even_when_idle(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let requested = Arc::new(AtomicBool::new(false));
        let flag = requested.clone();
        let state = state_with_cli(cx, dir.path(), move |req, _| {
            if req.joined() == "models remove --yes -- acorn" {
                flag.store(true, Ordering::SeqCst);
                return Err(CliError::answered("io", "/synthetic/private/acorn"));
            }
            Ok(serde_json::json!({}))
        });
        let catalog = state.read_with(cx, |s, _| s.model_catalog().clone());
        let (tx, rx) = oneshot::channel::<()>();
        let future = catalog.update(cx, |c, cx| {
            let pending = cx
                .spawn(async move |_, _| {
                    let _ = rx.await;
                })
                .shared();
            c.asr_test_pending_cancel = Some(pending.clone());
            cx.spawn(async move |_, _| pending.await).detach();
            assert_eq!(c.asr_test(), &AsrTestState::Idle);
            c.cancel_asr_test(false, cx)
        });
        assert!(future.is_some());
        assert!(future.as_ref().unwrap().peek().is_none());
        assert!(catalog.update(cx, |c, cx| c.remove_model("acorn".into(), cx)));
        cx.run_until_parked();
        assert!(!requested.load(Ordering::SeqCst));
        tx.send(()).unwrap();
        cx.run_until_parked();
        assert!(future.unwrap().peek().is_some());
        assert!(requested.load(Ordering::SeqCst));
        catalog.read_with(cx, |catalog, _| {
            let (id, result) = catalog.removal().unwrap();
            assert_eq!(id, "acorn");
            assert_eq!(result.kind, StatusKind::Failed);
            for locale in Locale::ALL {
                let what = i18n::fmt_in(locale, Key::FeedbackModelDelete, &[("name", "acorn")]);
                assert_eq!(
                    result.words_in(locale),
                    failure_text(&what, i18n::t_in(locale, Key::FeedbackCauseFile), "")
                );
            }
        });
    }

    #[gpui::test]
    async fn spawn_pull_runs_on_dedicated_thread_without_starving_background_pool(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let installed = r#"{"installed":"synthetic-model"}"#;
        let cli_path = crate::test_support::write_cli(
            &dir.path().join("synthetic-pull"),
            &format!(
                "echo 'synthetic-model: 25% of 1 MB' >&2\ntest \"$(cat)\" = C || exit 2\necho '{installed}'\n"
            ),
            &format!(
                "fx_eecho 'synthetic-model: 25% of 1 MB';if($fx_in.ReadByte() -ne 67 -or $fx_in.ReadByte() -ne -1){{exit 2}};fx_echo {}",
                crate::test_support::ps_str(installed)
            ),
        );
        let cli = crate::test_support::runner(cli_path, dir.path().join("lib"));
        let (task, mut progress, cancel) =
            spawn_pull(cli, "synthetic-model".into(), None, &cx.executor());

        assert_eq!(progress.next().await, Some(25));
        // While the model download child is blocked waiting on stdin, GPUI's
        // background executor stays free for other work.
        let pool_answer = cx.background_executor.spawn(async { 99usize }).await;
        assert_eq!(pool_answer, 99);

        cancel.cancel();
        let result = task.await;
        assert_eq!(result.unwrap()["installed"], "synthetic-model");
        assert_eq!(progress.next().await, None);
    }
}
