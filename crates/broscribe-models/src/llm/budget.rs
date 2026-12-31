//! Token-budget estimation, provider context capacity discovery, and
//! sanitized context-limit / truncation classification for adaptive summary
//! and template generation (design §8.4).
//!
//! Kept strictly outside `ProviderEntry` serialization so discovering or
//! enforcing context limits never changes provider approval fingerprints or
//! consent contracts.

use broscribe_core::{Error, Result};
use serde_json::Value;

/// Conservative total context window assumed when a provider does not expose
/// its active session or model context limit.
pub const DEFAULT_CONSERVATIVE_CONTEXT_TOKENS: usize = 8_192;

/// Threshold below which [`shrink_context_tokens`] steps down by 3/4 rather
/// than halving, avoiding overly aggressive jumps on tight 4k windows.
pub const CONSERVATIVE_SINGLE_SHOT_FLOOR_TOKENS: usize = 4_096;

/// Lowest total context window the adaptive shrink loop will target before
/// giving up cleanly.
pub const MIN_CONTEXT_TOKENS: usize = 1_024;

/// Sanity bounds for context-window integers parsed from provider metadata or
/// error payloads.
pub const MIN_VALID_CONTEXT_TOKENS: usize = 512;
pub const MAX_VALID_CONTEXT_TOKENS: usize = 16_000_000;

/// Minimum response reserve when fixed prompt overhead is tight.
pub const MIN_OUTPUT_RESERVE_TOKENS: usize = 512;
/// Preferred lower bound for response tokens when space allows.
pub const PREFERRED_MIN_OUTPUT_RESERVE_TOKENS: usize = 512;
/// Upper cap for reserved response tokens on large-context models.
pub const MAX_OUTPUT_RESERVE_TOKENS: usize = 4_096;

/// Minimum payload tokens required to admit a chunk or reduce prompt.
pub const MIN_DATA_TOKENS: usize = 128;

/// Extra tokens reserved for transport chat framing, role headers, JSON
/// escaping, and `json_object` schema-injection boilerplate.
pub const TRANSPORT_FRAMING_TOKENS: usize = 224;

/// Maximum adaptive shrink attempts per provider before failing or falling
/// back to a smaller already-authorized alternative.
pub const MAX_ADAPTIVE_SHRINK_ATTEMPTS: usize = 3;

/// Sanitized marker inside `Error::Inference` when a provider rejects a
/// request for exceeding its context window. Never contains raw server text.
pub const CONTEXT_LIMIT_MARKER: &str = "request exceeded the provider's context limit";

/// Sanitized marker inside `Error::Inference` when a provider returns a
/// truncated/incomplete reply (`finish_reason: "length"` or reasoning-only
/// truncation). Never contains reply text.
pub const TRUNCATED_REPLY_MARKER: &str = "the reply was truncated before completing";

/// Sanitized marker inside `Error::Inference` when a provider stops a reply
/// abnormally (e.g. `finish_reason: "content_filter"` or `"refusal"`).
/// Never contains server or reply text.
pub const ABNORMAL_FINISH_MARKER: &str = "the reply did not finish normally";

/// Effective context capacity discovered for an LLM provider session.
///
/// Active session capacity (`session_tokens`) always takes precedence over
/// model-advertised maximums (`model_max_tokens`), because local servers
/// commonly load a 128k-capable model with a 4k or 8k session window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContextCapacity {
    /// Configured active session window in tokens (e.g. llama.cpp `/props`
    /// `n_ctx`, LM Studio `loaded_context_length`, Ollama `/api/ps`
    /// `context_length`, vLLM `max_model_len`).
    pub session_tokens: Option<usize>,
    /// Model-advertised maximum context window in tokens (e.g. `n_ctx_train`,
    /// `max_context_length`, `context_length`).
    pub model_max_tokens: Option<usize>,
    /// Optional explicit per-response output token cap reported by the server.
    pub max_output_tokens: Option<usize>,
}

impl ContextCapacity {
    pub const UNKNOWN: Self = Self {
        session_tokens: None,
        model_max_tokens: None,
        max_output_tokens: None,
    };

    pub fn from_session(tokens: usize) -> Self {
        Self {
            session_tokens: valid_context_tokens(tokens),
            model_max_tokens: None,
            max_output_tokens: None,
        }
    }

    pub fn from_model_max(tokens: usize) -> Self {
        Self {
            session_tokens: None,
            model_max_tokens: valid_context_tokens(tokens),
            max_output_tokens: None,
        }
    }

    /// Effective total context window in tokens.
    ///
    /// Active session capacity (`session_tokens`) is used directly; a catalog-only
    /// `model_max_tokens` (e.g. `n_ctx_train = 131072`) is never assumed to be
    /// active above [`DEFAULT_CONSERVATIVE_CONTEXT_TOKENS`] because local runtimes
    /// routinely serve large-catalog models in smaller 4k/8k sessions.
    pub fn effective_tokens(&self) -> Option<usize> {
        self.session_tokens
            .and_then(valid_context_tokens)
            .or_else(|| {
                self.model_max_tokens
                    .and_then(valid_context_tokens)
                    .map(|max| max.min(DEFAULT_CONSERVATIVE_CONTEXT_TOKENS))
            })
    }

    /// Whether an active session limit (not merely a model maximum) is known.
    pub fn has_session_limit(&self) -> bool {
        self.session_tokens.and_then(valid_context_tokens).is_some()
    }

    /// Tightens the known session limit when a server reports a smaller real
    /// window at runtime.
    pub fn tighten(&mut self, limit_tokens: usize) {
        if let Some(valid) = valid_context_tokens(limit_tokens) {
            self.session_tokens = Some(match self.session_tokens {
                Some(prev) => prev.min(valid),
                None => valid,
            });
        }
    }

    /// Merges newly discovered fields without loosening an already-known
    /// smaller session limit.
    pub fn merge(&mut self, other: Self) {
        if let Some(session) = other.session_tokens.and_then(valid_context_tokens) {
            self.tighten(session);
        }
        if self.model_max_tokens.is_none() {
            self.model_max_tokens = other.model_max_tokens.and_then(valid_context_tokens);
        }
        if self.max_output_tokens.is_none() {
            self.max_output_tokens = other
                .max_output_tokens
                .filter(|&n| (MIN_OUTPUT_RESERVE_TOKENS..=MAX_VALID_CONTEXT_TOKENS).contains(&n));
        }
    }
}

pub fn valid_context_tokens(tokens: usize) -> Option<usize> {
    (MIN_VALID_CONTEXT_TOKENS..=MAX_VALID_CONTEXT_TOKENS)
        .contains(&tokens)
        .then_some(tokens)
}

/// Token budget for one request phase (map, condense, or reduce) under a
/// specific target context window and provider overhead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptBudget {
    /// Target total context window (input + output + safety margin).
    pub context_tokens: usize,
    /// Tokens reserved for the model's reply.
    pub output_reserve_tokens: usize,
    /// Headroom for tokenizer differences between providers.
    pub safety_margin_tokens: usize,
    /// Tokens occupied by JSON schema and transport chat framing.
    pub schema_and_framing_tokens: usize,
    /// Tokens occupied by the authorized `<vocabulary>` block appended at
    /// dispatch time (0 when the provider will not receive the Word list).
    pub word_list_tokens: usize,
}

impl PromptBudget {
    /// Builds a budget for `context_tokens` (using the preferred response
    /// reserve when `fixed_prompt_tokens` leaves room, or flexing the response
    /// reserve down to [`MIN_OUTPUT_RESERVE_TOKENS`] when needed). Fails with
    /// an explicit, privacy-safe explanation if overhead leaves less than
    /// [`MIN_DATA_TOKENS`] for content.
    pub fn for_phase(
        context_tokens: usize,
        max_output_tokens: Option<usize>,
        schema_and_framing_tokens: usize,
        word_list_tokens: usize,
        fixed_prompt_tokens: usize,
    ) -> Result<Self> {
        let safety_margin_tokens = safety_margin_for(context_tokens);
        let preferred_output = preferred_output_reserve(context_tokens, max_output_tokens);
        let total_without_margin = context_tokens.saturating_sub(safety_margin_tokens);
        let fixed_total = fixed_prompt_tokens
            .saturating_add(schema_and_framing_tokens)
            .saturating_add(word_list_tokens);

        let remaining = total_without_margin
            .checked_sub(fixed_total)
            .filter(|&r| r >= MIN_OUTPUT_RESERVE_TOKENS + MIN_DATA_TOKENS);
        let Some(remaining) = remaining else {
            return Err(Error::Inference(format!(
                "prompt overhead ({fixed_total} estimated tokens for instructions, template, \
                 schema, formatting and word list) leaves no room in the {context_tokens}-token \
                 context window"
            )));
        };

        // Keep the full preferred response reserve when healthy data space
        // (>= 512 tokens) remains; otherwise split remaining space cleanly
        // (~1/3 reply, ~2/3 data) so tight 4k windows with templates and
        // vocabulary neither starve the reply nor collapse chunks to 128 tokens.
        let output_reserve_tokens = if remaining >= preferred_output + 512 {
            preferred_output
        } else {
            (remaining / 3)
                .clamp(MIN_OUTPUT_RESERVE_TOKENS, preferred_output)
                .min(remaining - MIN_DATA_TOKENS)
        };

        Ok(Self {
            context_tokens,
            output_reserve_tokens,
            safety_margin_tokens,
            schema_and_framing_tokens,
            word_list_tokens,
        })
    }

    /// Maximum tokens allowed for the prompt body itself (excluding schema,
    /// transport framing, dispatched word list, reply reserve and safety margin).
    pub fn max_prompt_body_tokens(&self) -> usize {
        self.context_tokens
            .saturating_sub(self.safety_margin_tokens)
            .saturating_sub(self.output_reserve_tokens)
            .saturating_sub(self.schema_and_framing_tokens)
            .saturating_sub(self.word_list_tokens)
    }

    /// Maximum tokens allowed for the entire input (`prompt + ending + schema/framing`),
    /// leaving room for `output_reserve_tokens` and `safety_margin_tokens`.
    pub fn max_total_input_tokens(&self) -> usize {
        self.context_tokens
            .saturating_sub(self.safety_margin_tokens)
            .saturating_sub(self.output_reserve_tokens)
    }

    /// Whether an assembled `prompt` body (before `outbound.rs` appends the
    /// authorized word list) fits this budget.
    pub fn fits_prompt(&self, prompt: &str) -> bool {
        estimate_tokens(prompt) <= self.max_prompt_body_tokens()
    }

    /// Whether the final dispatched request (`prompt` + real `ending` from
    /// `outbound.rs` + schema/framing) fits inside `context_tokens` with at
    /// least `MIN_OUTPUT_RESERVE_TOKENS` and safety margin remaining.
    pub fn fits_dispatched_request(
        context_tokens: usize,
        max_output_tokens: Option<usize>,
        prompt: &str,
        ending: &str,
        schema_and_framing_tokens: usize,
    ) -> bool {
        let safety_margin = safety_margin_for(context_tokens);
        let min_output = max_output_tokens.map_or(MIN_OUTPUT_RESERVE_TOKENS, |cap| {
            cap.min(MIN_OUTPUT_RESERVE_TOKENS)
        });
        let total_input = estimate_request_tokens(prompt, ending, schema_and_framing_tokens);
        total_input
            .saturating_add(min_output)
            .saturating_add(safety_margin)
            <= context_tokens
    }

    /// Whether the exact serialized HTTP JSON request body (including any
    /// authorized `<vocabulary>` appended by `outbound.rs`, JSON escaping, and
    /// `json_object` embedded schema fallback) fits inside `context_tokens`
    /// while leaving at least `MIN_OUTPUT_RESERVE_TOKENS` for the reply and
    /// preserving the request safety margin.
    pub fn fits_dispatched_wire(
        context_tokens: usize,
        max_output_tokens: Option<usize>,
        wire_json: &str,
        prompt: &str,
        ending: &str,
        schema_and_framing_tokens: usize,
    ) -> bool {
        let min_output = max_output_tokens.map_or(MIN_OUTPUT_RESERVE_TOKENS, |cap| {
            cap.min(MIN_OUTPUT_RESERVE_TOKENS)
        });
        let wire_tokens = estimate_tokens(wire_json);
        wire_tokens.saturating_add(min_output) <= context_tokens
            && Self::fits_dispatched_request(
                context_tokens,
                max_output_tokens,
                prompt,
                ending,
                schema_and_framing_tokens,
            )
    }
}

pub fn safety_margin_for(context_tokens: usize) -> usize {
    (context_tokens / 20).clamp(64, 1_024)
}

pub fn preferred_output_reserve(context_tokens: usize, max_output_tokens: Option<usize>) -> usize {
    let preferred = (context_tokens / 4).clamp(
        PREFERRED_MIN_OUTPUT_RESERVE_TOKENS,
        MAX_OUTPUT_RESERVE_TOKENS,
    );
    match max_output_tokens {
        Some(cap) => preferred.min(cap.max(MIN_OUTPUT_RESERVE_TOKENS)),
        None => preferred,
    }
}

/// Estimates the token cost of a JSON Schema plus transport chat framing.
pub fn schema_overhead_tokens(schema: &Value) -> usize {
    let serialized = serde_json::to_string(schema).unwrap_or_default();
    estimate_tokens(&serialized).saturating_add(TRANSPORT_FRAMING_TOKENS)
}

/// Total estimated input tokens of a dispatched request (`prompt`, authorized
/// `ending` from `outbound.rs`, and `schema_and_framing_tokens`).
pub fn estimate_request_tokens(
    prompt: &str,
    ending: &str,
    schema_and_framing_tokens: usize,
) -> usize {
    estimate_tokens(prompt)
        .saturating_add(estimate_tokens(ending))
        .saturating_add(schema_and_framing_tokens)
}

/// Conservative, deterministic, pure-Rust token estimator for arbitrary UTF-8
/// text (English, accented Latin, CJK, emoji, timestamps, JSON, unbroken
/// strings). Designed to err slightly on the safe side across BPE tokenizers
/// (cl100k, o200k, Llama, Qwen, Gemma, Mistral) without external tokenizer
/// downloads.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        AsciiAlpha,
        AsciiDigit,
        AsciiPunct,
        Space,
        Newline,
        OtherWs,
        NonAscii2,
        NonAscii3,
        NonAscii4,
    }

    let flush = |kind: Kind, len: usize| -> usize {
        if len == 0 {
            return 0;
        }
        match kind {
            // Short English words (~1..=6 chars) are typically 1 token; longer
            // words split into subwords; long unbroken strings split ~every 3 chars.
            Kind::AsciiAlpha => {
                if len <= 6 {
                    1
                } else if len <= 12 {
                    len.div_ceil(4)
                } else {
                    len.div_ceil(3)
                }
            }
            // Several local models (Qwen/Mistral/Gemma) tokenize 1-2 digits per token.
            Kind::AsciiDigit => (len * 3).div_ceil(4),
            // JSON/timestamp punctuation runs (`":"`, `{{`, `}}`, `","`).
            Kind::AsciiPunct => (len * 2).div_ceil(3),
            // Single inter-word space typically merges into the following token.
            Kind::Space => len.saturating_sub(1).div_ceil(2),
            Kind::Newline => len,
            Kind::OtherWs => len.div_ceil(2),
            // 2-byte UTF-8 (accented Latin, Cyrillic, Greek, Arabic, Hebrew).
            Kind::NonAscii2 => len,
            // 3-byte UTF-8 (CJK, Devanagari, Thai, typographic punctuation):
            // worst-case byte-pair splits reach ~2 tokens/char.
            Kind::NonAscii3 => len.saturating_mul(2),
            // 4-byte UTF-8 (emoji, supplementary planes): byte-fallback safety.
            Kind::NonAscii4 => len.saturating_mul(3),
        }
    };

    let mut total = 0usize;
    let mut current: Option<(Kind, usize)> = None;
    for ch in text.chars() {
        let kind = if ch.is_ascii_alphabetic() {
            Kind::AsciiAlpha
        } else if ch.is_ascii_digit() {
            Kind::AsciiDigit
        } else if ch == ' ' {
            Kind::Space
        } else if ch == '\n' {
            Kind::Newline
        } else if ch.is_ascii_whitespace() {
            Kind::OtherWs
        } else if ch.is_ascii() {
            Kind::AsciiPunct
        } else {
            match ch.len_utf8() {
                2 => Kind::NonAscii2,
                3 => Kind::NonAscii3,
                _ => Kind::NonAscii4,
            }
        };
        match &mut current {
            Some((k, n)) if *k == kind => *n += 1,
            Some((k, n)) => {
                total = total.saturating_add(flush(*k, *n));
                current = Some((kind, 1));
            }
            None => current = Some((kind, 1)),
        }
    }
    if let Some((k, n)) = current {
        total = total.saturating_add(flush(k, n));
    }
    // Never fall below the classic 4-bytes/token floor or 1 for non-empty text.
    total.max(text.len().div_ceil(4)).max(1)
}

/// Smallest total context window `ctx >= MIN_CONTEXT_TOKENS` whose usable
/// space after [`safety_margin_for`] is at least `unmargined_tokens`.
pub fn context_for_unmargined(unmargined_tokens: usize) -> usize {
    let mut ctx = if unmargined_tokens + 64 < 1_280 {
        unmargined_tokens.saturating_add(64)
    } else if unmargined_tokens >= 19_456 {
        unmargined_tokens.saturating_add(1_024)
    } else {
        unmargined_tokens.saturating_mul(20).div_ceil(19)
    }
    .max(MIN_CONTEXT_TOKENS);
    while ctx.saturating_sub(safety_margin_for(ctx)) < unmargined_tokens {
        ctx = ctx.saturating_add(1);
    }
    while ctx > MIN_CONTEXT_TOKENS
        && (ctx - 1).saturating_sub(safety_margin_for(ctx - 1)) >= unmargined_tokens
    {
        ctx -= 1;
    }
    ctx
}

/// Computes the next strictly smaller target context window for an adaptive
/// shrink retry, respecting any validated limit reported by the provider,
/// separating fixed prompt overhead from shrinkable input data, and
/// recomposing a full total window (input + reply reserve + safety margin) so
/// shrinking makes strict progress without collapsing below fixed overhead.
pub fn shrink_context_tokens(
    current: usize,
    reported_limit: Option<usize>,
    failed_input_tokens: usize,
    fixed_overhead_tokens: usize,
) -> Option<usize> {
    if current <= MIN_CONTEXT_TOKENS {
        return None;
    }
    let floor = if fixed_overhead_tokens > 0 {
        context_for_unmargined(
            fixed_overhead_tokens
                .saturating_add(MIN_OUTPUT_RESERVE_TOKENS)
                .saturating_add(MIN_DATA_TOKENS),
        )
    } else {
        MIN_CONTEXT_TOKENS
    };
    let below_failed = if failed_input_tokens > 0 {
        if fixed_overhead_tokens > 0 {
            let failed_data = failed_input_tokens.saturating_sub(fixed_overhead_tokens);
            if failed_data <= MIN_DATA_TOKENS {
                return None;
            }
            let target_data = (failed_data.saturating_mul(3) / 4).max(MIN_DATA_TOKENS);
            let target_input = fixed_overhead_tokens.saturating_add(target_data);
            Some(
                context_for_unmargined(target_input.saturating_add(MIN_OUTPUT_RESERVE_TOKENS))
                    .max(floor),
            )
        } else {
            let target_input = failed_input_tokens.saturating_mul(3) / 4;
            Some(
                context_for_unmargined(target_input.saturating_add(MIN_OUTPUT_RESERVE_TOKENS))
                    .max(floor),
            )
        }
    } else {
        None
    };
    if let Some(reported) = reported_limit.and_then(valid_context_tokens)
        && reported < current
    {
        let next = match below_failed {
            Some(bf) => reported.min(bf),
            None => reported,
        };
        return (next >= MIN_CONTEXT_TOKENS && next < current).then_some(next);
    }
    if current <= floor {
        return None;
    }
    let geometric = if current <= CONSERVATIVE_SINGLE_SHOT_FLOOR_TOKENS {
        (current.saturating_mul(3) / 4).max(floor)
    } else {
        (current / 2).max(floor)
    };
    let next = match below_failed {
        Some(bf) => geometric.min(bf),
        None => geometric,
    };
    (next < current).then_some(next)
}

/// Builds a sanitized context-limit inference error (never contains server text).
pub fn context_limit_error(provider_id: &str, reported_tokens: Option<usize>) -> Error {
    match reported_tokens.and_then(valid_context_tokens) {
        Some(limit) => Error::Inference(format!(
            "{provider_id}: {CONTEXT_LIMIT_MARKER} ({limit} tokens)"
        )),
        None => Error::Inference(format!("{provider_id}: {CONTEXT_LIMIT_MARKER}")),
    }
}

/// Builds a sanitized truncated-reply inference error (never contains reply text).
pub fn truncated_reply_error(provider_id: &str) -> Error {
    Error::Inference(format!("{provider_id}: {TRUNCATED_REPLY_MARKER}"))
}

fn is_truncation_reason(lower: &str) -> bool {
    matches!(
        lower,
        "length"
            | "truncated"
            | "max_tokens"
            | "maxtokens"
            | "model_length"
            | "max_output_tokens"
            | "maxoutputtokens"
            | "max_completion_tokens"
            | "maxcompletiontokens"
            | "context_length_exceeded"
            | "model_context_window_exceeded"
    )
}

fn is_structured_filter_code(lower: &str) -> bool {
    matches!(
        lower,
        "content_filter"
            | "content_filtered"
            | "filtered"
            | "content_policy_violation"
            | "responsibleaipolicyviolation"
            | "safety"
            | "refusal"
            | "refused"
            | "blocked"
            | "prohibited_content"
            | "blocklist"
            | "recitation"
    )
}

/// Validates an optional provider terminal status (`finish_reason` or
/// `stop_reason`) for non-dictation replies:
/// - `None` or normal completion (`"stop"`, `"end_turn"`, `"eos"`) -> `Ok(())`
/// - Size/output-cap truncation (e.g. `"length"`, `"truncated"`,
///   `"max_tokens"`, `"max_completion_tokens"`, `"max_output_tokens"`,
///   `"context_length_exceeded"`) -> `Err(truncated_reply_error(provider_id))`
/// - Any other abnormal terminal status (e.g. `"content_filter"`, `"refusal"`,
///   `"safety"`, `"recitation"`, `"incomplete"`) -> sanitized permanent error.
pub fn check_finish_reason(provider_id: &str, reason: Option<&str>) -> Result<()> {
    let Some(reason) = reason else {
        return Ok(());
    };
    let lower = reason.trim().to_ascii_lowercase();
    if is_truncation_reason(&lower) {
        return Err(truncated_reply_error(provider_id));
    }
    if matches!(lower.as_str(), "stop" | "end_turn" | "eos") {
        return Ok(());
    }
    Err(Error::Inference(format!(
        "{provider_id}: {ABNORMAL_FINISH_MARKER}"
    )))
}

/// Validates an HTTP `stop_reason` field without breaking OpenAI-compatible
/// servers (e.g. vLLM/SGLang) that report the matched stop token ID (number)
/// or literal stop sequence string (e.g. `"}"`, `"<|eot_id|>"`) in
/// `stop_reason`. Only explicit truncation or filtered/abnormal terminal
/// statuses are rejected.
pub fn check_explicit_stop_reason(provider_id: &str, reason: Option<&str>) -> Result<()> {
    let Some(reason) = reason else {
        return Ok(());
    };
    let lower = reason.trim().to_ascii_lowercase();
    if is_truncation_reason(&lower) {
        return Err(truncated_reply_error(provider_id));
    }
    if is_structured_filter_code(&lower)
        || matches!(
            lower.as_str(),
            "incomplete"
                | "error"
                | "pause_turn"
                | "max_turns"
                | "cancelled"
                | "canceled"
                | "aborted"
                | "interrupted"
                | "timeout"
                | "timed_out"
        )
    {
        return Err(Error::Inference(format!(
            "{provider_id}: {ABNORMAL_FINISH_MARKER}"
        )));
    }
    Ok(())
}

/// Evaluates `finish_reason`, all `stop_reasons`, and any explicit refusal or
/// content-filter flag together so refusal/filter/abnormal stop reasons always
/// take precedence over truncation (`length` / `max_tokens`), regardless of
/// field order.
pub(super) fn check_terminal_statuses(
    provider_id: &str,
    finish_reason: Option<&Value>,
    stop_reasons: &[Option<&str>],
    explicit_refusal_or_filter: bool,
) -> Result<()> {
    let finish_reason = match finish_reason {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(Error::Inference(format!(
                "{provider_id}: {ABNORMAL_FINISH_MARKER}"
            )));
        }
    };
    if explicit_refusal_or_filter {
        return Err(Error::Inference(format!(
            "{provider_id}: {ABNORMAL_FINISH_MARKER}"
        )));
    }
    let mut truncated = false;
    for check in std::iter::once(check_finish_reason(provider_id, finish_reason)).chain(
        stop_reasons
            .iter()
            .map(|&r| check_explicit_stop_reason(provider_id, r)),
    ) {
        match check {
            Ok(()) => {}
            Err(Error::Inference(msg)) if is_truncated_reply_message(&msg) => truncated = true,
            Err(err) => return Err(err),
        }
    }
    if truncated {
        return Err(truncated_reply_error(provider_id));
    }
    Ok(())
}

/// Whether `msg` is a sanitized context-limit error from [`context_limit_error`].
pub fn is_context_limit_message(msg: &str) -> bool {
    msg.contains(CONTEXT_LIMIT_MARKER)
}

/// Whether `msg` is a sanitized truncated-reply error from [`truncated_reply_error`].
pub fn is_truncated_reply_message(msg: &str) -> bool {
    msg.contains(TRUNCATED_REPLY_MARKER)
}

/// Extracts whether `err` represents a context-limit failure and any validated
/// integer token limit reported inside its sanitized message.
pub fn parse_context_limit_error(err: &Error) -> Option<Option<usize>> {
    let Error::Inference(msg) = err else {
        return None;
    };
    let tail = msg.rsplit_once(CONTEXT_LIMIT_MARKER)?.1;
    let limit = tail
        .trim_start()
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(" tokens)"))
        .and_then(|(digits, _)| digits.parse::<usize>().ok())
        .and_then(valid_context_tokens);
    Some(limit)
}

/// Whether `err` represents a truncated/partial provider reply.
pub fn is_truncated_reply_error(err: &Error) -> bool {
    matches!(err, Error::Inference(msg) if is_truncated_reply_message(msg))
}

/// Inspects an HTTP error status and a bounded error body strictly in memory
/// to detect context-length rejections and extract any validated context-window
/// integer. Never returns or logs raw server body text.
pub fn inspect_http_context_error(status: u16, body: Option<&str>) -> Option<Option<usize>> {
    let parsed_json = body.and_then(|text| serde_json::from_str::<Value>(text).ok());
    let json_limit = parsed_json.as_ref().and_then(extract_error_context_limit);
    let json_is_ctx = parsed_json
        .as_ref()
        .is_some_and(json_error_mentions_context_limit);

    if status == 413 {
        let text_is_ctx = body.is_some_and(raw_error_mentions_context_limit);
        let msg_limit = json_limit.or_else(|| {
            (json_is_ctx || text_is_ctx)
                .then(|| {
                    parsed_json
                        .as_ref()
                        .and_then(extract_error_message_str)
                        .and_then(extract_message_context_limit)
                        .or_else(|| body.and_then(extract_message_context_limit))
                })
                .flatten()
        });
        return Some(msg_limit);
    }
    if !matches!(status, 400 | 422) {
        return None;
    }
    let text_is_ctx = body.is_some_and(raw_error_mentions_context_limit);
    if !json_is_ctx && !text_is_ctx {
        return None;
    }
    let limit = json_limit.or_else(|| {
        parsed_json
            .as_ref()
            .and_then(extract_error_message_str)
            .and_then(extract_message_context_limit)
            .or_else(|| body.and_then(extract_message_context_limit))
    });
    Some(limit)
}

fn extract_error_context_limit(v: &Value) -> Option<usize> {
    for ptr in [
        "/error/n_ctx",
        "/error/max_context_length",
        "/error/context_length",
        "/n_ctx",
        "/max_context_length",
        "/context_length",
    ] {
        if let Some(n) = v
            .pointer(ptr)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(valid_context_tokens)
        {
            return Some(n);
        }
    }
    None
}

fn extract_error_message_str(v: &Value) -> Option<&str> {
    v.pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| v.get("error").and_then(Value::as_str))
        .or_else(|| v.get("message").and_then(Value::as_str))
}

/// Whether a JSON field value represents a non-empty explicit refusal.
pub(super) fn is_explicit_refusal(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Bool(b) => *b,
        _ => true,
    }
}

/// Whether a JSON `content_filter_results` map reports `"filtered": true`
/// directly or on any nested category.
pub(super) fn content_filter_map_triggered(map: &serde_json::Map<String, Value>) -> bool {
    map.get("filtered").and_then(Value::as_bool) == Some(true)
        || map.values().any(|entry| {
            entry
                .as_object()
                .and_then(|cat| cat.get("filtered"))
                .and_then(Value::as_bool)
                == Some(true)
        })
}

fn prompt_filter_results_triggered(v: &Value) -> bool {
    match v {
        Value::Array(items) => items.iter().any(|item| {
            item.get("content_filter_results")
                .or_else(|| item.get("content_filter_result"))
                .and_then(Value::as_object)
                .is_some_and(content_filter_map_triggered)
                || item.as_object().is_some_and(content_filter_map_triggered)
        }),
        Value::Object(map) => {
            content_filter_map_triggered(map)
                || map
                    .get("content_filter_results")
                    .or_else(|| map.get("content_filter_result"))
                    .and_then(Value::as_object)
                    .is_some_and(content_filter_map_triggered)
        }
        _ => false,
    }
}

/// Whether a parsed JSON reply/error reports an explicit structured `refusal`
/// at root, selected choice, or selected message.
pub(super) fn value_has_explicit_refusal(v: &Value) -> bool {
    [
        "/refusal",
        "/choices/0/refusal",
        "/choices/0/message/refusal",
    ]
    .iter()
    .any(|ptr| v.pointer(ptr).is_some_and(is_explicit_refusal))
}

/// Whether a parsed JSON reply/envelope reports `"filtered": true` in
/// `content_filter_result(s)` or `prompt_filter_result(s)` at root, selected
/// choice, or selected message.
pub(super) fn value_content_filtered(v: &Value) -> bool {
    let direct_hit = [
        "/content_filter_result",
        "/content_filter_results",
        "/choices/0/content_filter_result",
        "/choices/0/content_filter_results",
        "/choices/0/message/content_filter_result",
        "/choices/0/message/content_filter_results",
    ]
    .iter()
    .any(|ptr| {
        v.pointer(ptr)
            .and_then(Value::as_object)
            .is_some_and(content_filter_map_triggered)
    });
    let prompt_hit = [
        "/prompt_filter_result",
        "/prompt_filter_results",
        "/choices/0/prompt_filter_result",
        "/choices/0/prompt_filter_results",
        "/choices/0/message/prompt_filter_result",
        "/choices/0/message/prompt_filter_results",
    ]
    .iter()
    .any(|ptr| v.pointer(ptr).is_some_and(prompt_filter_results_triggered));
    direct_hit || prompt_hit
}

fn object_has_structured_refusal(v: &Value) -> bool {
    if ["/refusal", "/innererror/refusal"]
        .iter()
        .any(|ptr| v.pointer(ptr).is_some_and(is_explicit_refusal))
    {
        return true;
    }
    for ptr in ["/code", "/type", "/innererror/code", "/innererror/type"] {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str)
            && is_structured_filter_code(&s.trim().to_ascii_lowercase())
        {
            return true;
        }
    }
    for ptr in [
        "/content_filter_result",
        "/content_filter_results",
        "/innererror/content_filter_result",
        "/innererror/content_filter_results",
    ] {
        if v.pointer(ptr)
            .and_then(Value::as_object)
            .is_some_and(content_filter_map_triggered)
        {
            return true;
        }
    }
    for ptr in [
        "/prompt_filter_result",
        "/prompt_filter_results",
        "/innererror/prompt_filter_result",
        "/innererror/prompt_filter_results",
    ] {
        if v.pointer(ptr).is_some_and(prompt_filter_results_triggered) {
            return true;
        }
    }
    false
}

/// Whether a parsed JSON reply/error carries an explicit structured refusal,
/// content-filter code/type, or filter hit (ignoring free-text `message`) at
/// the root, selected choice, selected message, or any of their `error`
/// objects.
pub(super) fn value_has_content_filter_error(v: &Value) -> bool {
    object_has_structured_refusal(v)
        || [
            "/choices/0",
            "/choices/0/message",
            "/error",
            "/choices/0/error",
            "/choices/0/message/error",
        ]
        .iter()
        .any(|ptr| v.pointer(ptr).is_some_and(object_has_structured_refusal))
}

/// Inspects an HTTP 400/413/422 JSON error body strictly via structured error
/// fields (never free-text `message`) for explicit content-filter or policy
/// refusal codes so non-dictation transcript calls stop immediately without
/// compatibility retries, shrinking, or leaking server text.
pub(super) fn inspect_http_content_filter_error(body: Option<&str>) -> bool {
    let Some(body) = body.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Some(v) = super::json::parse_unique_json(body) {
        return value_has_content_filter_error(&v);
    }
    // Structurally ambiguous JSON error body with duplicate keys fails closed
    // before compatibility retries or context shrinking; plain text stays free.
    serde_json::from_str::<Value>(body).is_ok()
}

fn json_error_mentions_context_limit(v: &Value) -> bool {
    for ptr in ["/error/type", "/error/code", "/type", "/code"] {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
            let lower = s.to_ascii_lowercase();
            if lower.contains("context_length_exceeded")
                || lower.contains("exceed_context_size")
                || lower.contains("context_window")
                || lower == "string_above_max_length"
            {
                return true;
            }
        }
    }
    extract_error_message_str(v).is_some_and(raw_error_mentions_context_limit)
}

fn raw_error_mentions_context_limit(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("exceed_context_size")
        || lower.contains("exceeds the available context size")
        || lower.contains("maximum context length")
        || lower.contains("context length exceeded")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
        || lower.contains("too many tokens")
        || lower.contains("loaded with context length of")
        || lower.contains("max_model_len")
        || ((lower.contains("context window")
            || lower.contains("context size")
            || lower.contains("context length")
            || lower.contains("n_ctx"))
            && (lower.contains("exceed")
                || lower.contains("limit")
                || lower.contains("too ")
                || lower.contains("overflow")
                || lower.contains("smaller")
                || lower.contains("maximum")))
}

fn is_byte_unit(rest: &str) -> bool {
    let unit = rest
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    matches!(
        unit,
        "b" | "byte" | "bytes" | "kb" | "kib" | "mb" | "mib" | "gb" | "gib" | "octet" | "octets"
    )
}

fn extract_message_context_limit(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    for needle in [
        "maximum context length is ",
        "available context size (",
        "context size (",
        "context size is ",
        "context length of only ",
        "context length of ",
        "context length is ",
        "context window of ",
        "context window is ",
        "max_model_len (",
        "max_model_len=",
        "max_model_len is ",
        "n_ctx=",
        "n_ctx (",
        "n_ctx is ",
    ] {
        if let Some((_, after)) = lower.split_once(needle)
            && let Some((n, rest)) = parse_leading_usize_with_rest(after)
            && !is_byte_unit(rest)
            && let Some(valid) = valid_context_tokens(n)
        {
            return Some(valid);
        }
    }
    // Pattern like "prompt is too long: 5200 tokens > 4096 maximum".
    // Only match when the message is about tokens (never byte payload limits).
    if lower.contains("token")
        && let Some((_, after)) = lower.split_once(" > ")
        && let Some((n, rest)) = parse_leading_usize_with_rest(after)
        && !is_byte_unit(rest)
        && let Some(valid) = valid_context_tokens(n)
    {
        return Some(valid);
    }
    None
}

fn parse_leading_usize_with_rest(s: &str) -> Option<(usize, &str)> {
    let trimmed = s.trim_start();
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let n = trimmed[..digits_len].parse().ok()?;
    Some((n, &trimmed[digits_len..]))
}

fn json_usize(v: &Value, ptr: &str) -> Option<usize> {
    v.pointer(ptr)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
}

fn model_name_matches(candidate: &str, requested: &str) -> bool {
    if candidate == requested {
        return true;
    }
    fn norm(s: &str) -> &str {
        s.strip_suffix(":latest").unwrap_or(s)
    }
    norm(candidate).eq_ignore_ascii_case(norm(requested))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstancesContext {
    Absent,
    Unambiguous(usize),
    Ambiguous,
}

fn unique_context_tokens(entry: &Value, ptrs: &[&str]) -> InstancesContext {
    let mut unique: Option<usize> = None;
    for ptr in ptrs {
        if let Some(ctx) = json_usize(entry, ptr).and_then(valid_context_tokens) {
            match unique {
                None => unique = Some(ctx),
                Some(prev) if prev == ctx => {}
                Some(_) => return InstancesContext::Ambiguous,
            }
        }
    }
    match unique {
        Some(ctx) => InstancesContext::Unambiguous(ctx),
        None => InstancesContext::Absent,
    }
}

/// Extracts an unambiguous session context length from LM Studio v1
/// `loaded_instances[].config.context_length`, distinguishing absence of
/// matching instances from disagreement or missing context data.
fn extract_loaded_instances_context(entry: &Value, requested_model: &str) -> InstancesContext {
    let Some(instances) = entry.get("loaded_instances").and_then(Value::as_array) else {
        return InstancesContext::Absent;
    };
    let mut unique: Option<usize> = None;
    for inst in instances {
        let id_matches = ["id", "model", "key"]
            .iter()
            .filter_map(|k| inst.get(*k).and_then(Value::as_str))
            .collect::<Vec<_>>();
        if !id_matches.is_empty()
            && !id_matches.iter().any(|s| {
                model_name_matches(s, requested_model)
                    || s.strip_prefix(requested_model)
                        .is_some_and(|rest| rest.starts_with(':') || rest.starts_with('@'))
            })
        {
            continue;
        }
        let InstancesContext::Unambiguous(ctx) = unique_context_tokens(
            inst,
            &["/config/context_length", "/context_length", "/n_ctx"],
        ) else {
            return InstancesContext::Ambiguous;
        };
        match unique {
            None => unique = Some(ctx),
            Some(prev) if prev == ctx => {}
            Some(_) => return InstancesContext::Ambiguous,
        }
    }
    match unique {
        Some(ctx) => InstancesContext::Unambiguous(ctx),
        None if !instances.is_empty() => InstancesContext::Ambiguous,
        None => InstancesContext::Absent,
    }
}

fn is_explicitly_unloaded(entry: &Value) -> bool {
    let state_unloaded =
        |s: &str| s.eq_ignore_ascii_case("not-loaded") || s.eq_ignore_ascii_case("unloaded");
    entry
        .get("state")
        .and_then(Value::as_str)
        .is_some_and(state_unloaded)
        || entry
            .pointer("/status/value")
            .and_then(Value::as_str)
            .is_some_and(state_unloaded)
        || entry
            .get("loaded_instances")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
}

/// Outcome of inspecting an OpenAI/LM Studio model-list endpoint for
/// `requested_model`. Preserves ambiguity, conflicts, `not-loaded` state and
/// multi-model listings so anonymous `/props` payloads are attributed only
/// when `requested_model` is confirmed as the sole active model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModelsProbeMatch {
    /// An entry matched `requested_model` without conflicting session limits.
    /// `sole_active_model` is true only when no other distinct model is listed
    /// and the matched model is not explicitly marked `not-loaded`.
    Matched {
        capacity: ContextCapacity,
        sole_active_model: bool,
    },
    /// The endpoint named other model(s) only, or reported conflicting session
    /// capacities for `requested_model`.
    AmbiguousOrMismatched,
    /// Endpoint was not a parseable non-empty model list.
    Unknown,
}

/// Outcome of inspecting llama.cpp `GET /props` for `requested_model`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PropsProbeMatch {
    /// `/props` explicitly named `requested_model`.
    Matched(ContextCapacity),
    /// `/props` omitted `model_alias`/`model`; callers may accept it only when
    /// another probe confirmed `requested_model` as the sole active model.
    Anonymous(ContextCapacity),
    /// `/props` named a different model or was not valid JSON.
    Unmatched,
}

/// Parses OpenAI-compatible `GET {base_url}/models`, LM Studio `/api/v1/models`,
/// or `/api/v0/models` JSON, distinguishing an unambiguous sole-active-model
/// match from multi-model, unloaded, conflicting, or mismatched listings.
pub(super) fn parse_openai_models_probe(text: &str, requested_model: &str) -> ModelsProbeMatch {
    let trimmed = text.trim();
    let Some(v) = super::json::parse_unique_json(trimmed) else {
        return if serde_json::from_str::<Value>(trimmed).is_ok() {
            ModelsProbeMatch::AmbiguousOrMismatched
        } else {
            ModelsProbeMatch::Unknown
        };
    };
    let Some(list) = v
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| v.get("models").and_then(Value::as_array))
    else {
        return ModelsProbeMatch::Unknown;
    };
    let entry_has_name = |item: &Value| {
        ["id", "key", "name", "model", "slug"].iter().any(|key| {
            item.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
    };
    let has_named_entry = list.iter().any(entry_has_name);
    let matches_entry = |item: &Value| {
        ["id", "key", "name", "model", "slug"].iter().any(|key| {
            item.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|s| model_name_matches(s, requested_model))
        })
    };
    let matched: Vec<&Value> = list.iter().filter(|item| matches_entry(item)).collect();
    if matched.is_empty() {
        return if has_named_entry {
            ModelsProbeMatch::AmbiguousOrMismatched
        } else {
            ModelsProbeMatch::Unknown
        };
    }
    let any_other_model = list
        .iter()
        .any(|item| !matches_entry(item) && entry_has_name(item));

    // Ignore explicitly unloaded catalog entries when at least one active or
    // non-unloaded entry exists, while preserving all non-unloaded matching
    // entries so conflicting session limits fail closed as ambiguous.
    let active_entries: Vec<&Value> = matched
        .iter()
        .copied()
        .filter(|item| !is_explicitly_unloaded(item))
        .collect();
    let candidates = if !active_entries.is_empty() {
        active_entries
    } else {
        matched
    };

    let parse_one = |entry: &Value| -> Option<ContextCapacity> {
        let not_loaded = is_explicitly_unloaded(entry);
        let session_tokens = if not_loaded {
            None
        } else {
            match extract_loaded_instances_context(entry, requested_model) {
                InstancesContext::Ambiguous => return None,
                InstancesContext::Unambiguous(ctx) => Some(ctx),
                InstancesContext::Absent => match unique_context_tokens(
                    entry,
                    &[
                        "/loaded_context_length",
                        "/max_model_len",
                        "/n_ctx",
                        "/num_ctx",
                        "/context_size",
                    ],
                ) {
                    InstancesContext::Ambiguous => return None,
                    InstancesContext::Unambiguous(ctx) => Some(ctx),
                    InstancesContext::Absent => None,
                },
            }
        };

        let model_max_tokens = [
            "/max_context_length",
            "/context_length",
            "/context_window",
            "/input_token_limit",
            "/max_input_tokens",
            "/meta/n_ctx_train",
            "/top_provider/context_length",
        ]
        .iter()
        .find_map(|ptr| json_usize(entry, ptr).and_then(valid_context_tokens));

        let max_output_tokens = [
            "/max_output_tokens",
            "/max_completion_tokens",
            "/output_token_limit",
            "/top_provider/max_completion_tokens",
        ]
        .iter()
        .find_map(|ptr| {
            json_usize(entry, ptr)
                .filter(|&n| (MIN_OUTPUT_RESERVE_TOKENS..=MAX_VALID_CONTEXT_TOKENS).contains(&n))
        });

        Some(ContextCapacity {
            session_tokens,
            model_max_tokens,
            max_output_tokens,
        })
    };

    let Some(first) = parse_one(candidates[0]) else {
        return ModelsProbeMatch::AmbiguousOrMismatched;
    };
    // Conflicting capacities across matching entries -> ambiguous; never
    // confirm anonymous `/props` or return an order-dependent window.
    for other in &candidates[1..] {
        let Some(cap) = parse_one(other) else {
            return ModelsProbeMatch::AmbiguousOrMismatched;
        };
        if cap != first {
            return ModelsProbeMatch::AmbiguousOrMismatched;
        }
    }
    let explicitly_not_loaded = candidates.iter().all(|entry| is_explicitly_unloaded(entry));
    ModelsProbeMatch::Matched {
        capacity: first,
        sole_active_model: !any_other_model && !explicitly_not_loaded && candidates.len() == 1,
    }
}

/// Parses OpenAI-compatible `GET {base_url}/models`, LM Studio `/api/v1/models`,
/// or `/api/v0/models` JSON for context capacity of `requested_model`.
pub fn parse_openai_models_capacity(text: &str, requested_model: &str) -> ContextCapacity {
    match parse_openai_models_probe(text, requested_model) {
        ModelsProbeMatch::Matched { capacity, .. } => capacity,
        ModelsProbeMatch::AmbiguousOrMismatched | ModelsProbeMatch::Unknown => {
            ContextCapacity::UNKNOWN
        }
    }
}

/// Parses llama.cpp server `GET /props`, distinguishing explicit model
/// identity from an anonymous `/props` payload.
pub(super) fn parse_llamacpp_props_probe(text: &str, requested_model: &str) -> PropsProbeMatch {
    let Some(v) = super::json::parse_unique_json(text.trim()) else {
        return PropsProbeMatch::Unmatched;
    };
    let declared_names: Vec<&str> = ["model_alias", "model"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(Value::as_str).map(str::trim))
        .filter(|s| !s.is_empty())
        .collect();
    let explicit_match = if !declared_names.is_empty() {
        if !declared_names
            .iter()
            .any(|name| model_name_matches(name, requested_model))
        {
            return PropsProbeMatch::Unmatched;
        }
        true
    } else {
        false
    };
    let session_tokens =
        match unique_context_tokens(&v, &["/default_generation_settings/n_ctx", "/n_ctx"]) {
            InstancesContext::Ambiguous => return PropsProbeMatch::Unmatched,
            InstancesContext::Unambiguous(ctx) => Some(ctx),
            InstancesContext::Absent => None,
        };
    let model_max_tokens = ["/n_ctx_train", "/meta/n_ctx_train"]
        .iter()
        .find_map(|ptr| json_usize(&v, ptr).and_then(valid_context_tokens));
    let cap = ContextCapacity {
        session_tokens,
        model_max_tokens,
        max_output_tokens: None,
    };
    if explicit_match {
        PropsProbeMatch::Matched(cap)
    } else {
        PropsProbeMatch::Anonymous(cap)
    }
}

/// Parses llama.cpp server `GET /props` for the active session `n_ctx`.
/// Returns `UNKNOWN` if `/props` names a different `model_alias` / `model`
/// than `requested_model`.
pub fn parse_llamacpp_props_capacity(text: &str, requested_model: &str) -> ContextCapacity {
    match parse_llamacpp_props_probe(text, requested_model) {
        PropsProbeMatch::Matched(cap) | PropsProbeMatch::Anonymous(cap) => cap,
        PropsProbeMatch::Unmatched => ContextCapacity::UNKNOWN,
    }
}

/// Parses Ollama `GET /api/ps` for an active loaded model's `context_length`.
/// Conflicting matching instances return `UNKNOWN`.
pub fn parse_ollama_ps_capacity(text: &str, requested_model: &str) -> ContextCapacity {
    let Some(v) = super::json::parse_unique_json(text.trim()) else {
        return ContextCapacity::UNKNOWN;
    };
    let Some(models) = v.get("models").and_then(Value::as_array) else {
        return ContextCapacity::UNKNOWN;
    };
    let matches: Vec<&Value> = models
        .iter()
        .filter(|item| {
            ["name", "model"].iter().any(|key| {
                item.get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|s| model_name_matches(s, requested_model))
            })
        })
        .collect();
    if matches.is_empty() {
        return ContextCapacity::UNKNOWN;
    }
    let mut unique: Option<usize> = None;
    for entry in matches {
        let InstancesContext::Unambiguous(ctx) =
            unique_context_tokens(entry, &["/context_length", "/num_ctx"])
        else {
            return ContextCapacity::UNKNOWN;
        };
        match unique {
            None => unique = Some(ctx),
            Some(prev) if prev == ctx => {}
            Some(_) => return ContextCapacity::UNKNOWN,
        }
    }
    ContextCapacity {
        session_tokens: unique,
        model_max_tokens: None,
        max_output_tokens: None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn context_capacity_prefers_active_session_over_model_max() {
        let cap = ContextCapacity {
            session_tokens: Some(4_096),
            model_max_tokens: Some(131_072),
            max_output_tokens: None,
        };
        assert_eq!(cap.effective_tokens(), Some(4_096));
        assert!(cap.has_session_limit());

        let only_max = ContextCapacity::from_model_max(131_072);
        // Catalog-only max never exceeds the conservative unknown-session default.
        assert_eq!(
            only_max.effective_tokens(),
            Some(DEFAULT_CONSERVATIVE_CONTEXT_TOKENS)
        );
        assert!(!only_max.has_session_limit());
        // Smaller catalog max still tightens below the default.
        assert_eq!(
            ContextCapacity::from_model_max(4_096).effective_tokens(),
            Some(4_096)
        );

        let mut merged = only_max;
        merged.merge(ContextCapacity::from_session(16_384));
        assert_eq!(merged.effective_tokens(), Some(16_384));
        assert_eq!(merged.model_max_tokens, Some(131_072));

        // Tightening never increases the session window.
        merged.tighten(32_768);
        assert_eq!(merged.effective_tokens(), Some(16_384));
        merged.tighten(4_096);
        assert_eq!(merged.effective_tokens(), Some(4_096));

        // Out-of-range values are ignored.
        assert_eq!(ContextCapacity::from_session(0).effective_tokens(), None);
        assert_eq!(ContextCapacity::from_session(128).effective_tokens(), None);
    }

    #[test]
    fn token_estimator_handles_english_json_non_ascii_and_unbroken_utf8() {
        assert_eq!(estimate_tokens(""), 0);
        let english =
            "We approved the rollout for Friday, then postponed it until the audit passes.";
        let eng_tok = estimate_tokens(english);
        assert!((14..=30).contains(&eng_tok), "english={eng_tok}");

        // Dense JSON costs more tokens per byte than plain English.
        let dense_json = r#"{"text":"Ship on Friday","at_s":12.5,"by_speaker":"S1"}"#;
        let json_tok = estimate_tokens(dense_json);
        assert!(json_tok >= 20, "json={json_tok}");

        // CJK and emoji are conservatively priced above bytes/4.
        let cjk = "会議の決定事項を確認しました。";
        let cjk_tok = estimate_tokens(cjk);
        assert!(cjk_tok >= cjk.chars().count(), "cjk={cjk_tok}");

        let emoji = "🚀🔥✅🎉👍";
        let emoji_tok = estimate_tokens(emoji);
        assert!(emoji_tok >= emoji.chars().count() * 2, "emoji={emoji_tok}");

        // Giant unbroken string stays bounded and conservative.
        let unbroken = "a".repeat(3_000);
        assert!(estimate_tokens(&unbroken) >= 900);
    }

    #[test]
    fn prompt_budget_reserves_output_margin_schema_and_word_list() {
        for ctx in [4_096usize, 8_192, 32_768] {
            let b = PromptBudget::for_phase(ctx, None, 480, 600, 500).unwrap();
            assert!(
                b.max_prompt_body_tokens()
                    + b.word_list_tokens
                    + b.schema_and_framing_tokens
                    + b.output_reserve_tokens
                    + b.safety_margin_tokens
                    <= ctx
            );
            assert!(b.max_prompt_body_tokens() >= 500 + MIN_DATA_TOKENS);
        }

        // Fixed overhead exceeding the window fails cleanly without panicking.
        let err = PromptBudget::for_phase(4_096, None, 500, 1_500, 2_500).unwrap_err();
        assert_eq!(err.code(), "inference");
        assert!(err.to_string().contains("leaves no room"), "{err}");
    }

    #[test]
    fn shrink_context_tokens_strictly_decreases_and_stops_at_floor() {
        assert_eq!(
            shrink_context_tokens(32_768, Some(4_096), 0, 0),
            Some(4_096)
        );
        assert_eq!(shrink_context_tokens(8_192, None, 0, 0), Some(4_096));
        assert_eq!(shrink_context_tokens(4_096, None, 0, 0), Some(3_072));
        assert_eq!(shrink_context_tokens(1_024, None, 0, 0), None);
        // Reported limit larger than current still shrinks geometrically.
        assert_eq!(
            shrink_context_tokens(8_192, Some(32_768), 0, 0),
            Some(4_096)
        );
        // Failed request smaller than current recomposes a full window (reduced
        // input + reply reserve + safety margin) strictly below `current`.
        let next = shrink_context_tokens(32_768, None, 6_000, 0).unwrap();
        assert!(next < 32_768 && next > 4_500, "next={next}");
        let budget = PromptBudget::for_phase(next, None, 0, 0, 0).unwrap();
        assert!(budget.max_total_input_tokens() < 6_000);

        // Fixed overhead (1,960 tokens) with 807 data tokens (2,767 total input)
        // must shrink data without collapsing below viable overhead.
        let narrow = shrink_context_tokens(8_192, None, 2_767, 1_960).unwrap();
        assert!(narrow < 8_192, "narrow={narrow}");
        let narrow_budget = PromptBudget::for_phase(narrow, None, 600, 100, 1_260).unwrap();
        assert!(
            narrow_budget.max_total_input_tokens() < 2_767,
            "narrow must make strict input progress: max_input={}",
            narrow_budget.max_total_input_tokens()
        );
        // Already at or below the viable floor or minimum data budget -> None.
        assert_eq!(shrink_context_tokens(2_700, None, 2_500, 2_000), None);
        assert_eq!(shrink_context_tokens(8_192, None, 2_020, 1_960), None);
        // Numeric ceiling still shrinks below an underestimated failing prompt
        // and stops if fixed overhead leaves no shrinkable data.
        let under = shrink_context_tokens(32_768, Some(4_096), 2_500, 600).unwrap();
        assert!(
            (MIN_CONTEXT_TOKENS..4_096).contains(&under),
            "under={under}"
        );
        assert_eq!(shrink_context_tokens(32_768, Some(4_096), 650, 600), None);
    }

    #[test]
    fn explicit_stop_reason_rejects_truncation_and_filter_while_keeping_stop_tokens() {
        for bad_trunc in ["length", "max_tokens", "model_length", "max_output_tokens"] {
            let err = check_explicit_stop_reason("http", Some(bad_trunc)).unwrap_err();
            assert!(is_truncated_reply_error(&err), "{bad_trunc}: {err}");
        }
        for bad_filter in [
            "content_filter",
            "refusal",
            "safety",
            "recitation",
            "incomplete",
        ] {
            let err = check_explicit_stop_reason("http", Some(bad_filter)).unwrap_err();
            assert!(
                err.to_string().contains(ABNORMAL_FINISH_MARKER),
                "{bad_filter}: {err}"
            );
        }
        for ok in [
            None,
            Some("stop"),
            Some("end_turn"),
            Some("eos"),
            Some("<|eot_id|>"),
            Some("}"),
            Some("###"),
        ] {
            assert!(check_explicit_stop_reason("http", ok).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn inspects_http_context_errors_without_leaking_body() {
        let llamacpp = json!({
            "error": {
                "code": 400,
                "message": "request (5200 tokens) exceeds the available context size (4096 tokens) SECRET_TRANSCRIPT",
                "type": "exceed_context_size_error",
                "n_prompt_tokens": 5200,
                "n_ctx": 4096
            }
        })
        .to_string();
        assert_eq!(
            inspect_http_context_error(400, Some(&llamacpp)),
            Some(Some(4096))
        );
        let err = context_limit_error("openai-http", Some(4096));
        assert!(!err.to_string().contains("SECRET_TRANSCRIPT"));
        assert_eq!(parse_context_limit_error(&err), Some(Some(4096)));

        let openai = json!({
            "error": {
                "message": "This model's maximum context length is 8192 tokens.",
                "code": "context_length_exceeded"
            }
        })
        .to_string();
        assert_eq!(
            inspect_http_context_error(400, Some(&openai)),
            Some(Some(8192))
        );

        let lmstudio = r#"{"error":"Trying to keep the first 5200 tokens. However, the model is loaded with context length of only 4096 tokens."}"#;
        assert_eq!(
            inspect_http_context_error(400, Some(lmstudio)),
            Some(Some(4096))
        );

        // HTTP 413 always signals oversize even without a body.
        assert_eq!(inspect_http_context_error(413, None), Some(None));

        // HTTP 413 byte-payload limits are NEVER mistaken for token limits.
        let bytes_large = r#"{"error":{"message":"Payload too large: 24000 bytes > 16384 bytes"}}"#;
        assert_eq!(
            inspect_http_context_error(413, Some(bytes_large)),
            Some(None)
        );
        let bytes_small = r#"{"error":{"message":"Payload too large: 8500 bytes > 3072 bytes"}}"#;
        assert_eq!(
            inspect_http_context_error(413, Some(bytes_small)),
            Some(None)
        );
        let bytes_named = r#"{"error":{"message":"Maximum context length is 3072 bytes"}}"#;
        assert_eq!(
            inspect_http_context_error(413, Some(bytes_named)),
            Some(None)
        );
        // HTTP 413 carrying an explicit token limit still extracts the token limit.
        let ctx_413 = r#"{"error":{"message":"maximum context length is 4096 tokens"}}"#;
        assert_eq!(
            inspect_http_context_error(413, Some(ctx_413)),
            Some(Some(4096))
        );

        // Unrelated HTTP 400 (e.g. temperature unsupported) is NOT a context error.
        let temp_err =
            r#"{"error":{"message":"Unsupported value: 'temperature' does not support 0"}}"#;
        assert_eq!(inspect_http_context_error(400, Some(temp_err)), None);
    }

    #[test]
    fn parses_server_capacity_metadata_distinguishing_session_and_model_max() {
        let lmstudio_v0 = r#"{
            "data": [{
                "id": "qwen2.5-7b",
                "state": "loaded",
                "max_context_length": 32768,
                "loaded_context_length": 4096
            }]
        }"#;
        let cap = parse_openai_models_capacity(lmstudio_v0, "qwen2.5-7b");
        assert_eq!(cap.session_tokens, Some(4_096));
        assert_eq!(cap.model_max_tokens, Some(32_768));
        assert_eq!(cap.effective_tokens(), Some(4_096));

        // LM Studio v1 `/api/v1/models` with loaded_instances[].config.context_length.
        let lmstudio_v1 = r#"{
            "models": [{
                "key": "qwen2.5-7b",
                "max_context_length": 131072,
                "loaded_instances": [
                    {"id": "qwen2.5-7b", "config": {"context_length": 4096}}
                ]
            }]
        }"#;
        let cap = parse_openai_models_capacity(lmstudio_v1, "qwen2.5-7b");
        assert_eq!(cap.session_tokens, Some(4_096));
        assert_eq!(cap.model_max_tokens, Some(131_072));
        assert_eq!(cap.effective_tokens(), Some(4_096));

        // Different model is never misattributed to the requested model.
        assert_eq!(
            parse_openai_models_capacity(lmstudio_v1, "other-model"),
            ContextCapacity::UNKNOWN
        );

        let llamacpp_models = r#"{
            "data": [{
                "id": "local",
                "meta": { "n_ctx_train": 131072 }
            }]
        }"#;
        let mut cap = parse_openai_models_capacity(llamacpp_models, "local");
        assert_eq!(cap.session_tokens, None);
        assert_eq!(cap.model_max_tokens, Some(131_072));
        // Without session confirmation, catalog max stays capped conservatively.
        assert_eq!(
            cap.effective_tokens(),
            Some(DEFAULT_CONSERVATIVE_CONTEXT_TOKENS)
        );
        let props = r#"{"model_alias": "local", "default_generation_settings": {"n_ctx": 8192}}"#;
        cap.merge(parse_llamacpp_props_capacity(props, "local"));
        assert_eq!(cap.session_tokens, Some(8_192));
        assert_eq!(cap.model_max_tokens, Some(131_072));
        assert_eq!(cap.effective_tokens(), Some(8_192));
        // Mismatched `/props` model_alias is ignored.
        assert_eq!(
            parse_llamacpp_props_capacity(props, "other-model"),
            ContextCapacity::UNKNOWN
        );

        let ollama_ps = r#"{"models": [{"name": "llama3:latest", "context_length": 4096}]}"#;
        let cap = parse_ollama_ps_capacity(ollama_ps, "llama3");
        assert_eq!(cap.effective_tokens(), Some(4_096));

        let vllm = r#"{"data": [{"id": "meta-llama/Llama-3", "max_model_len": 32768}]}"#;
        let cap = parse_openai_models_capacity(vllm, "meta-llama/Llama-3");
        assert_eq!(cap.session_tokens, Some(32_768));
        assert_eq!(cap.effective_tokens(), Some(32_768));

        // Conflicting or incomplete loaded_instances fail closed (never falling
        // back to max_model_len or authorizing anonymous /props).
        let conflicting_instances = r#"{"data":[{"id":"m","state":"loaded","max_model_len":65536,"loaded_instances":[{"id":"m@0","config":{"context_length":4096}},{"id":"m@1","config":{"context_length":32768}}]}]}"#;
        assert_eq!(
            parse_openai_models_probe(conflicting_instances, "m"),
            ModelsProbeMatch::AmbiguousOrMismatched
        );
        let missing_instance_ctx = r#"{"data":[{"id":"m","state":"loaded","max_model_len":65536,"loaded_instances":[{"id":"m@0","config":{"context_length":32768}},{"id":"m@1"}]}]}"#;
        assert_eq!(
            parse_openai_models_probe(missing_instance_ctx, "m"),
            ModelsProbeMatch::AmbiguousOrMismatched
        );
        // Agreeing loaded_instances stay unambiguous.
        let agreeing_instances = r#"{"data":[{"id":"m","state":"loaded","loaded_instances":[{"id":"m@0","config":{"context_length":32768}},{"id":"m@1","config":{"context_length":32768}}]}]}"#;
        assert_eq!(
            parse_openai_models_probe(agreeing_instances, "m"),
            ModelsProbeMatch::Matched {
                capacity: ContextCapacity {
                    session_tokens: Some(32_768),
                    model_max_tokens: None,
                    max_output_tokens: None,
                },
                sole_active_model: true,
            }
        );
        // Unloaded states (loaded_instances: [], state: unloaded, status.value: unloaded)
        // never confirm sole_active_model for anonymous /props.
        for unloaded in [
            r#"{"models":[{"key":"m","max_context_length":65536,"loaded_instances":[]}]}"#,
            r#"{"data":[{"id":"m","state":"unloaded","max_model_len":65536}]}"#,
            r#"{"data":[{"id":"m","status":{"value":"unloaded"},"max_model_len":65536}]}"#,
        ] {
            let ModelsProbeMatch::Matched {
                capacity,
                sole_active_model,
            } = parse_openai_models_probe(unloaded, "m")
            else {
                panic!("expected Matched(unloaded) for {unloaded}");
            };
            assert_eq!(capacity.session_tokens, None, "{unloaded}");
            assert!(!sole_active_model, "{unloaded}");
        }
        // Duplicate top-level entries disagreeing on model_max_tokens fail closed.
        let dup_max = r#"{"data":[{"id":"m","max_context_length":4096},{"id":"m","max_context_length":32768}]}"#;
        assert_eq!(
            parse_openai_models_probe(dup_max, "m"),
            ModelsProbeMatch::AmbiguousOrMismatched
        );
        // Ollama /api/ps fails closed when one matching instance lacks context_length.
        let ollama_partial = r#"{"models":[{"name":"llama3:latest","context_length":32768},{"name":"llama3:latest"}]}"#;
        assert_eq!(
            parse_ollama_ps_capacity(ollama_partial, "llama3"),
            ContextCapacity::UNKNOWN
        );
    }
}
