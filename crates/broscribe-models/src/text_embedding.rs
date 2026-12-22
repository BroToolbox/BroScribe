//! Text embeddings (`text_embedding` role, plan M2 §3, §9.1–§9.2).
//!
//! - [`RtenTextEmbedder`]: local transformer text embeddings via pure-Rust
//!   `rten` (memory-mapped weights and external `.onnx_data` files) and
//!   `tokenizers`, loaded only from the pinned files of an installed registry
//!   model (never from any hub) and only on first use.
//! - [`HttpEmbedder`]: an `openai-compatible-http` provider's `/v1/embeddings`;
//!   refused unless the provider is enabled with recorded consent.
//! - [`FakeTextEmbedder`]: deterministic, counting fake for tests.
//!
//! Vectors are keyed in the vector cache by [`TextEmbedder::model_key`].
//! Texts are never logged.

use std::path::PathBuf;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use broscribe_core::config::{ProviderConfig, validate_model_name};
use broscribe_core::{Error, Result};
use rten::{Model as RtenModel, NodeId as RtenNodeId, ValueView as RtenValueView};
use serde::Deserialize;
use serde_json::json;
use tokenizers::{
    PaddingDirection, PaddingParams, PaddingStrategy, PostProcessor as _, Tokenizer,
    TruncationParams, TruncationStrategy,
};

use crate::execution::ExecutionContext;
use crate::llm::http::{endpoint_url, normalized_origin};
use crate::llm::registry::{ProviderEntry, ProviderPurpose, ProviderRuntime};
use crate::outbound::{OutboundProvider, RequestScope, dispatch, provider_dispatch};
use crate::registry::{ModelEntry, Role};
use crate::store::{Health, ModelStore};

/// Registry runtime of local `rten` ONNX text-embedding models.
pub const RTEN_RUNTIME: &str = "rten";
/// Token limit per text when the registry entry sets no `max_length`.
const DEFAULT_MAX_LENGTH: usize = 512;
const MAX_TOKEN_LIMIT: usize = 8192;
/// Micro-batch size when the registry entry sets no `batch_size`.
const DEFAULT_LOCAL_BATCH: usize = 16;
const MAX_LOCAL_BATCH: usize = 256;
/// Texts per HTTP request batch.
const BATCH: usize = 64;
/// Endpoint appended to an HTTP provider's base URL (which includes `/v1`).
pub const EMBEDDINGS_ENDPOINT: &str = "embeddings";
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum compressed and decompressed bytes accepted from an embedding reply.
const MAX_EMBEDDING_REPLY_BYTES: u64 = 64 << 20;

fn single_vector(vectors: Vec<Vec<f32>>) -> Result<Vec<f32>> {
    vectors
        .into_iter()
        .next()
        .ok_or_else(|| Error::Inference("the text model returned no vector".into()))
}

/// A text-embedding model.
pub trait TextEmbedder: Send + Sync {
    /// Vector-cache key: the registry model ID, or `<provider>:<model>` for a
    /// remote provider. Vectors are only compared within one key.
    fn model_key(&self) -> &str;

    /// One L2-normalised vector per text, in order (for documents/passages).
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;

    /// Embeds texts from the given request and source revision.
    fn embed_scoped(&self, texts: &[String], scope: &RequestScope<'_>) -> Result<Vec<Vec<f32>>> {
        dispatch(None, None, scope, || self.embed(texts))
    }

    /// One L2-normalised vector for a search query (asymmetric models such as
    /// E5 apply their query prefix here).
    fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        single_vector(self.embed(&[query.to_owned()])?)
    }

    /// Embeds a search query under `scope`. Defaults to `embed_scoped` so
    /// remote HTTP embedders keep full outbound consent enforcement.
    fn embed_query_scoped(&self, query: &str, scope: &RequestScope<'_>) -> Result<Vec<f32>> {
        single_vector(self.embed_scoped(&[query.to_owned()], scope)?)
    }
}

/// Decodes a little-endian IEEE 754 `f32` embedding vector from standard base64.
/// Returns `None` on invalid base64, empty output, or a non-multiple-of-4 byte length.
fn decode_base64_embedding(encoded: &str) -> Option<Vec<f32>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if chunks.is_empty() || !remainder.is_empty() {
        return None;
    }
    Some(chunks.iter().copied().map(f32::from_le_bytes).collect())
}

/// Checks a model's output: one non-empty, finite vector per text, all of
/// one dimension; normalises them.
fn finish(key: &str, n: usize, mut vectors: Vec<Vec<f32>>) -> Result<Vec<Vec<f32>>> {
    if vectors.len() != n {
        return Err(Error::Inference(format!(
            "text model {key} returned {} vectors for {n} texts",
            vectors.len()
        )));
    }
    let dim = vectors.first().map_or(0, Vec::len);
    for v in &mut vectors {
        if v.is_empty() || v.len() != dim || v.iter().any(|x| !x.is_finite()) {
            return Err(Error::Inference(format!(
                "text model {key} returned an empty, mixed-size or non-finite vector"
            )));
        }
        let norm_sq: f64 = v.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        if !norm_sq.is_finite() || norm_sq <= 0.0 {
            return Err(Error::Inference(format!(
                "text model {key} returned a zero-norm or non-finite vector"
            )));
        }
        let norm = norm_sq.sqrt();
        for x in v.iter_mut() {
            *x = (f64::from(*x) / norm) as f32;
        }
    }
    Ok(vectors)
}

/// `cell`'s value, created by `load` at most once at a time: concurrent first
/// callers wait for one load instead of each running it. A failed load
/// leaves the cell empty, so a later call tries again.
fn load_once<'a, T>(
    cell: &'a OnceLock<T>,
    gate: &Mutex<()>,
    load: impl FnOnce() -> Result<T>,
) -> Result<&'a T> {
    if let Some(v) = cell.get() {
        return Ok(v);
    }
    let _loading = gate.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(v) = cell.get() {
        return Ok(v);
    }
    let v = load()?;
    Ok(cell.get_or_init(|| v))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pooling {
    Mean,
    Cls,
}

struct LoadedRten {
    model: RtenModel,
    tokenizer: Tokenizer,
    input_ids: RtenNodeId,
    attention_mask: RtenNodeId,
    token_type_ids: Option<RtenNodeId>,
    output: RtenNodeId,
}

/// Local transformer text embeddings via `rten` and Hugging Face `tokenizers`.
///
/// Expects an ONNX export exposing `input_ids` and `attention_mask` (plus
/// optional `token_type_ids`) graph inputs and a rank-3
/// `[batch, seq_len, hidden]` hidden-state tensor on `"last_hidden_state"` (or
/// as the first graph output).
pub struct RtenTextEmbedder {
    id: String,
    dir: PathBuf,
    model_file: String,
    pooling: Pooling,
    max_length: usize,
    batch_size: usize,
    query_prefix: String,
    passage_prefix: String,
    loaded: OnceLock<LoadedRten>,
    /// Serializes the first load (see [`load_once`]).
    loading: Mutex<()>,
}

fn positive_usize_param(
    entry: &ModelEntry,
    key: &str,
    default: usize,
    max: usize,
) -> Result<usize> {
    match entry.param_i64(key)? {
        None => Ok(default),
        Some(n) => usize::try_from(n)
            .ok()
            .filter(|v| (1..=max).contains(v))
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "model {}: parameter `{key}` must be in 1..={max}",
                    entry.id
                ))
            }),
    }
}

impl RtenTextEmbedder {
    /// Checks that `entry` is an installed `rten` text-embedding model with
    /// valid pooling parameters and pinned model/tokenizer files; files are
    /// mapped lazily on the first embed call.
    pub fn new(entry: &ModelEntry, store: &ModelStore) -> Result<Self> {
        if entry.runtime != RTEN_RUNTIME || !entry.has_role(Role::TextEmbedding) {
            return Err(Error::InvalidInput(format!(
                "model {} is not a {RTEN_RUNTIME} text-embedding model",
                entry.id
            )));
        }
        let model_file = entry.param_str("model")?.unwrap_or("model.onnx");
        if model_file.is_empty()
            || !entry
                .files
                .iter()
                .any(|f| !f.archive && f.file_name() == model_file)
        {
            return Err(Error::InvalidInput(format!(
                "model {} does not list {model_file}",
                entry.id
            )));
        }
        if !entry
            .files
            .iter()
            .any(|f| !f.archive && f.file_name() == "tokenizer.json")
        {
            return Err(Error::InvalidInput(format!(
                "model {} does not list tokenizer.json",
                entry.id
            )));
        }
        let pooling = match entry.param_str("pooling")? {
            Some("mean") => Pooling::Mean,
            Some("cls") => Pooling::Cls,
            Some(other) => {
                return Err(Error::InvalidInput(format!(
                    "model {}: unsupported pooling mode `{other}` (expected \"mean\" or \"cls\")",
                    entry.id
                )));
            }
            None => {
                return Err(Error::InvalidInput(format!(
                    "model {}: parameter `pooling` must be \"mean\" or \"cls\"",
                    entry.id
                )));
            }
        };
        let max_length =
            positive_usize_param(entry, "max_length", DEFAULT_MAX_LENGTH, MAX_TOKEN_LIMIT)?;
        let batch_size =
            positive_usize_param(entry, "batch_size", DEFAULT_LOCAL_BATCH, MAX_LOCAL_BATCH)?;
        let query_prefix = entry
            .param_str("query_prefix")?
            .unwrap_or_default()
            .to_owned();
        let passage_prefix = entry
            .param_str("passage_prefix")?
            .unwrap_or_default()
            .to_owned();

        match store.doctor(entry, false)? {
            Health::Installed => {}
            Health::Missing => {
                return Err(Error::ModelMissing(format!(
                    "{id} is not installed (run `broscribe models pull {id}`)",
                    id = entry.id
                )));
            }
            Health::Corrupt { reason } => {
                return Err(Error::ModelMissing(format!(
                    "{id} needs reinstalling ({reason}); run `broscribe models pull {id}`",
                    id = entry.id
                )));
            }
        }
        Ok(Self {
            id: entry.id.clone(),
            dir: store.content_dir(entry)?,
            model_file: model_file.to_owned(),
            pooling,
            max_length,
            batch_size,
            query_prefix,
            passage_prefix,
            loaded: OnceLock::new(),
            loading: Mutex::new(()),
        })
    }

    /// Loads the ONNX model and tokenizer once from verified local files.
    fn loaded(&self) -> Result<&LoadedRten> {
        load_once(&self.loaded, &self.loading, || {
            let model_path = self.dir.join(&self.model_file);
            // SAFETY: `model_path` and any external `.onnx_data` weights live inside
            // `store.content_dir(entry)`, whose directory, marker, inventory and expected
            // file sizes were checked by `store.doctor(entry, false)` in `new()`.
            // Completed model directories are published atomically via `pull.rs` staging
            // renames and are never mutated in place while mapped.
            let model = unsafe { RtenModel::load_mmap(&model_path) }
                .map_err(|e| Error::Inference(format!("loading {}: {e}", self.id)))?;
            let model_inputs = model.input_ids();
            let find_input =
                |name: &str| model.find_node(name).filter(|id| model_inputs.contains(id));
            let input_ids = find_input("input_ids").ok_or_else(|| {
                Error::Inference(format!("model {} has no `input_ids` input node", self.id))
            })?;
            let attention_mask = find_input("attention_mask").ok_or_else(|| {
                Error::Inference(format!(
                    "model {} has no `attention_mask` input node",
                    self.id
                ))
            })?;
            let token_type_ids = find_input("token_type_ids");
            let model_outputs = model.output_ids();
            let output = model
                .find_node("last_hidden_state")
                .filter(|id| model_outputs.contains(id))
                .or_else(|| model_outputs.first().copied())
                .ok_or_else(|| Error::Inference(format!("model {} has no output node", self.id)))?;

            let tokenizer_path = self.dir.join("tokenizer.json");
            let mut tokenizer = Tokenizer::from_file(&tokenizer_path).map_err(|e| {
                Error::Inference(format!(
                    "loading {} tokenizer ({}): {e}",
                    self.id,
                    tokenizer_path.display()
                ))
            })?;
            configure_tokenizer(&self.id, &mut tokenizer, self.max_length)?;

            Ok(LoadedRten {
                model,
                tokenizer,
                input_ids,
                attention_mask,
                token_type_ids,
                output,
            })
        })
    }

    fn embed_with_prefix(
        &self,
        texts: &[String],
        prefix: &str,
        scope: Option<&RequestScope<'_>>,
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let loaded = self.loaded()?;
        // Bucket by length when spanning multiple batches so one long passage
        // does not pad an entire batch of short utterances to max sequence length.
        let mut order: Vec<usize> = (0..texts.len()).collect();
        if texts.len() > self.batch_size {
            order.sort_by_key(|&i| texts[i].len());
        }
        let mut vectors: Vec<Vec<f32>> = vec![Vec::new(); texts.len()];
        let mut prefixed: Vec<String> = Vec::new();

        for chunk in order.chunks(self.batch_size) {
            if let Some(scope) = scope {
                scope.check_cancelled()?;
            }
            let batch_refs: Vec<&str> = if prefix.is_empty() {
                chunk.iter().map(|&i| texts[i].as_str()).collect()
            } else {
                prefixed.clear();
                prefixed.extend(chunk.iter().map(|&i| format!("{prefix}{}", texts[i])));
                prefixed.iter().map(String::as_str).collect()
            };
            let encodings = loaded
                .tokenizer
                .encode_batch(batch_refs, true)
                .map_err(|e| Error::Inference(format!("tokenizing for {}: {e}", self.id)))?;
            let batch_len = encodings.len();
            let seq_len = encodings.first().map_or(0, |enc| enc.get_ids().len());
            if batch_len != chunk.len() || seq_len == 0 {
                return Err(Error::Inference(format!(
                    "tokenizer for {} produced unexpected batch {batch_len} x {seq_len}",
                    self.id
                )));
            }

            let mut input_ids = Vec::with_capacity(batch_len * seq_len);
            let mut attention_mask = Vec::with_capacity(batch_len * seq_len);
            for enc in &encodings {
                if enc.get_ids().len() != seq_len || enc.get_attention_mask().len() != seq_len {
                    return Err(Error::Inference(format!(
                        "tokenizer for {} produced uneven sequence lengths",
                        self.id
                    )));
                }
                for &id in enc.get_ids() {
                    input_ids.push(i32::try_from(id).map_err(|_| {
                        Error::Inference(format!("token ID {id} overflows i32 for {}", self.id))
                    })?);
                }
                for &mask in enc.get_attention_mask() {
                    attention_mask.push(i32::try_from(mask).map_err(|_| {
                        Error::Inference(format!(
                            "attention mask {mask} overflows i32 for {}",
                            self.id
                        ))
                    })?);
                }
            }

            let view_err =
                |e| Error::Inference(format!("building input tensor for {}: {e}", self.id));
            let token_type_ids = loaded
                .token_type_ids
                .map(|_| vec![0_i32; batch_len * seq_len]);
            let mut inputs = vec![
                (
                    loaded.input_ids,
                    RtenValueView::from_shape([batch_len, seq_len], &input_ids)
                        .map_err(view_err)?
                        .into(),
                ),
                (
                    loaded.attention_mask,
                    RtenValueView::from_shape([batch_len, seq_len], &attention_mask)
                        .map_err(view_err)?
                        .into(),
                ),
            ];
            if let (Some(tt_node), Some(tt_buf)) = (loaded.token_type_ids, token_type_ids.as_ref())
            {
                inputs.push((
                    tt_node,
                    RtenValueView::from_shape([batch_len, seq_len], tt_buf)
                        .map_err(view_err)?
                        .into(),
                ));
            }

            let [output] = loaded
                .model
                .run_n(inputs, [loaded.output], None)
                .map_err(|e| Error::Inference(format!("running {}: {e}", self.id)))?;
            let ([out_b, out_l, hidden], data) = output
                .into_shape_vec::<f32, 3>()
                .map_err(|e| Error::Inference(format!("reading {} output: {e}", self.id)))?;
            if out_b != batch_len || out_l != seq_len || hidden == 0 {
                return Err(Error::Inference(format!(
                    "model {} returned shape [{out_b}, {out_l}, {hidden}] for [{batch_len}, {seq_len}]",
                    self.id
                )));
            }

            let pooled = pool_hidden_states(
                &self.id,
                self.pooling,
                &data,
                &attention_mask,
                batch_len,
                seq_len,
                hidden,
            )?;
            if pooled.len() != chunk.len() {
                return Err(Error::Inference(format!(
                    "model {} returned {} vectors for {} inputs",
                    self.id,
                    pooled.len(),
                    chunk.len()
                )));
            }
            for (&orig_idx, vec) in chunk.iter().zip(pooled) {
                vectors[orig_idx] = vec;
            }
        }
        finish(&self.id, texts.len(), vectors)
    }
}

fn configure_tokenizer(id: &str, tokenizer: &mut Tokenizer, max_length: usize) -> Result<()> {
    let added_tokens = tokenizer
        .get_post_processor()
        .map_or(0, |processor| processor.added_tokens(false));
    if max_length <= added_tokens {
        return Err(Error::InvalidInput(format!(
            "model {id}: parameter `max_length` ({max_length}) must exceed the tokenizer's {added_tokens} special tokens"
        )));
    }
    let (pad_id, pad_token) = if let Some(pad) = tokenizer.get_padding() {
        (pad.pad_id, pad.pad_token.clone())
    } else if let Some(id) = tokenizer.token_to_id("<pad>") {
        (id, "<pad>".to_owned())
    } else if let Some(id) = tokenizer.token_to_id("[PAD]") {
        (id, "[PAD]".to_owned())
    } else {
        (0, "[PAD]".to_owned())
    };
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length,
            strategy: TruncationStrategy::LongestFirst,
            ..Default::default()
        }))
        .map_err(|e| Error::Inference(format!("configuring {id} truncation: {e}")))?;
    tokenizer.with_padding(Some(PaddingParams {
        strategy: PaddingStrategy::BatchLongest,
        direction: PaddingDirection::Right,
        pad_to_multiple_of: None,
        pad_id,
        pad_type_id: 0,
        pad_token,
    }));
    Ok(())
}

fn pool_hidden_states(
    id: &str,
    pooling: Pooling,
    data: &[f32],
    attention_mask: &[i32],
    batch_len: usize,
    seq_len: usize,
    hidden: usize,
) -> Result<Vec<Vec<f32>>> {
    let expected_data = batch_len
        .checked_mul(seq_len)
        .and_then(|n| n.checked_mul(hidden))
        .ok_or_else(|| Error::Inference(format!("model {id} output shape overflows usize")))?;
    let expected_mask = batch_len
        .checked_mul(seq_len)
        .ok_or_else(|| Error::Inference(format!("model {id} attention mask overflows usize")))?;
    if data.len() != expected_data || attention_mask.len() != expected_mask {
        return Err(Error::Inference(format!(
            "model {id} output size {} does not match [{batch_len}, {seq_len}, {hidden}]",
            data.len()
        )));
    }
    let mut vectors = Vec::with_capacity(batch_len);
    for row in 0..batch_len {
        let mut pooled = vec![0.0_f32; hidden];
        match pooling {
            Pooling::Cls => {
                let base = row * seq_len * hidden;
                pooled.copy_from_slice(&data[base..base + hidden]);
            }
            Pooling::Mean => {
                let mut mask_sum = 0.0_f32;
                for tok in 0..seq_len {
                    let m = attention_mask[row * seq_len + tok] as f32;
                    if m != 0.0 {
                        mask_sum += m;
                        let base = (row * seq_len + tok) * hidden;
                        for (dst, &src) in pooled.iter_mut().zip(&data[base..base + hidden]) {
                            *dst += src * m;
                        }
                    }
                }
                if mask_sum > 0.0 {
                    for v in &mut pooled {
                        *v /= mask_sum;
                    }
                }
            }
        }
        vectors.push(pooled);
    }
    Ok(vectors)
}

impl TextEmbedder for RtenTextEmbedder {
    fn model_key(&self) -> &str {
        &self.id
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_with_prefix(texts, &self.passage_prefix, None)
    }

    fn embed_scoped(&self, texts: &[String], scope: &RequestScope<'_>) -> Result<Vec<Vec<f32>>> {
        dispatch(None, None, scope, || {
            self.embed_with_prefix(texts, &self.passage_prefix, Some(scope))
        })
    }

    fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        single_vector(self.embed_with_prefix(&[query.to_owned()], &self.query_prefix, None)?)
    }

    fn embed_query_scoped(&self, query: &str, scope: &RequestScope<'_>) -> Result<Vec<f32>> {
        single_vector(dispatch(None, None, scope, || {
            self.embed_with_prefix(&[query.to_owned()], &self.query_prefix, Some(scope))
        })?)
    }
}

/// `/v1/embeddings` of an `openai-compatible-http` provider.
pub struct HttpEmbedder {
    provider: String,
    key: String,
    url: String,
    model: String,
    api_key: Option<String>,
    /// The context's shared agent (connections and TLS configuration).
    agent: ureq::Agent,
    outbound: Option<OutboundProvider>,
    /// Set after the server rejects `encoding_format: "base64"` with 400/422,
    /// so later batches and calls go straight to `"float"`.
    base64_unsupported: AtomicBool,
    /// Maximum compressed and decompressed reply size in bytes.
    reply_limit: u64,
    /// The vector size of everything this embedder returned: later replies
    /// of another size are refused, never mixed in.
    dim: OnceLock<usize>,
}

impl std::fmt::Debug for HttpEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpEmbedder")
            .field("provider", &self.provider)
            .field("url", &self.url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl HttpEmbedder {
    /// Opens an HTTP embedding adapter using the same profile snapshot for the
    /// request and its send-time authorization.
    pub fn open(
        entry: &ProviderEntry,
        config: &broscribe_core::config::Config,
        data_dir: &std::path::Path,
        selection: crate::outbound::Selection,
        api_key: Option<String>,
        execution: &ExecutionContext,
    ) -> Result<Self> {
        let pc = config
            .provider(&entry.id)
            .ok_or_else(crate::outbound::missing_scope)?;
        let adapter = Self::new(entry, pc, api_key, execution)?;
        Ok(adapter.with_outbound(OutboundProvider::capture(
            data_dir,
            config,
            entry,
            selection,
            pc.model.as_deref(),
        )?))
    }

    /// Refuses unless the provider is an HTTP provider, enabled with recorded
    /// consent, with `base_url` and a valid `model` configured. `api_key`
    /// comes from the platform `SecretStore` (`llm::http::api_key_secret`).
    /// The vector-cache key names the provider, the model and the server's
    /// normalised origin: vectors from another server are never mixed in. An
    /// `https` server needs the context's OS trust roots
    /// (`trust_store_unavailable` otherwise, before connecting).
    fn new(
        entry: &ProviderEntry,
        config: &ProviderConfig,
        api_key: Option<String>,
        execution: &ExecutionContext,
    ) -> Result<Self> {
        if !config.is_consented() {
            return Err(Error::InvalidInput(format!(
                "provider {} is not enabled; enable it and accept its consent text first",
                entry.id
            )));
        }
        if entry.runtime != ProviderRuntime::OpenaiCompatibleHttp
            || entry.purpose != ProviderPurpose::TextEmbedding
        {
            return Err(Error::InvalidInput(format!(
                "provider {} is not an HTTP text-embedding provider",
                entry.id
            )));
        }
        let base = config
            .base_url
            .as_deref()
            .filter(|b| !b.trim().is_empty())
            .ok_or_else(|| Error::InvalidInput(format!("provider {} needs base_url", entry.id)))?;
        let model = config
            .model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .ok_or_else(|| Error::InvalidInput(format!("provider {} needs model", entry.id)))?;
        validate_model_name(&model)?;
        let origin = normalized_origin(base)?;
        let url = endpoint_url(base, EMBEDDINGS_ENDPOINT)?;
        let agent = execution.http_agent(&url)?.clone();
        Ok(Self {
            provider: entry.id.clone(),
            key: format!("{}:{model}@{origin}", entry.id),
            url,
            model,
            api_key: api_key.filter(|k| !k.is_empty()),
            agent,
            outbound: None,
            base64_unsupported: AtomicBool::new(false),
            reply_limit: MAX_EMBEDDING_REPLY_BYTES,
            dim: OnceLock::new(),
        })
    }

    fn with_outbound(mut self, outbound: OutboundProvider) -> Self {
        self.outbound = Some(outbound);
        self
    }

    /// Sends one `/embeddings` request with `encoding_format`, passing through
    /// the outbound gate and capping both compressed and decompressed reply
    /// bytes. Returns `Ok(Err(status))` for non-2xx HTTP statuses so callers
    /// can handle compatibility fallback.
    fn send_once(
        &self,
        texts: &[String],
        encoding_format: &str,
        timeout: Duration,
        scope: Option<&RequestScope<'_>>,
    ) -> Result<std::result::Result<String, u16>> {
        let body =
            json!({ "model": self.model, "input": texts, "encoding_format": encoding_format });
        let body = serde_json::to_string(&body)
            .map_err(|e| Error::Internal(format!("serialising the request: {e}")))?;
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
        // Errors name the provider only: ureq messages may carry the URL.
        let fail = |what: &str| Error::Inference(format!("{}: {what}", self.provider));
        let mut resp = provider_dispatch(self.outbound.as_ref(), Some(&self.model), scope, || {
            req.send(body).map_err(|_| fail("embedding request failed"))
        })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Ok(Err(status));
        }
        let text = crate::http::read_bounded_utf8(resp.body_mut(), self.reply_limit)
            .map_err(|_| fail("reading the embedding reply failed"))?;
        Ok(Ok(text))
    }

    /// One request's vectors, and the reply's top-level `model` when it is a
    /// valid model name (anything else there is ignored, as before).
    fn post(
        &self,
        texts: &[String],
        scope: Option<&RequestScope<'_>>,
    ) -> Result<(Vec<Vec<f32>>, Option<String>, bool)> {
        #[derive(Deserialize)]
        struct Reply {
            data: Vec<Item>,
            #[serde(default)]
            model: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum EmbeddingPayload {
            Float(Vec<f32>),
            Base64(String),
        }
        #[derive(Deserialize)]
        struct Item {
            #[serde(default)]
            index: Option<usize>,
            embedding: EmbeddingPayload,
        }

        let fail = |what: &str| Error::Inference(format!("{}: {what}", self.provider));
        let started = Instant::now();
        let try_base64 = !self.base64_unsupported.load(Ordering::Relaxed);
        let first_format = if try_base64 { "base64" } else { "float" };
        let mut used_fallback = false;
        let text = match self.send_once(texts, first_format, HTTP_TIMEOUT, scope)? {
            Ok(text) => text,
            // Servers without base64 embeddings reject `encoding_format: "base64"`.
            // Re-run `provider_dispatch` inside `send_once` before retrying.
            Err(400 | 422) if try_base64 => {
                let left = HTTP_TIMEOUT.saturating_sub(started.elapsed());
                match self.send_once(texts, "float", left, scope)? {
                    Ok(text) => {
                        used_fallback = true;
                        text
                    }
                    Err(status) => {
                        return Err(fail(&format!("embedding request returned HTTP {status}")));
                    }
                }
            }
            Err(status) => return Err(fail(&format!("embedding request returned HTTP {status}"))),
        };
        let reply: Reply =
            serde_json::from_str(&text).map_err(|_| fail("the embedding reply is not valid"))?;
        let model = reply
            .model
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .filter(|m| validate_model_name(m).is_ok())
            .map(str::to_owned);
        let mut items = reply.data;
        // Indexes on every item (a permutation of the inputs) or on none
        // (reply order); a reply mixing both cannot be placed.
        let indexed = items.iter().filter(|i| i.index.is_some()).count();
        if indexed == items.len() {
            items.sort_by_key(|i| i.index);
            if items.iter().enumerate().any(|(n, i)| i.index != Some(n)) {
                return Err(fail("the embedding reply has missing or repeated indexes"));
            }
        } else if indexed > 0 {
            return Err(fail("the embedding reply indexes only some of its vectors"));
        }
        let vectors = items
            .into_iter()
            .map(|i| match i.embedding {
                EmbeddingPayload::Float(v) => Ok(v),
                EmbeddingPayload::Base64(s) => decode_base64_embedding(&s)
                    .ok_or_else(|| fail("the embedding reply has an invalid base64 vector")),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((vectors, model, used_fallback))
    }

    /// [`TextEmbedder::embed`], also returning the model the server says
    /// answered: the replies' top-level `model` when every batch names the
    /// same valid model name, else `None` (the request always names the
    /// configured model; a server may answer with another, as an alias
    /// resolving to a version). The vectors and their checks are
    /// [`TextEmbedder::embed`]'s.
    pub fn embed_reporting_model(
        &self,
        texts: &[String],
    ) -> Result<(Vec<Vec<f32>>, Option<String>)> {
        self.embed_batches(texts, None)
    }

    pub fn embed_reporting_model_scoped(
        &self,
        texts: &[String],
        scope: &RequestScope<'_>,
    ) -> Result<(Vec<Vec<f32>>, Option<String>)> {
        self.embed_batches(texts, Some(scope))
    }

    fn embed_batches(
        &self,
        texts: &[String],
        scope: Option<&RequestScope<'_>>,
    ) -> Result<(Vec<Vec<f32>>, Option<String>)> {
        let mut out = Vec::with_capacity(texts.len());
        // `None` until a batch answers; then the model all batches named.
        let mut reported: Option<Option<String>> = None;
        for batch in texts.chunks(BATCH) {
            let (vectors, model, used_fallback) = self.post(batch, scope)?;
            let vectors = finish(&self.key, batch.len(), vectors)?;
            let dim = vectors.first().map_or(0, Vec::len);
            let expected = *self.dim.get_or_init(|| dim);
            if dim != expected {
                return Err(Error::Inference(format!(
                    "text model {} returned {dim}-dimensional vectors after {expected}-dimensional ones",
                    self.key
                )));
            }
            if used_fallback {
                self.base64_unsupported.store(true, Ordering::Relaxed);
            }
            out.extend(vectors);
            reported = Some(match reported {
                None => model,
                Some(earlier) => earlier.filter(|e| model.as_deref() == Some(e.as_str())),
            });
        }
        Ok((out, reported.flatten()))
    }
}

impl TextEmbedder for HttpEmbedder {
    fn model_key(&self) -> &str {
        &self.key
    }

    /// Every batch is checked before anything is returned: one failed or
    /// mismatched batch fails the whole call, so no caller stores part of
    /// a reply or vectors of two sizes under one key.
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_reporting_model(texts)
            .map(|(vectors, _)| vectors)
    }

    fn embed_scoped(&self, texts: &[String], scope: &RequestScope<'_>) -> Result<Vec<Vec<f32>>> {
        self.embed_reporting_model_scoped(texts, scope)
            .map(|(vectors, _)| vectors)
    }
}

/// Deterministic bag-of-words embedder for tests: each lowercase
/// alphanumeric word adds 1 to a hashed dimension, so texts sharing words
/// are similar. Counts its calls and embedded texts.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct FakeTextEmbedder {
    key: String,
    dim: usize,
    calls: AtomicUsize,
    texts: AtomicUsize,
}

#[cfg(any(test, feature = "test-support"))]
impl FakeTextEmbedder {
    pub fn new(key: &str, dim: usize) -> Self {
        Self {
            key: key.into(),
            dim: dim.max(1),
            calls: AtomicUsize::new(0),
            texts: AtomicUsize::new(0),
        }
    }

    /// Number of [`TextEmbedder::embed`] calls.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Number of texts embedded over all calls.
    pub fn texts(&self) -> usize {
        self.texts.load(Ordering::SeqCst)
    }

    /// The (unnormalised) vector of one text.
    pub fn vector(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0.0; self.dim];
        for word in text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            // FNV-1a: stable across runs and platforms.
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in word.to_lowercase().bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            v[(h % self.dim as u64) as usize] += 1.0;
        }
        if v.iter().all(|x| *x == 0.0) {
            v[0] = 1.0;
        }
        v
    }
}

#[cfg(any(test, feature = "test-support"))]
impl TextEmbedder for FakeTextEmbedder {
    fn model_key(&self) -> &str {
        &self.key
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.texts.fetch_add(texts.len(), Ordering::SeqCst);
        finish(
            &self.key,
            texts.len(),
            texts.iter().map(|t| self.vector(t)).collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Registry;

    fn dot(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    #[test]
    fn fake_is_deterministic_normalised_and_counts() {
        let f = FakeTextEmbedder::new("fake", 64);
        let texts = vec![
            "Budget approved".to_owned(),
            "the budget".to_owned(),
            "zebra crossing".to_owned(),
        ];
        let v = f.embed(&texts).unwrap();
        assert_eq!((f.calls(), f.texts()), (1, 3));
        for x in &v {
            assert!((dot(x, x) - 1.0).abs() < 1e-5);
        }
        assert!(dot(&v[0], &v[1]) > dot(&v[0], &v[2]));
        assert_eq!(f.embed(&texts).unwrap(), v);
    }

    #[test]
    fn registry_lists_the_pinned_rten_text_embeddings() {
        let r = Registry::builtin().unwrap();

        let e5 = r.get("multilingual-e5-small").unwrap();
        assert_eq!(e5.runtime, RTEN_RUNTIME);
        assert_eq!(e5.roles, [Role::TextEmbedding]);
        assert_eq!(e5.license, "MIT");
        assert!(e5.license_verified);
        assert_eq!(e5.param_str("pooling").unwrap(), Some("mean"));
        assert_eq!(e5.param_str("query_prefix").unwrap(), Some("query: "));
        assert_eq!(e5.param_str("passage_prefix").unwrap(), Some("passage: "));
        let names: Vec<&str> = e5.files.iter().map(|f| f.file_name()).collect();
        assert_eq!(names, ["model_quantized.onnx", "tokenizer.json"]);
        assert!(e5.files.iter().all(|f| !f.archive));

        let bge = r.get("bge-m3").unwrap();
        assert_eq!(bge.runtime, RTEN_RUNTIME);
        assert_eq!(bge.roles, [Role::TextEmbedding]);
        assert_eq!(bge.license, "MIT");
        assert!(bge.license_verified);
        assert_eq!(bge.param_str("pooling").unwrap(), Some("cls"));
        let bge_names: Vec<&str> = bge.files.iter().map(|f| f.file_name()).collect();
        assert_eq!(
            bge_names,
            ["model.onnx", "model.onnx_data", "tokenizer.json"]
        );
        assert!(bge.files.iter().all(|f| !f.archive));
    }

    #[test]
    fn rten_validates_entry_params_and_refuses_missing_install() {
        let dir = tempfile::tempdir().unwrap();
        let store = ModelStore::new(dir.path());
        let r = Registry::builtin().unwrap();
        let e5 = r.get("multilingual-e5-small").unwrap();
        let err = RtenTextEmbedder::new(e5, &store).err().unwrap();
        assert_eq!(err.code(), "model_missing");

        let vad = r.get("silero-vad").unwrap();
        assert_eq!(
            RtenTextEmbedder::new(vad, &store).err().unwrap().code(),
            "invalid_input"
        );

        let mut bad_model_file = e5.clone();
        bad_model_file
            .params
            .insert("model".into(), toml::Value::String("missing.onnx".into()));
        assert_eq!(
            RtenTextEmbedder::new(&bad_model_file, &store)
                .err()
                .unwrap()
                .code(),
            "invalid_input"
        );

        let mut no_tok = e5.clone();
        no_tok.files.pop();
        assert_eq!(
            RtenTextEmbedder::new(&no_tok, &store).err().unwrap().code(),
            "invalid_input"
        );

        let mut bad_pooling = e5.clone();
        bad_pooling
            .params
            .insert("pooling".into(), toml::Value::String("max".into()));
        assert_eq!(
            RtenTextEmbedder::new(&bad_pooling, &store)
                .err()
                .unwrap()
                .code(),
            "invalid_input"
        );

        let mut missing_pooling = e5.clone();
        missing_pooling.params.remove("pooling");
        assert_eq!(
            RtenTextEmbedder::new(&missing_pooling, &store)
                .err()
                .unwrap()
                .code(),
            "invalid_input"
        );

        for (key, bad_val) in [("max_length", 0), ("batch_size", 0), ("batch_size", 1024)] {
            let mut bad = e5.clone();
            bad.params.insert(key.into(), toml::Value::Integer(bad_val));
            assert_eq!(
                RtenTextEmbedder::new(&bad, &store).err().unwrap().code(),
                "invalid_input",
                "key={key} val={bad_val}"
            );
        }

        for idx in [0, 1] {
            let mut archived = e5.clone();
            archived.files[idx].archive = true;
            assert_eq!(
                RtenTextEmbedder::new(&archived, &store)
                    .err()
                    .unwrap()
                    .code(),
                "invalid_input",
                "archive file index {idx}"
            );
        }
    }

    #[test]
    fn configure_tokenizer_rejects_max_length_within_special_tokens() {
        let bytes = serde_json::to_vec(&json!({
            "version": "1.0",
            "model": {
                "type": "WordLevel",
                "vocab": {
                    "<s>": 0,
                    "<pad>": 1,
                    "</s>": 2,
                    "<unk>": 3,
                    "alpha": 4,
                    "beta": 5,
                    "gamma": 6
                },
                "unk_token": "<unk>"
            }
        }))
        .unwrap();
        let build_tokenizer = || {
            let mut tok = Tokenizer::from_bytes(&bytes).unwrap();
            let template = tokenizers::processors::template::TemplateProcessing::builder()
                .try_single("<s> $0 </s>")
                .unwrap()
                .special_tokens(vec![("<s>", 0), ("</s>", 2)])
                .build()
                .unwrap();
            tok.with_pre_tokenizer(Some(tokenizers::pre_tokenizers::whitespace::Whitespace));
            tok.with_post_processor(Some(template));
            tok
        };

        for too_small in [1, 2] {
            let mut tok = build_tokenizer();
            let err = configure_tokenizer("tok-test", &mut tok, too_small).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "max_length={too_small}");
            assert!(err.to_string().contains("special tokens"), "{err}");
        }

        let mut tok = build_tokenizer();
        configure_tokenizer("tok-test", &mut tok, 3).unwrap();
        let encs = tok
            .encode_batch(vec!["alpha beta gamma", "alpha"], true)
            .unwrap();
        assert_eq!(encs[0].get_ids(), &[0, 4, 2]);
        assert_eq!(encs[1].get_ids(), &[0, 4, 2]);

        configure_tokenizer("tok-test", &mut tok, 4).unwrap();
        let encs = tok.encode_batch(vec!["alpha beta", "alpha"], true).unwrap();
        assert_eq!(encs[0].get_ids(), &[0, 4, 5, 2]);
        assert_eq!(encs[1].get_ids(), &[0, 4, 2, 1]);
        assert_eq!(encs[1].get_attention_mask(), &[1, 1, 1, 0]);
    }

    #[test]
    fn pool_hidden_states_supports_masked_mean_cls_and_finish_rejects_zero_norm() {
        // Batch of 2, seq_len 3, hidden 2.
        #[rustfmt::skip]
        let data = vec![
            // row 0: [3.0, 0.0], [1.0, 4.0], padded [100.0, 100.0]
            3.0, 0.0, 1.0, 4.0, 100.0, 100.0,
            // row 1: [0.0, 2.0], [0.0, 6.0], [0.0, 0.0]
            0.0, 2.0, 0.0, 6.0, 0.0, 0.0,
        ];
        #[rustfmt::skip]
        let mask = vec![
            1, 1, 0,
            1, 1, 1,
        ];

        let mean = pool_hidden_states("m", Pooling::Mean, &data, &mask, 2, 3, 2).unwrap();
        assert_eq!(mean, vec![vec![2.0, 2.0], vec![0.0, 8.0 / 3.0]]);
        let normed_mean = finish("m", 2, mean).unwrap();
        for v in &normed_mean {
            assert!((dot(v, v) - 1.0).abs() < 1e-6);
        }

        let cls = pool_hidden_states("m", Pooling::Cls, &data, &mask, 2, 3, 2).unwrap();
        assert_eq!(cls, vec![vec![3.0, 0.0], vec![0.0, 2.0]]);

        let zero_mask = vec![0, 0, 0, 1, 1, 1];
        let zero_pooled =
            pool_hidden_states("m", Pooling::Mean, &data, &zero_mask, 2, 3, 2).unwrap();
        assert_eq!(zero_pooled[0], vec![0.0, 0.0]);
        let err = finish("m", 2, zero_pooled).unwrap_err();
        assert_eq!(err.code(), "inference");
        assert!(err.to_string().contains("zero-norm"), "{err}");

        // Large (1e20) and subnormal-squared (1e-25) components must normalise
        // without f32 norm_sq overflow or underflow.
        let extreme = finish("m", 2, vec![vec![1e20_f32, 1e20_f32], vec![1e-25_f32, 0.0]]).unwrap();
        for v in &extreme {
            assert!(v.iter().all(|x| x.is_finite()));
            assert!((dot(v, v) - 1.0).abs() < 1e-6, "{v:?}");
        }

        for bad in [
            vec![vec![0.0, 0.0]],
            vec![vec![f32::NAN, 1.0]],
            vec![vec![f32::INFINITY, 1.0]],
            vec![],
            vec![vec![1.0, 2.0], vec![1.0]],
        ] {
            let expected = if bad.is_empty() { 0 } else { bad.len() };
            let res = if expected == 0 {
                finish("m", 1, bad)
            } else {
                finish("m", expected, bad)
            };
            assert!(res.is_err());
        }
    }

    fn http_entry() -> ProviderEntry {
        crate::llm::registry::ProviderRegistry::builtin()
            .unwrap()
            .get("openai-embeddings")
            .unwrap()
            .clone()
    }

    /// A context whose (synthetic) OS store has one root: HTTPS allowed.
    fn system_ctx() -> ExecutionContext {
        let trust = std::sync::Arc::new(broscribe_platform::fakes::FakeTrustStore::default());
        *trust.policy.lock().unwrap() = Some(broscribe_platform::TlsTrust::Certificates(vec![
            vec![0x30, 0x03, 0x02, 0x01, 0x01],
        ]));
        ExecutionContext::new(
            std::sync::Arc::new(broscribe_platform::fakes::FakeProcessTreeControl::default()),
            trust,
        )
    }

    #[test]
    fn http_embedder_requires_consent_and_config() {
        let entry = http_entry();
        let x = system_ctx();
        let consented: ProviderConfig = serde_json::from_value(json!({
            "enabled": true,
            "consented_at": "2026-11-14T10:00:00Z",
            "model": "text-embedding-3-small",
            "base_url": "https://api.example.com/v1",
        }))
        .unwrap();
        let mut config = ProviderConfig {
            consented_at: None,
            ..consented.clone()
        };
        let err = HttpEmbedder::new(&entry, &config, None, &x).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert!(err.to_string().contains("not enabled"));

        config.consented_at = consented.consented_at;
        config.enabled = false;
        assert!(HttpEmbedder::new(&entry, &config, None, &x).is_err());

        config.enabled = true;
        let e = HttpEmbedder::new(&entry, &config, Some("secret".into()), &x).unwrap();
        assert_eq!(
            e.model_key(),
            "openai-embeddings:text-embedding-3-small@https://api.example.com"
        );
        assert_eq!(e.url, "https://api.example.com/v1/embeddings");
        assert!(!format!("{e:?}").contains("secret"));
        let chat = crate::llm::registry::ProviderRegistry::builtin()
            .unwrap()
            .get("openai-http")
            .unwrap()
            .clone();
        assert!(HttpEmbedder::new(&chat, &config, None, &x).is_err());

        // Without OS roots, HTTPS is refused before connecting; a local
        // server still works.
        let (_, unavailable) = crate::execution::test_context();
        let err = HttpEmbedder::new(&entry, &config, None, &unavailable).unwrap_err();
        assert_eq!(err.code(), crate::TRUST_STORE_UNAVAILABLE, "{err}");
        config.base_url = Some("http://localhost:11434/v1".into());
        assert!(HttpEmbedder::new(&entry, &config, None, &unavailable).is_ok());

        config.base_url = Some("http://remote.example.com/v1".into());
        assert!(HttpEmbedder::new(&entry, &config, None, &x).is_err());
        config.base_url = None;
        assert!(HttpEmbedder::new(&entry, &config, None, &x).is_err());
    }

    fn install_real_rten_model<'a>(
        registry: &'a Registry,
        id: &str,
        data: &std::path::Path,
        mirror_subdir: &str,
    ) -> (&'a ModelEntry, ModelStore) {
        let entry = registry.require(id).unwrap();
        let mirror = std::env::var_os("BROSCRIBE_RTEN_MIRROR")
            .map(|root| PathBuf::from(root).join(mirror_subdir))
            .filter(|dir| dir.is_dir());
        let opts = crate::PullOptions {
            mirror,
            ..Default::default()
        };
        let execution = ExecutionContext::new(
            broscribe_platform_native::NativePlatform::process_tree_control(),
            broscribe_platform_native::NativePlatform::trust_store(),
        );
        crate::pull(entry, data, &opts, &mut |_, _| {}, &execution).unwrap();
        let store = ModelStore::new(data);
        assert_eq!(store.doctor(entry, true).unwrap(), Health::Installed);
        (entry, store)
    }

    fn assert_real_rten_multilingual_retrieval(id: &str, mirror_subdir: &str, expected_dim: usize) {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::builtin().unwrap();
        let (entry, store) = install_real_rten_model(&registry, id, dir.path(), mirror_subdir);
        let embedder = RtenTextEmbedder::new(entry, &store).unwrap();

        let passages = vec![
            "We captured CoreAudio loopback audio at 48 kHz mono without mixing tracks.".to_owned(),
            "O orçamento do escritório em Belo Horizonte foi aprovado hoje.".to_owned(),
            "Pour le client à Paris, la mise en production aura lieu en novembre.".to_owned(),
        ];
        let p_vecs = embedder.embed(&passages).unwrap();
        assert_eq!(p_vecs.len(), 3);
        assert!(p_vecs.iter().all(|v| v.len() == expected_dim));
        for v in &p_vecs {
            assert!((dot(v, v) - 1.0).abs() < 1e-4);
        }

        let q_pt = embedder
            .embed_query("Qual foi o orçamento aprovado em Belo Horizonte?")
            .unwrap();
        assert_eq!(q_pt.len(), expected_dim);
        assert!(dot(&q_pt, &p_vecs[1]) > dot(&q_pt, &p_vecs[0]));
        assert!(dot(&q_pt, &p_vecs[1]) > dot(&q_pt, &p_vecs[2]));

        let q_fr = embedder
            .embed_query("When is the production launch for Paris?")
            .unwrap();
        assert_eq!(q_fr.len(), expected_dim);
        assert!(dot(&q_fr, &p_vecs[2]) > dot(&q_fr, &p_vecs[0]));
        assert!(dot(&q_fr, &p_vecs[2]) > dot(&q_fr, &p_vecs[1]));
    }

    #[test]
    #[ignore = "needs downloaded or mirrored multilingual-e5-small files (BROSCRIBE_RTEN_MIRROR)"]
    fn real_multilingual_e5_small_embeds_and_retrieves() {
        assert_real_rten_multilingual_retrieval("multilingual-e5-small", "e5", 384);
    }

    #[test]
    #[ignore = "needs downloaded or mirrored bge-m3 files (BROSCRIBE_RTEN_MIRROR)"]
    fn real_bge_m3_mmap_embeds_and_retrieves() {
        assert_real_rten_multilingual_retrieval("bge-m3", "bge-m3-baai", 1024);
    }

    fn embeddings_config(base: &str, model: &str) -> ProviderConfig {
        serde_json::from_value(json!({
            "enabled": true,
            "consented_at": "2026-11-14T10:00:00Z",
            "model": model,
            "base_url": base,
        }))
        .unwrap()
    }

    #[test]
    fn http_cache_key_names_the_server_origin() {
        let entry = http_entry();
        let x = system_ctx();
        let key = |base: &str| {
            HttpEmbedder::new(&entry, &embeddings_config(base, "m-1"), None, &x)
                .unwrap()
                .model_key()
                .to_owned()
        };
        assert_eq!(
            key("https://API.example.com:443/v1"),
            key("https://api.example.com/v2/")
        );
        assert_ne!(
            key("https://api.example.com/v1"),
            key("https://other.example.com/v1")
        );
        assert_ne!(
            key("http://localhost:11434/v1"),
            key("http://localhost:8080/v1")
        );
        for bad in ["-m", "two words", "a\nb"] {
            let err = HttpEmbedder::new(
                &entry,
                &embeddings_config("https://api.example.com/v1", bad),
                None,
                &x,
            )
            .unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{bad:?}");
        }
    }

    /// A loopback server answering one request per reply, in order.
    fn serve_replies(replies: Vec<String>) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for body in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut request = vec![0u8; len];
                reader.read_exact(&mut request).unwrap();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        format!("http://127.0.0.1:{port}/v1")
    }

    fn vectors_reply(n: usize, dim: usize, indexed: impl Fn(usize) -> bool) -> String {
        let data: Vec<serde_json::Value> = (0..n)
            .map(|i| {
                let embedding: Vec<f32> = (0..dim).map(|d| (i + d + 1) as f32).collect();
                if indexed(i) {
                    json!({"index": i, "embedding": embedding})
                } else {
                    json!({"embedding": embedding})
                }
            })
            .collect();
        json!({ "data": data }).to_string()
    }

    fn texts(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("synthetic text {i}")).collect()
    }

    #[test]
    fn http_reply_indexes_all_or_none() {
        let entry = http_entry();
        for (reply, ok) in [
            (vectors_reply(2, 3, |_| true), true),
            (vectors_reply(2, 3, |_| false), true),
            (vectors_reply(2, 3, |i| i == 0), false),
        ] {
            let base = serve_replies(vec![reply]);
            let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx())
                .unwrap();
            assert_eq!(e.embed(&texts(2)).is_ok(), ok);
        }
    }

    /// `vectors_reply` naming `model` at the top level, as servers do.
    fn reply_naming(model: serde_json::Value, n: usize) -> String {
        let mut reply: serde_json::Value =
            serde_json::from_str(&vectors_reply(n, 3, |_| true)).unwrap();
        reply["model"] = model;
        reply.to_string()
    }

    /// The server's `model` comes back beside the vectors when it is a
    /// valid name every batch agrees on; anything else is no report, and
    /// never fails the vectors (SET-63).
    #[test]
    fn http_reply_reports_the_model_the_server_named() {
        let entry = http_entry();
        let x = system_ctx();
        let reporting = |replies: Vec<String>, n: usize| {
            let base = serve_replies(replies);
            let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "embed-latest"), None, &x)
                .unwrap();
            let (vectors, model) = e.embed_reporting_model(&texts(n)).unwrap();
            assert_eq!(vectors.len(), n);
            model
        };
        assert_eq!(
            reporting(vec![reply_naming(json!("embed-v2"), 1)], 1).as_deref(),
            Some("embed-v2")
        );
        assert_eq!(reporting(vec![vectors_reply(1, 3, |_| true)], 1), None);
        for unusable in [json!(null), json!(42), json!("two words"), json!("")] {
            assert_eq!(
                reporting(vec![reply_naming(unusable.clone(), 1)], 1),
                None,
                "{unusable}"
            );
        }
        // Two batches: one model when both name it, none when they differ
        // or one names none.
        let two = |first: serde_json::Value, second: Option<serde_json::Value>| {
            let second = match second {
                Some(model) => reply_naming(model, 1),
                None => vectors_reply(1, 3, |_| true),
            };
            reporting(vec![reply_naming(first, BATCH), second], BATCH + 1)
        };
        assert_eq!(
            two(json!("embed-v2"), Some(json!("embed-v2"))).as_deref(),
            Some("embed-v2")
        );
        assert_eq!(two(json!("embed-v2"), Some(json!("embed-v3"))), None);
        assert_eq!(two(json!("embed-v2"), None), None);

        // `embed` returns the same vectors and ignores the report.
        let base = serve_replies(vec![reply_naming(json!("embed-v2"), 1)]);
        let e =
            HttpEmbedder::new(&entry, &embeddings_config(&base, "embed-latest"), None, &x).unwrap();
        assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3);
    }

    #[test]
    fn every_embedding_http_sub_batch_rechecks_the_current_grant() {
        use crate::llm::http::tests::serve_once_with;
        use crate::outbound::Selection;
        use broscribe_core::config::Config;
        let profile = tempfile::tempdir().unwrap();
        let data = profile.path().to_owned();
        let entry = http_entry();
        let id = entry.id.clone();
        let (base, first) = serve_once_with(
            200,
            vectors_reply(BATCH, 3, |_| true),
            String::new(),
            move || {
                Config::update(&data, |current| {
                    let provider = current.providers.get_mut(&id).unwrap();
                    // A later grant never revives a send admitted by the old one.
                    provider.consented_at = Some(broscribe_core::schema::now());
                    Ok(())
                })
                .unwrap();
            },
        );
        let mut config = Config::default();
        config.profile.text_embedding = entry.id.clone();
        config
            .providers
            .insert(entry.id.clone(), embeddings_config(&base, "sample"));
        config.save(profile.path()).unwrap();
        let model = HttpEmbedder::new(
            &entry,
            config.provider(&entry.id).unwrap(),
            None,
            &system_ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                &entry,
                Selection::Search,
                Some("sample"),
            )
            .unwrap(),
        );
        let error = model
            .embed_scoped(&texts(BATCH + 1), &RequestScope::Direct)
            .unwrap_err();
        assert_eq!(error.code(), "consent_required");
        let body = first.join().unwrap();
        assert!(body.contains(&format!("synthetic text {}", BATCH - 1)));
        assert!(!body.contains(&format!("synthetic text {BATCH}")));
    }

    #[test]
    fn revocation_while_waiting_for_the_transcript_lock_sends_no_request() {
        use std::collections::HashMap;
        use std::sync::mpsc;
        use std::time::Duration;

        use broscribe_core::config::Config;
        use broscribe_core::index::Index;
        use broscribe_core::schema::{Meeting, Segment, Source};
        use broscribe_core::{Library, MeetingId};

        let profile = tempfile::tempdir().unwrap();
        let library = Library::open(profile.path().join("library")).unwrap();
        let meeting = MeetingId::parse("m-000001").unwrap();
        let mut saved = Meeting::new(
            meeting.clone(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        saved.segments.push(Segment {
            original_text: None,
            id: 0,
            track: "t0".into(),
            speaker: None,
            start: 0.0,
            end: 4.0,
            text: "Synthetic approved window.".into(),
            words: Vec::new(),
            speech_overlap: Vec::new(),
        });
        let revision = library
            .write(|tx| {
                tx.create_meeting_dir(&saved)?;
                tx.save_meeting(&saved)?;
                let mut index = Index::open(tx.root())?;
                index.upsert_meeting(tx, &saved)?;
                index.window_revision(&meeting)
            })
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let entry = http_entry();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let provider = embeddings_config(&base, "sample");
        let mut config = Config::default();
        config.profile.text_embedding = entry.id.clone();
        config.providers.insert(entry.id.clone(), provider.clone());
        config.save(profile.path()).unwrap();
        let grant =
            broscribe_core::config::ProviderConsent::capture(&config, &entry.id, true).unwrap();
        let confirmation = grant.search_fingerprint(Some("sample")).unwrap();
        let model = HttpEmbedder::new(&entry, &provider, None, &system_ctx())
            .unwrap()
            .with_outbound(
                OutboundProvider::capture(
                    profile.path(),
                    &config,
                    &entry,
                    crate::outbound::Selection::Search,
                    Some("sample"),
                )
                .unwrap(),
            );
        let revisions = HashMap::from([(meeting, revision)]);
        let (held_tx, held_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        std::thread::scope(|threads| {
            let lock_library = &library;
            let profile_path = profile.path();
            let provider_id = &entry.id;
            let writer = threads.spawn(move || {
                lock_library
                    .write(|_| {
                        held_tx.send(()).unwrap();
                        started_rx.recv().unwrap();
                        // The dispatch is waiting on this writer. Revocation
                        // uses the independent profile configuration lock.
                        std::thread::sleep(Duration::from_millis(100));
                        Config::update(profile_path, |current| {
                            current.providers.get_mut(provider_id).unwrap().enabled = false;
                            Ok(())
                        })?;
                        Ok(())
                    })
                    .unwrap();
            });
            held_rx.recv().unwrap();
            let scope = RequestScope::Windows {
                library: &library,
                revisions: &revisions,
                job: None,
                publication: None,
                approval: crate::outbound::SearchApproval::Bound(&confirmation),
                cancelled: None,
            };
            started_tx.send(()).unwrap();
            let error = model
                .embed_scoped(&["Synthetic approved window.".into()], &scope)
                .unwrap_err();
            writer.join().unwrap();
            assert_eq!(error.code(), "consent_required");
        });
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn http_vector_sizes_never_mix_across_batches_or_calls() {
        let entry = http_entry();
        // Two batches of one call: the second changes size; nothing is returned.
        let base = serve_replies(vec![
            vectors_reply(BATCH, 3, |_| true),
            vectors_reply(1, 4, |_| true),
        ]);
        let x = system_ctx();
        let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &x).unwrap();
        let err = e.embed(&texts(BATCH + 1)).unwrap_err();
        assert_eq!(err.code(), "inference");

        // Across calls of one embedder: the size of the first reply holds.
        let base = serve_replies(vec![
            vectors_reply(1, 3, |_| true),
            vectors_reply(1, 5, |_| true),
        ]);
        let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &x).unwrap();
        assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3);
        assert_eq!(e.embed(&texts(1)).unwrap_err().code(), "inference");
    }

    #[test]
    fn first_model_load_is_single_flight() {
        let cell: OnceLock<usize> = OnceLock::new();
        let gate = Mutex::new(());
        let loads = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    barrier.wait();
                    let v = load_once(&cell, &gate, || {
                        loads.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        Ok(7)
                    })
                    .unwrap();
                    assert_eq!(*v, 7);
                });
            }
        });
        assert_eq!(loads.load(Ordering::SeqCst), 1, "one expensive load");

        // A failed first load is not cached: the next call loads again.
        let cell: OnceLock<usize> = OnceLock::new();
        assert!(load_once(&cell, &gate, || Err(Error::Inference("x".into()))).is_err());
        assert_eq!(*load_once(&cell, &gate, || Ok(9)).unwrap(), 9);
    }

    fn encode_b64_f32(values: &[f32]) -> String {
        let mut raw = Vec::with_capacity(values.len() * 4);
        for v in values {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        base64::engine::general_purpose::STANDARD.encode(raw)
    }

    fn serve_recording(
        responses: Vec<(u16, String, Vec<u8>)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, extra_headers, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut request = vec![0u8; len];
                reader.read_exact(&mut request).unwrap();
                seen.push(String::from_utf8(request).unwrap());
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
            seen
        });
        (format!("http://127.0.0.1:{port}/v1"), handle)
    }

    #[test]
    fn http_embedder_requests_base64_by_default_and_decodes_le_f32() {
        let entry = http_entry();
        let raw_v0 = [3.0_f32, 4.0, 0.0];
        let raw_v1 = [0.0_f32, -5.0, 12.0];
        let reply = json!({
            "model": "text-embedding-3-small",
            "data": [
                {"index": 1, "embedding": encode_b64_f32(&raw_v1)},
                {"index": 0, "embedding": encode_b64_f32(&raw_v0)},
            ]
        })
        .to_string();
        let (base, server) = serve_recording(vec![(200, String::new(), reply.into_bytes())]);
        let e =
            HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx()).unwrap();
        let (vecs, model) = e.embed_reporting_model(&texts(2)).unwrap();
        assert_eq!(model.as_deref(), Some("text-embedding-3-small"));
        assert_eq!(vecs.len(), 2);
        // Normalized [3, 4, 0] -> [0.6, 0.8, 0.0], [0, -5, 12] -> [0, -5/13, 12/13]
        assert!((vecs[0][0] - 0.6).abs() < 1e-6);
        assert!((vecs[0][1] - 0.8).abs() < 1e-6);
        assert!((vecs[1][1] + 5.0 / 13.0).abs() < 1e-6);
        assert!((vecs[1][2] - 12.0 / 13.0).abs() < 1e-6);

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        let req_json: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
        assert_eq!(req_json["encoding_format"], "base64");
    }

    #[test]
    fn http_embedder_rejects_malformed_or_non_finite_base64() {
        let entry = http_entry();
        let bad_replies = [
            // Invalid base64
            json!({"data": [{"index": 0, "embedding": "!!!not-base64!!!"}]}).to_string(),
            // Empty bytes
            json!({"data": [{"index": 0, "embedding": ""}]}).to_string(),
            // Byte length not a multiple of 4 (3 bytes)
            json!({"data": [{"index": 0, "embedding": base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3])}]}).to_string(),
            // NaN float
            json!({"data": [{"index": 0, "embedding": encode_b64_f32(&[1.0, f32::NAN, 0.0])}]}).to_string(),
            // Infinite float
            json!({"data": [{"index": 0, "embedding": encode_b64_f32(&[f32::INFINITY, 1.0])}]}).to_string(),
        ];
        for reply in bad_replies {
            let (base, server) = serve_recording(vec![(200, String::new(), reply.into_bytes())]);
            let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx())
                .unwrap();
            let err = e.embed(&texts(1)).unwrap_err();
            assert_eq!(err.code(), "inference", "{err}");
            server.join().unwrap();
        }
    }

    #[test]
    fn http_embedder_falls_back_to_float_on_400_or_422_and_caches_it() {
        let entry = http_entry();
        for status in [400u16, 422u16] {
            let (base, server) = serve_recording(vec![
                (status, String::new(), b"{}".to_vec()),
                (
                    200,
                    String::new(),
                    vectors_reply(1, 3, |_| true).into_bytes(),
                ),
                (
                    200,
                    String::new(),
                    vectors_reply(1, 3, |_| true).into_bytes(),
                ),
            ]);
            let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx())
                .unwrap();
            assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3);
            // Second call must skip base64 and send float directly.
            assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3);
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 3, "status {status}");
            let formats: Vec<String> = requests
                .iter()
                .map(|r| {
                    serde_json::from_str::<serde_json::Value>(r).unwrap()["encoding_format"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect();
            assert_eq!(formats, ["base64", "float", "float"], "status {status}");
        }
    }

    #[test]
    fn http_embedder_fallback_failure_does_not_poison_base64_cache() {
        let entry = http_entry();
        let b64_ok = json!({
            "data": [{"index": 0, "embedding": encode_b64_f32(&[3.0, 4.0, 0.0])}]
        })
        .to_string()
        .into_bytes();

        for (first_status, fallback_status) in [(400u16, 503u16), (422u16, 429u16)] {
            let (base, server) = serve_recording(vec![
                // Call 1: base64 gets 400/422, float fallback gets transient 503/429.
                (first_status, String::new(), b"{}".to_vec()),
                (fallback_status, String::new(), b"{}".to_vec()),
                // Call 2: must STILL try base64 because fallback never succeeded.
                (200, String::new(), b64_ok.clone()),
            ]);
            let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx())
                .unwrap();
            let err = e.embed(&texts(1)).unwrap_err();
            assert!(
                err.to_string().contains(&format!("HTTP {fallback_status}")),
                "{err}"
            );
            assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3);

            let requests = server.join().unwrap();
            let formats: Vec<String> = requests
                .iter()
                .map(|r| {
                    serde_json::from_str::<serde_json::Value>(r).unwrap()["encoding_format"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect();
            assert_eq!(
                formats,
                ["base64", "float", "base64"],
                "transient fallback failure ({first_status}->{fallback_status}) poisoned cache"
            );
        }

        // Degenerate 200 fallback replies (malformed JSON, empty data, empty
        // vector, or cross-batch dimension mismatch) must fail validation
        // without poisoning the base64 cache.
        for (case, bad_body) in [
            ("malformed_json", b"not-json".as_slice()),
            ("empty_data", br#"{"data":[]}"#.as_slice()),
            (
                "empty_vector",
                br#"{"data":[{"index":0,"embedding":[]}]}"#.as_slice(),
            ),
        ] {
            let (base, server) = serve_recording(vec![
                (400, String::new(), b"{}".to_vec()),
                (200, String::new(), bad_body.to_vec()),
                (200, String::new(), b64_ok.clone()),
            ]);
            let e = HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx())
                .unwrap();
            assert_eq!(
                e.embed(&texts(1)).unwrap_err().code(),
                "inference",
                "{case}"
            );
            assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3, "{case}");
            let requests = server.join().unwrap();
            let formats: Vec<String> = requests
                .iter()
                .map(|r| {
                    serde_json::from_str::<serde_json::Value>(r).unwrap()["encoding_format"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect();
            assert_eq!(
                formats,
                ["base64", "float", "base64"],
                "degenerate 200 fallback ({case}) poisoned cache"
            );
        }

        // Cross-batch dimension mismatch on float fallback also must not poison cache.
        let (base, server) = serve_recording(vec![
            (200, String::new(), b64_ok.clone()),
            (400, String::new(), b"{}".to_vec()),
            (
                200,
                String::new(),
                br#"{"data":[{"index":0,"embedding":[1.0,2.0]}]}"#.to_vec(),
            ),
            (200, String::new(), b64_ok),
        ]);
        let e =
            HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx()).unwrap();
        assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3);
        let err = e.embed(&texts(1)).unwrap_err();
        assert!(err.to_string().contains("2-dimensional"), "{err}");
        assert_eq!(e.embed(&texts(1)).unwrap()[0].len(), 3);
        let requests = server.join().unwrap();
        let formats: Vec<String> = requests
            .iter()
            .map(|r| {
                serde_json::from_str::<serde_json::Value>(r).unwrap()["encoding_format"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            formats,
            ["base64", "base64", "float", "base64"],
            "cross-batch dimension mismatch on fallback poisoned cache"
        );
    }

    #[test]
    fn http_embedder_compatibility_retry_rechecks_consent_before_float_fallback() {
        use crate::llm::http::tests::serve_once_with;
        use crate::outbound::Selection;
        use broscribe_core::config::Config;

        let profile = tempfile::tempdir().unwrap();
        let data = profile.path().to_owned();
        let entry = http_entry();
        let id = entry.id.clone();
        let (base, first) = serve_once_with(400, "{}".into(), String::new(), move || {
            Config::update(&data, |current| {
                current.providers.get_mut(&id).unwrap().enabled = false;
                Ok(())
            })
            .unwrap();
        });
        let mut config = Config::default();
        config.profile.text_embedding = entry.id.clone();
        config
            .providers
            .insert(entry.id.clone(), embeddings_config(&base, "sample"));
        config.save(profile.path()).unwrap();
        let model = HttpEmbedder::new(
            &entry,
            config.provider(&entry.id).unwrap(),
            None,
            &system_ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                &entry,
                Selection::Search,
                Some("sample"),
            )
            .unwrap(),
        );
        let error = model
            .embed_scoped(&texts(1), &RequestScope::Direct)
            .unwrap_err();
        assert_eq!(error.code(), "consent_required");
        let req = first.join().unwrap();
        assert!(req.contains("\"base64\""), "{req}");
    }

    #[test]
    fn http_embedder_query_scoped_enforces_revoked_consent() {
        use crate::outbound::Selection;
        use broscribe_core::config::Config;

        let profile = tempfile::tempdir().unwrap();
        let entry = http_entry();
        let base = serve_replies(vec![]);
        let mut config = Config::default();
        config.profile.text_embedding = entry.id.clone();
        config
            .providers
            .insert(entry.id.clone(), embeddings_config(&base, "sample"));
        config.save(profile.path()).unwrap();
        let model = HttpEmbedder::new(
            &entry,
            config.provider(&entry.id).unwrap(),
            None,
            &system_ctx(),
        )
        .unwrap()
        .with_outbound(
            OutboundProvider::capture(
                profile.path(),
                &config,
                &entry,
                Selection::Search,
                Some("sample"),
            )
            .unwrap(),
        );
        Config::update(profile.path(), |current| {
            current.providers.get_mut(&entry.id).unwrap().enabled = false;
            Ok(())
        })
        .unwrap();
        let err = model
            .embed_query_scoped("synthetic query", &RequestScope::Direct)
            .unwrap_err();
        assert_eq!(err.code(), "consent_required");
    }

    #[test]
    fn request_scope_windows_cancellation_aborts_with_interrupted() {
        use broscribe_core::Library;
        use std::collections::HashMap;

        let tmp = tempfile::tempdir().unwrap();
        let library = Library::open(tmp.path().join("library")).unwrap();
        let revisions = HashMap::new();
        let cancelled = AtomicBool::new(true);
        let scope = RequestScope::Windows {
            library: &library,
            revisions: &revisions,
            job: None,
            publication: None,
            approval: crate::outbound::SearchApproval::LocalOnly,
            cancelled: Some(&cancelled),
        };
        let err = dispatch(None, None, &scope, || -> Result<()> {
            panic!("cancelled window batch should not dispatch")
        })
        .unwrap_err();
        assert_eq!(err.code(), "interrupted");
        assert!(
            err.to_string().contains("completed batches were kept"),
            "{err}"
        );
    }

    #[test]
    fn http_embedder_caps_decompressed_reply_size() {
        let entry = http_entry();
        let bomb = crate::http::test_gzip::gzip_repeated_ascii(b' ', 65_536);
        assert!(bomb.len() < 1024);
        let (base, server) =
            serve_recording(vec![(200, "Content-Encoding: gzip\r\n".into(), bomb)]);
        let mut e =
            HttpEmbedder::new(&entry, &embeddings_config(&base, "m"), None, &system_ctx()).unwrap();
        e.reply_limit = 4096;
        let err = e.embed(&texts(1)).unwrap_err();
        assert_eq!(err.code(), "inference");
        assert!(
            err.to_string()
                .contains("reading the embedding reply failed")
        );
        server.join().unwrap();
    }
}
