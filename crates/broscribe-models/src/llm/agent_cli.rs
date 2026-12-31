//! `agent-cli` runtime: an installed agent CLI in its non-interactive mode
//! under the user's own login (design §8.4). The prompt goes on stdin or in a
//! 0600 file, never in argv.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use broscribe_core::config::{ProviderConfig, validate_model_name};
use broscribe_core::{Error, Result};
use serde_json::Value;

use super::budget::{DEFAULT_CONSERVATIVE_CONTEXT_TOKENS, schema_overhead_tokens};
use super::detect::{Detection, SearchPaths, agent_child_path, detect};
use super::json::{
    DictationReply, check_dictation_failure, parse_dictation_json, parse_json_text,
    unwrap_dictation_envelope, unwrap_envelope,
};
use super::process::{
    DispatchBudget, MAX_STDOUT, PromptApproval, RunSpec, Sandbox, child_env, run_authorized,
};
use super::registry::{
    OutputSource, PromptTransport, ProviderEntry, ProviderRuntime, ReportedModel, StderrHeader,
};
use super::reply::check_reply;
use super::{Completion, LlmProvider};
use crate::execution::ExecutionContext;
use crate::outbound::{OutboundProvider, RequestScope};

const PROMPT_FILE: &str = "prompt.txt";
const SCHEMA_FILE: &str = "schema.json";
const OUTPUT_FILE: &str = "output.json";

#[derive(Debug)]
pub struct AgentCliProvider {
    entry: ProviderEntry,
    detection: Detection,
    binary: PathBuf,
    /// Added to every call's `PATH` ([`agent_child_path`]), as for the probes.
    child_path: Vec<PathBuf>,
    model: Option<String>,
    /// Contains every call's process tree.
    execution: ExecutionContext,
    outbound: Option<OutboundProvider>,
    /// Optional per-run adaptive dispatch context cap (0 = unset -> conservative default).
    dispatch_limit: AtomicUsize,
}

impl AgentCliProvider {
    /// Detects the CLI (probes contained by `execution`, a usable detection
    /// reused) and builds the provider; see [`Self::from_detection`].
    pub(super) fn new(
        entry: &ProviderEntry,
        config: &ProviderConfig,
        search: &SearchPaths,
        model: Option<&str>,
        execution: &ExecutionContext,
    ) -> Result<Self> {
        check_consent(entry, config)?;
        model.map(validate_model_name).transpose()?;
        let detection = detect(entry, search, execution);
        Self::from_detection(entry, config, detection, search, model, execution)
    }

    /// Refuses unless the provider is enabled with consent (defence in depth;
    /// the pipeline checks first), its prompt transport is verified and the
    /// detection found every required and safety flag. `model` is chosen for
    /// this run and replaces the configured one; either must pass
    /// [`validate_model_name`], and a chosen one is refused when the CLI's
    /// model flag was not detected (never silently dropped). Every call runs
    /// as a tree contained by `execution`, with the CLI's folder and the
    /// dirs of `search` (the detection's) on its `PATH`.
    fn from_detection(
        entry: &ProviderEntry,
        config: &ProviderConfig,
        detection: Detection,
        search: &SearchPaths,
        model: Option<&str>,
        execution: &ExecutionContext,
    ) -> Result<Self> {
        check_consent(entry, config)?;
        if entry.runtime != ProviderRuntime::AgentCli {
            return Err(Error::InvalidInput(format!(
                "provider {} is not an agent CLI",
                entry.id
            )));
        }
        entry.require_llm()?;
        if entry.prompt_transport == PromptTransport::Unverified {
            return Err(Error::Unsupported(format!(
                "provider {} is refused: no verified way to pass the prompt outside the command line and turn tools off",
                entry.id
            )));
        }
        if detection.provider != entry.id {
            return Err(Error::Internal(format!(
                "detection of {} used for {}",
                detection.provider, entry.id
            )));
        }
        if !detection.status.usable() {
            return Err(Error::Unsupported(format!(
                "provider {} is refused: {}",
                entry.id,
                detection.reasons.join("; ")
            )));
        }
        let binary = detection
            .path
            .clone()
            .ok_or_else(|| Error::Internal(format!("{}: detection without a path", entry.id)))?;
        let model = match model {
            Some(m) => {
                validate_model_name(m)?;
                if entry.model_args.is_empty() || !detection.model_args_supported {
                    return Err(Error::Unsupported(format!(
                        "provider {} cannot be given a model: {}",
                        entry.id,
                        match entry.model_args.first() {
                            Some(flag) => format!("its help does not list {flag}"),
                            None => "the registry lists no model flag".to_owned(),
                        }
                    )));
                }
                Some(m.to_owned())
            }
            // A configured model the CLI cannot be told about is neither
            // passed nor recorded; one it can is checked like a chosen one.
            None => match config.model.as_deref().filter(|m| !m.trim().is_empty()) {
                Some(m) if detection.model_args_supported => {
                    validate_model_name(m)?;
                    Some(m.to_owned())
                }
                _ => None,
            },
        };
        Ok(Self {
            entry: entry.clone(),
            detection,
            child_path: agent_child_path(&binary, search),
            binary,
            model,
            execution: execution.clone(),
            outbound: None,
            dispatch_limit: AtomicUsize::new(0),
        })
    }

    pub(super) fn with_outbound(mut self, outbound: OutboundProvider) -> Self {
        self.outbound = Some(outbound);
        self
    }

    pub fn detection(&self) -> &Detection {
        &self.detection
    }

    /// The argument list for one call; `files` gives the paths of the
    /// placeholders that name files.
    fn argv(&self, files: &CallFiles, schema_json: &str, timeout: Duration) -> Vec<String> {
        // Only scan the template. A model name or path can itself contain braces.
        let subst = |template: &str| {
            let mut value = String::with_capacity(template.len());
            for part in template.split_inclusive('}') {
                let Some(start) = part.find('{') else {
                    value.push_str(part);
                    continue;
                };
                let (literal, token) = part.split_at(start);
                value.push_str(literal);
                match token {
                    "{schema_file}" => value.push_str(&files.schema.to_string_lossy()),
                    "{prompt_file}" => value.push_str(&files.prompt.to_string_lossy()),
                    "{output_file}" => value.push_str(&files.output.to_string_lossy()),
                    "{timeout_s}" => value.push_str(&timeout.as_secs().to_string()),
                    "{model}" => value.push_str(self.model.as_deref().unwrap_or_default()),
                    "{schema}" => value.push_str(schema_json),
                    _ => value.push_str(token),
                }
            }
            value
        };
        let mut argv: Vec<String> = self.entry.subcommand.clone();
        if let Some(sw) = &self.entry.disable_features {
            for f in &self.detection.disabled_features {
                argv.push(sw.flag.clone());
                argv.push(f.clone());
            }
        }
        for arg in &self.detection.args {
            argv.push(arg.flag.clone());
            argv.extend(arg.values.iter().map(|v| subst(v)));
        }
        if self.model.is_some() && self.detection.model_args_supported {
            argv.extend(self.entry.model_args.iter().map(|v| subst(v)));
        }
        argv.extend(self.entry.trailing_args.iter().map(|v| subst(v)));
        argv
    }

    fn call(
        &self,
        prompt: &str,
        schema: &Value,
        timeout: Duration,
        scope: Option<&RequestScope<'_>>,
    ) -> Result<Completion> {
        if let Some(scope) = scope {
            scope.check_cancelled()?;
        }
        let id = &self.entry.id;
        let sandbox = Sandbox::new()?;
        let schema_json = serde_json::to_string(schema)
            .map_err(|e| Error::Internal(format!("serialising the schema: {e}")))?;
        let files = CallFiles {
            schema: sandbox.path().join(SCHEMA_FILE),
            prompt: sandbox.path().join(PROMPT_FILE),
            output: sandbox.path().join(OUTPUT_FILE),
        };
        let argv = self.argv(&files, &schema_json, timeout);
        let uses = |p: &Path| argv.iter().any(|a| a.contains(&*p.to_string_lossy()));
        // Detection and model selection can omit otherwise valid file arguments.
        if self.entry.prompt_transport == PromptTransport::File && !uses(&files.prompt) {
            return Err(Error::Unsupported(format!(
                "{id}: missing prompt file argument"
            )));
        }
        if self.entry.output == OutputSource::File && !uses(&files.output) {
            return Err(Error::Unsupported(format!(
                "{id}: missing output file argument"
            )));
        }
        if uses(&files.schema) {
            sandbox.write_private(SCHEMA_FILE, schema_json.as_bytes())?;
        }
        if self.entry.prompt_transport == PromptTransport::File {
            sandbox.write_private(PROMPT_FILE, prompt.as_bytes())?;
        }
        if self.entry.output == OutputSource::File {
            // Pre-created so the reply lands in a 0600 file.
            sandbox.write_private(OUTPUT_FILE, b"")?;
        }
        // The registry has no prompt placeholder; this guards user entries
        // and future edits all the same.
        // (Short prompts could match schema text by chance.)
        if prompt.trim().len() >= 32 && argv.iter().any(|a| a.contains(prompt)) {
            return Err(Error::Internal(format!(
                "{id}: refusing to put the prompt in argv"
            )));
        }
        let env = child_env(std::env::vars_os(), &self.child_path);
        let budget = matches!(scope, Some(RequestScope::Transcript { .. })).then(|| {
            let cap = self.context_capacity();
            let known = cap.effective_tokens();
            let base = known.unwrap_or(DEFAULT_CONSERVATIVE_CONTEXT_TOKENS);
            let override_limit = self.dispatch_limit.load(Ordering::Relaxed);
            let limit_tokens = if override_limit > 0 {
                override_limit.min(base)
            } else {
                base
            };
            DispatchBudget {
                provider_id: id,
                limit_tokens,
                known_tokens: known,
                max_output_tokens: cap.max_output_tokens,
                prompt,
                schema_tokens: schema_overhead_tokens(schema),
            }
        });
        let output = |stdout: &[u8]| match self.entry.output {
            OutputSource::Stdout => Ok(String::from_utf8_lossy(stdout).into_owned()),
            OutputSource::File => read_capped(&files.output),
        };
        let dictation = matches!(scope, Some(RequestScope::Dictation { .. }));
        let dictation_output =
            |envelope, reply| unwrap_dictation_envelope(envelope, &self.entry.output_keys, reply);
        // A CLI can report an abnormal terminal status, a duplicate-key JSON
        // error, or an oversize reply file even if it exits early or stops
        // reading the prompt. Raw-output CLIs (empty `output_keys`) inspect
        // whole JSON objects only so plain logs or prose are never mistaken
        // for protocol signals. Never accept a success from either path.
        let inspect_terminal_text = |text: &str, allow_embedded: bool| -> Result<()> {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(());
            }
            let parsed = if allow_embedded {
                parse_json_text(trimmed)
            } else {
                super::json::parse_unique_json(trimmed).filter(Value::is_object)
            };
            if let Some(envelope) = parsed {
                if let Err(err) = check_cli_envelope_terminal(id, &envelope)
                    && err
                        .to_string()
                        .contains(super::budget::ABNORMAL_FINISH_MARKER)
                {
                    return Err(err);
                }
            } else if serde_json::from_str::<Value>(trimmed)
                .is_ok_and(|v| allow_embedded || v.is_object())
            {
                return Err(Error::Inference(format!(
                    "{id}: {}",
                    super::budget::ABNORMAL_FINISH_MARKER
                )));
            }
            Ok(())
        };
        let check_failure = |stdout: &[u8]| {
            if dictation && let Ok(text) = output(stdout) {
                check_dictation_failure(
                    parse_dictation_json(&text)
                        .and_then(|body| dictation_output(body, DictationReply::TransportError)),
                )?;
            }
            if !matches!(scope, Some(RequestScope::Transcript { .. })) {
                return Ok(());
            }
            if self.entry.output == OutputSource::File
                && std::fs::metadata(&files.output).is_ok_and(|meta| meta.len() > MAX_STDOUT as u64)
            {
                return Err(Error::Inference(format!(
                    "{REPLY_FILE_TOO_LARGE}{} MiB",
                    MAX_STDOUT >> 20
                )));
            }
            let has_keys = !self.entry.output_keys.is_empty();
            match output(stdout) {
                Ok(text) => inspect_terminal_text(&text, has_keys)?,
                Err(err) if err.to_string().contains(REPLY_FILE_TOO_LARGE) => return Err(err),
                Err(_) => {}
            }
            if self.entry.output == OutputSource::File {
                let stdout_text = String::from_utf8_lossy(stdout);
                inspect_terminal_text(&stdout_text, false)?;
            }
            Ok(())
        };
        let out = run_authorized(
            &RunSpec {
                program: &self.binary,
                args: &argv,
                cwd: sandbox.path(),
                env: &env,
                stdin: (self.entry.prompt_transport == PromptTransport::Stdin)
                    .then_some(prompt.as_bytes()),
                timeout,
            },
            &self.execution,
            &PromptApproval {
                provider: self.outbound.as_ref(),
                model: self.model.as_deref(),
                scope,
                prompt_file: (self.entry.prompt_transport == PromptTransport::File)
                    .then_some(&files.prompt),
                budget,
            },
            check_failure,
        )?;
        // stderr may echo the prompt: report only its size.
        if !out.status.success() {
            check_failure(&out.stdout)?;
            return Err(Error::Inference(format!(
                "{id} failed ({}; {} bytes on stderr)",
                out.status, out.stderr_bytes
            )));
        }
        let transcript = matches!(scope, Some(RequestScope::Transcript { .. }));
        let text = match output(&out.stdout) {
            Ok(text) => text,
            Err(err) => {
                if transcript {
                    check_failure(&out.stdout)?;
                }
                return Err(err);
            }
        };
        let cleanup = sandbox.close();
        let envelope = if dictation {
            parse_dictation_json(&text)?
        } else {
            if !transcript && let Err(error) = cleanup {
                return Err(error);
            }
            match parse_json_text(&text) {
                Some(v) => v,
                None => {
                    if transcript {
                        if cleanup.is_err() {
                            inspect_terminal_text(&text, !self.entry.output_keys.is_empty())?;
                        }
                        if self.entry.output == OutputSource::File {
                            let stdout_text = String::from_utf8_lossy(&out.stdout);
                            inspect_terminal_text(&stdout_text, false)?;
                        }
                        cleanup?;
                    }
                    return Err(Error::Schema(format!("{id}: the reply is not JSON")));
                }
            }
        };
        if !dictation && (!self.entry.output_keys.is_empty() || transcript) {
            check_cli_envelope_terminal(id, &envelope)?;
        }
        if transcript && self.entry.output == OutputSource::File {
            let stdout_text = String::from_utf8_lossy(&out.stdout);
            inspect_terminal_text(&stdout_text, false)?;
        }
        let reported_error = self
            .entry
            .error_flag_key
            .as_ref()
            .is_some_and(|key| envelope.get(key) == Some(&Value::Bool(true)));
        if reported_error || cleanup.is_err() {
            if dictation {
                // A failed cleanup cannot turn a refusal into a retry or
                // leave an otherwise valid answer eligible for delivery.
                let reply = if reported_error {
                    DictationReply::TransportError
                } else {
                    DictationReply::Candidate
                };
                check_dictation_failure(dictation_output(envelope, reply))?;
            }
            cleanup?;
            return Err(Error::Inference(format!("{id} reported an error")));
        }
        let reported_model = match &self.entry.reported_model {
            None => None,
            Some(ReportedModel::JsonObject {
                json_object,
                rank_by,
            }) => reported_from_json(&envelope, json_object, rank_by),
            Some(ReportedModel::StderrHeader { stderr_header }) => {
                reported_from_stderr(&out.stderr_head, stderr_header)
            }
        };
        let mut reply = if dictation {
            dictation_output(envelope, DictationReply::Candidate)?
        } else {
            unwrap_envelope(envelope, &self.entry.output_keys, parse_json_text)
                .map_err(|e| Error::Schema(format!("{id}: {e}")))?
        };
        check_reply(&mut reply, schema).map_err(|e| Error::Schema(format!("{id}: {e}")))?;
        Ok(Completion {
            value: reply,
            reported_model,
        })
    }
}

/// Evaluates terminal/refusal/filter statuses on a non-dictation CLI JSON
/// envelope before generic `is_error` or non-zero exit fallbacks.
fn check_cli_envelope_terminal(id: &str, envelope: &Value) -> Result<()> {
    let explicit_refusal = super::budget::value_has_explicit_refusal(envelope)
        || super::budget::value_content_filtered(envelope)
        || super::budget::value_has_content_filter_error(envelope);
    super::budget::check_terminal_statuses(
        id,
        envelope.get("finish_reason"),
        &[envelope.get("stop_reason").and_then(Value::as_str)],
        explicit_refusal,
    )
}

/// A reported name, kept only when it is a valid model name.
fn valid_name(name: &str) -> Option<String> {
    validate_model_name(name).is_ok().then(|| name.to_owned())
}

/// [`ReportedModel::JsonObject`]: the only key of `envelope[object]`, or the
/// key whose `rank_by` number is strictly the largest; otherwise `None`.
/// Never depends on the map's key order.
pub(crate) fn reported_from_json(envelope: &Value, object: &str, rank_by: &str) -> Option<String> {
    let map = envelope.get(object)?.as_object()?;
    let mut keys = map.keys();
    let name = match (keys.next(), keys.next()) {
        (Some(only), None) => only,
        (Some(_), Some(_)) => {
            let mut best: Option<(&String, f64)> = None;
            let mut tied = false;
            for (key, usage) in map {
                let rank = usage.get(rank_by)?.as_f64()?;
                match best {
                    Some((_, top)) if rank < top => {}
                    Some((_, top)) if rank == top => tied = true,
                    _ => {
                        best = Some((key, rank));
                        tied = false;
                    }
                }
            }
            if tied {
                return None;
            }
            best?.0
        }
        _ => return None,
    };
    valid_name(name)
}

/// [`ReportedModel::StderrHeader`]: the first line starting with `prefix`
/// strictly between the first two lines equal to `separator`. Anything after
/// the second separator (e.g. a prompt echo) is never read; without a second
/// separator nothing is reported.
pub(crate) fn reported_from_stderr(stderr: &str, header: &StderrHeader) -> Option<String> {
    let is_sep = |line: &str| line.trim_end() == header.separator;
    let lines = stderr.lines().skip_while(|l| !is_sep(l)).skip(1);
    let mut found: Option<&str> = None;
    for line in lines {
        if is_sep(line) {
            return found.and_then(valid_name);
        }
        if found.is_none() {
            found = line.strip_prefix(header.prefix.as_str()).map(str::trim);
        }
    }
    None
}

struct CallFiles {
    schema: PathBuf,
    prompt: PathBuf,
    output: PathBuf,
}

/// Prefix of the inference error returned when a CLI reply file exceeds [`MAX_STDOUT`].
pub(super) const REPLY_FILE_TOO_LARGE: &str = "the reply file is larger than ";

/// Reads the reply file, refusing one over the stdout cap rather than
/// truncating it.
fn read_capped(path: &Path) -> Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| Error::io_at(path, e))?;
    let too_big = || Error::Inference(format!("{REPLY_FILE_TOO_LARGE}{} MiB", MAX_STDOUT >> 20));
    let len = file.metadata().map_err(|e| Error::io_at(path, e))?.len();
    if len > MAX_STDOUT as u64 {
        return Err(too_big());
    }
    let mut text = String::new();
    // The size can change after the check; never hold more than the cap.
    file.take(MAX_STDOUT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| Error::io_at(path, e))?;
    if text.len() > MAX_STDOUT {
        return Err(too_big());
    }
    Ok(text)
}

/// Enabled with a recorded consent, or refused.
pub fn check_consent(entry: &ProviderEntry, config: &ProviderConfig) -> Result<()> {
    if config.enabled && config.consented_at.is_some() {
        Ok(())
    } else {
        Err(Error::InvalidInput(format!(
            "provider {} is not enabled; enable it and accept its consent text first",
            entry.id
        )))
    }
}

impl LlmProvider for AgentCliProvider {
    fn id(&self) -> &str {
        &self.entry.id
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn word_list(&self) -> bool {
        (self.outbound.as_ref()).is_some_and(OutboundProvider::word_list)
    }

    fn word_list_tokens(&self, library: &broscribe_core::Library) -> usize {
        self.outbound
            .as_ref()
            .map_or(0, |outbound| outbound.word_list_tokens(library))
    }

    fn set_dispatch_context_limit(&self, limit_tokens: Option<usize>) {
        self.dispatch_limit
            .store(limit_tokens.unwrap_or(0), Ordering::Relaxed);
    }

    fn complete_json(&self, prompt: &str, schema: &Value, timeout: Duration) -> Result<Completion> {
        self.call(prompt, schema, timeout, None)
    }

    fn complete_scoped(
        &self,
        prompt: &str,
        schema: &Value,
        timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<Completion> {
        self.call(prompt, schema, timeout, Some(scope))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::llm::detect::Availability;
    use crate::llm::registry::ProviderRegistry;

    fn consented() -> ProviderConfig {
        ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            ..ProviderConfig::default()
        }
    }

    fn ctx() -> ExecutionContext {
        crate::execution::test_context().1
    }

    fn codex_detection(help_extra: &str) -> (ProviderEntry, Detection) {
        let reg = ProviderRegistry::builtin().unwrap();
        let codex = reg.get("codex-cli").unwrap().clone();
        let help: String = codex
            .args
            .iter()
            .map(|a| format!("  {} x\n", a.flag))
            .chain([format!("  --disable <FEATURE>\n{help_extra}")])
            .collect();
        let mut d = Detection {
            provider: codex.id.clone(),
            path: Some("/usr/bin/true".into()),
            version: None,
            status: Availability::Ready,
            reasons: vec![],
            not_applied: vec![],
            args: vec![],
            model_args_supported: true,
            disabled_features: vec![],
        };
        crate::llm::detect::apply_help(&codex, &help, &mut d);
        (codex, d)
    }

    fn codex_with_help(help_extra: &str, model: &str) -> AgentCliProvider {
        let (codex, d) = codex_detection(help_extra);
        let mut cfg = consented();
        cfg.model = Some(model.into());
        AgentCliProvider::from_detection(&codex, &cfg, d, &SearchPaths::default(), None, &ctx())
            .unwrap()
    }

    fn header() -> StderrHeader {
        StderrHeader {
            separator: "--------".into(),
            prefix: "model: ".into(),
        }
    }

    #[test]
    fn codex_features_and_argv_order() {
        let (codex, mut d) = codex_detection("  -m <MODEL>\n");
        crate::llm::detect::apply_features(
            &codex,
            "shell_tool stable true\napps stable true\n",
            &mut d,
        );
        let p = AgentCliProvider::from_detection(
            &codex,
            &consented(),
            d,
            &SearchPaths::default(),
            None,
            &ctx(),
        )
        .unwrap();
        let files = CallFiles {
            schema: "/t/schema.json".into(),
            prompt: "/t/prompt.txt".into(),
            output: "/t/output.json".into(),
        };
        let argv = p.argv(&files, "{}", Duration::from_secs(600));
        assert_eq!(argv[0], "exec");
        assert_eq!(
            &argv[1..5],
            ["--disable", "shell_tool", "--disable", "apps"]
        );
        assert!(argv.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        assert!(
            argv.windows(2)
                .any(|w| w == ["--output-schema", "/t/schema.json"])
        );
        assert!(argv.windows(2).any(|w| w == ["-o", "/t/output.json"]));
        assert_eq!(argv.last().unwrap(), "-");
    }

    #[test]
    fn chosen_model_needs_the_detected_flag() {
        let (codex, d) = codex_detection("");
        let err = AgentCliProvider::from_detection(
            &codex,
            &consented(),
            d,
            &SearchPaths::default(),
            Some("model-q7"),
            &ctx(),
        )
        .unwrap_err();
        assert_eq!(err.code(), "unsupported", "{err}");
        assert!(err.to_string().contains("-m"), "{err}");

        let (codex, d) = codex_detection("  -m <MODEL>\n");
        for bad in ["-m", "two words", "", "x\u{7}"] {
            let err = AgentCliProvider::from_detection(
                &codex,
                &consented(),
                d.clone(),
                &SearchPaths::default(),
                Some(bad),
                &ctx(),
            )
            .unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{bad:?}");
        }
        let mut no_flag = codex.clone();
        no_flag.model_args.clear();
        let err = AgentCliProvider::from_detection(
            &no_flag,
            &consented(),
            d,
            &SearchPaths::default(),
            Some("model-q7"),
            &ctx(),
        )
        .unwrap_err();
        assert_eq!(err.code(), "unsupported", "{err}");
    }

    #[test]
    fn model_args_only_when_detection_found_the_flag() {
        let files = CallFiles {
            schema: "/t/schema.json".into(),
            prompt: "/t/prompt.txt".into(),
            output: "/t/output.json".into(),
        };
        let supported = codex_with_help("  -m <MODEL>\n", "local-{schema}");
        assert!(supported.detection().model_args_supported);
        let argv = supported.argv(&files, "{}", Duration::from_secs(600));
        assert!(
            argv.windows(2).any(|w| w == ["-m", "local-{schema}"]),
            "{argv:?}"
        );
        assert_eq!(supported.model(), Some("local-{schema}"));

        let unsupported = codex_with_help("", "model-q7");
        assert!(!unsupported.detection().model_args_supported);
        assert!(
            unsupported
                .detection()
                .not_applied
                .contains(&"-m (model selection)".to_string())
        );
        let argv = unsupported.argv(&files, "{}", Duration::from_secs(600));
        assert!(
            !argv.iter().any(|a| a == "-m" || a.contains("model-q7")),
            "{argv:?}"
        );
        assert_eq!(
            unsupported.model(),
            None,
            "an unapplied model is not recorded"
        );
    }

    #[test]
    fn configured_model_is_validated_before_it_can_reach_argv() {
        let (codex, d) = codex_detection("  -m <MODEL>\n");
        for bad in ["--dangerously-bypass", "two words", "x\u{7}"] {
            let mut cfg = consented();
            cfg.model = Some(bad.into());
            let err = AgentCliProvider::from_detection(
                &codex,
                &cfg,
                d.clone(),
                &SearchPaths::default(),
                None,
                &ctx(),
            )
            .unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{bad:?}");
        }
        let mut cfg = consented();
        cfg.model = Some("model-q7".into());
        let p = AgentCliProvider::from_detection(
            &codex,
            &cfg,
            d,
            &SearchPaths::default(),
            None,
            &ctx(),
        )
        .unwrap();
        assert_eq!(p.model(), Some("model-q7"));
    }

    #[test]
    fn json_object_source_needs_one_key_or_a_strict_maximum() {
        let get = |v: Value| reported_from_json(&v, "modelUsage", "outputTokens");
        assert_eq!(
            get(json!({"modelUsage": {"model-q7": {"outputTokens": 3}}})).as_deref(),
            Some("model-q7")
        );
        // One key needs no rank.
        assert_eq!(
            get(json!({"modelUsage": {"model-q7": {}}})).as_deref(),
            Some("model-q7")
        );
        // Several keys: the strictly largest rank, wherever it is.
        assert_eq!(
            get(json!({"modelUsage": {
                "z-model": {"outputTokens": 5},
                "a-model": {"outputTokens": 9},
            }}))
            .as_deref(),
            Some("a-model")
        );
        assert_eq!(
            get(json!({"modelUsage": {
                "z-model": {"outputTokens": 90},
                "a-model": {"outputTokens": 9},
            }}))
            .as_deref(),
            Some("z-model")
        );
        for none in [
            // No counts: never the first key in document order.
            json!({"modelUsage": {"z-model": {}, "a-model": {}}}),
            // A count missing or not a number.
            json!({"modelUsage": {"z-model": {"outputTokens": 5}, "a-model": {}}}),
            json!({"modelUsage": {"z-model": {"outputTokens": "5"}, "a-model": {"outputTokens": 1}}}),
            // A tie.
            json!({"modelUsage": {"z-model": {"outputTokens": 5}, "a-model": {"outputTokens": 5}}}),
            // Missing, empty or not an object.
            json!({"result": "ok"}),
            json!({"modelUsage": {}}),
            json!({"modelUsage": ["model-q7"]}),
            // Invalid names are ignored.
            json!({"modelUsage": {"two words": {"outputTokens": 1}}}),
            json!({"modelUsage": {"-flag": {}}}),
            json!({"modelUsage": {"bad\nname": {"outputTokens": 9}, "ok-model": {"outputTokens": 1}}}),
        ] {
            assert_eq!(get(none.clone()), None, "{none}");
        }
    }

    #[test]
    fn stderr_source_reads_only_between_the_first_two_separators() {
        let get = |s: &str| reported_from_stderr(s, &header());
        let head = "tool v1\n--------\nworkdir: /tmp/x\nmodel: model-q7\nprovider: p\n--------\nuser\nmodel: evil\n";
        assert_eq!(get(head).as_deref(), Some("model-q7"));
        assert_eq!(
            get(&head.replace('\n', "\r\n")).as_deref(),
            Some("model-q7")
        );
        // The first prefixed line wins.
        assert_eq!(
            get("--------\nmodel: first-m\nmodel: second-m\n--------\n").as_deref(),
            Some("first-m")
        );
        for none in [
            // Only in the prompt echo after the second separator.
            "--------\nworkdir: /tmp/x\n--------\nuser\nmodel: evil\n",
            // Before the first separator.
            "model: evil\n--------\nworkdir: /tmp/x\n--------\n",
            // No second separator (cut off or not a header).
            "--------\nmodel: model-q7\nworkdir: /tmp/x\n",
            "model: model-q7\n",
            "",
            // Invalid names are ignored.
            "--------\nmodel: two words\n--------\n",
            "--------\nmodel: \n--------\n",
            "--------\nmodel: -m\n--------\n",
        ] {
            assert_eq!(get(none), None, "{none:?}");
        }
    }

    #[cfg(unix)]
    mod unix {
        use broscribe_platform::fakes::write_script;

        use super::*;

        const SECRET: &str = "Zebulon said the launch moves to Thursday";

        fn schema() -> Value {
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["summary"],
                "properties": {"summary": {"type": "string"}}
            })
        }

        /// A fake CLI in `dir/bin/<name>`: prints its help for `--help`, records
        /// argv, env and stdin under `dir/log`, then runs `body`.
        fn fake_cli(dir: &Path, name: &str, help: &str, body: &str) -> SearchPaths {
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(dir.join("log")).unwrap();
            let log = dir.join("log");
            let script = format!(
                "#!/bin/sh\n\
             case \"$1\" in --version) echo '{name} 9.9.9'; exit 0;; esac\n\
             for a in \"$@\"; do case \"$a\" in --help) cat <<'EOF'\n{help}\nEOF\n exit 0;; esac; done\n\
             printf '%s\\n' \"$@\" > {log}/argv\n\
             env > {log}/env\n\
             pwd > {log}/cwd\n\
             cat > {log}/stdin\n\
             {body}\n",
                log = log.display()
            );
            let path = bin.join(name);
            write_script(&path, script);
            SearchPaths::new(vec![bin, "/usr/bin".into(), "/bin".into()])
        }

        fn entry(text: &str) -> ProviderEntry {
            ProviderRegistry::parse(text, "test")
                .unwrap()
                .providers
                .remove(0)
        }

        const STDIN_ENTRY: &str = r#"
[[provider]]
id = "fake-cli"
name = "Fake"
vendor = "Nobody"
runtime = "agent-cli"
binary = "fakecli"
prompt_transport = "stdin"
output_keys = ["structured_output", "result"]
error_flag_key = "is_error"
model_args = ["--model", "{model}"]
args = [
  { flag = "-p", need = "required" },
  { flag = "--json-schema", values = ["{schema}"], need = "required" },
  { flag = "--tools", values = [""], need = "safety" },
  { flag = "--fancy", need = "optional" },
]
"#;
        const STDIN_HELP: &str = "  -p, --print\n  --json-schema <s>\n  --tools <t>\n  --model <m>";

        fn dictation_provider(
            dir: &Path,
            search: &SearchPaths,
            execution: &ExecutionContext,
        ) -> Box<dyn LlmProvider> {
            std::fs::write(dir.join(crate::registry::USER_REGISTRY_FILE), STDIN_ENTRY).unwrap();
            let registry = ProviderRegistry::load(dir).unwrap();
            let entry = registry.require("fake-cli").unwrap();
            let (config, ()) = broscribe_core::config::Config::update(dir, |config| {
                config.providers.insert(entry.id.clone(), consented());
                Ok(())
            })
            .unwrap();
            crate::llm::open_provider(
                entry,
                &config,
                search,
                None,
                None,
                execution,
                dir,
                crate::outbound::Selection::LlmProfile,
            )
            .unwrap()
        }

        fn dictation_schema() -> Value {
            json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
                "additionalProperties": false,
            })
        }

        #[test]
        fn dictation_rejects_duplicate_text_and_incomplete_cli_replies() {
            let schema = dictation_schema();
            let blocked = "dictation_reply_blocked";
            let cases = [
                (
                    r#"{"structured_output":{"text":"first","text":"second"}}"#,
                    0,
                    Some(blocked),
                ),
                (
                    r#"{"structured_output":"{\"text\":\"first\",\"text\":\"second\"}","result":{"text":"fallback"}}"#,
                    0,
                    Some(blocked),
                ),
                (r#"{"structured_output":{"text":"synthetic"}}"#, 0, None),
                (
                    r#"{"structured_output":"{\"text\":\"synthetic\"}"}"#,
                    0,
                    None,
                ),
                (
                    r#"{"stop_reason":"end_turn","refusal":null,"result":{"text":"synthetic"}}"#,
                    0,
                    None,
                ),
                (
                    r#"{"stop_reason":"max_tokens","structured_output":{"text":"partial"}}"#,
                    0,
                    Some(blocked),
                ),
                (
                    r#"{"finish_reason":"content_filter","result":"{\"text\":\"partial\"}"}"#,
                    0,
                    Some(blocked),
                ),
                (
                    r#"{"refusal":"private","result":{"text":"partial"}}"#,
                    0,
                    Some(blocked),
                ),
                (
                    r#"{"is_error":true,"result":"{\"refusal\":\"private\"}"}"#,
                    0,
                    Some(blocked),
                ),
                (
                    r#"{"result":"{\"text\":\"one\",\"text\":\"two\"}"}"#,
                    1,
                    Some(blocked),
                ),
                ("", 1, Some("inference")),
                ("private", 1, Some("inference")),
            ];
            for (i, (reply, exit, expected)) in cases.into_iter().enumerate() {
                let tmp = tempfile::tempdir().unwrap();
                let body = format!("printf '%s\\n' '{reply}'\nexit {exit}");
                let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, &body);
                let provider = dictation_provider(tmp.path(), &search, &ctx());
                if i == 0 {
                    let blocked = provider
                        .complete_scoped(
                            "Synthetic prompt.",
                            &schema,
                            Duration::from_secs(5),
                            &RequestScope::Dictation {
                                cancelled: None,
                                source: crate::outbound::DictationSource::Live(&|| false),
                            },
                        )
                        .unwrap_err();
                    assert_eq!(blocked.code(), "dictation_target_blocked");
                    assert!(!tmp.path().join("log/argv").exists());
                    assert!(!tmp.path().join("log/stdin").exists());
                }
                let result = provider.complete_scoped(
                    "Synthetic prompt.",
                    &schema,
                    Duration::from_secs(5),
                    &RequestScope::Dictation {
                        cancelled: None,
                        source: crate::outbound::DictationSource::Live(&|| true),
                    },
                );
                if let Some(code) = expected {
                    let error = result.unwrap_err();
                    assert_eq!(error.code(), code);
                    assert!(!error.to_string().contains("private"));
                } else {
                    assert_eq!(result.unwrap().value, json!({"text": "synthetic"}));
                }
            }
        }

        // Only byte counts cross the test boundary, including on failure.
        fn short_reader(
            dir: &Path,
            body: &str,
            execution: &ExecutionContext,
        ) -> Box<dyn LlmProvider> {
            write_script(
                &dir.join("fakecli"),
                format!(
                    "#!/bin/sh\ncase \"$1\" in --version) echo 'fakecli 9.9.9'; exit 0;; --help) echo '{STDIN_HELP}'; exit 0;; esac\n{body}\n"
                ),
            );
            let search = SearchPaths::new(vec![dir.into(), "/usr/bin".into(), "/bin".into()]);
            dictation_provider(dir, &search, execution)
        }

        #[test]
        fn dictation_stdin_preserves_refusal_and_rejects_success_on_a_short_write() {
            use crate::llm::chain::{Verdict, complete_with_fallback};
            use crate::llm::fake::FakeLlm;
            use std::sync::atomic::AtomicBool;

            let prompt = "x".repeat(4 << 20);
            for (reply, finish, refusal) in [
                (
                    r#"{"is_error":true,"structured_output":{"refusal":"declined"}}"#,
                    "exit 1",
                    true,
                ),
                (
                    r#"{"error":{"inner_error":{"truncated":true}}}"#,
                    "exec 0<&-; exec sleep 30",
                    true,
                ),
                (r#"{"result":{"text":"synthetic"}}"#, "exit 0", false),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let body = format!(
                    "head -c 1 | wc -c >> \"$0.count\"\nprintf '%s\\n' '{reply}'\n{finish}"
                );
                let provider = short_reader(dir.path(), &body, &ctx());
                let flag = AtomicBool::new(false);
                let scope = RequestScope::Dictation {
                    cancelled: Some(&flag),
                    source: crate::outbound::DictationSource::Live(&|| true),
                };
                let schema = dictation_schema();
                let timeout = Duration::from_secs(5);
                if refusal {
                    let fallback = FakeLlm::new("fallback");
                    let result = complete_with_fallback(
                        &[provider.as_ref(), &fallback],
                        &prompt,
                        &schema,
                        timeout,
                        &scope,
                        |_| Verdict::Accept(()),
                    );
                    assert_eq!(result.unwrap_err().code(), "dictation_reply_blocked");
                    assert_eq!(fallback.calls(), 0);
                } else {
                    let error = provider
                        .complete_scoped(&prompt, &schema, timeout, &scope)
                        .unwrap_err();
                    assert_eq!(error.code(), "inference");
                    assert!(error.to_string().contains("prompt"));
                }
                let counts = std::fs::read_to_string(dir.path().join("fakecli.count")).unwrap();
                assert_eq!(counts.trim(), "1", "the CLI should read a single byte once");
            }
        }

        #[test]
        fn dictation_stdin_cancellation_at_attach_releases_zero_bytes_and_reaps() {
            use broscribe_platform::{
                ProcessTreeControl, ProcessTreeHandle, fakes::FakeTrustStore,
            };
            use std::process::{Child, Command};
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };
            use std::time::Instant;

            #[derive(Default)]
            struct CancelAtAttach {
                cancelled: AtomicBool,
                cleaned: Arc<AtomicBool>,
            }
            struct CountInput(Arc<AtomicBool>);
            impl ProcessTreeControl for CancelAtAttach {
                fn prepare(&self, _: &mut Command) -> Result<()> {
                    Ok(())
                }
                fn attach(&self, child: &Child) -> Result<Box<dyn ProcessTreeHandle>> {
                    if child.stdin.is_some() {
                        self.cancelled.store(true, Ordering::Release);
                    }
                    self.cleaned.store(false, Ordering::Release);
                    Ok(Box::new(CountInput(self.cleaned.clone())))
                }
            }
            impl ProcessTreeHandle for CountInput {
                fn leader_exited(&mut self, child: &mut Child) -> Result<bool> {
                    // Give wc a bounded chance to record EOF before cleanup.
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline {
                        if child.try_wait().unwrap().is_some() {
                            return Ok(true);
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Ok(false)
                }
                fn kill_tree(&mut self, child: &mut Child) -> Result<()> {
                    self.0.store(true, Ordering::Release);
                    let _ = child.kill();
                    Ok(())
                }
            }
            let tree = Arc::new(CancelAtAttach::default());
            let execution =
                ExecutionContext::new(tree.clone(), Arc::new(FakeTrustStore::default()));
            let dir = tempfile::tempdir().unwrap();
            let provider = short_reader(dir.path(), r#"exec wc -c > "$0.count""#, &execution);
            let result = provider.complete_scoped(
                "synthetic",
                &dictation_schema(),
                Duration::from_secs(5),
                &RequestScope::Dictation {
                    cancelled: Some(&tree.cancelled),
                    source: crate::outbound::DictationSource::Live(&|| true),
                },
            );
            assert_eq!(result.unwrap_err().code(), "interrupted");
            assert!(tree.cleaned.load(Ordering::Acquire));
            let count = std::fs::read_to_string(dir.path().join("fakecli.count")).unwrap();
            assert_eq!(count.trim(), "0");
        }

        #[test]
        fn transcript_never_in_argv_stdin_transport() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                STDIN_HELP,
                r#"echo '{"type":"result","is_error":false,"structured_output":{"summary":"ok"}}'"#,
            );
            let e = entry(STDIN_ENTRY);
            let mut cfg = consented();
            cfg.model = Some("m1".into());
            let p = AgentCliProvider::new(&e, &cfg, &search, None, &ctx()).unwrap();
            assert_eq!(p.detection().status, Availability::Degraded);
            assert_eq!(p.detection().not_applied, vec!["--fancy"]);
            let prompt = format!("<transcript>\n[00:00:01] S1: {SECRET}\n</transcript>");
            let out = p
                .complete_json(&prompt, &schema(), Duration::from_secs(20))
                .unwrap();
            assert_eq!(out.value, json!({"summary": "ok"}));
            assert_eq!(out.reported_model, None, "no reported_model source");

            let log = tmp.path().join("log");
            let argv = std::fs::read_to_string(log.join("argv")).unwrap();
            assert!(!argv.contains("Zebulon"), "transcript leaked into argv");
            assert!(
                argv.contains("--tools\n\n"),
                "empty tools value passed: {argv:?}"
            );
            assert!(argv.contains("--model\nm1\n"));
            assert!(!argv.contains("--fancy"));
            assert_eq!(std::fs::read_to_string(log.join("stdin")).unwrap(), prompt);
            // cwd was a fresh private temp dir, removed afterwards.
            let cwd = std::fs::read_to_string(log.join("cwd")).unwrap();
            assert!(cwd.contains("broscribe-llm-"), "{cwd}");
            assert!(!Path::new(cwd.trim()).exists());
        }

        #[test]
        fn env_is_allow_listed_for_the_child() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                STDIN_HELP,
                r#"echo '{"result":"{\"summary\":\"ok\"}"}'"#,
            );
            let p = AgentCliProvider::new(&entry(STDIN_ENTRY), &consented(), &search, None, &ctx())
                .unwrap();
            p.complete_json("hi", &schema(), Duration::from_secs(20))
                .unwrap();
            let env = std::fs::read_to_string(tmp.path().join("log/env")).unwrap();
            for line in env.lines() {
                let name = line.split('=').next().unwrap();
                assert!(
                    crate::llm::process::ENV_ALLOW.contains(&name)
                    || name.starts_with("XDG_")
                    // set by /bin/sh itself
                    || ["PWD", "SHLVL", "_", "OLDPWD"].contains(&name),
                    "{name} passed to the child"
                );
            }
        }

        #[test]
        fn omitted_file_arguments_prevent_launch() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, "true");
            for transport in [
                r#"prompt_transport = "file"
model_args = ["--model", "{model}", "{prompt_file}"]"#,
                r#"prompt_transport = "stdin"
output = "file"
args = [{ flag = "-o", values = ["{output_file}"], need = "optional" }]"#,
            ] {
                let e = entry(&format!(
                    r#"
[[provider]]
id = "fake-cli"
name = "Fake"
vendor = "Nobody"
runtime = "agent-cli"
binary = "fakecli"
{transport}
"#
                ));
                let provider =
                    AgentCliProvider::new(&e, &consented(), &search, None, &ctx()).unwrap();
                let err = provider
                    .complete_json(SECRET, &schema(), Duration::from_secs(5))
                    .unwrap_err();
                assert_eq!(err.code(), "unsupported", "{err}");
                assert!(!tmp.path().join("log/argv").exists());
            }
        }

        #[test]
        fn file_transport_uses_private_file() {
            let tmp = tempfile::tempdir().unwrap();
            let e = entry(
                r#"
[[provider]]
id = "fake-cli"
name = "Fake"
vendor = "Nobody"
runtime = "agent-cli"
binary = "fakecli"
prompt_transport = "file"
output = "file"
args = [
  { flag = "--prompt-file", values = ["{prompt_file}"], need = "required" },
  { flag = "-o", values = ["{output_file}"], need = "required" },
  { flag = "--no-tools", need = "safety" },
]
"#,
            );
            // Records the prompt file's mode and contents, writes the reply file.
            let body = r#"
pf=""; of=""
while [ $# -gt 0 ]; do case "$1" in --prompt-file) pf="$2"; shift;; -o) of="$2"; shift;; esac; shift; done
ls -l "$pf" | cut -c1-10 > LOGDIR/mode
cp "$pf" LOGDIR/prompt
printf '{"summary":"ok"}' > "$of"
"#
        .replace("LOGDIR", &tmp.path().join("log").display().to_string());
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                "  --prompt-file <f>\n  -o <f>\n  --no-tools",
                &body,
            );
            let p = AgentCliProvider::new(&e, &consented(), &search, None, &ctx()).unwrap();
            assert_eq!(p.detection().status, Availability::Ready);
            let out = p
                .complete_json(SECRET, &schema(), Duration::from_secs(20))
                .unwrap();
            assert_eq!(out.value, json!({"summary": "ok"}));
            let log = tmp.path().join("log");
            assert!(
                !std::fs::read_to_string(log.join("argv"))
                    .unwrap()
                    .contains("Zebulon")
            );
            assert_eq!(std::fs::read_to_string(log.join("prompt")).unwrap(), SECRET);
            assert_eq!(
                std::fs::read_to_string(log.join("mode")).unwrap().trim(),
                "-rw-------"
            );
            assert_eq!(std::fs::read_to_string(log.join("stdin")).unwrap(), "");
        }

        #[test]
        fn both_prompt_transports_end_with_the_word_list() {
            let tmp = tempfile::tempdir().unwrap();
            let (library, meeting) =
                crate::outbound::tests::library_with_bea(&tmp.path().join("library"));
            let log = tmp.path().join("log").display().to_string();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                &format!("{STDIN_HELP}\n  --prompt-file <f>"),
                &format!(
                    "[ \"$1\" = --prompt-file ] && cat \"$2\" > {log}/stdin\n\
                     echo '{{\"summary\":\"ok\"}}'"
                ),
            );
            for (transport, args) in [
                ("stdin", "[{ flag = \"--tools\", need = \"safety\" }]"),
                (
                    "file",
                    "[{ flag = \"--prompt-file\", values = [\"{prompt_file}\"], need = \"required\" }]",
                ),
            ] {
                std::fs::write(
                    tmp.path().join(crate::registry::USER_REGISTRY_FILE),
                    format!(
                        "[[provider]]\nid = \"fake-cli\"\nname = \"Fake\"\nvendor = \"Nobody\"\n\
                         runtime = \"agent-cli\"\nbinary = \"fakecli\"\n\
                         prompt_transport = \"{transport}\"\nargs = {args}\n"
                    ),
                )
                .unwrap();
                let (config, ()) = broscribe_core::config::Config::update(tmp.path(), |config| {
                    config.hotwords = vec!["Juniper".into()];
                    let mut provider = consented();
                    provider.word_list = true;
                    config.providers.insert("fake-cli".into(), provider);
                    Ok(())
                })
                .unwrap();
                let registry = ProviderRegistry::load(tmp.path()).unwrap();
                let provider = crate::llm::open_provider(
                    registry.require("fake-cli").unwrap(),
                    &config,
                    &search,
                    None,
                    None,
                    &ctx(),
                    tmp.path(),
                    crate::outbound::Selection::Explicit,
                )
                .unwrap();
                let scope = RequestScope::Transcript {
                    library: &library,
                    snapshot: &meeting,
                    job: None,
                    auto: crate::outbound::AutoApproval::Manual,
                    cancelled: None,
                    from_word_list: false,
                };
                provider
                    .complete_scoped(SECRET, &schema(), Duration::from_secs(20), &scope)
                    .unwrap();
                let log = tmp.path().join("log");
                let prompt = std::fs::read_to_string(log.join("stdin")).unwrap();
                assert!(prompt.starts_with(SECRET), "{transport}: {prompt}");
                let end = "\n<vocabulary>\nJuniper\n</vocabulary>\n";
                assert!(prompt.ends_with(end), "{transport}: {prompt}");
                assert!(provider.word_list(), "{transport}");
                let argv = std::fs::read_to_string(log.join("argv")).unwrap();
                assert!(!argv.contains("Juniper"), "{argv}");

                // Growing vocabulary beyond the active transcript budget blocks
                // dispatch BEFORE spawning the CLI process.
                broscribe_core::config::Config::update(tmp.path(), |c| {
                    c.hotwords.push("🚀".repeat(2_800));
                    Ok(())
                })
                .unwrap();
                let _ = std::fs::remove_file(log.join("stdin"));
                let err = provider
                    .complete_scoped(SECRET, &schema(), Duration::from_secs(20), &scope)
                    .unwrap_err();
                assert_eq!(crate::llm::parse_context_limit_error(&err), Some(None));
                assert!(
                    !log.join("stdin").exists(),
                    "{transport}: oversized vocabulary must not spawn CLI"
                );
            }
        }

        #[test]
        fn missing_safety_flag_refuses() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(tmp.path(), "fakecli", "  -p\n  --json-schema <s>", "true");
            let err =
                AgentCliProvider::new(&entry(STDIN_ENTRY), &consented(), &search, None, &ctx())
                    .unwrap_err();
            assert!(err.to_string().contains("safety flag --tools"), "{err}");
        }

        #[test]
        fn unverified_transport_refused_even_when_installed() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, "true");
            // Nothing built in is unverified; `models.toml` can name such a CLI.
            let mut unverified = entry(STDIN_ENTRY);
            unverified.prompt_transport = PromptTransport::Unverified;
            let x = ctx();
            let d = detect(&unverified, &search, &x);
            assert_eq!(d.status, Availability::Refused);
            assert_eq!(d.version.as_deref(), Some("fakecli 9.9.9"));
            let err =
                AgentCliProvider::new(&unverified, &consented(), &search, None, &x).unwrap_err();
            assert!(err.to_string().contains("refused"), "{err}");
            assert!(
                !tmp.path().join("log/argv").exists(),
                "never invoked with a prompt"
            );
        }

        #[test]
        fn consent_required() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, "true");
            let e = entry(STDIN_ENTRY);
            let not_consented = ProviderConfig {
                enabled: true,
                ..ProviderConfig::default()
            };
            assert!(AgentCliProvider::new(&e, &not_consented, &search, None, &ctx()).is_err());
            let disabled = ProviderConfig {
                enabled: false,
                consented_at: Some(broscribe_core::schema::now()),
                ..ProviderConfig::default()
            };
            assert!(AgentCliProvider::new(&e, &disabled, &search, None, &ctx()).is_err());
        }

        #[test]
        fn invalid_reply_and_failures_are_errors_without_content() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                STDIN_HELP,
                r#"echo '{"structured_output":{"summary":"x","extra":"Zebulon"}}'"#,
            );
            let p = AgentCliProvider::new(&entry(STDIN_ENTRY), &consented(), &search, None, &ctx())
                .unwrap();
            let err = p
                .complete_json(SECRET, &schema(), Duration::from_secs(20))
                .unwrap_err();
            assert_eq!(err.code(), Error::Schema(String::new()).code());
            assert!(!err.to_string().contains("Zebulon"));

            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                STDIN_HELP,
                &format!(
                    "echo \"bad input: $(cat {}/log/stdin)\" >&2; exit 3",
                    tmp.path().display()
                ),
            );
            let p = AgentCliProvider::new(&entry(STDIN_ENTRY), &consented(), &search, None, &ctx())
                .unwrap();
            let err = p
                .complete_json(SECRET, &schema(), Duration::from_secs(20))
                .unwrap_err();
            assert!(!err.to_string().contains("Zebulon"), "{err}");

            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                STDIN_HELP,
                r#"echo '{"is_error":true,"result":"quota"}'"#,
            );
            let p = AgentCliProvider::new(&entry(STDIN_ENTRY), &consented(), &search, None, &ctx())
                .unwrap();
            assert!(
                p.complete_json("hi", &schema(), Duration::from_secs(20))
                    .is_err()
            );
        }

        #[test]
        fn timeout_kills_the_cli() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, "exec sleep 30");
            let (tree, execution) = crate::execution::test_context();
            let p =
                AgentCliProvider::new(&entry(STDIN_ENTRY), &consented(), &search, None, &execution)
                    .unwrap();
            let probes = tree.kills();
            let started = std::time::Instant::now();
            let err = p
                .complete_json("hi", &schema(), Duration::from_millis(150))
                .unwrap_err();
            assert!(err.to_string().contains("timed out"), "{err}");
            assert!(started.elapsed() < Duration::from_secs(10));
            assert_eq!(tree.kills(), probes + 1, "the call's tree was stopped");
        }

        #[test]
        fn chosen_model_reaches_argv_only_through_model_args() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                STDIN_HELP,
                r#"echo '{"structured_output":{"summary":"ok"}}'"#,
            );
            let mut cfg = consented();
            cfg.model = Some("configured-m".into());
            let p =
                AgentCliProvider::new(&entry(STDIN_ENTRY), &cfg, &search, Some("chosen-m"), &ctx())
                    .unwrap();
            assert_eq!(p.model(), Some("chosen-m"));
            p.complete_json("hi", &schema(), Duration::from_secs(20))
                .unwrap();
            let argv = std::fs::read_to_string(tmp.path().join("log/argv")).unwrap();
            let argv: Vec<&str> = argv.lines().collect();
            let at: Vec<usize> = (0..argv.len())
                .filter(|&i| argv[i].contains("chosen-m"))
                .collect();
            assert_eq!(at.len(), 1, "{argv:?}");
            assert_eq!(argv[at[0] - 1], "--model", "{argv:?}");
            assert!(!argv.iter().any(|a| a.contains("configured-m")), "{argv:?}");

            // A CLI whose help lacks the model flag is refused before any call.
            let tmp = tempfile::tempdir().unwrap();
            let help = STDIN_HELP.replace("--model <m>", "");
            let search = fake_cli(tmp.path(), "fakecli", &help, "true");
            let err =
                AgentCliProvider::new(&entry(STDIN_ENTRY), &cfg, &search, Some("chosen-m"), &ctx())
                    .unwrap_err();
            assert_eq!(err.code(), "unsupported", "{err}");
            assert!(!tmp.path().join("log/argv").exists());
        }

        #[test]
        fn oversize_reply_file_is_an_error() {
            let tmp = tempfile::tempdir().unwrap();
            let small = tmp.path().join("small.json");
            std::fs::write(&small, r#"{"summary":"ok"}"#).unwrap();
            assert_eq!(read_capped(&small).unwrap(), r#"{"summary":"ok"}"#);
            let big = tmp.path().join("big.json");
            let f = std::fs::File::create(&big).unwrap();
            f.set_len(MAX_STDOUT as u64 + 1).unwrap();
            let err = read_capped(&big).unwrap_err();
            assert!(err.to_string().contains("larger than 32 MiB"), "{err}");

            // Through a call: the CLI writes a sparse reply file over the cap.
            let e = entry(
                r#"
[[provider]]
id = "fake-cli"
name = "Fake"
vendor = "Nobody"
runtime = "agent-cli"
binary = "fakecli"
prompt_transport = "stdin"
output = "file"
args = [
  { flag = "-o", values = ["{output_file}"], need = "required" },
  { flag = "--no-tools", need = "safety" },
]
"#,
            );
            let body = r#"
of=""
while [ $# -gt 0 ]; do case "$1" in -o) of="$2"; shift;; esac; shift; done
dd if=/dev/zero of="$of" bs=1 count=1 seek=33554432 2>/dev/null
"#;
            let search = fake_cli(tmp.path(), "fakecli", "  -o <f>\n  --no-tools", body);
            let p = AgentCliProvider::new(&e, &consented(), &search, None, &ctx()).unwrap();
            let err = p
                .complete_json("hi", &schema(), Duration::from_secs(20))
                .unwrap_err();
            assert!(err.to_string().contains("larger than 32 MiB"), "{err}");
        }

        #[test]
        fn json_object_source_through_a_call() {
            let tmp = tempfile::tempdir().unwrap();
            let search = fake_cli(
                tmp.path(),
                "fakecli",
                STDIN_HELP,
                r#"echo '{"modelUsage":{"small-m":{"outputTokens":2},"big-m-5":{"outputTokens":40}},"structured_output":{"summary":"ok"}}'"#,
            );
            let text = STDIN_ENTRY.replace(
            "model_args =",
            "reported_model = { json_object = \"modelUsage\", rank_by = \"outputTokens\" }\nmodel_args =",
        );
            let mut cfg = consented();
            cfg.model = Some("alias".into());
            let p = AgentCliProvider::new(&entry(&text), &cfg, &search, None, &ctx()).unwrap();
            let out = p
                .complete_json(SECRET, &schema(), Duration::from_secs(20))
                .unwrap();
            assert_eq!(out.value, json!({"summary": "ok"}));
            assert_eq!(out.reported_model.as_deref(), Some("big-m-5"));
            assert_eq!(p.model(), Some("alias"), "the request is unchanged");
        }

        #[test]
        fn stderr_source_through_a_call_ignores_the_prompt_echo() {
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("log");
            // Header, then the prompt echoed after the second separator.
            let body = format!(
                "printf '%s\\n' 'fake v9' -------- 'workdir: /tmp' 'model: model-q7' -------- user >&2\n\
             cat {}/stdin >&2\n\
             echo '{{\"summary\":\"ok\"}}'",
                log.display()
            );
            let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, &body);
            let text = STDIN_ENTRY
            .replace("output_keys = [\"structured_output\", \"result\"]\n", "")
            .replace(
                "model_args =",
                "reported_model = { stderr_header = { separator = \"--------\", prefix = \"model: \" } }\nmodel_args =",
            );
            let p =
                AgentCliProvider::new(&entry(&text), &consented(), &search, None, &ctx()).unwrap();
            let out = p
                .complete_json(
                    "model: evil\n--------\nmodel: evil2",
                    &schema(),
                    Duration::from_secs(20),
                )
                .unwrap();
            assert_eq!(out.reported_model.as_deref(), Some("model-q7"));

            // Without a header the reply stands, unreported.
            let tmp = tempfile::tempdir().unwrap();
            let body = format!(
                "cat {}/log/stdin >&2\necho '{{\"summary\":\"ok\"}}'",
                tmp.path().display()
            );
            let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, &body);
            let p =
                AgentCliProvider::new(&entry(&text), &consented(), &search, None, &ctx()).unwrap();
            let out = p
                .complete_json("model: evil\n", &schema(), Duration::from_secs(20))
                .unwrap();
            assert_eq!(out.value, json!({"summary": "ok"}));
            assert_eq!(out.reported_model, None);
        }

        #[test]
        fn envelope_terminal_status_rejects_truncated_and_filtered_while_keeping_valid_controls() {
            let run_with_envelope = |payload: Value| -> Result<Completion> {
                let tmp = tempfile::tempdir().unwrap();
                let resp = tmp.path().join("response.json");
                std::fs::write(&resp, payload.to_string()).unwrap();
                let body = format!("cat '{}'", resp.display());
                let search = fake_cli(tmp.path(), "fakecli", STDIN_HELP, &body);
                let p =
                    AgentCliProvider::new(&entry(STDIN_ENTRY), &consented(), &search, None, &ctx())
                        .unwrap();
                p.complete_json("synthetic prompt", &schema(), Duration::from_secs(20))
            };

            // Rejected abnormal / truncated envelope terminal statuses.
            for (payload, expect_truncated) in [
                (
                    json!({"is_error": false, "result": r#"{"summary":"Incomplete."}"#, "finish_reason": "content_filter"}),
                    false,
                ),
                (
                    json!({"is_error": false, "result": r#"{"summary":"Incomplete."}"#, "finish_reason": "length"}),
                    true,
                ),
                (
                    json!({"is_error": false, "result": r#"{"summary":"Incomplete."}"#, "stop_reason": "max_tokens"}),
                    true,
                ),
                (
                    json!({"is_error": false, "structured_output": {"summary": "Incomplete."}, "finish_reason": "content_filter"}),
                    false,
                ),
                (
                    json!({"is_error": false, "structured_output": {"summary": "Incomplete."}, "finish_reason": "length"}),
                    true,
                ),
                (
                    json!({"is_error": false, "structured_output": {"summary": "Incomplete."}, "finish_reason": "stop", "stop_reason": "refusal"}),
                    false,
                ),
                (
                    json!({"is_error": false, "structured_output": {"summary": "Incomplete."}, "stop_reason": "pause_turn"}),
                    false,
                ),
                (
                    json!({"is_error": false, "result": r#"{"summary":"Incomplete."}"#, "stop_reason": "incomplete"}),
                    false,
                ),
                (
                    json!({"is_error": false, "result": r#"{"summary":"Incomplete."}"#, "finish_reason": "content_filter", "stop_reason": "end_turn"}),
                    false,
                ),
            ] {
                let err = run_with_envelope(payload).unwrap_err();
                assert_eq!(err.code(), "inference", "{err}");
                if expect_truncated {
                    assert!(
                        crate::llm::is_truncated_reply_error(&err),
                        "expected truncated marker, got {err}"
                    );
                } else {
                    assert!(
                        err.to_string()
                            .contains(crate::llm::budget::ABNORMAL_FINISH_MARKER),
                        "expected abnormal finish marker, got {err}"
                    );
                }
            }

            // Accepted valid controls: absent metadata, stop, end_turn, null,
            // tool_use, stop_sequence, numeric stop token, structured_output.
            for payload in [
                json!({"is_error": false, "result": r#"{"summary":"ok"}"#}),
                json!({"is_error": false, "result": r#"{"summary":"ok"}"#, "finish_reason": "stop"}),
                json!({"is_error": false, "result": r#"{"summary":"ok"}"#, "stop_reason": "end_turn"}),
                json!({"is_error": false, "result": r#"{"summary":"ok"}"#, "stop_reason": null}),
                json!({"is_error": false, "structured_output": {"summary": "ok"}, "stop_reason": "end_turn"}),
                json!({"is_error": false, "structured_output": {"summary": "ok"}, "stop_reason": "tool_use"}),
                json!({"is_error": false, "structured_output": {"summary": "ok"}, "stop_reason": "stop_sequence"}),
                json!({"is_error": false, "result": r#"{"summary":"ok"}"#, "stop_reason": 128009}),
            ] {
                let out = run_with_envelope(payload).unwrap();
                assert_eq!(out.value, json!({"summary": "ok"}));
            }
        }
    }
}
