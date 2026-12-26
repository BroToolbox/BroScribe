//! Preferences for dictation and its local history.

use std::collections::HashSet;

use chrono::Duration;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationConfig {
    pub hold_enabled: bool,
    /// Deliver the recognizer's text unchanged for this shortcut.
    pub hold_literal: bool,
    /// Unset uses Fn on macOS and RightCtrl on Windows and Linux.
    pub hold_key: Option<String>,
    pub toggle_enabled: bool,
    pub toggle_literal: bool,
    /// Unset uses Option+Space on macOS and Ctrl+Shift+Space on Windows and Linux.
    pub toggle_key: Option<String>,
    pub ai_enabled: bool,
    /// Unset uses Option+Shift+Space on macOS and Ctrl+Alt+Space on Windows and Linux.
    pub ai_key: Option<String>,
    pub popup: DictationPopupMode,
    pub position: DictationPopupPosition,
    /// Device UID. Unset uses the system default.
    pub mic: Option<String>,
    pub sound_enabled: bool,
    pub sound_name: DictationSound,
    pub mute_system: bool,
    /// BCP 47 language tag. Unset enables language detection.
    pub language: Option<String>,
    /// Unset uses the active profile's ASR model.
    pub asr_model: Option<String>,
    /// Additional instructions used only when AI rewrite is explicitly requested.
    pub ai_prompt: Option<String>,
    pub translate: DictationTranslateMode,
    pub last_translate_language: Option<String>,
    pub recent_translate_languages: Vec<String>,
    pub remove_hesitations: bool,
    pub after_action: DictationAfterAction,
    pub keep_clipboard: bool,
    pub trailing_space: bool,
    pub press_enter: bool,
    pub history_max: u16,
    pub keep_audio: DictationAudioRetention,
    pub unload_after: DictationUnloadPolicy,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            hold_enabled: true,
            hold_literal: false,
            hold_key: None,
            toggle_enabled: true,
            toggle_literal: false,
            toggle_key: None,
            ai_enabled: false,
            ai_key: None,
            popup: DictationPopupMode::WithText,
            position: DictationPopupPosition::Bottom,
            mic: None,
            sound_enabled: true,
            sound_name: DictationSound::Marimba,
            mute_system: false,
            language: None,
            asr_model: None,
            ai_prompt: None,
            translate: DictationTranslateMode::Off,
            last_translate_language: None,
            recent_translate_languages: Vec::new(),
            remove_hesitations: true,
            after_action: DictationAfterAction::Paste,
            keep_clipboard: true,
            trailing_space: true,
            press_enter: false,
            history_max: 10,
            keep_audio: DictationAudioRetention::Never,
            unload_after: DictationUnloadPolicy::Minutes(5),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationPopupMode {
    None,
    Minimal,
    WithText,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationPopupPosition {
    Bottom,
    Top,
    Notch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationSound {
    Marimba,
    Pop,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum DictationTranslateMode {
    Off,
    LastUsed,
    Language(String),
}

impl From<String> for DictationTranslateMode {
    fn from(value: String) -> Self {
        match value.as_str() {
            "off" => Self::Off,
            "last" => Self::LastUsed,
            _ => Self::Language(value),
        }
    }
}

impl From<DictationTranslateMode> for String {
    fn from(mode: DictationTranslateMode) -> Self {
        match mode {
            DictationTranslateMode::Off => "off".into(),
            DictationTranslateMode::LastUsed => "last".into(),
            DictationTranslateMode::Language(tag) => tag,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationAfterAction {
    Paste,
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationAudioRetention {
    Never,
    Days3,
    Weeks2,
    Months3,
}

impl DictationAudioRetention {
    /// Retention is elapsed time. Three months is 90 days.
    pub fn duration(self) -> Option<Duration> {
        match self {
            Self::Never => None,
            Self::Days3 => Some(Duration::days(3)),
            Self::Weeks2 => Some(Duration::weeks(2)),
            Self::Months3 => Some(Duration::days(90)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum DictationUnloadPolicy {
    Immediate,
    Minutes(u16),
    Never,
}

impl TryFrom<String> for DictationUnloadPolicy {
    type Error = Error;

    fn try_from(value: String) -> Result<Self> {
        match value.as_str() {
            "immediate" => Ok(Self::Immediate),
            "2m" => Ok(Self::Minutes(2)),
            "5m" => Ok(Self::Minutes(5)),
            "15m" => Ok(Self::Minutes(15)),
            "60m" => Ok(Self::Minutes(60)),
            "never" => Ok(Self::Never),
            _ => Err(invalid_unload_policy()),
        }
    }
}

impl From<DictationUnloadPolicy> for String {
    fn from(policy: DictationUnloadPolicy) -> Self {
        match policy {
            DictationUnloadPolicy::Immediate => "immediate".into(),
            DictationUnloadPolicy::Minutes(minutes) => format!("{minutes}m"),
            DictationUnloadPolicy::Never => "never".into(),
        }
    }
}

fn invalid_unload_policy() -> Error {
    Error::InvalidInput(
        "Dictation unload_after must be immediate, 2m, 5m, 15m, 60m, or never".into(),
    )
}

fn validate_history_max(history_max: u16) -> Result<()> {
    if !matches!(history_max, 5 | 10 | 25 | 50 | 100) {
        return Err(Error::InvalidInput(
            "Dictation history_max must be 5, 10, 25, 50, or 100".into(),
        ));
    }
    Ok(())
}

impl DictationConfig {
    pub fn translation_target(&self) -> Option<&str> {
        match &self.translate {
            DictationTranslateMode::Off => None,
            DictationTranslateMode::LastUsed => self.last_translate_language.as_deref(),
            DictationTranslateMode::Language(tag) => Some(tag),
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_history_max(self.history_max)?;
        if let Some(model) = &self.asr_model {
            crate::config::validate_model_id(model)?;
        }
        const MAX_PROMPT_BYTES: usize = 8 * 1024;
        if self.ai_prompt.as_ref().is_some_and(|prompt| {
            prompt.len() > MAX_PROMPT_BYTES
                || prompt
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        }) {
            return Err(Error::InvalidInput(format!(
                "Dictation ai_prompt must be at most {MAX_PROMPT_BYTES} bytes and may contain only newline and tab as control characters"
            )));
        }
        if let DictationUnloadPolicy::Minutes(minutes) = self.unload_after
            && !matches!(minutes, 2 | 5 | 15 | 60)
        {
            return Err(invalid_unload_policy());
        }
        for (name, _, key) in self.shortcuts() {
            if let Some(key) = key
                && normalize_chord(key).is_none()
            {
                return Err(Error::InvalidInput(format!(
                    "Dictation {name}_key must be a valid key combination without duplicate keys or control characters"
                )));
            }
        }
        if let Some((first, second, chord)) = self.shortcut_conflicts().into_iter().next() {
            return Err(Error::InvalidInput(format!(
                "Dictation {first} and {second} shortcuts both use {chord}"
            )));
        }

        let validate_tag = |name, tag: &str| {
            normalize_language_tag(tag).ok_or_else(|| {
                Error::InvalidInput(format!(
                    "Dictation {name} must contain a BCP 47 language tag"
                ))
            })
        };
        let validate_translate_tag = |name, tag: &str| {
            normalize_translate_language(tag).ok_or_else(|| {
                Error::InvalidInput(format!(
                    "Dictation {name} must contain a non-reserved BCP 47 language tag"
                ))
            })
        };
        if let Some(tag) = &self.language {
            validate_tag("language", tag)?;
        }
        if let Some(tag) = &self.last_translate_language {
            validate_translate_tag("last_translate_language", tag)?;
        }
        if let DictationTranslateMode::Language(tag) = &self.translate {
            validate_translate_tag("translate", tag)?;
        }

        let mut recent = HashSet::new();
        for tag in &self.recent_translate_languages {
            let normalized = validate_translate_tag("recent_translate_languages", tag)?;
            if !recent.insert(normalized) || recent.len() > 3 {
                return Err(Error::InvalidInput(
                    "Dictation recent_translate_languages must contain at most three distinct languages".into(),
                ));
            }
        }
        Ok(())
    }

    fn shortcuts(&self) -> [(&'static str, bool, Option<&str>); 3] {
        [
            ("hold", self.hold_enabled, self.hold_key.as_deref()),
            ("toggle", self.toggle_enabled, self.toggle_key.as_deref()),
            ("ai", self.ai_enabled, self.ai_key.as_deref()),
        ]
    }

    /// Check effective chords on each supported platform so the config travels safely.
    pub fn shortcut_conflicts(&self) -> Vec<(&'static str, &'static str, String)> {
        let shortcuts = self.shortcuts();
        let mut conflicts = Vec::new();
        for defaults in [
            ["Fn", "Option+Space", "Option+Shift+Space"],
            ["RightCtrl", "Ctrl+Shift+Space", "Ctrl+Alt+Space"],
        ] {
            let chords = std::array::from_fn::<_, 3, _>(|i| {
                let (_, enabled, key) = shortcuts[i];
                enabled
                    .then_some(key.unwrap_or(defaults[i]))
                    .and_then(normalize_chord)
            });
            for (i, chord) in chords.iter().enumerate() {
                let Some(chord) = chord else { continue };
                for (j, other) in chords.iter().enumerate().skip(i + 1) {
                    if other.as_ref() == Some(chord) {
                        let conflict = (shortcuts[i].0, shortcuts[j].0, chord.clone());
                        if !conflicts.contains(&conflict) {
                            conflicts.push(conflict);
                        }
                    }
                }
            }
        }
        conflicts
    }

    /// Record a valid language as the most recently used translation target.
    pub fn record_recent_translate(&mut self, lang: &str) {
        let Some(lang) = normalize_translate_language(lang.trim()) else {
            return;
        };
        self.last_translate_language = Some(lang.clone());
        let mut recent = vec![lang];
        for tag in &self.recent_translate_languages {
            if recent.len() == 3 {
                break;
            }
            if let Some(tag) = normalize_translate_language(tag)
                && !recent.contains(&tag)
            {
                recent.push(tag);
            }
        }
        self.recent_translate_languages = recent;
    }
}

fn normalize_chord(chord: &str) -> Option<String> {
    if chord
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let mut parts = Vec::new();
    let mut seen = HashSet::new();
    for raw in chord.split('+') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let collapsed: String = trimmed
            .split_ascii_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let part = match collapsed.as_str() {
            "rightctrl" | "rightcontrol" | "right-ctrl" | "right-control" => "rightctrl".to_owned(),
            "leftctrl" | "leftcontrol" => "leftctrl".to_owned(),
            "rightalt" => "rightalt".to_owned(),
            "leftalt" => "leftalt".to_owned(),
            "rightshift" => "rightshift".to_owned(),
            "leftshift" => "leftshift".to_owned(),
            "option" | "opt" => "alt".to_owned(),
            "control" => "ctrl".to_owned(),
            "command" | "super" | "win" | "meta" => "cmd".to_owned(),
            "globe" => "fn".to_owned(),
            "escape" => "esc".to_owned(),
            "return" => "enter".to_owned(),
            "arrowleft" => "left".to_owned(),
            "arrowright" => "right".to_owned(),
            "arrowup" => "up".to_owned(),
            "arrowdown" => "down".to_owned(),
            key if key.starts_with('f') => match key[1..].parse::<u8>() {
                Ok(n @ 1..=24) => format!("f{n}"),
                _ => trimmed.to_lowercase(),
            },
            _ => trimmed.to_lowercase(),
        };
        if !seen.insert(part.clone()) {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return None;
    }
    parts.sort_unstable();
    Some(parts.join("+"))
}

/// Normalize a BCP 47 translation target, excluding reserved dictation modes.
pub fn normalize_translate_language(tag: &str) -> Option<String> {
    normalize_language_tag(tag).filter(|tag| !matches!(tag.as_str(), "off" | "last"))
}

/// Validate RFC 5646 syntax and normalize case without looking up registry assignments.
fn normalize_language_tag(tag: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();

    let alpha = |part: &str| part.bytes().all(|b| b.is_ascii_alphabetic());
    let valid = |part: &str| {
        (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
    };
    if !lower.split('-').all(valid) {
        return None;
    }
    let mut parts = lower.split('-').peekable();
    let first = parts.next()?;
    if first == "x" {
        return parts.peek().is_some().then_some(lower);
    }
    if first.len() < 2 || !alpha(first) {
        return None;
    }
    let mut normalized = first.to_owned();
    if first.len() <= 3 {
        for _ in 0..3 {
            let Some(extlang) = parts.next_if(|p| p.len() == 3 && alpha(p)) else {
                break;
            };
            normalized.push('-');
            normalized.push_str(extlang);
        }
    }
    if let Some(script) = parts.next_if(|p| p.len() == 4 && alpha(p)) {
        normalized.push('-');
        normalized.push_str(&script[..1].to_ascii_uppercase());
        normalized.push_str(&script[1..]);
    }
    if let Some(region) = parts.next_if(|p| {
        (p.len() == 2 && alpha(p)) || (p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit()))
    }) {
        normalized.push('-');
        normalized.push_str(&region.to_ascii_uppercase());
    }
    let mut variants = HashSet::new();
    while let Some(variant) =
        parts.next_if(|p| p.len() >= 5 || (p.len() == 4 && p.as_bytes()[0].is_ascii_digit()))
    {
        if !variants.insert(variant) {
            return None;
        }
        normalized.push('-');
        normalized.push_str(variant);
    }
    let mut extensions = HashSet::new();
    while let Some(singleton) = parts.next() {
        if singleton == "x" {
            return parts
                .peek()
                .is_some()
                .then(|| format!("{normalized}-x-{}", parts.collect::<Vec<_>>().join("-")));
        }
        if singleton.len() != 1 || !extensions.insert(singleton) {
            return None;
        }
        normalized.push('-');
        normalized.push_str(singleton);
        let extension = parts.next_if(|p| p.len() >= 2)?;
        normalized.push('-');
        normalized.push_str(extension);
        while let Some(extension) = parts.next_if(|p| p.len() >= 2) {
            normalized.push('-');
            normalized.push_str(extension);
        }
    }
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn validates_dictation_model_ids_and_custom_instructions() {
        let mut config = DictationConfig::default();
        for invalid in ["", "  ", " asr", "asr\n", "../x", "a/b", "Upper", "a b"] {
            config.asr_model = Some(invalid.into());
            assert!(config.validate().is_err());
        }
        config.asr_model = Some("asr-example".into());
        config.ai_prompt = Some("First instruction.\n\tSecond instruction.".into());
        assert!(config.validate().is_ok());
        for invalid in ["embedded\u{0000} control".into(), "a".repeat(8193)] {
            config.ai_prompt = Some(invalid);
            assert!(config.validate().is_err());
        }
    }

    #[test]
    fn dictation_config_round_trips_and_legacy_omits_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(config.dictation, DictationConfig::default());
        config.save(dir.path()).unwrap();
        assert!(
            !std::fs::read_to_string(Config::path(dir.path()))
                .unwrap()
                .contains("[dictation]")
        );

        std::fs::write(
            Config::path(dir.path()),
            "[dictation]\npopup = 'minimal'\ntranslate = 'pt-BR'\nunload_after = '15m'\n",
        )
        .unwrap();
        let mut config = Config::load(dir.path()).unwrap();
        assert_eq!(
            config.dictation.translate,
            DictationTranslateMode::Language("pt-BR".into())
        );
        assert_eq!(
            config.dictation.unload_after,
            DictationUnloadPolicy::Minutes(15)
        );
        assert!(config.dictation.hold_enabled);
        config.save(dir.path()).unwrap();
        assert_eq!(Config::load(dir.path()).unwrap(), config);

        config.dictation.history_max = 7;
        assert!(config.save(dir.path()).is_err());
        assert_eq!(Config::load(dir.path()).unwrap().dictation.history_max, 10);

        let custom_toml = dir.path().join("legacy-nondefault.toml");
        std::fs::write(&custom_toml, "hotwords = [\"BroScribe\"]\n").unwrap();
        let legacy: Config =
            toml::from_str(&std::fs::read_to_string(&custom_toml).unwrap()).unwrap();
        assert_eq!(legacy.hotwords, ["BroScribe"]);
        assert_eq!(legacy.dictation, DictationConfig::default());
    }

    #[test]
    fn shortcut_aliases_cannot_hide_a_duplicate_binding() {
        for (alias, canonical) in [
            ("Opt+Space", "Option+Space"),
            ("right-ctrl", "RightCtrl"),
            ("right-control", "Right Ctrl"),
            ("Globe", "Fn"),
            ("Win+Return", "Command+Enter"),
            ("Super+ArrowLeft", "Meta+Left"),
            ("Ctrl+F01", "Control+F1"),
        ] {
            let config = DictationConfig {
                hold_key: Some(alias.into()),
                toggle_key: Some(canonical.into()),
                ..DictationConfig::default()
            };
            assert!(!config.shortcut_conflicts().is_empty(), "{alias}");
            assert!(config.validate().is_err(), "{alias}");
        }
    }

    #[test]
    fn enabled_shortcut_conflicts_include_platform_defaults() {
        let mut config = DictationConfig {
            hold_key: Some(" SPACE + Control + Shift ".into()),
            ..DictationConfig::default()
        };
        assert_eq!(
            config.shortcut_conflicts(),
            [("hold", "toggle", "ctrl+shift+space".into())]
        );
        assert!(config.validate().is_err());
        config.toggle_enabled = false;
        assert!(config.validate().is_ok());
        config.ai_key = Some("Alt+Space\n".into());
        assert!(config.validate().is_err());

        config.ai_key = None;
        for bad in [
            "+",
            "Ctrl+",
            "Ctrl++Space",
            "Ctrl+Ctrl+Space",
            "Control+Ctrl+Space",
        ] {
            config.hold_key = Some(bad.into());
            assert!(config.validate().is_err(), "{bad}");
        }

        let mut alias_conflict = DictationConfig {
            hold_key: None,
            toggle_key: Some("Right Ctrl".into()),
            ..DictationConfig::default()
        };
        assert!(alias_conflict.shortcut_conflicts().contains(&(
            "hold",
            "toggle",
            "rightctrl".into()
        )));
        assert!(alias_conflict.validate().is_err());
        alias_conflict.hold_enabled = false;
        assert!(alias_conflict.validate().is_ok());
    }

    #[test]
    fn translate_mru_validates_normalizes_and_keeps_three_distinct_tags() {
        let mut config = DictationConfig::default();
        for tag in [
            "fr",
            "EN",
            " zh-hant-tw ",
            "pt-br",
            "eN",
            "pt_BR",
            "en-u",
            "zh-BR-Hant",
            "off",
            "LAST",
        ] {
            config.record_recent_translate(tag);
        }
        assert_eq!(config.last_translate_language.as_deref(), Some("en"));
        assert_eq!(
            config.recent_translate_languages,
            ["en", "pt-BR", "zh-Hant-TW"]
        );
        assert!(config.validate().is_ok());
        assert_eq!(
            normalize_language_tag("EN-us-U-co-phonebk-X-Private").as_deref(),
            Some("en-US-u-co-phonebk-x-private")
        );
        assert!(normalize_language_tag("sl-rozaj-ROZAJ").is_none());
        config.recent_translate_languages.push("EN".into());
        assert!(config.validate().is_err());
        config.recent_translate_languages.pop();
        config.translate = DictationTranslateMode::Language("en--US".into());
        assert!(config.validate().is_err());
        config.translate = DictationTranslateMode::Off;
        config.last_translate_language = Some("off".into());
        assert!(config.validate().is_err());
        config.last_translate_language = None;
        config.recent_translate_languages.push("last".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn recognition_hints_trim_and_deduplicate_new_words() {
        let mut config = Config::default();
        let words = ["  Synthetic Phrase  ", "Synthetic Phrase", "   "].map(String::from);
        config.hotwords = Config::normalize_hotwords(&words).unwrap();
        assert_eq!(config.hotwords, ["Synthetic Phrase"]);
        assert!(Config::normalize_hotwords(&["Synthetic\nPhrase".into()]).is_err());
        assert!(config.remove_hotword("Synthetic Phrase"));
    }
}
