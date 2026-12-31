//! LLM providers (design §8.4, plan M2 §2, §9.7): agent CLIs under the user's
//! own login and OpenAI-compatible HTTP servers, all from `[[provider]]`
//! registry entries. Providers are off until enabled with consent; the
//! pipeline prepares the request and its source. The shared dispatch gate
//! reads approval under the library lock before handing off to the transport.
//! Inference and response handling stay outside that lock.

pub mod agent_cli;
pub mod budget;
pub mod chain;
pub mod detect;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod http;
pub mod json;
pub mod models;
pub mod process;
pub mod registry;
pub mod reply;

use std::time::Duration;

use broscribe_core::Result;
use broscribe_core::config::Config;
use std::path::Path;

use crate::outbound::{OutboundProvider, RequestScope, Selection};
use serde_json::Value;

use crate::execution::ExecutionContext;

pub use agent_cli::{AgentCliProvider, check_consent};
pub use budget::{
    ABNORMAL_FINISH_MARKER, CONSERVATIVE_SINGLE_SHOT_FLOOR_TOKENS, CONTEXT_LIMIT_MARKER,
    ContextCapacity, DEFAULT_CONSERVATIVE_CONTEXT_TOKENS, MAX_ADAPTIVE_SHRINK_ATTEMPTS,
    MIN_CONTEXT_TOKENS, MIN_DATA_TOKENS, MIN_OUTPUT_RESERVE_TOKENS, PromptBudget,
    TRUNCATED_REPLY_MARKER, context_limit_error, estimate_request_tokens, estimate_tokens,
    is_truncated_reply_error, parse_context_limit_error, schema_overhead_tokens,
    shrink_context_tokens, truncated_reply_error,
};
pub use chain::{
    Attempt, ChainOutput, Verdict, complete_once_or_note, complete_or_note, complete_with_fallback,
    is_oversize_reply_error,
};
pub use detect::{Availability, Detection, SearchPaths, detect};
#[cfg(any(test, feature = "test-support"))]
pub use fake::FakeLlm;
pub use http::{OpenAiHttpProvider, api_key_secret, http_endpoint_is_local, normalized_origin};
pub use models::{ListedModel, ModelList, ModelSource, list_models_scoped};
pub use process::PROMPT_NOT_READ;
pub use registry::{
    ModelListFormat, ModelListing, ProviderEntry, ProviderPurpose, ProviderRegistry,
    ProviderRuntime, ReportedModel, StderrHeader,
};
pub use reply::{
    EnrichmentReply, ReplyContext, TemplateReply, TranslatedSegmentReply, TranslationExpectation,
    TranslationReply, check_enrichment, check_template, check_translation, enrichment_schema,
    template_schema, translation_schema,
};

/// Default time allowed for one provider call.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// One provider reply.
#[derive(Clone, Debug, PartialEq)]
pub struct Completion {
    /// The reply, already checked against the schema.
    pub value: Value,
    /// Model the vendor reported for this call (the registry's
    /// `reported_model` source, or the HTTP response's `model`), when it
    /// passes `validate_model_name`. Never the requested model.
    pub reported_model: Option<String>,
}

pub trait LlmProvider: Send + Sync {
    /// Registry provider id.
    fn id(&self) -> &str;
    /// Model requested for this provider's calls, if any (`None`: the CLI's default).
    fn model(&self) -> Option<&str>;
    /// Whether it is a server on the network, which can answer several
    /// requests at once.
    fn is_remote_server(&self) -> bool {
        false
    }
    /// Whether its last request may have carried the Word list, so that the
    /// reply can hold what only that list says.
    fn word_list(&self) -> bool {
        false
    }
    /// Effective context capacity already known for this provider without
    /// making a network call.
    fn context_capacity(&self) -> ContextCapacity {
        ContextCapacity::UNKNOWN
    }
    /// Sets an in-memory per-run dispatch context cap (e.g. after an adaptive
    /// geometric shrink without an explicit server limit) so the transport
    /// enforces the active planned window on final dispatch without promoting
    /// an estimate to a verified session limit.
    fn set_dispatch_context_limit(&self, _limit_tokens: Option<usize>) {}
    /// Probes the provider for active session or model context capacity
    /// without sending any transcript or meeting data. Consent, approval,
    /// transcript-staleness and cancellation refusals propagate as `Err`;
    /// unsupported or unreachable metadata endpoints yield `Ok(UNKNOWN)`.
    fn discover_context_capacity(
        &self,
        _timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<ContextCapacity> {
        scope.check_cancelled()?;
        Ok(self.context_capacity())
    }
    /// Estimated tokens of the authorized Word list block that `outbound.rs`
    /// will append for this provider on a transcript request, or 0 when none.
    fn word_list_tokens(&self, _library: &broscribe_core::Library) -> usize {
        0
    }
    /// Sends `prompt` and returns the reply, already checked against `schema`,
    /// with the model the vendor reported. Errors never contain prompt or
    /// reply text, nor reported model text.
    fn complete_json(&self, prompt: &str, schema: &Value, timeout: Duration) -> Result<Completion>;

    fn complete_scoped(
        &self,
        prompt: &str,
        schema: &Value,
        timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<Completion> {
        scope.check_cancelled()?;
        scope.check_notes(self.word_list())?;
        scope.check_dictation_source()?;
        let reply = self.complete_json(prompt, schema, timeout);
        scope.check_cancelled()?;
        reply
    }
}

/// Opens a transport bound to the profile, destination and model used to build it.
#[allow(clippy::too_many_arguments)]
pub fn open_provider(
    entry: &ProviderEntry,
    config: &Config,
    search: &SearchPaths,
    api_key: Option<String>,
    model: Option<&str>,
    execution: &ExecutionContext,
    data_dir: &Path,
    selection: Selection,
) -> Result<Box<dyn LlmProvider>> {
    let pc = config.provider(&entry.id).ok_or_else(|| {
        broscribe_core::Error::ConsentRequired("provider is not configured".into())
    })?;
    let bind = |requested: Option<&str>| {
        OutboundProvider::capture(data_dir, config, entry, selection, requested)
    };
    check_consent(entry, pc)?;
    entry.require_llm()?;
    Ok(match entry.runtime {
        ProviderRuntime::AgentCli => {
            let provider = AgentCliProvider::new(entry, pc, search, model, execution)?;
            let binding = bind(provider.model())?;
            Box::new(provider.with_outbound(binding))
        }
        ProviderRuntime::OpenaiCompatibleHttp => {
            let provider = OpenAiHttpProvider::new(entry, pc, api_key, model, execution)?;
            let binding = bind(provider.model())?;
            Box::new(provider.with_outbound(binding))
        }
    })
}
