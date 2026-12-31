//! Scripted [`LlmProvider`] for tests: replies are popped in order and
//! checked against the schema like real providers do. Supports optional
//! simulated context windows, capacity discovery, enforced token limits,
//! simulated truncation and dispatched vocabulary endings.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use broscribe_core::{Error, Result};
use serde_json::Value;

use super::budget::{
    ContextCapacity, PromptBudget, context_limit_error, estimate_tokens, schema_overhead_tokens,
    truncated_reply_error,
};
use super::reply::check_reply;
use super::{Completion, LlmProvider};
use crate::outbound::RequestScope;

#[derive(Clone, Copy, Debug)]
struct EnforcedLimit {
    max_tokens: usize,
    report_limit_in_error: bool,
    truncate_on_overflow: bool,
}

#[derive(Debug)]
pub struct FakeLlm {
    id: String,
    model: Option<String>,
    reported_model: Option<String>,
    word_list: bool,
    word_list_ending: Mutex<String>,
    capacity: Mutex<ContextCapacity>,
    discovered_capacity: Option<ContextCapacity>,
    discovery_calls: AtomicUsize,
    enforced_limit: Option<EnforcedLimit>,
    replies: Mutex<VecDeque<Result<Value>>>,
    prompts: Mutex<Vec<String>>,
}

impl FakeLlm {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            model: None,
            reported_model: None,
            word_list: false,
            word_list_ending: Mutex::new(String::new()),
            capacity: Mutex::new(ContextCapacity::UNKNOWN),
            discovered_capacity: None,
            discovery_calls: AtomicUsize::new(0),
            enforced_limit: None,
            replies: Mutex::new(VecDeque::new()),
            prompts: Mutex::new(Vec::new()),
        }
    }

    /// The requested model ([`LlmProvider::model`]).
    pub fn with_model(mut self, model: &str) -> Self {
        self.model = Some(model.to_string());
        self
    }

    /// The model every reply reports ([`Completion::reported_model`]).
    pub fn with_reported_model(mut self, model: &str) -> Self {
        self.reported_model = Some(model.to_string());
        self
    }

    /// The consent named the Word list ([`LlmProvider::word_list`]).
    pub fn with_word_list(mut self) -> Self {
        self.word_list = true;
        self
    }

    /// Simulates `outbound.rs` appending an authorized `<vocabulary>` ending
    /// on dispatch and exposes its token count to the planner.
    pub fn with_word_list_ending(mut self, ending: impl Into<String>) -> Self {
        self.word_list = true;
        *self.word_list_ending.lock().expect("fake lock") = ending.into();
        self
    }

    /// Updates the simulated `<vocabulary>` ending dynamically (e.g. to test
    /// vocabulary growth between planning and dispatch).
    pub fn set_word_list_ending(&self, ending: impl Into<String>) {
        *self.word_list_ending.lock().expect("fake lock") = ending.into();
    }

    /// Advertises an already-known active session context window.
    pub fn with_context_window(self, tokens: usize) -> Self {
        self.with_context_capacity(ContextCapacity::from_session(tokens))
    }

    /// Advertises an explicit [`ContextCapacity`] immediately.
    pub fn with_context_capacity(self, capacity: ContextCapacity) -> Self {
        *self.capacity.lock().expect("fake lock") = capacity;
        self
    }

    /// Keeps initial [`LlmProvider::context_capacity`] as `UNKNOWN` until
    /// [`LlmProvider::discover_context_capacity`] is called, then reveals
    /// `capacity`.
    pub fn with_discovered_capacity(mut self, capacity: ContextCapacity) -> Self {
        self.discovered_capacity = Some(capacity);
        self
    }

    /// Enforces a hard context limit on every received request (including any
    /// simulated word-list ending, schema/framing, and minimum reply reserve).
    /// When `report_limit_in_error` is true, the rejection reports `max_tokens`
    /// like llama.cpp's `n_ctx`; otherwise it reports an unspecified limit.
    pub fn with_enforced_limit(mut self, max_tokens: usize, report_limit_in_error: bool) -> Self {
        self.enforced_limit = Some(EnforcedLimit {
            max_tokens,
            report_limit_in_error,
            truncate_on_overflow: false,
        });
        self
    }

    /// Like [`Self::with_enforced_limit`], but simulates a server that returns
    /// a truncated partial reply (`finish_reason: "length"`) when exceeded.
    pub fn with_truncating_limit(mut self, max_tokens: usize) -> Self {
        self.enforced_limit = Some(EnforcedLimit {
            max_tokens,
            report_limit_in_error: false,
            truncate_on_overflow: true,
        });
        self
    }

    pub fn push_reply(&self, reply: Value) {
        self.replies.lock().expect("fake lock").push_back(Ok(reply));
    }

    pub fn push_error(&self, error: Error) {
        self.replies
            .lock()
            .expect("fake lock")
            .push_back(Err(error));
    }

    /// Number of `complete_json` calls so far.
    pub fn calls(&self) -> usize {
        self.prompts.lock().expect("fake lock").len()
    }

    /// Number of `discover_context_capacity` calls so far.
    pub fn discovery_calls(&self) -> usize {
        self.discovery_calls.load(Ordering::SeqCst)
    }

    pub fn prompts(&self) -> Vec<String> {
        self.prompts.lock().expect("fake lock").clone()
    }
}

impl LlmProvider for FakeLlm {
    fn id(&self) -> &str {
        &self.id
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn word_list(&self) -> bool {
        self.word_list
    }

    fn context_capacity(&self) -> ContextCapacity {
        *self.capacity.lock().expect("fake lock")
    }

    fn discover_context_capacity(
        &self,
        _timeout: Duration,
        scope: &RequestScope<'_>,
    ) -> Result<ContextCapacity> {
        scope.check_cancelled()?;
        self.discovery_calls.fetch_add(1, Ordering::SeqCst);
        let mut cap = self.capacity.lock().expect("fake lock");
        if let Some(discovered) = self.discovered_capacity {
            cap.merge(discovered);
        }
        Ok(*cap)
    }

    fn word_list_tokens(&self, _library: &broscribe_core::Library) -> usize {
        if !self.word_list {
            return 0;
        }
        let ending = self.word_list_ending.lock().expect("fake lock");
        estimate_tokens(&ending)
    }

    fn complete_json(
        &self,
        prompt: &str,
        schema: &Value,
        _timeout: Duration,
    ) -> Result<Completion> {
        let ending = if self.word_list {
            self.word_list_ending.lock().expect("fake lock").clone()
        } else {
            String::new()
        };
        let full_prompt = if ending.is_empty() {
            prompt.to_string()
        } else {
            format!("{prompt}{ending}")
        };
        self.prompts.lock().expect("fake lock").push(full_prompt);
        if let Some(limit) = self.enforced_limit {
            let schema_tokens = schema_overhead_tokens(schema);
            let max_out = self.context_capacity().max_output_tokens;
            if !PromptBudget::fits_dispatched_request(
                limit.max_tokens,
                max_out,
                prompt,
                &ending,
                schema_tokens,
            ) {
                if limit.truncate_on_overflow {
                    return Err(truncated_reply_error(&self.id));
                }
                if limit.report_limit_in_error {
                    self.capacity
                        .lock()
                        .expect("fake lock")
                        .tighten(limit.max_tokens);
                    return Err(context_limit_error(&self.id, Some(limit.max_tokens)));
                }
                return Err(context_limit_error(&self.id, None));
            }
        }
        let next = self.replies.lock().expect("fake lock").pop_front();
        let mut reply = next
            .unwrap_or_else(|| Err(Error::Inference(format!("{}: no scripted reply", self.id))))?;
        check_reply(&mut reply, schema).map_err(|e| Error::Schema(format!("{}: {e}", self.id)))?;
        Ok(Completion {
            value: reply,
            reported_model: self.reported_model.clone(),
        })
    }
}
