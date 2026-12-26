//! Text vectors for semantic search (plan M2 §9.1–§9.3).
//!
//! Vectors are derived data cached in `.index/vectors.sqlite` by
//! (text-model key, SHA-256 of a window's text). This module finds the window
//! texts without a vector, embeds them **outside** the library lock (the model
//! loads lazily, only when something is missing), then stores each batch in a
//! short [`Library::write`] after re-checking that the meeting's window
//! revision has not changed meanwhile. Naming a speaker or renaming a person
//! changes no window text, so it never costs an embedding.
//!
//! The text model is chosen by `profile.text_embedding`: a registry model
//! (local, no consent needed) or a text-embedding provider, which receives
//! nothing unless the user enabled it and accepted its consent text — for
//! document vectors, query vectors and rebuilds alike.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::config::{Config, ProviderConsent, SearchDestination};
use broscribe_core::confirmation::{self, Preview};
use broscribe_core::index::{
    Index, PendingWindowRef, QueryVector, RebuildReport, SearchMode, SearchQuery, VectorCache,
};
use broscribe_core::{Error, Library, MeetingId, Result};
use broscribe_models::llm::http::api_key_secret;
use broscribe_models::llm::registry::{ProviderPurpose, ProviderRegistry};
use broscribe_models::outbound::{
    JobApproval, RequestScope, SearchApproval, SearchRevision, Selection,
};
use broscribe_models::text_embedding::{HttpEmbedder, RTEN_RUNTIME, RtenTextEmbedder};
use broscribe_models::{
    ExecutionContext, ModelStore, Registry, Role, TRUST_STORE_UNAVAILABLE, TextEmbedder,
};
use broscribe_platform::SecretStore;
use serde::Serialize;

/// Window texts per embedding call and per short write transaction.
pub const EMBED_BATCH: usize = 256;

/// The configured text model, or why there is none.
pub enum TextModel {
    Ready(Box<dyn TextEmbedder>),
    /// Semantic search is off: not installed, not configured, or the
    /// provider is not enabled with consent. Keyword search still works.
    Unavailable {
        id: String,
        reason: String,
    },
}

impl TextModel {
    pub fn embedder(&self) -> Option<&dyn TextEmbedder> {
        match self {
            TextModel::Ready(e) => Some(e.as_ref()),
            TextModel::Unavailable { .. } => None,
        }
    }
}

pub use broscribe_core::config::{TEXT_EMBEDDING_OFF, is_text_embedding_off};

/// Resolve the destination without credentials, model loads or requests.
pub fn search_destination(config: &Config, data_dir: &Path) -> Result<SearchDestination> {
    let id = config.profile.text_embedding.trim();
    if is_text_embedding_off(id) || Registry::load(data_dir)?.get(id).is_some() {
        return Ok(SearchDestination::local());
    }
    let registry = ProviderRegistry::load_with_config(data_dir, config)?;
    Ok(registry
        .get(id)
        .filter(|entry| entry.purpose == ProviderPurpose::TextEmbedding)
        .and_then(|entry| SearchDestination::remote(&entry.name, config, id))
        .unwrap_or_else(SearchDestination::local))
}

pub fn search_preview(config: &Config, data_dir: &Path) -> Result<Preview<Option<String>>> {
    search_destination(config, data_dir)?.preview()
}

pub fn search_confirmation(config: &Config, data_dir: &Path) -> Result<String> {
    Ok(search_preview(config, data_dir)?.token)
}

/// Writer-side admission of an explicitly disclosed Search destination.
pub fn admit_search(config: &Config, data_dir: &Path, expected: Option<&str>) -> Result<String> {
    Ok(confirmation::admit(expected, || search_preview(config, data_dir))?.token)
}

pub fn check_search_confirmation(
    config: &Config,
    data_dir: &Path,
    expected: Option<&str>,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let current = search_preview(config, data_dir)?;
    // Coalesced operations with conflicting destinations permit local Search.
    let matches = if expected.is_empty() {
        current.label.is_none()
    } else {
        current.token == expected
    };
    if !matches {
        return Err(Error::ConsentRequired(
            "the Search destination or consent changed; preview the operation again".into(),
        ));
    }
    Ok(())
}

/// Cache identity for a verified local registry text-embedding model: invalidates
/// whenever the configured model ID, `models.toml` bytes or `.verified` marker changes.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalTextModelKey {
    pub model_id: String,
    pub model_dir: std::path::PathBuf,
    pub models_bytes: Option<Vec<u8>>,
    pub verified_bytes: Vec<u8>,
}

/// Verified local text-embedding registry entry paired with its cache key so
/// callers (`WorkerModels` and MCP `TextModelCache`) parse `models.toml` once
/// and build the embedder from that exact snapshot.
pub struct LocalTextModelSpec {
    pub key: LocalTextModelKey,
    entry: broscribe_models::ModelEntry,
}

impl LocalTextModelSpec {
    pub fn load(&self, data_dir: &Path) -> Result<TextModel> {
        local_text_model_from_entry(&self.entry, data_dir)
    }
}

/// Resolves `config.profile.text_embedding` when it points to a verified local
/// registry model, returning its cache key and registry entry from a single
/// `models.toml` read. Returns `None` for off, remote, unknown or unverified
/// models so callers fall back to [`text_model`].
pub fn resolve_local_text_model(config: &Config, data_dir: &Path) -> Option<LocalTextModelSpec> {
    let model_id = config.profile.text_embedding.trim();
    if model_id.is_empty() || is_text_embedding_off(model_id) || model_id.contains(':') {
        return None;
    }
    let models_path = data_dir.join("models.toml");
    let models_bytes = Config::read_optional_bytes(&models_path).ok()?;
    let registry = Registry::load_from_bytes(&models_path, models_bytes.as_deref()).ok()?;
    let entry = registry.get(model_id)?.clone();
    let model_dir = ModelStore::new(data_dir).model_dir(model_id).ok()?;
    let verified_bytes =
        std::fs::read(model_dir.join(broscribe_models::store::VERIFIED_MARKER)).ok()?;
    Some(LocalTextModelSpec {
        key: LocalTextModelKey {
            model_id: model_id.to_owned(),
            model_dir,
            models_bytes,
            verified_bytes,
        },
        entry,
    })
}

/// Resolves a local registry text-embedding entry directly from an already-loaded
/// [`broscribe_models::ModelEntry`] without re-reading `models.toml` or touching
/// remote providers.
pub fn local_text_model_from_entry(
    entry: &broscribe_models::ModelEntry,
    data_dir: &Path,
) -> Result<TextModel> {
    let id = &entry.id;
    if !entry.has_role(Role::TextEmbedding) {
        return Err(Error::InvalidInput(format!(
            "model {id} is not a text-embedding model"
        )));
    }
    if entry.runtime != RTEN_RUNTIME {
        return Err(Error::Unsupported(format!(
            "text-embedding runtime {} (model {id})",
            entry.runtime
        )));
    }
    match RtenTextEmbedder::new(entry, &ModelStore::new(data_dir)) {
        Ok(e) => Ok(TextModel::Ready(Box::new(e))),
        Err(e) if e.code() == "model_missing" => Ok(TextModel::Unavailable {
            id: id.clone(),
            reason: e.to_string(),
        }),
        Err(e) => Err(e),
    }
}

/// Resolves `profile.text_embedding` to an embedder without loading model
/// weights or sending anything. A registry model must be installed (its
/// files are read on first use, never over the network); a provider must be
/// a text-embedding provider, enabled with recorded consent (otherwise it is
/// [`TextModel::Unavailable`] and receives no request). Its API key, if any,
/// is read from `secrets`; a key that cannot be read makes it unavailable
/// too (keyword search still works). A provider's requests run under
/// `execution`: an `https` server without the OS trust roots is unavailable
/// as well, refused before connecting, while local models are unaffected.
pub fn text_model(
    config: &Config,
    data_dir: &Path,
    secrets: &dyn SecretStore,
    execution: &ExecutionContext,
) -> Result<TextModel> {
    let id = config.profile.text_embedding.trim();
    let unavailable = |reason: String| {
        Ok(TextModel::Unavailable {
            id: id.to_owned(),
            reason,
        })
    };
    if is_text_embedding_off(id) {
        return Ok(TextModel::Unavailable {
            id: String::new(),
            reason: "semantic search is turned off".into(),
        });
    }
    let registry = Registry::load(data_dir)?;
    if let Some(entry) = registry.get(id) {
        return local_text_model_from_entry(entry, data_dir);
    }
    let providers = ProviderRegistry::load_with_config(data_dir, config)?;
    let Some(entry) = providers.get(id) else {
        return Err(Error::InvalidInput(format!(
            "text_embedding {id} is neither a registry model nor a provider"
        )));
    };
    if entry.purpose != ProviderPurpose::TextEmbedding {
        return Err(Error::InvalidInput(format!(
            "provider {id} is not a text-embedding provider"
        )));
    }
    if ProviderConsent::capture(config, id, true).is_none() {
        return unavailable(format!(
            "provider {id} is not enabled; enable it and accept its consent text first"
        ));
    }
    let key = match secrets.get(&api_key_secret(id)) {
        Ok(key) => key,
        Err(e) => return unavailable(format!("reading the API key of provider {id} failed: {e}")),
    };
    match HttpEmbedder::open(entry, config, data_dir, Selection::Search, key, execution) {
        Ok(e) => Ok(TextModel::Ready(Box::new(e))),
        Err(e) if e.code() == TRUST_STORE_UNAVAILABLE => unavailable(e.to_string()),
        Err(e) => Err(e),
    }
}

/// What [`embed_missing`] did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct VectorReport {
    /// Vector-cache key of the text model.
    pub model: String,
    /// Distinct window texts that had no vector.
    pub pending: usize,
    pub embedded: usize,
    /// Vectors dropped because their meeting's windows changed during
    /// embedding (the next pass embeds the new text).
    pub stale: usize,
}

/// Embeds every window text (of `meeting`, or of the whole library) that
/// has no vector for `embedder` yet. Inference runs outside the lock; each
/// batch is stored in a short write transaction, only for meetings whose
/// window revision is still the one read before embedding. Needs the index.
#[cfg(test)]
pub(crate) fn embed_missing(
    lib: &Library,
    embedder: &dyn TextEmbedder,
    meeting: Option<&MeetingId>,
) -> Result<VectorReport> {
    embed_missing_bound(lib, embedder, meeting, EmbeddingApproval::default())
}

pub(crate) struct EmbeddingApproval<'a> {
    pub publication: Option<SearchRevision<'a>>,
    pub job: Option<JobApproval<'a>>,
    pub approval: SearchApproval<'a>,
    pub cancelled: Option<&'a AtomicBool>,
}

impl Default for EmbeddingApproval<'_> {
    fn default() -> Self {
        Self {
            publication: None,
            job: None,
            approval: SearchApproval::LocalOnly,
            cancelled: None,
        }
    }
}

fn is_cancellation(err: &Error) -> bool {
    matches!(
        err,
        Error::Service {
            code: "interrupted" | "cancelled",
            ..
        }
    )
}

fn convert_legacy_vectors(lib: &Library, cancelled: Option<&AtomicBool>) -> Result<()> {
    let mut cursor = None;
    match VectorCache::convert_f32_in_turns(lib, None, &mut cursor, || {
        cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst))
    }) {
        Ok(_) => Ok(()),
        Err(err) if is_cancellation(&err) => Err(err),
        Err(err) => {
            tracing::warn!(code = err.code(), "converting legacy f32 vectors to f16");
            Ok(())
        }
    }
}

fn compact_legacy_vectors(
    lib: &Library,
    free_disk_bytes: impl Fn(&Path) -> Result<u64>,
    cancelled: Option<&AtomicBool>,
) -> Result<()> {
    match VectorCache::compact_migrated_cache(
        lib,
        free_disk_bytes,
        &[],
        || false,
        || cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst)),
    ) {
        Ok(_) => Ok(()),
        Err(err) if is_cancellation(&err) => Err(err),
        Err(err) => {
            tracing::warn!(code = err.code(), "compacting migrated vector cache");
            Ok(())
        }
    }
}

pub(crate) fn embed_missing_bound(
    lib: &Library,
    embedder: &dyn TextEmbedder,
    meeting: Option<&MeetingId>,
    approval: EmbeddingApproval<'_>,
) -> Result<VectorReport> {
    convert_legacy_vectors(lib, approval.cancelled)?;
    let snapshot = PendingEmbeddings::read(lib, embedder.model_key(), meeting)?;
    embed_pending(lib, embedder, snapshot, approval)
}

struct PendingEmbeddings {
    refs: Vec<PendingWindowRef>,
    revisions: HashMap<MeetingId, Option<String>>,
}

impl PendingEmbeddings {
    fn read(lib: &Library, model: &str, meeting: Option<&MeetingId>) -> Result<Self> {
        let index = Index::open_readonly(lib.root())?;
        index.read_snapshot(|| {
            let refs = index.pending_window_refs(model, meeting)?;
            let mut revisions = HashMap::new();
            for r in &refs {
                if !revisions.contains_key(&r.meeting_id) {
                    let revision = index.window_revision(&r.meeting_id)?;
                    revisions.insert(r.meeting_id.clone(), revision);
                }
            }
            Ok(Self { refs, revisions })
        })
    }
}

fn embed_pending(
    lib: &Library,
    embedder: &dyn TextEmbedder,
    snapshot: PendingEmbeddings,
    approval: EmbeddingApproval<'_>,
) -> Result<VectorReport> {
    let model = embedder.model_key().to_owned();
    let PendingEmbeddings { refs, revisions } = snapshot;
    let mut report = VectorReport {
        model: model.clone(),
        ..VectorReport::default()
    };
    if refs.is_empty() {
        return Ok(report);
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut stale_hashes: HashSet<String> = HashSet::new();
    let mut refs_iter = refs.into_iter().peekable();
    loop {
        while refs_iter
            .peek()
            .is_some_and(|r| seen.contains(&r.text_sha256))
        {
            refs_iter.next();
        }
        if refs_iter.peek().is_none() {
            break;
        }
        if approval
            .cancelled
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err(Error::Service {
                code: "interrupted",
                message: "search indexing was interrupted; completed batches were kept".into(),
            });
        }
        // Load utterance texts for at most one EMBED_BATCH in a short read
        // snapshot outside the library writer lock, verifying each meeting's
        // window revision and reconstructed text hash before embedding.
        let index = Index::open_readonly(lib.root())?;
        let (mut batch_meta, mut texts) = index.read_snapshot_without_vectors(|| {
            let mut rev_ok: HashMap<MeetingId, bool> = HashMap::new();
            let mut batch_meta: Vec<(MeetingId, String)> = Vec::new();
            let mut texts: Vec<String> = Vec::new();
            for r in refs_iter.by_ref() {
                if seen.contains(&r.text_sha256) {
                    continue;
                }
                let unchanged = match rev_ok.get(&r.meeting_id) {
                    Some(ok) => *ok,
                    None => {
                        let ok = index.window_revision(&r.meeting_id)?
                            == revisions.get(&r.meeting_id).cloned().flatten();
                        rev_ok.insert(r.meeting_id.clone(), ok);
                        ok
                    }
                };
                if !unchanged {
                    if approval.publication.is_some() {
                        return Err(Error::ConsentRequired(
                            broscribe_core::publication::SEARCH_APPROVAL_CHANGED.into(),
                        ));
                    }
                    stale_hashes.insert(r.text_sha256);
                    continue;
                }
                if let Some(text) = index.load_window_text(&r.window_id, &r.text_sha256)? {
                    seen.insert(r.text_sha256.clone());
                    stale_hashes.remove(&r.text_sha256);
                    batch_meta.push((r.meeting_id, r.text_sha256));
                    texts.push(text);
                    if batch_meta.len() == EMBED_BATCH {
                        break;
                    }
                }
            }
            Ok((batch_meta, texts))
        })?;
        drop(index);
        if batch_meta.is_empty() {
            break;
        }
        // Re-check live cache presence without initializing a zero-byte or
        // corrupt file before `open_for_batch` sees the first accepted batch.
        let present = VectorCache::present_if_initialized(
            lib.root(),
            &model,
            batch_meta.iter().map(|(_, h)| h.as_str()),
        )?;
        if !present.is_empty() {
            let mut kept_meta = Vec::with_capacity(batch_meta.len());
            let mut kept_texts = Vec::with_capacity(texts.len());
            for (meta, text) in batch_meta.into_iter().zip(texts) {
                if !present.contains(&meta.1) {
                    kept_meta.push(meta);
                    kept_texts.push(text);
                }
            }
            batch_meta = kept_meta;
            texts = kept_texts;
        }
        if batch_meta.is_empty() {
            continue;
        }
        report.pending += batch_meta.len();
        let batch_revisions = batch_meta
            .iter()
            .map(|(meeting_id, _)| (meeting_id.clone(), revisions[meeting_id].clone()))
            .collect();
        let scope = RequestScope::Windows {
            library: lib,
            revisions: &batch_revisions,
            job: approval.job,
            publication: approval.publication,
            approval: approval.approval,
            cancelled: approval.cancelled,
        };
        let vectors = embedder.embed_scoped(&texts, &scope)?;
        drop(texts);
        if vectors.len() != batch_meta.len() {
            return Err(Error::Inference(format!(
                "text model {model} returned {} vectors for {} texts",
                vectors.len(),
                batch_meta.len()
            )));
        }
        let (stored, stale) = lib.write(|tx| {
            let index = Index::open_readonly(tx.root())?;
            let mut current: HashMap<MeetingId, bool> = HashMap::new();
            let mut accepted = Vec::with_capacity(batch_meta.len());
            let mut stale = 0;
            for ((meeting_id, text_sha256), v) in batch_meta.into_iter().zip(vectors) {
                let unchanged = match current.get(&meeting_id) {
                    Some(ok) => *ok,
                    None => {
                        let ok = index.window_revision(&meeting_id)?
                            == revisions.get(&meeting_id).cloned().flatten();
                        current.insert(meeting_id, ok);
                        ok
                    }
                };
                if unchanged {
                    accepted.push((text_sha256, v));
                } else {
                    stale += 1;
                }
            }
            let stored = if accepted.is_empty() {
                0
            } else {
                VectorCache::open_for_batch(tx.root(), &model, &accepted)?
                    .insert_owned(tx, &model, accepted)?
            };
            Ok((stored, stale))
        })?;
        report.embedded += stored;
        report.stale += stale;
    }
    report.pending += stale_hashes.len();
    report.stale += stale_hashes.len();
    Ok(report)
}

pub use broscribe_core::publication::TranscriptRevision as SearchPublication;

/// Read the revision inside the write that published the indexed meeting.
pub fn indexed_publication(
    tx: &broscribe_core::WriteTx<'_>,
    index: &Index,
    meeting: &MeetingId,
) -> Result<Option<SearchPublication>> {
    index
        .window_revision(meeting)?
        .map(|_| SearchPublication::capture(&tx.load_meeting(meeting)?))
        .transpose()
}

pub fn indexed_publications(
    tx: &broscribe_core::WriteTx<'_>,
    index: &Index,
    meetings: &[MeetingId],
) -> Result<Vec<SearchPublication>> {
    let mut publications = Vec::new();
    for meeting in meetings {
        publications.extend(indexed_publication(tx, index, meeting)?);
    }
    Ok(publications)
}

/// Completes Search work for the exact publication and grant captured by its
/// originating operation. Older operations without a bound grant can run locally.
pub fn refresh_publication(
    lib: &Library,
    publication: &SearchPublication,
    config: &Config,
    confirmation: &str,
    data_dir: &Path,
    secrets: &dyn SecretStore,
    execution: &ExecutionContext,
) -> Result<()> {
    refresh_publication_with(lib, publication, config, confirmation, data_dir, || {
        text_model(config, data_dir, secrets, execution)
    })
}

fn refresh_publication_using<M: std::borrow::Borrow<TextModel>>(
    lib: &Library,
    publication: &SearchPublication,
    config: &Config,
    confirmation: &str,
    data_dir: &Path,
    model_slot: &mut Option<M>,
    load_model: impl FnOnce() -> Result<M>,
) -> Result<()> {
    let run = || {
        check_search_confirmation(config, data_dir, Some(confirmation))?;
        if model_slot.is_none() {
            *model_slot = Some(load_model()?);
        }
        if let Some(embedder) = model_slot.as_ref().and_then(|m| m.borrow().embedder()) {
            embed_missing_bound(
                lib,
                embedder,
                Some(publication.meeting()),
                EmbeddingApproval {
                    publication: Some(SearchRevision::Publication(publication)),
                    job: None,
                    approval: SearchApproval::Bound(confirmation),
                    cancelled: None,
                },
            )?;
        }
        Ok(())
    };
    match run() {
        Err(Error::ConsentRequired(_)) => Ok(()),
        result => result,
    }
}

pub fn refresh_publication_with<M: std::borrow::Borrow<TextModel>>(
    lib: &Library,
    publication: &SearchPublication,
    config: &Config,
    confirmation: &str,
    data_dir: &Path,
    load_model: impl FnOnce() -> Result<M>,
) -> Result<()> {
    let mut model = None;
    refresh_publication_using(
        lib,
        publication,
        config,
        confirmation,
        data_dir,
        &mut model,
        load_model,
    )
}

/// Refresh a set of exact revisions under the initiating configuration,
/// loading the text model through `load_model` at most once (so long-lived
/// servers like MCP can reuse their warm [`TextModel`] cache).
pub fn refresh_publications_with<M: std::borrow::Borrow<TextModel>>(
    lib: &Library,
    publications: &[SearchPublication],
    config: &Config,
    data_dir: &Path,
    mut load_model: impl FnMut() -> Result<M>,
) -> Result<()> {
    if publications.is_empty() {
        return Ok(());
    }
    let confirmation = search_confirmation(config, data_dir)?;
    let mut model = None;
    for publication in publications {
        refresh_publication_using(
            lib,
            publication,
            config,
            &confirmation,
            data_dir,
            &mut model,
            &mut load_model,
        )?;
    }
    Ok(())
}

pub fn refresh_publications_bound(
    lib: &Library,
    publications: &[SearchPublication],
    config: &Config,
    confirmation: &str,
    data_dir: &Path,
    secrets: &dyn SecretStore,
    execution: &ExecutionContext,
) -> Result<()> {
    // Load the text embedding model (and its 17 MB tokenizer) at most once
    // across all publications in this batch instead of once per meeting.
    let mut model = None;
    for publication in publications {
        refresh_publication_using(
            lib,
            publication,
            config,
            confirmation,
            data_dir,
            &mut model,
            || text_model(config, data_dir, secrets, execution),
        )?;
    }
    Ok(())
}

/// Deferred follow-ups can run after other workers have published revisions.
pub fn refresh_completed(
    lib: &Library,
    summary: &crate::worker::WorkerSummary,
    data_dir: &Path,
    secrets: &dyn SecretStore,
    execution: &ExecutionContext,
) -> Result<()> {
    refresh_completed_with(lib, summary, data_dir, |config| {
        text_model(config, data_dir, secrets, execution)
    })
}

pub(crate) fn refresh_completed_with(
    lib: &Library,
    summary: &crate::worker::WorkerSummary,
    data_dir: &Path,
    load_model: impl Fn(&Config) -> Result<TextModel>,
) -> Result<()> {
    let mut cached: Option<(String, TextModel)> = None;
    for completed in &summary.search {
        let config = Config::load_effective(data_dir)?.0;
        let model_id = config.profile.text_embedding.trim();
        if completed.model.as_deref().is_none_or(|m| m == model_id) {
            let mut slot = cached
                .take()
                .and_then(|(id, m)| (id == model_id).then_some(m));
            let res = refresh_publication_using(
                lib,
                &completed.publication,
                &config,
                &completed.confirmation,
                data_dir,
                &mut slot,
                || load_model(&config),
            );
            if let Some(m) = slot {
                cached = Some((model_id.to_owned(), m));
            }
            res?;
        }
    }
    Ok(())
}

/// Follow-up of a synchronous reprocess, using the destination selected for it.
pub fn refresh_reprocessed(
    lib: &Library,
    publication: &SearchPublication,
    confirmation: &str,
    data_dir: &Path,
    secrets: &dyn SecretStore,
    execution: &ExecutionContext,
) -> Result<()> {
    refresh_publication(
        lib,
        publication,
        &Config::load_effective(data_dir)?.0,
        confirmation,
        data_dir,
        secrets,
        execution,
    )
}

/// What [`rebuild_index`] did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RebuildOutcome {
    pub index: RebuildReport,
    /// The vector pass, when a text model is available.
    pub vectors: Option<VectorReport>,
    /// Why the vector pass failed; the index itself was rebuilt.
    pub vectors_error: Option<String>,
}

/// `index rebuild`: rebuilds the relational and FTS tables from the files in
/// one transaction (no text model needed; unused cache entries are pruned),
/// then fills missing vectors outside the lock when `embedder` is given.
#[cfg(test)]
fn rebuild_index(lib: &Library, embedder: Option<&dyn TextEmbedder>) -> Result<RebuildOutcome> {
    let (index, snapshot) = lib.write(|tx| rebuild_snapshot(tx, embedder))?;
    complete_rebuild(
        lib,
        index,
        embedder,
        snapshot,
        SearchApproval::LocalOnly,
        None,
        |_| Ok(u64::MAX),
    )
}

/// Resolve the choice in the same writer that rebuilds the index. The
/// captured approval follows the snapshot to every outbound batch.
pub fn rebuild_index_checked<M: std::borrow::Borrow<TextModel>>(
    lib: &Library,
    cancelled: Option<&AtomicBool>,
    free_disk_bytes: impl Fn(&Path) -> Result<u64>,
    admit: impl FnOnce() -> Result<(Option<M>, String)>,
) -> Result<RebuildOutcome> {
    let (index, snapshot, model, approval) =
        lib.write_admitted(admit, |tx, (model, approval)| {
            let (index, snapshot) =
                rebuild_snapshot(tx, model.as_ref().and_then(|m| m.borrow().embedder()))?;
            Ok((index, snapshot, model, approval))
        })?;
    complete_rebuild(
        lib,
        index,
        model.as_ref().and_then(|m| m.borrow().embedder()),
        snapshot,
        SearchApproval::RebuildBound(&approval),
        cancelled,
        free_disk_bytes,
    )
}

fn rebuild_snapshot(
    tx: &mut broscribe_core::WriteTx<'_>,
    embedder: Option<&dyn TextEmbedder>,
) -> Result<(RebuildReport, Option<Result<PendingEmbeddings>>)> {
    let index = Index::rebuild(tx)?;
    let snapshot = embedder.map(|e| PendingEmbeddings::read(tx.library(), e.model_key(), None));
    Ok((index, snapshot))
}

fn complete_rebuild(
    lib: &Library,
    index: RebuildReport,
    embedder: Option<&dyn TextEmbedder>,
    snapshot: Option<Result<PendingEmbeddings>>,
    approval: SearchApproval<'_>,
    cancelled: Option<&AtomicBool>,
    free_disk_bytes: impl Fn(&Path) -> Result<u64>,
) -> Result<RebuildOutcome> {
    let mut out = RebuildOutcome {
        index,
        ..RebuildOutcome::default()
    };
    convert_legacy_vectors(lib, cancelled)?;
    if let Some((e, snapshot)) = embedder.zip(snapshot) {
        let approval = EmbeddingApproval {
            approval,
            cancelled,
            ..Default::default()
        };
        match snapshot.and_then(|snapshot| embed_pending(lib, e, snapshot, approval)) {
            Ok(r) => out.vectors = Some(r),
            Err(err) if is_cancellation(&err) => return Err(err),
            Err(err) => out.vectors_error = Some(err.to_string()),
        }
    }
    compact_legacy_vectors(lib, free_disk_bytes, cancelled)?;
    Ok(out)
}

/// Prepares a search: picks the mode and embeds the query text.
///
/// - `requested = None`: hybrid when the text model is available, the
///   index has vectors for it and the query embeds, else keyword with a
///   note saying why.
/// - `Some(Keyword)`: no embedding, no note.
/// - `Some(Semantic | Hybrid)`: fails when the text model is unavailable or
///   cannot embed the query; notes when no vectors exist yet (`index
///   rebuild` adds them).
///
/// Returns the note, if any; `q.mode` and `q.query_vector` are set.
pub fn prepare_search(
    lib: &Library,
    model: &TextModel,
    q: &mut SearchQuery,
    requested: Option<SearchMode>,
) -> Result<Option<String>> {
    q.query_vector = None;
    if requested == Some(SearchMode::Keyword) {
        q.mode = SearchMode::Keyword;
        return Ok(None);
    }
    let embedder = match (model, requested) {
        (TextModel::Ready(e), _) => e.as_ref(),
        (TextModel::Unavailable { reason, .. }, None) => {
            q.mode = SearchMode::Keyword;
            return Ok(Some(format!(
                "keyword search only: semantic search is unavailable ({reason})"
            )));
        }
        (TextModel::Unavailable { id, reason }, Some(mode)) => {
            let message = if id.is_empty() {
                format!("{} search is unavailable: {reason}", mode_name(mode))
            } else {
                format!(
                    "{} search needs the text model {id}: {reason}",
                    mode_name(mode)
                )
            };
            return Err(Error::InvalidInput(message));
        }
    };
    let has_vectors = Index::open_readonly(lib.root())?.has_vectors(embedder.model_key())?;
    let mut note = None;
    match requested {
        None if !has_vectors => {
            q.mode = SearchMode::Keyword;
            return Ok(Some(
                "keyword search only: no text vectors yet (run `broscribe index rebuild`)".into(),
            ));
        }
        None => q.mode = SearchMode::Hybrid,
        Some(mode) => {
            q.mode = mode;
            if !has_vectors {
                note = Some(
                    "no text vectors yet (run `broscribe index rebuild`); semantic results are empty"
                        .into(),
                );
            }
        }
    }
    if let Some(text) = q.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        let embedded = embedder.embed_query_scoped(text, &RequestScope::Direct);
        let vector = match (embedded, requested) {
            (Ok(v), _) => v,
            // Auto mode never fails on the model: keyword results still come.
            (Err(e), None) => {
                q.mode = SearchMode::Keyword;
                return Ok(Some(format!(
                    "keyword search only: the text model could not embed the query ({e})"
                )));
            }
            (Err(e), Some(_)) => return Err(e),
        };
        q.query_vector = Some(QueryVector {
            model: embedder.model_key().to_owned(),
            vector,
        });
    }
    Ok(note)
}

fn mode_name(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Keyword => "keyword",
        SearchMode::Semantic => "semantic",
        SearchMode::Hybrid => "hybrid",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use broscribe_core::index::SearchHit;
    use broscribe_core::ops;
    use broscribe_core::schema::{Meeting, Segment, Source, Speaker};
    use broscribe_core::{SpeakerId, WriteTx};
    use broscribe_models::FakeTextEmbedder;
    use broscribe_platform::fakes::{FakeSecretStore, FakeTrustStore};
    use chrono::DateTime;
    use tempfile::TempDir;

    use super::*;

    const MA: &str = "m-0000a1";
    const MB: &str = "m-0000b2";

    fn mid(s: &str) -> MeetingId {
        MeetingId::parse(s).unwrap()
    }

    fn seg(id: u32, speaker: u32, start: f64, text: &str) -> Segment {
        Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id,
            track: "t0".into(),
            speaker: Some(SpeakerId::new(speaker).unwrap()),
            start,
            end: start + 5.0,
            text: text.into(),
            words: Vec::new(),
        }
    }

    fn meeting(id: &str, started: &str, tags: &[&str], segments: Vec<Segment>) -> Meeting {
        let mut m = Meeting::new(
            mid(id),
            Source::Import,
            DateTime::parse_from_rfc3339(started).unwrap(),
        );
        m.title = Some(format!("Meeting {id}"));
        m.tags = tags.iter().map(|t| (*t).to_owned()).collect();
        m.speakers = vec![
            Speaker::new(SpeakerId::new(1).unwrap(), "t0"),
            Speaker::new(SpeakerId::new(2).unwrap(), "t0"),
        ];
        m.segments = segments;
        m
    }

    /// Two meetings, indexed; no vectors yet.
    fn setup() -> (TempDir, Library) {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let ma = meeting(
            MA,
            "2026-11-10T10:00:00Z",
            &["finance"],
            vec![
                seg(0, 1, 0.0, "We approved the marketing budget."),
                seg(1, 1, 5.0, "It covers the spring campaign."),
                seg(2, 2, 10.0, "Who organises the holiday party?"),
                seg(3, 1, 15.0, "I can book the venue."),
            ],
        );
        let mb = meeting(
            MB,
            "2026-11-12T10:00:00Z",
            &["sync"],
            vec![
                seg(0, 1, 0.0, "The marketing budget needs another review."),
                seg(1, 2, 5.0, "Deploy the release on Friday."),
            ],
        );
        lib.write(|tx| {
            for m in [&ma, &mb] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
            }
            Index::rebuild(tx)
        })
        .unwrap();
        (tmp, lib)
    }

    fn query(text: &str, mode: SearchMode, e: &FakeTextEmbedder) -> SearchQuery {
        SearchQuery {
            text: Some(text.into()),
            mode,
            query_vector: Some(QueryVector {
                model: e.model_key().into(),
                vector: e.vector(text),
            }),
            ..SearchQuery::default()
        }
    }

    fn search(lib: &Library, q: &SearchQuery) -> Vec<SearchHit> {
        Index::open_readonly(lib.root()).unwrap().search(q).unwrap()
    }

    fn keys(hits: &[SearchHit]) -> Vec<(String, u32)> {
        hits.iter()
            .map(|h| (h.meeting_id.to_string(), h.segment_id))
            .collect()
    }

    #[test]
    fn embeds_each_window_text_once_and_naming_costs_nothing() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 256);
        let report = embed_missing(&lib, &fake, None).unwrap();
        // Windows: A = [0,1], [2], [3]; B = [0], [1].
        assert_eq!((report.pending, report.embedded, report.stale), (5, 5, 0));
        assert_eq!(fake.calls(), 1);

        // Naming a speaker and renaming its person: zero embedding calls.
        ops::with_index(&lib, |tx, idx| {
            ops::name_speaker(
                tx,
                idx,
                &mid(MA),
                SpeakerId::new(1).unwrap(),
                "Ana Example",
                Vec::new(),
                "nemo-titanet-large",
            )
        })
        .unwrap();
        let report = embed_missing(&lib, &fake, None).unwrap();
        assert_eq!((report.pending, report.embedded), (0, 0));
        assert_eq!(fake.calls(), 1);

        // The named person now filters the semantic leg too.
        let mut q = query("marketing budget plans", SearchMode::Semantic, &fake);
        q.person = Some("ana example".into());
        let hits = search(&lib, &q);
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|h| h.meeting_id == mid(MA)));
        assert_eq!(hits[0].speaker_name, "Ana Example");

        // Changing text embeds only the changed window.
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&mid(MB))?;
            m.segments[1].text = "Deploy the release on Monday.".into();
            tx.save_meeting(&m)?;
            Index::open(tx.root())?.upsert_meeting(tx, &m)
        })
        .unwrap();
        let report = embed_missing(&lib, &fake, Some(&mid(MB))).unwrap();
        assert_eq!((report.pending, report.embedded), (1, 1));
        assert_eq!(fake.texts(), 6);
    }

    #[test]
    fn hybrid_fusion_returns_a_citable_segment() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 256);
        embed_missing(&lib, &fake, None).unwrap();

        // "plans" appears nowhere: the keyword leg finds nothing, the
        // semantic leg still finds the budget windows.
        let keyword = SearchQuery {
            text: Some("marketing budget plans".into()),
            ..SearchQuery::default()
        };
        assert!(search(&lib, &keyword).is_empty());
        let hits = search(
            &lib,
            &query("marketing budget plans", SearchMode::Hybrid, &fake),
        );
        assert!(hits.len() >= 2);
        let top: Vec<(String, u32)> = keys(&hits[..2]);
        assert!(top.contains(&(MA.into(), 0)), "{top:?}");
        assert!(top.contains(&(MB.into(), 0)), "{top:?}");
        // A semantic-only window is cited by its longest segment, whole.
        let a = hits.iter().find(|h| h.meeting_id == mid(MA)).unwrap();
        assert_eq!((a.start, a.end), (0.0, 5.0));
        assert_eq!(a.snippet, "We approved the marketing budget.");
        assert!(a.score.unwrap() > 0.0);

        // A keyword hit inside a window is the cited segment, with a snippet;
        // windows rank once each.
        let hits = search(&lib, &query("spring campaign", SearchMode::Hybrid, &fake));
        assert_eq!(keys(&hits[..1]), [(MA.to_owned(), 1)]);
        assert!(hits[0].snippet.contains("**spring**"));
        let windows: Vec<(String, u32)> = keys(&hits);
        assert_eq!(
            windows.iter().filter(|k| k.0 == MA && k.1 <= 1).count(),
            1,
            "{windows:?}"
        );
    }

    #[test]
    fn filters_apply_to_both_legs() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 256);
        embed_missing(&lib, &fake, None).unwrap();
        for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
            let mut q = query("marketing budget", mode, &fake);
            q.tag = Some("SYNC".into());
            let hits = search(&lib, &q);
            assert!(!hits.is_empty(), "{mode:?}");
            assert!(hits.iter().all(|h| h.meeting_id == mid(MB)), "{mode:?}");

            let mut q = query("marketing budget", mode, &fake);
            q.since = Some(DateTime::parse_from_rfc3339("2026-11-11T00:00:00Z").unwrap());
            assert!(search(&lib, &q).iter().all(|h| h.meeting_id == mid(MB)));

            let mut q = query("marketing budget", mode, &fake);
            q.meeting = Some(mid(MA));
            assert!(search(&lib, &q).iter().all(|h| h.meeting_id == mid(MA)));

            let mut q = query("marketing budget", mode, &fake);
            q.source = Some(Source::Recording);
            assert!(search(&lib, &q).is_empty(), "{mode:?}");
        }
    }

    #[test]
    fn rebuild_prunes_unused_vectors_and_refills() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 256);
        embed_missing(&lib, &fake, None).unwrap();
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&mid(MB))?;
            m.segments[1].text = "Ship it next week.".into();
            tx.save_meeting(&m)
        })
        .unwrap();

        let out = rebuild_index(&lib, Some(&fake)).unwrap();
        assert_eq!(out.index.meetings, 2);
        assert_eq!(out.index.windows, 5);
        assert_eq!(out.index.vectors_pruned, 1);
        let v = out.vectors.unwrap();
        assert_eq!((v.pending, v.embedded), (1, 1));
        assert_eq!(fake.calls(), 2);
        assert_eq!(
            VectorCache::open(lib.root()).unwrap().count(None).unwrap(),
            5
        );

        // Deleting `.index/` only costs recomputing: keyword search works
        // after a rebuild without any text model.
        std::fs::remove_dir_all(lib.root().join(broscribe_core::paths::INDEX_DIR)).unwrap();
        let out = rebuild_index(&lib, None).unwrap();
        assert!(out.vectors.is_none());
        let idx = Index::open_readonly(lib.root()).unwrap();
        assert!(!idx.vectors_attached());
        let hits = idx
            .search(&SearchQuery {
                text: Some("venue".into()),
                ..SearchQuery::default()
            })
            .unwrap();
        assert_eq!(keys(&hits), [(MA.to_owned(), 3)]);
    }

    /// Changes meeting B's text from inside `embed` (which therefore runs
    /// outside the lock); the batch's vectors for B are then stale.
    struct EditingEmbedder<'a> {
        lib: &'a Library,
        inner: FakeTextEmbedder,
        edited: AtomicBool,
    }

    impl TextEmbedder for EditingEmbedder<'_> {
        fn model_key(&self) -> &str {
            self.inner.model_key()
        }

        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            if !self.edited.swap(true, Ordering::SeqCst) {
                self.lib.write(|tx: &mut WriteTx<'_>| {
                    let mut m = tx.library().load_meeting(&mid(MB))?;
                    m.segments[0].text = "Budget review moved.".into();
                    tx.save_meeting(&m)?;
                    Index::open(tx.root())?.upsert_meeting(tx, &m)
                })?;
            }
            self.inner.embed(texts)
        }
    }

    #[test]
    fn vectors_of_a_meeting_changed_during_embedding_are_dropped() {
        let (_tmp, lib) = setup();
        let e = EditingEmbedder {
            lib: &lib,
            inner: FakeTextEmbedder::new("fake-text", 256),
            edited: AtomicBool::new(false),
        };
        let report = embed_missing(&lib, &e, None).unwrap();
        assert_eq!((report.pending, report.embedded, report.stale), (5, 3, 2));
        // The next pass embeds meeting B's current windows.
        let report = embed_missing(&lib, &e, None).unwrap();
        assert_eq!((report.pending, report.embedded, report.stale), (2, 2, 0));
    }

    #[test]
    fn disabled_provider_gets_no_requests_and_search_falls_back() {
        let (tmp, lib) = setup();
        let data = tmp.path().join("data");
        let secrets = FakeSecretStore::default();
        let mut config = Config::default();
        config.profile.text_embedding = "openai-embeddings".into();
        config.providers.insert(
            "openai-embeddings".into(),
            serde_json::from_value(serde_json::json!({
                "enabled": true,
                "model": "text-embedding-3-small",
                "base_url": "https://api.example.com/v1",
            }))
            .unwrap(),
        );
        let trust = Arc::new(FakeTrustStore::default());
        let execution = crate::testutil::execution_trusting(trust.clone());
        let model = text_model(&config, &data, &secrets, &execution).unwrap();
        assert!(matches!(model, TextModel::Unavailable { .. }));

        let mut q = SearchQuery {
            text: Some("budget".into()),
            ..SearchQuery::default()
        };
        let note = prepare_search(&lib, &model, &mut q, None).unwrap();
        assert!(note.unwrap().contains("not enabled"));
        assert_eq!(q.mode, SearchMode::Keyword);
        assert!(q.query_vector.is_none());
        let err = prepare_search(&lib, &model, &mut q, Some(SearchMode::Semantic)).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert_eq!(search(&lib, &q).len(), 2);

        // The default local model, not installed: keyword with a note.
        let model = text_model(&Config::default(), &data, &secrets, &execution).unwrap();
        let TextModel::Unavailable { id, .. } = &model else {
            panic!("model is not installed");
        };
        assert_eq!(id, "multilingual-e5-small");
        assert_eq!(
            trust.reads.load(Ordering::SeqCst),
            0,
            "a disabled provider and a local model never reach HTTP"
        );
    }

    #[test]
    fn prepare_search_defaults_to_hybrid_once_vectors_exist() {
        let (_tmp, lib) = setup();
        let model = TextModel::Ready(Box::new(FakeTextEmbedder::new("fake-text", 256)));
        let mut q = SearchQuery {
            text: Some("budget".into()),
            ..SearchQuery::default()
        };
        let note = prepare_search(&lib, &model, &mut q, None).unwrap();
        assert!(note.unwrap().contains("no text vectors"));
        assert_eq!(q.mode, SearchMode::Keyword);

        embed_missing(&lib, model.embedder().unwrap(), None).unwrap();
        let note = prepare_search(&lib, &model, &mut q, None).unwrap();
        assert_eq!(note, None);
        assert_eq!(q.mode, SearchMode::Hybrid);
        assert_eq!(q.query_vector.as_ref().unwrap().model, "fake-text");
        assert!(!search(&lib, &q).is_empty());
    }

    #[test]
    fn auto_search_falls_back_to_keywords_when_the_query_cannot_be_embedded() {
        struct Down;
        impl TextEmbedder for Down {
            fn model_key(&self) -> &str {
                "fake-text"
            }
            fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
                Err(Error::Inference("the embedding server is down".into()))
            }
        }
        let (_tmp, lib) = setup();
        embed_missing(&lib, &FakeTextEmbedder::new("fake-text", 256), None).unwrap();
        let model = TextModel::Ready(Box::new(Down));
        let mut q = SearchQuery {
            text: Some("budget".into()),
            ..SearchQuery::default()
        };
        let note = prepare_search(&lib, &model, &mut q, None).unwrap();
        assert!(note.unwrap().contains("could not embed"));
        assert_eq!(q.mode, SearchMode::Keyword);
        assert!(q.query_vector.is_none());
        assert_eq!(search(&lib, &q).len(), 2);
        let err = prepare_search(&lib, &model, &mut q, Some(SearchMode::Hybrid)).unwrap_err();
        assert_eq!(err.code(), "inference");
    }

    #[test]
    fn an_unreadable_api_key_makes_the_provider_unavailable() {
        struct Locked;
        impl SecretStore for Locked {
            fn get(&self, _: &str) -> Result<Option<String>> {
                Err(Error::Internal("keychain locked".into()))
            }
            fn set(&self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> Result<()> {
                Ok(())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.profile.text_embedding = "openai-embeddings".into();
        config.providers.insert(
            "openai-embeddings".into(),
            serde_json::from_value(serde_json::json!({
                "enabled": true,
                "consented_at": "2026-11-14T10:00:00Z",
                "model": "text-embedding-3-small",
                "base_url": "https://api.example.com/v1",
            }))
            .unwrap(),
        );
        let execution = crate::testutil::execution();
        let model = text_model(&config, tmp.path(), &Locked, &execution).unwrap();
        let TextModel::Unavailable { reason, .. } = &model else {
            panic!("the key cannot be read");
        };
        assert!(reason.contains("API key"), "{reason}");
    }

    #[test]
    fn remote_provider_without_trust_roots_is_unavailable_and_loopback_still_works() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = FakeSecretStore::default();
        let trust = Arc::new(FakeTrustStore::default());
        let execution = crate::testutil::execution_trusting(trust.clone());
        let provider = |base_url: &str| {
            let mut config = Config::default();
            config.profile.text_embedding = "openai-embeddings".into();
            config.providers.insert(
                "openai-embeddings".into(),
                serde_json::from_value(serde_json::json!({
                    "enabled": true,
                    "consented_at": "2026-11-14T10:00:00Z",
                    "model": "text-embedding-3-small",
                    "base_url": base_url,
                }))
                .unwrap(),
            );
            config
        };
        let config = provider("https://api.example.com/v1");
        let model = text_model(&config, tmp.path(), &secrets, &execution).unwrap();
        let TextModel::Unavailable { reason, .. } = &model else {
            panic!("HTTPS needs the OS trust roots");
        };
        assert!(reason.contains("trust store"), "{reason}");
        assert_eq!(trust.reads.load(Ordering::SeqCst), 1);

        // Never bundled roots instead; a loopback server needs none.
        let config = provider("http://127.0.0.1:9/v1");
        let model = text_model(&config, tmp.path(), &secrets, &execution).unwrap();
        let embedder = model.embedder().expect("loopback works without roots");
        assert!(embedder.model_key().ends_with("@http://127.0.0.1:9"));
        assert_eq!(trust.reads.load(Ordering::SeqCst), 1, "one trust choice");
    }

    #[test]
    fn semantic_query_cannot_use_an_embedding_snapshot_after_search_switches() {
        let (tmp, lib) = setup();
        let data = tmp.path().join("config");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut config = Config::default();
        let id = "openai-embeddings";
        config.profile.text_embedding = id.into();
        config.providers.insert(
            id.into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                base_url: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
                model: Some("synthetic-search".into()),
                ..Default::default()
            },
        );
        config.save(&data).unwrap();
        let model = text_model(
            &config,
            &data,
            &FakeSecretStore::default(),
            &crate::testutil::execution(),
        )
        .unwrap();
        config.profile.text_embedding.clear();
        config.save(&data).unwrap();
        let mut query = SearchQuery {
            text: Some("synthetic search phrase".into()),
            ..Default::default()
        };
        let error =
            prepare_search(&lib, &model, &mut query, Some(SearchMode::Semantic)).unwrap_err();
        assert_eq!(error.code(), "consent_required");
        assert!(query.query_vector.is_none());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn published_search_refuses_a_later_revision_with_the_same_windows() {
        let fake = FakeTextEmbedder::new("fake-text", 256);
        let (_tmp, lib) = setup();
        let id = mid(MA);
        let publication = SearchPublication::capture(&lib.load_meeting(&id).unwrap()).unwrap();
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&id)?;
            meeting.notes.push(broscribe_core::schema::Note {
                at_s: 1.0,
                text: "A later synthetic note".into(),
            });
            assert_eq!(
                publication.windows(),
                broscribe_core::index::meeting_window_revision(&meeting)
            );
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let error = embed_missing_bound(
            &lib,
            &fake,
            Some(&id),
            EmbeddingApproval {
                publication: Some(SearchRevision::Publication(&publication)),
                job: None,
                approval: SearchApproval::LocalOnly,
                cancelled: None,
            },
        )
        .unwrap_err();
        assert_eq!(error.code(), "consent_required");
    }

    #[test]
    fn published_search_scope_embeds_only_its_meeting() {
        let fake = FakeTextEmbedder::new("fake-text", 256);
        let (_tmp, lib) = setup();
        let id = mid(MA);
        let publication = SearchPublication::capture(&lib.load_meeting(&id).unwrap()).unwrap();
        embed_missing_bound(
            &lib,
            &fake,
            Some(&id),
            EmbeddingApproval {
                publication: Some(SearchRevision::Publication(&publication)),
                job: None,
                approval: SearchApproval::LocalOnly,
                cancelled: None,
            },
        )
        .unwrap();
        assert_eq!(embed_missing(&lib, &fake, None).unwrap().pending, 2);
    }

    #[test]
    fn text_embedding_off_sentinel_and_empty_fall_back_to_keyword_cleanly() {
        let (tmp, lib) = setup();
        let data = tmp.path().join("data");
        let secrets = FakeSecretStore::default();
        let execution = crate::testutil::execution();

        for value in ["", "off", " off "] {
            let mut config = Config::default();
            config.profile.text_embedding = value.into();
            assert!(is_text_embedding_off(&config.profile.text_embedding));
            assert!(
                search_destination(&config, &data)
                    .unwrap()
                    .preview()
                    .unwrap()
                    .label
                    .is_none()
            );
            let model = text_model(&config, &data, &secrets, &execution).unwrap();
            let TextModel::Unavailable { id, reason } = &model else {
                panic!("expected off model to be unavailable");
            };
            assert!(id.is_empty());
            assert!(reason.contains("turned off"));

            let mut q = SearchQuery {
                text: Some("budget".into()),
                ..Default::default()
            };
            let note = prepare_search(&lib, &model, &mut q, None).unwrap();
            assert!(note.unwrap().contains("turned off"));
            assert_eq!(q.mode, SearchMode::Keyword);

            let err = prepare_search(&lib, &model, &mut q, Some(SearchMode::Semantic)).unwrap_err();
            assert_eq!(err.code(), "invalid_input");
            assert!(
                err.to_string().contains("semantic search is unavailable"),
                "{err}"
            );
        }
    }

    #[test]
    fn prepare_search_dispatches_queries_via_embed_query_scoped() {
        struct RecordingEmbedder {
            passage_calls: Arc<AtomicUsize>,
            query_calls: Arc<AtomicUsize>,
        }
        impl TextEmbedder for RecordingEmbedder {
            fn model_key(&self) -> &str {
                "fake-text"
            }
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                self.passage_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![vec![1.0, 0.0]; texts.len()])
            }
            fn embed_query_scoped(
                &self,
                query: &str,
                scope: &RequestScope<'_>,
            ) -> Result<Vec<f32>> {
                assert_eq!(query, "budget");
                assert!(matches!(scope, RequestScope::Direct));
                self.query_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![1.0, 0.0])
            }
        }
        let (_tmp, lib) = setup();
        let passage_calls = Arc::new(AtomicUsize::new(0));
        let query_calls = Arc::new(AtomicUsize::new(0));
        let rec = RecordingEmbedder {
            passage_calls: Arc::clone(&passage_calls),
            query_calls: Arc::clone(&query_calls),
        };
        embed_missing(&lib, &rec, None).unwrap();
        let passage_before_query = passage_calls.load(Ordering::SeqCst);
        assert!(passage_before_query >= 1);
        assert_eq!(query_calls.load(Ordering::SeqCst), 0);

        let model = TextModel::Ready(Box::new(rec));
        let mut q = SearchQuery {
            text: Some("budget".into()),
            ..Default::default()
        };
        prepare_search(&lib, &model, &mut q, Some(SearchMode::Hybrid)).unwrap();
        assert!(q.query_vector.is_some());
        assert_eq!(query_calls.load(Ordering::SeqCst), 1);
        assert_eq!(passage_calls.load(Ordering::SeqCst), passage_before_query);
    }

    #[test]
    fn cancelled_embedding_approval_aborts_embed_missing_bound() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 64);
        let cancelled = AtomicBool::new(true);
        let err = embed_missing_bound(
            &lib,
            &fake,
            None,
            EmbeddingApproval {
                cancelled: Some(&cancelled),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "interrupted");
        assert_eq!(fake.calls(), 0);
    }

    #[test]
    fn rebuild_index_checked_stops_between_batches_when_cancelled() {
        struct CancellingEmbedder {
            cancel: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
        }
        impl TextEmbedder for CancellingEmbedder {
            fn model_key(&self) -> &str {
                "fake-text"
            }
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.cancel.store(true, Ordering::SeqCst);
                Ok(vec![vec![1.0, 0.0]; texts.len()])
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let segments: Vec<Segment> = (0..(EMBED_BATCH + 4) as u32)
            .map(|i| seg(i, (i % 2) + 1, f64::from(i) * 5.0, &format!("window {i}")))
            .collect();
        let big = meeting(MA, "2026-11-10T10:00:00Z", &["sync"], segments);
        lib.write(|tx| {
            tx.create_meeting_dir(&big)?;
            tx.save_meeting(&big)?;
            Index::rebuild(tx)
        })
        .unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let err = rebuild_index_checked(
            &lib,
            Some(&cancel),
            |_| Ok(u64::MAX),
            || {
                let confirmation = SearchDestination::local().preview()?.token;
                Ok((
                    Some(TextModel::Ready(Box::new(CancellingEmbedder {
                        cancel: Arc::clone(&cancel),
                        calls: Arc::clone(&calls),
                    }))),
                    confirmation,
                ))
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "interrupted");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            VectorCache::open(lib.root()).unwrap().count(None).unwrap(),
            EMBED_BATCH
        );
    }

    #[test]
    fn embed_pending_handles_duplicate_hashes_across_batches_and_mid_run_edits() {
        const MC: &str = "m-0000c3";
        struct BatchEditingEmbedder<'a> {
            lib: &'a Library,
            batches: std::sync::Mutex<Vec<Vec<String>>>,
        }
        impl TextEmbedder for BatchEditingEmbedder<'_> {
            fn model_key(&self) -> &str {
                "fake-text"
            }
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                let mut batches = self.batches.lock().unwrap();
                let batch_no = batches.len();
                batches.push(texts.to_vec());
                drop(batches);
                if batch_no == 0 {
                    // Mutate meeting B after batch 1 starts, before batch 2 loads.
                    self.lib.write(|tx: &mut WriteTx<'_>| {
                        let mut m = tx.library().load_meeting(&mid(MB))?;
                        m.segments[0].text = "beta one rewritten mid-run".into();
                        tx.save_meeting(&m)?;
                        Index::open(tx.root())?.upsert_meeting(tx, &m)
                    })?;
                }
                Ok(vec![vec![1.0, 0.0]; texts.len()])
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut ma_segments = vec![seg(0, 1, 0.0, "shared cross-batch phrase")];
        for i in 1..EMBED_BATCH as u32 {
            ma_segments.push(seg(
                i,
                (i % 2) + 1,
                f64::from(i) * 5.0,
                &format!("alpha window {i}"),
            ));
        }
        let ma = meeting(MA, "2026-11-10T10:00:00Z", &["sync"], ma_segments);
        let mb = meeting(
            MB,
            "2026-11-11T10:00:00Z",
            &["sync"],
            vec![seg(0, 1, 0.0, "beta one"), seg(1, 2, 5.0, "beta two")],
        );
        let mc = meeting(
            MC,
            "2026-11-12T10:00:00Z",
            &["sync"],
            vec![
                seg(0, 1, 0.0, "shared cross-batch phrase"),
                seg(1, 2, 5.0, "gamma unique"),
            ],
        );
        lib.write(|tx| {
            for m in [&ma, &mb, &mc] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
            }
            Index::rebuild(tx)
        })
        .unwrap();

        let embedder = BatchEditingEmbedder {
            lib: &lib,
            batches: std::sync::Mutex::new(Vec::new()),
        };
        let report = embed_missing(&lib, &embedder, None).unwrap();
        assert_eq!(report.embedded, EMBED_BATCH + 1);
        assert_eq!(report.stale, 2);
        assert_eq!(report.pending, EMBED_BATCH + 3);
        let batches = embedder.batches.lock().unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), EMBED_BATCH);
        assert_eq!(batches[1], vec!["gamma unique".to_owned()]);
    }

    #[test]
    fn embed_pending_rechecks_live_cache_after_snapshot_without_bumping_revision() {
        use broscribe_core::index::CursorRequest;

        let (_tmp, lib) = setup();
        // Seed an unrelated model so `vectors.sqlite` exists and attaches during
        // `PendingEmbeddings::read`.
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| {
            cache.insert_owned(tx, "other-model", vec![("seed".into(), vec![1.0, 0.0])])
        })
        .unwrap();

        let snapshot = PendingEmbeddings::read(&lib, "fake-text", Some(&mid(MB))).unwrap();
        assert_eq!(snapshot.refs.len(), 2);
        let hashes: Vec<String> = snapshot
            .refs
            .iter()
            .map(|r| r.text_sha256.clone())
            .collect();

        // Simulate a concurrent worker inserting both hashes after snapshot capture.
        lib.write(|tx| {
            cache.insert_owned(
                tx,
                "fake-text",
                hashes.iter().map(|h| (h.clone(), vec![1.0, 0.0])).collect(),
            )
        })
        .unwrap();

        // Issue a semantic cursor bound to the current `vectors.sqlite` revision.
        let q = SearchQuery {
            text: Some("budget".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "fake-text".into(),
                vector: vec![1.0, 0.0],
            }),
            ..SearchQuery::default()
        };
        let cursor = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::first(1))
            .unwrap()
            .next_cursor
            .expect("two cached windows yield a next page");

        let fake = FakeTextEmbedder::new("fake-text", 2);
        let report = embed_pending(&lib, &fake, snapshot, EmbeddingApproval::default()).unwrap();
        assert_eq!(fake.calls(), 0);
        assert_eq!((report.pending, report.embedded, report.stale), (0, 0, 0));

        // The semantic cursor must still be valid (no spurious vector revision bump).
        Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::after(cursor, 1))
            .unwrap();
    }

    fn seed_legacy_v1_vectors(lib: &Library, fake: &FakeTextEmbedder) {
        let pending = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows(fake.model_key(), None)
            .unwrap();
        let owned: Vec<(String, Vec<f32>)> = pending
            .into_iter()
            .map(|w| (w.text_sha256, fake.vector(&w.text)))
            .collect();
        let entries: Vec<(&str, &str, Vec<f32>)> = owned
            .iter()
            .map(|(h, v)| (fake.model_key(), h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &entries);
    }

    #[test]
    fn embed_missing_converts_legacy_v1_vectors_in_place_without_reembedding() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 384);
        seed_legacy_v1_vectors(&lib, &fake);
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

        let q = query("marketing budget", SearchMode::Hybrid, &fake);
        let before_hits = search(&lib, &q);
        assert!(!before_hits.is_empty());

        let report = embed_missing(&lib, &fake, None).unwrap();
        assert_eq!(fake.calls(), 0, "must never re-embed or contact provider");
        assert_eq!((report.pending, report.embedded, report.stale), (0, 0, 0));
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());

        let cache = VectorCache::open(lib.root()).unwrap();
        assert_eq!(cache.schema_version().unwrap().as_deref(), Some("2"));
        assert_eq!(cache.count_non_f16().unwrap(), 0);
        assert_eq!(cache.count(Some(fake.model_key())).unwrap(), 5);

        let after_hits = search(&lib, &q);
        assert_eq!(keys(&after_hits), keys(&before_hits));
    }

    #[test]
    fn rebuild_index_converts_legacy_v1_vectors_even_without_embedder() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 384);
        seed_legacy_v1_vectors(&lib, &fake);
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

        let out = rebuild_index(&lib, None).unwrap();
        assert!(out.vectors.is_none());
        assert!(out.vectors_error.is_none());
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
        assert!(!VectorCache::needs_compaction(lib.root()).unwrap());

        let cache = VectorCache::open(lib.root()).unwrap();
        assert_eq!(cache.schema_version().unwrap().as_deref(), Some("2"));
        assert_eq!(cache.count_non_f16().unwrap(), 0);
        let hits = search(
            &lib,
            &query("marketing budget", SearchMode::Semantic, &fake),
        );
        assert!(!hits.is_empty());
    }

    #[test]
    fn complete_rebuild_embeds_missing_windows_despite_vector_migration_failure() {
        let (_tmp, lib) = setup();
        let fake = FakeTextEmbedder::new("fake-text", 384);
        let pending = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows(fake.model_key(), None)
            .unwrap();
        assert!(pending.len() >= 2);
        // Seed all but the last window as legacy v1 f32 vectors, then force
        // `UPDATE vectors` (used by f32->f16 conversion) to fail with a
        // non-cancellation database error while fresh `INSERT`s still succeed.
        let cached: Vec<(String, Vec<f32>)> = pending[..pending.len() - 1]
            .iter()
            .map(|w| (w.text_sha256.clone(), fake.vector(&w.text)))
            .collect();
        let borrowed: Vec<(&str, &str, Vec<f32>)> = cached
            .iter()
            .map(|(h, v)| (fake.model_key(), h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
        VectorCache::install_update_blocker_for_test(lib.root());

        let (index, snapshot) = lib.write(|tx| rebuild_snapshot(tx, Some(&fake))).unwrap();
        let out = complete_rebuild(
            &lib,
            index,
            Some(&fake),
            snapshot,
            SearchApproval::LocalOnly,
            None,
            |_| Err(Error::Internal("disk stats unavailable".into())),
        )
        .unwrap();
        assert!(out.vectors_error.is_none());
        let report = out.vectors.expect("embed_pending must still run");
        assert_eq!((report.pending, report.embedded, report.stale), (1, 1, 0));
        assert_eq!(
            fake.calls(),
            1,
            "only the single missing window should reach the embedder"
        );
    }

    #[test]
    fn embed_pending_survives_concurrent_compaction_during_inference() {
        use broscribe_core::index::CompactOutcome;

        struct CompactingEmbedder<'a> {
            lib: &'a Library,
            calls: AtomicUsize,
            outcome: std::sync::Mutex<Option<CompactOutcome>>,
        }
        impl TextEmbedder for CompactingEmbedder<'_> {
            fn model_key(&self) -> &str {
                "fake-text"
            }
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                // Run full VACUUM INTO + atomic rename while inference is in flight.
                let outcome = VectorCache::compact_migrated_cache(
                    self.lib,
                    |_| Ok(u64::MAX),
                    &[],
                    || false,
                    || false,
                )?;
                *self.outcome.lock().unwrap() = Some(outcome);
                Ok(vec![vec![1.0; 1024]; texts.len()])
            }
        }

        let (_tmp, lib) = setup();
        let pending = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows("fake-text", None)
            .unwrap();
        assert!(pending.len() >= 2);
        let missing_hash = pending.last().unwrap().text_sha256.clone();

        // Seed all but the last window + 35 padding rows so compaction genuinely shrinks.
        let mut owned: Vec<(String, String, Vec<f32>)> = pending[..pending.len() - 1]
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let mut v = vec![0.0f32; 1024];
                v[i % 1024] = 1.0;
                ("fake-text".to_owned(), w.text_sha256.clone(), v)
            })
            .collect();
        for i in 0..35usize {
            let mut v = vec![0.0f32; 1024];
            v[(i + 10) % 1024] = 1.0;
            owned.push(("z-pad".to_owned(), format!("pad-{i:04}"), v));
        }
        let borrowed: Vec<(&str, &str, Vec<f32>)> = owned
            .iter()
            .map(|(m, h, v)| (m.as_str(), h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
        VectorCache::convert_f32_in_turns(&lib, None, &mut None, || false).unwrap();
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());

        let embedder = CompactingEmbedder {
            lib: &lib,
            calls: AtomicUsize::new(0),
            outcome: std::sync::Mutex::new(None),
        };
        let report = embed_missing(&lib, &embedder, None).unwrap();
        assert_eq!(embedder.calls.load(Ordering::SeqCst), 1);
        assert_eq!((report.pending, report.embedded, report.stale), (1, 1, 0));
        let outcome = embedder.outcome.lock().unwrap().expect("compaction ran");
        #[cfg(unix)]
        assert_eq!(outcome, CompactOutcome::Compacted);
        #[cfg(windows)]
        assert!(matches!(
            outcome,
            CompactOutcome::Compacted | CompactOutcome::Deferred
        ));
        let present = VectorCache::open(lib.root())
            .unwrap()
            .present("fake-text", [missing_hash.as_str()])
            .unwrap();
        assert!(
            present.contains(&missing_hash),
            "newly embedded vector must be written to the live compacted cache"
        );
    }

    #[test]
    fn embed_missing_defers_zero_byte_and_corrupt_vector_cache_init_to_4k_for_4096d() {
        struct WideEmbedder;
        impl TextEmbedder for WideEmbedder {
            fn model_key(&self) -> &str {
                "wide-4096"
            }
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                Ok(vec![vec![0.25f32; 4096]; texts.len()])
            }
        }

        for seed in [&[][..], b"corrupt non-sqlite bytes"] {
            // 1. Direct `embed_missing` presence probe defers init to 4 KiB.
            let (_tmp, lib) = setup();
            let path = VectorCache::path(lib.root());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, seed).unwrap();

            let report = embed_missing(&lib, &WideEmbedder, None).unwrap();
            assert!(report.embedded > 0, "seed len={}", seed.len());
            let bytes = std::fs::read(&path).unwrap();
            assert!(bytes.len() >= 18);
            let page_size = u16::from_be_bytes([bytes[16], bytes[17]]);
            assert_eq!(
                page_size, 4096,
                "zero-byte/corrupt probe must not lock 4096-d cache to 32 KiB pages"
            );

            // 2. Full `rebuild_index` (`Index::rebuild` -> `prune_vectors_for`
            //    -> `embed_pending`) ALSO skips initializing zero-byte/corrupt
            //    caches during prune so the first 4096-d batch selects 4 KiB.
            let (_tmp_rb, lib_rb) = setup();
            let path_rb = VectorCache::path(lib_rb.root());
            std::fs::create_dir_all(path_rb.parent().unwrap()).unwrap();
            std::fs::write(&path_rb, seed).unwrap();

            let outcome = rebuild_index(&lib_rb, Some(&WideEmbedder)).unwrap();
            assert!(
                outcome.vectors.is_some_and(|v| v.embedded > 0),
                "rebuild seed len={}",
                seed.len()
            );
            let bytes_rb = std::fs::read(&path_rb).unwrap();
            assert!(bytes_rb.len() >= 18);
            let page_size_rb = u16::from_be_bytes([bytes_rb[16], bytes_rb[17]]);
            assert_eq!(
                page_size_rb, 4096,
                "rebuild prune must not lock 4096-d cache to 32 KiB pages"
            );
        }
    }
}
