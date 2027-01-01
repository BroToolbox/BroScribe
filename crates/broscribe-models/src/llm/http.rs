//! `openai-compatible-http` runtime: `/v1/chat/completions` on a local server
//! or a paid API (design §8.2). The API key comes from the platform
//! `SecretStore` (the caller reads it under [`api_key_secret`]) and is never
//! logged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use broscribe_core::config::{ProviderConfig, validate_model_name};
use broscribe_core::provider_address::{loopback_host, parse_provider_address};
use broscribe_core::{Error, Result};
use serde_json::{Value, json};

use crate::execution::ExecutionContext;

use super::agent_cli::check_consent;
use super::budget::{
    ABNORMAL_FINISH_MARKER, ContextCapacity, DEFAULT_CONSERVATIVE_CONTEXT_TOKENS, ModelsProbeMatch,
    PromptBudget, PropsProbeMatch, check_terminal_statuses, context_limit_error,
    inspect_http_content_filter_error, inspect_http_context_error, parse_llamacpp_props_probe,
    parse_ollama_ps_capacity, parse_openai_models_probe, schema_overhead_tokens,
    truncated_reply_error, value_content_filtered, value_has_content_filter_error,
    value_has_explicit_refusal,
};
use super::json::{
    DictationReply, check_dictation_failure, parse_dictation_envelope, parse_dictation_text,
    parse_json_text, parse_unique_json,
};
use super::registry::{ProviderEntry, ProviderRuntime};
use super::reply::check_reply;
use super::{Completion, LlmProvider};
use crate::outbound::{
    OutboundProvider, RequestScope, provider_dispatch, provider_dispatch_metadata,
};

/// Maximum compressed and decompressed bytes accepted from an LLM HTTP reply.
const MAX_REPLY_BYTES: u64 = 32 << 20;
/// Maximum bytes accepted from metadata capacity-discovery probes.
const MAX_CAPACITY_PROBE_BYTES: u64 = 4 << 20;
/// Maximum error-body bytes inspected in memory only for context-limit hints.
const MAX_ERROR_HINT_BYTES: u64 = 8 << 10;
/// Maximum time spent on one metadata capacity-discovery GET request.
const CAPACITY_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// `SecretStore` key of a provider's API key (shared with remote text embeddings).
pub fn api_key_secret(provider_id: &str) -> String {
    format!("provider/{provider_id}/api_key")
}

/// One configured OpenAI-compatible endpoint: how chat and embedding requests
/// alike are sent.
pub(crate) struct JsonEndpoint {
    pub id: String,
    pub base_url: String,
    pub url: String,
    pub remote: bool,
    pub model: String,
    api_key: Option<String>,
    /// The context's shared connection pool and TLS strategy. Each request sets
    /// socket-I/O budgets; synchronous OS verification can outlive those timers.
    agent: ureq::Agent,
    pub outbound: Option<OutboundProvider>,
    /// Maximum compressed and decompressed reply size in bytes.
    pub reply_limit: u64,
}

impl std::fmt::Debug for JsonEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonEndpoint")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl JsonEndpoint {
    /// Refuses unless `base_url` and a valid model are set; `model` (this run
    /// only) replaces the configured one. An `https` server needs a successful
    /// initial trust probe; without it this fails with
    /// `trust_store_unavailable` before anything connects. Native evaluation
    /// errors arrive later as sanitized transfer errors, without fallback.
    pub fn new(
        entry: &ProviderEntry,
        config: &ProviderConfig,
        endpoint: &str,
        model: Option<&str>,
        api_key: Option<String>,
        execution: &ExecutionContext,
        reply_limit: u64,
    ) -> Result<Self> {
        let base = base_url(entry, config)?;
        let model = model
            .or(config.model.as_deref().filter(|m| !m.trim().is_empty()))
            .ok_or_else(|| Error::InvalidInput(format!("provider {} needs model", entry.id)))?;
        validate_model_name(model)?;
        let url = endpoint_url(base, endpoint)?;
        let remote = is_remote_address(base);
        let agent = execution.http_agent(&url)?.clone();
        Ok(Self {
            id: entry.id.clone(),
            base_url: base.trim().trim_end_matches('/').to_owned(),
            url,
            remote,
            model: model.to_owned(),
            api_key: api_key.filter(|k| !k.is_empty()),
            agent,
            outbound: None,
            reply_limit,
        })
    }

    /// Sends one request through the outbound gate, without redirects. The
    /// body of a 2xx reply (bounding both compressed and decompressed bytes),
    /// or the status of another one. Transport errors name the provider only:
    /// ureq messages may carry the URL. `body` gets what the gate says the
    /// prompt must end with.
    pub fn post(
        &self,
        body: impl FnOnce(&str) -> Value,
        timeout: Duration,
        scope: Option<&RequestScope<'_>>,
    ) -> Result<std::result::Result<String, u16>> {
        let mut req = self
            .agent
            .post(&self.url)
            .config()
            .max_redirects(0)
            .https_only(crate::http::is_https(&self.url))
            .timeout_global(Some(timeout))
            .build()
            .header("Content-Type", "application/json");
        if let Some(key) = &self.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        // An interrupted search index keeps the batch it already paid for.
        let check_cancelled = || match scope {
            None | Some(RequestScope::Windows { .. }) => Ok(()),
            Some(scope) => scope.check_cancelled(),
        };
        let sent = provider_dispatch(self.outbound.as_ref(), Some(&self.model), scope, |ending| {
            Ok(req.send(body(ending).to_string()))
        })?;
        check_cancelled()?;
        let reply = read_reply_with_limit(
            &self.id,
            sent,
            self.reply_limit,
            matches!(scope, Some(RequestScope::Dictation { .. })),
        );
        check_cancelled()?;
        reply
    }
}

#[derive(Debug, Default)]
struct CapacityProbeState {
    probed: bool,
    post_load_probed: bool,
    capacity: ContextCapacity,
    /// Optional per-run adaptive dispatch cap set by the planner after a
    /// geometric shrink without an explicit server limit. Kept strictly
    /// separate from `capacity` so an estimate never masquerades as a
    /// verified session limit.
    dispatch_limit: Option<usize>,
}

enum ProbeOutcome {
    Body(String),
    NotAvailable,
    TransportError,
}

enum ChatPostOutcome {
    Ok {
        text: String,
        sent_payload: Option<(String, String)>,
    },
    HttpStatus(u16),
    ContextLimit(Option<usize>),
    ContentFiltered,
}

#[derive(Debug)]
pub struct OpenAiHttpProvider {
    http: JsonEndpoint,
    /// Set after the server rejects `response_format: json_schema` with 400/422
    /// and a fallback request validates, so subsequent calls skip `json_schema`.
    json_schema_unsupported: AtomicBool,
    /// Set after a request omitting `temperature` succeeds and validates
    /// following a 400/422 rejection (e.g. reasoning models that forbid
    /// `temperature: 0`).
    temperature_unsupported: AtomicBool,
    /// Discovered or runtime-tightened context capacity for this provider
    /// instance. Never persisted in `ProviderEntry` or config fingerprints.
    capacity: Mutex<CapacityProbeState>,
}

pub fn http_endpoint_is_local(base_url: &str) -> Result<bool> {
    Ok(loopback_host(parse_provider_address(base_url)?.host))
}

/// Whether `base_url` names a non-loopback host for concurrent request
/// scheduling, canonicalising IPv6 and IPv4-mapped IPv6 literals and failing
/// closed on invalid addresses.
fn is_remote_address(base_url: &str) -> bool {
    let Ok(addr) = parse_provider_address(base_url) else {
        return false;
    };
    let host = addr.host.strip_suffix('.').unwrap_or(addr.host);
    if host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    !host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// `base_url` + `endpoint`. `https` anywhere; plain `http` only for loopback
/// hosts, so transcript text never crosses a network unencrypted.
pub fn endpoint_url(base_url: &str, endpoint: &str) -> Result<String> {
    let base = parse_provider_address(base_url)?;
    Ok(format!(
        "{}/{}",
        base.trimmed.trim_end_matches('/'),
        endpoint.trim_start_matches('/')
    ))
}

pub use broscribe_core::provider_address::normalized_origin;

impl OpenAiHttpProvider {
    /// Refuses unless the provider is enabled with consent and
    /// [`JsonEndpoint::new`] accepts its settings.
    pub(super) fn new(
        entry: &ProviderEntry,
        config: &ProviderConfig,
        api_key: Option<String>,
        model: Option<&str>,
        execution: &ExecutionContext,
    ) -> Result<Self> {
        check_consent(entry, config)?;
        if entry.runtime != ProviderRuntime::OpenaiCompatibleHttp {
            return Err(Error::InvalidInput(format!(
                "provider {} is not an HTTP provider",
                entry.id
            )));
        }
        entry.require_llm()?;
        let endpoint = entry.endpoint.as_deref().unwrap_or_default();
        Ok(Self {
            http: JsonEndpoint::new(
                entry,
                config,
                endpoint,
                model,
                api_key,
                execution,
                MAX_REPLY_BYTES,
            )?,
            json_schema_unsupported: AtomicBool::new(false),
            temperature_unsupported: AtomicBool::new(false),
            capacity: Mutex::new(CapacityProbeState::default()),
        })
    }

    pub(super) fn with_outbound(mut self, outbound: OutboundProvider) -> Self {
        self.http.outbound = Some(outbound);
        self
    }

    #[cfg(test)]
    fn tighten_capacity(&self, limit: usize) {
        self.capacity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .capacity
            .tighten(limit);
    }

    /// Tightens the known session capacity from a runtime context-limit error
    /// without ever raising an unknown or smaller effective window above its
    /// current ceiling (`DEFAULT_CONSERVATIVE_CONTEXT_TOKENS` when unknown).
    fn tighten_capacity_from_error(&self, limit: usize) {
        let mut state = self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
        let ceiling = state
            .capacity
            .effective_tokens()
            .unwrap_or(DEFAULT_CONSERVATIVE_CONTEXT_TOKENS);
        if limit <= ceiling {
            state.capacity.tighten(limit);
        }
    }

    fn dispatch_budget(&self) -> (ContextCapacity, Option<usize>) {
        let state = self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
        (state.capacity, state.dispatch_limit)
    }

    /// Loopback servers mounted at `/` or `/v1` (llama.cpp, LM Studio, Ollama)
    /// may expose active session context limits on origin-root metadata paths.
    /// Remote hosts and custom non-`/v1` base paths are never probed outside
    /// `base_url`.
    fn local_origin_for_session_probes(&self) -> Option<String> {
        if self.http.remote {
            return None;
        }
        let addr = parse_provider_address(&self.http.base_url).ok()?;
        let after_scheme = addr.trimmed.split_once("://").map_or("", |(_, rest)| rest);
        let base_path = match after_scheme.find('/') {
            Some(idx) => after_scheme[idx..].trim_end_matches('/'),
            None => "",
        };
        if !matches!(base_path, "" | "/v1") {
            return None;
        }
        normalized_origin(&self.http.base_url).ok()
    }

    fn probe_get(
        &self,
        url: &str,
        send_auth: bool,
        timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<ProbeOutcome> {
        let mut req = self
            .http
            .agent
            .get(url)
            .config()
            .max_redirects(0)
            .https_only(crate::http::is_https(url))
            .timeout_global(Some(timeout))
            .build();
        if send_auth && let Some(key) = &self.http.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        let probe_scope = (self.http.outbound.is_some()).then_some(scope);
        // Never sends transcript, notes, or word list; `provider_dispatch_metadata`
        // enforces consent, destination, job lease, and cancellation without
        // mutating the Word-list provenance of an earlier prompt send.
        let sent = provider_dispatch_metadata(
            self.http.outbound.as_ref(),
            Some(&self.http.model),
            probe_scope,
            || Ok(req.call()),
        )?;
        scope.check_cancelled()?;
        let mut resp = match sent {
            Ok(resp) => resp,
            Err(_) => return Ok(ProbeOutcome::TransportError),
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Ok(ProbeOutcome::NotAvailable);
        }
        match crate::http::read_bounded_utf8(resp.body_mut(), MAX_CAPACITY_PROBE_BYTES) {
            Ok(text) => Ok(ProbeOutcome::Body(text)),
            Err(_) => Ok(ProbeOutcome::NotAvailable),
        }
    }
}

/// The configured `base_url`, or an error naming the provider.
fn base_url<'c>(entry: &ProviderEntry, config: &'c ProviderConfig) -> Result<&'c str> {
    config
        .base_url
        .as_deref()
        .filter(|b| !b.trim().is_empty())
        .ok_or_else(|| Error::InvalidInput(format!("provider {} needs base_url", entry.id)))
}

/// The body of a 2xx reply (bounding both compressed and decompressed bytes to
/// `limit`), or the status of another one. Transport errors name the provider
/// only: ureq messages may carry the URL.
fn read_reply_with_limit(
    id: &str,
    sent: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    limit: u64,
    dictation: bool,
) -> Result<std::result::Result<String, u16>> {
    let mut resp =
        sent.map_err(|e| Error::Inference(format!("{id}: request failed ({})", error_kind(&e))))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        // Check before even a 400/422 can trigger a compatibility resend.
        if dictation && let Ok(text) = crate::http::read_bounded_utf8(resp.body_mut(), limit) {
            let failure = DictationReply::TransportError;
            check_dictation_failure(parse_dictation_envelope(&text, failure).and_then(|body| {
                match message_content(&body) {
                    Some(content) => parse_dictation_envelope(content, failure),
                    None => Ok(body),
                }
            }))?;
        }
        return Ok(Err(status));
    }
    let text = crate::http::read_bounded_utf8(resp.body_mut(), limit).map_err(|e| {
        Error::Inference(format!(
            "{id}: reading the reply failed ({})",
            error_kind(&e)
        ))
    })?;
    Ok(Ok(text))
}

/// Privacy-safe cache key `(provider_id, origin, path, credential_fingerprint)`
/// for `GET {base_url}/models`, using the context's ephemeral keyed 128-bit
/// SipHash fingerprint for any non-empty API key (never raw credentials or
/// unkeyed hashes).
pub(super) fn models_cache_key(
    entry: &ProviderEntry,
    config: &ProviderConfig,
    api_key: Option<&str>,
    execution: &ExecutionContext,
) -> Result<crate::execution::ModelsCacheKey> {
    let base = base_url(entry, config)?;
    let addr = parse_provider_address(base)?;
    let origin = normalized_origin(base)?;
    let after_scheme = addr.trimmed.split_once("://").map_or("", |(_, rest)| rest);
    let base_path = match after_scheme.find('/') {
        Some(idx) => after_scheme[idx..].trim_end_matches('/'),
        None => "",
    };
    let credential_fingerprint = execution.credential_fingerprint(api_key);
    Ok(crate::execution::ModelsCacheKey {
        provider_id: entry.id.clone(),
        origin,
        path: format!("{base_path}/models"),
        credential_fingerprint,
    })
}

/// Result of a live `GET {base_url}/models` call.
pub(super) enum ModelsHttpReply {
    Body {
        text: String,
        etag: Option<String>,
        no_store: bool,
    },
    NotModified {
        /// `true` when the `304` omitted `ETag` or echoed the exact cached
        /// validator; `false` when it carried a mismatched or malformed `ETag`.
        validator_matches: bool,
        no_store: bool,
    },
}

/// Whether any `Cache-Control` response header contains the `no-store`
/// directive (or is non-UTF-8, failing closed against caching).
fn has_cache_control_no_store(headers: &ureq::http::HeaderMap) -> bool {
    headers.get_all("cache-control").iter().any(|value| {
        let Ok(raw) = value.to_str() else {
            return true;
        };
        raw.split(',').any(|directive| {
            directive
                .split('=')
                .next()
                .is_some_and(|name| name.trim().eq_ignore_ascii_case("no-store"))
        })
    })
}

/// `GET {base_url}/models` of an OpenAI-compatible provider with its stored
/// key. When `if_none_match` is given, sends `If-None-Match` so unchanged
/// listings answer `304 Not Modified` without re-sending the JSON body.
/// Always goes through `approval.handoff` and live server authentication.
pub(super) fn get_models(
    entry: &ProviderEntry,
    config: &ProviderConfig,
    api_key: Option<&str>,
    if_none_match: Option<&str>,
    timeout: Duration,
    execution: &ExecutionContext,
    approval: &super::process::PromptApproval<'_>,
) -> Result<ModelsHttpReply> {
    let url = endpoint_url(base_url(entry, config)?, "models")?;
    let mut req = execution
        .http_agent(&url)?
        .get(&url)
        .config()
        .max_redirects(0)
        .https_only(crate::http::is_https(&url))
        .timeout_global(Some(timeout))
        .build();
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    if let Some(etag) = if_none_match {
        req = req.header("If-None-Match", etag);
    }
    let sent = approval.handoff(|_| Ok(req.call()))?;
    let mut resp = sent.map_err(|e| {
        Error::Inference(format!("{}: request failed ({})", entry.id, error_kind(&e)))
    })?;
    let status = resp.status().as_u16();
    let etag_present = resp.headers().contains_key("etag");
    let etag = crate::http::header_etag(resp.headers());
    let no_store = has_cache_control_no_store(resp.headers());
    if status == 304
        && let Some(sent_etag) = if_none_match
    {
        let validator_matches = !etag_present || etag.as_deref() == Some(sent_etag);
        return Ok(ModelsHttpReply::NotModified {
            validator_matches,
            no_store,
        });
    }
    if !(200..300).contains(&status) {
        return Err(Error::Inference(format!("{}: HTTP {status}", entry.id)));
    }
    let text = crate::http::read_bounded_utf8(resp.body_mut(), MAX_REPLY_BYTES).map_err(|e| {
        Error::Inference(format!(
            "{}: reading the reply failed ({})",
            entry.id,
            error_kind(&e)
        ))
    })?;
    Ok(ModelsHttpReply::Body {
        text,
        etag,
        no_store,
    })
}

/// Substring of the inference error returned when an HTTP reply exceeds the byte cap.
pub(super) const REPLY_TOO_LARGE: &str = "reply too large";

fn error_kind(e: &ureq::Error) -> &'static str {
    match e {
        ureq::Error::Timeout(_) => "timed out",
        ureq::Error::Io(_) => "connection error",
        ureq::Error::HostNotFound => "host not found",
        ureq::Error::BodyExceedsLimit(_) => REPLY_TOO_LARGE,
        _ => "HTTP error",
    }
}

/// Request body; `structured` asks for `response_format: json_schema`, and
/// `include_temperature` sets `temperature: 0` (omitted for models that reject
/// explicit temperature values).
pub fn request_body(
    model: &str,
    prompt: &str,
    schema: &Value,
    structured: bool,
    include_temperature: bool,
) -> Value {
    let mut body = if structured {
        json!({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "broscribe_reply", "strict": true, "schema": schema}
            }
        })
    } else {
        let content = format!(
            "{prompt}\n\nReply with one JSON object only, matching this JSON Schema:\n{schema}"
        );
        json!({
            "model": model,
            "messages": [{"role": "user", "content": content}],
            "response_format": {"type": "json_object"}
        })
    };
    if include_temperature {
        body["temperature"] = json!(0);
    }
    body
}

fn message_content(body: &Value) -> Option<&str> {
    body.pointer("/choices/0/message/content")
        .and_then(Value::as_str)
}

/// The JSON reply in `choices[0].message.content`, with the response's
/// top-level `model` when it is a valid model name. Rejects truncated
/// responses (`finish_reason: "length"` / `"max_tokens"`), duplicate keys,
/// structured refusals/content filters, and reasoning-only empty replies for
/// non-dictation scopes so partial or refused outputs are never published as
/// complete summaries or documents.
fn reply_content(id: &str, text: &str, scope: Option<&RequestScope<'_>>) -> Result<Completion> {
    let dictation = matches!(scope, Some(RequestScope::Dictation { .. }));
    let body: Value = if dictation {
        parse_dictation_envelope(text, DictationReply::Candidate)?
    } else {
        parse_unique_json(text)
            .ok_or_else(|| Error::Schema(format!("{id}: the server reply is not JSON")))?
    };
    if !dictation {
        let explicit_refusal = value_has_explicit_refusal(&body);
        let transcript_error_filter = matches!(scope, Some(RequestScope::Transcript { .. }))
            && value_has_content_filter_error(&body);
        check_terminal_statuses(
            id,
            body.pointer("/choices/0/finish_reason"),
            &[
                body.pointer("/choices/0/stop_reason")
                    .and_then(Value::as_str),
                body.pointer("/stop_reason").and_then(Value::as_str),
            ],
            explicit_refusal || value_content_filtered(&body) || transcript_error_filter,
        )?;
    }
    let content = message_content(&body);
    let content = match content {
        Some(c) if !c.trim().is_empty() || dictation => c,
        _ => {
            if !dictation {
                let has_reasoning = body
                    .pointer("/choices/0/message/reasoning_content")
                    .or_else(|| body.pointer("/choices/0/message/reasoning"))
                    .and_then(Value::as_str)
                    .is_some_and(|r| !r.trim().is_empty());
                if has_reasoning {
                    return Err(truncated_reply_error(id));
                }
            }
            return Err(Error::Schema(format!(
                "{id}: the server reply has no message content"
            )));
        }
    };
    let value = if dictation {
        parse_dictation_text(content)?
    } else {
        parse_json_text(content)
            .ok_or_else(|| Error::Schema(format!("{id}: the reply is not JSON")))?
    };
    let reported_model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| validate_model_name(m).is_ok())
        .map(str::to_owned);
    Ok(Completion {
        value,
        reported_model,
    })
}

impl LlmProvider for OpenAiHttpProvider {
    fn id(&self) -> &str {
        &self.http.id
    }

    fn model(&self) -> Option<&str> {
        Some(&self.http.model)
    }

    fn is_remote_server(&self) -> bool {
        self.http.remote
    }

    fn word_list(&self) -> bool {
        (self.http.outbound.as_ref()).is_some_and(OutboundProvider::word_list)
    }

    fn context_capacity(&self) -> ContextCapacity {
        self.capacity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .capacity
    }

    fn set_dispatch_context_limit(&self, limit_tokens: Option<usize>) {
        self.capacity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dispatch_limit = limit_tokens;
    }

    fn discover_context_capacity(
        &self,
        timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<ContextCapacity> {
        scope.check_cancelled()?;
        {
            let state = self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
            if state.probed {
                return Ok(state.capacity);
            }
        }
        let (discovered, _) = self.probe_context_capacity(timeout, scope)?;
        let mut state = self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
        state.capacity.merge(discovered);
        state.probed = true;
        Ok(state.capacity)
    }

    fn word_list_tokens(&self, library: &broscribe_core::Library) -> usize {
        self.http
            .outbound
            .as_ref()
            .map_or(0, |outbound| outbound.word_list_tokens(library))
    }

    fn complete_json(&self, prompt: &str, schema: &Value, timeout: Duration) -> Result<Completion> {
        self.complete(prompt, schema, timeout, None)
    }

    fn complete_scoped(
        &self,
        prompt: &str,
        schema: &Value,
        timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<Completion> {
        self.complete(prompt, schema, timeout, Some(scope))
    }
}

#[derive(Clone, Copy)]
struct ChatFormat {
    structured: bool,
    include_temperature: bool,
}

impl OpenAiHttpProvider {
    fn probe_context_capacity(
        &self,
        timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<(ContextCapacity, bool)> {
        scope.check_cancelled()?;
        let deadline = std::time::Instant::now() + timeout;
        let next_timeout = || {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            (!left.is_zero()).then(|| left.min(CAPACITY_PROBE_TIMEOUT))
        };
        let mut discovered = ContextCapacity::UNKNOWN;
        let mut unreachable = false;
        let mut timed_out = false;
        // Anonymous `/props` (omitting `model_alias`/`model`) is accepted only
        // when `/models` confirmed `self.http.model` as the sole active model
        // without conflicts, other listed models, or `not-loaded` state.
        let mut allow_anonymous_props = false;

        if let Some(t) = next_timeout() {
            if let Ok(models_url) = endpoint_url(&self.http.base_url, "models") {
                match self.probe_get(&models_url, true, t, scope)? {
                    ProbeOutcome::Body(text) => {
                        if let ModelsProbeMatch::Matched {
                            capacity,
                            sole_active_model,
                        } = parse_openai_models_probe(&text, &self.http.model)
                        {
                            discovered.merge(capacity);
                            allow_anonymous_props = sole_active_model;
                        }
                    }
                    ProbeOutcome::TransportError => unreachable = true,
                    ProbeOutcome::NotAvailable => {}
                }
            }
        } else {
            timed_out = true;
        }

        if !unreachable
            && !timed_out
            && !discovered.has_session_limit()
            && let Some(origin) = self.local_origin_for_session_probes()
        {
            enum LocalProbe {
                Props,
                ModelsList,
                OllamaPs,
            }
            let local_probes = [
                ("props", LocalProbe::Props),
                ("api/v1/models", LocalProbe::ModelsList),
                ("api/v0/models", LocalProbe::ModelsList),
                ("api/ps", LocalProbe::OllamaPs),
            ];
            for (path, kind) in local_probes {
                if discovered.has_session_limit() {
                    break;
                }
                let Some(t) = next_timeout() else {
                    timed_out = true;
                    break;
                };
                let Ok(url) = endpoint_url(&origin, path) else {
                    continue;
                };
                match self.probe_get(&url, false, t, scope)? {
                    ProbeOutcome::Body(text) => match kind {
                        LocalProbe::Props => {
                            match parse_llamacpp_props_probe(&text, &self.http.model) {
                                PropsProbeMatch::Matched(cap) => discovered.merge(cap),
                                PropsProbeMatch::Anonymous(cap) if allow_anonymous_props => {
                                    discovered.merge(cap);
                                }
                                PropsProbeMatch::Anonymous(_) | PropsProbeMatch::Unmatched => {}
                            }
                        }
                        LocalProbe::ModelsList => {
                            if let ModelsProbeMatch::Matched { capacity, .. } =
                                parse_openai_models_probe(&text, &self.http.model)
                            {
                                discovered.merge(capacity);
                            }
                        }
                        LocalProbe::OllamaPs => {
                            discovered.merge(parse_ollama_ps_capacity(&text, &self.http.model));
                        }
                    },
                    ProbeOutcome::TransportError => break,
                    ProbeOutcome::NotAvailable => {}
                }
            }
        }

        Ok((discovered, !timed_out))
    }

    fn post_chat(
        &self,
        prompt: &str,
        schema: &Value,
        schema_tokens: usize,
        format: ChatFormat,
        timeout: Duration,
        scope: Option<&RequestScope<'_>>,
    ) -> Result<ChatPostOutcome> {
        let mut req = self
            .http
            .agent
            .post(&self.http.url)
            .config()
            .max_redirects(0)
            .https_only(crate::http::is_https(&self.http.url))
            .timeout_global(Some(timeout))
            .build()
            .header("Content-Type", "application/json");
        if let Some(key) = &self.http.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        let check_cancelled = || match scope {
            None | Some(RequestScope::Windows { .. }) => Ok(()),
            Some(scope) => scope.check_cancelled(),
        };
        let (cap, dispatch_limit) = self.dispatch_budget();
        let enforce_transcript_budget = matches!(scope, Some(RequestScope::Transcript { .. }));
        let mut sent_payload = None;
        let sent = provider_dispatch(
            self.http.outbound.as_ref(),
            Some(&self.http.model),
            scope,
            |ending| {
                let body = request_body(
                    &self.http.model,
                    &format!("{prompt}{ending}"),
                    schema,
                    format.structured,
                    format.include_temperature,
                );
                let serialized = body.to_string();
                // Ensure the exact serialized payload (including authorized
                // `<vocabulary>`, JSON escaping, and `json_object` fallback
                // schema) fits the active effective/shrunk context limit (or
                // conservative 8k default when capacity is unknown) before
                // sending.
                if enforce_transcript_budget {
                    let known = cap.effective_tokens();
                    let base_limit = known.unwrap_or(DEFAULT_CONSERVATIVE_CONTEXT_TOKENS);
                    let limit = dispatch_limit.map_or(base_limit, |d| d.min(base_limit));
                    if !PromptBudget::fits_dispatched_wire(
                        limit,
                        cap.max_output_tokens,
                        &serialized,
                        prompt,
                        ending,
                        schema_tokens,
                    ) {
                        return Err(context_limit_error(&self.http.id, known));
                    }
                    sent_payload = Some((serialized.clone(), ending.to_owned()));
                }
                Ok(req.send(serialized))
            },
        )?;
        check_cancelled()?;
        if matches!(scope, Some(RequestScope::Dictation { .. })) {
            let reply = read_reply_with_limit(&self.http.id, sent, self.http.reply_limit, true);
            check_cancelled()?;
            return reply.map(|result| match result {
                Ok(text) => ChatPostOutcome::Ok {
                    text,
                    sent_payload: None,
                },
                Err(status) => ChatPostOutcome::HttpStatus(status),
            });
        }
        let mut resp = sent.map_err(|e| {
            Error::Inference(format!(
                "{}: request failed ({})",
                self.http.id,
                error_kind(&e)
            ))
        })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            if enforce_transcript_budget && matches!(status, 400 | 413 | 422) {
                // Inspect bounded error text in memory only; never log or return it.
                let hint_body =
                    crate::http::read_bounded_utf8(resp.body_mut(), MAX_ERROR_HINT_BYTES).ok();
                if inspect_http_content_filter_error(hint_body.as_deref()) {
                    return Ok(ChatPostOutcome::ContentFiltered);
                }
                if let Some(reported) = inspect_http_context_error(status, hint_body.as_deref()) {
                    return Ok(ChatPostOutcome::ContextLimit(reported));
                }
            }
            return Ok(ChatPostOutcome::HttpStatus(status));
        }
        let text = crate::http::read_bounded_utf8(resp.body_mut(), self.http.reply_limit).map_err(
            |e| {
                Error::Inference(format!(
                    "{}: reading the reply failed ({})",
                    self.http.id,
                    error_kind(&e)
                ))
            },
        )?;
        check_cancelled()?;
        Ok(ChatPostOutcome::Ok { text, sent_payload })
    }

    fn complete(
        &self,
        prompt: &str,
        schema: &Value,
        timeout: Duration,
        scope: Option<&RequestScope<'_>>,
    ) -> Result<Completion> {
        let started = std::time::Instant::now();
        let use_structured = !self.json_schema_unsupported.load(Ordering::Relaxed);
        let use_temperature = !self.temperature_unsupported.load(Ordering::Relaxed);
        let schema_tokens = schema_overhead_tokens(schema);
        let mut attempts = Vec::with_capacity(3);
        attempts.push((use_structured, use_temperature));
        if use_temperature {
            attempts.push((use_structured, false));
        }
        if use_structured {
            attempts.push((false, false));
        }
        let mut succeeded = None;
        for (idx, &(structured, include_temperature)) in attempts.iter().enumerate() {
            let left = if idx == 0 {
                timeout
            } else {
                timeout.saturating_sub(started.elapsed())
            };
            match self.post_chat(
                prompt,
                schema,
                schema_tokens,
                ChatFormat {
                    structured,
                    include_temperature,
                },
                left,
                scope,
            )? {
                ChatPostOutcome::Ok { text, sent_payload } => {
                    succeeded = Some((text, sent_payload, structured, include_temperature));
                    break;
                }
                ChatPostOutcome::ContextLimit(reported) => {
                    if let Some(limit) = reported {
                        self.tighten_capacity_from_error(limit);
                    }
                    return Err(context_limit_error(&self.http.id, reported));
                }
                ChatPostOutcome::ContentFiltered => {
                    return Err(Error::Inference(format!(
                        "{}: {ABNORMAL_FINISH_MARKER}",
                        self.http.id
                    )));
                }
                // Reasoning models reject `temperature: 0` with 400/422, and
                // servers without structured outputs reject `json_schema`.
                // Every resend goes through `post_chat` (consent + cancellation).
                ChatPostOutcome::HttpStatus(400 | 422) if idx + 1 < attempts.len() => continue,
                ChatPostOutcome::HttpStatus(status) => {
                    return Err(Error::Inference(format!("{}: HTTP {status}", self.http.id)));
                }
            }
        }
        let (text, sent_payload, structured, include_temperature) =
            succeeded.expect("attempts is non-empty and terminates via break or return");
        let mut reply = reply_content(&self.http.id, &text, scope)?;
        check_reply(&mut reply.value, schema)
            .map_err(|e| Error::Schema(format!("{}: {e}", self.http.id)))?;
        if !structured {
            self.json_schema_unsupported.store(true, Ordering::Relaxed);
        }
        // Only cache `temperature_unsupported` when omitting `temperature`
        // succeeded at the same response format we started with; falling back
        // from `(json_schema, temp)` -> `(json_schema, no temp)` ->
        // `(json_object, no temp)` only proves `json_schema` failed, so the
        // next call probes `(json_object, temperature: 0)` once.
        if !include_temperature && structured == use_structured {
            self.temperature_unsupported.store(true, Ordering::Relaxed);
        }
        // Cold local servers (e.g. Ollama before the first request loads the
        // model) may expose the active session window only after the first
        // completion. Confirm once after the first 2xx transcript reply (after
        // refusal/schema checks) and trigger a replan if what was just sent
        // exceeded the newly revealed session window.
        if let Some(scope @ RequestScope::Transcript { .. }) = scope
            && let Some((serialized, ending)) = sent_payload
            && self.local_origin_for_session_probes().is_some()
        {
            let needs_post_load_probe = {
                let state = self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
                state.probed && !state.capacity.has_session_limit() && !state.post_load_probed
            };
            if needs_post_load_probe {
                let left = timeout.saturating_sub(started.elapsed());
                if !left.is_zero() {
                    match self.probe_context_capacity(left, scope) {
                        Ok((discovered, completed)) => {
                            let mut state =
                                self.capacity.lock().unwrap_or_else(PoisonError::into_inner);
                            state.capacity.merge(discovered);
                            if completed || state.capacity.has_session_limit() {
                                state.post_load_probed = true;
                            }
                            if let Some(revealed) = state.capacity.session_tokens {
                                let max_out = state.capacity.max_output_tokens;
                                drop(state);
                                if !PromptBudget::fits_dispatched_wire(
                                    revealed,
                                    max_out,
                                    &serialized,
                                    prompt,
                                    &ending,
                                    schema_tokens,
                                ) {
                                    return Err(context_limit_error(&self.http.id, Some(revealed)));
                                }
                            }
                        }
                        Err(e) if e.code() == "consent_required" => {
                            // Consent changed while this already-authorized
                            // reply was in flight: zero probe GETs were sent
                            // and the finished reply stays usable (design §8.4).
                            self.capacity
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .post_load_probed = true;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Ok(reply)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn dictation_reply_requires_one_complete_json_object() {
        let scope = RequestScope::Dictation {
            cancelled: None,
            source: crate::outbound::DictationSource::Live(&|| true),
        };
        let body = |content| json!({"choices": [{"message": {"content": content}}]}).to_string();
        for content in [
            r#"Here is the transcription: {"text":"one"}"#,
            "{\"text\":\"one\"}\n{\"text\":\"two\"}",
            r#"{"text":"one","text":"two"}"#,
        ] {
            assert!(reply_content("test", &body(content), Some(&scope)).is_err());
        }
        let reply = reply_content("test", &body(r#"{"text":"one"}"#), Some(&scope)).unwrap();
        assert_eq!(reply.value, json!({"text": "one"}));
        let content = r#"{"text":"synthetic"}"#;
        for choice in [
            json!({"finish_reason":"length", "message":{"content":content}}),
            json!({"finish_reason":"recitation", "message":{"content":content}}),
            json!({"finish_reason":"model_length", "message":{"content":content}}),
            json!({"finishReason":"aborted", "message":{"content":content}}),
            json!({"error":{"type":"safety"}, "message":{"content":content}}),
            json!({"prompt_filter_result":{"category":{"filtered":true}}, "message":{"content":content}}),
            json!({"error":{"refusal":"private"}, "message":{"content":content}}),
            json!({"error":{"innererror":{"truncated":true}}, "message":{"content":content}}),
            json!({"error":{"inner_error":{"blocked":true}}, "message":{"content":content}}),
            json!({"finish_reason":"stop", "stop_reason":"max_tokens", "message":{"content":content}}),
            json!({"finish_reason":"content_filter", "message":{"content":content}}),
            json!({"message":{"refusal":"private", "content":content}}),
            json!({"content_filter_results":{"category":{"filtered":true}}, "message":{"content":content}}),
            json!({"message":{"content":content,"prompt_filter_results":[{"content_filter_results":{"category":{"filtered":true}}}]}}),
            json!({"error":{"innererror":{"code":"ResponsibleAIPolicyViolation"}}, "message":{"content":content}}),
        ] {
            let body = json!({"choices":[choice]}).to_string();
            let error = reply_content("test", &body, Some(&scope)).unwrap_err();
            assert_eq!(error.code(), "dictation_reply_blocked");
            assert!(!error.to_string().contains("private"));
        }
        let duplicate =
            r#"{"choices":[{"message":{"content":"{}","content":"{\"text\":\"last\"}"}}]}"#;
        assert!(reply_content("test", duplicate, Some(&scope)).is_err());
        for stop in [json!(null), json!(128009), json!("<|end|>")] {
            let body = json!({"choices":[{"finish_reason":"stop", "stop_reason":stop,
                "content_filter_results":{"category":{"filtered":false}},
                "message":{"refusal":null, "content":content}}]})
            .to_string();
            assert_eq!(
                reply_content("test", &body, Some(&scope)).unwrap().value["text"],
                "synthetic"
            );
        }

        // Dictation scope preserves original HTTP 400/422 compatibility retries
        // and HTTP 413 status handling without context-limit short-circuiting.
        let reg = ProviderRegistry::builtin().unwrap();
        let schema = json!({"type":"object","required":["text"],"properties":{"text":{"type":"string"}},"additionalProperties":false});
        let ctx_err = json!({
            "error": {
                "code": "context_length_exceeded",
                "message": "The maximum context length is 4096 tokens",
                "n_ctx": 4096
            }
        })
        .to_string()
        .into_bytes();
        let ok_http = json!({
            "choices": [{"finish_reason": "stop", "message": {"content": r#"{"text":"Hello"}"#}}]
        })
        .to_string()
        .into_bytes();
        let (base, server) = serve_sequence(vec![
            (400, String::new(), ctx_err.clone()),
            (422, String::new(), ctx_err.clone()),
            (200, String::new(), ok_http),
            (413, String::new(), ctx_err),
        ]);
        let profile = tempfile::tempdir().unwrap();
        let entry = reg.get("openai-http").unwrap();
        let mut config = broscribe_core::config::Config::default();
        config.providers.insert(
            entry.id.clone(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("local-model".into()),
                base_url: Some(base),
                ..Default::default()
            },
        );
        config.save(profile.path()).unwrap();
        let p = OpenAiHttpProvider::new(
            entry,
            config.provider(&entry.id).unwrap(),
            None,
            None,
            &ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                entry,
                crate::outbound::Selection::Explicit,
                Some("local-model"),
            )
            .unwrap(),
        );
        let out = p
            .complete_scoped("Hello.", &schema, Duration::from_secs(5), &scope)
            .unwrap();
        assert_eq!(out.value, json!({"text": "Hello"}));
        assert_eq!(p.context_capacity().session_tokens, None);
        let err_413 = p
            .complete_scoped("Hello.", &schema, Duration::from_secs(5), &scope)
            .unwrap_err();
        assert!(err_413.to_string().contains("HTTP 413"), "{err_413}");
        assert_eq!(crate::llm::parse_context_limit_error(&err_413), None);
        assert_eq!(p.context_capacity().session_tokens, None);
        assert_eq!(server.join().unwrap().len(), 4);
    }

    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::llm::registry::ProviderRegistry;

    #[test]
    fn urls() {
        assert_eq!(
            endpoint_url("https://api.example.org/v1/", "chat/completions").unwrap(),
            "https://api.example.org/v1/chat/completions"
        );
        assert!(endpoint_url("http://localhost:11434/v1", "chat/completions").is_ok());
        assert!(endpoint_url("http://127.0.0.1:1234/v1", "x").is_ok());
        assert!(endpoint_url("http://[::1]:8080/v1", "x").is_ok());
        assert!(endpoint_url("http://example.org/v1", "x").is_err());
        assert!(endpoint_url("https://user:pw@example.org/v1", "x").is_err());
        assert!(endpoint_url("file:///etc", "x").is_err());
        assert!(endpoint_url("example.org", "x").is_err());
    }

    #[test]
    fn origins_are_normalised() {
        for (base, origin) in [
            ("https://API.Example.org/v1", "https://api.example.org"),
            ("HTTPS://api.example.org:443/v1/", "https://api.example.org"),
            (
                "https://api.example.org:8443/x",
                "https://api.example.org:8443",
            ),
            ("http://localhost:11434/v1", "http://localhost:11434"),
            ("http://127.0.0.1:80/v1", "http://127.0.0.1"),
            ("http://[::1]:8080/v1", "http://[::1]:8080"),
        ] {
            assert_eq!(normalized_origin(base).unwrap(), origin, "{base}");
        }
        assert_ne!(
            normalized_origin("https://a.example.org/v1").unwrap(),
            normalized_origin("https://b.example.org/v1").unwrap()
        );
        assert!(normalized_origin("https://example.org:notaport/v1").is_err());
        assert!(endpoint_url("https://example.org:99999/v1", "x").is_err());
    }

    #[test]
    fn secret_key_name() {
        assert_eq!(
            api_key_secret("openai-http"),
            "provider/openai-http/api_key"
        );
    }

    fn ctx() -> ExecutionContext {
        crate::execution::test_context().1
    }

    #[test]
    fn needs_consent_base_url_and_model() {
        let reg = ProviderRegistry::builtin().unwrap();
        let e = reg.get("openai-http").unwrap();
        let x = ctx();
        let mut cfg = ProviderConfig {
            enabled: true,
            consented_at: None,
            model: Some("m".into()),
            base_url: Some("http://localhost:1/v1".into()),
            ..Default::default()
        };
        assert!(OpenAiHttpProvider::new(e, &cfg, None, None, &x).is_err());
        cfg.consented_at = Some(broscribe_core::schema::now());
        assert!(OpenAiHttpProvider::new(e, &cfg, None, None, &x).is_ok());
        cfg.model = None;
        assert!(OpenAiHttpProvider::new(e, &cfg, None, None, &x).is_err());
        // A model chosen for the run is enough, and it is validated.
        let p = OpenAiHttpProvider::new(e, &cfg, None, Some("chosen-1"), &x).unwrap();
        assert_eq!(p.model(), Some("chosen-1"));
        for bad in ["", "-x", "a b", "a\nb"] {
            let err = OpenAiHttpProvider::new(e, &cfg, None, Some(bad), &x).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{bad:?}");
        }
    }

    #[test]
    fn https_needs_the_os_trust_store_and_loopback_does_not() {
        use broscribe_platform::fakes::{FakeProcessTreeControl, FakeTrustStore};
        let reg = ProviderRegistry::builtin().unwrap();
        let e = reg.get("openai-http").unwrap();
        let cfg = |base: &str| ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("m".into()),
            base_url: Some(base.into()),
            ..Default::default()
        };
        let unavailable = ctx();
        let err =
            OpenAiHttpProvider::new(e, &cfg("https://127.0.0.1:1/v1"), None, None, &unavailable)
                .unwrap_err();
        assert_eq!(err.code(), crate::TRUST_STORE_UNAVAILABLE, "{err}");
        let local =
            OpenAiHttpProvider::new(e, &cfg("http://127.0.0.1:1/v1"), None, None, &unavailable);
        assert!(!local.unwrap().is_remote_server(), "needs no trust store");
        let trust = std::sync::Arc::new(FakeTrustStore::default());
        *trust.policy.lock().unwrap() = Some(broscribe_platform::TlsTrust::Certificates(vec![
            vec![0x30, 0x03, 0x02, 0x01, 0x01],
        ]));
        let system = ExecutionContext::new(
            std::sync::Arc::new(FakeProcessTreeControl::default()),
            trust,
        );
        let local_https =
            OpenAiHttpProvider::new(e, &cfg("https://127.0.0.1:1/v1"), None, None, &system);
        assert!(!local_https.unwrap().is_remote_server());
        for loopback in [
            "https://[0:0:0:0:0:0:0:1]:8443/v1",
            "https://[::ffff:127.0.0.1]:8443/v1",
            "https://localhost.:8443/v1",
        ] {
            let p = OpenAiHttpProvider::new(e, &cfg(loopback), None, None, &system).unwrap();
            assert!(!p.is_remote_server(), "{loopback}");
        }
        for remote_url in [
            "https://api.example.org/v1",
            "https://[::ffff:203.0.113.1]:8443/v1",
        ] {
            let p = OpenAiHttpProvider::new(e, &cfg(remote_url), None, None, &system).unwrap();
            assert!(p.is_remote_server(), "{remote_url}");
        }
        let mut query_entry = e.clone();
        query_entry.endpoint = Some("chat/completions?api-version=2024-02-01".into());
        let query_remote = OpenAiHttpProvider::new(
            &query_entry,
            &cfg("https://api.example.org/v1"),
            None,
            None,
            &system,
        )
        .unwrap();
        assert!(query_remote.is_remote_server());
        assert!(!crate::llm::FakeLlm::new("default").is_remote_server());
    }

    #[test]
    fn configured_model_names_are_validated_like_overrides() {
        let reg = ProviderRegistry::builtin().unwrap();
        let e = reg.get("openai-http").unwrap();
        for bad in ["-x", "a b", "a\nb", "--help"] {
            let cfg = ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some(bad.into()),
                base_url: Some("http://localhost:1/v1".into()),
                ..Default::default()
            };
            let err = OpenAiHttpProvider::new(e, &cfg, None, None, &ctx()).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{bad:?}");
        }
    }

    #[test]
    fn chosen_model_replaces_the_configured_one() {
        let reg = ProviderRegistry::builtin().unwrap();
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("configured".into()),
            base_url: Some("http://localhost:1/v1".into()),
            ..Default::default()
        };
        let e = reg.get("openai-http").unwrap();
        let x = ctx();
        let p = OpenAiHttpProvider::new(e, &cfg, None, Some("chosen"), &x).unwrap();
        assert_eq!(p.model(), Some("chosen"));
        let p = OpenAiHttpProvider::new(e, &cfg, None, None, &x).unwrap();
        assert_eq!(p.model(), Some("configured"));
    }

    #[test]
    fn debug_redacts_key() {
        let reg = ProviderRegistry::builtin().unwrap();
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("m".into()),
            base_url: Some("http://localhost:1/v1".into()),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(
            reg.get("openai-http").unwrap(),
            &cfg,
            Some("sk-test-123".into()),
            None,
            &ctx(),
        )
        .unwrap();
        assert!(!format!("{p:?}").contains("sk-test-123"));
    }

    fn read_request(stream: &mut impl Read) -> String {
        let mut reader = BufReader::new(stream);
        let mut request = String::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line).unwrap(),
                0,
                "EOF in HTTP headers"
            );
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).unwrap();
        request.push_str(std::str::from_utf8(&body).unwrap());
        request
    }

    /// One-request HTTP server on loopback answering `status` + `body`;
    /// returns the request it received.
    pub(crate) fn serve_once(
        status: u16,
        body: String,
    ) -> (String, std::thread::JoinHandle<String>) {
        serve_once_with(status, body, String::new(), || {})
    }

    pub(crate) fn serve_once_with(
        status: u16,
        body: String,
        headers: String,
        on_request: impl FnOnce() + Send + 'static,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            on_request();
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            request
        });
        (format!("http://127.0.0.1:{port}/v1"), handle)
    }

    #[test]
    fn compatibility_retry_checks_consent_after_the_first_http_response() {
        use crate::outbound::Selection;
        use broscribe_core::config::Config;
        let profile = tempfile::tempdir().unwrap();
        let data = profile.path().to_owned();
        let id = "openai-http";
        let (base, server) = serve_once_with(400, "{}".into(), String::new(), move || {
            Config::update(&data, |current| {
                current.providers.get_mut(id).unwrap().enabled = false;
                Ok(())
            })
            .unwrap();
        });
        let mut config = Config::default();
        config.providers.insert(
            id.into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some(base),
                ..Default::default()
            },
        );
        config.save(profile.path()).unwrap();
        let registry = ProviderRegistry::builtin().unwrap();
        let provider = OpenAiHttpProvider::new(
            registry.get(id).unwrap(),
            config.provider(id).unwrap(),
            None,
            None,
            &ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                registry.get(id).unwrap(),
                Selection::Explicit,
                Some("synthetic-model"),
            )
            .unwrap(),
        );
        let failure = provider
            .complete_scoped(
                "synthetic summary or template transcript",
                &json!({}),
                Duration::from_secs(2),
                &RequestScope::Direct,
            )
            .unwrap_err();
        assert_eq!(failure.code(), "consent_required");
        assert!(server.join().unwrap().contains("json_schema"));
    }

    #[test]
    fn dictation_checks_focus_again_on_http_compatibility_resend() {
        use crate::outbound::{DictationSource, Selection};
        use broscribe_core::config::Config;
        let profile = tempfile::tempdir().unwrap();
        let id = "openai-http";
        let (base, server) = serve_once(400, "{}".into());
        let mut config = Config::default();
        config.providers.insert(
            id.into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some(base),
                ..Default::default()
            },
        );
        config.save(profile.path()).unwrap();
        let registry = ProviderRegistry::builtin().unwrap();
        let entry = registry.get(id).unwrap();
        let provider =
            OpenAiHttpProvider::new(entry, config.provider(id).unwrap(), None, None, &ctx())
                .unwrap()
                .with_outbound(
                    OutboundProvider::capture(
                        profile.path(),
                        &config,
                        entry,
                        Selection::Explicit,
                        Some("synthetic-model"),
                    )
                    .unwrap(),
                );
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let verify = || checks.fetch_add(1, Ordering::Relaxed) == 0;
        let failure = provider
            .complete_scoped(
                "Synthetic.",
                &json!({}),
                Duration::from_secs(2),
                &RequestScope::Dictation {
                    cancelled: None,
                    source: DictationSource::Live(&verify),
                },
            )
            .unwrap_err();
        assert_eq!(failure.code(), "dictation_target_blocked");
        assert_eq!(checks.load(Ordering::Relaxed), 2);
        assert!(server.join().unwrap().contains("json_schema"));
    }

    #[test]
    fn chat_does_not_follow_redirects_to_another_destination() {
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let (base, first) = serve_once_with(
            307,
            String::new(),
            format!("Location: http://{}\r\n", other.local_addr().unwrap()),
            || {},
        );
        let reg = ProviderRegistry::builtin().unwrap();
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("synthetic".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let provider =
            OpenAiHttpProvider::new(reg.get("openai-http").unwrap(), &cfg, None, None, &ctx())
                .unwrap();
        let error = provider
            .complete_json("synthetic transcript", &json!({}), Duration::from_secs(2))
            .unwrap_err();
        assert!(error.to_string().contains("HTTP 307"), "{error}");
        assert!(first.join().unwrap().contains("synthetic transcript"));
        assert_eq!(
            other.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn structured_request_and_validation() {
        let content = serde_json::to_string(&json!({"summary": "ok"})).unwrap();
        let reply = json!({"choices": [{"message": {"role": "assistant", "content": content}}]});
        let (base, server) = serve_once(200, reply.to_string());
        let reg = ProviderRegistry::builtin().unwrap();
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("local-model".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(
            reg.get("openai-http").unwrap(),
            &cfg,
            Some("sk-test".into()),
            None,
            &ctx(),
        )
        .unwrap();
        let schema = json!({"type":"object","required":["summary"],"properties":{"summary":{"type":"string"}}});
        let out = p
            .complete_json("synthetic prompt", &schema, Duration::from_secs(10))
            .unwrap();
        assert_eq!(out.value, json!({"summary": "ok"}));
        assert_eq!(out.reported_model, None, "the response named no model");
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/chat/completions"));
        assert!(
            request.contains("authorization: Bearer sk-test")
                || request.contains("Authorization: Bearer sk-test")
        );
        assert!(request.contains("\"json_schema\""));
    }

    #[test]
    fn response_model_is_reported() {
        let content = serde_json::to_string(&json!({"summary": "ok"})).unwrap();
        let reply = json!({
            "model": "local-model-2026-11",
            "choices": [{"message": {"role": "assistant", "content": content}}]
        });
        let (base, server) = serve_once(200, reply.to_string());
        let reg = ProviderRegistry::builtin().unwrap();
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("local-model".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(reg.get("openai-http").unwrap(), &cfg, None, None, &ctx())
            .unwrap();
        let schema = json!({"type":"object","required":["summary"],"properties":{"summary":{"type":"string"}}});
        let out = p
            .complete_json("synthetic prompt", &schema, Duration::from_secs(10))
            .unwrap();
        server.join().unwrap();
        assert_eq!(out.reported_model.as_deref(), Some("local-model-2026-11"));
        assert_eq!(p.model(), Some("local-model"));

        // Invalid or missing names are ignored.
        let body = |model: Value| {
            json!({"model": model, "choices": [{"message": {"content": content}}]}).to_string()
        };
        for bad in [json!("two words"), json!(""), json!(7), json!("-x")] {
            let out = reply_content("t", &body(bad.clone()), None).unwrap();
            assert_eq!(out.reported_model, None, "{bad}");
        }
    }

    /// Multi-request loopback server recording every raw HTTP request (headers + body).
    pub(crate) fn serve_sequence(
        responses: Vec<(u16, String, Vec<u8>)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, extra_headers, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                seen.push(read_request(&mut stream));
                let reply_head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
                    body.len()
                );
                let _ = stream.write_all(reply_head.as_bytes());
                let _ = stream.write_all(&body);
            }
            seen
        });
        (format!("http://127.0.0.1:{port}/v1"), handle)
    }

    #[test]
    fn json_schema_rejection_is_cached_across_subsequent_calls() {
        let reg = ProviderRegistry::builtin().unwrap();
        let schema = json!({"type":"object","required":["summary"],"properties":{"summary":{"type":"string"}}});
        let ok_reply = json!({
            "choices": [{"message": {"role": "assistant", "content": r#"{"summary":"ok"}"#}}]
        })
        .to_string()
        .into_bytes();

        for reject_status in [400u16, 422u16] {
            let run_chunks = |label: &str, expected_chunks: &[u8], responses| {
                let (base, server) = serve_sequence(responses);
                let cfg = ProviderConfig {
                    enabled: true,
                    consented_at: Some(broscribe_core::schema::now()),
                    model: Some("local-model".into()),
                    base_url: Some(base),
                    ..Default::default()
                };
                let p = OpenAiHttpProvider::new(
                    reg.get("openai-http").unwrap(),
                    &cfg,
                    None,
                    None,
                    &ctx(),
                )
                .unwrap();
                for chunk in 0..3 {
                    let out = p
                        .complete_json(
                            &format!("synthetic {label} {chunk}"),
                            &schema,
                            Duration::from_secs(10),
                        )
                        .unwrap();
                    assert_eq!(out.value, json!({"summary": "ok"}));
                }
                let requests = server.join().unwrap();
                for (request, chunk) in requests.iter().zip(expected_chunks) {
                    assert!(
                        request.contains(&format!("synthetic {label} {chunk}")),
                        "status {reject_status}: expected {label} {chunk}"
                    );
                }
                requests
            };

            // 1. Server rejects only `json_schema` and accepts `json_object`
            // with `temperature: 0`: Call 1 falls back to `(json_object, no temp)`
            // and caches only `json_schema_unsupported`, so Calls 2..3 keep
            // `temperature: 0` with `json_object`.
            let requests = run_chunks(
                "chunk",
                &[0, 0, 0, 1, 2],
                vec![
                    (reject_status, String::new(), b"{}".to_vec()),
                    (reject_status, String::new(), b"{}".to_vec()),
                    (200, String::new(), ok_reply.clone()),
                    (200, String::new(), ok_reply.clone()),
                    (200, String::new(), ok_reply.clone()),
                ],
            );
            assert!(requests[0].contains("\"json_schema\""));
            assert!(requests[0].contains("\"temperature\":0"));
            assert!(requests[1].contains("\"json_schema\""));
            assert!(!requests[1].contains("\"temperature\""));
            assert!(requests[2].contains("\"json_object\""));
            assert!(!requests[2].contains("\"temperature\""));
            assert!(requests[3].contains("\"json_object\""));
            assert!(!requests[3].contains("\"json_schema\""));
            assert!(requests[3].contains("\"temperature\":0"));
            assert!(requests[4].contains("\"json_object\""));
            assert!(!requests[4].contains("\"json_schema\""));
            assert!(requests[4].contains("\"temperature\":0"));

            // 2. Server rejects both `json_schema` and `temperature: 0`:
            // Call 1 caches `json_schema_unsupported`, Call 2 probes
            // `(json_object, temp: 0)` once and caches `temperature_unsupported`,
            // and Call 3 sends a single `(json_object, no temp)` request.
            let requests = run_chunks(
                "both",
                &[0, 0, 0, 1, 1, 2],
                vec![
                    (reject_status, String::new(), b"{}".to_vec()),
                    (reject_status, String::new(), b"{}".to_vec()),
                    (200, String::new(), ok_reply.clone()),
                    (reject_status, String::new(), b"{}".to_vec()),
                    (200, String::new(), ok_reply.clone()),
                    (200, String::new(), ok_reply.clone()),
                ],
            );
            assert!(requests[3].contains("\"json_object\""));
            assert!(requests[3].contains("\"temperature\":0"));
            assert!(requests[4].contains("\"json_object\""));
            assert!(!requests[4].contains("\"temperature\""));
            assert!(requests[5].contains("\"json_object\""));
            assert!(!requests[5].contains("\"json_schema\""));
            assert!(!requests[5].contains("\"temperature\""));
        }
    }

    #[test]
    fn reasoning_model_rejecting_temperature_keeps_json_schema_and_caches_omission() {
        let reg = ProviderRegistry::builtin().unwrap();
        let schema = json!({"type":"object","required":["summary"],"properties":{"summary":{"type":"string"}}});
        let ok_reply = json!({
            "choices": [{"message": {"role": "assistant", "content": r#"{"summary":"ok"}"#}}]
        })
        .to_string();

        // Loopback server enforcing the reasoning-model rule: reject any body
        // containing `temperature` with HTTP 400, accept `json_schema` without it.
        // Stoppable and deadline-bounded so an unexpected request count fails
        // fast instead of hanging in `join()`.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        struct StopOnDrop(std::sync::Arc<AtomicBool>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _stop_guard = StopOnDrop(stop.clone());
        let reply_for_thread = ok_reply.clone();
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !stop_server.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(conn) => conn,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("accept failed: {e}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                let mut eof = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        eof = true;
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                if eof {
                    continue;
                }
                let mut req_body = vec![0u8; len];
                reader.read_exact(&mut req_body).unwrap();
                let parsed: Value = serde_json::from_slice(&req_body).unwrap();
                let has_temperature = parsed.get("temperature").is_some();
                bodies.push(parsed);
                let (status, body) = if has_temperature {
                    (
                        400,
                        r#"{"error":{"message":"Unsupported value: 'temperature' does not support 0"}}"#,
                    )
                } else {
                    (200, reply_for_thread.as_str())
                };
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            bodies
        });

        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("synthetic-reasoning-model".into()),
            base_url: Some(format!("http://127.0.0.1:{port}/v1")),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(reg.get("openai-http").unwrap(), &cfg, None, None, &ctx())
            .unwrap();
        for chunk in 0..3 {
            let out = p
                .complete_json(
                    &format!("synthetic chunk {chunk}"),
                    &schema,
                    Duration::from_secs(10),
                )
                .unwrap();
            assert_eq!(out.value, json!({"summary": "ok"}));
        }
        stop.store(true, Ordering::Release);
        let bodies = server.join().unwrap();
        assert_eq!(
            bodies.len(),
            4,
            "2 requests on call 1 + 1 each on calls 2..3"
        );
        assert_eq!(bodies[0].get("temperature"), Some(&json!(0)));
        assert_eq!(
            bodies[0].pointer("/response_format/type"),
            Some(&json!("json_schema"))
        );
        for (i, body) in bodies.iter().enumerate().skip(1) {
            assert!(
                body.get("temperature").is_none(),
                "request {i} must omit temperature"
            );
            assert_eq!(
                body.pointer("/response_format/type"),
                Some(&json!("json_schema")),
                "request {i} must keep json_schema"
            );
        }
    }

    #[test]
    fn json_schema_fallback_failure_does_not_poison_cache() {
        let reg = ProviderRegistry::builtin().unwrap();
        let schema = json!({"type":"object","required":["summary"],"properties":{"summary":{"type":"string"}}});
        let ok_reply = json!({
            "choices": [{"message": {"role": "assistant", "content": r#"{"summary":"ok"}"#}}]
        })
        .to_string()
        .into_bytes();

        for (first_status, fallback_status) in [(400u16, 503u16), (422u16, 429u16)] {
            let (base, server) = serve_sequence(vec![
                // Call 1: json_schema+temp gets 400/422, json_schema without temp gets 503/429.
                (first_status, String::new(), b"{}".to_vec()),
                (fallback_status, String::new(), b"{}".to_vec()),
                // Call 2: must STILL try json_schema+temperature because fallback never succeeded.
                (200, String::new(), ok_reply.clone()),
            ]);
            let cfg = ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("local-model".into()),
                base_url: Some(base),
                ..Default::default()
            };
            let p =
                OpenAiHttpProvider::new(reg.get("openai-http").unwrap(), &cfg, None, None, &ctx())
                    .unwrap();
            let err = p
                .complete_json("synthetic call 1", &schema, Duration::from_secs(10))
                .unwrap_err();
            assert!(
                err.to_string().contains(&format!("HTTP {fallback_status}")),
                "{err}"
            );

            let out = p
                .complete_json("synthetic call 2", &schema, Duration::from_secs(10))
                .unwrap();
            assert_eq!(out.value, json!({"summary": "ok"}));

            let requests = server.join().unwrap();
            assert!(requests[0].contains("\"json_schema\""));
            assert!(requests[0].contains("\"temperature\":0"));
            assert!(requests[1].contains("\"json_schema\""));
            assert!(!requests[1].contains("\"temperature\""));
            assert!(
                requests[2].contains("\"json_schema\"")
                    && requests[2].contains("\"temperature\":0"),
                "transient fallback failure ({first_status}->{fallback_status}) poisoned cache"
            );
        }

        // A 200 fallback reply that fails parsing/schema validation also must not poison cache.
        let (base, server) = serve_sequence(vec![
            (400, String::new(), b"{}".to_vec()),
            (400, String::new(), b"{}".to_vec()),
            (200, String::new(), b"not-json".to_vec()),
            (200, String::new(), ok_reply),
        ]);
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("local-model".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(reg.get("openai-http").unwrap(), &cfg, None, None, &ctx())
            .unwrap();
        let err = p
            .complete_json("synthetic call 1", &schema, Duration::from_secs(10))
            .unwrap_err();
        assert_eq!(err.code(), "schema", "{err}");
        let out = p
            .complete_json("synthetic call 2", &schema, Duration::from_secs(10))
            .unwrap();
        assert_eq!(out.value, json!({"summary": "ok"}));
        let requests = server.join().unwrap();
        assert!(requests[0].contains("\"json_schema\""));
        assert!(requests[1].contains("\"json_schema\""));
        assert!(requests[2].contains("\"json_object\""));
        assert!(
            requests[3].contains("\"json_schema\"") && requests[3].contains("\"temperature\":0"),
            "malformed 200 fallback reply poisoned cache"
        );
    }

    #[test]
    fn decompressed_reply_exceeding_limit_reports_reply_too_large() {
        let reg = ProviderRegistry::builtin().unwrap();
        let bomb = crate::http::test_gzip::gzip_repeated_ascii(b' ', 65_536);
        assert!(bomb.len() < 1024);
        let (base, server) = serve_sequence(vec![(200, "Content-Encoding: gzip\r\n".into(), bomb)]);
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("local-model".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let mut p =
            OpenAiHttpProvider::new(reg.get("openai-http").unwrap(), &cfg, None, None, &ctx())
                .unwrap();
        p.http.reply_limit = 4096;
        let err = p
            .complete_json("synthetic prompt", &json!({}), Duration::from_secs(10))
            .unwrap_err();
        assert_eq!(err.code(), "inference");
        assert!(err.to_string().contains("reply too large"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn header_etag_enforces_rfc9110_syntax() {
        use crate::http::header_etag;
        for (raw, want) in [
            ("\"models-v1\"", Some("\"models-v1\"")),
            ("W/\"models-v1\"", Some("W/\"models-v1\"")),
            ("*", None),
            ("W/*", None),
            ("w/\"models-v1\"", None),
            ("\"has space\"", None),
            ("\"inner\"quote\"", None),
            ("unquoted", None),
        ] {
            let mut headers = ureq::http::HeaderMap::new();
            headers.insert("etag", raw.parse().unwrap());
            assert_eq!(header_etag(&headers).as_deref(), want, "etag={raw}");
        }
        let mut dup = ureq::http::HeaderMap::new();
        dup.append("etag", "\"v1\"".parse().unwrap());
        dup.append("etag", "\"v2\"".parse().unwrap());
        assert_eq!(header_etag(&dup), None);
    }

    fn serve_routed(
        max_requests: usize,
        mut route: impl FnMut(&str, &str) -> (u16, String, String) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..max_requests {
                let (mut stream, _) = listener.accept().unwrap();
                let req = read_request(&mut stream);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                let (status, headers, body) = route(path, &req);
                seen.push(req);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
            seen
        });
        (format!("http://127.0.0.1:{port}/v1"), handle)
    }

    #[test]
    fn discovers_session_capacity_separately_from_model_max_without_sending_transcript() {
        let reg = ProviderRegistry::builtin().unwrap();
        let entry = reg.get("openai-http").unwrap();

        // 1. llama.cpp server: `/v1/models` advertises 131k n_ctx_train while
        //    `/props` reports active session n_ctx = 4096. Session wins, and
        //    no Authorization header is sent to origin-root `/props`.
        let (base, server) = serve_routed(2, |path, _req| match path {
            "/v1/models" => (
                200,
                String::new(),
                r#"{"data":[{"id":"local","meta":{"n_ctx_train":131072}}]}"#.into(),
            ),
            "/props" => (
                200,
                String::new(),
                r#"{"default_generation_settings":{"n_ctx":4096}}"#.into(),
            ),
            _ => (404, String::new(), String::new()),
        });
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("local".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(entry, &cfg, Some("sk-local-secret".into()), None, &ctx())
            .unwrap();
        assert_eq!(p.context_capacity(), ContextCapacity::UNKNOWN);
        let cap = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap();
        assert_eq!(cap.session_tokens, Some(4_096));
        assert_eq!(cap.model_max_tokens, Some(131_072));
        assert_eq!(cap.effective_tokens(), Some(4_096));
        assert_eq!(p.context_capacity(), cap);
        let reqs = server.join().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].starts_with("GET /v1/models "));
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-local-secret")
        );
        assert!(reqs[1].starts_with("GET /props "));
        assert!(!reqs[1].to_ascii_lowercase().contains("authorization:"));
        assert!(reqs.iter().all(|r| !r.contains("chat/completions")));

        // 2. LM Studio v1 `/api/v1/models` and v0 `/api/v0/models` distinguish
        //    active loaded session window from max_context_length.
        let (base, server) = serve_routed(3, |path, _| {
            match path {
            "/v1/models" => (200, String::new(), r#"{"data":[{"id":"qwen2.5-7b"}]}"#.into()),
            "/api/v1/models" => (
                200,
                String::new(),
                r#"{"models":[{"key":"qwen2.5-7b","max_context_length":32768,"loaded_instances":[{"id":"qwen2.5-7b","config":{"context_length":8192}}]}]}"#.into(),
            ),
            _ => (404, String::new(), String::new()),
        }
        });
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("qwen2.5-7b".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(entry, &cfg, None, None, &ctx()).unwrap();
        let cap = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap();
        assert_eq!(cap.session_tokens, Some(8_192));
        assert_eq!(cap.model_max_tokens, Some(32_768));
        assert_eq!(cap.effective_tokens(), Some(8_192));
        server.join().unwrap();

        // 3. Ollama: `/api/ps` exposes active session context_length = 4096.
        let (base, server) = serve_routed(5, |path, _| match path {
            "/v1/models" => (
                200,
                String::new(),
                r#"{"data":[{"id":"llama3:latest"}]}"#.into(),
            ),
            "/api/ps" => (
                200,
                String::new(),
                r#"{"models":[{"name":"llama3:latest","context_length":4096}]}"#.into(),
            ),
            _ => (404, String::new(), String::new()),
        });
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("llama3".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(entry, &cfg, None, None, &ctx()).unwrap();
        let cap = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap();
        assert_eq!(cap.effective_tokens(), Some(4_096));
        server.join().unwrap();

        // 4. vLLM: `/v1/models` exposes active max_model_len = 32768 directly
        //    in 1 request without probing local-only paths.
        let (base, server) = serve_routed(1, |path, _| match path {
            "/v1/models" => (
                200,
                String::new(),
                r#"{"data":[{"id":"synthetic-32k","max_model_len":32768}]}"#.into(),
            ),
            _ => (404, String::new(), String::new()),
        });
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("synthetic-32k".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(entry, &cfg, None, None, &ctx()).unwrap();
        let cap = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap();
        assert_eq!(cap.effective_tokens(), Some(32_768));
        assert_eq!(server.join().unwrap().len(), 1);

        // 5. Unknown server (all probes 404) yields UNKNOWN without failing.
        let (base, server) = serve_routed(5, |_, _| (404, String::new(), String::new()));
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("unknown-srv".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(entry, &cfg, None, None, &ctx()).unwrap();
        let cap = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap();
        assert_eq!(cap, ContextCapacity::UNKNOWN);
        server.join().unwrap();

        // 6. Wrong model on loopback (`/v1/models` sole entry names
        //    `another-model` and `/props` either names `another-model` or is
        //    anonymous `{"n_ctx": 65536}`) must NEVER be attributed to
        //    `target-model`.
        for props_body in [
            r#"{"model_alias":"another-model","default_generation_settings":{"n_ctx":65536}}"#,
            r#"{"n_ctx":65536}"#,
        ] {
            let props_body = props_body.to_owned();
            let (base, server) = serve_routed(5, move |path, _| match path {
                "/v1/models" => (
                    200,
                    String::new(),
                    r#"{"data":[{"id":"another-model","max_model_len":65536}]}"#.into(),
                ),
                "/props" => (200, String::new(), props_body.clone()),
                _ => (404, String::new(), String::new()),
            });
            let cfg = ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("target-model".into()),
                base_url: Some(base),
                ..Default::default()
            };
            let p = OpenAiHttpProvider::new(entry, &cfg, None, None, &ctx()).unwrap();
            let cap = p
                .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
                .unwrap();
            assert_eq!(cap, ContextCapacity::UNKNOWN);
            server.join().unwrap();
        }

        // 7. `/v1/models` lists another model, but `/props` explicitly names
        //    the requested `model_alias`: unequivocal match IS accepted.
        let (base, server) = serve_routed(2, |path, _| match path {
            "/v1/models" => (
                200,
                String::new(),
                r#"{"data":[{"id":"other-only","loaded_context_length":65536}]}"#.into(),
            ),
            "/props" => (
                200,
                String::new(),
                r#"{"model_alias":"target-model","n_ctx":32768}"#.into(),
            ),
            _ => (404, String::new(), String::new()),
        });
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("target-model".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(entry, &cfg, None, None, &ctx()).unwrap();
        let cap = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap();
        assert_eq!(cap.effective_tokens(), Some(32_768));
        server.join().unwrap();
    }

    #[test]
    fn capacity_discovery_refuses_revoked_consent_and_never_follows_redirects() {
        use crate::outbound::Selection;
        use broscribe_core::config::Config;

        let reg = ProviderRegistry::builtin().unwrap();
        let entry = reg.get("openai-http").unwrap();

        // 1. Revoked consent blocks discovery before opening any socket.
        let untouched = TcpListener::bind("127.0.0.1:0").unwrap();
        untouched.set_nonblocking(true).unwrap();
        let base = format!("http://{}/v1", untouched.local_addr().unwrap());
        let profile = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.providers.insert(
            entry.id.clone(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("m".into()),
                base_url: Some(base),
                ..Default::default()
            },
        );
        config.save(profile.path()).unwrap();
        let p = OpenAiHttpProvider::new(
            entry,
            config.provider(&entry.id).unwrap(),
            None,
            None,
            &ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                entry,
                Selection::Explicit,
                Some("m"),
            )
            .unwrap(),
        );
        Config::update(profile.path(), |c| {
            c.providers.get_mut(&entry.id).unwrap().enabled = false;
            Ok(())
        })
        .unwrap();
        let err = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap_err();
        assert_eq!(err.code(), "consent_required");
        assert_eq!(
            untouched.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        // 2. Redirect on `/v1/models` is never followed.
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let other_loc = format!(
            "Location: http://{}/v1/models\r\n",
            other.local_addr().unwrap()
        );
        let (base, server) = serve_routed(5, move |path, _| {
            if path == "/v1/models" {
                (307, other_loc.clone(), String::new())
            } else {
                (404, String::new(), String::new())
            }
        });
        let cfg = ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("m".into()),
            base_url: Some(base),
            ..Default::default()
        };
        let p = OpenAiHttpProvider::new(entry, &cfg, None, None, &ctx()).unwrap();
        let cap = p
            .discover_context_capacity(Duration::from_secs(5), &RequestScope::Direct)
            .unwrap();
        assert_eq!(cap, ContextCapacity::UNKNOWN);
        server.join().unwrap();
        assert_eq!(
            other.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn context_limit_http_errors_tighten_capacity_without_leaking_body_or_poisoning_caches() {
        use crate::outbound::AutoApproval;
        use broscribe_core::Library;
        use broscribe_core::schema::{Meeting, Source};

        let lib_dir = tempfile::tempdir().unwrap();
        let lib = Library::open(lib_dir.path()).unwrap();
        let id = lib.new_meeting_id().unwrap();
        let meeting = Meeting::new(id, Source::Import, broscribe_core::schema::now());
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let scope = RequestScope::Transcript {
            library: &lib,
            snapshot: &meeting,
            job: None,
            auto: AutoApproval::Manual,
            cancelled: None,
            from_word_list: false,
        };

        let reg = ProviderRegistry::builtin().unwrap();
        let schema = json!({"type":"object","required":["summary"],"properties":{"summary":{"type":"string"}}});
        let bytes_413 = json!({
            "error": {"message": "Payload too large: 24000 bytes > 16384 bytes"}
        })
        .to_string()
        .into_bytes();
        let huge_ctx_err = json!({
            "error": {
                "code": "context_length_exceeded",
                "message": "The maximum context length is 32768 tokens",
                "n_ctx": 32768
            }
        })
        .to_string()
        .into_bytes();
        let ctx_err_body = json!({
            "error": {
                "code": 400,
                "type": "exceed_context_size_error",
                "message": "request (5200 tokens) exceeds the available context size (4096 tokens): SECRET_PROMPT_TEXT",
                "n_ctx": 4096
            }
        })
        .to_string()
        .into_bytes();
        let ok_reply = json!({
            "choices": [{"message": {"role": "assistant", "content": r#"{"summary":"ok"}"#}}]
        })
        .to_string()
        .into_bytes();

        let (base, server) = serve_sequence(vec![
            (413, String::new(), bytes_413),
            (400, String::new(), huge_ctx_err),
            (400, String::new(), ctx_err_body),
            (200, String::new(), ok_reply),
        ]);
        let profile = tempfile::tempdir().unwrap();
        let entry = reg.get("openai-http").unwrap();
        let mut config = broscribe_core::config::Config::default();
        config.providers.insert(
            entry.id.clone(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("local-model".into()),
                base_url: Some(base),
                ..Default::default()
            },
        );
        config.save(profile.path()).unwrap();
        let p = OpenAiHttpProvider::new(
            entry,
            config.provider(&entry.id).unwrap(),
            None,
            None,
            &ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                entry,
                crate::outbound::Selection::Explicit,
                Some("local-model"),
            )
            .unwrap(),
        );

        // 1. HTTP 413 byte limit is never parsed as a token window.
        let err = p
            .complete_scoped("oversized bytes", &schema, Duration::from_secs(5), &scope)
            .unwrap_err();
        assert_eq!(crate::llm::parse_context_limit_error(&err), Some(None));
        assert_eq!(p.context_capacity().session_tokens, None);

        // 2. Context error claiming 32k never expands an unknown (8k ceiling) window.
        let err = p
            .complete_scoped("oversized huge", &schema, Duration::from_secs(5), &scope)
            .unwrap_err();
        assert_eq!(
            crate::llm::parse_context_limit_error(&err),
            Some(Some(32_768))
        );
        assert_eq!(p.context_capacity().session_tokens, None);

        // 3. Smaller explicit context limit (4096 <= 8192) tightens without leaking body.
        let err = p
            .complete_scoped("oversized prompt", &schema, Duration::from_secs(5), &scope)
            .unwrap_err();
        assert!(!err.to_string().contains("SECRET_PROMPT_TEXT"), "{err}");
        assert_eq!(
            crate::llm::parse_context_limit_error(&err),
            Some(Some(4_096))
        );
        assert_eq!(p.context_capacity().effective_tokens(), Some(4_096));

        // 4. Next call STILL uses `json_schema` and `temperature: 0` (caches unpoisoned).
        let out = p
            .complete_scoped("short prompt", &schema, Duration::from_secs(5), &scope)
            .unwrap();
        assert_eq!(out.value, json!({"summary": "ok"}));
        let reqs = server.join().unwrap();
        assert_eq!(
            reqs.len(),
            4,
            "must not retry temperature/json_schema on context errors"
        );
        assert!(reqs[3].contains("\"json_schema\"") && reqs[3].contains("\"temperature\":0"));
    }

    #[test]
    fn truncated_finish_reason_and_reasoning_only_replies_are_rejected() {
        // finish_reason: "length" is rejected even if content looks like valid JSON.
        let truncated = json!({
            "choices": [{
                "finish_reason": "length",
                "message": {"content": r#"{"summary":"Cut off"}"#}
            }]
        })
        .to_string();
        let err = reply_content("openai-http", &truncated, None).unwrap_err();
        assert!(crate::llm::is_truncated_reply_error(&err), "{err}");

        // Reasoning-only empty content is rejected as truncated.
        let reasoning_only = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": "", "reasoning_content": "Internal chain of thought"}
            }]
        })
        .to_string();
        let err = reply_content("openai-http", &reasoning_only, None).unwrap_err();
        assert!(crate::llm::is_truncated_reply_error(&err), "{err}");

        // content_filter finish_reason is rejected even when JSON looks valid.
        let filtered = json!({
            "choices": [{
                "finish_reason": "content_filter",
                "message": {"content": r#"{"summary":"Partial filtered output"}"#}
            }]
        })
        .to_string();
        let err = reply_content("openai-http", &filtered, None).unwrap_err();
        assert_eq!(err.code(), "inference");
        assert!(err.to_string().contains("did not finish normally"), "{err}");

        // Valid JSON solely inside <think>...</think> is rejected, while valid
        // final JSON after a closed <think>...</think> block is accepted.
        let inside_think = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": "<think>\n{\"summary\":\"Internal draft only.\"}\n</think>"}
            }]
        })
        .to_string();
        assert!(reply_content("openai-http", &inside_think, None).is_err());

        let after_think = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": "<think>Draft reasoning</think>\n{\"summary\":\"Final published answer.\"}"}
            }]
        })
        .to_string();
        let ok = reply_content("openai-http", &after_think, None).unwrap();
        assert_eq!(ok.value, json!({"summary": "Final published answer."}));

        // Explicit `stop_reason` truncation or filter is rejected both alone and
        // alongside `finish_reason: "stop"`, while numeric/literal stop tokens pass.
        for bad in [
            json!({"choices": [{"stop_reason": "max_tokens", "message": {"content": r#"{"summary":"Cut"}"#}}]}),
            json!({"choices": [{"finish_reason": "stop", "stop_reason": "max_tokens", "message": {"content": r#"{"summary":"Cut"}"#}}]}),
            json!({"choices": [{"finish_reason": "stop", "stop_reason": "content_filter", "message": {"content": r#"{"summary":"Cut"}"#}}]}),
        ] {
            assert!(reply_content("openai-http", &bad.to_string(), None).is_err());
        }
        for good in [
            json!({"choices": [{"stop_reason": 1337, "message": {"content": r#"{"summary":"Done"}"#}}]}),
            json!({"choices": [{"stop_reason": "<|eot_id|>", "message": {"content": r#"{"summary":"Done"}"#}}]}),
            json!({"choices": [{"finish_reason": "stop", "stop_reason": "###", "message": {"content": r#"{"summary":"Done"}"#}}]}),
        ] {
            let ok = reply_content("openai-http", &good.to_string(), None).unwrap();
            assert_eq!(ok.value, json!({"summary": "Done"}));
        }
    }

    #[test]
    fn dispatch_time_transcript_budget_blocks_oversized_vocabulary_before_sending() {
        use crate::outbound::{AutoApproval, Selection};
        use broscribe_core::Library;
        use broscribe_core::config::Config;
        use broscribe_core::schema::{Meeting, Segment, Source};

        let profile = tempfile::tempdir().unwrap();
        let lib_dir = tempfile::tempdir().unwrap();
        let lib = Library::open(lib_dir.path()).unwrap();
        let id = lib.new_meeting_id().unwrap();
        let mut meeting = Meeting::new(id.clone(), Source::Import, broscribe_core::schema::now());
        meeting
            .segments
            .push(Segment::new(0, "t0", None, 0.0, 4.0, "Hello."));
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();

        let untouched = TcpListener::bind("127.0.0.1:0").unwrap();
        untouched.set_nonblocking(true).unwrap();
        let base = format!("http://{}/v1", untouched.local_addr().unwrap());

        let reg = ProviderRegistry::builtin().unwrap();
        let entry = reg.get("openai-http").unwrap();
        let mut config = Config::default();
        // ~3,800 chars of hotwords (~1,000+ tokens) added to config.
        config.hotwords = (0..180).map(|i| format!("TermAlpha{i:03}Corp")).collect();
        config.providers.insert(
            entry.id.clone(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("local-4k".into()),
                base_url: Some(base),
                word_list: true,
                ..Default::default()
            },
        );
        config.save(profile.path()).unwrap();

        let p = OpenAiHttpProvider::new(
            entry,
            config.provider(&entry.id).unwrap(),
            None,
            None,
            &ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                entry,
                Selection::Explicit,
                Some("local-4k"),
            )
            .unwrap(),
        );
        p.tighten_capacity(4_096);
        assert!(p.word_list_tokens(&lib) > 500);

        // Prompt alone fits 4k (verified explicitly below), while appending the
        // authorized `<vocabulary>` block from `outbound.rs` pushes it over 4,096.
        let schema = crate::llm::enrichment_schema();
        let schema_tokens = schema_overhead_tokens(&schema);
        // Leave room for the decision and action citation fields in the schema.
        let prompt = "plan ".repeat(1_800);
        let wire_without_vocab = request_body("local-4k", &prompt, &schema, true, true).to_string();
        assert!(
            PromptBudget::fits_dispatched_wire(
                4_096,
                None,
                &wire_without_vocab,
                &prompt,
                "",
                schema_tokens
            ),
            "control: prompt without vocabulary must fit 4k"
        );
        let scope = RequestScope::Transcript {
            library: &lib,
            snapshot: &meeting,
            job: None,
            auto: AutoApproval::Manual,
            cancelled: None,
            from_word_list: false,
        };
        let err = p
            .complete_scoped(&prompt, &schema, Duration::from_secs(5), &scope)
            .unwrap_err();
        assert_eq!(
            crate::llm::parse_context_limit_error(&err),
            Some(Some(4_096))
        );
        assert_eq!(
            untouched.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "oversized prompt+vocabulary must never leave the process"
        );

        // Unknown-capacity provider with an active shrunk dispatch cap (4,096)
        // enforces the 4k cap even when payload would still fit 8,192, without
        // promoting the shrunk cap to a verified session limit.
        let shrunk = OpenAiHttpProvider::new(
            entry,
            config.provider(&entry.id).unwrap(),
            None,
            None,
            &ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                entry,
                Selection::Explicit,
                Some("local-4k"),
            )
            .unwrap(),
        );
        shrunk.set_dispatch_context_limit(Some(4_096));
        assert_eq!(shrunk.context_capacity().effective_tokens(), None);
        let err = shrunk
            .complete_scoped(&prompt, &schema, Duration::from_secs(5), &scope)
            .unwrap_err();
        assert_eq!(crate::llm::parse_context_limit_error(&err), Some(None));
        assert_eq!(
            untouched.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "shrunk dispatch cap must block oversized vocabulary before sending"
        );

        // Unknown-capacity provider (all metadata GETs 404) still enforces the
        // conservative 8,192-token wire cap when emoji vocabulary grows mid-run.
        Config::update(profile.path(), |c| {
            c.hotwords = vec![format!("New vocabulary {}", "Go🚀🚀".repeat(760))];
            Ok(())
        })
        .unwrap();
        let unknown = OpenAiHttpProvider::new(
            entry,
            config.provider(&entry.id).unwrap(),
            None,
            None,
            &ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                entry,
                Selection::Explicit,
                Some("local-4k"),
            )
            .unwrap(),
        );
        assert_eq!(unknown.context_capacity().effective_tokens(), None);
        let medium_prompt = "discussion ".repeat(2_000);
        let err = unknown
            .complete_scoped(
                &medium_prompt,
                &crate::llm::enrichment_schema(),
                Duration::from_secs(5),
                &scope,
            )
            .unwrap_err();
        assert_eq!(crate::llm::parse_context_limit_error(&err), Some(None));
        assert_eq!(
            untouched.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "unknown-capacity oversized prompt+emoji vocabulary must never leave the process"
        );
    }
}
