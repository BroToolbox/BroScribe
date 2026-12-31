//! Model registry: the embedded `registry.toml` plus optional user overrides in
//! `<data_dir>/models.toml` (same `[[model]]` format; same `id` replaces).
//! Profiles (`[[profile]]`) are defined only in the built-in registry.

use std::collections::BTreeMap;
use std::path::Path;

use broscribe_core::config::Profile;
pub use broscribe_core::config::{ModelMigration, RetiredModel, validate_model_id};
use broscribe_core::{Error, Result};
use serde::{Deserialize, Serialize};

pub(crate) const BUILTIN: &str = include_str!("registry.toml");
pub const USER_REGISTRY_FILE: &str = "models.toml";
/// Runtime name for models shipped directly inside BroScribe (no downloads).
pub const BUILTIN_RUNTIME: &str = "builtin";
/// Runtime name for pure-Rust `ocrs` ONNX OCR models.
pub const OCRS_RUNTIME: &str = "ocrs";

/// Model roles (design §8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Vad,
    Live,
    Asr,
    Diarization,
    Joint,
    SpeakerEmbedding,
    Aec,
    Llm,
    TextEmbedding,
    Ocr,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub roles: Vec<Role>,
    pub runtime: String,
    #[serde(default)]
    pub files: Vec<ModelFile>,
    #[serde(default)]
    pub platforms: Vec<String>,
    /// BCP 47 tags; `*` for any.
    #[serde(default)]
    pub languages: Vec<String>,
    pub license: String,
    #[serde(default)]
    pub license_verified: bool,
    #[serde(default)]
    pub accepts_hotwords: bool,
    /// Runtime parameters, e.g. clustering threshold and thread count.
    #[serde(default)]
    pub params: toml::Table,
    /// For an ASR model without the `live` role: the model the live preview
    /// runs while this one is the profile's ASR model (a declared dependency,
    /// installed with the profile). Unset on a live-capable model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_model: Option<String>,
    /// Human-readable runtime label shown in UI/JSON (e.g. `whisper.cpp · GGML q5_0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_label: Option<String>,
    /// Overall accuracy bar rating (1..=5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<u8>,
    /// Overall speed bar rating (1..=5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<u8>,
    /// Per-language FLEURS score (`1..=5` measured, `0` unsupported; absent = unmeasured).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub language_scores: BTreeMap<String, u8>,
    /// Optional provenance disclosure when language scores come from a close proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_proxy_note: Option<String>,
}

impl ModelEntry {
    pub fn has_role(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }

    pub fn is_built_in(&self) -> bool {
        self.runtime == BUILTIN_RUNTIME
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes).sum()
    }

    /// Whether `lang` (BCP 47 tag, region-stripped) is supported by this entry.
    pub fn supports_language(&self, lang: &str) -> bool {
        broscribe_core::model_languages::supports_language(&self.languages, lang)
    }

    /// Whether this build can run the speech recognizer on the Metal GPU.
    pub fn may_use_metal(&self) -> bool {
        cfg!(feature = "metal") && self.runtime == crate::whisper::RUNTIME
    }

    /// Whether this speech model decodes in the language it is given. The
    /// others detect it themselves and ignore the choice.
    pub fn takes_language(&self) -> bool {
        self.runtime == crate::whisper::RUNTIME || self.params.contains_key("language")
    }

    /// The languages this speech model knows. A Whisper entry is also held to
    /// its decoder's table, and has Cantonese only when it names it: the table
    /// lists it for every model, but only the large-v3 ones have it.
    pub fn recognised_languages(&self) -> Vec<String> {
        if self.runtime != crate::whisper::RUNTIME {
            return self.languages.clone();
        }
        crate::whisper::languages()
            .filter(|code| self.supports_language(code))
            .filter(|code| *code != "yue" || self.languages.iter().any(|named| named == code))
            .map(str::to_owned)
            .collect()
    }

    /// Whether this speech model knows `lang` (region-stripped, with aliases).
    pub fn recognises_language(&self, lang: &str) -> bool {
        broscribe_core::model_languages::supports_language(&self.recognised_languages(), lang)
    }

    /// Gate for `models pull` and `models use`: a model whose licence is not
    /// verified is refused unless the user passed `--allow-unverified-license`.
    pub fn check_license(&self, allow_unverified_license: bool) -> Result<()> {
        if self.license_verified || allow_unverified_license {
            return Ok(());
        }
        Err(Error::InvalidInput(format!(
            "the licence of {} is not verified ({}); pass --allow-unverified-license to use it anyway",
            self.id, self.license
        )))
    }

    /// A numeric parameter (integers are accepted as floats).
    pub fn param_f64(&self, key: &str) -> Result<Option<f64>> {
        match self.params.get(key) {
            None => Ok(None),
            Some(toml::Value::Float(v)) => Ok(Some(*v)),
            Some(toml::Value::Integer(v)) => Ok(Some(*v as f64)),
            Some(_) => Err(self.bad_param(key, "a number")),
        }
    }

    pub fn param_i64(&self, key: &str) -> Result<Option<i64>> {
        match self.params.get(key) {
            None => Ok(None),
            Some(toml::Value::Integer(v)) => Ok(Some(*v)),
            Some(_) => Err(self.bad_param(key, "an integer")),
        }
    }

    pub fn param_str(&self, key: &str) -> Result<Option<&str>> {
        match self.params.get(key) {
            None => Ok(None),
            Some(toml::Value::String(v)) => Ok(Some(v)),
            Some(_) => Err(self.bad_param(key, "a string")),
        }
    }

    fn bad_param(&self, key: &str, expected: &str) -> Error {
        Error::InvalidInput(format!(
            "model {}: parameter `{key}` must be {expected}",
            self.id
        ))
    }

    /// The folder, relative to the model's install folder, holding its files:
    /// the archive root for an extracted archive, else the folder itself.
    pub fn content_root(&self) -> Option<&str> {
        self.files
            .iter()
            .find(|f| f.archive)
            .and_then(|f| f.path_in_archive_root.as_deref())
    }
}

/// A pinned download.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFile {
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
    /// Source hashes of compatible, already extracted archives. Downloads
    /// always have to match the current SHA-256 and size.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_archive_sha256: Vec<String>,
    /// A `.tar.bz2` extracted into the model folder.
    #[serde(default)]
    pub archive: bool,
    /// Top-level folder inside the archive.
    #[serde(default)]
    pub path_in_archive_root: Option<String>,
}

impl ModelFile {
    pub(crate) fn matches_installed_source(&self, sha256: &str) -> bool {
        self.sha256.eq_ignore_ascii_case(sha256)
            || (self.archive
                && self
                    .previous_archive_sha256
                    .iter()
                    .any(|sha| sha.eq_ignore_ascii_case(sha256)))
    }

    /// Last URL path segment.
    pub fn file_name(&self) -> &str {
        let path = self.url.split(['?', '#']).next().unwrap_or_default();
        path.rsplit('/').next().unwrap_or_default()
    }
}

/// A named choice of speech models (design §4.1 step 3, §8.3). Choosing one
/// sets these four roles; the text-embedding model and LLM providers stay as
/// the user set them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileEntry {
    pub id: String,
    /// One line shown where the profile is chosen: the speech model's name.
    pub description: String,
    pub vad: String,
    pub asr: String,
    pub diarization: String,
    pub speaker_embedding: String,
}

impl ProfileEntry {
    /// `active` with this profile's models.
    pub fn apply(&self, active: &Profile) -> Profile {
        Profile {
            vad: self.vad.clone(),
            asr: self.asr.clone(),
            diarization: self.diarization.clone(),
            speaker_embedding: self.speaker_embedding.clone(),
            ..active.clone()
        }
    }

    /// Whether `active` uses exactly this profile's models.
    pub fn is_active(&self, active: &Profile) -> bool {
        self.apply(active) == *active
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Registry {
    #[serde(rename = "model", default)]
    pub models: Vec<ModelEntry>,
    #[serde(rename = "profile", default)]
    pub profiles: Vec<ProfileEntry>,
    /// Rejected in user `models.toml`; built-in retired models live in
    /// `broscribe_core::config::retired_models()`.
    #[serde(
        rename = "retired_model",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    retired_models: Vec<RetiredModel>,
}

impl Registry {
    /// The models shipped with BroScribe.
    pub fn builtin() -> Result<Self> {
        static BUILTIN_CACHE: std::sync::OnceLock<Result<Registry>> = std::sync::OnceLock::new();
        match BUILTIN_CACHE.get_or_init(|| {
            let reg = Self::parse(BUILTIN, "built-in registry")?;
            reg.validate_retired("built-in registry")?;
            Ok(reg)
        }) {
            Ok(reg) => Ok(reg.clone()),
            Err(_) => {
                let reg = Self::parse(BUILTIN, "built-in registry")?;
                reg.validate_retired("built-in registry")?;
                Ok(reg)
            }
        }
    }

    /// Built-in models with `<data_dir>/models.toml` applied when it exists.
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(USER_REGISTRY_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io_at(&path, e)),
        };
        Self::load_from_bytes(&path, bytes.as_deref())
    }

    /// Loads the built-in registry merged with already-read `models.toml` bytes
    /// (`None` when absent), avoiding a second disk read for byte-keyed caches.
    pub fn load_from_bytes(path: &Path, user_bytes: Option<&[u8]>) -> Result<Self> {
        let mut reg = Self::builtin()?;
        if let Some(bytes) = user_bytes {
            let text = std::str::from_utf8(bytes).map_err(|e| {
                Error::io_at(
                    path,
                    std::io::Error::new(std::io::ErrorKind::InvalidData, e),
                )
            })?;
            let user = Self::parse(text, &path.display().to_string())?;
            if !user.profiles.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "{}: profiles are defined only in the built-in registry",
                    path.display()
                )));
            }
            if !user.retired_models.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "{}: retired models are defined only in the built-in registry",
                    path.display()
                )));
            }
            reg.merge(user);
        }
        Ok(reg)
    }

    fn parse(text: &str, what: &str) -> Result<Self> {
        let reg: Self =
            toml::from_str(text).map_err(|e| Error::InvalidInput(format!("{what}: {e}")))?;
        for (i, m) in reg.models.iter().enumerate() {
            if validate_model_id(&m.id).is_err() {
                return Err(Error::InvalidInput(format!(
                    "{what}: invalid model id {:?}: use lowercase letters, digits, `.`, `_` and `-`",
                    m.id
                )));
            }
            if reg.models[..i].iter().any(|o| o.id == m.id) {
                return Err(Error::InvalidInput(format!(
                    "{what}: model {} listed twice",
                    m.id
                )));
            }
            let mut total_bytes = 0_u64;
            for f in &m.files {
                let valid_hash =
                    |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
                if !valid_hash(&f.sha256) {
                    return Err(Error::InvalidInput(format!(
                        "{what}: model {} has an invalid sha256",
                        m.id
                    )));
                }
                if f.previous_archive_sha256
                    .iter()
                    .any(|sha| !f.archive || !valid_hash(sha))
                {
                    return Err(Error::InvalidInput(format!(
                        "{what}: model {} has an invalid previous archive pin",
                        m.id
                    )));
                }
                total_bytes = total_bytes.checked_add(f.bytes).ok_or_else(|| {
                    Error::InvalidInput(format!(
                        "{what}: model {} download size overflows u64",
                        m.id
                    ))
                })?;
            }
            if let Some(live) = &m.live_model
                && validate_model_id(live).is_err()
            {
                return Err(Error::InvalidInput(format!(
                    "{what}: model {} declares an invalid live_model {live:?}",
                    m.id
                )));
            }
            if m.is_built_in() {
                if !m.files.is_empty() {
                    return Err(Error::InvalidInput(format!(
                        "{what}: built-in model {} must declare no download files",
                        m.id
                    )));
                }
                if m.roles.is_empty()
                    || m.roles
                        .iter()
                        .any(|role| !role_runtimes(*role).contains(&BUILTIN_RUNTIME))
                {
                    return Err(Error::InvalidInput(format!(
                        "{what}: built-in model {} declares unsupported role(s) {:?}",
                        m.id, m.roles
                    )));
                }
            }
            if m.runtime == crate::sherpa::RUNTIME
                && m.has_role(Role::Live)
                && m.param_str("architecture")? == Some("moonshine")
            {
                return Err(Error::InvalidInput(format!(
                    "{what}: model {} cannot declare the live role with architecture \"moonshine\"",
                    m.id
                )));
            }
            for (field, val) in [("accuracy", m.accuracy), ("speed", m.speed)] {
                if let Some(score) = val
                    && !(1..=5).contains(&score)
                {
                    return Err(Error::InvalidInput(format!(
                        "{what}: model {} {field} score {score} must be in 1..=5",
                        m.id
                    )));
                }
            }
            for (lang, &score) in &m.language_scores {
                if lang.len() < 2
                    || !lang.bytes().all(|b| b.is_ascii_lowercase())
                    || *lang != normalize_lang_tag(lang)
                    || score > 5
                    || !m.supports_language(lang)
                {
                    return Err(Error::InvalidInput(format!(
                        "{what}: model {} has invalid language_scores entry {lang:?} = {score}",
                        m.id
                    )));
                }
            }
        }
        Ok(reg)
    }

    fn validate_retired(&self, what: &str) -> Result<()> {
        let retired = broscribe_core::config::retired_models();
        for (i, r) in retired.iter().enumerate() {
            validate_model_id(&r.id).map_err(|_| {
                Error::InvalidInput(format!("{what}: invalid retired model id {:?}", r.id))
            })?;
            if retired[..i].iter().any(|o| o.id == r.id) {
                return Err(Error::InvalidInput(format!(
                    "{what}: retired model {} listed twice",
                    r.id
                )));
            }
            if self.get(&r.id).is_some() {
                return Err(Error::InvalidInput(format!(
                    "{what}: retired model {} is still present in [[model]]",
                    r.id
                )));
            }
            let Some(role) = parse_profile_role(&r.role) else {
                return Err(Error::InvalidInput(format!(
                    "{what}: retired model {} targets unsupported profile role {:?}",
                    r.id, r.role
                )));
            };
            self.require_as(&r.replacement, role)?;
        }
        Ok(())
    }

    /// Adds `other`'s models, replacing those with the same ID.
    pub fn merge(&mut self, other: Registry) {
        for m in other.models {
            match self.models.iter_mut().find(|o| o.id == m.id) {
                Some(slot) => *slot = m,
                None => self.models.push(m),
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&ModelEntry> {
        self.models.iter().find(|m| m.id == id)
    }

    /// The profile `id`, or `Error::InvalidInput` naming the available ones.
    pub fn profile(&self, id: &str) -> Result<&ProfileEntry> {
        self.profiles.iter().find(|p| p.id == id).ok_or_else(|| {
            let ids: Vec<&str> = self.profiles.iter().map(|p| p.id.as_str()).collect();
            Error::InvalidInput(format!(
                "unknown profile {id:?} (available: {})",
                ids.join(", ")
            ))
        })
    }

    /// The model, or `Error::ModelMissing` if the registry does not list it.
    pub fn require(&self, id: &str) -> Result<&ModelEntry> {
        self.get(id)
            .ok_or_else(|| Error::ModelMissing(format!("{id} is not in the model registry")))
    }

    /// `id` as the model of `role`: listed, holding the role, and on a
    /// runtime that can load it in that role.
    pub fn require_as(&self, id: &str, role: Role) -> Result<&ModelEntry> {
        let entry = self.require(id)?;
        if !entry.has_role(role) {
            return Err(Error::InvalidInput(format!(
                "model {id} does not have the {role:?} role"
            )));
        }
        if !role_runtimes(role).contains(&entry.runtime.as_str()) {
            return Err(Error::InvalidInput(format!(
                "model {id} runs on `{}`, which cannot run the {role:?} role",
                entry.runtime
            )));
        }
        Ok(entry)
    }

    /// The live-preview model of `profile`: its ASR model when that one has
    /// the `live` role, else the live model the ASR model declares
    /// (`live_model`). Never another live model picked silently.
    pub fn live_model(&self, profile: &Profile) -> Result<&ModelEntry> {
        let asr = self.require_as(&profile.asr, Role::Asr)?;
        if asr.has_role(Role::Live) {
            return self.require_as(&asr.id, Role::Live);
        }
        let live = asr.live_model.as_deref().ok_or_else(|| {
            Error::InvalidInput(format!(
                "ASR model {} has no live role and declares no live_model for the live preview",
                asr.id
            ))
        })?;
        self.require_as(live, Role::Live)
    }

    /// Migrates any retired model IDs referenced by `profile` in memory when
    /// those IDs are absent from the effective registry (preserving user
    /// `<data_dir>/models.toml` overrides).
    pub fn migrate_profile(&self, profile: &mut Profile) -> Vec<ModelMigration> {
        broscribe_core::config::migrate_profile(profile, |id| self.get(id).is_some())
    }

    /// Every model `profile` needs, each validated for its role: VAD, ASR,
    /// the live-preview model, diarization and speaker embedding, each listed
    /// once (the live model is the ASR model on live-capable profiles). Text
    /// embedding and LLM providers are not speech-profile models.
    pub fn profile_models(&self, profile: &Profile) -> Result<Vec<&ModelEntry>> {
        let all = [
            self.require_as(&profile.vad, Role::Vad)?,
            self.require_as(&profile.asr, Role::Asr)?,
            self.live_model(profile)?,
            self.require_as(&profile.diarization, Role::Diarization)?,
            self.require_as(&profile.speaker_embedding, Role::SpeakerEmbedding)?,
        ];
        let mut out: Vec<&ModelEntry> = Vec::with_capacity(all.len());
        for entry in all {
            if !out.iter().any(|o| o.id == entry.id) {
                out.push(entry);
            }
        }
        Ok(out)
    }
}

fn parse_profile_role(role: &str) -> Option<Role> {
    match role {
        "vad" => Some(Role::Vad),
        "asr" => Some(Role::Asr),
        "diarization" => Some(Role::Diarization),
        "speaker_embedding" => Some(Role::SpeakerEmbedding),
        "text_embedding" => Some(Role::TextEmbedding),
        _ => None,
    }
}

impl broscribe_core::model_languages::LanguageProfile for ModelEntry {
    fn model_id(&self) -> &str {
        &self.id
    }

    fn download_bytes(&self) -> u64 {
        self.total_bytes()
    }

    fn languages(&self) -> &[String] {
        &self.languages
    }

    fn language_scores(&self) -> &BTreeMap<String, u8> {
        &self.language_scores
    }
}

pub use broscribe_core::model_languages::{LanguageSupport, normalize_lang_tag};

/// Published FLEURS language score (`1..=5`), `Unsupported` (`0` or excluded
/// language), or `Unmeasured` (when absent from published tables). Never invents
/// wildcard fallback scores.
pub fn language_score(entry: &ModelEntry, lang: &str) -> LanguageSupport {
    broscribe_core::model_languages::language_score(entry, lang)
}

/// Average fit score (`0.0..=5.0`) over deduplicated user languages that are
/// measured or known-unsupported, skipping `Unmeasured`. Returns `None` when
/// zero languages have a measured/unsupported result.
pub fn fit_score(entry: &ModelEntry, langs: &[String]) -> Option<f32> {
    broscribe_core::model_languages::fit_score(entry, langs)
}

/// Whether `entry` qualifies for the Recommended filter: supports every language
/// in `langs` and achieves `fit_score >= 4.0`.
pub fn is_recommended(entry: &ModelEntry, langs: &[String]) -> bool {
    broscribe_core::model_languages::is_recommended(entry, langs)
}

/// Ranks speech models for `langs`:
/// - Fewer unsupported user languages first (models supporting every language rank first).
/// - Then scored models (`fit_score = Some`) before unmeasured compatible models (`None`), higher score first.
/// - Then smaller download `total_bytes` → `id` ascending.
pub fn rank_speech_models<'a>(entries: &[&'a ModelEntry], langs: &[String]) -> Vec<&'a ModelEntry> {
    broscribe_core::model_languages::rank_speech_models(entries, langs)
}

/// Top-ranked speech model for `langs`, if any.
pub fn best_speech_model<'a>(
    entries: &[&'a ModelEntry],
    langs: &[String],
) -> Option<&'a ModelEntry> {
    rank_speech_models(entries, langs).into_iter().next()
}

/// Runtimes the loaders accept for `role`.
fn role_runtimes(role: Role) -> &'static [&'static str] {
    match role {
        Role::Asr => &[
            crate::sherpa::RUNTIME,
            crate::whisper::RUNTIME,
            crate::transcribe::RUNTIME,
        ],
        Role::Vad => &[crate::sherpa::RUNTIME, BUILTIN_RUNTIME],
        Role::Live | Role::Diarization | Role::SpeakerEmbedding => &[crate::sherpa::RUNTIME],
        Role::TextEmbedding => &[crate::text_embedding::RTEN_RUNTIME],
        Role::Ocr => &[OCRS_RUNTIME],
        Role::Joint | Role::Aec | Role::Llm => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_profiles_pick_the_asr_and_keep_the_embedder() {
        let r = Registry::builtin().unwrap();
        let default = r.profile("default").unwrap();
        assert_eq!(default.apply(&Profile::default()), Profile::default());
        let multi = r.profile("multilingual").unwrap();
        assert_eq!(multi.asr, "whisper-large-v3-turbo");
        assert_eq!(r.require(&multi.asr).unwrap().runtime, "whisper");
        // Same VAD, diarizer and speaker embedder: switching never re-embeds.
        assert_eq!(multi.speaker_embedding, default.speaker_embedding);
        assert_eq!(multi.vad, default.vad);
        assert_eq!(multi.diarization, default.diarization);
        for p in &r.profiles {
            for (role, id) in [
                (Role::Vad, &p.vad),
                (Role::Asr, &p.asr),
                (Role::Diarization, &p.diarization),
                (Role::SpeakerEmbedding, &p.speaker_embedding),
            ] {
                assert!(r.require(id).unwrap().has_role(role), "{} {id}", p.id);
            }
        }
        // The user's text embedding and LLM providers survive a switch.
        let active = Profile {
            text_embedding: "openai-embeddings".into(),
            llm: vec!["claude-cli".into()],
            ..Profile::default()
        };
        let next = multi.apply(&active);
        assert_eq!(next.text_embedding, "openai-embeddings");
        assert_eq!(next.llm, ["claude-cli"]);
        assert!(multi.is_active(&next));
        assert!(!default.is_active(&next));
        assert!(r.profile("no-such-profile").is_err());
    }

    #[test]
    fn existing_custom_ids_with_a_trailing_period_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let mut built_in = Registry::builtin()
            .unwrap()
            .require("silero-vad")
            .unwrap()
            .clone();
        built_in.id = "custom.".into();
        #[derive(Serialize)]
        struct ModelOverride {
            model: Vec<ModelEntry>,
        }
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            toml::to_string(&ModelOverride {
                model: vec![built_in],
            })
            .unwrap(),
        )
        .unwrap();
        let registry = Registry::load(dir.path()).unwrap();
        assert!(registry.require("custom.").is_ok());
        assert!(registry.require("silero-vad").is_ok());
    }

    #[test]
    fn user_registry_cannot_define_profiles() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            "[[profile]]\nid = \"mine\"\ndescription = \"x\"\nvad = \"silero-vad\"\n\
             asr = \"parakeet-tdt-0.6b-v3\"\ndiarization = \"pyannote-segmentation-3.0\"\n\
             speaker_embedding = \"nemo-titanet-large\"\n",
        )
        .unwrap();
        assert!(Registry::load(dir.path()).is_err());
    }

    #[test]
    fn builtin_has_the_pinned_m1_models() {
        let r = Registry::builtin().unwrap();
        for id in [
            "silero-vad",
            "parakeet-tdt-0.6b-v3",
            "pyannote-segmentation-3.0",
            "nemo-titanet-large",
            "wespeaker-resnet34-lm",
        ] {
            assert_eq!(r.get(id).map(|m| m.runtime.as_str()), Some("onnx"), "{id}");
        }
        let parakeet = r.get("parakeet-tdt-0.6b-v3").unwrap();
        assert_eq!(parakeet.roles, [Role::Live, Role::Asr]);
        assert_eq!(parakeet.languages.len(), 25);
        assert!(!parakeet.accepts_hotwords);
        assert_eq!(
            parakeet.files[0].sha256,
            "45894326b0394a80b928be7f80dad937e94275acd0ebbd8de356c95f4d539f9d"
        );
        assert!(parakeet.files[0].matches_installed_source(
            "1495e91b59d7fc53ddca91f3431758ec99f8fa253fdb0e1e851be0f72b14b0f9"
        ));
        let speaker = r.get("wespeaker-resnet34-lm").unwrap();
        assert_eq!(
            speaker.files[0].sha256,
            "e9848563da86f263117134dfd7ad63c92355b37de492b55e325400c9d9c39012"
        );
        assert_eq!(
            parakeet.files[0].file_name(),
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2"
        );
        let pyannote = r.get("pyannote-segmentation-3.0").unwrap();
        assert_eq!(pyannote.params["threshold"].as_float(), Some(1.0));
        assert!(!pyannote.params.contains_key("num_threads"));
        assert!(r.get("nemo-titanet-small").is_none());
        assert!(r.get("whisper-base").is_none());
        assert!(r.profile("whisper-base").is_err());
        assert_eq!(
            r.models
                .iter()
                .filter(|m| m.has_role(Role::SpeakerEmbedding))
                .count(),
            3
        );
        assert_eq!(r.require("nope").unwrap_err().code(), "model_missing");
    }

    #[test]
    fn builtin_entries_are_complete() {
        let r = Registry::builtin().unwrap();
        for m in &r.models {
            assert!(!m.roles.is_empty(), "{}", m.id);
            assert!(!m.runtime.is_empty(), "{}", m.id);
            assert_eq!(
                m.is_built_in(),
                m.files.is_empty(),
                "{}: built-in models iff no download files",
                m.id
            );
            assert!(!m.license.is_empty(), "{}", m.id);
            if m.runtime == "onnx" {
                assert!(!m.accepts_hotwords, "{}", m.id);
            }
            for f in &m.files {
                assert!(f.bytes > 0);
                assert!(f.url.starts_with("https://"), "{}", f.url);
                assert_eq!(f.archive, f.file_name().ends_with(".tar.bz2"));
                assert_eq!(f.archive, f.path_in_archive_root.is_some());
            }
        }
        // Every Whisper runtime_label quantisation tag must match its pinned filename.
        for m in r.models.iter().filter(|m| m.has_role(Role::Asr)) {
            assert!(
                r.live_model(&Profile {
                    asr: m.id.clone(),
                    ..Profile::default()
                })
                .is_ok(),
                "{}",
                m.id
            );
            if m.runtime == crate::whisper::RUNTIME {
                let label = m.runtime_label.as_deref().expect("whisper runtime_label");
                let file = m.param_str("model").unwrap().expect("whisper model param");
                for quant in ["q5_0", "q5_1"] {
                    assert_eq!(
                        label.contains(quant),
                        file.contains(quant),
                        "{}: label {label:?} vs file {file:?}",
                        m.id
                    );
                }
            }
        }
        let whisper = r.get("whisper-large-v3-turbo").unwrap();
        assert_eq!(whisper.runtime, "whisper");
        assert_eq!(whisper.roles, [Role::Asr]);
        assert_eq!(whisper.languages, ["*", "yue"]);
        assert!(whisper.accepts_hotwords && whisper.license_verified);
        // The ggml model, then the pinned example WAV for setup's model test.
        assert_eq!(whisper.files.len(), 2);
        assert_eq!(whisper.files[1].file_name(), "jfk.wav");
        assert!(
            whisper.files[0]
                .url
                .starts_with("https://huggingface.co/ggerganov/whisper.cpp/resolve/")
        );
        assert_eq!(
            whisper.param_str("model").unwrap(),
            Some(whisper.files[0].file_name())
        );
        let large = r.get("whisper-large-v3").unwrap();
        assert_eq!(large.runtime, "whisper");
        assert_eq!(large.roles, [Role::Asr]);
        assert_eq!(large.live_model.as_deref(), Some("parakeet-tdt-0.6b-v3"));
        assert_eq!(large.files.len(), 2);
        assert_eq!(large.files[0].file_name(), "ggml-large-v3-q5_0.bin");
        assert_eq!(large.files[0].bytes, 1_081_140_203);
        let vad = r.get("silero-vad").unwrap();
        assert_eq!(vad.param_f64("max_speech_duration").unwrap(), Some(28.0));
        assert_eq!(vad.param_i64("window_size").unwrap(), Some(512));
        assert_eq!(vad.content_root(), None);
        let asr = r.get("parakeet-tdt-0.6b-v3").unwrap();
        assert_eq!(
            asr.param_str("model_type").unwrap(),
            Some("nemo_transducer")
        );
        assert_eq!(
            asr.content_root(),
            Some("sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8")
        );
        let diar = r.get("pyannote-segmentation-3.0").unwrap();
        assert_eq!(diar.param_f64("num_threads").unwrap(), None);
        assert_eq!(vad.param_f64("num_threads").unwrap(), Some(1.0));
        assert_eq!(diar.param_str("missing").unwrap(), None);
        assert_eq!(
            diar.param_i64("threshold").unwrap_err().code(),
            "invalid_input"
        );
    }

    #[test]
    fn unverified_licence_needs_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            r#"
[[model]]
id = "synthetic-unverified"
roles = ["speaker_embedding"]
runtime = "onnx"
license = "Custom (unverified)"
license_verified = false
"#,
        )
        .unwrap();
        let r = Registry::load(dir.path()).unwrap();
        let unverified = r.get("synthetic-unverified").unwrap();
        let err = unverified.check_license(false).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert!(err.to_string().contains("--allow-unverified-license"));
        unverified.check_license(true).unwrap();
        r.get("nemo-titanet-large")
            .unwrap()
            .check_license(false)
            .unwrap();
    }

    #[test]
    fn user_file_overrides_and_adds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            r#"
[[model]]
id = "silero-vad"
roles = ["vad"]
runtime = "onnx"
license = "MIT"
params = { threshold = 0.4 }

[[model]]
id = "whisper-large-v3-turbo-q8"
roles = ["asr"]
runtime = "whisper"
languages = ["*"]
license = "MIT"
"#,
        )
        .unwrap();
        let r = Registry::load(dir.path()).unwrap();
        assert_eq!(
            r.models.len(),
            Registry::builtin().unwrap().models.len() + 1
        );
        assert_eq!(
            r.get("silero-vad").unwrap().params["threshold"].as_float(),
            Some(0.4)
        );
        assert!(
            r.get("whisper-large-v3-turbo-q8")
                .unwrap()
                .has_role(Role::Asr)
        );
    }

    #[test]
    fn rejects_malformed_model_pins() {
        for digest in ["0".repeat(63), "0".repeat(65), "g".repeat(64)] {
            let text = format!(
                r#"[[model]]
id = "custom"
roles = ["asr"]
runtime = "whisper"
license = "MIT"
files = [{{ url = "https://example.org/a", sha256 = "{digest}", bytes = 1 }}]"#
            );
            let err = Registry::parse(&text, "test").unwrap_err();
            assert!(err.to_string().contains("invalid sha256"), "{err}");
        }
    }

    #[test]
    fn previous_pins_require_an_archive_and_a_valid_hash() {
        let old = "b".repeat(64);
        let text = |hash: &str, archive: bool| {
            format!(
                r#"[[model]]
id = "custom"
roles = ["asr"]
runtime = "whisper"
license = "MIT"
[[model.files]]
url = "https://example.org/a.tar.bz2"
sha256 = "{current}"
bytes = 10
archive = {archive}
previous_archive_sha256 = ["{hash}"]"#,
                current = "a".repeat(64),
            )
        };
        assert!(Registry::parse(&text("invalid", true), "test").is_err());
        assert!(Registry::parse(&text(&old, false), "test").is_err());
        assert!(Registry::parse(&text(&old, true), "test").is_ok());
    }

    #[test]
    fn model_download_size_must_fit_in_u64() {
        let text = |last| {
            format!(
                r#"[[model]]
id = "custom"
roles = ["asr"]
runtime = "whisper"
license = "MIT"
files = [
    {{ url = "https://example.org/a", sha256 = "{digest}", bytes = {max} }},
    {{ url = "https://example.org/b", sha256 = "{digest}", bytes = {max} }},
    {{ url = "https://example.org/c", sha256 = "{digest}", bytes = {last} }},
]"#,
                digest = "0".repeat(64),
                max = i64::MAX,
            )
        };
        let registry = Registry::parse(&text(1), "test").unwrap();
        assert_eq!(registry.models[0].total_bytes(), u64::MAX);
        assert!(Registry::parse(&text(2), "test").is_err());
    }

    #[test]
    fn model_ids_must_be_plain_folder_names() {
        for good in ["silero-vad", "parakeet-tdt-0.6b-v3", "a_b", "x..y"] {
            validate_model_id(good).unwrap();
        }
        for bad in [
            "", ".", "..", "off", "a/b", "/abs", "/", "a\\b", "Upper", "a b", "../x",
        ] {
            assert_eq!(
                validate_model_id(bad).unwrap_err().code(),
                "invalid_input",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn fleurs_scoring_normalizes_tags_skips_unmeasured_and_ranks_deterministically() {
        let r = Registry::builtin().unwrap();
        assert_eq!(normalize_lang_tag("pt-BR"), "pt");
        assert_eq!(normalize_lang_tag("nb"), "no");
        assert_eq!(normalize_lang_tag("fil_PH"), "tl");
        assert_eq!(normalize_lang_tag("iw"), "he");
        assert_eq!(normalize_lang_tag("in"), "id");
        assert_eq!(normalize_lang_tag("ji"), "yi");
        assert_eq!(normalize_lang_tag("jw"), "jv");
        assert_eq!(normalize_lang_tag("jv-ID"), "jv");

        let para = r.get("parakeet-tdt-0.6b-v3").unwrap();
        let large = r.get("whisper-large-v3").unwrap();
        let turbo = r.get("whisper-large-v3-turbo").unwrap();
        let small = r.get("whisper-small").unwrap();

        assert_eq!(language_score(para, "pt-BR"), LanguageSupport::Score(5));
        assert_eq!(language_score(para, "ja"), LanguageSupport::Unsupported);
        assert_eq!(language_score(large, "mt"), LanguageSupport::Unmeasured);
        assert_eq!(language_score(small, "jv"), LanguageSupport::Score(1));
        assert_eq!(language_score(small, "jw"), LanguageSupport::Score(1));
        assert_eq!(language_score(turbo, "jv"), LanguageSupport::Unmeasured);
        assert_eq!(
            fit_score(para, &["en-US".into(), "pt-BR".into()]),
            Some(5.0)
        );
        // Unmeasured languages never invent scores or dilute measured languages.
        assert_eq!(fit_score(large, &["pt-BR".into(), "mt".into()]), Some(5.0));
        // Only unmeasured languages -> None.
        assert_eq!(fit_score(large, &["mt".into()]), None);
        assert!(is_recommended(para, &["en".into(), "pt".into()]));
        assert!(!is_recommended(para, &["en".into(), "ja".into()]));
        // Even with 5 languages at score 5, 1 unsupported language excludes Recommended.
        assert!(!is_recommended(
            para,
            &[
                "en".into(),
                "es".into(),
                "fr".into(),
                "de".into(),
                "it".into(),
                "ja".into(),
            ]
        ));

        // Compatible unmeasured Whisper models must rank ahead of incompatible Parakeet (Basque).
        let eu_ranked = rank_speech_models(&[para, large, turbo, small], &["eu".into()]);
        assert_eq!(eu_ranked[0].id, "whisper-small");
        assert_eq!(eu_ranked.last().unwrap().id, "parakeet-tdt-0.6b-v3");
        assert_eq!(
            best_speech_model(&[para, large, turbo, small], &["eu".into()])
                .unwrap()
                .id,
            "whisper-small"
        );

        // With [en, ja]: Parakeet has 0 on ja (fit = 2.5), Whisper large-v3 has 5.0!
        let ranked = rank_speech_models(&[para, small, turbo, large], &["en".into(), "ja".into()]);
        assert_eq!(ranked[0].id, "whisper-large-v3");
        assert_eq!(
            best_speech_model(&[para, small, turbo, large], &["pt".into(), "en".into()])
                .unwrap()
                .id,
            "parakeet-tdt-0.6b-v3"
        );

        // All-unmeasured fallback: deterministic smaller-bytes then id ordering, no panic.
        let unmeasured_a = ModelEntry {
            id: "unmeasured-b".into(),
            display_name: None,
            roles: vec![Role::Asr],
            runtime: "whisper".into(),
            files: vec![],
            platforms: vec![],
            languages: vec!["eu".into()],
            license: "MIT".into(),
            license_verified: true,
            accepts_hotwords: false,
            params: toml::Table::new(),
            live_model: None,
            runtime_label: None,
            accuracy: None,
            speed: None,
            language_scores: BTreeMap::new(),
            score_proxy_note: None,
        };
        let mut unmeasured_b = unmeasured_a.clone();
        unmeasured_b.id = "unmeasured-a".into();
        let all_unmeasured = rank_speech_models(&[&unmeasured_a, &unmeasured_b], &["eu".into()]);
        assert_eq!(all_unmeasured[0].id, "unmeasured-a");
    }

    #[test]
    fn user_file_with_an_escaping_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["..", "a/b", "/tmp/x", ""] {
            std::fs::write(
                dir.path().join(USER_REGISTRY_FILE),
                format!("[[model]]\nid = {id:?}\nroles = [\"vad\"]\nruntime = \"onnx\"\nlicense = \"MIT\"\n"),
            )
            .unwrap();
            let err = Registry::load(dir.path()).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{id:?}");
        }
    }

    fn profile_ids(models: Vec<&ModelEntry>) -> Vec<&str> {
        models.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn fresh_multilingual_profile_requires_an_executable_live_model() {
        let r = Registry::builtin().unwrap();
        let multi = r
            .profile("multilingual")
            .unwrap()
            .apply(&Profile::default());
        let live = r.live_model(&multi).unwrap();
        assert!(live.has_role(Role::Live));
        assert_eq!(live.runtime, crate::sherpa::RUNTIME);
        assert_ne!(live.id, multi.asr, "whisper cannot run the live preview");
        assert_eq!(
            profile_ids(r.profile_models(&multi).unwrap()),
            [
                "silero-vad",
                "whisper-large-v3-turbo",
                live.id.as_str(),
                "pyannote-segmentation-3.0",
                "nemo-titanet-large",
            ]
        );
        // The default profile's ASR model is its own live model: listed once.
        let default = Profile::default();
        assert_eq!(r.live_model(&default).unwrap().id, default.asr);
        assert_eq!(
            profile_ids(r.profile_models(&default).unwrap()),
            [
                "silero-vad",
                "parakeet-tdt-0.6b-v3",
                "pyannote-segmentation-3.0",
                "nemo-titanet-large",
            ]
        );
        for p in &r.profiles {
            let models = r.profile_models(&p.apply(&Profile::default())).unwrap();
            assert!(models.iter().any(|m| m.has_role(Role::Live)), "{}", p.id);
        }
    }

    #[test]
    fn profile_models_validate_roles_runtimes_and_live_dependencies() {
        let r = Registry::builtin().unwrap();
        let wrong_role = Profile {
            vad: "nemo-titanet-large".into(),
            ..Profile::default()
        };
        assert_eq!(
            r.profile_models(&wrong_role).unwrap_err().code(),
            "invalid_input"
        );
        let unknown = Profile {
            diarization: "no-such-model".into(),
            ..Profile::default()
        };
        assert_eq!(
            r.profile_models(&unknown).unwrap_err().code(),
            "model_missing"
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            r#"
[[model]]
id = "whisper-no-live"
roles = ["asr"]
runtime = "whisper"
license = "MIT"

[[model]]
id = "whisper-bad-live"
roles = ["asr"]
runtime = "whisper"
license = "MIT"
live_model = "silero-vad"

[[model]]
id = "whisper-missing-live"
roles = ["asr"]
runtime = "whisper"
license = "MIT"
live_model = "not-listed"

[[model]]
id = "streaming-whisper"
roles = ["live", "asr"]
runtime = "whisper"
license = "MIT"

[[model]]
id = "strange-runtime"
roles = ["asr"]
runtime = "tflite"
license = "MIT"
live_model = "parakeet-tdt-0.6b-v3"
"#,
        )
        .unwrap();
        let r = Registry::load(dir.path()).unwrap();
        let with_asr = |asr: &str| Profile {
            asr: asr.into(),
            ..Profile::default()
        };
        // Never a silent pick of another installed live model.
        assert_eq!(
            r.live_model(&with_asr("whisper-no-live"))
                .unwrap_err()
                .code(),
            "invalid_input"
        );
        assert_eq!(
            r.live_model(&with_asr("whisper-bad-live"))
                .unwrap_err()
                .code(),
            "invalid_input"
        );
        assert_eq!(
            r.live_model(&with_asr("whisper-missing-live"))
                .unwrap_err()
                .code(),
            "model_missing"
        );
        // A live role on a runtime the live worker cannot run is refused.
        assert_eq!(
            r.live_model(&with_asr("streaming-whisper"))
                .unwrap_err()
                .code(),
            "invalid_input"
        );
        assert_eq!(
            r.profile_models(&with_asr("strange-runtime"))
                .unwrap_err()
                .code(),
            "invalid_input"
        );
    }

    #[test]
    fn declared_live_model_must_be_a_plain_model_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            "[[model]]\nid = \"w\"\nroles = [\"asr\"]\nruntime = \"whisper\"\nlicense = \"MIT\"\nlive_model = \"../x\"\n",
        )
        .unwrap();
        assert_eq!(
            Registry::load(dir.path()).unwrap_err().code(),
            "invalid_input"
        );
    }

    #[test]
    fn whisper_knows_what_its_decoder_and_its_entry_both_have() {
        let r = Registry::builtin().unwrap();
        let mut whisper = r.get("whisper-small").unwrap().clone();
        for (lang, known) in [
            ("pt-BR", true),
            ("he", true),
            ("iw", true),
            ("in", true),
            ("nb-NO", true),
            ("ga", false),
            ("yue", false),
        ] {
            assert_eq!(whisper.recognises_language(lang), known, "{lang}");
        }
        assert!(
            r.get("whisper-large-v3")
                .unwrap()
                .recognises_language("yue")
        );
        whisper.languages = vec!["en".into()];
        assert_eq!(whisper.recognised_languages(), ["en"]);
        assert!(!whisper.recognises_language("ja"));
    }

    #[test]
    fn language_score_key_outside_supported_languages_or_wildcard_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for (langs, key) in [("[\"en\"]", "pt"), ("[\"*\"]", "\"*\"")] {
            std::fs::write(
                dir.path().join(USER_REGISTRY_FILE),
                format!(
                    "[[model]]\nid = \"custom-asr\"\nroles = [\"asr\"]\nruntime = \"whisper\"\nlanguages = {langs}\nlanguage_scores = {{ {key} = 5 }}\nlicense = \"MIT\"\n"
                ),
            )
            .unwrap();
            assert_eq!(
                Registry::load(dir.path()).unwrap_err().code(),
                "invalid_input",
                "key={key}"
            );
        }
    }

    #[test]
    fn user_registry_cannot_define_retired_models_and_can_restore_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            "[[retired_model]]\nid = \"x\"\nrole = \"asr\"\nreplacement = \"whisper-small\"\n",
        )
        .unwrap();
        assert_eq!(
            Registry::load(dir.path()).unwrap_err().code(),
            "invalid_input"
        );

        let reg = Registry::builtin().unwrap();
        let mut old = Profile {
            asr: "whisper-base".into(),
            speaker_embedding: "nemo-titanet-small".into(),
            ..Profile::default()
        };
        let migrated = reg.migrate_profile(&mut old);
        assert_eq!(
            migrated,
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
        assert_eq!(old.asr, "whisper-small");
        assert_eq!(old.speaker_embedding, "nemo-titanet-large");

        // Re-defining a retired ID in user models.toml prevents silent migration.
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            "[[model]]\nid = \"whisper-base\"\nroles = [\"asr\"]\nruntime = \"whisper\"\nlanguages = [\"*\"]\nlicense = \"MIT\"\nlive_model = \"parakeet-tdt-0.6b-v3\"\n",
        )
        .unwrap();
        let overridden = Registry::load(dir.path()).unwrap();
        let mut custom = Profile {
            asr: "whisper-base".into(),
            speaker_embedding: "nemo-titanet-small".into(),
            ..Profile::default()
        };
        let migrated = overridden.migrate_profile(&mut custom);
        assert_eq!(
            migrated,
            [ModelMigration {
                role: "speaker_embedding".into(),
                from: "nemo-titanet-small".into(),
                to: "nemo-titanet-large".into(),
            }]
        );
        assert_eq!(custom.asr, "whisper-base");
    }

    #[test]
    fn webrtc_vad_and_moonshine_base_registry_contracts() {
        let r = Registry::builtin().unwrap();

        let webrtc = r.require_as("webrtc-vad", Role::Vad).unwrap();
        assert!(webrtc.is_built_in());
        assert!(webrtc.files.is_empty());
        assert_eq!(webrtc.license, "BSD-3-Clause");
        assert!(webrtc.license_verified);

        let moonshine = r.require_as("moonshine-base", Role::Asr).unwrap();
        assert_eq!(moonshine.languages, ["en"]);
        assert_eq!(language_score(moonshine, "en"), LanguageSupport::Unmeasured);
        assert_eq!(
            language_score(moonshine, "pt"),
            LanguageSupport::Unsupported
        );
        assert_eq!(
            moonshine.live_model.as_deref(),
            Some("parakeet-tdt-0.6b-v3")
        );
        assert!(moonshine.license_verified);

        let profile = r
            .profile("moonshine-base")
            .unwrap()
            .apply(&Profile::default());
        assert_eq!(profile.asr, "moonshine-base");
        assert_eq!(r.live_model(&profile).unwrap().id, "parakeet-tdt-0.6b-v3");
    }

    #[test]
    fn cohere_ggufs_are_scored_offline_models_with_a_separate_live_dependency() {
        let reg = Registry::builtin().unwrap();
        for (id, bytes, accuracy, speed, scores) in [
            (
                "cohere-transcribe-2.0",
                2_352_361_856_u64,
                5,
                4,
                [3, 5, 4, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 4],
            ),
            (
                "cohere-transcribe-2.0-nano",
                527_797_280,
                4,
                5,
                [3, 5, 3, 5, 5, 5, 5, 5, 5, 4, 4, 5, 4, 3],
            ),
        ] {
            let entry = reg.require_as(id, Role::Asr).unwrap();
            assert_eq!(entry.runtime, crate::transcribe::RUNTIME);
            assert_eq!(entry.roles, [Role::Asr]);
            assert_eq!(entry.license, "Apache-2.0");
            assert!(entry.license_verified && !entry.accepts_hotwords);
            let name = format!("{id}-Q8_0.gguf");
            assert_eq!(entry.param_str("model").unwrap(), Some(name.as_str()));
            assert_eq!(entry.files[0].file_name(), name);
            assert_eq!(entry.files[0].bytes, bytes);
            assert_eq!((entry.accuracy, entry.speed), (Some(accuracy), Some(speed)));
            assert_eq!(entry.languages.len(), 14);
            assert_eq!(entry.language_scores.len(), 14);
            for (lang, score) in "ar de el en es fr it ja ko nl pl pt vi zh"
                .split_whitespace()
                .zip(scores)
            {
                assert_eq!(
                    language_score(entry, lang),
                    LanguageSupport::Score(score),
                    "{id} {lang}"
                );
            }
            assert!(is_recommended(entry, &["pt-BR".into(), "fr".into()]));
            assert_eq!(language_score(entry, "ru"), LanguageSupport::Unsupported);
            let profile = reg.profile(id).unwrap().apply(&Profile::default());
            assert_eq!(profile.asr, id);
            assert_eq!(reg.live_model(&profile).unwrap().id, "parakeet-tdt-0.6b-v3");
        }
    }

    #[test]
    fn user_registry_rejects_unsupported_builtin_roles_and_live_moonshine() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            "[[model]]\nid = \"bad-builtin\"\nroles = [\"diarization\"]\nruntime = \"builtin\"\nlicense = \"MIT\"\nlicense_verified = true\n",
        )
        .unwrap();
        assert_eq!(
            Registry::load(dir.path()).unwrap_err().code(),
            "invalid_input"
        );

        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            "[[model]]\nid = \"bad-moonshine\"\nroles = [\"asr\", \"live\"]\nruntime = \"onnx\"\nlicense = \"MIT\"\nlicense_verified = true\n[model.params]\narchitecture = \"moonshine\"\n",
        )
        .unwrap();
        assert_eq!(
            Registry::load(dir.path()).unwrap_err().code(),
            "invalid_input"
        );
    }

    #[test]
    fn rten_text_embeddings_and_campplus_and_retired_model2vec_migrations() {
        let r = Registry::builtin().unwrap();
        for retired in [
            "potion-multilingual-128m",
            "potion-base-8m",
            "potion-retrieval-32m",
            "blink-multilingual-64m-int8",
        ] {
            assert!(r.get(retired).is_none(), "{retired} should be retired");
            let mut old = Profile {
                text_embedding: retired.into(),
                ..Profile::default()
            };
            let migrated = r.migrate_profile(&mut old);
            assert_eq!(
                migrated,
                [ModelMigration {
                    role: "text_embedding".into(),
                    from: retired.into(),
                    to: "multilingual-e5-small".into(),
                }]
            );
            assert_eq!(old.text_embedding, "multilingual-e5-small");
        }

        let e5 = r
            .require_as("multilingual-e5-small", Role::TextEmbedding)
            .unwrap();
        assert_eq!(e5.runtime, "rten");
        assert_eq!(e5.license, "MIT");
        assert!(e5.license_verified);

        let bge = r.require_as("bge-m3", Role::TextEmbedding).unwrap();
        assert_eq!(bge.runtime, "rten");
        assert_eq!(bge.license, "MIT");
        assert!(bge.license_verified);
        assert!(bge.files.iter().any(|f| f.file_name() == "model.onnx_data"));

        let campplus = r
            .require_as("3dspeaker-campplus-en", Role::SpeakerEmbedding)
            .unwrap();
        assert_eq!(campplus.runtime, "onnx");
        assert_eq!(campplus.license, "Apache-2.0");
        assert!(campplus.license_verified);
        assert_eq!(campplus.languages, ["en"]);
        assert_eq!(
            campplus.param_f64("clustering_threshold").unwrap(),
            Some(0.7)
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            "[[provider]]\nid = \"off\"\nname = \"Bad\"\nvendor = \"V\"\nruntime = \"openai-compatible-http\"\npurpose = \"text_embedding\"\n",
        )
        .unwrap();
        assert_eq!(
            crate::llm::registry::ProviderRegistry::load(dir.path())
                .unwrap_err()
                .code(),
            "invalid_input"
        );
    }
}
