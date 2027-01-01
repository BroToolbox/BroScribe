//! User configuration: `<data_dir>/config.toml`.
//!
//! Every write goes through one per-data-directory OS file lock
//! (`<data_dir>/config.lock`), whatever library the config names, and is a
//! compare-and-swap on the persisted [`Config::revision()`]: [`Config::save`]
//! refuses a snapshot older than the file (`config_stale`) instead of
//! overwriting someone else's change, and [`Config::update`] edits a fresh
//! read under the same lock.
//!
//! Lock order: the config lock is a leaf. A holder of the library, queue or
//! session lock may take it. A holder must not acquire another lock, run a
//! model or use the network. [`Config::update`] callbacks also must not touch
//! the library. Internal writes through an already-held library writer can
//! use [`Config::with_current`] to keep the policy stable during the save.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use crate::confirmation::Preview;
use crate::dictation_config::DictationConfig;
use crate::schema::{Handling, Source};
use crate::{Error, Result, fsutil};

pub const CONFIG_FILE: &str = "config.toml";
/// The data directory's config write lock (empty file).
pub const CONFIG_LOCK_FILE: &str = "config.lock";
/// Error code: the snapshot being saved is older than `config.toml`.
pub const CONFIG_STALE: &str = "config_stale";
/// Error code: another writer held the config lock for the whole wait.
pub const CONFIG_BUSY: &str = "config_busy";
/// How long a config write waits for the lock before `config_busy`.
pub const CONFIG_LOCK_WAIT: Duration = Duration::from_secs(5);

/// Minimum detected speech before an optional enrollment confirmation is compared.
pub const CONFIRM_MIN_SPEECH_S: f64 = 8.0;
/// Elapsed-time guidance; detected speech is measured only after capture stops.
pub const CONFIRM_TARGET_CAPTURE_S: u64 = 15;
/// Shared capture cap; the CLI records for this long, while the app can stop early.
pub const CONFIRM_MAX_CAPTURE_S: u64 = 25;
/// Longest language tag in bytes (live language frames and preferred-language config).
pub const MAX_LANGUAGE_BYTES: usize = 64;
/// Maximum number of entries in `preferred_languages`.
pub const MAX_PREFERRED_LANGUAGES: usize = 32;
/// Default minimum talk time for unnamed voices in the main Review queue.
pub const REVIEW_MIN_SPEECH_S: f64 = 3.0;

/// One local snapshot. No capture, transcript text or provider request is needed.
#[derive(Serialize, Deserialize)]
pub struct WordUsage {
    pub revision: u64,
    pub model: String,
    pub summary_providers: Vec<String>,
    pub terms: Vec<TermUsage>,
}

#[derive(Serialize, Deserialize)]
pub struct TermUsage {
    pub word: String,
    pub recognition: WordHint,
    /// Actual line eligible for the default summary chain, after filtering.
    pub summary_word: Option<String>,
    /// At least one approved, local-only spelling has this exact output.
    pub local_spelling: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WordHint {
    Prepared,
    Skipped,
    Unsupported,
    Unavailable,
}

fn validate_review_min_speech_s(seconds: f64) -> Result<()> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(Error::InvalidInput(
            "review_min_speech_s must be a finite number of seconds greater than or equal to zero"
                .into(),
        ));
    }
    Ok(())
}

/// Leaves a section that nobody changed out of the file.
fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Persisted write counter: missing file or a file written before it
    /// existed reads as 0; each successful write stores the next value.
    /// Maintained only by [`Config::save`] / [`Config::update`].
    revision: u64,
    /// Library folder; the platform default when unset.
    pub library: Option<PathBuf>,
    /// BCP 47 tag used when an import names no language.
    pub default_language: Option<String>,
    /// Ordered preferred languages for model scoring and pickers (design §4).
    #[serde(
        default,
        skip_serializing_if = "PreferredLanguages::is_empty",
        deserialize_with = "deserialize_preferred_languages"
    )]
    preferred_languages: PreferredLanguages,
    /// Show a consent reminder in the recording panel; no effect on recording policy.
    pub consent_reminder: bool,
    pub import_handling: Handling,
    /// Terms passed to models that accept hotwords.
    pub hotwords: Vec<String>,
    /// Monotonic high-water mark of allocated custom HTTP provider IDs
    /// (`openai-http-<12 hex>`); never cleared or lowered on removal so a
    /// clock rollback after deletion cannot reuse an older ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_custom_http_provider_id: Option<String>,
    #[serde(skip_serializing_if = "is_default")]
    pub dictation: DictationConfig,
    pub profile: Profile,
    /// Naming thresholds per speaker-embedding model ID (design §8.3).
    pub identity: BTreeMap<String, Thresholds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_min_speech_s: Option<f64>,
    /// Second checks of already confirmed names (design §6.4).
    #[serde(skip_serializing_if = "is_default")]
    pub identity_checks: IdentityCheckConfig,
    /// Explicit grouping choices. Their thresholds live in `identity` and
    /// take precedence over the grouping floor fitted by calibration.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    speaker_grouping_presets: BTreeMap<String, SpeakerGroupingPreset>,
    /// Per-model naming choices. Named presets resolve from the current release.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    speaker_naming_presets: BTreeMap<String, SpeakerNamingPreset>,
    #[serde(default = "SetupProgress::legacy")]
    pub setup: SetupProgress,
    /// What happens to recordings the library owns (design §7.2).
    pub retention: Retention,
    /// What to do with manual actions linked to a deleted meeting.
    #[serde(skip_serializing_if = "is_default")]
    pub actions: ActionsConfig,
    /// When enrichment runs on its own (plan §9.8).
    pub auto_enrich: AutoEnrich,
    /// Names the user's choice to have each recorded meeting summarized on
    /// its own and who receives them (design §8.4), as
    /// [`Self::recorded_approval`] reads it; absent: only on request. A
    /// separate key, so an older version ignores it instead of refusing the
    /// file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_enrich_recorded_opt_in: Option<String>,
    /// The built-in summary's saved instructions (`[enrichment]`).
    #[serde(skip_serializing_if = "is_default")]
    pub enrichment: EnrichmentConfig,
    /// Meeting templates (`[templates]`).
    #[serde(skip_serializing_if = "is_default")]
    pub templates: TemplatesConfig,
    /// Enrichment and remote-embedding providers by registry provider ID;
    /// a provider absent here is disabled.
    pub providers: BTreeMap<String, ProviderConfig>,
    /// User overrides of meeting-app recording policies.
    pub detect: DetectConfig,
    /// Per-device-pair recording setup overrides.
    pub audio_setup_overrides: Vec<AudioSetupOverride>,
    /// Integration settings are interpreted by broscribe-integrations.
    /// Preserve provider-specific and future keys on unrelated config saves.
    #[serde(skip_serializing_if = "toml::Table::is_empty")]
    pub integration: toml::Table,
    /// Echo handling chosen by the audio check (design §4.1 step 5),
    /// per microphone and output route, measured on the average.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio_checks: Vec<AudioCheckChoice>,
    /// Older helpers treat every entry in audio_checks as an average.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub channel_audio_checks: Vec<AudioCheckChoice>,
    /// Capture devices (`[audio]`).
    #[serde(skip_serializing_if = "is_default")]
    pub audio: AudioConfig,
    /// Agent access through MCP (`[mcp]`).
    #[serde(skip_serializing_if = "is_default")]
    pub mcp: McpConfig,
    /// The BroScribe skill for AI agents (`[agents]`).
    #[serde(skip_serializing_if = "is_default")]
    pub agents: AgentsSettings,
    /// App behaviour (`[app]`).
    #[serde(skip_serializing_if = "is_default")]
    pub app: AppConfig,
    /// What runs alongside a recording's live transcript (`[live]`).
    #[serde(skip_serializing_if = "is_default")]
    pub live: LiveConfig,
    /// Meeting-app reader behaviour (`[readers]`).
    #[serde(skip_serializing_if = "is_default")]
    pub readers: ReadersConfig,
    /// Local requests to read document text (`[visual_context]`).
    #[serde(skip_serializing_if = "is_default")]
    pub visual_context: VisualContextRequests,
    /// Reading presentation (`[appearance]`).
    #[serde(skip_serializing_if = "is_default")]
    pub appearance: AppearanceConfig,
    /// Export picker preferences.
    #[serde(skip_serializing_if = "is_default")]
    pub export: ExportConfig,
    /// The signed updater's overrides (`[updates]`); validated by
    /// `broscribe-updates` before use.
    #[serde(skip_serializing_if = "is_default")]
    pub updates: UpdateSettings,
    /// System notifications (`[notifications]`).
    #[serde(skip_serializing_if = "is_default")]
    pub notifications: NotificationsSettings,
    /// Calendar use beyond the agenda (`[calendar]`).
    #[serde(skip_serializing_if = "is_default")]
    pub calendar: CalendarConfig,
    /// Builds skipped by the user for OS update notifications (`[update_skips]`),
    /// keyed by canonical updater feed scope (`UpdateConfig::feed_scope`).
    /// Stored at the top level rather than inside `[updates]` so older binaries
    /// whose `UpdateSettings` uses `deny_unknown_fields` ignore it on rollback.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub update_skips: BTreeMap<String, u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionsConfig {
    pub on_meeting_delete: MeetingDeleteActions,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingDeleteActions {
    #[default]
    Ask,
    Keep,
    Delete,
}

/// `[identity_checks]`: independent of the thresholds for suggesting names.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityCheckConfig {
    /// An alert requires a strict majority of reference recordings below
    /// this cosine similarity. Provisional until calibrated on real data.
    pub similarity_floor: f32,
}

impl Default for IdentityCheckConfig {
    fn default() -> Self {
        Self {
            similarity_floor: 0.35,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportConfig {
    pub last_dir: Option<PathBuf>,
}

/// `[enrichment]`: the user's default instructions for the built-in summary.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichmentConfig {
    /// What summaries should focus on (emphasis, language, length); placed
    /// in a delimited preferences block of the prompt, never able to change
    /// the reply's schema. At most [`INSTRUCTIONS_MAX_CHARS`] characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// ID of the template whose structure the summary follows by default.
    /// Independent of `[templates] auto`; `None` is the Standard summary. A
    /// run falls back to Standard (with a note) when it no longer exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_template: Option<String>,
}

/// `[templates]`: which templates run on their own after enrichment.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TemplatesConfig {
    /// Template IDs run after each automatic enrichment, only when
    /// [`Config::auto_enriches`] and a consented provider permit it. Empty by
    /// default.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auto: Vec<String>,
}

/// Longest user instructions accepted for the summary or a template run.
pub const INSTRUCTIONS_MAX_CHARS: usize = 4_000;

/// Checks user instructions: at most [`INSTRUCTIONS_MAX_CHARS`] characters
/// and no control characters other than newlines and tabs. `invalid_input`
/// otherwise. An empty text is valid (no instructions).
pub fn validate_instructions(text: &str) -> Result<()> {
    if text.chars().count() > INSTRUCTIONS_MAX_CHARS {
        return Err(Error::InvalidInput(format!(
            "instructions are longer than {INSTRUCTIONS_MAX_CHARS} characters"
        )));
    }
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(Error::InvalidInput(
            "instructions contain control characters".into(),
        ));
    }
    Ok(())
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// UID of the microphone recordings use while it is connected (`audio
    /// pin`); the system default input otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_mic: Option<String>,
    /// One-based microphone channel per stable device ID. Missing means average.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mic_channels: BTreeMap<String, std::num::NonZeroU16>,
}

impl AudioConfig {
    fn preferred_channel(&self, uid: &str) -> Option<std::num::NonZeroU16> {
        // Core Audio reports raw UIDs for setup. CPAL prefixes picker IDs.
        self.mic_channels
            .get(uid)
            .or_else(|| self.mic_channels.get(&format!("coreaudio:{uid}")))
            .copied()
    }

    fn recording_channel(&self, uid: &str) -> Option<std::num::NonZeroU16> {
        // PipeWire's default stream is a mix, even if the device list names
        // the node it follows. Only a pin opens that node directly.
        if !crate::audio::supports_input_channel(uid)
            || (uid.starts_with("pipewire:") && self.pinned_mic.as_deref() != Some(uid))
        {
            return None;
        }
        self.preferred_channel(uid)
    }

    pub fn can_calibrate(&self, uid: &str, measured: Option<std::num::NonZeroU16>) -> bool {
        measured == self.preferred_channel(uid) && measured == self.recording_channel(uid)
    }
}

/// `[mcp]`: whether `broscribe mcp` serves agents, and which tools it lists.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Unset means off. Connecting AI tools requires explicit opt-in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The tools agents see (design §11). Unset means Basic; an install
    /// that turned MCP on before this setting existed reports that default
    /// as `defaulted_from_upgrade` until a selection is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<McpToolsConfig>,
}

/// `[mcp] tools`: a preset name or an explicit list of tool names. The
/// names are checked against the server's catalog by `broscribe-cli`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpToolsConfig {
    Preset(McpToolsPreset),
    List(Vec<String>),
}

/// The named tool sets of `[mcp] tools`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpToolsPreset {
    /// The 12 everyday read tools; the default.
    Basic,
    /// Every tool that only reads.
    Read,
    /// Every tool.
    All,
}

impl McpToolsPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Read => "read",
            Self::All => "all",
        }
    }
}

/// `[agents]`: the BroScribe skill for AI agents (design §11).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsSettings {
    /// Unset means on: the app keeps the skill installed and current.
    /// `agents install` saves `true` and `agents uninstall` saves `false`,
    /// so an opt-out is never undone by an upgrade.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_enabled: Option<bool>,
}

impl AgentsSettings {
    /// Whether the skill may be installed; on when unset.
    pub fn skill_enabled(&self) -> bool {
        self.skill_enabled != Some(false)
    }
}

/// `[app]`: desktop app behaviour.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// The agent opens the menu-bar app (no window) when it starts at
    /// login; unset means on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_at_login: Option<bool>,
    /// Show the macOS menu-bar item. Unset means on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_status_item: Option<bool>,
    /// Exclude Recording controls from supported screen-capture APIs.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hide_controls_from_screen_sharing: bool,
    /// App UI language (`system`, `en-US`, `pt-BR`, `fr-FR`). Unset means `system`.
    #[serde(skip_serializing_if = "is_default")]
    pub language: AppLanguage,
}

/// Normalizes a POSIX/BCP-47 locale tag by stripping any `@modifier`,
/// `.codeset`, trimming whitespace, and replacing `_` with `-`.
pub fn normalize_locale_tag(raw: &str) -> Option<String> {
    let normalized = raw.split(['@', '.']).next()?.trim().replace('_', "-");
    (!normalized.is_empty()).then_some(normalized)
}

/// Returns whether a normalized locale tag denotes the default POSIX `C` or
/// `POSIX` locale.
pub fn is_posix_c_locale(locale: &str) -> bool {
    locale.eq_ignore_ascii_case("C") || locale.eq_ignore_ascii_case("POSIX")
}

/// Supported BroScribe UI locales.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Locale {
    #[default]
    EnUs,
    PtBr,
    FrFr,
}

impl Locale {
    /// Every shipped UI locale, in picker display order.
    pub const ALL: [Locale; 3] = [Locale::EnUs, Locale::PtBr, Locale::FrFr];

    /// Canonical BCP-47 tag saved to config and emitted on CLI/MCP.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::EnUs => "en-US",
            Self::PtBr => "pt-BR",
            Self::FrFr => "fr-FR",
        }
    }

    /// Matches a canonical saved locale tag (`"en-US"`, `"pt-BR"`, `"fr-FR"`).
    pub fn from_tag(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|locale| locale.tag() == raw)
    }

    /// Native autonym with region shown in the App language picker.
    pub const fn autonym(self) -> &'static str {
        match self {
            Self::EnUs => "English (United States)",
            Self::PtBr => "Português (Brasil)",
            Self::FrFr => "Français (France)",
        }
    }

    /// Maps an OS locale tag (BCP-47 or normalized POSIX) to a supported locale:
    /// checks exact tag first, then primary language subtag.
    pub fn from_os_tag(raw: &str) -> Option<Self> {
        let normalized = normalize_locale_tag(raw)?;
        if is_posix_c_locale(&normalized) {
            return None;
        }
        for locale in Self::ALL {
            if normalized.eq_ignore_ascii_case(locale.tag()) {
                return Some(locale);
            }
        }
        let primary = normalized.split('-').next().unwrap_or(&normalized);
        match primary.to_ascii_lowercase().as_str() {
            "en" => Some(Self::EnUs),
            "pt" => Some(Self::PtBr),
            "fr" => Some(Self::FrFr),
            _ => None,
        }
    }
}

/// Configured `[app] language` preference (`system`, `en-US`, `pt-BR`, `fr-FR`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum AppLanguage {
    #[default]
    System,
    Fixed(Locale),
    /// Unrecognized tag loaded from config (e.g., from a newer build); resolves to
    /// `System` while keeping the raw tag untouched if another setting is saved.
    Unknown(String),
}

impl AppLanguage {
    pub const fn as_canonical_str(&self) -> &'static str {
        match self {
            Self::System | Self::Unknown(_) => "system",
            Self::Fixed(locale) => locale.tag(),
        }
    }

    pub fn unknown_stored(&self) -> Option<&str> {
        match self {
            Self::Unknown(raw) => Some(raw.as_str()),
            Self::System | Self::Fixed(_) => None,
        }
    }

    /// Resolves this preference against ordered OS preferred locales.
    pub fn resolve(&self, preferred: &[String]) -> Locale {
        match self {
            Self::Fixed(locale) => *locale,
            Self::System | Self::Unknown(_) => preferred
                .iter()
                .find_map(|tag| Locale::from_os_tag(tag))
                .unwrap_or(Locale::EnUs),
        }
    }
}

impl Serialize for AppLanguage {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::System => serializer.serialize_str("system"),
            Self::Fixed(locale) => serializer.serialize_str(locale.tag()),
            Self::Unknown(raw) => serializer.serialize_str(raw),
        }
    }
}

impl<'de> Deserialize<'de> for AppLanguage {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw == "system" {
            Ok(Self::System)
        } else if let Some(locale) = Locale::from_tag(&raw) {
            Ok(Self::Fixed(locale))
        } else {
            tracing::warn!(
                language = %raw.escape_debug(),
                "unrecognized [app] language in config; falling back to system"
            );
            Ok(Self::Unknown(raw))
        }
    }
}

/// `[live]`: what runs alongside a recording's live transcript.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveConfig {
    /// Live speaker identification while recording (provisional voices and
    /// suggested names); unset means on. Turning it off never stops the
    /// capture or the live transcript, and the final pass identifies
    /// speakers as always.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<bool>,
    /// Explicit opt-in (off by default) to show the user's own person as a
    /// live *suggestion* when the speaker model has no calibrated
    /// thresholds. It never names automatically, enrolls a voice or changes
    /// any threshold; the user still confirms each suggestion.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_uncalibrated_me_suggestions: bool,
    /// Final lines from one diarized speaker needed to confirm a live name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promotion_min_lines: Option<std::num::NonZeroUsize>,
}

impl LiveConfig {
    pub fn promotion_min_lines(&self) -> usize {
        self.promotion_min_lines
            .map_or(Self::MIN_PROMOTION_LINES, std::num::NonZeroUsize::get)
            .max(Self::MIN_PROMOTION_LINES)
    }

    pub const MIN_PROMOTION_LINES: usize = 2;
}

/// How speaking-activity evidence from meeting-app UIs names diarized speakers
/// when captions are absent or silent (design §6.4, §9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSpeakerNaming {
    /// Name the speaker automatically (weak voiceprint; new people carry
    /// `needs_review`), matching caption behaviour.
    #[default]
    Auto,
    /// Offer the matched person as a one-click suggestion without auto-naming.
    Suggest,
    /// Ignore UI speaking-activity intervals for speaker naming.
    Off,
}

impl UiSpeakerNaming {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Suggest => "suggest",
            Self::Off => "off",
        }
    }
}

/// Stable exclusion key, never a path, window title or process ID. Use the
/// same spelling rules for native targets, the picker and saved preferences.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct VisualAppId(String);

impl VisualAppId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse(value: &str) -> Result<Self> {
        if value.len() > 255
            || value.trim() != value
            || !value.bytes().any(|b| b.is_ascii_alphanumeric())
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+ ()".contains(&b))
        {
            return Err(Error::InvalidInput(
                "Unsupported application identifier".into(),
            ));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
}

impl TryFrom<String> for VisualAppId {
    type Error = Error;

    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

/// Which sessions may offer to read document text. Neither preference
/// grants access to a window or permission to save or send anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "toml::Table")]
pub struct VisualContextRequests {
    pub dictation: bool,
    pub meetings: bool,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub excluded_apps: BTreeSet<VisualAppId>,
}

/// Extra veto for a pending document request while file notifications are
/// delayed. Keep neither the settings nor any document data in the worker.
pub struct VisualSettingsSnapshot {
    data_dir: PathBuf,
    version: crate::cleanup::FileVersion,
    content: crate::ledger::Mark,
}

impl VisualSettingsSnapshot {
    // Only the optional document path imposes this budget. A profile too
    // large to check repeatedly can still be opened and used for recording.
    const LIMIT: usize = 4 * 1024 * 1024;

    /// Worker only. Parse the same bytes whose version we will recheck.
    pub fn load(data_dir: &Path) -> Option<(Self, Config)> {
        let store = crate::cleanup::StoreRoot::open(data_dir).ok()??;
        let (version, bytes) = store
            .read_versioned_file(&Config::path(data_dir), Self::LIMIT)
            .ok()??;
        let models = store
            .read_versioned_file(&data_dir.join("models.toml"), Self::LIMIT)
            .ok()?;
        let (config, _) = Config::load_effective_from_bytes(
            data_dir,
            Some(&bytes),
            Some(models.as_ref().map(|(_, bytes)| bytes.as_slice())),
        )
        .ok()?;
        let snapshot = Self {
            data_dir: data_dir.to_owned(),
            version,
            content: crate::ledger::full_bytes_mark(&bytes),
        };
        snapshot.current().then_some((snapshot, config))
    }

    /// Reopen through the current profile path. A replacement with the same
    /// bytes must expire the selection too. A content check also catches
    /// in-place edits on volumes with coarse timestamps.
    pub fn current(&self) -> bool {
        let Ok(Some(store)) = crate::cleanup::StoreRoot::open(&self.data_dir) else {
            return false;
        };
        let path = Config::path(&self.data_dir);
        matches!(store.read_versioned_file(&path, Self::LIMIT),
            Ok(Some((version, bytes))) if version == self.version && self.content.matches_bytes(&bytes))
    }
}

// Derived struct deserialization also accepts positional arrays. Require
// a table of named preferences, ignoring future keys on rollback.
impl TryFrom<toml::Table> for VisualContextRequests {
    type Error = String;

    fn try_from(mut values: toml::Table) -> std::result::Result<Self, Self::Error> {
        let preference = |key: &str| match values.get(key) {
            None => Ok(false),
            Some(value) => value
                .as_bool()
                .ok_or_else(|| format!("visual_context.{key} must be a boolean")),
        };
        Ok(Self {
            dictation: preference("dictation")?,
            meetings: preference("meetings")?,
            excluded_apps: match values.remove("excluded_apps") {
                None => BTreeSet::new(),
                Some(value) => value.try_into().map_err(
                    |_| "visual_context.excluded_apps must be a list of application identifiers",
                )?,
            },
        })
    }
}

/// `[readers]`: meeting-app accessibility and optional visual/OCR fallback.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReadersConfig {
    /// How UI speaking-activity intervals (without captions) name speakers.
    /// Unset defaults to [`UiSpeakerNaming::Auto`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_activity: Option<UiSpeakerNaming>,
    /// Allow in-memory visual/OCR fallback when accessibility alone cannot
    /// read speaking indicators or tile names and Screen Recording is already
    /// granted (never prompts; never writes images to disk or network).
    /// Unset defaults to `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visual_fallback: Option<bool>,
}

impl ReadersConfig {
    pub fn speaker_activity_mode(&self) -> UiSpeakerNaming {
        self.speaker_activity.unwrap_or_default()
    }

    pub fn visual_fallback_enabled(&self) -> bool {
        self.visual_fallback.unwrap_or(true)
    }
}

/// Minutes before a calendar meeting's start that its reminder may use.
pub const CALENDAR_LEAD_CHOICES: [u8; 3] = [0, 1, 5];
/// Recording time (pauses excluded) after which the long-recording reminder fires.
pub const LONG_RECORDING_S: f64 = 2.0 * 60.0 * 60.0;

/// `[notifications]`: which system notifications BroScribe posts. The
/// low-disk warning while recording is always on and has no switch here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsSettings {
    /// A meeting app on "Ask first" started a call. Off hides only the
    /// system notification: the Record or Ignore prompt stays in the app
    /// and the menu bar, and the app's policy is unchanged.
    pub meeting_started_ask: bool,
    /// Remind before a calendar meeting starts, with a Record button:
    /// `0`, `1` or `5` minutes before, or `"off"` (`None`).
    #[serde(with = "lead_minutes")]
    pub calendar_lead_minutes: Option<u8>,
    /// An active recording passed [`LONG_RECORDING_S`].
    pub long_recording_reminder: bool,
    /// A recording's final transcript is ready.
    pub transcript_ready: bool,
    /// A summary or template result is ready.
    pub summary_ready: bool,
    /// Daily digest of voices waiting for a name.
    pub voices_waiting: bool,
    /// Daily digest, from 09:00 local time, of open actions owned by Me, due or overdue.
    pub actions_due_today: bool,
    /// Play the system notification sound.
    pub sound: bool,
    /// Show meeting titles in notifications; off replaces them before posting.
    pub show_meeting_title: bool,
}

impl Default for NotificationsSettings {
    fn default() -> Self {
        Self {
            meeting_started_ask: true,
            calendar_lead_minutes: Some(1),
            long_recording_reminder: true,
            transcript_ready: true,
            summary_ready: true,
            voices_waiting: true,
            actions_due_today: true,
            sound: true,
            show_meeting_title: true,
        }
    }
}

impl NotificationsSettings {
    /// `invalid_input` unless `minutes` is off or one of [`CALENDAR_LEAD_CHOICES`].
    pub fn set_calendar_lead_minutes(&mut self, minutes: Option<u8>) -> Result<()> {
        validate_lead(minutes).map_err(Error::InvalidInput)?;
        self.calendar_lead_minutes = minutes;
        Ok(())
    }
}

fn validate_lead(minutes: Option<u8>) -> std::result::Result<(), String> {
    match minutes {
        Some(m) if !CALENDAR_LEAD_CHOICES.contains(&m) => Err(format!(
            "calendar_lead_minutes must be 0, 1, 5 or \"off\", not {m}"
        )),
        _ => Ok(()),
    }
}

/// `calendar_lead_minutes`: a number of minutes, or `"off"`.
mod lead_minutes {
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(value: &Option<u8>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(minutes) => s.serialize_u8(*minutes),
            None => s.serialize_str("off"),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Minutes(i64),
            Word(String),
        }
        let value = match Raw::deserialize(d)? {
            Raw::Word(word) if word == "off" => None,
            Raw::Word(word) => {
                return Err(D::Error::custom(format!(
                    "calendar_lead_minutes must be 0, 1, 5 or \"off\", not {word:?}"
                )));
            }
            Raw::Minutes(minutes) => Some(u8::try_from(minutes).map_err(|_| {
                D::Error::custom(format!(
                    "calendar_lead_minutes must be 0, 1, 5 or \"off\", not {minutes}"
                ))
            })?),
        };
        super::validate_lead(value).map_err(D::Error::custom)?;
        Ok(value)
    }
}

/// `[calendar]`: how calendar data is used beyond the agenda.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CalendarConfig {
    /// Count calendar invitees as people likely in the meeting when
    /// suggesting names. Unset means on. Off ignores calendar-only
    /// attendance in every suggestion roster; the stored attendees, titles,
    /// the agenda and recognition words are unaffected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_invitees_for_suggestions: Option<bool>,
}

impl CalendarConfig {
    pub fn invitees_for_suggestions(&self) -> bool {
        self.use_invitees_for_suggestions.unwrap_or(true)
    }
}

/// `[appearance]`: how BroScribe's windows look.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    /// Reading size of transcripts, summaries and panels; theme colours are
    /// unaffected.
    pub reading_size: ReadingSize,
    /// Light, dark, or the system's appearance (the default).
    pub theme: ThemeChoice,
}

/// Whether BroScribe's windows are light, dark, or follow the system:
/// `system` (default), `light` or `dark`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    /// Follow the system's light or dark appearance.
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    /// Every choice, in the order a control offers them.
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark];

    /// The saved name (`system`, `light`, `dark`).
    pub fn name(self) -> &'static str {
        match self {
            ThemeChoice::System => "system",
            ThemeChoice::Light => "light",
            ThemeChoice::Dark => "dark",
        }
    }
}

/// A reading-size step: `small`, `standard` (default), `large`, `larger`
/// or `largest`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingSize {
    Small,
    #[default]
    Standard,
    Large,
    Larger,
    Largest,
}

impl ReadingSize {
    /// Every step, smallest first (the order a size control offers them).
    pub const ALL: [ReadingSize; 5] = [
        ReadingSize::Small,
        ReadingSize::Standard,
        ReadingSize::Large,
        ReadingSize::Larger,
        ReadingSize::Largest,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ReadingSize::Small => "small",
            ReadingSize::Standard => "standard",
            ReadingSize::Large => "large",
            ReadingSize::Larger => "larger",
            ReadingSize::Largest => "largest",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|size| size.as_str() == value.trim())
    }

    /// Factor applied to the theme's base text size: 87.5, 100, 125, 150
    /// and 200 % (ACC-31: the largest step reaches 200 %). The saved names
    /// never changed, so a `config.toml` written before the 200 % steps
    /// loads unchanged and its step simply draws at the new factor.
    pub fn scale(self) -> f32 {
        match self {
            ReadingSize::Small => 0.875,
            ReadingSize::Standard => 1.0,
            ReadingSize::Large => 1.25,
            ReadingSize::Larger => 1.5,
            ReadingSize::Largest => 2.0,
        }
    }

    /// The next larger step, if any.
    pub fn larger(self) -> Option<Self> {
        let i = Self::ALL.iter().position(|s| *s == self)?;
        Self::ALL.get(i + 1).copied()
    }

    /// The next smaller step, if any.
    pub fn smaller(self) -> Option<Self> {
        let i = Self::ALL.iter().position(|s| *s == self)?;
        i.checked_sub(1).map(|i| Self::ALL[i])
    }
}

/// The built-in stable release envelope on GitHub Releases.
pub const RELEASE_FEED: &str =
    "https://github.com/BroToolbox/BroScribe/releases/latest/download/broscribe-update.json";

/// The built-in nightly pre-release envelope on GitHub Releases.
pub const NIGHTLY_RELEASE_FEED: &str =
    "https://github.com/BroToolbox/BroScribe/releases/download/nightly/broscribe-update.json";

/// Built-in GitHub Releases update feed for `channel`.
pub fn built_in_feed_for_channel(channel: &str) -> &'static str {
    match channel {
        "nightly" => NIGHTLY_RELEASE_FEED,
        _ => RELEASE_FEED,
    }
}

/// Whether `url` is one of BroScribe's built-in GitHub Releases update feeds.
pub fn is_built_in_feed(url: &str) -> bool {
    url == RELEASE_FEED || url == NIGHTLY_RELEASE_FEED
}

/// Overrides for the signed updater. Checks are on by default. A custom
/// feed must explicitly pin its release keys. The native backend supplies
/// its built-in signer pin, if any. `enabled = false` turns checks off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateSettings {
    pub enabled: bool,
    /// HTTPS URL of the signed release envelope. Absent uses the built-in feed.
    pub feed_url: Option<String>,
    /// Release channel the manifest must name.
    pub channel: String,
    /// Pinned Ed25519 public keys, 64 lowercase hex digits each. A key
    /// rotation is an explicit edit of this list.
    pub trusted_keys: Vec<String>,
    /// Pinned code signer where the OS verifies signatures: the Apple team
    /// identifier on macOS, the lowercase hex SHA-256 fingerprint of the
    /// Authenticode leaf certificate on Windows. Must be absent on Linux,
    /// which has no OS code-signing facility.
    pub signer: Option<String>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            feed_url: None,
            channel: "stable".into(),
            trusted_keys: Vec::new(),
            signer: None,
        }
    }
}

impl UpdateSettings {
    pub fn effective_feed(&self) -> &str {
        self.feed_url
            .as_deref()
            .unwrap_or_else(|| built_in_feed_for_channel(&self.channel))
    }

    pub fn effective_keys(&self) -> impl Iterator<Item = &str> {
        let built_in = include_str!("../release-keys.txt")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'));
        let use_built_in = self.trusted_keys.is_empty() && is_built_in_feed(self.effective_feed());
        built_in
            .filter(move |_| use_built_in)
            .chain(self.trusted_keys.iter().map(String::as_str))
    }

    /// Whether source and trust follow a built-in channel (`stable` or
    /// `nightly`) with compiled release keys and default signer pinning.
    /// The check preference is independent of the source.
    pub fn uses_built_in_source(&self) -> bool {
        let matches_built_in_channel = match self.channel.as_str() {
            "stable" => self.effective_feed() == RELEASE_FEED,
            "nightly" => self.effective_feed() == NIGHTLY_RELEASE_FEED,
            _ => false,
        };
        matches_built_in_channel && self.trusted_keys.is_empty() && self.signer.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioCheckChoice {
    /// Preserve measurement order across the two tables.
    #[serde(default, skip_serializing_if = "is_default")]
    pub saved_order: u64,
    pub input_uid: String,
    /// One-based channel measured. Older checks always measured the mix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_channel: Option<std::num::NonZeroU16>,
    pub output_uid: String,
    /// Built-in outputs keep one UID for speakers and headphones; the data
    /// source tells them apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_data_source: Option<String>,
    /// `none`, `residue_gating` or `full_aec`.
    pub echo_handling: String,
}

impl Config {
    pub fn all_audio_checks(&self) -> Vec<&AudioCheckChoice> {
        let mut checks: Vec<_> = self
            .audio_checks
            .iter()
            .filter(|c| c.input_channel.is_none())
            .chain(
                self.channel_audio_checks
                    .iter()
                    .filter(|c| c.input_channel.is_some()),
            )
            .collect();
        checks.sort_by_key(|c| c.saved_order);
        checks
    }

    /// Checks for the current routes, in measurement order.
    pub fn active_audio_checks(&self) -> impl DoubleEndedIterator<Item = &AudioCheckChoice> {
        self.all_audio_checks()
            .into_iter()
            .filter(|c| c.input_channel == self.audio.recording_channel(&c.input_uid))
    }

    /// Check the fresh preference under the config lock. Never let a fallback
    /// or an old helper overwrite the mix on behalf of a selected channel.
    pub fn set_audio_check(&mut self, mut choice: AudioCheckChoice) -> bool {
        if !self
            .audio
            .can_calibrate(&choice.input_uid, choice.input_channel)
        {
            return false;
        }
        choice.saved_order = self
            .all_audio_checks()
            .last()
            .map_or(1, |c| c.saved_order.saturating_add(1));
        let checks = if choice.input_channel.is_some() {
            &mut self.channel_audio_checks
        } else {
            &mut self.audio_checks
        };
        checks.retain(|c| {
            c.input_uid != choice.input_uid
                || c.input_channel != choice.input_channel
                || c.output_uid != choice.output_uid
                || c.output_data_source != choice.output_data_source
        });
        checks.push(choice);
        true
    }

    /// The saved echo handling for this device pair, if the audio check ran on it.
    pub fn audio_check_for(
        &self,
        input_uid: &str,
        output_uid: &str,
        output_data_source: Option<&str>,
    ) -> Option<&AudioCheckChoice> {
        self.active_audio_checks().find(|c| {
            c.input_uid == input_uid
                && c.output_uid == output_uid
                && c.output_data_source.as_deref() == output_data_source
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectConfig {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub policies: BTreeMap<String, String>,
    /// Tell the user about calls in a browser; unset is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_calls: Option<bool>,
}

impl DetectConfig {
    pub fn browser_calls_enabled(&self) -> bool {
        self.browser_calls.unwrap_or(true)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioSetupOverride {
    pub input_uid: String,
    pub output_uid: String,
    pub setup: String,
}

/// Recording retention (design §7.2). In TOML: `[retention]` with
/// `policy = "keep_forever" | "delete_immediately" | "delete_after_days"`,
/// plus `wait_until_named` or `days`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum Retention {
    #[default]
    KeepForever,
    /// Delete once the final transcript and identity pass are done;
    /// optionally only after every speaker is named.
    DeleteImmediately {
        #[serde(default)]
        wait_until_named: bool,
    },
    /// Delete `days` days after the meeting's start.
    DeleteAfterDays { days: u32 },
}

impl Retention {
    pub const MAX_DAYS: u32 = 3_650;

    /// Parses the CLI spelling: `keep`, `processed`, `processed-and-named`, or
    /// `days:<N>` (1 through [`Self::MAX_DAYS`]).
    pub fn parse_cli(value: &str) -> Result<Self> {
        let trimmed = value.trim();
        match trimmed {
            "keep" => Ok(Self::KeepForever),
            "processed" => Ok(Self::DeleteImmediately {
                wait_until_named: false,
            }),
            "processed-and-named" => Ok(Self::DeleteImmediately {
                wait_until_named: true,
            }),
            other => {
                if let Some(days) = other.strip_prefix("days:")
                    && days.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(days) = days.parse::<u32>()
                    && (1..=Self::MAX_DAYS).contains(&days)
                {
                    return Ok(Self::DeleteAfterDays { days });
                }
                Err(Error::InvalidInput(format!(
                    "unknown retention policy {value:?} (expected keep, processed, \
                     processed-and-named, or days:<N> with N from 1 to {})",
                    Self::MAX_DAYS
                )))
            }
        }
    }

    /// Canonical CLI spelling accepted by [`Self::parse_cli`].
    pub fn cli_value(self) -> String {
        match self {
            Self::KeepForever => "keep".to_owned(),
            Self::DeleteImmediately {
                wait_until_named: false,
            } => "processed".to_owned(),
            Self::DeleteImmediately {
                wait_until_named: true,
            } => "processed-and-named".to_owned(),
            Self::DeleteAfterDays { days } => format!("days:{days}"),
        }
    }

    /// Whether switching from `current` to `self` could delete recordings that
    /// `current` would keep (SET-01): meeting recordings or the kept voice
    /// reading (`people/*/enrollment/*.wav`).
    ///
    /// - `KeepForever` never deletes more than any policy.
    /// - `processed` deletes every processed meeting recording, and the voice
    ///   reading once its voiceprints exist, so `processed-and-named` deletes
    ///   no more. `days:<N>` deletes no more meetings but deletes the voice
    ///   reading by age, voiceprints or not, so it can delete more.
    /// - `days:<new>` is stricter than `days:<old>` when `new < old`.
    /// - Moving between `processed-and-named` and `days:<N>` in either
    ///   direction can catch recordings the other kept (old unnamed meetings
    ///   or an unconfirmed reading under `days`, recent named meetings under
    ///   `processed-and-named`).
    pub fn may_delete_more_than(self, current: Self) -> bool {
        if self == current {
            return false;
        }
        match (current, self) {
            (_, Self::KeepForever) => false,
            (
                Self::DeleteImmediately {
                    wait_until_named: false,
                },
                Self::DeleteImmediately { .. },
            ) => false,
            (Self::DeleteAfterDays { days: old }, Self::DeleteAfterDays { days: new }) => new < old,
            _ => true,
        }
    }
}

/// `new`: enrich single imports when a provider is enabled; `off`: only on
/// request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoEnrich {
    #[default]
    New,
    Off,
}

/// One provider's user settings. Requests go only to providers that are
/// enabled and consented ([`ProviderConfig::is_consented`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub enabled: bool,
    /// When the user accepted the provider's consent text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consented_at: Option<DateTime<FixedOffset>>,
    /// Model override (required for `openai-compatible-http`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Endpoint for HTTP providers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The accepted consent text named the Word list. Absent from older
    /// consents: such a provider never receives the list.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub word_list: bool,
    /// Optional label for an OpenAI-compatible server added by the user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// True only for OpenAI-compatible HTTP providers created by `providers add`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub custom: bool,
}

impl ProviderConfig {
    /// Enabled and consented: the only state in which requests may be sent.
    pub fn is_consented(&self) -> bool {
        self.enabled && self.consented_at.is_some()
    }
}

/// The one resolved destination used for both disclosure and approval.
pub struct SearchDestination(Option<RemoteSearchDestination>);

struct RemoteSearchDestination {
    name: String,
    origin: String,
    grant: ProviderConsent,
    model: Option<String>,
}

impl SearchDestination {
    pub fn local() -> Self {
        Self(None)
    }

    pub fn remote(name: &str, config: &Config, id: &str) -> Option<Self> {
        let grant = ProviderConsent::capture(config, id, true)?;
        Some(Self(Some(RemoteSearchDestination {
            name: name.to_owned(),
            origin: grant.origin()?.to_owned(),
            grant,
            model: config
                .provider(id)
                .and_then(|provider| provider.model.clone()),
        })))
    }

    pub fn preview(&self) -> Result<Preview<Option<String>>> {
        Preview::from_resolved(
            &self.0,
            |remote| {
                remote
                    .as_ref()
                    .map(|remote| format!("{} ({})", remote.name, remote.origin))
            },
            |remote| match remote {
                None => ProviderConsent::fingerprint(&Option::<ProviderConsent>::None),
                Some(remote) => remote.grant.search_fingerprint(remote.model.as_deref()),
            },
        )
    }
}

/// The grant and destination seen when a request was approved. Comparing
/// the grant time also detects a withdrawal followed by a fresh approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProviderConsent {
    id: String,
    granted_at: DateTime<FixedOffset>,
    origin: Option<String>,
    address: Option<String>,
}

impl ProviderConsent {
    pub fn capture(config: &Config, id: &str, http: bool) -> Option<Self> {
        let provider = config.provider(id).filter(|p| p.enabled)?;
        let granted_at = provider.consented_at?;
        let (origin, address) = if http {
            let url = provider.base_url.as_deref()?;
            let origin = crate::provider_address::normalized_origin(url).ok()?;
            // Paths on the same origin can route to different services.
            let path = url
                .trim()
                .split_once("://")?
                .1
                .split_once('/')
                .map_or("", |(_, p)| p);
            let address = crate::schema::sha256_hex(path.trim_end_matches('/').as_bytes());
            (Some(origin), Some(address))
        } else {
            (None, None)
        };
        Some(Self {
            id: id.into(),
            granted_at,
            origin,
            address,
        })
    }

    pub fn origin(&self) -> Option<&str> {
        self.origin.as_deref()
    }

    pub fn matches(&self, config: &Config) -> bool {
        Self::capture(config, &self.id, self.origin.is_some()).as_ref() == Some(self)
    }

    /// Confirmation for Search binds the configured model as well as the grant.
    pub fn search_fingerprint(&self, model: Option<&str>) -> Result<String> {
        Self::fingerprint(&(self, model))
    }

    /// Opaque confirmation input for the CLI. No URL paths or credentials.
    pub fn fingerprint(value: &impl Serialize) -> Result<String> {
        crate::schema::sha256_json(value)
            .map_err(|_| Error::Internal("could not encode provider consent".into()))
    }
}

pub fn is_custom_http_provider_id(id: &str) -> bool {
    id.strip_prefix("openai-http-")
        .is_some_and(|h| h.len() == 12 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn custom_http_provider_ms(id: &str) -> Option<u64> {
    is_custom_http_provider_id(id)
        .then(|| u64::from_str_radix(&id[id.len() - 12..], 16).ok())
        .flatten()
}

/// Allocates a chronological 48-bit millisecond custom HTTP provider ID
/// (`openai-http-<12 hex>`) strictly greater than any existing custom ID in
/// `existing` (protecting against system clock rollbacks) and distinct from
/// every ID in `existing`. Fails closed instead of wrapping past the 48-bit
/// maximum (`0xffff_ffff_ffff`).
pub fn next_custom_http_provider_id<'a>(
    existing: impl IntoIterator<Item = &'a str>,
) -> Result<String> {
    const MAX_MS: u64 = 0xffff_ffff_ffff;
    let latest = existing
        .into_iter()
        .filter_map(custom_http_provider_ms)
        .max();
    let now_ms = u64::try_from(crate::schema::now().timestamp_millis().max(0)).unwrap_or(u64::MAX);
    if now_ms > MAX_MS {
        return Err(Error::InvalidInput(
            "custom provider ID counter exceeded its 48-bit maximum".into(),
        ));
    }
    let floor_ms = match latest {
        Some(max_ms) => max_ms
            .checked_add(1)
            .filter(|&n| n <= MAX_MS)
            .ok_or_else(|| {
                Error::InvalidInput("custom provider ID counter exceeded its 48-bit maximum".into())
            })?,
        None => 0,
    };
    let ms = now_ms.max(floor_ms);
    Ok(format!("openai-http-{ms:012x}"))
}

/// Optional custom provider label (`None` when blank; one line, ≤ 80 chars).
pub fn normalize_provider_name(name: &str) -> Result<Option<&str>> {
    let err =
        || Error::InvalidInput("Provider name must be one line of at most 80 characters.".into());
    let Some(t) = Config::hotword_text(name).map_err(|_| err())? else {
        return Ok(None);
    };
    (t.chars().count() <= 80).then_some(Some(t)).ok_or_else(err)
}

/// Checks that `id` is usable as a model folder name: a single path
/// component of ASCII `[a-z0-9._-]`, not `.` or `..`. Model IDs name folders
/// under `<data_dir>/models/` that `models pull` deletes and recreates, so an
/// ID must never resolve outside that folder.
pub fn validate_model_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id != "."
        && id != ".."
        && id != "off"
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidInput(format!(
            "invalid model id {id:?}: use lowercase letters, digits, `.`, `_` and `-` (not \"off\")"
        )))
    }
}

/// Loose BCP 47 check: `en`, `pt-BR`, `zh-Hant-TW`.
pub fn valid_language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    (2..=3).contains(&first.len())
        && first.chars().all(|c| c.is_ascii_alphabetic())
        && parts.all(|p| (1..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// A BCP 47-shaped tag short enough for live recording language frames
/// ([`MAX_LANGUAGE_BYTES`]).
pub fn valid_recording_language_tag(tag: &str) -> bool {
    tag.len() <= MAX_LANGUAGE_BYTES && valid_language_tag(tag)
}

/// Normalizes a BCP 47-shaped tag (`EN` -> `en`, `pt-br` -> `pt-BR`,
/// `zh-hant-tw` -> `zh-Hant-TW`), rejecting empty, oversized, or malformed tags.
pub fn normalize_language_tag(tag: &str) -> Option<String> {
    let trimmed = tag.trim();
    if trimmed.is_empty() || !valid_recording_language_tag(trimmed) {
        return None;
    }
    let mut parts = trimmed.split('-');
    let first = parts.next()?;
    let mut out = String::with_capacity(trimmed.len());
    out.push_str(&first.to_ascii_lowercase());
    let mut after_singleton = false;
    for subtag in parts {
        out.push('-');
        if after_singleton {
            out.push_str(&subtag.to_ascii_lowercase());
        } else if subtag.len() == 1 {
            after_singleton = true;
            out.push_str(&subtag.to_ascii_lowercase());
        } else if subtag.len() == 4 && subtag.bytes().all(|b| b.is_ascii_alphabetic()) {
            let mut bytes = subtag.bytes();
            if let Some(first_byte) = bytes.next() {
                out.push(first_byte.to_ascii_uppercase() as char);
            }
            for byte in bytes {
                out.push(byte.to_ascii_lowercase() as char);
            }
        } else if subtag.len() == 2 && subtag.bytes().all(|b| b.is_ascii_alphabetic()) {
            out.push_str(&subtag.to_ascii_uppercase());
        } else {
            out.push_str(&subtag.to_ascii_lowercase());
        }
    }
    Some(out)
}

fn normalize_concrete_language_tag(tag: &str) -> Option<String> {
    let normalized = normalize_language_tag(tag)?;
    (normalized.split('-').next()? != "und").then_some(normalized)
}

fn complete_extensions(normalized: &str) -> bool {
    let mut parts = normalized.split('-').skip(1);
    // Extension singletons need a value. After x, even one-character
    // subtags are private data, not the start of another extension.
    while let Some(part) = parts.next() {
        if part == "x" {
            return parts.next().is_some();
        }
        if part.len() == 1 && parts.next().is_none_or(|value| value.len() == 1) {
            return false;
        }
    }
    true
}

/// Normalizes a concrete preferred language, rejecting `auto`, `und` and incomplete extensions.
pub fn normalize_preferred_language_tag(tag: &str) -> Option<String> {
    normalize_concrete_language_tag(tag).filter(|tag| complete_extensions(tag))
}

/// Whether `tag` is a valid concrete preferred-language tag (not empty, `"auto"`,
/// or primary subtag `"und"`).
pub fn valid_preferred_language_tag(tag: &str) -> bool {
    normalize_preferred_language_tag(tag).is_some()
}

/// Validates, normalizes, and deduplicates an ordered preferred-language list.
pub fn validate_preferred_languages<I, S>(languages: I) -> Result<Vec<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = Vec::new();
    for (count, raw) in languages.into_iter().enumerate() {
        if count >= MAX_PREFERRED_LANGUAGES {
            return Err(Error::InvalidInput(format!(
                "Choose at most {MAX_PREFERRED_LANGUAGES} languages."
            )));
        }
        let raw = raw.as_ref();
        let Some(norm) = normalize_preferred_language_tag(raw) else {
            return Err(Error::InvalidInput(format!(
                "\"{}\" is not a language tag. Use language tags such as en or pt-BR.",
                raw.trim()
            )));
        };
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    if out.is_empty() {
        return Err(Error::InvalidInput("Choose at least one language.".into()));
    }
    Ok(out)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(transparent)]
struct PreferredLanguages {
    stored: Vec<String>,
    // Older writers accepted incomplete extensions. Keep them on disk until
    // the list is explicitly edited, but never offer them to a picker or model.
    #[serde(skip)]
    filtered: Option<Vec<String>>,
}

impl PreferredLanguages {
    fn is_empty(&self) -> bool {
        self.stored.is_empty()
    }
}

fn sanitize_preferred_languages(languages: Vec<String>) -> PreferredLanguages {
    let mut stored = Vec::new();
    for raw in languages {
        let Some(norm) = normalize_concrete_language_tag(&raw) else {
            continue;
        };
        if !stored.contains(&norm) {
            stored.push(norm);
            if stored.len() >= MAX_PREFERRED_LANGUAGES {
                break;
            }
        }
    }
    let filtered = stored.iter().any(|tag| !complete_extensions(tag)).then(|| {
        tracing::warn!(
            "ignoring incomplete extensions in preferred_languages until the list is edited"
        );
        stored
            .iter()
            .filter(|tag| complete_extensions(tag))
            .cloned()
            .collect()
    });
    PreferredLanguages { stored, filtered }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrIgnore {
    Str(String),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PreferredLanguagesField {
    List(Vec<StringOrIgnore>),
    Other(serde::de::IgnoredAny),
}

fn deserialize_preferred_languages<'de, D>(
    deserializer: D,
) -> std::result::Result<PreferredLanguages, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let items = match PreferredLanguagesField::deserialize(deserializer)? {
        PreferredLanguagesField::List(items) => items
            .into_iter()
            .filter_map(|item| match item {
                StringOrIgnore::Str(s) => Some(s),
                StringOrIgnore::Other(_) => None,
            })
            .collect(),
        PreferredLanguagesField::Other(_) => Vec::new(),
    };
    Ok(sanitize_preferred_languages(items))
}

/// Longest per-run or configured model name accepted.
pub const MODEL_NAME_MAX_CHARS: usize = 200;

/// Checks a model name before it reaches a provider's argv or request:
/// 1–[`MODEL_NAME_MAX_CHARS`] characters, no whitespace or control
/// characters, and no leading `-` (it could read as a flag). `invalid_input`
/// otherwise.
pub fn validate_model_name(model: &str) -> Result<()> {
    let chars = model.chars().count();
    let reason = if chars == 0 {
        Some("is empty")
    } else if chars > MODEL_NAME_MAX_CHARS {
        Some("is longer than 200 characters")
    } else if model.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Some("contains whitespace or control characters")
    } else if model.starts_with('-') {
        Some("starts with '-'")
    } else {
        None
    };
    match reason {
        Some(r) => Err(Error::InvalidInput(format!("model name {r}"))),
        None => Ok(()),
    }
}

/// Sentinel accepted by `models use text_embedding off` (clears `profile.text_embedding`).
pub const TEXT_EMBEDDING_OFF: &str = "off";

/// Whether `profile.text_embedding` represents semantic search turned off.
pub fn is_text_embedding_off(id: &str) -> bool {
    let id = id.trim();
    id.is_empty() || id.eq_ignore_ascii_case(TEXT_EMBEDDING_OFF)
}

/// Active model per role (design §8.3 `[profile.default]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub vad: String,
    pub asr: String,
    pub diarization: String,
    pub speaker_embedding: String,
    /// Text-embedding model ID, or a provider ID for remote embeddings.
    pub text_embedding: String,
    /// Enrichment providers in fallback order; empty: every LLM provider
    /// that is enabled with recorded consent. With none enabled and
    /// consented, enrichment is off.
    pub llm: Vec<String>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            vad: "silero-vad".into(),
            asr: "parakeet-tdt-0.6b-v3".into(),
            diarization: "pyannote-segmentation-3.0".into(),
            speaker_embedding: "nemo-titanet-large".into(),
            text_embedding: "multilingual-e5-small".into(),
            llm: Vec::new(),
        }
    }
}

impl Profile {
    /// Canonical SHA-256 fingerprint of the four speech-pipeline roles.
    /// Shared by `models list`, reprocessing fences, and the desktop app.
    pub fn speech_profile_fingerprint_for(
        vad: &str,
        asr: &str,
        diarization: &str,
        speaker_embedding: &str,
    ) -> String {
        let fields = serde_json::json!([vad, asr, diarization, speaker_embedding]);
        crate::schema::sha256_hex(fields.to_string().as_bytes())
    }

    /// Canonical SHA-256 fingerprint of this profile's four speech roles.
    pub fn speech_profile_fingerprint(&self) -> String {
        Self::speech_profile_fingerprint_for(
            &self.vad,
            &self.asr,
            &self.diarization,
            &self.speaker_embedding,
        )
    }
}

/// Cosine-score thresholds for one embedding model; unset means "not calibrated".
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    pub auto_name: Option<f32>,
    pub suggest: Option<f32>,
    pub margin: Option<f32>,
    pub merge: Option<f32>,
    /// Same-meeting speakers at least this similar are grouped
    /// automatically (a reversible overlay, design §6.4); pairs in
    /// [`merge`](Self::merge)`..auto_merge` are only suggested. Unset: no
    /// automatic grouping. Never calibrated; set explicitly.
    pub auto_merge: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerGroupingPreset {
    Standard,
    Conservative,
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeakerGrouping {
    pub preset: SpeakerGroupingPreset,
    pub merge: Option<f32>,
    pub auto_merge: Option<f32>,
}

impl SpeakerGrouping {
    pub const STANDARD: Self = Self {
        preset: SpeakerGroupingPreset::Standard,
        merge: Some(0.5),
        auto_merge: Some(0.8),
    };

    pub const CONSERVATIVE: Self = Self {
        preset: SpeakerGroupingPreset::Conservative,
        merge: Some(0.5401943),
        auto_merge: Some(0.9),
    };

    /// The UI and CLI take percentages. Missing values disable that action.
    pub fn custom(merge_percent: Option<f32>, auto_merge_percent: Option<f32>) -> Result<Self> {
        for percent in [merge_percent, auto_merge_percent].into_iter().flatten() {
            if !(0.0..=100.0).contains(&percent) {
                return Err(Error::InvalidInput(
                    "Enter a percentage from 0 to 100 for each threshold.".into(),
                ));
            }
        }
        if let (Some(merge), Some(auto_merge)) = (merge_percent, auto_merge_percent)
            && auto_merge < merge
        {
            return Err(Error::InvalidInput(
                "The automatic merge threshold must be at least the suggestion threshold.".into(),
            ));
        }
        Ok(Self {
            preset: SpeakerGroupingPreset::Custom,
            merge: merge_percent.map(|v| v / 100.0),
            auto_merge: auto_merge_percent.map(|v| v / 100.0),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerNamingPreset {
    Standard,
    Conservative,
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeakerNaming {
    pub preset: SpeakerNamingPreset,
    pub auto_name: Option<f32>,
    pub suggest: Option<f32>,
    pub margin: Option<f32>,
}

impl SpeakerNaming {
    pub fn named(model: &str, preset: SpeakerNamingPreset) -> Option<Self> {
        use SpeakerNamingPreset::*;
        let (auto_name, suggest, margin) = match (model, preset) {
            ("nemo-titanet-large", Standard) => (0.80, 0.70, 0.10),
            ("nemo-titanet-large", Conservative) => (0.90, 0.80, 0.15),
            _ => return None,
        };
        Some(Self {
            preset,
            auto_name: Some(auto_name),
            suggest: Some(suggest),
            margin: Some(margin),
        })
    }

    /// Settings inputs are percentages. A missing margin imposes no lead requirement.
    pub fn custom(
        auto_name_percent: Option<f32>,
        suggest_percent: Option<f32>,
        margin_percent: Option<f32>,
    ) -> Result<Self> {
        for percent in [auto_name_percent, suggest_percent, margin_percent]
            .into_iter()
            .flatten()
        {
            if !(0.0..=100.0).contains(&percent) {
                return Err(Error::InvalidInput(
                    "Enter a percentage from 0 to 100 for each naming threshold.".into(),
                ));
            }
        }
        if let (Some(auto), Some(suggest)) = (auto_name_percent, suggest_percent)
            && suggest > auto
        {
            return Err(Error::InvalidInput(
                "The suggestion threshold must be at most the automatic naming threshold.".into(),
            ));
        }
        Ok(Self {
            preset: SpeakerNamingPreset::Custom,
            auto_name: auto_name_percent.map(|v| v / 100.0),
            suggest: suggest_percent.map(|v| v / 100.0),
            margin: margin_percent.map(|v| v / 100.0),
        })
    }

    fn apply(self, thresholds: &mut Thresholds) {
        thresholds.auto_name = self.auto_name;
        thresholds.suggest = self.suggest;
        thresholds.margin = self.margin;
    }
}

impl Thresholds {
    /// Every threshold must be a finite number: scores (`auto_name`,
    /// `suggest`, `merge`, `auto_merge`) at least −1 (cosines; above 1 never
    /// matches, which turns that step off) and `margin` at least 0. NaN is an
    /// error (a NaN `merge` would merge every compatible pair). `auto_merge`
    /// is at least `merge`, and `auto_name` is at least `suggest`.
    pub fn validate(&self) -> std::result::Result<(), String> {
        self.validate_ranges_and_grouping()?;
        if let (Some(auto), Some(suggest)) = (self.auto_name, self.suggest)
            && suggest > auto
        {
            return Err(format!("suggest = {suggest} must be ≤ auto_name = {auto}"));
        }
        Ok(())
    }

    fn validate_ranges_and_grouping(&self) -> std::result::Result<(), String> {
        let fields = [
            ("auto_name", self.auto_name, -1.0),
            ("suggest", self.suggest, -1.0),
            ("merge", self.merge, -1.0),
            ("auto_merge", self.auto_merge, -1.0),
            ("margin", self.margin, 0.0),
        ];
        for (name, value, min) in fields {
            if let Some(v) = value
                && !(v.is_finite() && v >= min)
            {
                return Err(format!("{name} = {v} must be a finite number ≥ {min}"));
            }
        }
        if let (Some(auto), Some(merge)) = (self.auto_merge, self.merge)
            && auto < merge
        {
            return Err(format!("auto_merge = {auto} must be ≥ merge = {merge}"));
        }
        Ok(())
    }

    /// `self` with `previous`'s `auto_merge`, which calibration never fits:
    /// kept while it is still ≥ the new `merge`, else dropped (no automatic
    /// grouping until it is set again).
    pub fn keep_auto_merge(mut self, previous: Option<&Thresholds>) -> Self {
        self.auto_merge = previous
            .and_then(|p| p.auto_merge)
            .filter(|a| self.merge.is_none_or(|m| *a >= m));
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default = "SetupProgress::legacy")]
pub struct SetupProgress {
    pub completed_steps: Vec<String>,
    /// Preserve explicit choices, including the default, and legacy profiles.
    /// Persist false as well so new, unfinished setups can still preselect.
    pub asr_chosen: bool,
    /// The user asked to start the app without showing the assistant.
    pub defer_assistant: bool,
    /// The user's own name (`setup --name`): names a new Me person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The user's own e-mail addresses (`setup --email`): manifest people and
    /// participants with one of them are the user.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub emails: Vec<String>,
    /// The voice-enrollment session in progress in the setup assistant, so
    /// it can resume after a restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_session: Option<String>,
}

impl SetupProgress {
    // Older writers drop unknown fields. A missing marker on disk cannot
    // distinguish an untouched profile from a deliberate choice of the default.
    fn legacy() -> Self {
        Self {
            asr_chosen: true,
            ..Self::default()
        }
    }

    /// Shared by the recommendation UI and the writer under the config lock.
    pub fn allows_asr_preselection(&self) -> bool {
        !self.asr_chosen
            && !self
                .completed_steps
                .iter()
                .any(|step| matches!(step.as_str(), "languages" | "models" | "assistant"))
    }
}

/// Built-in retired model entry migrated in memory to `replacement` unless
/// restored by the user in `<data_dir>/models.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredModel {
    pub id: String,
    pub role: String,
    pub replacement: String,
}

/// A retired model ID migrated in memory when reading an older config.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMigration {
    pub role: String,
    pub from: String,
    pub to: String,
}

const RETIRED_MODELS_TOML: &str = include_str!("retired_models.toml");

/// Retired built-in models declared in `retired_models.toml`.
pub fn retired_models() -> &'static [RetiredModel] {
    #[derive(Deserialize)]
    struct Table {
        #[serde(rename = "retired_model", default)]
        retired_models: Vec<RetiredModel>,
    }
    static RETIRED: OnceLock<Vec<RetiredModel>> = OnceLock::new();
    RETIRED.get_or_init(|| {
        toml::from_str::<Table>(RETIRED_MODELS_TOML)
            .expect("valid built-in retired_models.toml")
            .retired_models
    })
}

fn profile_slot_mut<'a>(profile: &'a mut Profile, role: &str) -> Option<&'a mut String> {
    match role {
        "vad" => Some(&mut profile.vad),
        "asr" => Some(&mut profile.asr),
        "diarization" => Some(&mut profile.diarization),
        "speaker_embedding" => Some(&mut profile.speaker_embedding),
        "text_embedding" => Some(&mut profile.text_embedding),
        _ => None,
    }
}

/// Whether `id` matches a retired built-in model ID for `role`.
pub fn is_retired_model(role: &str, id: &str) -> bool {
    let id = id.trim();
    retired_models()
        .iter()
        .any(|retired| retired.role == role && retired.id == id)
}

/// Migrates any retired built-in model IDs referenced by `profile` in memory
/// whenever `has_model(id)` is `false`.
pub fn migrate_profile(
    profile: &mut Profile,
    has_model: impl Fn(&str) -> bool,
) -> Vec<ModelMigration> {
    let mut migrations = Vec::new();
    for retired in retired_models() {
        if has_model(&retired.id) {
            continue;
        }
        if let Some(slot) = profile_slot_mut(profile, &retired.role)
            && slot.trim() == retired.id
        {
            *slot = retired.replacement.clone();
            migrations.push(ModelMigration {
                role: retired.role.clone(),
                from: retired.id.clone(),
                to: retired.replacement.clone(),
            });
        }
    }
    migrations
}

impl Config {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(CONFIG_FILE)
    }

    pub fn review_min_speech_s(&self) -> f64 {
        self.review_min_speech_s.unwrap_or(REVIEW_MIN_SPEECH_S)
    }

    pub fn set_review_min_speech_s(&mut self, seconds: f64) -> Result<()> {
        validate_review_min_speech_s(seconds)?;
        self.review_min_speech_s = (seconds != REVIEW_MIN_SPEECH_S).then_some(seconds);
        Ok(())
    }

    /// `default_language` when it fits live recording frames, warning and
    /// returning `None` if an older or hand-edited config holds an invalid or
    /// oversized tag.
    pub fn usable_default_language(&self) -> Option<String> {
        self.default_language.clone().filter(|language| {
            let valid = valid_recording_language_tag(language);
            if !valid {
                tracing::warn!("config.toml default_language is not a language tag; ignoring it");
            }
            valid
        })
    }

    /// Explicitly configured preferred languages (empty when not set yet).
    pub fn preferred_languages(&self) -> &[String] {
        self.preferred_languages
            .filtered
            .as_deref()
            .unwrap_or(&self.preferred_languages.stored)
    }

    /// Deterministic effective preferred-language list shared across CLI, MCP, and UI:
    /// configured list -> valid `default_language` -> `["en"]`.
    pub fn effective_preferred_languages(&self) -> Vec<String> {
        if !self.preferred_languages().is_empty() {
            return self.preferred_languages().to_vec();
        }
        if let Some(tag) = self
            .default_language
            .as_deref()
            .and_then(normalize_preferred_language_tag)
        {
            return vec![tag];
        }
        vec!["en".to_owned()]
    }

    /// Validates, normalizes, deduplicates, and stores `preferred_languages`.
    pub fn set_preferred_languages<I, S>(&mut self, languages: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.preferred_languages = PreferredLanguages {
            stored: validate_preferred_languages(languages)?,
            filtered: None,
        };
        Ok(())
    }

    /// Reads the config; a missing file gives the defaults (revision 0).
    /// Needs no lock: writes replace the file atomically.
    /// Loads `config.toml` from `data_dir`, returning defaults when absent.
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = Self::path(data_dir);
        let bytes = Self::read_optional_bytes(&path).map_err(|e| Error::io_at(&path, e))?;
        Self::parse_bytes(&path, bytes.as_deref())
    }

    /// Parses `config.toml` directly from already-read bytes (`None` means the
    /// file was absent and returns defaults), avoiding a second disk read when
    /// callers validate a byte-keyed cache.
    pub fn parse_bytes(path: &Path, bytes: Option<&[u8]>) -> Result<Self> {
        let Some(bytes) = bytes else {
            return Ok(Self::default());
        };
        let text = std::str::from_utf8(bytes).map_err(|e| {
            Error::io_at(
                path,
                std::io::Error::new(std::io::ErrorKind::InvalidData, e),
            )
        })?;
        // These errors also reach MCP and logs. Both the TOML excerpt and
        // the parser's message can contain private values from the profile.
        let mut config: Self = toml::from_str(text).map_err(|error| {
            let mut message = format!("{}: invalid configuration", path.display());
            if let Some(prefix) = error.span().and_then(|span| text.get(..span.start)) {
                let line = 1 + prefix.bytes().filter(|b| *b == b'\n').count();
                let column = 1 + prefix
                    .rsplit('\n')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .count();
                message.push_str(&format!(" near line {line}, column {column}"));
            }
            Error::InvalidInput(message)
        })?;
        // Older calibration could write a suggestion floor above automatic naming.
        // Preserve legacy grouping, switch known models to their named default and
        // repair the inverted floors of models that still use legacy calibration.
        for (model, t) in &mut config.identity {
            t.validate_ranges_and_grouping().map_err(|e| {
                Error::InvalidInput(format!("{}: [identity.{model:?}] {e}", path.display()))
            })?;
            if !config.speaker_naming_presets.contains_key(model)
                && let (Some(auto), Some(suggest)) = (t.auto_name, t.suggest)
            {
                t.suggest = Some(suggest.min(auto));
            }
        }
        config.strip_named_naming_values();
        config.validate(path)?;
        Ok(config)
    }

    fn parse_user_model_ids(bytes: Option<&[u8]>) -> Option<BTreeSet<String>> {
        let Some(bytes) = bytes else {
            return Some(BTreeSet::new());
        };
        let text = std::str::from_utf8(bytes).ok()?;
        #[derive(Deserialize)]
        struct UserRegistryIds {
            #[serde(rename = "model", default)]
            models: Vec<UserModelId>,
        }
        #[derive(Deserialize)]
        struct UserModelId {
            #[serde(default)]
            id: Option<String>,
        }
        toml::from_str::<UserRegistryIds>(text).ok().map(|user| {
            user.models
                .into_iter()
                .filter_map(|m| m.id)
                .collect::<BTreeSet<String>>()
        })
    }

    /// Reads `<data_dir>/models.toml` and returns user-declared model IDs.
    /// Returns `None` when `models.toml` is unreadable or malformed so callers
    /// skip retired-model migration cleanly.
    fn user_model_ids(data_dir: &Path) -> Option<BTreeSet<String>> {
        let bytes = Self::read_optional_bytes(&data_dir.join("models.toml")).ok()?;
        Self::parse_user_model_ids(bytes.as_deref())
    }

    fn apply_effective_with_user_ids(
        &mut self,
        user_ids: Option<BTreeSet<String>>,
    ) -> Vec<ModelMigration> {
        let Some(user_ids) = user_ids else {
            return Vec::new();
        };
        if let Some(id) = &mut self.dictation.asr_model {
            for retired in retired_models() {
                if retired.role == "asr"
                    && id.trim() == retired.id
                    && !user_ids.contains(&retired.id)
                {
                    id.clone_from(&retired.replacement);
                }
            }
        }
        migrate_profile(&mut self.profile, |id| user_ids.contains(id))
    }

    /// Applies built-in retired-model migrations in memory unless the user
    /// re-declared those IDs in `<data_dir>/models.toml`.
    pub fn apply_effective_profile(&mut self, data_dir: &Path) -> Vec<ModelMigration> {
        self.apply_effective_with_user_ids(Self::user_model_ids(data_dir))
    }

    /// Returns this config with built-in retired-model migrations applied in memory.
    pub fn into_effective(mut self, data_dir: &Path) -> Self {
        let _ = self.apply_effective_profile(data_dir);
        self
    }

    /// Returns the effective speech profile without mutating `self`.
    pub fn effective_profile(&self, data_dir: &Path) -> Profile {
        let mut profile = self.profile.clone();
        if let Some(user_ids) = Self::user_model_ids(data_dir) {
            let _ = migrate_profile(&mut profile, |id| user_ids.contains(id));
        }
        profile
    }

    /// Reads `config.toml` and applies built-in retired-model migrations in
    /// memory unless the user re-declared those IDs in `<data_dir>/models.toml`.
    /// An unreadable or malformed `models.toml` skips migration cleanly (a
    /// missing file is treated as an empty user registry) so non-registry
    /// commands keep working against the raw config.
    pub fn load_effective(data_dir: &Path) -> Result<(Self, Vec<ModelMigration>)> {
        let mut config = Self::load(data_dir)?;
        let migrations = config.apply_effective_profile(data_dir);
        Ok((config, migrations))
    }

    /// Parses `config.toml` and applies retired-model migrations directly from
    /// already-read bytes so callers caching by raw bytes never reopen either
    /// file between key computation and parsing.
    ///
    /// - `config_bytes`: `Some(bytes)` when `config.toml` was read, `None` when absent.
    /// - `models_bytes`: `Some(Some(bytes))` when `models.toml` was read,
    ///   `Some(None)` when absent, `None` when unreadable (skips migration).
    pub fn load_effective_from_bytes(
        data_dir: &Path,
        config_bytes: Option<&[u8]>,
        models_bytes: Option<Option<&[u8]>>,
    ) -> Result<(Self, Vec<ModelMigration>)> {
        let mut config = Self::parse_bytes(&Self::path(data_dir), config_bytes)?;
        let user_ids = models_bytes.and_then(Self::parse_user_model_ids);
        let migrations = config.apply_effective_with_user_ids(user_ids);
        Ok((config, migrations))
    }

    /// Reads the raw bytes of a small config file for fail-closed cache
    /// validation. Returns `Ok(None)` when absent and `Err` on permission or
    /// I/O failures.
    pub fn read_optional_bytes(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The persisted revision this value was read at or last saved as.
    /// Higher is newer; a reader can drop any config older than one it
    /// already applied.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Drops every reference to template `id`: `[templates] auto` and the
    /// default summary template.
    pub fn forget_template(&mut self, id: &str) {
        self.templates.auto.retain(|a| a != id);
        if self.enrichment.default_template.as_deref() == Some(id) {
            self.enrichment.default_template = None;
        }
    }

    /// Saves this snapshot as the next revision, under the data
    /// directory's config lock, only if `config.toml` is still at
    /// [`Config::revision()`]; `self` takes the new revision on success.
    /// A newer file fails with `config_stale` and is left untouched (so is
    /// `self`): reload, reapply the change and save again, or use
    /// [`Config::update`]. An unreadable or invalid file is never
    /// overwritten. `Config::default()` stands for a missing or
    /// pre-revision file (revision 0).
    pub fn save(&mut self, data_dir: &Path) -> Result<()> {
        let _lock = ConfigLock::acquire(data_dir)?;
        let current = Self::load(data_dir)?;
        if current.revision != self.revision {
            return Err(Error::Service {
                code: CONFIG_STALE,
                message: format!(
                    "settings changed since they were read (revision {} is now {}); reload them and try again",
                    self.revision, current.revision
                ),
            });
        }
        self.write_locked(data_dir)
    }

    /// Reads the current config under the data directory's config lock,
    /// lets `edit` change it and saves it as the next revision before the
    /// lock is released; returns what was saved and `edit`'s value. An
    /// error from `edit` saves nothing; an edit that changes nothing writes
    /// nothing and keeps the revision.
    ///
    /// The lock is not reentrant: `edit` must not save or update the config
    /// itself, take any other lock, write a library, run a model or use the
    /// network. Prepare such work before calling.
    pub fn update<T>(
        data_dir: &Path,
        edit: impl FnOnce(&mut Config) -> Result<T>,
    ) -> Result<(Config, T)> {
        let (edited, value, sync_err) = Self::update_tracked(data_dir, edit)?;
        if let Some(err) = sync_err {
            return Err(err);
        }
        Ok((edited, value))
    }

    /// Like [`Config::update`], but distinguishes a post-rename directory-sync
    /// failure (`Ok((edited, value, Some(sync_err)))`) from a failure before
    /// `config.toml` was published (`Err`).
    pub fn update_tracked<T>(
        data_dir: &Path,
        edit: impl FnOnce(&mut Config) -> Result<T>,
    ) -> Result<(Config, T, Option<Error>)> {
        let _lock = ConfigLock::acquire(data_dir)?;
        let fresh = Self::load(data_dir)?;
        let mut edited = fresh.clone();
        let value = edit(&mut edited)?;
        let sync_err = if edited != fresh {
            edited.write_locked_tracked(data_dir)?
        } else {
            None
        };
        Ok((edited, value, sync_err))
    }

    /// Hold the config stable during an edit that already owns the library
    /// writer. The callback uses that writer and must not reacquire either lock.
    pub(crate) fn with_current<T>(
        data_dir: &Path,
        edit: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        let _lock = ConfigLock::acquire(data_dir)?;
        edit(&Self::load(data_dir)?)
    }

    /// Trim editor rows and keep the first occurrence of each exact hint.
    pub fn normalize_hotwords(words: &[String]) -> Result<Vec<String>> {
        let mut normalized = Vec::new();
        let mut seen = HashSet::new();
        for word in words {
            if let Some(trimmed) = Self::hotword_text(word)?
                && seen.insert(trimmed)
            {
                normalized.push(trimmed.to_owned());
            }
        }
        Ok(normalized)
    }

    /// `word` as one line without control characters, trimmed; `None` when empty.
    pub fn hotword_text(word: &str) -> Result<Option<&str>> {
        if word
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
        {
            return Err(Self::invalid_hotword());
        }
        let trimmed = word.trim();
        Ok((!trimmed.is_empty()).then_some(trimmed))
    }

    fn invalid_hotword() -> Error {
        Error::InvalidInput(
            "Supply a word or phrase on one line, without control characters.".into(),
        )
    }

    /// Removes a saved recognition hint by its exact text.
    pub fn remove_hotword(&mut self, word: &str) -> bool {
        let count = self.hotwords.len();
        self.hotwords.retain(|saved| saved != word);
        self.hotwords.len() != count
    }

    /// Adds recognition hints that aren't listed yet, without regard to case;
    /// how many were new.
    pub fn add_hotwords(&mut self, words: &[String]) -> Result<usize> {
        let folded = |word: &String| word.trim().to_lowercase();
        let mut listed: HashSet<String> = self.hotwords.iter().map(folded).collect();
        let mut new = Self::normalize_hotwords(words)?;
        new.retain(|word| listed.insert(folded(word)));
        let added = new.len();
        self.hotwords.append(&mut new);
        Ok(added)
    }

    /// Checks what [`Config::load`] would refuse, so no write leaves an
    /// unreadable file.
    fn validate(&self, path: &Path) -> Result<()> {
        self.dictation
            .validate()
            .map_err(|e| Error::InvalidInput(format!("{}: [dictation] {e}", path.display())))?;
        validate_review_min_speech_s(self.review_min_speech_s())
            .map_err(|e| Error::InvalidInput(format!("{}: {e}", path.display())))?;
        if !(-1.0..=1.0).contains(&self.identity_checks.similarity_floor) {
            return Err(Error::InvalidInput(format!(
                "{}: [identity_checks] similarity_floor must be between -1 and 1",
                path.display()
            )));
        }
        for (model, t) in &self.identity {
            t.validate().map_err(|e| {
                Error::InvalidInput(format!("{}: [identity.{model:?}] {e}", path.display()))
            })?;
        }
        validate_lead(self.notifications.calendar_lead_minutes)
            .map_err(|e| Error::InvalidInput(format!("{}: [notifications] {e}", path.display())))?;
        Ok(())
    }

    /// Writes `self` as the next revision; the caller holds the config lock
    /// and has checked the file's revision.
    pub(crate) fn write_locked(&mut self, data_dir: &Path) -> Result<()> {
        let mut next = self.clone();
        match next.write_locked_tracked(data_dir)? {
            Some(sync_err) => Err(sync_err),
            None => {
                *self = next;
                Ok(())
            }
        }
    }

    /// Writes `self` as the next revision, returning `Ok(Some(err))` when
    /// `config.toml` was atomically renamed into place before `sync_dir` failed.
    pub(crate) fn write_locked_tracked(&mut self, data_dir: &Path) -> Result<Option<Error>> {
        let path = Self::path(data_dir);
        let mut next = self.clone();
        next.strip_named_naming_values();
        next.validate(&path)?;
        next.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| Error::Internal("config revision overflow".into()))?;
        let text = toml::to_string(&next)
            .map_err(|e| Error::Internal(format!("serialising config: {e}")))?;
        let mut published = false;
        match fsutil::write_atomic_tracked(&path, text.as_bytes(), &mut published) {
            Ok(()) => {
                *self = next;
                Ok(None)
            }
            Err(err) if published => {
                *self = next;
                Ok(Some(err))
            }
            Err(err) => Err(err),
        }
    }

    /// Effective thresholds for a speaker model, including shipped naming defaults.
    pub fn thresholds(&self, model: &str) -> Option<Thresholds> {
        let stored = self.identity.get(model).copied();
        if let Some(naming) = Self::named_naming(&self.speaker_naming_presets, model) {
            let mut effective = stored.unwrap_or_default();
            naming.apply(&mut effective);
            Some(effective)
        } else {
            stored
        }
    }

    fn named_naming(
        presets: &BTreeMap<String, SpeakerNamingPreset>,
        model: &str,
    ) -> Option<SpeakerNaming> {
        let preset = presets
            .get(model)
            .copied()
            .unwrap_or(SpeakerNamingPreset::Standard);
        SpeakerNaming::named(model, preset)
    }

    fn strip_named_naming_values(&mut self) {
        self.identity.retain(|model, thresholds| {
            if Self::named_naming(&self.speaker_naming_presets, model).is_some() {
                thresholds.auto_name = None;
                thresholds.suggest = None;
                thresholds.margin = None;
                thresholds.merge.is_some() || thresholds.auto_merge.is_some()
            } else {
                true
            }
        });
    }

    pub fn speaker_naming(&self, model: &str) -> SpeakerNaming {
        let thresholds = self.thresholds(model).unwrap_or_default();
        SpeakerNaming {
            preset: Self::named_naming(&self.speaker_naming_presets, model)
                .map_or(SpeakerNamingPreset::Custom, |naming| naming.preset),
            auto_name: thresholds.auto_name,
            suggest: thresholds.suggest,
            margin: thresholds.margin,
        }
    }

    pub fn set_speaker_naming(&mut self, model: &str, naming: SpeakerNaming) -> Result<()> {
        if naming.preset == SpeakerNamingPreset::Custom {
            let mut thresholds = self.identity.get(model).copied().unwrap_or_default();
            naming.apply(&mut thresholds);
            thresholds.validate().map_err(Error::InvalidInput)?;
            self.identity.insert(model.to_owned(), thresholds);
        } else if SpeakerNaming::named(model, naming.preset).is_none() {
            return Err(Error::InvalidInput(format!(
                "The {model} speaker model has no named speaker naming presets. Choose Custom."
            )));
        }
        self.speaker_naming_presets
            .insert(model.to_owned(), naming.preset);
        self.strip_named_naming_values();
        Ok(())
    }

    pub fn speaker_grouping(&self, model: &str) -> SpeakerGrouping {
        let thresholds = self.identity.get(model).copied().unwrap_or_default();
        let custom = SpeakerGrouping {
            preset: SpeakerGroupingPreset::Custom,
            merge: thresholds.merge,
            auto_merge: thresholds.auto_merge,
        };
        if self.speaker_grouping_presets.get(model) == Some(&SpeakerGroupingPreset::Custom) {
            return custom;
        }
        [SpeakerGrouping::STANDARD, SpeakerGrouping::CONSERVATIVE]
            .into_iter()
            .find(|preset| preset.merge == custom.merge && preset.auto_merge == custom.auto_merge)
            .unwrap_or(custom)
    }

    pub fn set_speaker_grouping(&mut self, model: &str, grouping: SpeakerGrouping) {
        self.speaker_grouping_presets
            .insert(model.to_owned(), grouping.preset);
        let thresholds = self.identity.entry(model.to_owned()).or_default();
        thresholds.merge = grouping.merge;
        thresholds.auto_merge = grouping.auto_merge;
    }

    /// Saves a calibration while preserving naming presets and existing
    /// grouping choices. Returns the resulting effective thresholds.
    pub fn set_calibrated_thresholds(&mut self, model: &str, mut fitted: Thresholds) -> Thresholds {
        let grouping = self.speaker_grouping(model);
        if grouping.preset != SpeakerGroupingPreset::Custom
            || self.speaker_grouping_presets.contains_key(model)
        {
            fitted.merge = grouping.merge;
            fitted.auto_merge = grouping.auto_merge;
        } else {
            fitted = fitted.keep_auto_merge(self.identity.get(model));
        }
        self.identity.insert(model.to_owned(), fitted);
        self.strip_named_naming_values();
        if let Some(naming) = Self::named_naming(&self.speaker_naming_presets, model) {
            naming.apply(&mut fitted);
        }
        fitted
    }

    /// Whether the user has meetings from `source` summarized without asking
    /// each time. Not yet permission to send a recorded one: that approval
    /// names its recipients, which `outbound::auto_approved` compares.
    pub fn auto_enriches(&self, source: Source) -> bool {
        match source {
            Source::Import => self.auto_enrich == AutoEnrich::New,
            Source::Recording => self.recorded_approval().is_some(),
        }
    }

    /// The approval for recorded meetings: its random ID and the fingerprint
    /// of the providers it was given for. Any other value approves nothing.
    pub fn recorded_approval(&self) -> Option<(&str, &str)> {
        let (id, recipients) = (self.auto_enrich_recorded_opt_in.as_deref()?).split_once(' ')?;
        let hex = |s: &str, len| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
        (hex(id, 32) && hex(recipients, 64)).then_some((id, recipients))
    }

    /// Approves exactly `recipients` for recorded meetings, or nobody. The
    /// same ones again keep the approval; off and on again is another one,
    /// whatever the clock says.
    pub fn approve_recorded(&mut self, recipients: Option<&str>) {
        if recipients.is_none() || self.recorded_approval().map(|(_, r)| r) != recipients {
            self.auto_enrich_recorded_opt_in =
                recipients.map(|r| format!("{:032x} {r}", rand::random::<u128>()));
        }
    }

    /// What the confirmation of a job queued for a recorded meeting ends
    /// with, so that it is worth nothing once the user switched that off,
    /// also after they switch it on again. An older version compares the
    /// whole confirmation and refuses it.
    pub fn recorded_opt_in(&self) -> Option<String> {
        self.recorded_approval().map(|(id, _)| format!("@{id}"))
    }

    /// The settings of provider `id`, if any.
    pub fn provider(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers.get(id)
    }

    /// Whether `broscribe mcp` may serve agents (`[mcp] enabled`, off when unset).
    pub fn mcp_enabled(&self) -> bool {
        self.mcp.enabled.unwrap_or(false)
    }

    /// Whether the agent opens the menu-bar app at start (`[app]
    /// open_at_login`, on when unset).
    pub fn open_at_login(&self) -> bool {
        self.app.open_at_login.unwrap_or(true)
    }

    pub fn show_status_item(&self) -> bool {
        self.app.show_status_item.unwrap_or(true)
    }

    /// Whether live speaker identification runs while recording (`[live]
    /// identity`, on when unset).
    pub fn live_identity_enabled(&self) -> bool {
        self.live.identity.unwrap_or(true)
    }

    /// Whether the live preview may suggest the user's own person while the
    /// speaker model is uncalibrated (`[live]
    /// allow_uncalibrated_me_suggestions`, off when unset). Suggestions
    /// only: never automatic naming or enrollment.
    pub fn allow_uncalibrated_me_suggestions(&self) -> bool {
        self.live.allow_uncalibrated_me_suggestions
    }
}

/// The data directory's config write lock: an OS lock on its own open
/// handle of `<data_dir>/config.lock`, so writers in this process and in
/// others exclude one another. Released on drop.
pub(crate) struct ConfigLock {
    file: File,
}

impl ConfigLock {
    /// Creates `data_dir` if needed and takes the lock, polling for up to
    /// [`CONFIG_LOCK_WAIT`], else `config_busy`.
    pub(crate) fn acquire(data_dir: &Path) -> Result<Self> {
        const POLL: Duration = Duration::from_millis(20);
        std::fs::create_dir_all(data_dir).map_err(|e| Error::io_at(data_dir, e))?;
        let path = data_dir.join(CONFIG_LOCK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::io_at(&path, e))?;
        let deadline = Instant::now() + CONFIG_LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(Error::Service {
                            code: CONFIG_BUSY,
                            message: format!(
                                "another writer is changing the settings in {}",
                                data_dir.display()
                            ),
                        });
                    }
                    std::thread::sleep(POLL.min(deadline - now));
                }
                Err(TryLockError::Error(e)) => return Err(Error::io_at(&path, e)),
            }
        }
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_settings_require_the_same_complete_file_even_at_the_same_revision() {
        let dir = tempfile::tempdir().unwrap();
        let path = Config::path(dir.path());
        let load = || VisualSettingsSnapshot::load(dir.path());
        let enabled = b"[visual_context]\nmeetings = true\n";
        std::fs::write(&path, enabled).unwrap();
        let (original, config) = load().unwrap();
        assert!(config.visual_context.meetings && original.current());
        std::fs::rename(&path, dir.path().join("old")).unwrap();
        std::fs::write(&path, enabled).unwrap();
        assert!(!original.current());
        let (copy, _) = load().unwrap();
        std::fs::write(&path, b"[visual_context]\nmeetings= false\n").unwrap();
        assert!(!copy.current());
        // A valid TOML prefix within the budget must not authorize the
        // selection if the rest of the file cannot be checked.
        let mut oversized = enabled.to_vec();
        oversized.resize(VisualSettingsSnapshot::LIMIT + 1, b' ');
        std::fs::write(&path, oversized).unwrap();
        assert!(load().is_none());
    }

    #[test]
    fn speaker_grouping_persists_per_model_and_survives_calibration() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let model = config.profile.speaker_embedding.clone();
        let existing = config.identity.entry(model.clone()).or_default();
        existing.merge = SpeakerGrouping::CONSERVATIVE.merge;
        existing.auto_merge = SpeakerGrouping::CONSERVATIVE.auto_merge;
        existing.auto_name = Some(0.9);
        assert_eq!(
            config.speaker_grouping(&model),
            SpeakerGrouping::CONSERVATIVE
        );
        let calibration = Thresholds {
            auto_name: Some(0.85),
            merge: Some(0.95),
            ..Thresholds::default()
        };
        let mut legacy = config.clone();
        legacy.set_calibrated_thresholds(&model, calibration);
        assert_eq!(
            legacy.speaker_grouping(&model),
            SpeakerGrouping::CONSERVATIVE
        );

        let custom = SpeakerGrouping::custom(Some(50.0), Some(80.0)).unwrap();
        config.set_speaker_grouping(&model, custom);
        assert_eq!(config.thresholds(&model).unwrap().auto_name, Some(0.8));
        config.save(dir.path()).unwrap();
        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(config.speaker_grouping(&model), custom);
        assert_eq!(config.speaker_grouping("other").auto_merge, None);

        let fitted = config.set_calibrated_thresholds(&model, calibration);
        assert_eq!(fitted.auto_name, Some(0.8));
        assert_eq!(config.speaker_grouping(&model), custom);
        assert!(SpeakerGrouping::custom(Some(80.0), Some(79.9)).is_err());
        assert!(SpeakerGrouping::custom(None, Some(f32::NAN)).is_err());
    }

    #[test]
    fn speaker_naming_migrates_legacy_values_and_persists_only_the_named_choice() {
        let dir = tempfile::tempdir().unwrap();
        let model = "nemo-titanet-large";
        let standard = SpeakerNaming::named(model, SpeakerNamingPreset::Standard).unwrap();
        let conservative = SpeakerNaming::named(model, SpeakerNamingPreset::Conservative).unwrap();
        assert_eq!(Config::default().speaker_naming(model), standard);
        assert_eq!(Config::default().thresholds("wespeaker-resnet34-lm"), None);
        std::fs::write(
            Config::path(dir.path()),
            "[identity.\"nemo-titanet-large\"]\nauto_name = 0.79\nsuggest = 0.896\nmargin = 0.12\nmerge = 0.5\nauto_merge = 0.8\n[speaker_grouping_presets]\n\"nemo-titanet-large\" = \"custom\"\n",
        )
        .unwrap();
        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(config.speaker_naming(model), standard);
        let grouping = config.speaker_grouping(model);
        assert_eq!(
            grouping,
            SpeakerGrouping::custom(Some(50.0), Some(80.0)).unwrap()
        );
        config.set_speaker_naming(model, conservative).unwrap();
        config.save(dir.path()).unwrap();

        let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(text.contains("[speaker_naming_presets]"));
        assert!(text.contains("conservative"));
        for field in ["auto_name", "suggest", "margin"] {
            assert!(!text.contains(&format!("{field} =")), "{field}");
        }
        let saved = Config::load(dir.path()).unwrap();
        assert_eq!(saved.speaker_naming(model), conservative);
        assert_eq!(saved.speaker_grouping(model), grouping);
    }

    #[test]
    fn identity_check_floor_round_trips_independently_of_naming_and_rejects_invalid_values() {
        let dir = tempfile::tempdir().unwrap();
        let model = "nemo-titanet-large";
        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(config.identity_checks, IdentityCheckConfig::default());
        assert_eq!(config.thresholds(model).unwrap().suggest, Some(0.70));

        config.identity_checks.similarity_floor = 0.25;
        config.save(dir.path()).unwrap();
        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(config.identity_checks.similarity_floor, 0.25);
        assert_eq!(config.thresholds(model).unwrap().suggest, Some(0.70));

        config.identity_checks.similarity_floor = f32::NAN;
        assert!(config.save(dir.path()).is_err());
        assert_eq!(
            Config::load(dir.path())
                .unwrap()
                .identity_checks
                .similarity_floor,
            0.25
        );
        std::fs::write(
            Config::path(dir.path()),
            "[identity_checks]\nsimilarity_floor = 1.1\n",
        )
        .unwrap();
        assert!(Config::load(dir.path()).is_err());
    }

    #[test]
    fn speaker_naming_calibration_changes_custom_only_and_floors_are_validated() {
        let model = "nemo-titanet-large";
        let mut config = Config::default();
        let fitted = Thresholds {
            auto_name: Some(0.85),
            suggest: Some(0.65),
            margin: Some(0.12),
            ..Default::default()
        };
        assert_eq!(
            config.set_calibrated_thresholds(model, fitted).auto_name,
            Some(0.80)
        );
        let custom = SpeakerNaming::custom(Some(75.0), Some(55.0), Some(5.0)).unwrap();
        config.set_speaker_naming(model, custom).unwrap();
        let dir = tempfile::tempdir().unwrap();
        config.save(dir.path()).unwrap();
        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(config.speaker_naming(model), custom);
        assert_eq!(config.set_calibrated_thresholds(model, fitted), fitted);
        assert_eq!(
            config.speaker_naming(model).preset,
            SpeakerNamingPreset::Custom
        );
        assert_eq!(
            config.set_calibrated_thresholds("another-model", fitted),
            fitted
        );
        assert_eq!(
            config.speaker_naming("another-model").preset,
            SpeakerNamingPreset::Custom
        );

        assert!(SpeakerNaming::custom(Some(60.0), Some(65.0), None).is_err());
        assert!(SpeakerNaming::custom(None, None, Some(f32::NAN)).is_err());
        assert!(
            Thresholds {
                suggest: Some(0.9),
                ..fitted
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn model_names_are_validated() {
        for ok in ["gpt-5", "sonnet", "x-ai/grok-4.1", &"m".repeat(200)] {
            validate_model_name(ok).unwrap();
        }
        for bad in ["", "-x", "a b", "a\tb", "a\u{7}b", "a\nb", &"m".repeat(201)] {
            let e = validate_model_name(bad).unwrap_err();
            assert_eq!(e.code(), "invalid_input", "{bad:?}");
        }
    }

    #[test]
    fn integration_settings_survive_unrelated_config_save() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(Config::path(dir.path()), "[integration.google]\nclient_id = 'synthetic-client'\nfuture_setting = true\n[detect.policies]\nteams = 'ask'\n").unwrap();
        let mut config = Config::load(dir.path()).unwrap();
        config.default_language = Some("pt-BR".into());
        config.save(dir.path()).unwrap();
        let saved = Config::load(dir.path()).unwrap();
        assert_eq!(
            saved.integration["google"]["client_id"].as_str(),
            Some("synthetic-client")
        );
        assert_eq!(
            saved.integration["google"]["future_setting"].as_bool(),
            Some(true)
        );
        assert_eq!(saved.detect.policies["teams"], "ask");
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(dir.path()).unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.profile.speaker_embedding, "nemo-titanet-large");
        assert_eq!(c.import_handling, Handling::Copy);
    }

    #[test]
    fn only_a_fresh_or_explicitly_unchosen_profile_allows_preselection() {
        let dir = tempfile::tempdir().unwrap();
        let mut fresh = Config::load(dir.path()).unwrap();
        assert!(fresh.setup.allows_asr_preselection());
        fresh.save(dir.path()).unwrap();
        assert!(
            Config::load(dir.path())
                .unwrap()
                .setup
                .allows_asr_preselection()
        );

        // A previous CLI rewriting settings drops the choice marker.
        for legacy in [
            "",
            "[setup]\ncompleted_steps = []\ndefer_assistant = false\n",
        ] {
            std::fs::write(Config::path(dir.path()), legacy).unwrap();
            let mut cfg = Config::load(dir.path()).unwrap();
            assert!(!cfg.setup.allows_asr_preselection());
            cfg.save(dir.path()).unwrap();
            assert!(
                !Config::load(dir.path())
                    .unwrap()
                    .setup
                    .allows_asr_preselection()
            );
        }
    }

    #[test]
    fn mcp_defaults_off_and_open_at_login_defaults_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = Config::load(dir.path()).unwrap();
        assert!(!defaults.mcp_enabled());
        assert!(defaults.open_at_login());
        defaults.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(!text.contains("[mcp]") && !text.contains("[app]"), "{text}");

        let mut config = defaults;
        config.mcp.enabled = Some(false);
        config.app.open_at_login = Some(false);
        config.save(dir.path()).unwrap();
        let saved = Config::load(dir.path()).unwrap();
        assert!(!saved.mcp_enabled());
        assert!(!saved.open_at_login());
        assert_eq!(saved, config);

        std::fs::write(
            Config::path(dir.path()),
            "[mcp]\nenabled = true\n[app]\nopen_at_login = true\n",
        )
        .unwrap();
        let explicit = Config::load(dir.path()).unwrap();
        assert_eq!(explicit.mcp.enabled, Some(true));
        assert_eq!(explicit.app.open_at_login, Some(true));
    }

    #[test]
    fn mcp_tools_accept_presets_and_lists_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        for (text, expected) in [
            (
                "[mcp]\ntools = \"basic\"\n",
                McpToolsConfig::Preset(McpToolsPreset::Basic),
            ),
            (
                "[mcp]\ntools = \"read\"\n",
                McpToolsConfig::Preset(McpToolsPreset::Read),
            ),
            (
                "[mcp]\ntools = \"all\"\n",
                McpToolsConfig::Preset(McpToolsPreset::All),
            ),
            (
                "[mcp]\ntools = [\"get_meeting\", \"list_people\"]\n",
                McpToolsConfig::List(vec!["get_meeting".into(), "list_people".into()]),
            ),
        ] {
            std::fs::write(Config::path(dir.path()), text).unwrap();
            let mut config = Config::load(dir.path()).unwrap();
            assert_eq!(config.mcp.tools.as_ref(), Some(&expected), "{text}");
            assert!(!config.mcp_enabled(), "tools alone never turn MCP on");
            config.save(dir.path()).unwrap();
            let saved = std::fs::read_to_string(Config::path(dir.path())).unwrap();
            assert!(
                saved.contains("[mcp]") && saved.contains("tools"),
                "{saved}"
            );
            assert_eq!(Config::load(dir.path()).unwrap(), config);
        }
        std::fs::write(Config::path(dir.path()), "[mcp]\ntools = \"most\"\n").unwrap();
        assert!(Config::load(dir.path()).is_err());
    }

    #[test]
    fn live_identity_defaults_on_round_trips_and_rejects_non_booleans() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = Config::load(dir.path()).unwrap();
        assert!(defaults.live_identity_enabled());
        defaults.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(!text.contains("[live]"), "{text}");

        let mut config = defaults;
        config.live.identity = Some(false);
        config.save(dir.path()).unwrap();
        let saved = Config::load(dir.path()).unwrap();
        assert!(!saved.live_identity_enabled());
        assert_eq!(saved, config);

        std::fs::write(Config::path(dir.path()), "[live]\nidentity = \"off\"\n").unwrap();
        assert_eq!(
            Config::load(dir.path()).unwrap_err().code(),
            "invalid_input"
        );
    }

    #[test]
    fn default_template_alone_survives_save_reload_and_is_forgotten_with_its_template() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.enrichment.default_template = Some("bant".into());
        config.templates.auto = vec!["bant".into(), "other".into()];
        config.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("default_template = \"bant\""), "{text}");

        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(config.enrichment.default_template.as_deref(), Some("bant"));
        assert_eq!(config.enrichment.instructions, None);

        config.forget_template("other");
        assert_eq!(config.enrichment.default_template.as_deref(), Some("bant"));
        config.forget_template("bant");
        assert_eq!(config.enrichment.default_template, None);
        assert!(config.templates.auto.is_empty());
        config.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(!text.contains("[enrichment]"), "{text}");
        assert_eq!(
            Config::load(dir.path()).unwrap().enrichment,
            EnrichmentConfig::default()
        );
    }

    #[test]
    fn save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let mut c = Config {
            library: Some("/tmp/lib".into()),
            default_language: Some("pt-BR".into()),
            import_handling: Handling::Reference,
            hotwords: vec!["Kubernetes".into()],
            ..Config::default()
        };
        c.identity.insert(
            "nemo-titanet-large".into(),
            Thresholds {
                auto_name: Some(0.7),
                suggest: Some(0.5),
                margin: Some(0.1),
                merge: None,
                auto_merge: Some(0.9),
            },
        );
        c.setup.completed_steps.push("language".into());
        c.setup.voice_session = Some("v-1".into());
        c.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        c.auto_enrich = AutoEnrich::Off;
        c.profile.llm = vec!["claude-cli".into()];
        c.providers.insert(
            "claude-cli".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(
                    DateTime::parse_from_rfc3339("2026-11-14T10:00:00-03:00").unwrap(),
                ),
                model: None,
                base_url: None,
                ..Default::default()
            },
        );
        c.save(&data).unwrap();
        assert_eq!(Config::load(&data).unwrap(), c);
        assert!(c.provider("claude-cli").unwrap().is_consented());
        assert!(c.provider("codex-cli").is_none());
    }

    /// Off and on again is another opt-in, and so is one for other recipients;
    /// on while on, and any other edit, keeps the one saved.
    #[test]
    fn each_switch_on_for_recorded_meetings_is_its_own_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|who| who.repeat(64));
        let switch = |to: Option<&str>| {
            Config::update(dir.path(), |c| {
                c.approve_recorded(to);
                c.auto_enrich = AutoEnrich::Off;
                Ok(())
            })
            .unwrap();
            let saved = Config::load(dir.path()).unwrap();
            assert_eq!(saved.recorded_approval().map(|(_, to)| to), to);
            saved.recorded_opt_in()
        };
        let first = switch(Some(&a));
        assert!(first.is_some());
        assert_eq!(switch(Some(&a)), first);
        let other = switch(Some(&b));
        assert!(other.is_some() && other != first);
        assert_eq!(switch(None), None);
        let second = switch(Some(&b));
        assert!(second.is_some() && second != other);
    }

    /// Only what the switch writes is an approval: not a word someone put in
    /// the file, nor an ID that names nobody.
    #[test]
    fn a_value_the_switch_did_not_write_approves_nothing() {
        let (id, to) = ("0".repeat(32), "a".repeat(64));
        for (value, on) in [
            (format!("{id} {to}"), true),
            (String::new(), false),
            ("off".into(), false),
            (id.clone(), false),
            (format!("{id} "), false),
            (format!("off {to}"), false),
        ] {
            let toml = format!("auto_enrich_recorded_opt_in = \"{value}\"");
            let mut config: Config = toml::from_str(&toml).unwrap();
            assert_eq!(config.auto_enriches(Source::Recording), on, "{value:?}");
            assert_eq!(config.recorded_opt_in().is_some(), on, "{value:?}");
            config.approve_recorded(None);
            assert_eq!(config.auto_enrich_recorded_opt_in, None);
        }
    }

    #[test]
    fn retention_toml_shapes() {
        let dir = tempfile::tempdir().unwrap();
        for (text, want) in [
            ("", Retention::KeepForever),
            (
                "[retention]\npolicy = \"keep_forever\"\n",
                Retention::KeepForever,
            ),
            (
                "[retention]\npolicy = \"delete_immediately\"\n",
                Retention::DeleteImmediately {
                    wait_until_named: false,
                },
            ),
            (
                "[retention]\npolicy = \"delete_after_days\"\ndays = 30\n",
                Retention::DeleteAfterDays { days: 30 },
            ),
        ] {
            std::fs::write(Config::path(dir.path()), text).unwrap();
            let c = Config::load(dir.path()).unwrap();
            assert_eq!(c.retention, want, "{text}");
            assert_eq!(c.auto_enrich, AutoEnrich::New);
            assert!(!c.auto_enriches(Source::Recording), "off after an update");
        }
        std::fs::write(
            Config::path(dir.path()),
            "[retention]\npolicy = \"delete_after_days\"\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(dir.path()).unwrap_err().code(),
            "invalid_input"
        );
    }

    #[test]
    fn retention_cli_round_trip_and_strictness_matrix() {
        for (raw, want) in [
            ("keep", Retention::KeepForever),
            (
                "processed",
                Retention::DeleteImmediately {
                    wait_until_named: false,
                },
            ),
            (
                "processed-and-named",
                Retention::DeleteImmediately {
                    wait_until_named: true,
                },
            ),
            ("days:1", Retention::DeleteAfterDays { days: 1 }),
            ("days:30", Retention::DeleteAfterDays { days: 30 }),
        ] {
            assert_eq!(Retention::parse_cli(raw).unwrap(), want);
            assert_eq!(want.cli_value(), raw);
        }
        for bad in [
            "",
            "forever",
            "keep_forever",
            "days:",
            "days:0",
            "days:-5",
            "days:+5",
            "days:abc",
            "days:999999999999",
        ] {
            assert_eq!(
                Retention::parse_cli(bad).unwrap_err().code(),
                "invalid_input",
                "{bad}"
            );
        }

        let keep = Retention::KeepForever;
        let processed = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let named = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        let days30 = Retention::DeleteAfterDays { days: 30 };
        let days7 = Retention::DeleteAfterDays { days: 7 };
        let days60 = Retention::DeleteAfterDays { days: 60 };

        // Equal or looser transitions never need confirmation.
        for (saved, proposed) in [
            (keep, keep),
            (processed, keep),
            (processed, processed),
            (processed, named),
            (named, keep),
            (named, named),
            (days30, keep),
            (days30, days30),
            (days30, days60),
        ] {
            assert!(
                !proposed.may_delete_more_than(saved),
                "expected {saved:?} -> {proposed:?} not to delete more"
            );
        }

        // Stricter or incomparable transitions can delete more recordings.
        for (saved, proposed) in [
            (keep, processed),
            (keep, named),
            (keep, days30),
            (named, processed),
            (named, days30),
            // `days` deletes a voice reading by age, voiceprints or not;
            // `processed` keeps an unconfirmed one.
            (processed, days30),
            (days30, days7),
            (days30, processed),
            (days30, named),
        ] {
            assert!(
                proposed.may_delete_more_than(saved),
                "expected {saved:?} -> {proposed:?} to require confirmation"
            );
        }
    }

    #[test]
    fn unconsented_provider_is_not_usable() {
        let enabled_only = ProviderConfig {
            enabled: true,
            ..ProviderConfig::default()
        };
        assert!(!enabled_only.is_consented());
        let consented_but_off = ProviderConfig {
            consented_at: Some(crate::schema::now()),
            ..ProviderConfig::default()
        };
        assert!(!consented_but_off.is_consented());
    }

    #[test]
    fn partial_file_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            Config::path(dir.path()),
            "import_handling = \"move\"\n[profile]\nspeaker_embedding = \"wespeaker-resnet34-lm\"\n",
        )
        .unwrap();
        let c = Config::load(dir.path()).unwrap();
        assert_eq!(c.import_handling, Handling::Move);
        assert_eq!(c.profile.speaker_embedding, "wespeaker-resnet34-lm");
        assert_eq!(c.profile.asr, "parakeet-tdt-0.6b-v3");
    }

    #[test]
    fn effective_load_migrates_retired_models_unless_restored_or_malformed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            Config::path(dir.path()),
            "[profile]\nasr = \"whisper-base\"\nspeaker_embedding = \"nemo-titanet-small\"\n[dictation]\nasr_model = \"whisper-base\"\n",
        )
        .unwrap();

        let (eff, migrations) = Config::load_effective(dir.path()).unwrap();
        assert_eq!(eff.dictation.asr_model.as_deref(), Some("whisper-small"));
        assert_eq!(eff.profile.asr, "whisper-small");
        assert_eq!(eff.profile.speaker_embedding, "nemo-titanet-large");
        assert_eq!(
            migrations,
            [
                ModelMigration {
                    role: "asr".into(),
                    from: "whisper-base".into(),
                    to: "whisper-small".into(),
                },
                ModelMigration {
                    role: "speaker_embedding".into(),
                    from: "nemo-titanet-small".into(),
                    to: "nemo-titanet-large".into(),
                },
            ]
        );
        // Raw load and no-op Config::update leave config.toml untouched.
        assert_eq!(
            Config::load(dir.path()).unwrap().profile.asr,
            "whisper-base"
        );
        Config::update(dir.path(), |_| Ok(())).unwrap();
        assert_eq!(Config::load(dir.path()).unwrap().revision(), 0);

        // User-restored retired model in models.toml is preserved untouched.
        std::fs::write(
            dir.path().join("models.toml"),
            "[[model]]\nid = \"whisper-base\"\nroles = [\"asr\"]\nruntime = \"whisper\"\n",
        )
        .unwrap();
        let (restored, migrations) = Config::load_effective(dir.path()).unwrap();
        assert_eq!(
            restored.dictation.asr_model.as_deref(),
            Some("whisper-base")
        );
        assert_eq!(restored.profile.asr, "whisper-base");
        assert_eq!(restored.profile.speaker_embedding, "nemo-titanet-large");
        assert_eq!(migrations.len(), 1);
        assert_eq!(migrations[0].from, "nemo-titanet-small");

        // Malformed models.toml falls back to raw config cleanly.
        std::fs::write(dir.path().join("models.toml"), "[[[").unwrap();
        let (fallback, migrations) = Config::load_effective(dir.path()).unwrap();
        assert_eq!(fallback.profile.asr, "whisper-base");
        assert!(migrations.is_empty());
    }

    #[test]
    fn nan_or_out_of_range_thresholds_are_rejected_at_load() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "merge = nan",
            "auto_name = -1.5",
            "margin = -0.1",
            "suggest = inf",
        ] {
            std::fs::write(
                Config::path(dir.path()),
                format!("[identity.\"nemo-titanet-large\"]\n{bad}\n"),
            )
            .unwrap();
            let err = Config::load(dir.path()).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{bad}");
            assert!(err.to_string().contains("nemo-titanet-large"), "{err}");
        }
        std::fs::write(
            Config::path(dir.path()),
            "[identity.\"nemo-titanet-large\"]\nauto_name = 0.7\nmargin = 0.1\nmerge = 0.8\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(dir.path())
                .unwrap()
                .thresholds("nemo-titanet-large")
                .unwrap()
                .merge,
            Some(0.8)
        );
    }

    #[test]
    fn audio_check_choice_is_per_pair_and_data_source_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.integration
            .insert("synthetic".into(), toml::Value::Boolean(true));
        let choice = |source: Option<&str>, handling: &str| AudioCheckChoice {
            saved_order: 0,
            input_uid: "mic".into(),
            input_channel: None,
            output_uid: "out".into(),
            output_data_source: source.map(str::to_owned),
            echo_handling: handling.into(),
        };
        c.set_audio_check(choice(Some("Speakers"), "residue_gating"));
        c.set_audio_check(choice(Some("Headphones"), "none"));
        c.set_audio_check(choice(Some("Speakers"), "full_aec"));
        assert_eq!(c.audio_checks.len(), 2);
        c.save(dir.path()).unwrap();
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded, c);
        assert_eq!(
            loaded
                .audio_check_for("mic", "out", Some("Speakers"))
                .map(|c| c.echo_handling.as_str()),
            Some("full_aec")
        );
        assert_eq!(
            loaded
                .audio_check_for("mic", "out", Some("Headphones"))
                .map(|c| c.echo_handling.as_str()),
            Some("none")
        );
        assert_eq!(loaded.audio_check_for("mic", "out", None), None);
        assert_eq!(
            loaded.audio_check_for("other", "out", Some("Speakers")),
            None
        );
    }

    #[test]
    fn audio_check_keeps_legacy_mix_and_distinct_channel_measurements() {
        let mut c = Config::default();
        let mix: AudioCheckChoice = toml::from_str(
            r#"
            input_uid = "interface"
            output_uid = "speakers"
            echo_handling = "none"
        "#,
        )
        .unwrap();
        let second = 2.try_into().unwrap();
        assert!(c.set_audio_check(mix.clone()));
        c.audio.mic_channels.insert("interface".into(), second);
        assert!(c.set_audio_check(AudioCheckChoice {
            input_channel: Some(second),
            echo_handling: "full_aec".into(),
            ..mix.clone()
        }));
        c.audio.mic_channels.clear();
        // Legacy readers see only the average. Both measurements survive a reload.
        let encoded = toml::to_string(&c).unwrap();
        let mut c: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(c.audio_checks.len(), 1);
        assert_eq!(c.audio_checks[0].echo_handling, "none");
        assert_eq!(
            c.all_audio_checks().last().unwrap().input_channel,
            Some(second)
        );
        let saved = |c: &Config| {
            c.audio_check_for("interface", "speakers", None)
                .map(|check| check.echo_handling.clone())
        };
        assert_eq!(saved(&c).as_deref(), Some("none"));
        for id in ["interface", "coreaudio:interface"] {
            c.audio.mic_channels.insert(id.into(), second);
            assert_eq!(saved(&c).as_deref(), Some("full_aec"));
            c.audio
                .mic_channels
                .insert(id.into(), 3.try_into().unwrap());
            assert_eq!(saved(&c), None);
            c.audio.mic_channels.clear();
        }
        assert_eq!(saved(&c).as_deref(), Some("none"));
    }

    #[test]
    fn audio_check_keeps_the_mix_on_routes_that_cannot_select_channels() {
        let mut c = Config::default();
        for uid in ["pipewire:usb", "alsa:hw:CARD=0"] {
            let mix = AudioCheckChoice {
                saved_order: 0,
                input_uid: uid.into(),
                input_channel: None,
                output_uid: "out".into(),
                output_data_source: None,
                echo_handling: "none".into(),
            };
            assert!(c.set_audio_check(mix.clone()));
            let second = 2.try_into().unwrap();
            c.audio.mic_channels.insert(uid.into(), second);
            assert!(!c.set_audio_check(mix.clone()));
            let selected = AudioCheckChoice {
                input_channel: Some(second),
                ..mix
            };
            assert!(!c.set_audio_check(selected.clone()));
            assert_eq!(
                c.audio_check_for(uid, "out", None).unwrap().input_channel,
                None
            );
            c.audio.pinned_mic = Some(uid.into());
            let named = uid == "pipewire:usb";
            assert_eq!(c.set_audio_check(selected), named);
            assert_eq!(
                c.audio_check_for(uid, "out", None).unwrap().input_channel,
                named.then_some(second)
            );
        }
    }

    fn hotwords(config: &Config) -> Vec<String> {
        let mut words = config.hotwords.clone();
        words.sort();
        words
    }

    #[test]
    fn concurrent_writers_with_different_libraries_lose_no_change() {
        use std::sync::{Arc, Barrier};

        let data = tempfile::tempdir().unwrap();
        let libraries = tempfile::tempdir().unwrap();
        const WRITERS: usize = 8;
        let barrier = Arc::new(Barrier::new(WRITERS));
        let handles: Vec<_> = (0..WRITERS)
            .map(|i| {
                let data = data.path().to_path_buf();
                let library = libraries.path().join(format!("library-{i}"));
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    std::fs::create_dir_all(&library).unwrap();
                    // Each writer holds its own library's lock: the config
                    // lock belongs to the data directory, not to a library.
                    let _library =
                        crate::lock::LibraryLock::acquire(&library, Duration::ZERO).unwrap();
                    barrier.wait();
                    let word = format!("w{i}");
                    if i % 2 == 0 {
                        let (saved, ()) = Config::update(&data, |c| {
                            c.library = Some(library.clone());
                            c.hotwords.push(word);
                            Ok(())
                        })
                        .unwrap();
                        return saved.revision();
                    }
                    // Snapshot writers reload and reapply after a stale save.
                    for _ in 0..1000 {
                        let mut snapshot = Config::load(&data).unwrap();
                        snapshot.library = Some(library.clone());
                        snapshot.hotwords.push(word.clone());
                        match snapshot.save(&data) {
                            Ok(()) => return snapshot.revision(),
                            Err(e) => assert_eq!(e.code(), CONFIG_STALE),
                        }
                    }
                    panic!("writer {i} never saved");
                })
            })
            .collect();
        let mut revisions: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        revisions.sort_unstable();
        assert_eq!(revisions, (1..=WRITERS as u64).collect::<Vec<_>>());
        let saved = Config::load(data.path()).unwrap();
        assert_eq!(saved.revision(), WRITERS as u64);
        let mut want: Vec<String> = (0..WRITERS).map(|i| format!("w{i}")).collect();
        want.sort();
        assert_eq!(hotwords(&saved), want);
    }

    #[test]
    fn stale_snapshots_are_refused_without_touching_file_or_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = Config::path(dir.path());
        std::fs::write(
            &path,
            "hotwords = ['legacy']\n[integration.google]\nclient_id = 'synthetic-client'\n",
        )
        .unwrap();
        let mut first = Config::load(dir.path()).unwrap();
        let mut second = Config::load(dir.path()).unwrap();
        assert_eq!((first.revision(), second.revision()), (0, 0));

        first.default_language = Some("pt-BR".into());
        first.save(dir.path()).unwrap();
        assert_eq!(first.revision(), 1);
        let after_first = std::fs::read_to_string(&path).unwrap();

        second.hotwords.push("lost?".into());
        let err = second.save(dir.path()).unwrap_err();
        assert_eq!(err.code(), CONFIG_STALE);
        assert_eq!(second.revision(), 0, "a refused save keeps the snapshot");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after_first);
        assert_eq!(
            Config::default().save(dir.path()).unwrap_err().code(),
            CONFIG_STALE,
            "a never-read default never overwrites a saved file"
        );

        let (updated, ()) = Config::update(dir.path(), |c| {
            c.hotwords.push("kept".into());
            Ok(())
        })
        .unwrap();
        assert_eq!(updated.revision(), 2);
        assert_eq!(
            first.save(dir.path()).unwrap_err().code(),
            CONFIG_STALE,
            "a snapshot older than a fresh update is stale too"
        );
        let saved = Config::load(dir.path()).unwrap();
        assert_eq!(saved, updated);
        assert_eq!(saved.default_language.as_deref(), Some("pt-BR"));
        assert_eq!(hotwords(&saved), ["kept", "legacy"]);
        assert_eq!(
            saved.integration["google"]["client_id"].as_str(),
            Some("synthetic-client")
        );
    }

    #[test]
    fn revisions_are_persisted_in_write_order_and_only_real_writes_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = Config::path(dir.path());
        let (unchanged, ()) = Config::update(dir.path(), |_| Ok(())).unwrap();
        assert_eq!(unchanged.revision(), 0);
        assert!(
            !path.exists(),
            "an edit that changes nothing writes nothing"
        );

        std::fs::write(&path, "hotwords = ['a']\n").unwrap();
        let mut legacy = Config::load(dir.path()).unwrap();
        assert_eq!(legacy.revision(), 0, "files without a revision read as 0");
        legacy.hotwords.push("b".into());
        legacy.save(dir.path()).unwrap();
        assert_eq!(Config::load(dir.path()).unwrap().revision(), 1);

        let (second, n) = Config::update(dir.path(), |c| {
            c.hotwords.push("c".into());
            Ok(c.hotwords.len())
        })
        .unwrap();
        assert_eq!((second.revision(), n), (2, 3));
        let (same, ()) = Config::update(dir.path(), |_| Ok(())).unwrap();
        assert_eq!(same.revision(), 2);

        let before = std::fs::read_to_string(&path).unwrap();
        let err = Config::update(dir.path(), |c| {
            c.hotwords.push("never".into());
            Err::<(), _>(Error::InvalidInput("synthetic refusal".into()))
        })
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        let err = Config::update(dir.path(), |c| {
            c.identity.insert(
                "nemo-titanet-large".into(),
                Thresholds {
                    merge: Some(f32::NAN),
                    ..Thresholds::default()
                },
            );
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            err.code(),
            "invalid_input",
            "no write leaves an unreadable file"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        let mut next = Config::load(dir.path()).unwrap();
        next.consent_reminder = true;
        next.save(dir.path()).unwrap();
        assert_eq!(next.revision(), 3);
        assert_eq!(Config::load(dir.path()).unwrap(), next);

        std::fs::write(&path, "revision = -1\n").unwrap();
        assert_eq!(
            Config::load(dir.path()).unwrap_err().code(),
            "invalid_input"
        );
        let malformed = "[live]\nidentity = \"off\"\n";
        std::fs::write(&path, malformed).unwrap();
        assert_eq!(
            Config::default().save(dir.path()).unwrap_err().code(),
            "invalid_input",
            "an unreadable file is never overwritten"
        );
        assert_eq!(
            Config::update(dir.path(), |_| Ok(())).unwrap_err().code(),
            "invalid_input"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
    }

    #[test]
    fn update_tracked_reports_sync_dir_warning_after_publish_and_custom_ids_stay_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        fsutil::fail_next_dir_sync_for(Some(CONFIG_FILE));
        let (edited, value, sync_err) = Config::update_tracked(dir.path(), |c| {
            c.hotwords.push("published".into());
            Ok(42_u8)
        })
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(edited.revision(), 1);
        assert!(
            sync_err.is_some(),
            "post-rename sync_dir error must surface"
        );
        assert_eq!(
            Config::load(dir.path()).unwrap(),
            edited,
            "published config must already be readable on disk"
        );

        // Plain Config::update keeps failing on post-rename sync_dir error.
        fsutil::fail_next_dir_sync_for(Some(CONFIG_FILE));
        assert!(
            Config::update(dir.path(), |c| {
                c.hotwords.push("second".into());
                Ok(())
            })
            .is_err()
        );

        // Backwards clock rollback: an existing future-dated custom ID or
        // persisted `last_custom_http_provider_id` high-water mark (even after
        // the provider entry is removed from `config.providers`) forces the next
        // allocation strictly forward, and the 48-bit maximum fails closed
        // instead of wrapping to 0.
        let future = "openai-http-030000000000";
        let next = next_custom_http_provider_id(["openai-http", future]).unwrap();
        assert_eq!(next, "openai-http-030000000001");

        // Persisted high-water mark stays omitted when None and keeps IDs
        // monotonic after the entry is removed from `config.providers`.
        let default_toml = toml::to_string(&Config::default()).unwrap();
        assert!(
            !default_toml.contains("last_custom_http_provider_id"),
            "default config serialization must omit last_custom_http_provider_id"
        );
        let dir2 = tempfile::tempdir().unwrap();
        let mut hwm_cfg = Config {
            last_custom_http_provider_id: Some(future.into()),
            ..Default::default()
        };
        hwm_cfg.save(dir2.path()).unwrap();
        let reloaded = Config::load(dir2.path()).unwrap();
        assert!(reloaded.providers.is_empty());
        assert_eq!(
            reloaded.last_custom_http_provider_id.as_deref(),
            Some(future)
        );
        let after_remove = next_custom_http_provider_id(
            reloaded
                .providers
                .keys()
                .map(String::as_str)
                .chain(reloaded.last_custom_http_provider_id.as_deref()),
        )
        .unwrap();
        assert_eq!(after_remove, "openai-http-030000000001");

        // Reaching 0xffffffffffff succeeds once from 0xfffffffffffe, then fails closed.
        assert_eq!(
            next_custom_http_provider_id(["openai-http-fffffffffffe"]).unwrap(),
            "openai-http-ffffffffffff"
        );
        let overflow = next_custom_http_provider_id(["openai-http-ffffffffffff"]).unwrap_err();
        assert_eq!(overflow.code(), "invalid_input");
    }

    #[test]
    fn unrelated_integration_and_update_settings_survive_fresh_edits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            Config::path(dir.path()),
            "[integration.microsoft-graph]\nclient_id = 'synthetic-client'\nfuture_setting = 3\n\
             [updates]\nenabled = true\nfeed_url = 'https://example.org/feed.json'\nchannel = 'beta'\n\
             trusted_keys = ['00']\n",
        )
        .unwrap();
        let (saved, ()) = Config::update(dir.path(), |c| {
            c.live.identity = Some(false);
            Ok(())
        })
        .unwrap();
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded, saved);
        assert!(!loaded.live_identity_enabled());
        let graph = &loaded.integration["microsoft-graph"];
        assert_eq!(graph["client_id"].as_str(), Some("synthetic-client"));
        assert_eq!(graph["future_setting"].as_integer(), Some(3));
        assert_eq!(
            loaded.updates,
            UpdateSettings {
                enabled: true,
                feed_url: Some("https://example.org/feed.json".into()),
                channel: "beta".into(),
                trusted_keys: vec!["00".into()],
                signer: None,
            }
        );
    }

    #[test]
    fn new_settings_default_off_round_trip_and_reject_malformed_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = Config::load(dir.path()).unwrap();
        assert!(!defaults.allow_uncalibrated_me_suggestions());
        assert_eq!(defaults.appearance.reading_size, ReadingSize::Standard);
        assert_eq!(defaults.appearance.theme, ThemeChoice::System);
        let updates = &defaults.updates;
        assert!(updates.enabled);
        assert!(updates.uses_built_in_source());
        assert_eq!(updates.effective_feed(), RELEASE_FEED);
        assert!(updates.effective_keys().next().is_some());
        assert_eq!(updates.feed_url, None);
        assert!(updates.trusted_keys.is_empty());
        assert_eq!(updates.signer, None);
        assert_eq!(updates.channel, "stable");
        defaults.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        for table in ["[live]", "[appearance]", "[updates]"] {
            assert!(!text.contains(table), "{text}");
        }

        let mut config = defaults;
        config.live.allow_uncalibrated_me_suggestions = true;
        config.appearance.reading_size = ReadingSize::Larger;
        config.appearance.theme = ThemeChoice::Dark;
        config.updates.enabled = false;
        config.updates.signer = Some("SYNTHETIC1".into());
        config.save(dir.path()).unwrap();
        let saved = Config::load(dir.path()).unwrap();
        assert_eq!(saved, config);
        assert!(saved.allow_uncalibrated_me_suggestions());
        assert!(
            saved.live_identity_enabled(),
            "the Me policy is separate from the identity switch"
        );

        for bad in [
            "[appearance]\nreading_size = \"huge\"\n",
            "[appearance]\ntheme = \"sepia\"\n",
            "[live]\nallow_uncalibrated_me_suggestions = \"yes\"\n",
            "[updates]\nenabled = \"true\"\n",
            "[updates]\ntrusted_key = ['00']\n",
        ] {
            std::fs::write(Config::path(dir.path()), bad).unwrap();
            assert_eq!(
                Config::load(dir.path()).unwrap_err().code(),
                "invalid_input",
                "{bad}"
            );
        }

        assert_eq!(ReadingSize::Standard.larger(), Some(ReadingSize::Large));
        assert_eq!(ReadingSize::Standard.smaller(), Some(ReadingSize::Small));
        assert_eq!(ReadingSize::Small.smaller(), None);
        assert_eq!(ReadingSize::Largest.larger(), None);
    }

    /// ACC-31: the five steps keep their saved names and draw at 87.5, 100,
    /// 125, 150 and 200 %, so a config saved before the change loads as the
    /// same step and an update through `Config::update` keeps other tables.
    #[test]
    fn reading_size_steps_reach_200_percent_and_old_files_still_load() {
        assert_eq!(
            ReadingSize::ALL.map(ReadingSize::scale),
            [0.875, 1.0, 1.25, 1.5, 2.0]
        );
        let dir = tempfile::tempdir().unwrap();
        for (name, size) in [
            ("small", ReadingSize::Small),
            ("standard", ReadingSize::Standard),
            ("large", ReadingSize::Large),
            ("larger", ReadingSize::Larger),
            ("largest", ReadingSize::Largest),
        ] {
            std::fs::write(
                Config::path(dir.path()),
                format!(
                    "[appearance]\nreading_size = \"{name}\"\n\n[live]\nallow_uncalibrated_me_suggestions = true\n"
                ),
            )
            .unwrap();
            let loaded = Config::load(dir.path()).unwrap();
            assert_eq!(loaded.appearance.reading_size, size, "{name}");
            let (saved, _) = Config::update(dir.path(), |config| {
                config.appearance.reading_size = ReadingSize::Largest;
                Ok(())
            })
            .unwrap();
            assert_eq!(saved.appearance.reading_size, ReadingSize::Largest);
            assert!(saved.allow_uncalibrated_me_suggestions(), "{name}");
        }
    }

    #[test]
    fn nightly_channel_uses_built_in_nightly_feed_and_compiled_keys() {
        let mut updates = UpdateSettings {
            channel: "nightly".into(),
            ..UpdateSettings::default()
        };
        assert!(updates.uses_built_in_source());
        assert_eq!(updates.effective_feed(), NIGHTLY_RELEASE_FEED);
        assert!(is_built_in_feed(updates.effective_feed()));
        assert!(updates.effective_keys().next().is_some());

        // Mismatched built-in feed and channel is treated as overridden.
        updates.feed_url = Some(RELEASE_FEED.into());
        assert!(!updates.uses_built_in_source());

        // Custom feed never falls back to built-in compiled keys.
        updates.feed_url = Some("https://mirror.example/update.json".into());
        assert!(!updates.uses_built_in_source());
        assert!(updates.effective_keys().next().is_none());
    }

    #[test]
    fn migrate_profile_trims_whitespace_around_retired_ids() {
        assert!(is_retired_model(
            "text_embedding",
            " potion-multilingual-128m "
        ));
        assert!(!is_retired_model("asr", "potion-multilingual-128m"));
        assert!(!is_retired_model("text_embedding", "multilingual-e5-small"));

        let mut profile = Profile {
            text_embedding: " potion-multilingual-128m ".into(),
            ..Profile::default()
        };
        let migrations = migrate_profile(&mut profile, |_| false);
        assert_eq!(profile.text_embedding, "multilingual-e5-small");
        assert_eq!(
            migrations,
            vec![ModelMigration {
                role: "text_embedding".into(),
                from: "potion-multilingual-128m".into(),
                to: "multilingual-e5-small".into(),
            }]
        );
    }

    #[test]
    fn app_language_defaults_round_trips_and_leniently_preserves_unknown_tags() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = Config::load(dir.path()).unwrap();
        assert_eq!(defaults.app.language, AppLanguage::System);
        assert_eq!(defaults.app, AppConfig::default());
        defaults.save(dir.path()).unwrap();
        let saved_text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(!saved_text.contains("[app]"), "{saved_text}");

        for (tag, expected) in [
            ("system", AppLanguage::System),
            ("en-US", AppLanguage::Fixed(Locale::EnUs)),
            ("pt-BR", AppLanguage::Fixed(Locale::PtBr)),
            ("fr-FR", AppLanguage::Fixed(Locale::FrFr)),
        ] {
            defaults.app.language = expected.clone();
            defaults.save(dir.path()).unwrap();
            let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
            if expected == AppLanguage::System {
                assert!(!text.contains("language ="), "{text}");
            } else {
                assert!(text.contains(&format!("language = \"{tag}\"")), "{text}");
            }
            let reloaded = Config::load(dir.path()).unwrap();
            assert_eq!(reloaded.app.language, expected);
            defaults = reloaded;
        }

        // Unrecognized tags load leniently, resolve as System, and stay preserved
        // verbatim when another setting is updated.
        std::fs::write(Config::path(dir.path()), "[app]\nlanguage = \"de-DE\"\n").unwrap();
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded.app.language, AppLanguage::Unknown("de-DE".into()));
        assert_ne!(loaded.app, AppConfig::default());
        assert_eq!(loaded.app.language.as_canonical_str(), "system");
        assert_eq!(loaded.app.language.unknown_stored(), Some("de-DE"));
        assert_eq!(
            loaded
                .app
                .language
                .resolve(&["fr-CA".into(), "en-US".into()]),
            Locale::FrFr
        );

        let (updated, _) = Config::update(dir.path(), |cfg| {
            cfg.appearance.theme = ThemeChoice::Dark;
            Ok(())
        })
        .unwrap();
        assert_eq!(updated.app.language, AppLanguage::Unknown("de-DE".into()));
        let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(text.contains("language = \"de-DE\""), "{text}");
    }

    #[test]
    fn app_language_resolves_os_preference_order() {
        assert_eq!(Locale::from_tag("en-US"), Some(Locale::EnUs));
        assert_eq!(Locale::from_tag("pt-BR"), Some(Locale::PtBr));
        assert_eq!(Locale::from_tag("fr-FR"), Some(Locale::FrFr));
        assert_eq!(Locale::from_tag("en-us"), None);
        assert_eq!(Locale::from_tag("de-DE"), None);

        let sys = AppLanguage::System;
        let tags = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(sys.resolve(&tags(&["fr-CA", "en-US"])), Locale::FrFr);
        assert_eq!(
            sys.resolve(&tags(&["de-DE", "pt-PT", "en-US"])),
            Locale::PtBr
        );
        assert_eq!(sys.resolve(&tags(&["en_GB.UTF-8"])), Locale::EnUs);
        assert_eq!(sys.resolve(&[]), Locale::EnUs);
        assert_eq!(sys.resolve(&tags(&["ja-JP", "C"])), Locale::EnUs);
        assert_eq!(
            AppLanguage::Fixed(Locale::PtBr).resolve(&tags(&["fr-FR"])),
            Locale::PtBr
        );
    }

    #[test]
    fn update_skips_round_trips_at_top_level_and_older_config_ignores_it_on_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let scope = "0123456789abcdef".repeat(4);

        let mut cfg = Config::load(dir.path()).unwrap();
        assert!(cfg.update_skips.is_empty());
        cfg.updates.channel = "nightly".into();
        cfg.update_skips.insert(scope.clone(), 42);
        cfg.save(dir.path()).unwrap();

        let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(text.contains("[update_skips]"), "{text}");
        assert!(text.contains(&format!("{scope} = 42")), "{text}");

        let reloaded = Config::load(dir.path()).unwrap();
        assert_eq!(reloaded.update_skips.get(&scope), Some(&42));
        assert_eq!(reloaded.updates.channel, "nightly");

        // Legacy binary rollback test: a Config-shaped struct without `update_skips`
        // whose `[updates]` keeps `#[serde(default, deny_unknown_fields)]` must load cleanly.
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct LegacyConfig {
            revision: u64,
            updates: UpdateSettings,
        }

        let legacy: LegacyConfig =
            toml::from_str(&text).expect("legacy config ignores [update_skips]");
        assert_eq!(legacy.revision, 1);
        assert_eq!(legacy.updates.channel, "nightly");

        // Clearing update_skips omits the [update_skips] section on save.
        let (cleared, ()) = Config::update(dir.path(), |cfg| {
            cfg.update_skips.clear();
            Ok(())
        })
        .unwrap();
        assert!(cleared.update_skips.is_empty());
        let cleared_text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(!cleared_text.contains("[update_skips]"), "{cleared_text}");
    }

    /// `[panel] compact` was saved up to 0.6.0 and never read by the app.
    #[test]
    fn a_file_with_the_retired_panel_table_loads_and_the_next_save_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = Config::path(dir.path());
        std::fs::write(&path, "revision = 3\n[panel]\ncompact = true\n").unwrap();
        let (config, ()) = Config::update(dir.path(), |config| {
            config.app.open_at_login = Some(false);
            Ok(())
        })
        .unwrap();
        assert_eq!(config.revision(), 4);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("panel"));
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn notifications_default_on_round_trip_off_lead_and_reject_other_leads() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = Config::load(dir.path()).unwrap();
        assert_eq!(fresh.notifications, NotificationsSettings::default());
        assert_eq!(fresh.notifications.calendar_lead_minutes, Some(1));
        assert!(fresh.calendar.invitees_for_suggestions());

        let (saved, _) = Config::update(dir.path(), |cfg| {
            cfg.notifications.set_calendar_lead_minutes(None)?;
            cfg.notifications.sound = false;
            cfg.notifications.show_meeting_title = false;
            cfg.calendar.use_invitees_for_suggestions = Some(false);
            Ok(())
        })
        .unwrap();
        let text = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        assert!(text.contains("calendar_lead_minutes = \"off\""), "{text}");
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded.notifications, saved.notifications);
        assert_eq!(loaded.notifications.calendar_lead_minutes, None);
        assert!(!loaded.calendar.invitees_for_suggestions());

        let mut settings = NotificationsSettings::default();
        for minutes in [0, 1, 5] {
            settings.set_calendar_lead_minutes(Some(minutes)).unwrap();
        }
        assert!(settings.set_calendar_lead_minutes(Some(2)).is_err());
        assert_eq!(settings.calendar_lead_minutes, Some(5));
        // A bad lead set on the field directly is never saved.
        let before = std::fs::read_to_string(Config::path(dir.path())).unwrap();
        let refused = Config::update(dir.path(), |cfg| {
            cfg.notifications.calendar_lead_minutes = Some(3);
            Ok(())
        });
        assert!(
            matches!(refused, Err(Error::InvalidInput(_))),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read_to_string(Config::path(dir.path())).unwrap(),
            before
        );
        for bad in [
            "calendar_lead_minutes = 3",
            "calendar_lead_minutes = \"soon\"",
            "calendar_lead_minutes = -1",
        ] {
            std::fs::write(
                Config::path(dir.path()),
                format!("[notifications]\n{bad}\n"),
            )
            .unwrap();
            assert!(Config::load(dir.path()).is_err(), "{bad}");
        }
        // Unknown keys from a newer build are tolerated.
        std::fs::write(
            Config::path(dir.path()),
            "[notifications]\nfuture_switch = true\ncalendar_lead_minutes = 0\n",
        )
        .unwrap();
        let tolerant = Config::load(dir.path()).unwrap();
        assert_eq!(tolerant.notifications.calendar_lead_minutes, Some(0));
        assert!(tolerant.notifications.sound);
    }

    #[test]
    fn invitee_opt_out_drops_only_calendar_attendance_from_the_roster() {
        use crate::schema::{Meeting, Participant, Source};
        let id = |n: &str| crate::PersonId::parse(n).unwrap();
        let mut meeting = Meeting::new(
            crate::MeetingId::parse("m-0000aa").unwrap(),
            Source::Recording,
            crate::schema::now(),
        );
        for (person, evidence) in [
            ("p-000001", &["calendar"][..]),
            ("p-000002", &["calendar", "roster"][..]),
            ("p-000003", &["user"][..]),
            ("p-000004", &["voice"][..]),
        ] {
            meeting.participants.push(Participant {
                person_id: Some(id(person)),
                evidence: evidence.iter().map(|e| (*e).to_owned()).collect(),
                ..Default::default()
            });
        }
        let with = meeting.roster_person_ids(true);
        let without = meeting.roster_person_ids(false);
        assert_eq!(with.len(), 3);
        assert!(with.contains(&id("p-000001")));
        assert!(!without.contains(&id("p-000001")));
        assert!(without.contains(&id("p-000002")) && without.contains(&id("p-000003")));
        assert!(!with.contains(&id("p-000004")));
        // Stored evidence is untouched, so switching back restores the prior.
        assert_eq!(meeting.participants[0].evidence, ["calendar"]);

        let dir = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(dir.path().join("library")).unwrap();
        assert!(
            lib.invitees_for_suggestions(),
            "an unbound library keeps the default"
        );
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let bound = lib.with_cleanup_profile(&data);
        assert!(bound.invitees_for_suggestions());
        Config::update(&data, |config| {
            config.calendar.use_invitees_for_suggestions = Some(false);
            Ok(())
        })
        .unwrap();
        assert!(!bound.invitees_for_suggestions());
    }

    #[test]
    fn speech_profile_fingerprint_depends_only_on_the_four_speech_roles() {
        let base = Profile::default();
        let fp = base.speech_profile_fingerprint();
        assert_eq!(fp.len(), 64);

        let mut non_speech = base.clone();
        non_speech.text_embedding = "off".into();
        non_speech.llm = vec!["claude".into()];
        assert_eq!(non_speech.speech_profile_fingerprint(), fp);

        for mutate in [
            |p: &mut Profile| p.vad = "webrtc-vad".into(),
            |p: &mut Profile| p.asr = "whisper-small".into(),
            |p: &mut Profile| p.diarization = "other-diar".into(),
            |p: &mut Profile| p.speaker_embedding = "3dspeaker-campplus-en".into(),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(changed.speech_profile_fingerprint(), fp);
        }
    }

    #[test]
    fn preferred_languages_validate_normalize_fallback_and_load_resiliently() {
        // Normalization preserves case rules across primary, script, region, and extensions.
        assert_eq!(normalize_language_tag(" EN ").as_deref(), Some("en"));
        assert_eq!(normalize_language_tag("pt-br").as_deref(), Some("pt-BR"));
        assert_eq!(
            normalize_language_tag("zh-hant-tw").as_deref(),
            Some("zh-Hant-TW")
        );
        assert_eq!(
            normalize_language_tag("pt-br-x-tw").as_deref(),
            Some("pt-BR-x-tw")
        );
        assert_eq!(normalize_language_tag("es-419").as_deref(), Some("es-419"));
        assert_eq!(
            normalize_language_tag("de-1996").as_deref(),
            Some("de-1996")
        );

        assert!(!valid_preferred_language_tag(""));
        assert!(!valid_preferred_language_tag("auto"));
        assert!(!valid_preferred_language_tag("und"));
        assert!(!valid_preferred_language_tag("UND-Latn"));
        for tag in ["en-x", "EN-X", "de-u", "en-u-x-test", "de-u-co-a"] {
            assert!(validate_preferred_languages([tag]).is_err(), "{tag}");
        }
        for tag in ["en-x-foo", "en-x-a", "de-u-co-phonebk-x-b"] {
            assert!(valid_preferred_language_tag(tag), "{tag}");
        }
        // Exercises MAX_LANGUAGE_BYTES (>64 bytes) on a valid BCP 47 shape, plus within-cap acceptance.
        let valid_64 = format!("en{}-abcde", "-abcdefg".repeat(7));
        assert_eq!(valid_64.len(), MAX_LANGUAGE_BYTES);
        assert!(valid_recording_language_tag(&valid_64));
        assert!(valid_language_tag(&valid_64));
        let over_64_exact = format!("en{}", "-abcdefgh".repeat(7));
        assert_eq!(over_64_exact.len(), MAX_LANGUAGE_BYTES + 1);
        assert!(!valid_recording_language_tag(&over_64_exact));
        assert!(valid_language_tag(&over_64_exact));
        let valid_62 = format!("en{}", "-abcd".repeat(12));
        assert_eq!(valid_62.len(), 62);
        assert!(valid_preferred_language_tag(&valid_62));
        let over_64 = format!("en{}", "-abcd".repeat(13));
        assert_eq!(over_64.len(), 67);
        assert!(!valid_preferred_language_tag(&over_64));

        // Validation deduplicates case-insensitively while preserving order and normalizing.
        let mut cfg = Config::default();
        assert!(cfg.preferred_languages().is_empty());
        assert_eq!(cfg.effective_preferred_languages(), vec!["en"]);

        cfg.default_language = Some("pt-br".into());
        assert_eq!(cfg.effective_preferred_languages(), vec!["pt-BR"]);

        cfg.default_language = Some("auto".into());
        assert_eq!(cfg.effective_preferred_languages(), vec!["en"]);

        cfg.set_preferred_languages([" PT-br ", "en", "pt-BR", "FR"])
            .unwrap();
        assert_eq!(cfg.preferred_languages(), &["pt-BR", "en", "fr"]);
        assert_eq!(
            cfg.effective_preferred_languages(),
            vec!["pt-BR", "en", "fr"]
        );

        assert_eq!(
            cfg.set_preferred_languages(Vec::<String>::new())
                .unwrap_err()
                .code(),
            "invalid_input"
        );
        for bad in ["auto", "und", "und-Latn", "not a lang", ""] {
            assert_eq!(
                cfg.set_preferred_languages([bad]).unwrap_err().code(),
                "invalid_input",
                "{bad}"
            );
        }
        let too_many = (0..=MAX_PREFERRED_LANGUAGES).map(|i| {
            let a = (b'a' + (i / 26) as u8) as char;
            let b = (b'a' + (i % 26) as u8) as char;
            format!("{a}{b}")
        });
        assert_eq!(
            cfg.set_preferred_languages(too_many).unwrap_err().code(),
            "invalid_input"
        );
        assert_eq!(
            cfg.set_preferred_languages(vec!["en"; MAX_PREFERRED_LANGUAGES + 1])
                .unwrap_err()
                .code(),
            "invalid_input"
        );

        // Default config omits preferred_languages on serialization.
        let default_toml = toml::to_string(&Config::default()).unwrap();
        assert!(
            !default_toml.contains("preferred_languages"),
            "{default_toml}"
        );

        // Legacy TOML without preferred_languages still loads.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            Config::path(dir.path()),
            "library = \"/tmp/legacy-lib\"\ndefault_language = \"fr\"\n",
        )
        .unwrap();
        let legacy = Config::load(dir.path()).unwrap();
        assert!(legacy.preferred_languages().is_empty());
        assert_eq!(legacy.effective_preferred_languages(), vec!["fr"]);

        // An unrelated save must not erase a tag accepted by an older CLI.
        let path = Config::path(dir.path());
        std::fs::write(&path, "preferred_languages = ['en-x', 'pt-BR']").unwrap();
        let (saved, ()) = Config::update(dir.path(), |c| {
            c.consent_reminder = true;
            Ok(())
        })
        .unwrap();
        assert_eq!(saved.effective_preferred_languages(), ["pt-BR"]);
        assert!(std::fs::read_to_string(&path).unwrap().contains("en-x"));
        Config::update(dir.path(), |c| c.set_preferred_languages(["fr"])).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("en-x"));

        // Resilient load: invalid/duplicate entries are dropped without discarding library/default_language.
        let overflow_plus_bad: Vec<String> = std::iter::once("und".to_owned())
            .chain(std::iter::once("pt-br".to_owned()))
            .chain(std::iter::once("PT-BR".to_owned()))
            .chain(std::iter::once("bad tag".to_owned()))
            .chain((0..MAX_PREFERRED_LANGUAGES + 5).map(|i| {
                let a = (b'a' + (i / 26) as u8) as char;
                let b = (b'a' + (i % 26) as u8) as char;
                format!("{a}{b}")
            }))
            .collect();
        let raw_toml = format!(
            "library = \"/tmp/kept-lib\"\n\
             default_language = \"es\"\n\
             preferred_languages = {}\n",
            toml::Value::Array(
                overflow_plus_bad
                    .into_iter()
                    .map(toml::Value::String)
                    .collect()
            )
        );
        std::fs::write(Config::path(dir.path()), raw_toml).unwrap();
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded.library.as_deref(), Some(Path::new("/tmp/kept-lib")));
        assert_eq!(loaded.default_language.as_deref(), Some("es"));
        assert_eq!(loaded.preferred_languages().len(), MAX_PREFERRED_LANGUAGES);
        assert_eq!(loaded.preferred_languages()[0], "pt-BR");
        assert!(!loaded.preferred_languages().iter().any(|t| t == "und"));

        // Resilient load across wrong-type hand edits (scalar, mixed array, TOML table).
        for (raw, expected) in [
            (
                "library = \"/tmp/kept-lib\"\n\
                 default_language = \"es\"\n\
                 preferred_languages = \"en\"\n",
                &[][..],
            ),
            (
                "library = \"/tmp/kept-lib\"\n\
                 default_language = \"es\"\n\
                 preferred_languages = [\"pt-br\", 42, true, { a = 1 }, \"EN\", \"und\"]\n",
                &["pt-BR", "en"][..],
            ),
            (
                "library = \"/tmp/kept-lib\"\n\
                 default_language = \"es\"\n\
                 [preferred_languages]\n\
                 foo = \"bar\"\n",
                &[][..],
            ),
        ] {
            std::fs::write(Config::path(dir.path()), raw).unwrap();
            let loaded = Config::load(dir.path()).unwrap();
            assert_eq!(
                loaded.library.as_deref(),
                Some(Path::new("/tmp/kept-lib")),
                "{raw}"
            );
            assert_eq!(loaded.default_language.as_deref(), Some("es"), "{raw}");
            assert_eq!(loaded.preferred_languages(), expected, "{raw}");
        }
    }

    #[test]
    fn config_cache_reuses_arc_invalidates_on_same_size_edit_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ConfigCache::new();
        let path = Config::path(dir.path());

        // Missing file caches defaults and returns the exact same Arc on hit.
        let first = cache.load_effective(dir.path()).unwrap();
        let second = cache.load_effective(dir.path()).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.notifications.show_meeting_title);

        // Same-size replacement invalidates immediately even if mtime is unchanged.
        std::fs::write(&path, "[notifications]\nshow_meeting_title = true \n").unwrap();
        let enabled = cache.load_effective(dir.path()).unwrap();
        assert!(enabled.notifications.show_meeting_title);
        std::fs::write(&path, "[notifications]\nshow_meeting_title = false\n").unwrap();
        let disabled = cache.load_effective(dir.path()).unwrap();
        assert!(!disabled.notifications.show_meeting_title);
        assert!(!Arc::ptr_eq(&enabled, &disabled));

        // Parse error clears the cache and fails closed instead of returning stale config.
        std::fs::write(&path, "[invalid").unwrap();
        assert!(cache.load_effective(dir.path()).is_err());
        assert!(cache.load(dir.path()).is_err());

        // Restoring valid bytes succeeds and caches again.
        std::fs::write(&path, "[notifications]\nshow_meeting_title = false\n").unwrap();
        let restored = cache.load(dir.path()).unwrap();
        let restored_hit = cache.load(dir.path()).unwrap();
        assert!(!restored.notifications.show_meeting_title);
        assert!(Arc::ptr_eq(&restored, &restored_hit));

        // Changing models.toml invalidates load_effective.
        let before_models = cache.load_effective(dir.path()).unwrap();
        std::fs::write(dir.path().join("models.toml"), "# comment\n").unwrap();
        let after_models = cache.load_effective(dir.path()).unwrap();
        assert!(!Arc::ptr_eq(&before_models, &after_models));
    }
}

/// Outcome of reading `models.toml` alongside `config.toml` during
/// [`ConfigCache::load_effective_snapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelsSnapshot {
    Present(Arc<[u8]>),
    Missing,
    Unreadable,
}

impl ModelsSnapshot {
    fn from_optional(bytes: Option<Arc<[u8]>>) -> Self {
        match bytes {
            Some(bytes) => Self::Present(bytes),
            None => Self::Missing,
        }
    }
}

#[derive(PartialEq, Eq)]
struct ConfigCacheKey {
    data_dir: PathBuf,
    effective: bool,
    config_bytes: Option<Vec<u8>>,
    models_bytes: Option<Arc<[u8]>>,
}

/// Fail-closed, byte-keyed cache for `config.toml` (and optionally
/// `models.toml` for retired-model migration).
///
/// Every lookup reads the raw bytes and parses strictly from those exact bytes
/// on a miss so privacy- or authorization-sensitive settings never stay stale
/// across permission changes, same-size mtime-preserving edits, or concurrent
/// file replacements, while skipping TOML parsing and `Config::clone` on hits.
pub struct ConfigCache {
    slot: Mutex<Option<(ConfigCacheKey, Arc<Config>)>>,
}

impl Default for ConfigCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigCache {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    pub fn clear(&self) {
        *crate::lock(&self.slot) = None;
    }

    /// Loads `config.toml` without retired-model migration (`Config::load`).
    pub fn load(&self, data_dir: &Path) -> Result<Arc<Config>> {
        self.load_inner(data_dir, false).map(|(config, _)| config)
    }

    /// Loads `config.toml` with retired-model migration (`Config::load_effective`).
    pub fn load_effective(&self, data_dir: &Path) -> Result<Arc<Config>> {
        self.load_inner(data_dir, true).map(|(config, _)| config)
    }

    /// Loads `config.toml` with retired-model migration and returns the exact
    /// `models.toml` read outcome used to parse it.
    pub fn load_effective_snapshot(
        &self,
        data_dir: &Path,
    ) -> Result<(Arc<Config>, ModelsSnapshot)> {
        self.load_inner(data_dir, true)
    }

    fn load_inner(
        &self,
        data_dir: &Path,
        effective: bool,
    ) -> Result<(Arc<Config>, ModelsSnapshot)> {
        let config_path = Config::path(data_dir);
        let config_bytes = match Config::read_optional_bytes(&config_path) {
            Ok(bytes) => bytes,
            Err(e) => {
                self.clear();
                return Err(Error::io_at(&config_path, e));
            }
        };
        let models_bytes = if effective {
            match Config::read_optional_bytes(&data_dir.join("models.toml")) {
                Ok(bytes) => bytes.map(Arc::<[u8]>::from),
                Err(_) => {
                    self.clear();
                    let (config, _) =
                        Config::load_effective_from_bytes(data_dir, config_bytes.as_deref(), None)?;
                    return Ok((Arc::new(config), ModelsSnapshot::Unreadable));
                }
            }
        } else {
            None
        };
        let key = ConfigCacheKey {
            data_dir: data_dir.to_path_buf(),
            effective,
            config_bytes,
            models_bytes,
        };
        if let Some((cached_key, cached_cfg)) = crate::lock(&self.slot).as_ref()
            && cached_key == &key
        {
            return Ok((
                Arc::clone(cached_cfg),
                ModelsSnapshot::from_optional(cached_key.models_bytes.clone()),
            ));
        }
        let parsed = if effective {
            Config::load_effective_from_bytes(
                data_dir,
                key.config_bytes.as_deref(),
                Some(key.models_bytes.as_deref()),
            )
            .map(|(config, _)| config)
        } else {
            Config::parse_bytes(&config_path, key.config_bytes.as_deref())
        };
        match parsed {
            Ok(config) => {
                let config = Arc::new(config);
                let snapshot = ModelsSnapshot::from_optional(key.models_bytes.clone());
                *crate::lock(&self.slot) = Some((key, Arc::clone(&config)));
                Ok((config, snapshot))
            }
            Err(error) => {
                self.clear();
                Err(error)
            }
        }
    }
}
