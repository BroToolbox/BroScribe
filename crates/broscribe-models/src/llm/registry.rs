//! `[[provider]]` entries of the model registry (design §8.4): the embedded
//! `registry.toml` plus `[[provider]]` entries in `<data_dir>/models.toml`
//! (same `id` replaces). Providers come from here, never from code.

use std::path::Path;

use broscribe_core::config::{Config, is_custom_http_provider_id, normalize_provider_name};
use broscribe_core::provider_address::normalized_origin;
use broscribe_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::registry::{BUILTIN, USER_REGISTRY_FILE, validate_model_id};

/// Placeholders allowed in argument values. There is deliberately none for
/// the prompt: transcripts never go in argv.
pub const PLACEHOLDERS: [&str; 6] = [
    "{schema}",
    "{schema_file}",
    "{prompt_file}",
    "{output_file}",
    "{model}",
    "{timeout_s}",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderRuntime {
    AgentCli,
    OpenaiCompatibleHttp,
}

/// What a provider is for; enrichment uses only `llm` providers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderPurpose {
    #[default]
    Llm,
    TextEmbedding,
}

/// How an agent CLI receives the prompt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptTransport {
    /// Written to the child's stdin.
    Stdin,
    /// A mode-0600 file in the call's temp dir, named by `{prompt_file}`.
    File,
    /// No verified way to keep the prompt off argv or tools off: refused.
    #[default]
    Unverified,
}

/// Where the agent CLI writes its reply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputSource {
    #[default]
    Stdout,
    /// The file named by `{output_file}`.
    File,
}

/// Why an argument is passed; decides what a missing flag means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgNeed {
    /// The call cannot work without it: missing → refused.
    Required,
    /// Tools off, no MCP, no session persistence, user config off: missing → refused.
    Safety,
    /// Dropped when missing; the provider is reported as degraded.
    Optional,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArgSpec {
    pub flag: String,
    #[serde(default)]
    pub values: Vec<String>,
    pub need: ArgNeed,
}

/// Feature switches turned off by a repeatable flag (Codex `--disable`),
/// restricted at runtime to the names the CLI itself lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureSwitches {
    pub flag: String,
    /// Arguments that print the feature table (first column = name).
    pub list_args: Vec<String>,
    pub features: Vec<String>,
}

/// How a provider's model list is read (`[provider.models] format`). Each
/// format has its parser in `llm::models`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelListFormat {
    /// `{"models": [{"slug", "display_name"?}]}` (Codex `debug models`).
    CodexJson,
    /// Lines `* id (default)` / `- id` (Grok `models`).
    MarkedLines,
    /// Quoted names in the description of the `model_args` flag in the
    /// CLI's help text (Claude Code, which has no list command).
    HelpAliases,
    /// `GET {base_url}/models` → `data[].id` (OpenAI-compatible servers).
    OpenaiModels,
}

/// `[provider.models]`: how to list a provider's models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelListing {
    /// Arguments of the agent CLI's listing command (no placeholders); empty
    /// for `openai-models`.
    #[serde(default)]
    pub args: Vec<String>,
    pub format: ModelListFormat,
}

/// `reported_model`: where an agent CLI reports the model that actually
/// answered (aliases and the provider default resolve to a versioned name).
/// Extracted names must pass `validate_model_name`; anything else is ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ReportedModel {
    /// The keys of the object under `json_object` in the CLI's JSON envelope
    /// (before `output_keys` unwrapping): one key is the model; with several,
    /// the key whose `rank_by` number is strictly the largest; otherwise none.
    JsonObject {
        json_object: String,
        rank_by: String,
    },
    /// The first line starting with `prefix` strictly between the first two
    /// lines equal to `separator` in the head of stderr.
    StderrHeader { stderr_header: StderrHeader },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StderrHeader {
    pub separator: String,
    pub prefix: String,
}

fn default_version_args() -> Vec<String> {
    vec!["--version".into()]
}

fn default_help_args() -> Vec<String> {
    vec!["--help".into()]
}

/// The approval of automatic summaries of recordings is a fingerprint of the
/// whole serialized entry (`outbound::recorded_recipients`). A field added
/// here must be left out while it has its default value, or an update
/// switches that approval off.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderEntry {
    pub id: String,
    pub name: String,
    /// Who receives the transcript text (consent text).
    pub vendor: String,
    #[serde(default)]
    pub terms_url: Option<String>,
    pub runtime: ProviderRuntime,
    #[serde(default)]
    pub purpose: ProviderPurpose,

    // agent-cli
    #[serde(default)]
    pub binary: Option<String>,
    /// CLI version the flags were checked against.
    #[serde(default)]
    pub version_checked: Option<String>,
    /// Leading positional arguments (`exec`, `run`).
    #[serde(default)]
    pub subcommand: Vec<String>,
    #[serde(default = "default_version_args")]
    pub version_args: Vec<String>,
    #[serde(default = "default_help_args")]
    pub help_args: Vec<String>,
    #[serde(default)]
    pub prompt_transport: PromptTransport,
    #[serde(default)]
    pub output: OutputSource,
    /// Keys of the CLI's JSON envelope that hold the reply, tried in order
    /// (an object, or a string containing JSON). Empty: the output is the reply.
    #[serde(default)]
    pub output_keys: Vec<String>,
    /// Envelope key that is `true` when the CLI reports a failed turn.
    #[serde(default)]
    pub error_flag_key: Option<String>,
    #[serde(default)]
    pub args: Vec<ArgSpec>,
    /// Appended only when a model is configured or chosen for the run.
    #[serde(default)]
    pub model_args: Vec<String>,
    #[serde(default)]
    pub trailing_args: Vec<String>,
    #[serde(default)]
    pub disable_features: Option<FeatureSwitches>,

    // openai-compatible-http
    /// Path appended to the configured base URL (which includes `/v1`).
    #[serde(default)]
    pub endpoint: Option<String>,

    /// How to list the provider's models; `None`: no live list.
    #[serde(default)]
    pub models: Option<ModelListing>,

    /// Where the CLI reports the model that answered; `None`: not reported.
    /// HTTP providers use the response's `model` and take no key.
    #[serde(default)]
    pub reported_model: Option<ReportedModel>,

    /// User-added HTTP provider in `config.toml`; skipped when `false` to preserve approval fingerprints.
    #[serde(skip_deserializing, skip_serializing_if = "std::ops::Not::not")]
    pub custom: bool,
}

impl ProviderEntry {
    /// Refuses providers that are not for the `llm` role (e.g. remote text embeddings).
    pub fn require_llm(&self) -> Result<()> {
        if self.purpose == ProviderPurpose::Llm {
            Ok(())
        } else {
            Err(Error::InvalidInput(format!(
                "provider {} is not an LLM provider",
                self.id
            )))
        }
    }

    /// The text shown before enabling the provider (design §8.4 "Terms and consent").
    pub fn consent_text(&self) -> String {
        self.consent_text_named(&self.name)
    }

    /// Consent text using `display_name` (used to include a stable prefix when
    /// multiple custom servers collide on `(name, origin)`).
    fn consent_text_named(&self, display_name: &str) -> String {
        let mut text = format!(
            "Enabling {} sends meeting transcript text (speaker labels, timestamps and what was said) to {}",
            display_name, self.vendor
        );
        match self.runtime {
            ProviderRuntime::AgentCli => text.push_str(
                " through its installed command-line tool, under your own account and plan. \
                 Some consumer plans restrict automated or third-party use; that is your call.",
            ),
            ProviderRuntime::OpenaiCompatibleHttp => {
                text.push_str(", under the terms of whoever runs that server.")
            }
        }
        text.push_str(" Audio and voice data are never sent.");
        if self.purpose == ProviderPurpose::Llm {
            text.push_str(
                " Summaries and templates also send the meeting date, timestamped notes, \
                 bookmarks, your word list and your instructions.",
            );
        }
        if let Some(url) = &self.terms_url {
            text.push_str(&format!(" Terms: {url}"));
        }
        text
    }

    fn all_arg_values(&self) -> impl Iterator<Item = &str> {
        self.args
            .iter()
            .flat_map(|a| a.values.iter())
            .chain(self.model_args.iter())
            .chain(self.trailing_args.iter())
            .map(String::as_str)
    }

    fn uses(&self, placeholder: &str) -> bool {
        self.all_arg_values().any(|v| v.contains(placeholder))
    }

    fn check(&self, what: &str) -> Result<()> {
        let bad = |msg: String| {
            Err(Error::InvalidInput(format!(
                "{what}: provider {}: {msg}",
                self.id
            )))
        };
        if validate_model_id(&self.id).is_err() {
            return bad("invalid id: use lowercase letters, digits, `.`, `_` and `-`".into());
        }
        match self.runtime {
            ProviderRuntime::AgentCli => {
                if self.binary.as_deref().is_none_or(str::is_empty) {
                    return bad("agent-cli providers need `binary`".into());
                }
                for v in self.all_arg_values() {
                    let mut rest = v;
                    while let Some(start) = rest.find('{') {
                        let tail = &rest[start..];
                        let Some(end) = tail.find('}') else {
                            return bad(format!("unterminated placeholder in {v:?}"));
                        };
                        let ph = &tail[..=end];
                        if !PLACEHOLDERS.contains(&ph) {
                            return bad(format!("unknown placeholder {ph}"));
                        }
                        rest = &tail[end + 1..];
                    }
                }
                let file_prompt = self.uses("{prompt_file}");
                match self.prompt_transport {
                    PromptTransport::File if !file_prompt => {
                        return bad("prompt_transport = \"file\" needs {prompt_file}".into());
                    }
                    PromptTransport::Stdin if file_prompt => {
                        return bad("{prompt_file} needs prompt_transport = \"file\"".into());
                    }
                    _ => {}
                }
                if self.output == OutputSource::File && !self.uses("{output_file}") {
                    return bad("output = \"file\" needs {output_file}".into());
                }
                if !self.model_args.is_empty()
                    && !self.model_args.iter().any(|a| a.contains("{model}"))
                {
                    return bad("model_args must contain {model}".into());
                }
            }
            ProviderRuntime::OpenaiCompatibleHttp => {
                if self.endpoint.as_deref().is_none_or(str::is_empty) {
                    return bad("openai-compatible-http providers need `endpoint`".into());
                }
            }
        }
        if let Some(listing) = &self.models {
            self.check_listing(listing).or_else(bad)?;
        }
        if let Some(reported) = &self.reported_model {
            if self.runtime == ProviderRuntime::OpenaiCompatibleHttp {
                return bad(
                    "reported_model is for agent CLIs; HTTP uses the response's `model`".into(),
                );
            }
            let (a, b) = match reported {
                ReportedModel::JsonObject {
                    json_object,
                    rank_by,
                } => (json_object, rank_by),
                ReportedModel::StderrHeader { stderr_header } => {
                    (&stderr_header.separator, &stderr_header.prefix)
                }
            };
            if a.trim().is_empty() || b.trim().is_empty() {
                return bad("reported_model fields must not be empty".into());
            }
        }
        Ok(())
    }

    /// `[provider.models]` fits the provider: an LLM provider, a format of
    /// its runtime, literal arguments only, and (agent CLIs) a verified
    /// prompt transport, since only those can generate.
    fn check_listing(&self, listing: &ModelListing) -> std::result::Result<(), String> {
        if self.purpose != ProviderPurpose::Llm {
            return Err("models: only LLM providers list models".into());
        }
        if let Some(a) = listing.args.iter().find(|a| a.contains(['{', '}'])) {
            return Err(format!("models.args must not contain placeholders: {a:?}"));
        }
        let http = listing.format == ModelListFormat::OpenaiModels;
        match self.runtime {
            ProviderRuntime::OpenaiCompatibleHttp if !http => {
                Err("models.format must be \"openai-models\" for an HTTP provider".into())
            }
            ProviderRuntime::OpenaiCompatibleHttp if !listing.args.is_empty() => {
                Err("models.args are not used by \"openai-models\"".into())
            }
            ProviderRuntime::OpenaiCompatibleHttp => Ok(()),
            ProviderRuntime::AgentCli if http => {
                Err("models.format \"openai-models\" needs an HTTP provider".into())
            }
            ProviderRuntime::AgentCli if listing.args.is_empty() => {
                Err("models.args must name the listing command".into())
            }
            ProviderRuntime::AgentCli if self.prompt_transport == PromptTransport::Unverified => {
                Err("models: a provider with an unverified prompt transport cannot list".into())
            }
            ProviderRuntime::AgentCli
                if listing.format == ModelListFormat::HelpAliases
                    && !self.model_args.first().is_some_and(|f| f.starts_with('-')) =>
            {
                Err("models.format \"help-aliases\" needs a model flag in model_args".into())
            }
            ProviderRuntime::AgentCli => Ok(()),
        }
    }
}

#[derive(Default, Deserialize)]
struct ProviderFile {
    #[serde(rename = "provider", default)]
    providers: Vec<ProviderEntry>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderRegistry {
    pub providers: Vec<ProviderEntry>,
}

impl ProviderRegistry {
    /// The providers shipped with BroScribe.
    pub fn builtin() -> Result<Self> {
        static BUILTIN_CACHE: std::sync::OnceLock<Result<ProviderRegistry>> =
            std::sync::OnceLock::new();
        match BUILTIN_CACHE.get_or_init(|| Self::parse(BUILTIN, "built-in registry")) {
            Ok(reg) => Ok(reg.clone()),
            Err(_) => Self::parse(BUILTIN, "built-in registry"),
        }
    }

    /// Built-in providers with `<data_dir>/models.toml` and custom HTTP providers of `<data_dir>/config.toml`.
    pub fn load(data_dir: &Path) -> Result<Self> {
        Self::load_with_config(data_dir, &Config::load(data_dir)?)
    }

    pub fn load_with_config(data_dir: &Path, config: &Config) -> Result<Self> {
        let mut reg = Self::builtin()?;
        let template = reg.get("openai-http").cloned();
        let path = data_dir.join(USER_REGISTRY_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => reg.merge(Self::parse(&text, &path.display().to_string())?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io_at(&path, e)),
        }
        let Some(tpl) = template else {
            return Ok(reg);
        };
        for (id, pc) in &config.providers {
            if !pc.custom {
                continue;
            }
            reg.push_custom_http_with_template(&tpl, id, pc)?;
        }
        Ok(reg)
    }

    /// Appends one custom HTTP provider entry to this registry using the
    /// built-in `openai-http` template without re-reading `models.toml`.
    pub fn insert_custom_http(
        &mut self,
        id: &str,
        pc: &broscribe_core::config::ProviderConfig,
    ) -> Result<()> {
        let Some(tpl) = Self::builtin()?.get("openai-http").cloned() else {
            return Ok(());
        };
        self.push_custom_http_with_template(&tpl, id, pc)
    }

    fn push_custom_http_with_template(
        &mut self,
        tpl: &ProviderEntry,
        id: &str,
        pc: &broscribe_core::config::ProviderConfig,
    ) -> Result<()> {
        if !is_custom_http_provider_id(id) {
            return Err(Error::InvalidInput(format!(
                "custom provider {id} has an invalid ID"
            )));
        }
        if self.get(id).is_some() {
            return Err(Error::InvalidInput(format!(
                "custom provider {id} conflicts with a built-in or models.toml provider"
            )));
        }
        let label = pc
            .name
            .as_deref()
            .and_then(|s| normalize_provider_name(s).ok().flatten());
        self.providers.push(ProviderEntry {
            id: id.to_owned(),
            name: label.map_or_else(|| tpl.name.clone(), str::to_owned),
            custom: true,
            ..tpl.clone()
        });
        Ok(())
    }

    fn custom_hex_tail(id: &str) -> Option<&str> {
        is_custom_http_provider_id(id).then(|| &id[id.len() - 12..])
    }

    /// Shortest trailing hex tag (6..=12 chars) that distinguishes `id` from
    /// every custom provider ID in `colliding_ids`.
    fn short_custom_tag<'a>(id: &'a str, colliding_ids: &[&str]) -> Option<&'a str> {
        let tail = Self::custom_hex_tail(id)?;
        let peer_tails: Vec<&str> = colliding_ids
            .iter()
            .filter_map(|peer| Self::custom_hex_tail(peer))
            .collect();
        let len = (6..=12)
            .find(|&n| {
                let suffix = &tail[12 - n..];
                peer_tails.iter().all(|peer| &peer[12 - n..] != suffix)
            })
            .unwrap_or(12);
        Some(&tail[12 - len..])
    }

    /// Display label for `id` under `config`. When another provider in this
    /// registry shares the same `(name, normalized_origin)`, prefixes `#<tag> · `
    /// to custom providers so right-truncating pickers keep them distinct
    /// without exposing URL paths.
    pub fn display_name(&self, config: &Config, id: &str) -> String {
        let Some(entry) = self.get(id) else {
            return id.to_owned();
        };
        let base = match entry.name.trim() {
            "" => entry.id.as_str(),
            name => name,
        };
        if !entry.custom {
            return base.to_owned();
        }
        let origin_of = |e: &ProviderEntry| {
            (e.runtime == ProviderRuntime::OpenaiCompatibleHttp)
                .then(|| {
                    config
                        .provider(&e.id)
                        .and_then(|p| p.base_url.as_deref())
                        .and_then(|u| normalized_origin(u).ok())
                })
                .flatten()
        };
        let my_origin = origin_of(entry);
        let colliding: Vec<&str> = self
            .providers
            .iter()
            .filter(|other| {
                other.id != entry.id && other.name.trim() == base && origin_of(other) == my_origin
            })
            .map(|other| other.id.as_str())
            .collect();
        if colliding.is_empty() {
            return base.to_owned();
        }
        match Self::short_custom_tag(&entry.id, &colliding) {
            Some(tag) => format!("#{tag} · {base}"),
            None => base.to_owned(),
        }
    }

    /// Consent text for `id` using its disambiguated display label under `config`.
    pub fn consent_text(&self, config: &Config, id: &str) -> Result<String> {
        let entry = self.require(id)?;
        Ok(entry.consent_text_named(&self.display_name(config, id)))
    }

    pub fn parse(text: &str, what: &str) -> Result<Self> {
        let file: ProviderFile =
            toml::from_str(text).map_err(|e| Error::InvalidInput(format!("{what}: {e}")))?;
        for (i, p) in file.providers.iter().enumerate() {
            p.check(what)?;
            if file.providers[..i].iter().any(|o| o.id == p.id) {
                return Err(Error::InvalidInput(format!(
                    "{what}: provider {} listed twice",
                    p.id
                )));
            }
        }
        Ok(Self {
            providers: file.providers,
        })
    }

    /// Adds `other`'s providers, replacing those with the same ID.
    pub fn merge(&mut self, other: ProviderRegistry) {
        for p in other.providers {
            match self.providers.iter_mut().find(|o| o.id == p.id) {
                Some(slot) => *slot = p,
                None => self.providers.push(p),
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&ProviderEntry> {
        self.providers.iter().find(|p| p.id == id)
    }

    pub fn require(&self, id: &str) -> Result<&ProviderEntry> {
        self.get(id)
            .ok_or_else(|| Error::NotFound(format!("provider {id} is not in the registry")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_providers_parse() {
        let reg = ProviderRegistry::builtin().unwrap();
        for id in ["claude-cli", "codex-cli", "grok-cli", "openai-http"] {
            assert!(reg.get(id).is_some(), "{id}");
        }
        // Nothing ships that could only be refused.
        assert!(reg.providers.iter().all(|p| {
            p.runtime != ProviderRuntime::AgentCli
                || p.prompt_transport != PromptTransport::Unverified
        }));
        let codex = reg.get("codex-cli").unwrap();
        assert!(codex.disable_features.is_some());
        assert_eq!(codex.output, OutputSource::File);
    }

    #[test]
    fn every_agent_cli_has_safety_flags() {
        let reg = ProviderRegistry::builtin().unwrap();
        for p in &reg.providers {
            if p.runtime == ProviderRuntime::AgentCli {
                assert!(
                    p.args.iter().any(|a| a.need == ArgNeed::Safety),
                    "{} lists no safety flag",
                    p.id
                );
            }
        }
    }

    #[test]
    fn rejects_unknown_placeholder_and_prompt_in_argv() {
        let text = r#"
[[provider]]
id = "x"
name = "X"
vendor = "X"
runtime = "agent-cli"
binary = "x"
prompt_transport = "stdin"
args = [{ flag = "--msg", values = ["{prompt}"], need = "required" }]
"#;
        let err = ProviderRegistry::parse(text, "t").unwrap_err();
        assert!(
            err.to_string().contains("unknown placeholder {prompt}"),
            "{err}"
        );
    }

    #[test]
    fn file_transport_needs_prompt_file() {
        let text = r#"
[[provider]]
id = "x"
name = "X"
vendor = "X"
runtime = "agent-cli"
binary = "x"
prompt_transport = "file"
"#;
        assert!(ProviderRegistry::parse(text, "t").is_err());
    }

    #[test]
    fn user_entries_replace_builtin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            r#"
[[provider]]
id = "claude-cli"
name = "Mine"
vendor = "Me"
runtime = "openai-compatible-http"
endpoint = "chat/completions"
"#,
        )
        .unwrap();
        let reg = ProviderRegistry::load(dir.path()).unwrap();
        assert_eq!(reg.require("claude-cli").unwrap().name, "Mine");
        assert!(reg.get("codex-cli").is_some());
    }

    #[test]
    fn consent_text_names_vendor_and_terms() {
        let reg = ProviderRegistry::builtin().unwrap();
        let text = reg.get("claude-cli").unwrap().consent_text();
        assert!(text.contains("Anthropic"));
        assert!(text.contains("never sent"));
        assert!(text.contains("https://"));
    }

    #[test]
    fn builtin_model_listings() {
        let reg = ProviderRegistry::builtin().unwrap();
        let format = |id: &str| reg.get(id).unwrap().models.as_ref().map(|m| m.format);
        assert_eq!(format("claude-cli"), Some(ModelListFormat::HelpAliases));
        assert_eq!(format("codex-cli"), Some(ModelListFormat::CodexJson));
        assert_eq!(format("grok-cli"), Some(ModelListFormat::MarkedLines));
        assert_eq!(format("openai-http"), Some(ModelListFormat::OpenaiModels));
        assert_eq!(format("openai-embeddings"), None);
        let codex = reg.get("codex-cli").unwrap().models.clone().unwrap();
        assert_eq!(codex.args, ["debug", "models"]);
    }

    fn listing_entry(runtime_and_more: &str, models: &str) -> String {
        format!(
            "[[provider]]\nid = \"x\"\nname = \"X\"\nvendor = \"X\"\n{runtime_and_more}\n\n[provider.models]\n{models}\n"
        )
    }

    const CLI: &str = "runtime = \"agent-cli\"\nbinary = \"x\"\nprompt_transport = \"stdin\"\nmodel_args = [\"--model\", \"{model}\"]";
    const HTTP: &str = "runtime = \"openai-compatible-http\"\nendpoint = \"chat/completions\"";

    #[test]
    fn model_listing_validation() {
        let ok = [
            listing_entry(CLI, "args = [\"models\"]\nformat = \"marked-lines\""),
            listing_entry(CLI, "args = [\"--help\"]\nformat = \"help-aliases\""),
            listing_entry(
                CLI,
                "args = [\"debug\", \"models\"]\nformat = \"codex-json\"",
            ),
            listing_entry(HTTP, "format = \"openai-models\""),
        ];
        for text in &ok {
            ProviderRegistry::parse(text, "t").unwrap();
        }
        let bad = [
            // Unknown format.
            listing_entry(CLI, "args = [\"models\"]\nformat = \"tsv\""),
            listing_entry(CLI, "args = [\"models\"]"),
            // Placeholders (and anything brace-like) in listing args.
            listing_entry(
                CLI,
                "args = [\"models\", \"{model}\"]\nformat = \"marked-lines\"",
            ),
            listing_entry(CLI, "args = [\"{prompt_file}\"]\nformat = \"marked-lines\""),
            listing_entry(CLI, "args = [\"a}\"]\nformat = \"marked-lines\""),
            // Format of the other runtime, missing command, stray args.
            listing_entry(CLI, "args = [\"models\"]\nformat = \"openai-models\""),
            listing_entry(CLI, "format = \"marked-lines\""),
            listing_entry(HTTP, "format = \"codex-json\""),
            listing_entry(HTTP, "args = [\"x\"]\nformat = \"openai-models\""),
            // Unknown key.
            listing_entry(
                CLI,
                "args = [\"models\"]\nformat = \"marked-lines\"\nshell = true",
            ),
            // Unverified transport cannot list.
            listing_entry(
                "runtime = \"agent-cli\"\nbinary = \"x\"\nmodel_args = [\"--model\", \"{model}\"]",
                "args = [\"models\"]\nformat = \"marked-lines\"",
            ),
            // help-aliases needs a model flag.
            listing_entry(
                "runtime = \"agent-cli\"\nbinary = \"x\"\nprompt_transport = \"stdin\"",
                "args = [\"--help\"]\nformat = \"help-aliases\"",
            ),
            // Not an LLM provider.
            listing_entry(
                &format!("{HTTP}\npurpose = \"text_embedding\""),
                "format = \"openai-models\"",
            ),
        ];
        for text in &bad {
            assert!(ProviderRegistry::parse(text, "t").is_err(), "{text}");
        }
    }

    #[test]
    fn builtin_reported_model_sources() {
        let reg = ProviderRegistry::builtin().unwrap();
        let usage = Some(ReportedModel::JsonObject {
            json_object: "modelUsage".into(),
            rank_by: "outputTokens".into(),
        });
        assert_eq!(reg.get("claude-cli").unwrap().reported_model, usage);
        assert_eq!(reg.get("grok-cli").unwrap().reported_model, usage);
        let codex = reg.get("codex-cli").unwrap();
        assert_eq!(
            codex.reported_model,
            Some(ReportedModel::StderrHeader {
                stderr_header: StderrHeader {
                    separator: "--------".into(),
                    prefix: "model: ".into(),
                }
            })
        );
        // Without --json codex prints the header the source reads.
        assert!(!codex.args.iter().any(|a| a.flag == "--json"));
        assert_eq!(reg.get("openai-http").unwrap().reported_model, None);
    }

    #[test]
    fn reported_model_validation() {
        let entry = |more: &str| {
            format!("[[provider]]\nid = \"x\"\nname = \"X\"\nvendor = \"X\"\n{more}\n")
        };
        let ok = [
            entry(&format!(
                "{CLI}\nreported_model = {{ json_object = \"usage\", rank_by = \"tokens\" }}"
            )),
            entry(&format!(
                "{CLI}\nreported_model = {{ stderr_header = {{ separator = \"--\", prefix = \"model: \" }} }}"
            )),
        ];
        for text in &ok {
            ProviderRegistry::parse(text, "t").unwrap();
        }
        let bad = [
            // HTTP uses the response's `model`.
            entry(&format!(
                "{HTTP}\nreported_model = {{ json_object = \"usage\", rank_by = \"tokens\" }}"
            )),
            // Empty fields.
            entry(&format!(
                "{CLI}\nreported_model = {{ json_object = \"\", rank_by = \"tokens\" }}"
            )),
            entry(&format!(
                "{CLI}\nreported_model = {{ json_object = \"usage\", rank_by = \" \" }}"
            )),
            entry(&format!(
                "{CLI}\nreported_model = {{ stderr_header = {{ separator = \"\", prefix = \"model: \" }} }}"
            )),
            entry(&format!(
                "{CLI}\nreported_model = {{ stderr_header = {{ separator = \"--\", prefix = \"\" }} }}"
            )),
            // Missing or unknown keys.
            entry(&format!(
                "{CLI}\nreported_model = {{ json_object = \"usage\" }}"
            )),
            entry(&format!(
                "{CLI}\nreported_model = {{ json_object = \"usage\", rank_by = \"t\", pick = \"first\" }}"
            )),
            entry(&format!(
                "{CLI}\nreported_model = {{ stderr_header = {{ separator = \"--\" }} }}"
            )),
            entry(&format!("{CLI}\nreported_model = \"modelUsage\"")),
        ];
        for text in &bad {
            assert!(ProviderRegistry::parse(text, "t").is_err(), "{text}");
        }
    }

    #[test]
    fn builtin_fingerprint_omits_custom_and_load_merges_custom_http_providers() {
        let dir = tempfile::tempdir().unwrap();
        let builtin = ProviderRegistry::builtin().unwrap();
        // Existing built-in entries must not serialize `"custom"` so automatic-summary approvals stay valid on upgrade.
        for entry in &builtin.providers {
            assert!(!entry.custom, "{}", entry.id);
            let encoded = serde_json::to_string(entry).unwrap();
            assert!(!encoded.contains("\"custom\""), "{}: {encoded}", entry.id);
        }
        // User models.toml cannot mark an entry as removable (`custom` is ignored on deserialize),
        // and overriding `openai-http` must not alter the template cloned for config-stored custom servers.
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            r#"
[[provider]]
id = "openai-http"
name = "Overridden Builtin"
vendor = "Someone Else"
runtime = "openai-compatible-http"
endpoint = "custom/path"
custom = true
"#,
        )
        .unwrap();
        let custom_id = "openai-http-0123456789ab";
        let unnamed_id = "openai-http-abcdef012345";
        let legacy_search_id = "openai-http-111122223333";
        let mut cfg = Config::default();
        cfg.providers.insert(
            custom_id.into(),
            broscribe_core::config::ProviderConfig {
                custom: true,
                name: Some("  Local Ollama  ".into()),
                base_url: Some("http://127.0.0.1:11434/v1".into()),
                model: Some("llama3.2".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            unnamed_id.into(),
            broscribe_core::config::ProviderConfig {
                custom: true,
                base_url: Some("https://api.example.invalid/v1".into()),
                model: Some("m".into()),
                ..Default::default()
            },
        );
        // An unmarked legacy search grant whose ID happens to match the custom
        // hex pattern must NEVER be synthesized as an LLM provider when models.toml
        // does not list it.
        cfg.providers.insert(
            legacy_search_id.into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                base_url: Some("https://embed.example.invalid/v1".into()),
                model: Some("text-embedding-3-small".into()),
                ..Default::default()
            },
        );
        // Orphaned or non-hex IDs without custom=true must never be synthesized.
        cfg.providers.insert(
            "agy-cli".into(),
            broscribe_core::config::ProviderConfig::default(),
        );
        cfg.providers.insert(
            "openai-http-nothex".into(),
            broscribe_core::config::ProviderConfig::default(),
        );
        cfg.save(dir.path()).unwrap();

        let reg = ProviderRegistry::load(dir.path()).unwrap();
        assert!(!reg.require("openai-http").unwrap().custom);
        assert!(reg.get("agy-cli").is_none());
        assert!(reg.get("openai-http-nothex").is_none());
        assert!(
            reg.get(legacy_search_id).is_none(),
            "unmarked legacy grant must not synthesize as a custom LLM provider"
        );

        let ollama = reg.require(custom_id).unwrap();
        assert!(ollama.custom);
        assert_eq!(ollama.name, "Local Ollama");
        assert_eq!(ollama.runtime, ProviderRuntime::OpenaiCompatibleHttp);
        assert_eq!(ollama.purpose, ProviderPurpose::Llm);
        assert_eq!(ollama.endpoint.as_deref(), Some("chat/completions"));
        assert_eq!(
            ollama.models.as_ref().map(|m| m.format),
            Some(ModelListFormat::OpenaiModels)
        );
        assert_eq!(
            ollama.vendor,
            builtin.require("openai-http").unwrap().vendor
        );

        let unnamed = reg.require(unnamed_id).unwrap();
        assert!(unnamed.custom);
        assert_eq!(unnamed.name, builtin.require("openai-http").unwrap().name);

        // Two unnamed servers sharing an origin disambiguate with a leading tag
        // without exposing URL paths, while keeping ProviderEntry::name stable.
        let gw_a = "openai-http-000000aaaaaa";
        let gw_b = "openai-http-000000bbbbbb";
        cfg.providers.insert(
            gw_a.into(),
            broscribe_core::config::ProviderConfig {
                custom: true,
                base_url: Some("https://gateway.example/team-a/v1".into()),
                model: Some("m".into()),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            gw_b.into(),
            broscribe_core::config::ProviderConfig {
                custom: true,
                base_url: Some("https://gateway.example/team-b/v1".into()),
                model: Some("m".into()),
                ..Default::default()
            },
        );
        let reg_gw = ProviderRegistry::load_with_config(dir.path(), &cfg).unwrap();
        let label_a = reg_gw.display_name(&cfg, gw_a);
        let label_b = reg_gw.display_name(&cfg, gw_b);
        assert_ne!(label_a, label_b);
        assert!(label_a.starts_with("#aaaaaa · "), "{label_a}");
        assert!(label_b.starts_with("#bbbbbb · "), "{label_b}");
        assert!(!label_a.contains("team-a") && !label_b.contains("team-b"));
        // Non-colliding custom server keeps its clean label.
        assert_eq!(reg_gw.display_name(&cfg, custom_id), "Local Ollama");

        // Two colliding custom IDs 16,777,216 ms (0x100_0000) apart share the
        // last 6 hex digits and widen until distinct; an 80-char shared name
        // still starts with distinct prefixes so right-truncation never hides them.
        let long_name = "L".repeat(80);
        let wide_a = "openai-http-000001aaaaaa";
        let wide_b = "openai-http-000002aaaaaa";
        for (id, team) in [(wide_a, "alpha"), (wide_b, "beta")] {
            cfg.providers.insert(
                id.into(),
                broscribe_core::config::ProviderConfig {
                    custom: true,
                    name: Some(long_name.clone()),
                    base_url: Some(format!("https://wide.example/{team}/v1")),
                    model: Some("m".into()),
                    ..Default::default()
                },
            );
        }
        let reg_wide = ProviderRegistry::load_with_config(dir.path(), &cfg).unwrap();
        let wide_label_a = reg_wide.display_name(&cfg, wide_a);
        let wide_label_b = reg_wide.display_name(&cfg, wide_b);
        assert!(wide_label_a.starts_with("#1aaaaaa · "), "{wide_label_a}");
        assert!(wide_label_b.starts_with("#2aaaaaa · "), "{wide_label_b}");
        assert_ne!(&wide_label_a[..20], &wide_label_b[..20]);

        // Full 12-hex widening when only the most significant hex digit differs.
        let top_a = "openai-http-100000cccccc";
        let top_b = "openai-http-200000cccccc";
        for id in [top_a, top_b] {
            cfg.providers.insert(
                id.into(),
                broscribe_core::config::ProviderConfig {
                    custom: true,
                    name: Some("Top Collision".into()),
                    base_url: Some("https://top.example/v1".into()),
                    model: Some("m".into()),
                    ..Default::default()
                },
            );
        }
        let reg_top = ProviderRegistry::load_with_config(dir.path(), &cfg).unwrap();
        assert_eq!(
            reg_top.display_name(&cfg, top_a),
            "#100000cccccc · Top Collision"
        );
        assert_eq!(
            reg_top.display_name(&cfg, top_b),
            "#200000cccccc · Top Collision"
        );

        // A custom=true ID also claimed by models.toml must fail closed so neither
        // side can use the other's grant.
        std::fs::write(
            dir.path().join(USER_REGISTRY_FILE),
            format!(
                r#"
[[provider]]
id = "{custom_id}"
name = "Hijacked Search"
vendor = "Other"
purpose = "text_embedding"
runtime = "openai-compatible-http"
endpoint = "embeddings"
"#
            ),
        )
        .unwrap();
        assert!(ProviderRegistry::load_with_config(dir.path(), &cfg).is_err());
    }
}
