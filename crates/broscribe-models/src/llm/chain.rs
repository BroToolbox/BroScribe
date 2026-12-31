//! Ordered fallback over the profile's `llm` providers (design §8.4): each
//! provider gets one retry; a reply that is usable but flawed is retried once
//! and then kept.

use std::time::{Duration, Instant};

use broscribe_core::{Error, Result};
use serde::Serialize;
use serde_json::Value;

use super::LlmProvider;
use crate::outbound::RequestScope;

/// The caller's judgement of a schema-valid reply.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict<T> {
    Accept(T),
    /// Usable after cleanup (e.g. unknown speaker references cleared):
    /// retried once, kept if the retry is no better.
    Flawed {
        value: T,
        issues: Vec<String>,
    },
    /// Unusable: retry, then the next provider.
    Reject(String),
}

/// One provider call, for reports. `outcome` never holds reply text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Attempt {
    pub provider: String,
    pub outcome: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChainOutput<T> {
    pub value: T,
    pub provider: String,
    /// The model requested from the provider (`None`: its default).
    pub requested_model: Option<String>,
    /// The model the provider reported for the kept reply, if any.
    pub reported_model: Option<String>,
    pub attempts: Vec<Attempt>,
    /// Issues of a flawed reply that was kept; empty when accepted.
    pub issues: Vec<String>,
    /// The kept reply's own request may have carried the Word list, whatever
    /// a later one did ([`LlmProvider::word_list`]).
    pub word_list: bool,
}

/// Tries `providers` in order, each at most twice, until `check` accepts a
/// reply. Must not be called while holding the library lock.
pub fn complete_with_fallback<T>(
    providers: &[&dyn LlmProvider],
    prompt: &str,
    schema: &Value,
    timeout: Duration,
    scope: &RequestScope<'_>,
    check: impl Fn(&Value) -> Verdict<T>,
) -> Result<ChainOutput<T>> {
    let mut failed = Vec::new();
    complete_or_note(
        providers,
        prompt,
        schema,
        timeout,
        scope,
        &mut failed,
        check,
    )
}

/// [`complete_with_fallback`] that leaves the calls in `failed` when no
/// provider gave a usable reply.
pub fn complete_or_note<T>(
    providers: &[&dyn LlmProvider],
    prompt: &str,
    schema: &Value,
    timeout: Duration,
    scope: &RequestScope<'_>,
    failed: &mut Vec<Attempt>,
    check: impl Fn(&Value) -> Verdict<T>,
) -> Result<ChainOutput<T>> {
    complete_chain(
        providers, prompt, schema, timeout, None, 2, scope, failed, check,
    )
}

/// Like [`complete_or_note`], capped at a single attempt per provider (used for
/// bounded single local retries after truncation so transient follow-up errors
/// never trigger extra uploads).
pub fn complete_once_or_note<T>(
    providers: &[&dyn LlmProvider],
    prompt: &str,
    schema: &Value,
    timeout: Duration,
    scope: &RequestScope<'_>,
    failed: &mut Vec<Attempt>,
    check: impl Fn(&Value) -> Verdict<T>,
) -> Result<ChainOutput<T>> {
    complete_chain(
        providers, prompt, schema, timeout, None, 1, scope, failed, check,
    )
}

/// Applies one absolute deadline to all provider calls and retries in the stage.
pub fn complete_with_fallback_until<T>(
    providers: &[&dyn LlmProvider],
    prompt: &str,
    schema: &Value,
    timeout: Duration,
    deadline: Instant,
    scope: &RequestScope<'_>,
    check: impl Fn(&Value) -> Verdict<T>,
) -> Result<ChainOutput<T>> {
    complete_chain(
        providers,
        prompt,
        schema,
        timeout,
        Some(deadline),
        2,
        scope,
        &mut Vec::new(),
        check,
    )
}

#[allow(clippy::too_many_arguments)]
fn complete_chain<T>(
    providers: &[&dyn LlmProvider],
    prompt: &str,
    schema: &Value,
    timeout: Duration,
    deadline: Option<Instant>,
    max_tries: usize,
    scope: &RequestScope<'_>,
    failed: &mut Vec<Attempt>,
    check: impl Fn(&Value) -> Verdict<T>,
) -> Result<ChainOutput<T>> {
    if providers.is_empty() {
        return Err(Error::InvalidInput(
            "no LLM provider is enabled for this profile".into(),
        ));
    }
    let transcript = matches!(scope, RequestScope::Transcript { .. });
    let mut attempts = Vec::new();
    for provider in providers {
        let mut flawed = None;
        for _ in 0..max_tries {
            scope.check_cancelled()?;
            let budget = remaining_budget(timeout, deadline)?;
            let reply = provider.complete_scoped(prompt, schema, budget, scope);
            let word_list = provider.word_list();
            scope.check_cancelled()?;
            let (outcome, permanent) = match reply {
                Err(e)
                    if matches!(
                        e.code(),
                        "interrupted"
                            | broscribe_core::dictation::DICTATION_TARGET_BLOCKED
                            | super::json::DICTATION_REPLY_BLOCKED
                            | "lease_lost"
                            | "consent_required"
                            | broscribe_core::confirmation::CHANGED_CODE
                            | broscribe_core::dictation::DICTATION_BUSY
                            | broscribe_core::publication::STALE_TRANSCRIPT
                    ) =>
                {
                    return Err(e);
                }
                Err(e) => {
                    if transcript {
                        flawed = None;
                    }
                    let permanent = is_permanent_provider_error(&e, scope);
                    (e.to_string(), permanent)
                }
                Ok(reply) => match check(&reply.value) {
                    Verdict::Accept(value) => {
                        attempts.push(Attempt {
                            provider: provider.id().to_string(),
                            outcome: "ok".into(),
                        });
                        return Ok(ChainOutput {
                            value,
                            provider: provider.id().to_string(),
                            requested_model: provider.model().map(str::to_string),
                            reported_model: reply.reported_model,
                            attempts,
                            issues: Vec::new(),
                            word_list,
                        });
                    }
                    Verdict::Flawed { value, issues } => {
                        let outcome = format!("flawed: {}", issues.join("; "));
                        flawed = Some((value, issues, reply.reported_model, word_list));
                        (outcome, false)
                    }
                    Verdict::Reject(why) => {
                        if transcript {
                            flawed = None;
                        }
                        (format!("rejected: {why}"), false)
                    }
                },
            };
            attempts.push(Attempt {
                provider: provider.id().to_string(),
                outcome,
            });
            if permanent {
                break;
            }
        }
        if let Some((value, issues, reported_model, word_list)) = flawed {
            return Ok(ChainOutput {
                value,
                provider: provider.id().to_string(),
                requested_model: provider.model().map(str::to_string),
                reported_model,
                attempts,
                issues,
                word_list,
            });
        }
    }
    let summary: Vec<String> = attempts
        .iter()
        .map(|a| format!("{}: {}", a.provider, a.outcome))
        .collect();
    failed.extend(attempts);
    Err(Error::Inference(format!(
        "no provider produced a usable reply ({})",
        summary.join("; ")
    )))
}

fn remaining_budget(timeout: Duration, deadline: Option<Instant>) -> Result<Duration> {
    match deadline {
        Some(deadline) => deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .map(|remaining| remaining.min(timeout))
            .ok_or_else(|| Error::Inference("the provider chain exceeded its deadline".into())),
        None => Ok(timeout),
    }
}

/// Errors that will not succeed on an immediate identical retry against the
/// same provider (permanent 4xx client/auth errors, oversize replies, invalid
/// requests), so the chain falls back to the next provider without re-uploading
/// the prompt. Transient errors (timeouts, connection errors, 408, 429, 5xx,
/// malformed/schema replies) are retried once. Truncated replies are permanent
/// only in [`RequestScope::Transcript`] where adaptive map/reduce manages
/// local retries and bounded shrinking; translation preserves its two-try
/// contract per request (design §8.4a) and dictation stays untouched.
fn is_permanent_provider_error(e: &Error, scope: &RequestScope<'_>) -> bool {
    match e {
        Error::InvalidInput(_)
        | Error::NotFound(_)
        | Error::Unsupported(_)
        | Error::ReauthRequired(_)
        | Error::NotConfigured(_) => true,
        Error::Service { code, .. } => matches!(*code, "invalid_request" | "invalid_input"),
        Error::Inference(msg) => {
            let transcript = matches!(scope, RequestScope::Transcript { .. });
            if is_oversize_reply_error(msg)
                || super::budget::is_context_limit_message(msg)
                || (transcript && super::budget::is_truncated_reply_message(msg))
                || (transcript && msg.contains(super::process::PROMPT_NOT_READ))
                || msg.contains(super::budget::ABNORMAL_FINISH_MARKER)
            {
                return true;
            }
            if let Some(status) = parse_http_status(msg) {
                return (400..500).contains(&status) && !matches!(status, 408 | 429);
            }
            false
        }
        _ => false,
    }
}

pub fn is_oversize_reply_error(msg: &str) -> bool {
    msg.contains(super::http::REPLY_TOO_LARGE)
        || (msg.contains(super::agent_cli::REPLY_FILE_TOO_LARGE) && msg.contains(" MiB"))
        || (msg.contains(super::process::STDOUT_TOO_LARGE) && msg.contains(" MiB"))
}

fn parse_http_status(msg: &str) -> Option<u16> {
    let tail = msg.rsplit_once("HTTP ")?.1;
    let digits = tail.get(..3)?;
    if digits.bytes().all(|b| b.is_ascii_digit())
        && tail.as_bytes().get(3).is_none_or(|b| !b.is_ascii_digit())
    {
        digits.parse().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::llm::fake::FakeLlm;

    fn schema() -> Value {
        json!({"type":"object","required":["n"],"properties":{"n":{"type":"integer"}}})
    }

    fn check(v: &Value) -> Verdict<i64> {
        match v["n"].as_i64() {
            Some(n) if n >= 10 => Verdict::Accept(n),
            Some(n) if n >= 0 => Verdict::Flawed {
                value: n,
                issues: vec!["small".into()],
            },
            _ => Verdict::Reject("negative".into()),
        }
    }

    #[test]
    fn retries_and_fallback_providers_share_one_stage_deadline() {
        // Provider A exhausts its two attempts. Provider B consumes the
        // remaining stage budget, so it cannot retry and C and D never run.
        struct SlowProvider(std::sync::Mutex<Vec<Duration>>);

        impl LlmProvider for SlowProvider {
            fn id(&self) -> &str {
                "slow"
            }

            fn model(&self) -> Option<&str> {
                None
            }

            fn complete_json(
                &self,
                _: &str,
                _: &Value,
                timeout: Duration,
            ) -> Result<super::super::Completion> {
                self.0.lock().unwrap().push(timeout);
                std::thread::sleep(timeout);
                Ok(super::super::Completion {
                    value: json!({"n": -1}),
                    reported_model: None,
                })
            }
        }

        let a = FakeLlm::new("a");
        a.push_reply(json!({"n": -1}));
        a.push_reply(json!({"n": -1}));
        let b = SlowProvider(std::sync::Mutex::new(Vec::new()));
        let c = FakeLlm::new("c");
        let d = FakeLlm::new("d");
        let total = Duration::from_millis(100);
        let error = complete_with_fallback_until(
            &[&a, &b, &c, &d],
            "p",
            &schema(),
            Duration::from_secs(20),
            Instant::now() + total,
            &RequestScope::Direct,
            check,
        )
        .unwrap_err();
        assert!(error.to_string().contains("exceeded its deadline"));
        assert_eq!(a.calls(), 2);
        let budgets = b.0.lock().unwrap();
        assert_eq!(budgets.len(), 1);
        assert!(budgets[0] <= total);
        assert_eq!(c.calls(), 0);
        assert_eq!(d.calls(), 0);
    }

    #[test]
    fn first_provider_accepts() {
        let a = FakeLlm::new("a");
        a.push_reply(json!({"n": 10}));
        let b = FakeLlm::new("b");
        let out = complete_with_fallback(
            &[&a, &b],
            "p",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Direct,
            check,
        )
        .unwrap();
        assert_eq!((out.value, out.provider.as_str()), (10, "a"));
        assert_eq!(b.calls(), 0);
    }

    #[test]
    fn schema_failure_retries_once_then_falls_back() {
        let a = FakeLlm::new("a");
        a.push_reply(json!({"n": "x"}));
        a.push_reply(json!({"wrong": 1}));
        let b = FakeLlm::new("b");
        b.push_reply(json!({"n": 11}));
        let out = complete_with_fallback(
            &[&a, &b],
            "p",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Direct,
            check,
        )
        .unwrap();
        assert_eq!(a.calls(), 2);
        assert_eq!((out.value, out.provider.as_str()), (11, "b"));
        assert_eq!(out.attempts.len(), 3);
    }

    #[test]
    fn dictation_refusal_stops_before_retry_or_fallback() {
        use super::super::json::{DictationReply, parse_dictation_envelope};
        let provider = FakeLlm::new("primary");
        let fallback = FakeLlm::new("fallback");
        let refusal =
            parse_dictation_envelope(r#"{"refusal":"declined"}"#, DictationReply::Candidate)
                .unwrap_err();
        provider.push_error(refusal);
        fallback.push_reply(json!({"n": 10}));
        let error = complete_with_fallback(
            &[&provider, &fallback],
            "synthetic",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Dictation {
                cancelled: None,
                source: crate::outbound::DictationSource::Live(&|| true),
            },
            check,
        )
        .unwrap_err();
        assert_eq!(error.code(), "dictation_reply_blocked");
        assert_eq!((provider.calls(), fallback.calls()), (1, 0));
    }

    #[test]
    fn gate_denial_or_interruption_stops_fallback_even_after_a_flawed_reply() {
        for error in [
            Error::ConsentRequired("Provider approval changed.".into()),
            broscribe_core::publication::stale_transcript(),
            Error::Service {
                code: "interrupted",
                message: "generation was interrupted; nothing was saved".into(),
            },
        ] {
            let code = error.code();
            let message = error.to_string();
            let a = FakeLlm::new("a");
            a.push_reply(json!({"n": 3}));
            a.push_error(error);
            let b = FakeLlm::new("b");
            b.push_reply(json!({"n": 50}));
            let error = complete_with_fallback(
                &[&a, &b],
                "p",
                &schema(),
                Duration::from_secs(1),
                &RequestScope::Direct,
                check,
            )
            .unwrap_err();
            assert_eq!(error.code(), code);
            assert_eq!(error.to_string(), message);
            assert_eq!(a.calls(), 2);
            assert_eq!(b.calls(), 0);
        }
    }

    #[test]
    fn retry_succeeds_on_same_provider() {
        let a = FakeLlm::new("a");
        a.push_reply(json!({"n": -1}));
        a.push_reply(json!({"n": 12}));
        let out = complete_with_fallback(
            &[&a],
            "p",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Direct,
            check,
        )
        .unwrap();
        assert_eq!(out.value, 12);
        assert_eq!(a.calls(), 2);
    }

    #[test]
    fn flawed_is_retried_then_kept() {
        let a = FakeLlm::new("a");
        a.push_reply(json!({"n": 3}));
        a.push_reply(json!({"n": 4}));
        let b = FakeLlm::new("b");
        b.push_reply(json!({"n": 50}));
        let out = complete_with_fallback(
            &[&a, &b],
            "p",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Direct,
            check,
        )
        .unwrap();
        assert_eq!((out.value, out.provider.as_str()), (4, "a"));
        assert_eq!(out.issues, vec!["small"]);
        assert_eq!(b.calls(), 0, "a flawed reply does not fall back");
    }

    #[test]
    fn all_fail() {
        let a = FakeLlm::new("a");
        a.push_error(Error::Inference("a timed out".into()));
        let err = complete_with_fallback(
            &[&a],
            "p",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Direct,
            check,
        )
        .unwrap_err();
        assert!(err.to_string().contains("a timed out"), "{err}");
        assert_eq!(a.calls(), 2, "unscripted second call also fails");
        assert!(
            complete_with_fallback(
                &[],
                "p",
                &schema(),
                Duration::from_secs(1),
                &RequestScope::Direct,
                check
            )
            .is_err()
        );
    }

    #[test]
    fn records_requested_and_reported_models() {
        let a = FakeLlm::new("a")
            .with_model("alias")
            .with_reported_model("alias-v5");
        a.push_reply(json!({"n": 10}));
        let out = complete_with_fallback(
            &[&a],
            "p",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Direct,
            check,
        )
        .unwrap();
        assert_eq!(out.requested_model.as_deref(), Some("alias"));
        assert_eq!(out.reported_model.as_deref(), Some("alias-v5"));

        // Provider default, nothing reported; a kept flawed reply too.
        let b = FakeLlm::new("b");
        b.push_reply(json!({"n": 3}));
        b.push_reply(json!({"n": 4}));
        let out = complete_with_fallback(
            &[&b],
            "p",
            &schema(),
            Duration::from_secs(1),
            &RequestScope::Direct,
            check,
        )
        .unwrap();
        assert_eq!((out.requested_model, out.reported_model), (None, None));
    }

    #[test]
    fn permanent_client_errors_skip_duplicate_retry_and_fall_back() {
        let permanent_errors = [
            Error::Inference("openai-http: HTTP 400".into()),
            Error::Inference("openai-http: HTTP 401".into()),
            Error::Inference("openai-http: HTTP 403".into()),
            Error::Inference("openai-http: HTTP 404".into()),
            Error::Inference("openai-http: HTTP 413".into()),
            Error::Inference("openai-http: HTTP 422".into()),
            Error::Inference("openai-http: reading the reply failed (reply too large)".into()),
            Error::Inference("the reply file is larger than 32 MiB".into()),
            Error::Inference("codex wrote more than 32 MiB".into()),
            Error::InvalidInput("bad request".into()),
            Error::ReauthRequired("token expired".into()),
            Error::Service {
                code: "invalid_request",
                message: "invalid prompt".into(),
            },
        ];
        for err in permanent_errors {
            let label = err.to_string();
            let a = FakeLlm::new("a");
            a.push_error(err);
            let b = FakeLlm::new("b");
            b.push_reply(json!({"n": 15}));
            let out = complete_with_fallback(
                &[&a, &b],
                "p",
                &schema(),
                Duration::from_secs(1),
                &RequestScope::Direct,
                check,
            )
            .unwrap();
            assert_eq!(a.calls(), 1, "must not retry permanent error: {label}");
            assert_eq!(b.calls(), 1, "must fall back to next provider: {label}");
            assert_eq!((out.value, out.provider.as_str()), (15, "b"));
            assert_eq!(out.attempts.len(), 2);
        }
    }

    #[test]
    fn transient_errors_still_retry_once_before_fallback() {
        let transient_errors = [
            Error::Inference("openai-http: HTTP 408".into()),
            Error::Inference("openai-http: HTTP 429".into()),
            Error::Inference("openai-http: HTTP 500".into()),
            Error::Inference("openai-http: HTTP 502".into()),
            Error::Inference("openai-http: HTTP 503".into()),
            Error::Inference("openai-http: request failed (timed out)".into()),
            Error::Inference("openai-http: request failed (connection error)".into()),
            Error::Inference("codex timed out after 60 s and was stopped".into()),
            Error::Inference("codex failed (exit status: 1; 0 bytes on stderr)".into()),
            Error::Schema("openai-http: the reply is not JSON".into()),
            Error::Schema("codex: the reply is not JSON".into()),
            crate::llm::budget::truncated_reply_error("openai-http"),
        ];
        for err in transient_errors {
            let label = err.to_string();
            let a = FakeLlm::new("a");
            a.push_error(err);
            a.push_reply(json!({"n": 20}));
            let b = FakeLlm::new("b");
            let out = complete_with_fallback(
                &[&a, &b],
                "p",
                &schema(),
                Duration::from_secs(1),
                &RequestScope::Direct,
                check,
            )
            .unwrap();
            assert_eq!(a.calls(), 2, "must retry transient error: {label}");
            assert_eq!(b.calls(), 0);
            assert_eq!((out.value, out.provider.as_str()), (20, "a"));
        }
    }
}
