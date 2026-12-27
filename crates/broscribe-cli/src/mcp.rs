//! `broscribe mcp`: the MCP server on stdio (design §11, rmcp 3.9.0).
//!
//! The read tools are `search_meetings`, `search_utterances`, `get_meeting`, `preview_follow_up`, `generation_status`, `get_transcript`, `list_people`, `get_person`, `list_action_items`, `list_decisions`, `list_speaker_reviews`, `preview_short_speaker_reviews`, `people_review`, `speaker_voice_matches`, `recheck_identifications`, `speaker_duplicates`, `list_templates`, `get_template_result`, `search_templates`, `search_summaries`, `export_meeting`, `get_live_preview`, `get_diagnostics`, `get_recording_status`, `get_dictation_status`, `get_daemon_status`, `list_recording_prompts`, `get_queue_status`, `list_activity`, `get_identity_status`, `list_live_speaker_reviews`, `get_speaker_samples`, `list_person_samples`, `get_library_filters`, `get_library_disk_usage`, `check_library`, `get_meeting_timeline`, `list_meeting_review_notes`, `show_meeting_record`, `find_transcript`, `get_about`, `get_version`, `get_maintenance_status`, `get_app_permissions`, `get_detection_status`, `dump_reader_structure`, `list_audio_devices`, `get_microphone_pin`, `get_audio_check_status`, `list_models`, `check_models`, `get_setup_model_check`, `get_voice_enrollment_status`, `get_setup_status`, `get_voice_passage`, `get_setup_diagnostics`, `list_providers`, `list_provider_models`, `get_summary_instructions`, `get_template_definition`, `get_calendar_status`, `list_upcoming_calendar_events`, `list_calendar_accounts`, `list_calendars`, `get_calendar_login_attempt`, `search_directory`, `get_agent_tools_status`, `get_mcp_status`, `get_app_setting`, `get_app_language`, `get_text_size`, `get_theme`, `get_speaker_grouping`, `get_speaker_naming`, `get_library_folder`, `get_default_language`, `get_preferred_languages`, `get_word_list`, `get_window_settings`, `get_import_handling`, `get_consent_reminder`, `get_automatic_summaries`, `get_notification_settings`, `get_calendar_settings`, `preview_import`, `preview_index_repair`, `search_people`, `list_library_meetings`, `poll_daemon_events`, `preview_identity_reresolution`.
//! The write tools are `edit_person`, `keep_identification`, `keep_sample_outlier`, `reopen_identification`, `remove_voice_sample`, `add_person`, `check_review_note`, `add_action_item`, `edit_action`, `delete_action_item`, `cancel_generation`, `restore_generation`, `forget_person`, `forget_voice`, `reject_speaker`, `unconfirm_speaker`, `dismiss_speaker_review`, `restore_speaker_review`, `name_speaker`, `undo_live_speaker_name`, `tag_meeting`, `set_meeting_title`, `set_meeting_date`, `update_action_status`, `start_recording`, `pause_recording`, `resume_recording`, `stop_recording`, `process_recording_now`, `bookmark_recording`, `note_recording`, `set_recording_language`, `tag_recording`, `set_recording_participant`, `set_recording_title`, `set_recording_auto_stop`, `retry_recording`, `answer_recording_prompt`, `attribute_live_turn`, `dismiss_live_speaker_review`, `attribute_transcript_lines`, `edit_transcript_text`, `split_transcript_line`, `merge_transcript_lines`, `queue_reprocess_meeting`, `import_recording`, `repair_library_index`, `check_recording_file`, `prepare_meeting_audio`, `export_meeting_clip`, `export_person_clip`, `undo_person_edit`, `start_daemon`, `install_daemon`, `show_app`, `request_app_permission`, `set_app_setting`, `set_app_language`, `set_text_size`, `set_theme`, `set_speaker_grouping`, `set_speaker_naming`, `set_default_language`, `set_preferred_languages`, `add_words`, `replace_words`, `remove_word`, `set_import_handling`, `enable_consent_reminder`, `set_automatic_summaries`, `set_notification_settings`, `set_calendar_invitee_suggestions`, `set_microphone_pin`, `pull_model`, `use_model`, `configure_model_profile`, `import_contacts`, `set_self_person`, `enroll_voice`, `check_microphone`, `try_setup_transcription`, `set_setup_deferred`, `setup_recording_access`, `run_audio_check`, `complete_setup_step`, `create_template`, `edit_template`, `set_template_automatic`, `set_summary_instructions`, `clear_summary_instructions`, `set_default_summary_template`, `configure_provider`, `set_provider_model`, `disable_provider`, `test_provider`, `prefer_provider`, `cache_person_photo`, `configure_google_calendar`, `select_system_calendars`, `select_calendars`, `remove_selected_calendar`, `sync_calendars`, `sync_calendar_account`, `cancel_calendar_login`, `apply_directory_email`, `connect_system_calendar`, `answer_agent_notice`, `stop_daemon`, `export_meeting_file`, `edit_meeting_session`, `dismiss_failed_job`.
//!
//! The resource template `meeting://<id>/transcript.md` returns the rendered
//! `meeting.md`. See design §11 for the scope of these tools.
//!
//! - Reads use short-lived index connections or the meeting files. The
//!   Review backfill can take a free library lock before a read. `search_meetings`,
//!   `search_utterances` and `list_action_items` page with the index's
//!   cursors (`page_size`, `cursor`); a semantic or hybrid page keeps the
//!   exact query vector its cursor is bound to, so the next page is ranked
//!   against the same bits. A continuation naming another mode than the
//!   one its cursor was issued for is `cursor_mismatch`; one naming none
//!   continues in that mode.
//! - Writes go through core `ops` inside one [`Library::write_checked`],
//!   with a writable index opened inside that transaction: a request
//!   cancelled while it waited for the library lock is refused once the
//!   lock is held, before anything changes. A forget removes cached photos
//!   in the admitted library write, which finishes even if the request is
//!   cancelled or its connection ends. The other
//!   follow-ups of a committed write (search vectors, retention, the speaker
//!   recheck) run even when the request is cancelled meanwhile; what they
//!   catch up on stays pending durably if the connection ends first.
//! - Requests run concurrently. Command dispatch runs on the thread that
//!   called [`serve`] while retention runs serially on its own scoped worker
//!   behind a bounded queue of four so slow retention never stalls commands;
//!   searches and vector refreshes use the shared secrets and model
//!   [`ExecutionContext`] on blocking threads, so they never wait behind it.
//! - A client's `notifications/cancelled` cancels only that request: queued
//!   work it owned is never started, its later phases never run and its
//!   answer is dropped. A request carrying `_meta.progressToken` gets
//!   `notifications/progress` as each real phase starts (never a completion:
//!   the answer is that).
//! - Failures are tool errors whose text starts with the stable error code;
//!   their structured content is the CLI's `{"error":{"code","message"}}`.
//! - `[mcp] enabled = false` in `config.toml` refuses startup and, re-read
//!   on every tool call and resource read, a running server's requests
//!   (`mcp_disabled`), before the library is touched.
//! - `[mcp] tools` ([`catalog`]) chooses the tools listed and callable; a
//!   call outside it is refused (`tool_not_enabled`) before its handler, and
//!   the transcript resource needs `get_meeting` and `get_transcript`. Each
//!   session re-reads it every [`TOOLS_POLL`] and sends
//!   `notifications/tools/list_changed` when the served set changes.
//! - stdout carries the protocol only; tracing goes to stderr.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use broscribe_core::config::Config;
use broscribe_core::index::{
    CURSOR_MISMATCH, CursorRequest, GeneratedKind, Index, MAX_PAGE_SIZE, MeetingHit, PageCursor,
    QueryVector, SearchHit, SearchMode, SearchQuery,
};
use broscribe_core::manual_actions::{self, ActionKey};
use broscribe_core::ops;
use broscribe_core::publication::RetentionTarget;
use broscribe_core::render::{self, PeopleLookup};
use broscribe_core::schema::Meeting;
use broscribe_core::transcript::{self, TranscriptFilter};
use broscribe_core::translation;
use broscribe_core::{Error, Library, MeetingId, Result};
use broscribe_models::ExecutionContext;
use broscribe_pipeline::retention::RetentionReport;
use broscribe_pipeline::vectors::{SearchPublication, indexed_publications};
use broscribe_pipeline::{retention, vectors};
use broscribe_platform::{ResolvedPaths, SecretStore, resolve_paths};
use chrono::{DateTime, Utc};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ListResourceTemplatesResult,
    PaginatedRequestParams, ProgressNotificationParam, ProgressToken, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, ResourceContents, ResourceTemplate,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{
    ErrorData, Peer, RoleServer, ServerHandler, ServiceExt, tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::Deps;
use crate::cmd::diagnostics::{self, DiagnosticsReport};
use crate::cmd::{actions, meeting_id, speaker_id};
use crate::query::{self, ActionFilters, DecisionFilters};

pub(crate) mod catalog;
mod commands;

/// Results returned when a search names no limit.
const DEFAULT_LIMIT: usize = 20;
/// Capacity of each [`Deps`] worker queue (`commands` and `retention`);
/// a full queue makes the next request wait (cancellably), never grow it.
const WORKER_QUEUE: usize = 4;
/// Query vectors kept for continuing semantic and hybrid pages.
const QUERY_VECTORS: usize = 32;
/// Error code of a request the client cancelled.
const CANCELLED: &str = "cancelled";
const URI_PREFIX: &str = "meeting://";
const URI_SUFFIX: &str = "/transcript.md";
const URI_TEMPLATE: &str = "meeting://{id}/transcript.md";
const MARKDOWN: &str = "text/markdown";
/// The tools whose data the transcript resource returns: the meeting's
/// metadata (`get_meeting`) and its transcript (`get_transcript`).
const RESOURCE_TOOLS: [&str; 2] = ["get_meeting", "get_transcript"];
/// Error code of a tool, or resource, outside `[mcp] tools`.
const TOOL_NOT_ENABLED: &str = "tool_not_enabled";
/// How often a session re-reads `[mcp]` to announce tool list changes.
const TOOLS_POLL: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 50 } else { 2_000 });

#[derive(Clone, Copy)]
pub(super) enum ServerRuntime {
    /// Production `broscribe mcp`: current-thread tokio runtime with the
    /// caller's environment-selector policy.
    Production(crate::EnvSelectors),
    /// In-process test `serve_on`: single-threaded tokio runtime and isolated
    /// `deps.paths` resolution (ignoring ambient `BROSCRIBE_*` env vars).
    Test,
}

impl ServerRuntime {
    fn build_tokio(self) -> std::io::Result<tokio::runtime::Runtime> {
        // MCP speaks single-stream JSON-RPC over stdio and offloads blocking
        // library/SQLite work to the blocking pool; a current-thread async
        // runtime avoids spawning one idle worker thread per CPU core.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    }

    pub(super) fn env_selectors(self) -> crate::EnvSelectors {
        match self {
            ServerRuntime::Production(selectors) => selectors,
            ServerRuntime::Test => crate::EnvSelectors::Ignore,
        }
    }

    /// The folders of the admitted profile `data_dir`, with its own cache.
    fn resolve_paths(self, deps: &Deps, data_dir: &Path) -> Result<ResolvedPaths> {
        let mut paths = match self.env_selectors() {
            crate::EnvSelectors::Process => resolve_paths(deps.paths.as_ref()),
            crate::EnvSelectors::Ignore => {
                broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None)
            }
        }?;
        paths.data_dir = data_dir.to_owned();
        paths.cache_dir = broscribe_core::maintenance::profile_storage(data_dir, &paths.cache_dir);
        Ok(paths)
    }
}

pub(crate) fn serve_admitted(
    deps: &Deps,
    library: PathBuf,
    admission: &broscribe_core::maintenance::ModeLease,
    env_selectors: crate::EnvSelectors,
) -> Result<()> {
    init_tracing();
    serve_on_admitted(
        deps,
        library,
        admission,
        tokio::io::stdin(),
        tokio::io::stdout(),
        ServerRuntime::Production(env_selectors),
    )
}

/// [`serve`] over any byte stream pair (tests use an in-memory duplex).
/// Blocks until the client disconnects.
pub fn serve_on<R, W>(
    deps: &Deps,
    library: PathBuf,
    data_dir: PathBuf,
    reader: R,
    writer: W,
) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let admission = broscribe_core::maintenance::ModeLease::acquire_with_claims(
        &data_dir,
        broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
        Some(&deps.paths.profile_claims()),
    )?;
    serve_on_admitted(
        deps,
        library,
        &admission,
        reader,
        writer,
        ServerRuntime::Test,
    )
}

fn serve_on_admitted<R, W>(
    deps: &Deps,
    library: PathBuf,
    admission: &broscribe_core::maintenance::ModeLease,
    reader: R,
    writer: W,
    runtime_mode: ServerRuntime,
) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let data_dir = admission.data_dir().to_path_buf();
    // Refused before the library is opened.
    enabled_config(&data_dir)?;
    // Never creates a library: serving a folder that is not one is an error.
    let existing = Library::open_existing(library)?;
    let canonical = existing
        .root()
        .canonicalize()
        .map_err(|error| Error::io("resolving the BroScribe library", error))?;
    let lib = Library::open_existing(canonical)?;
    let (mut server, requests) = Server::new(deps, lib, data_dir);
    server.mode = admission.mode();
    server.profile_claims_error = admission.profile_claims_error();
    // run joins the protocol thread, whose runtime waits for blocking work.
    // The admission therefore also covers disconnected and queued jobs.
    run(deps, server, requests, reader, writer, runtime_mode)
}

/// Serves `server` over `reader`/`writer` on its own protocol thread while
/// this thread dispatches commands and a dedicated scoped worker drains
/// retention; returns once the client is gone and every worker has drained.
fn run<R, W>(
    deps: &Deps,
    mut server: Server,
    mut queues: WorkerQueues,
    reader: R,
    writer: W,
    runtime_mode: ServerRuntime,
) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    // Resolved once: a profile marker that later cannot be read must not
    // point a deletion at the default profile's cache.
    let paths = runtime_mode.resolve_paths(deps, &server.data_dir)?;
    server.lib = crate::library_on_profile(deps, &paths, server.lib);
    let retention_lib = server.lib.clone();
    #[cfg(test)]
    let retention_hook = server.hooks.retention.clone();
    #[cfg(test)]
    let commands_closed_hook = server.hooks.commands_closed.clone();
    let runtime = runtime_mode
        .build_tokio()
        .map_err(|e| Error::io("starting the MCP runtime", e))?;

    // Every sender lives in the server, so both queues close when it stops.
    // Command jobs and the single retention worker borrow the same platform
    // adapters and stay within the server's mode lease until fully drained.
    let protocol = std::thread::scope(|scope| -> Result<_> {
        let retention_paths = paths.clone();
        let mut retention_rx = queues.retention;
        std::thread::Builder::new()
            .name("broscribe-mcp-retention".into())
            .spawn_scoped(scope, move || {
                while let Some(job) = retention_rx.blocking_recv() {
                    #[cfg(test)]
                    if let Some(hook) = &retention_hook {
                        hook();
                    }
                    let result = retention::apply_targets(
                        &retention_lib,
                        &retention_paths.data_dir,
                        deps.process.as_ref(),
                        std::slice::from_ref(&job.target),
                        &retention_paths.cache_dir,
                    );
                    let _ = job.reply.send(result);
                }
            })
            .map_err(|e| Error::io("starting the MCP retention thread", e))?;

        let protocol = std::thread::Builder::new()
            .name("broscribe-mcp".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let text_models = Arc::clone(&server.text_models);
                    let wake = Arc::clone(&server.text_models.wake);
                    let evictor = tokio::spawn(async move {
                        loop {
                            match text_models.evict_if_idle() {
                                Some(at) => {
                                    tokio::select! {
                                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(at)) => {}
                                        _ = wake.notified() => {}
                                    }
                                }
                                None => wake.notified().await,
                            }
                        }
                    });
                    let result = async {
                        let service = server.serve((reader, writer)).await.map_err(|e| {
                            Error::Internal(format!("MCP initialisation failed: {e}"))
                        })?;
                        service
                            .waiting()
                            .await
                            .map_err(|e| Error::Internal(format!("MCP server stopped: {e}")))?;
                        Ok(())
                    }
                    .await;
                    evictor.abort();
                    result
                })
            })
            .map_err(|e| Error::io("starting the MCP thread", e))?;

        while let Some(mut job) = queues.commands.blocking_recv() {
            let reply = Arc::new(Mutex::new(job.reply.take()));
            let thread_reply = Arc::clone(&reply);
            let paths = paths.clone();
            if let Err(err) = std::thread::Builder::new()
                .name("broscribe-mcp-command".into())
                .spawn_scoped(scope, move || {
                    job.run_with_reply(deps, paths, runtime_mode, thread_reply)
                })
                && let Some(tx) = reply.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                let _ = tx.send(Err(Error::io("starting MCP command thread", err)));
            }
        }
        #[cfg(test)]
        if let Some(hook) = &commands_closed_hook {
            hook();
        }
        Ok(protocol)
    })?;
    protocol
        .join()
        .map_err(|_| Error::Internal("the MCP thread panicked".into()))?
}

/// Tracing to stderr only (stdout carries the protocol); `RUST_LOG` filters,
/// default `warn`. Keeps a subscriber that is already installed.
fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();
}

/// Whether the request that owns some work was cancelled by the client (or
/// the client went away).
#[derive(Clone)]
pub(crate) struct Cancel(Arc<dyn Fn() -> bool + Send + Sync>);

impl Cancel {
    fn of(ctx: &RequestContext<RoleServer>) -> Self {
        let token = ctx.ct.clone();
        Self(Arc::new(move || token.is_cancelled()))
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        (self.0)()
    }

    /// `cancelled` once the request was cancelled.
    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    }
}

pub(crate) fn cancelled() -> Error {
    Error::Service {
        code: CANCELLED,
        message: "the client cancelled the request".into(),
    }
}

/// `work`, or `cancelled` as soon as the request is cancelled (the work's
/// answer is then dropped and its later phases never start).
async fn until_cancelled<T>(
    ctx: &RequestContext<RoleServer>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        () = ctx.ct.cancelled() => Err(cancelled()),
        result = work => result,
    }
}

/// `notifications/progress` for a request that asked for them
/// (`_meta.progressToken`): one as each real phase starts, `progress`
/// counting the phases finished before it, out of `total`.
struct Progress {
    peer: Peer<RoleServer>,
    token: Option<ProgressToken>,
    done: u32,
    total: u32,
}

impl Progress {
    fn of(ctx: &RequestContext<RoleServer>, total: u32) -> Self {
        Self {
            peer: ctx.peer.clone(),
            token: ctx.meta.get_progress_token(),
            done: 0,
            total,
        }
    }

    /// Reports that `phase` starts. The text is fixed: never a name, a
    /// query or transcript text.
    async fn phase(&mut self, phase: &'static str) {
        self.notify(f64::from(self.done), f64::from(self.total), phase)
            .await;
        self.done += 1;
    }

    async fn notify(&self, done: f64, total: f64, message: &'static str) {
        let Some(token) = self.token.clone() else {
            return;
        };
        let param = ProgressNotificationParam::new(token, done)
            .with_total(total)
            .with_message(message);
        if let Err(e) = self.peer.notify_progress(param).await {
            tracing::debug!("progress not delivered: {e}");
        }
    }
}

/// Retention after a committed naming (its follow-up, whatever happens to
/// the request).
struct RetentionJob {
    target: RetentionTarget,
    reply: oneshot::Sender<Result<RetentionReport>>,
}

/// Separate bounded queues so slow retention cannot stall command dispatch.
struct WorkerQueues {
    commands: mpsc::Receiver<Box<commands::CommandJob>>,
    retention: mpsc::Receiver<RetentionJob>,
}

/// The query vector and fused ranking a semantic or hybrid page was ranked
/// with, kept under the cursor of the page after it.
#[derive(Clone)]
struct KeptVector {
    mode: SearchMode,
    vector: QueryVector,
    note: Option<String>,
    ranking: Option<Arc<broscribe_core::index::FusedRanking>>,
}

/// The last [`QUERY_VECTORS`] kept vectors, oldest dropped first. Without
/// one (evicted, or a cursor of another server) the query is embedded again
/// and the index refuses a vector that differs (`cursor_mismatch`).
#[derive(Default)]
struct QueryVectors(Mutex<VecDeque<(PageCursor, KeptVector)>>);

impl QueryVectors {
    fn get(&self, cursor: &PageCursor, model: &str) -> Option<KeptVector> {
        let kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        kept.iter()
            .find(|(c, k)| c == cursor && k.vector.model == model)
            .map(|(_, k)| k.clone())
    }

    fn keep(&self, cursor: PageCursor, vector: KeptVector) {
        let mut kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if kept.iter().any(|(c, _)| *c == cursor) {
            return;
        }
        if kept.len() == QUERY_VECTORS {
            kept.pop_front();
        }
        kept.push_back((cursor, vector));
    }
}

// ---- parameters ----

/// Filters shared by both searches.
#[derive(Debug, Default, Deserialize, JsonSchema)]
struct SearchFilters {
    /// Match all words (case/accent-insensitive); omit to list all.
    #[serde(default)]
    query: Option<String>,
    /// Person ID/name/alias/email.
    #[serde(default)]
    person: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    /// Enrichment topic.
    #[serde(default)]
    topic: Option<String>,
    /// App ID (e.g. zoom).
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    source: Option<crate::cli::MeetingSourceArg>,
    /// Filter by unresolved voices.
    needs_names: Option<bool>,
    /// Filter by saved summary.
    has_summary: Option<bool>,
    /// `30d`, `12h`, `2w`, `YYYY-MM-DD` or RFC 3339.
    #[serde(default)]
    since: Option<String>,
    /// End bound (date includes that day).
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct SearchMeetingsParams {
    /// Unranked date order (default newest).
    #[serde(default)]
    order: Option<crate::cli::MeetingOrderArg>,
    #[serde(flatten)]
    filters: SearchFilters,
}

/// Records that a rejected key appeared in the JSON object, even when its value is `null`.
fn deserialize_present_flag<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ = serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(true)
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchUtterancesParams {
    #[serde(flatten)]
    filters: SearchFilters,
    #[serde(default)]
    meeting_id: Option<String>,
    /// Ranking mode (omit for auto: hybrid if vectors exist, else keyword).
    #[serde(default)]
    mode: Option<SearchModeParam>,
    /// Rejected in `prepare_search` so stale callers do not silently get newest-first hits.
    #[serde(default, deserialize_with = "deserialize_present_flag")]
    #[schemars(skip)]
    order: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SearchModeParam {
    Keyword,
    Semantic,
    Hybrid,
}

impl From<SearchModeParam> for SearchMode {
    fn from(value: SearchModeParam) -> Self {
        match value {
            SearchModeParam::Keyword => Self::Keyword,
            SearchModeParam::Semantic => Self::Semantic,
            SearchModeParam::Hybrid => Self::Hybrid,
        }
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct ActionItemsParams {
    source: Option<crate::cli::ActionSourceArg>,
    /// `me` or person ID/name/alias/email.
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    status: Option<crate::cli::ActionStatusArg>,
    due: Option<crate::cli::DueArg>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    meeting_id: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct DecisionsParams {
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    meeting_id: Option<String>,
    #[serde(default)]
    query: Option<String>,
    /// Max results, 1–500 (default 20).
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ActionStatusParams {
    meeting_id: Option<String>,
    action_id: String,
    status: crate::cli::ActionStatusArg,
    expected: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MeetingParams {
    meeting_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FollowUpParams {
    meeting_id: String,
    #[serde(default)]
    to_participants: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PersonParams {
    /// Person ID/name/email.
    person: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ForgetParams {
    /// Person ID/name/alias/email.
    person: String,
    /// `true` to permanently delete; omit to preview.
    #[serde(default)]
    confirm: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct IdentityChecksParams {
    /// Person ID/name/email; omit for all profiles.
    person: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct KeepIdentificationParams {
    meeting_id: String,
    speaker_id: String,
    person_id: String,
    /// Evidence revision.
    revision: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct KeepSampleOutlierParams {
    /// Person ID/name/alias/email.
    person: String,
    /// From `recheck_identifications`.
    sample_id: String,
    /// Evidence revision.
    revision: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReopenIdentificationParams {
    /// Person ID/name/alias/email.
    person: String,
    /// With `speaker_id`.
    #[serde(default)]
    meeting_id: Option<String>,
    /// With `meeting_id` (`S1`, `S2`, …).
    #[serde(default)]
    speaker_id: Option<String>,
    /// Kept sample ID.
    #[serde(default)]
    sample_id: Option<String>,
    /// Reopen all kept checks for this person on active model.
    #[serde(default)]
    all: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RemoveVoiceSampleParams {
    /// Person ID/name/alias/email.
    person: String,
    /// From `list_person_samples` or `recheck_identifications`.
    sample_id: String,
    /// `true` to delete permanently; omit to preview.
    #[serde(default)]
    confirm: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SpeakerFenceParam {
    speaker_namespace: String,
    grouping_revision: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UnconfirmSpeakerParams {
    meeting_id: String,
    speaker_id: String,
    /// Expected confirmed person (ID/name/alias/email).
    #[serde(default)]
    person: Option<String>,
    /// From `get_meeting`.
    #[serde(default)]
    revision: Option<String>,
    /// Grouping fence from meeting/review read.
    #[serde(default)]
    fence: Option<SpeakerFenceParam>,
    /// `true` to drop confirmation and samples; omit to preview.
    #[serde(default)]
    confirm: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditPersonParams {
    person_id: String,
    name: Option<String>,
    #[serde(default)]
    add_emails: Vec<String>,
    #[serde(default)]
    remove_emails: Vec<String>,
    /// Replace full email list.
    emails: Option<Vec<String>>,
    /// Replace full alias list.
    aliases: Option<Vec<String>>,
    #[serde(default)]
    add_aliases: Vec<String>,
    #[serde(default)]
    remove_aliases: Vec<String>,
    company: Option<String>,
    role: Option<String>,
    notes: Option<String>,
    /// Field hashes from `get_person` for revision fencing.
    #[schemars(with = "Option<BTreeMap<String, String>>")]
    expected: Option<ops::PersonRevision>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AddPersonParams {
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    emails: Vec<String>,
    company: Option<String>,
    role: Option<String>,
    #[serde(default)]
    notes: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CheckReviewNoteParams {
    meeting_id: String,
    /// 1-based stored position from review notes.
    position: usize,
    /// Paired revision from the same response.
    revision: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddActionParams {
    text: String,
    owner: Option<String>,
    due: Option<String>,
    meeting_id: Option<String>,
    /// Start of its transcript line.
    at_s: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditActionParams {
    meeting_id: Option<String>,
    action_id: String,
    text: Option<String>,
    link_meeting_id: Option<String>,
    #[serde(default)]
    clear_meeting: bool,
    expected: Option<String>,
    /// Local person ID.
    owner: Option<String>,
    #[serde(default)]
    clear_owner: bool,
    /// `YYYY-MM-DD`
    due: Option<String>,
    #[serde(default)]
    clear_due: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteActionParams {
    action_id: String,
    expected: Option<String>,
    #[serde(default)]
    confirm: bool,
}

fn action_due(due: Option<&str>) -> Result<Option<chrono::NaiveDate>> {
    due.map(str::parse)
        .transpose()
        .map_err(|_| Error::InvalidInput("expected due date in YYYY-MM-DD form".into()))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CancelGenerationParams {
    job_id: String,
    /// Run token from queue receipt or status.
    run: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RestoreGenerationParams {
    meeting_id: String,
    /// Omit to restore summary.
    template_id: Option<String>,
    /// RFC 3339 `created_at` of displayed result.
    expected: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TranscriptFormatParam {
    #[default]
    Json,
    Text,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TranscriptParams {
    meeting_id: String,
    /// Speaker ID (`S2`), person or shown label (`Voice 2`, `Overlapping speech`).
    #[serde(default)]
    speaker: Option<String>,
    /// Include lines ending after this time (hh:mm:ss, mm:ss, or seconds).
    #[serde(default)]
    from: Option<String>,
    /// Include lines starting before this time.
    #[serde(default)]
    to: Option<String>,
    /// 0-based utterance index for slicing.
    #[serde(default)]
    offset: Option<usize>,
    /// Max utterances (1–500; omit for all).
    #[serde(default)]
    #[schemars(range(min = 1, max = 500))]
    limit: Option<u32>,
    /// Include word timings, track, text_sha256 and original_text.
    #[serde(default)]
    include_words: bool,
    /// Stored translation to add (BCP-47, e.g. `pt-BR`).
    #[serde(default)]
    translation: Option<String>,
    /// `text`: compact `[hh:mm:ss] Name: text` lines.
    #[serde(default)]
    format: TranscriptFormatParam,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NameSpeakerParams {
    meeting_id: String,
    speaker_id: String,
    /// Person ID/email/name (new name creates person).
    person: String,
    /// From `get_meeting`.
    revision: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RejectSpeakerParams {
    meeting_id: String,
    speaker_id: String,
    /// Person ID/name/email; omit for current suggestion/auto assignment.
    #[serde(default)]
    person: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReviewListParams {
    /// List dismissed speakers instead of waiting queue.
    #[serde(default)]
    dismissed: bool,
    /// List only short voices.
    #[serde(default)]
    too_short: bool,
    /// Max rows.
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReviewDecisionParams {
    meeting_id: String,
    speaker_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct VoiceMatchesParams {
    meeting_id: String,
    speaker_id: String,
    /// Max matches, 1–10 (default 3).
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DuplicatesParams {
    meeting_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TagParams {
    meeting_id: String,
    #[serde(default)]
    add: Vec<String>,
    #[serde(default)]
    remove: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TitleParams {
    meeting_id: String,
    /// Single non-empty line.
    title: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DateParams {
    meeting_id: String,
    /// Local date/time or RFC 3339.
    date: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct LivePreviewParams {
    /// Session ID; omit for active recording.
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UndoLiveNameParams {
    meeting_id: String,
    speaker_id: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct ListTemplatesParams {
    /// Also list this meeting's stored results.
    #[serde(default)]
    meeting_id: Option<String>,
    /// Include instruction bodies (default true).
    #[serde(default)]
    include_body: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TemplateResultParams {
    meeting_id: String,
    /// From list_templates.
    template_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchGeneratedParams {
    /// All words must match (case/accent-insensitive).
    query: String,
    /// Max results, 1–500 (default 20).
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchSummariesParams {
    /// All words must match (case/accent-insensitive).
    query: String,
    /// Max results, 1–500 (default 20).
    #[serde(default)]
    limit: Option<u32>,
    /// Default summary.
    #[serde(default, rename = "in")]
    scope: Option<SummaryScope>,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SummaryScope {
    Summary,
    Note,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ExportParams {
    meeting_id: String,
    /// transcript, summary, decisions, actions, notes, template:<id>.
    #[serde(default)]
    include: Vec<String>,
    /// Off by default. Needs notes.
    include_saved_notes: Option<bool>,
    /// Timed notes and bookmarks (default true).
    include_timed_notes: Option<bool>,
    #[serde(default)]
    format: crate::cli::ExportFormatArg,
    /// Default true.
    #[serde(default)]
    timestamps: Option<bool>,
    /// Transcript translation tag (md, srt).
    translation: Option<String>,
}

// ---- results ----

/// A search hit with its offset as `hh:mm:ss`.
#[derive(Serialize)]
struct UtteranceHit {
    #[serde(flatten)]
    hit: SearchHit,
    at: String,
    transcript_uri: String,
}

impl UtteranceHit {
    fn of(hit: SearchHit) -> Self {
        Self {
            at: render::format_hms(hit.start),
            transcript_uri: transcript_uri(&hit.meeting_id),
            hit,
        }
    }
}

// ---- server ----

/// Cached local text embedding model for MCP semantic/hybrid searches,
/// avoiding reloading ONNX weights and re-parsing the 17 MB tokenizer on
/// every search call. Evicted after 5 minutes idle or when model files change.
const TEXT_MODEL_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

struct CachedTextModel {
    key: vectors::LocalTextModelKey,
    model: Arc<vectors::TextModel>,
    last_used: std::time::Instant,
}

pub(crate) struct TextModelCache {
    /// Holds the local model handle across `spec.load` (a fast doctor/size
    /// check; heavy ONNX initialization runs lazily on first embed inside the
    /// shared `Arc<TextModel>`), deduplicating concurrent cold calls.
    slot: Mutex<Option<CachedTextModel>>,
    ttl: std::time::Duration,
    wake: Arc<tokio::sync::Notify>,
}

impl Default for TextModelCache {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
            ttl: TEXT_MODEL_CACHE_TTL,
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl TextModelCache {
    /// Drops a cached model whose idle TTL has elapsed, returning the next
    /// expiry deadline if a live model remains cached.
    fn evict_if_idle(&self) -> Option<std::time::Instant> {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.as_ref()?;
        if entry.last_used.elapsed() >= self.ttl {
            *guard = None;
            None
        } else {
            Some(entry.last_used + self.ttl)
        }
    }

    fn clear(&self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn get_or_load_local(
        &self,
        key: &vectors::LocalTextModelKey,
        load: impl FnOnce() -> Result<vectors::TextModel>,
    ) -> Result<Arc<vectors::TextModel>> {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_mut()
            && cached.key == *key
            && cached.last_used.elapsed() < self.ttl
        {
            cached.last_used = std::time::Instant::now();
            return Ok(Arc::clone(&cached.model));
        }
        *guard = None;
        let loaded = Arc::new(load()?);
        if loaded.embedder().is_some() {
            *guard = Some(CachedTextModel {
                key: key.clone(),
                model: Arc::clone(&loaded),
                last_used: std::time::Instant::now(),
            });
            self.wake.notify_one();
        }
        Ok(loaded)
    }

    pub(crate) fn get_or_load(
        &self,
        config: &Config,
        data_dir: &Path,
        secrets: &dyn SecretStore,
        execution: &ExecutionContext,
    ) -> Result<Arc<vectors::TextModel>> {
        if let Some(spec) = vectors::resolve_local_text_model(config, data_dir) {
            return self.get_or_load_local(&spec.key, || spec.load(data_dir));
        }
        // Release any previously cached local model when semantic search is
        // turned off, switched to a remote provider, or unverified.
        self.clear();
        Ok(Arc::new(vectors::text_model(
            config, data_dir, secrets, execution,
        )?))
    }
}

/// Cached `(config_bytes, tool_set)` pair shared between `tools/list` and the
/// background tool-change watcher so both stay synchronized on the same bytes.
type ServedToolsSnapshot = (Option<Vec<u8>>, BTreeSet<&'static str>);

#[derive(Clone)]
struct Server {
    lib: Library,
    data_dir: PathBuf,
    mode: broscribe_core::maintenance::Mode,
    profile_claims_error: Option<&'static str>,
    /// API keys of enabled providers (remote text embedding).
    secrets: Arc<dyn SecretStore>,
    /// Containment and TLS trust of every model the server runs.
    execution: ExecutionContext,
    /// Bounded command-dispatch queue.
    commands: mpsc::Sender<Box<commands::CommandJob>>,
    /// Bounded queue of four for the single serialized retention worker.
    retention: mpsc::Sender<RetentionJob>,
    query_vectors: Arc<QueryVectors>,
    text_models: Arc<TextModelCache>,
    /// The wall clock relative date filters (`since 30d`) resolve against.
    clock: crate::WallClock,
    tool_router: ToolRouter<Self>,
    /// Set once this session's tool-list watcher runs.
    tools_watch: Arc<std::sync::atomic::AtomicBool>,
    /// Last `(config_bytes, tool_set)` served to this session or seen by its watcher.
    last_served_tools: Arc<Mutex<Option<ServedToolsSnapshot>>>,
    command_slots: Arc<tokio::sync::Semaphore>,
    write_slots: Arc<tokio::sync::Semaphore>,
    edit_history: Arc<Mutex<crate::cmd::identity_review::EditHistory>>,
    /// This server's test barriers in its write path.
    #[cfg(test)]
    hooks: Hooks,
}

/// Barriers a test sets on one server's write path.
#[cfg(test)]
#[derive(Clone, Default)]
struct Hooks {
    /// Called once a write passed its first cancellation check, before the
    /// enabled check and the library lock, or once an edit preview passed
    /// both, before it waits for the edit history.
    admitted: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called when a write's blocking work ended: its error code, if any.
    ended: Option<Arc<dyn Fn(Option<&'static str>) + Send + Sync>>,
    /// Called when the handler waiting for a write's blocking work is gone:
    /// it got the answer, or the server's teardown dropped it first.
    left: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called on the retention worker thread right before `apply_targets`.
    retention: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called once protocol teardown has dropped all senders and the command
    /// dispatch loop has exited, right before `thread::scope` joins workers.
    commands_closed: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Calls its hook when dropped.
#[cfg(test)]
struct OnDrop(Option<Arc<dyn Fn() + Send + Sync>>);

#[cfg(test)]
impl Drop for OnDrop {
    fn drop(&mut self) {
        if let Some(hook) = &self.0 {
            hook();
        }
    }
}

impl Server {
    /// A server on `lib`, and the receiving ends of its [`Deps`] worker queues.
    fn new(deps: &Deps, lib: Library, data_dir: PathBuf) -> (Self, WorkerQueues) {
        let (commands, commands_rx) = mpsc::channel(WORKER_QUEUE);
        let (retention, retention_rx) = mpsc::channel(WORKER_QUEUE);
        let server = Self {
            lib,
            data_dir,
            mode: broscribe_core::maintenance::Mode::Normal,
            profile_claims_error: None,
            secrets: Arc::clone(&deps.secrets),
            execution: deps.execution.clone(),
            commands,
            retention,
            query_vectors: Arc::default(),
            text_models: Arc::default(),
            clock: deps.clock.clone(),
            tool_router: Self::shared_router().clone(),
            tools_watch: Arc::default(),
            last_served_tools: Arc::default(),
            command_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            write_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            edit_history: Arc::default(),
            #[cfg(test)]
            hooks: Hooks::default(),
        };
        (
            server,
            WorkerQueues {
                commands: commands_rx,
                retention: retention_rx,
            },
        )
    }

    /// Starts this session's [`watch_served_tools`] once: from
    /// `notifications/initialized`, or the first `tools/list` of a session
    /// that has none.
    fn watch_tools(&self, peer: &Peer<RoleServer>) {
        if !self
            .tools_watch
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            tokio::spawn(watch_served_tools(
                self.data_dir.clone(),
                peer.clone(),
                Arc::clone(&self.last_served_tools),
            ));
        }
    }

    /// When a read asks: the instant its first page resolves relative dates
    /// at.
    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }
}

impl Server {
    /// Shared tool router built and compacted once per process instead of
    /// rebuilding all 198 JSON schemas on every server / catalog lookup.
    pub(crate) fn shared_router() -> &'static ToolRouter<Self> {
        static ROUTER: std::sync::OnceLock<ToolRouter<Server>> = std::sync::OnceLock::new();
        ROUTER.get_or_init(|| Self::read_tools() + Self::write_tools())
    }

    fn read_tools() -> ToolRouter<Self> {
        compact_router(Self::library_reads() + Self::command_reads() + Self::event_reads())
    }

    fn write_tools() -> ToolRouter<Self> {
        compact_router(Self::library_writes() + Self::command_writes() + Self::session_writes())
    }
}

impl Server {
    fn require_normal(&self) -> Result<()> {
        if self.mode == broscribe_core::maintenance::Mode::Maintenance {
            enabled_config(&self.data_dir)?;
            Err(crate::cmd::maintenance::denied())
        } else {
            Ok(())
        }
    }
}

#[tool_router(router = library_reads)]
impl Server {
    #[tool(description = "Find meetings by title, tags, participants or dates.")]
    async fn search_meetings(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SearchMeetingsParams>,
    ) -> CallToolResult {
        let now = self.now();
        let cancel = Cancel::of(&ctx);
        reply_value(
            self.gated(&ctx, move |lib, config| {
                let (page, at) = page_at(p.filters.page_size, p.filters.cursor.as_deref(), now)?;
                let mut q = search_query(&p.filters, None, page.is_some(), at)?;
                q.meeting_order = p.order.map(Into::into).unwrap_or_default();
                Index::try_upgrade_review_evidence(&lib, || cancel.check())?;
                let index = Index::open_unmigrated(lib.root())?.with_review_config(&config);
                let row = |hit: MeetingHit| {
                    let mut v = crate::to_value(&hit)?;
                    v["transcript_uri"] = transcript_uri(&hit.meeting_id).into();
                    Ok(v)
                };
                match page {
                    None => {
                        let results = index
                            .search_meetings(&q)?
                            .into_iter()
                            .map(row)
                            .collect::<Result<Vec<_>>>()?;
                        let mut out = serde_json::Map::new();
                        out.insert("results".into(), Value::Array(results));
                        Ok(Value::Object(out))
                    }
                    Some(page) => {
                        query::page_value("results", index.search_meetings_page(&q, &page)?, row)
                    }
                }
            })
            .await,
        )
    }

    #[tool(description = "Keyword, semantic or hybrid utterance search.")]
    async fn search_utterances(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SearchUtterancesParams>,
    ) -> CallToolResult {
        reply_value(self.search(&ctx, p).await)
    }

    #[tool(
        description = "Meeting metadata, summary text (enrichment.summary), tags, attendees, speakers, review notes and state."
    )]
    async fn get_meeting(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_local(&ctx, move |lib, _| {
                let meeting = lib.load_meeting_without_words(&meeting_id(&p.meeting_id)?)?;
                meeting_view(&meeting, &lib.people_lookup_for_meeting(&meeting)?)
            })
            .await,
        )
    }

    #[tool(description = "Preview unsent meeting drafts and open tasks. Excludes private notes.")]
    async fn preview_follow_up(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<FollowUpParams>,
    ) -> CallToolResult {
        use broscribe_core::follow_up::FollowUp;
        let now = self.now();
        reply_value(
            self.gated_local(&ctx, move |lib, _| {
                let meeting = lib.load_meeting_without_words(&meeting_id(&p.meeting_id)?)?;
                let people = lib.people_lookup_for_meeting(&meeting)?;
                let mut draft = FollowUp::from_meeting(&meeting, &people, now)?;
                if p.to_participants {
                    draft.address_to(FollowUp::participant_addresses(&lib, &meeting)?);
                }
                Ok(serde_json::json!(draft))
            })
            .await,
        )
    }

    #[tool(
        description = "Meeting summary/template jobs with job_id and run tokens for cancel_generation."
    )]
    async fn generation_status(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated(&ctx, move |lib, _| {
                generation_status(&lib, &meeting_id(&p.meeting_id)?)
            })
            .await,
        )
    }

    #[tool(description = "Ordered turns with speaker/person provenance and times.")]
    async fn get_transcript(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TranscriptParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_local(&ctx, move |lib, _| transcript(&lib, &p))
                .await,
        )
    }

    #[tool(
        description = "Profile, edit revision, voice sample counts (no vectors) and latest meetings first."
    )]
    async fn get_person(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PersonParams>,
    ) -> CallToolResult {
        reply(
            self.gated(&ctx, move |lib, _| {
                let person_id = crate::cmd::require_person_id(&lib, &p.person)?;
                ops::person_view(&lib, &Index::open_unmigrated(lib.root())?, &person_id)
            })
            .await,
        )
    }

    #[tool(description = "Manual and summary actions.")]
    async fn list_action_items(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ActionItemsParams>,
    ) -> CallToolResult {
        let now = self.now();
        reply_value(
            self.gated(&ctx, move |lib, _| {
                let (page, at) = page_at(p.page_size, p.cursor.as_deref(), now)?;
                let q = query::action_query(
                    &lib,
                    &ActionFilters {
                        source: p.source.map(Into::into),
                        owner: p.owner.as_deref(),
                        status: p.status.map(Into::into),
                        due: p.due,
                        since: p.since.as_deref(),
                        until: p.until.as_deref(),
                        meeting: p.meeting_id.as_deref(),
                        query: p.query.as_deref(),
                        limit: read_limit(p.limit, page.is_some())?,
                    },
                    at,
                )?;
                let index = Index::open_for_actions(&lib)?.with_json_enrichment_labels(true);
                let (_, value) = query::action_list(&lib, &index, &q, page.as_ref())?;
                Ok(value)
            })
            .await,
        )
    }

    #[tool(description = "Decisions filtered by topic, meeting, date or text.")]
    async fn list_decisions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DecisionsParams>,
    ) -> CallToolResult {
        let now = self.now();
        reply_value(
            self.gated(&ctx, move |lib, _| {
                let q = query::decision_query(
                    &DecisionFilters {
                        topic: p.topic.as_deref(),
                        since: p.since.as_deref(),
                        until: p.until.as_deref(),
                        meeting: p.meeting_id.as_deref(),
                        query: p.query.as_deref(),
                        limit: Some(limit(p.limit)?),
                    },
                    now,
                )?;
                let index = Index::open_readonly(lib.root())?.with_json_enrichment_labels(true);
                Ok(json!({ "decisions": index.list_decisions(&q)? }))
            })
            .await,
        )
    }

    #[tool(description = "Pending, dismissed or short-voice speaker reviews across meetings.")]
    async fn list_speaker_reviews(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReviewListParams>,
    ) -> CallToolResult {
        let cancel = Cancel::of(&ctx);
        let can_upgrade = self.mode == broscribe_core::maintenance::Mode::Normal;
        reply_value(
            self.gated_local(&ctx, move |lib, config| {
                if p.dismissed && p.too_short {
                    return Err(Error::InvalidInput("Choose dismissed or too_short.".into()));
                }
                if can_upgrade {
                    Index::try_upgrade_review_evidence(&lib, || cancel.check())?;
                }
                if p.dismissed {
                    let mut rows =
                        ops::dismissed_speakers_using(&lib, &mut ops::ReviewFiles::new(&lib))?;
                    let dismissed = rows.len();
                    rows.truncate(p.limit.unwrap_or(usize::MAX));
                    return Ok(json!({ "speakers": rows, "dismissed": dismissed }));
                }
                crate::to_value(&crate::cmd::review_listing(
                    &lib,
                    &config,
                    p.limit,
                    p.too_short,
                )?)
            })
            .await,
        )
    }

    #[tool(
        description = "Preview short voices and recordings eligible for deletion after dismissal."
    )]
    async fn preview_short_speaker_reviews(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let cancel = Cancel::of(&ctx);
        reply_value(
            self.gated(&ctx, move |lib, config| {
                Index::try_upgrade_review_evidence(&lib, || cancel.check())?;
                crate::to_value(&ops::preview_short_reviews(&lib, &config)?)
            })
            .await,
        )
    }

    #[tool(
        description = "Recurring voices, possible duplicate profiles and pending merges. Merge via CLI/app."
    )]
    async fn people_review(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        let cancel = Cancel::of(&ctx);
        let can_upgrade = self.mode == broscribe_core::maintenance::Mode::Normal;
        reply_value(
            self.gated_local(&ctx, move |lib, config| {
                if can_upgrade {
                    Index::try_upgrade_review_evidence(&lib, || cancel.check())?;
                }
                crate::cmd::identity_review::snapshot(&lib, &config)
            })
            .await,
        )
    }

    #[tool(
        description = "Closest stored voices for one meeting speaker (raw similarity, best first)."
    )]
    async fn speaker_voice_matches(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<VoiceMatchesParams>,
    ) -> CallToolResult {
        reply(
            self.gated(&ctx, move |lib, config| {
                crate::cmd::read::voice_matches(
                    &lib,
                    &config,
                    &p.meeting_id,
                    &p.speaker_id,
                    p.limit.map(|n| n as usize),
                )
            })
            .await,
        )
    }

    #[tool(
        description = "Check names and samples against independent library evidence. Returns mismatches, kept checks, outliers and saved_voices (samples that may hold other speech, without voice readings, single corrected lines and meeting-app samples)."
    )]
    async fn recheck_identifications(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<IdentityChecksParams>,
    ) -> CallToolResult {
        reply(
            self.gated(&ctx, move |lib, config| {
                crate::cmd::identity_checks::snapshot(&lib, &config, p.person.as_deref())
            })
            .await,
        )
    }

    #[tool(
        description = "Speaker pairs in a meeting that may be the same voice (merges stay in CLI/app)."
    )]
    async fn speaker_duplicates(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DuplicatesParams>,
    ) -> CallToolResult {
        reply(
            self.gated(&ctx, move |lib, config| {
                crate::cmd::read::speaker_duplicates(
                    &lib,
                    &config,
                    &p.meeting_id,
                    render::NameStyle::Json,
                )
            })
            .await,
        )
    }

    #[tool(description = "Templates and optional saved meeting results. Run via CLI/app.")]
    async fn list_templates(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ListTemplatesParams>,
    ) -> CallToolResult {
        let data_dir = self.data_dir.clone();
        reply_value(
            self.gated_local(&ctx, move |lib, config| {
                let meeting = p
                    .meeting_id
                    .as_deref()
                    .map(|m| lib.load_meeting_without_words(&meeting_id(m)?))
                    .transpose()?;
                let mut view = query::templates_view(&data_dir, &config, meeting.as_ref())?;
                if p.include_body == Some(false)
                    && let Some(rows) = view.get_mut("templates").and_then(Value::as_array_mut)
                {
                    for row in rows {
                        if let Some(obj) = row.as_object_mut() {
                            obj.remove("body");
                        }
                    }
                }
                Ok(view)
            })
            .await,
        )
    }

    #[tool(description = "Saved template Markdown, model metadata and staleness.")]
    async fn get_template_result(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TemplateResultParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_local(&ctx, move |lib, _| {
                query::template_result_view(&lib, &meeting_id(&p.meeting_id)?, &p.template_id)
            })
            .await,
        )
    }

    #[tool(
        description = "Keyword search of stored template results; get_template_result has the full text."
    )]
    async fn search_templates(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SearchGeneratedParams>,
    ) -> CallToolResult {
        self.search_generated(&ctx, &[GeneratedKind::Template], p)
            .await
    }

    #[tool(
        description = "Keyword search of meeting summaries (stale: out of date), or of recording notes and bookmarks; get_meeting has the full text."
    )]
    async fn search_summaries(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SearchSummariesParams>,
    ) -> CallToolResult {
        let kinds: &[_] = match p.scope {
            None | Some(SummaryScope::Summary) => &[GeneratedKind::Summary],
            Some(SummaryScope::Note) => &[GeneratedKind::Note, GeneratedKind::Bookmark],
        };
        let SearchSummariesParams { query, limit, .. } = p;
        self.search_generated(&ctx, kinds, SearchGeneratedParams { query, limit })
            .await
    }

    #[tool(
        description = "Export a meeting with current names and stale markers (srt: transcript cues)."
    )]
    async fn export_meeting(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ExportParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_local(&ctx, move |lib, _| {
                let doc = query::export_doc_with_notes_options(
                    &lib,
                    &meeting_id(&p.meeting_id)?,
                    &p.include,
                    p.format.into(),
                    p.timestamps.unwrap_or(true),
                    p.include_saved_notes.unwrap_or(false),
                    p.include_timed_notes,
                    p.translation.as_deref(),
                    None,
                )?;
                Ok(json!({
                    "content": doc.content,
                    "format": p.format,
                    "sections": doc.sections,
                    "omitted": doc.omitted,
                }))
            })
            .await,
        )
    }

    #[tool(
        description = "Provisional live turns for current or specified recording. Suggestions are not identities. Edit with attribute_live_turn."
    )]
    async fn get_live_preview(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<LivePreviewParams>,
    ) -> CallToolResult {
        let data_dir = self.data_dir.clone();
        reply_value(
            self.gated(&ctx, move |lib, _| {
                let (mut client, state) = agent_on_library(&data_dir, lib.root())?;
                let session_id = p
                    .session_id
                    .or_else(|| state.recording.map(|recording| recording.session_id))
                    .ok_or_else(|| {
                        Error::InvalidInput(
                            "no active recording. Supply session_id for a stopped recording".into(),
                        )
                    })?;
                client
                    .call(broscribe_ipc::Call::RecordLive { session_id })
                    .map_err(crate::cmd::daemon::call_error)
            })
            .await,
        )
    }

    #[tool(
        description = "Versions, library/queue/journal counts, agent health and platform capabilities; no private text, names or paths."
    )]
    async fn get_diagnostics(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        reply(self.diagnostics(&ctx).await)
    }
}

#[tool_router(router = library_writes)]
impl Server {
    #[tool(
        description = "Edit a profile. Empty strings clear company, role or notes. Returns an undo receipt."
    )]
    async fn edit_person(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EditPersonParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let id = broscribe_core::PersonId::parse(&p.person_id)?;
                let spec = ops::PersonEditSpec {
                    expected: p.expected,
                    name: p.name,
                    add_emails: p.add_emails,
                    remove_emails: p.remove_emails,
                    emails: p.emails,
                    aliases: p.aliases,
                    add_aliases: p.add_aliases,
                    remove_aliases: p.remove_aliases,
                    company: p.company,
                    role: p.role,
                    notes: p.notes,
                };
                let outcome = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| ops::edit_person(tx, index, &id, &spec),
                )?;
                Ok(json!(outcome))
            })
            .await,
        )
    }

    #[tool(description = "Keep a mismatched name, using the fields from recheck_identifications.")]
    async fn keep_identification(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<KeepIdentificationParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, config, cancel| {
                let decision = ops::IdentityCheckDecision {
                    meeting_id: meeting_id(&p.meeting_id)?,
                    speaker_id: speaker_id(&p.speaker_id)?,
                    person_id: broscribe_core::PersonId::parse(&p.person_id)?,
                    revision: p.revision,
                };
                lib.write_checked(
                    || cancel.check(),
                    |tx| ops::keep_identification(tx, &decision, &config),
                )?;
                Ok(json!({"kept": decision}))
            })
            .await,
        )
    }

    #[tool(description = "Keep a sample outlier or saved voice from recheck_identifications.")]
    async fn keep_sample_outlier(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<KeepSampleOutlierParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, config, cancel| {
                let decision = lib.write_checked(
                    || cancel.check(),
                    |tx| {
                        let person_id = crate::cmd::require_person_id(tx.library(), &p.person)?;
                        let decision = ops::SampleOutlierDecision {
                            person_id,
                            sample_id: p.sample_id,
                            revision: p.revision,
                        };
                        ops::keep_sample_outlier(tx, &decision, &config)?;
                        Ok(decision)
                    },
                )?;
                Ok(json!({"kept": decision}))
            })
            .await,
        )
    }

    #[tool(
        description = "Reopen only one of: a kept identification (meeting_id+speaker_id), a kept outlier (sample_id) or all kept checks (all: true)."
    )]
    async fn reopen_identification(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReopenIdentificationParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, config, cancel| {
                let outcome = crate::cmd::identity_checks::reopen_locked(
                    &lib,
                    &config,
                    &p.person,
                    p.meeting_id.as_deref(),
                    p.speaker_id.as_deref(),
                    p.sample_id.as_deref(),
                    p.all,
                    false,
                    || cancel.check(),
                )?;
                crate::to_value(&outcome)
            })
            .await,
        )
    }

    #[tool(description = "Preview or permanently remove a person's stored voice sample.")]
    async fn remove_voice_sample(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RemoveVoiceSampleParams>,
    ) -> CallToolResult {
        reply_value(self.remove_sample(&ctx, p).await)
    }

    #[tool(description = "Create a local profile without voice data.")]
    async fn add_person(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AddPersonParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let spec = ops::NewPersonSpec {
                    name: p.name,
                    aliases: p.aliases,
                    emails: p.emails,
                    company: p.company,
                    role: p.role,
                    notes: p.notes,
                };
                let person = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| ops::add_person(tx, index, &spec),
                )?;
                Ok(json!({ "person": person }))
            })
            .await,
        )
    }

    #[tool(description = "Mark a review note checked by stored position and revision.")]
    async fn check_review_note(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CheckReviewNoteParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let id = meeting_id(&p.meeting_id)?;
                ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| ops::dismiss_review_note(tx, index, &id, p.position, &p.revision),
                )?;
                Ok(json!({ "meeting_id": id, "checked": p.position }))
            })
            .await,
        )
    }

    #[tool(description = "Add a manual action. Owner is a person ID. Due is YYYY-MM-DD.")]
    async fn add_action_item(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AddActionParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let spec = manual_actions::Create {
                    text: p.text,
                    owner: p
                        .owner
                        .as_deref()
                        .map(broscribe_core::PersonId::parse)
                        .transpose()?,
                    due: action_due(p.due.as_deref())?,
                    meeting_id: p.meeting_id.as_deref().map(meeting_id).transpose()?,
                    at_s: p.at_s,
                };
                let item = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| manual_actions::create(tx, index, spec),
                )?;
                Ok(actions::manual_value(&item))
            })
            .await,
        )
    }

    #[tool(
        description = "Edit owner/due. Summary requires meeting_id. Manual (ma-…) omits it and also accepts text, link changes and expected revision."
    )]
    async fn edit_action(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EditActionParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let key = ActionKey::new(
                    p.meeting_id.as_deref().map(meeting_id).transpose()?,
                    p.action_id,
                )?;
                let edit = manual_actions::Edit {
                    text: p.text,
                    owner: p
                        .owner
                        .as_deref()
                        .map(broscribe_core::PersonId::parse)
                        .transpose()?,
                    clear_owner: p.clear_owner,
                    due: action_due(p.due.as_deref())?,
                    clear_due: p.clear_due,
                    meeting_id: p.link_meeting_id.as_deref().map(meeting_id).transpose()?,
                    clear_meeting: p.clear_meeting,
                    expected: p.expected,
                };
                actions::edit(&lib, || cancel.check(), key, edit)
            })
            .await,
        )
    }

    #[tool(
        description = "Preview manual deletion. To delete, pass confirm: true and the preview revision as expected."
    )]
    async fn delete_action_item(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DeleteActionParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let item = actions::delete(
                    &lib,
                    || cancel.check(),
                    &p.action_id,
                    p.confirm,
                    p.expected.as_deref(),
                )?;
                Ok(actions::delete_value(&item, p.confirm))
            })
            .await,
        )
    }

    #[tool(description = "Cancel a queued or running generation job.")]
    async fn cancel_generation(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CancelGenerationParams>,
    ) -> CallToolResult {
        let data_dir = self.data_dir.clone();
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                use broscribe_core::queue::{JobId, Queue, TRANSLATE_KIND};
                let id = JobId::parse(&p.job_id)?;
                lib.write_checked(
                    || cancel.check(),
                    |tx| {
                        let queue = Queue::open(tx.root())?;
                        if queue.get(&id)?.kind == TRANSLATE_KIND {
                            return Err(broscribe_core::Error::InvalidInput(
                                "translation jobs cannot be cancelled through MCP".into(),
                            ));
                        }
                        queue.cancel_generation(tx, &id, &p.run)
                    },
                )?;
                let _ = kick_library_agent(&data_dir, lib.root());
                Ok(json!({ "job_id": id, "run": p.run, "cancelled": true }))
            })
            .await,
        )
    }

    #[tool(description = "Restore the previous version of a summary or template result.")]
    async fn restore_generation(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RestoreGenerationParams>,
    ) -> CallToolResult {
        reply_value(self.gated_write(&ctx, move |lib, _, cancel| {
            let id = meeting_id(&p.meeting_id)?;
            let expected = chrono::DateTime::parse_from_rfc3339(&p.expected)
                .map_err(|_| Error::InvalidInput("expected result creation time in RFC 3339 form".into()))?;
            let created_at = broscribe_pipeline::enrich::restore_previous(
                &lib, &id, p.template_id.as_deref(), expected, || cancel.check(),
            )?;
            Ok(json!({ "meeting_id": id, "template_id": p.template_id, "created_at": created_at, "restored": true }))
        }).await)
    }

    #[tool(
        description = "Preview or permanently forget a person, their voiceprints, names and cached photos."
    )]
    async fn forget_person(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ForgetParams>,
    ) -> CallToolResult {
        reply_value(self.forget(&ctx, p, false).await)
    }

    #[tool(
        description = "Preview or permanently delete a person's voiceprints and enrollment audio, keeping names and transcripts."
    )]
    async fn forget_voice(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ForgetParams>,
    ) -> CallToolResult {
        reply_value(self.forget(&ctx, p, true).await)
    }

    #[tool(
        description = "Reject a speaker's suggested or auto-assigned person, who is not suggested again."
    )]
    async fn reject_speaker(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RejectSpeakerParams>,
    ) -> CallToolResult {
        reply_value(self.reject(&ctx, p).await)
    }

    #[tool(
        description = "Preview or remove a confirmed speaker assignment and its learned samples."
    )]
    async fn unconfirm_speaker(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<UnconfirmSpeakerParams>,
    ) -> CallToolResult {
        reply_value(self.unconfirm(&ctx, p).await)
    }

    #[tool(description = "Dismiss a speaker from the review queue without naming them.")]
    async fn dismiss_speaker_review(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReviewDecisionParams>,
    ) -> CallToolResult {
        reply_value(self.set_speaker_review_dismissed(&ctx, p, true).await)
    }

    #[tool(description = "Restore a dismissed speaker to the review queue.")]
    async fn restore_speaker_review(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReviewDecisionParams>,
    ) -> CallToolResult {
        reply_value(self.set_speaker_review_dismissed(&ctx, p, false).await)
    }

    #[tool(
        description = "Confirm who a speaker is; a new name creates the person. Queues voice learning (`get_queue_status`) and a recheck of others."
    )]
    async fn name_speaker(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NameSpeakerParams>,
    ) -> CallToolResult {
        reply_value(self.name(&ctx, p).await)
    }

    #[tool(
        description = "Undo a speaker name carried over from a live recording and remove its taught voice samples."
    )]
    async fn undo_live_speaker_name(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<UndoLiveNameParams>,
    ) -> CallToolResult {
        reply_value(self.undo_live_name(&ctx, p).await)
    }

    #[tool(description = "Add and remove meeting tags.")]
    async fn tag_meeting(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TagParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let id = meeting_id(&p.meeting_id)?;
                let tags = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| ops::tag(tx, index, &id, &p.add, &p.remove),
                )?;
                Ok(json!({ "meeting_id": id, "tags": tags }))
            })
            .await,
        )
    }

    #[tool(
        description = "Rename a meeting (preserved against calendar/window updates; also updates an active recording)."
    )]
    async fn set_meeting_title(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TitleParams>,
    ) -> CallToolResult {
        let data_dir = self.data_dir.clone();
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let id = meeting_id(&p.meeting_id)?;
                let title = crate::query::checked_title(&p.title)?;
                crate::cmd::lifecycle::set_title_checked(&lib, &data_dir, &id, &title, || {
                    cancel.check()
                })
            })
            .await,
        )
    }

    #[tool(
        description = "Correct when an imported meeting started. Its results become out of date. delete_after counts from the new date; a recording due at once is kept."
    )]
    async fn set_meeting_date(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DateParams>,
    ) -> CallToolResult {
        let data_dir = self.data_dir.clone();
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let id = meeting_id(&p.meeting_id)?;
                let start = crate::args::parse_start(&p.date)?;
                let out = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| ops::set_meeting_start(tx, index, &data_dir, &id, &start.into()),
                )?;
                crate::to_value(&out)
            })
            .await,
        )
    }

    #[tool(description = "Set status. Omit meeting_id for manual IDs (ma-…).")]
    async fn update_action_status(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ActionStatusParams>,
    ) -> CallToolResult {
        reply_value(
            self.gated_write(&ctx, move |lib, _, cancel| {
                let key = ActionKey::new(
                    p.meeting_id.as_deref().map(meeting_id).transpose()?,
                    p.action_id,
                )?;
                actions::set_status(
                    &lib,
                    || cancel.check(),
                    key,
                    p.status.into(),
                    p.expected.as_deref(),
                )
            })
            .await,
        )
    }
}

impl Server {
    /// Runs `f` on the library off the async threads with the current
    /// configuration, unless the request was cancelled before it started or
    /// `[mcp] enabled` (re-read now) refuses it.
    async fn gated<T: Send + 'static>(
        &self,
        ctx: &RequestContext<RoleServer>,
        f: impl FnOnce(Library, Arc<Config>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.require_normal()?;
        self.gated_local(ctx, f).await
    }

    /// Conservative allowlist: files/config only, no index or provider work.
    async fn gated_local<T: Send + 'static>(
        &self,
        ctx: &RequestContext<RoleServer>,
        f: impl FnOnce(Library, Arc<Config>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let lib = self.lib.clone();
        let data_dir = self.data_dir.clone();
        let cancel = Cancel::of(ctx);
        blocking(move || {
            cancel.check()?;
            let config = enabled_config(&data_dir)?;
            f(lib, config)
        })
        .await
    }

    /// Whole words only: an agent never leaves one unfinished.
    async fn search_generated(
        &self,
        ctx: &RequestContext<RoleServer>,
        kinds: &'static [GeneratedKind],
        p: SearchGeneratedParams,
    ) -> CallToolResult {
        reply_value(
            self.gated(ctx, move |lib, _| {
                let limit = limit(p.limit)?;
                let (hits, partial) =
                    query::generated_hits(&lib, kinds, Some(&p.query), false, limit)?;
                let mut value = json!({ "results": hits });
                if partial {
                    value["backfill_pending"] = json!(true);
                }
                Ok(value)
            })
            .await,
        )
    }

    /// [`Server::gated`] for a mutation: `f` also gets the request's
    /// [`Cancel`] and checks it again once the library lock is held, before
    /// its first durable change (`ops::with_index_checked`, the checked
    /// title), so a request cancelled while it waited for the lock changes
    /// nothing. Once admitted, `f` runs to its end even when the request is
    /// cancelled or its connection ends: the runtime then drops the handler
    /// waiting for it, never blocking work already started. What must follow
    /// a commit whatever happens to the connection belongs in `f`.
    async fn set_speaker_review_dismissed(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: ReviewDecisionParams,
        dismissed: bool,
    ) -> Result<Value> {
        self.gated_write(ctx, move |lib, _, cancel| {
            let meeting = meeting_id(&p.meeting_id)?;
            let speaker = speaker_id(&p.speaker_id)?;
            let outcome = ops::with_index_checked(
                &lib,
                || cancel.check(),
                |tx, index| {
                    let fence =
                        ops::SpeakerFence::of(&tx.library().load_meeting_without_words(&meeting)?);
                    let decide = if dismissed {
                        ops::dismiss_review
                    } else {
                        ops::restore_review
                    };
                    decide(tx, index, &meeting, speaker, &fence)
                },
            )?;
            crate::to_value(&outcome)
        })
        .await
    }

    async fn gated_write<T: Send + 'static>(
        &self,
        ctx: &RequestContext<RoleServer>,
        f: impl FnOnce(Library, Arc<Config>, Cancel) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.require_normal()?;
        let lib = self.lib.clone();
        let data_dir = self.data_dir.clone();
        let cancel = Cancel::of(ctx);
        #[cfg(test)]
        let hooks = self.hooks.clone();
        #[cfg(test)]
        let _waiting = OnDrop(hooks.left.clone());
        blocking(move || {
            cancel.check()?;
            #[cfg(test)]
            if let Some(admitted) = &hooks.admitted {
                admitted();
            }
            let result = enabled_config(&data_dir).and_then(|config| f(lib, config, cancel));
            #[cfg(test)]
            if let Some(ended) = &hooks.ended {
                ended(result.as_ref().err().map(Error::code));
            }
            result
        })
        .await
    }

    /// `get_diagnostics` in two phases, each off the async threads behind
    /// the enabled check: the library, journal and model metadata, then the
    /// agent's answer and the capability probes. A cancelled request never
    /// starts the next phase.
    async fn diagnostics(&self, ctx: &RequestContext<RoleServer>) -> Result<DiagnosticsReport> {
        let mut progress = Progress::of(ctx, 2);
        progress.phase("reading library metadata").await;
        let data_dir = self.data_dir.clone();
        let local = until_cancelled(
            ctx,
            self.gated(ctx, move |lib, config| {
                Ok(diagnostics::collect_local(
                    Some(lib.root()),
                    Ok(&config),
                    &data_dir,
                ))
            }),
        )
        .await?;
        progress.phase("asking BroScribe Agent").await;
        let data_dir = self.data_dir.clone();
        let profile_claims_error = self.profile_claims_error;
        until_cancelled(
            ctx,
            self.gated(ctx, move |_, _| {
                let agent = diagnostics::ask_agent(&data_dir);
                if agent
                    .error()
                    .is_some_and(|error| error.code() == broscribe_core::maintenance::ERROR_CODE)
                {
                    return Err(crate::cmd::maintenance::denied());
                }
                Ok(diagnostics::finish(local, &agent, profile_claims_error))
            }),
        )
        .await
    }

    /// `search_utterances` in two phases: preparing the query (the text
    /// model may embed it) and reading the index, which never starts once
    /// the request is cancelled.
    async fn search(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: SearchUtterancesParams,
    ) -> Result<Value> {
        let mut progress = Progress::of(ctx, 2);
        progress.phase("preparing the query").await;
        let secrets = Arc::clone(&self.secrets);
        let execution = self.execution.clone();
        let kept = Arc::clone(&self.query_vectors);
        let text_models = Arc::clone(&self.text_models);
        let data_dir = self.data_dir.clone();
        let now = self.now();
        let prepared = until_cancelled(
            ctx,
            self.gated(ctx, move |lib, config| {
                prepare_search(
                    &lib,
                    &config,
                    &data_dir,
                    secrets.as_ref(),
                    &execution,
                    &kept,
                    &text_models,
                    p,
                    now,
                )
            }),
        )
        .await?;
        progress.phase("reading the index").await;
        let kept = Arc::clone(&self.query_vectors);
        let cancel = Cancel::of(ctx);
        until_cancelled(
            ctx,
            self.gated(ctx, move |lib, config| {
                Index::try_upgrade_review_evidence(&lib, || cancel.check())?;
                // Read the retained snapshot if the backfill was deferred.
                let index = Index::open_unmigrated(lib.root())?.with_review_config(&config);
                read_search(&index, &kept, prepared)
            }),
        )
        .await
    }

    async fn reject(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: RejectSpeakerParams,
    ) -> Result<Value> {
        let id = meeting_id(&p.meeting_id)?;
        let speaker = speaker_id(&p.speaker_id)?;
        let meeting = id.clone();
        let (outcome, search_config) = self
            .gated_write(ctx, move |lib, config, cancel| {
                let model = &config.profile.speaker_embedding;
                let outcome = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| {
                        ops::reject_suggestion(
                            tx,
                            index,
                            &meeting,
                            speaker,
                            p.person.as_deref(),
                            model,
                            config.thresholds(model).as_ref(),
                        )
                    },
                )?;
                Ok((outcome, config))
            })
            .await?;
        let value = crate::to_value(&outcome)?;
        self.finish_speaker_mutation(&id, value, outcome.retention, search_config)
            .await
    }

    async fn unconfirm(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: UnconfirmSpeakerParams,
    ) -> Result<Value> {
        let id = meeting_id(&p.meeting_id)?;
        let speaker = speaker_id(&p.speaker_id)?;
        let fence = p.fence.map(|f| ops::SpeakerFence {
            speaker_namespace: f.speaker_namespace,
            grouping_revision: f.grouping_revision,
        });
        if !p.confirm {
            let meeting = id.clone();
            return self
                .gated(ctx, move |lib, _| {
                    let preview = ops::check_unconfirm_request(
                        &lib,
                        &meeting,
                        speaker,
                        p.person.as_deref(),
                        fence.as_ref(),
                        p.revision.as_deref(),
                    )?;
                    let mut value = crate::to_value(&preview)?;
                    value["preview"] = json!(true);
                    Ok(value)
                })
                .await;
        }
        let meeting = id.clone();
        let (outcome, search_config) = self
            .gated_write(ctx, move |lib, config, cancel| {
                let model = &config.profile.speaker_embedding;
                let outcome = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| {
                        ops::unconfirm_speaker_checked(
                            tx,
                            index,
                            &meeting,
                            speaker,
                            p.person.as_deref(),
                            fence.as_ref(),
                            p.revision.as_deref(),
                            model,
                            config.thresholds(model).as_ref(),
                        )
                    },
                )?;
                Ok((outcome, config))
            })
            .await?;
        let value = crate::to_value(&outcome)?;
        self.finish_speaker_mutation(&id, value, outcome.retention, search_config)
            .await
    }

    async fn finish_speaker_mutation(
        &self,
        id: &MeetingId,
        mut value: Value,
        retention: Option<RetentionTarget>,
        search_config: Arc<Config>,
    ) -> Result<Value> {
        value["meeting_id"] = json!(id);
        self.after_identity(retention, search_config, &mut value)
            .await?;
        self.kick_agent().await;
        Ok(value)
    }

    async fn remove_sample(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: RemoveVoiceSampleParams,
    ) -> Result<Value> {
        if !p.confirm {
            return self
                .gated(ctx, move |lib, _| {
                    crate::cmd::identity_checks::remove_sample_preview(
                        &lib,
                        &p.person,
                        &p.sample_id,
                    )
                })
                .await;
        }
        let outcome = self
            .gated_write(ctx, move |lib, _, cancel| {
                lib.write_checked(
                    || cancel.check(),
                    |tx| {
                        let person_id = crate::cmd::require_person_id(tx.library(), &p.person)?;
                        ops::remove_voice_sample(tx, &person_id, &p.sample_id)
                    },
                )
            })
            .await?;
        self.kick_agent().await;
        crate::to_value(&outcome)
    }

    /// Forgets a person and their cached photos in one admitted write.
    /// Then the windows the forget changed are embedded
    /// (`vectors_error`) and the speaker recheck it requested is kicked; if
    /// the connection ends first, those windows stay pending in the index and
    /// the recheck stays queued.
    async fn forget(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: ForgetParams,
        voice_only: bool,
    ) -> Result<Value> {
        self.require_normal()?;
        let data_dir = self.data_dir.clone();
        if !p.confirm {
            return self
                .gated(ctx, move |lib, _| {
                    crate::cmd::forget_preview(&lib, &data_dir, &p.person, voice_only)
                })
                .await;
        }
        let mut progress = Progress::of(ctx, 2);
        progress
            .phase(if voice_only {
                "forgetting the voice"
            } else {
                "forgetting the person and purging cached photos"
            })
            .await;
        let (outcome, publications, search_config) = self
            .gated_write(ctx, move |lib, config, cancel| {
                broscribe_integrations::with_forget(
                    &lib,
                    &data_dir,
                    broscribe_integrations::ForgetSubject::Reference(&p.person),
                    voice_only,
                    || cancel.check(),
                    |tx, index, outcome| {
                        let publications =
                            indexed_publications(tx, index, &outcome.meetings_changed)?;
                        Ok((outcome, publications, config))
                    },
                )
            })
            .await?;
        // Committed: what follows runs even if the request is cancelled.
        let mut value = broscribe_integrations::forget_result(&outcome, voice_only)?;
        progress.phase("updating search vectors").await;
        if !outcome.meetings_changed.is_empty()
            && let Some(code) = self.refresh_vectors(publications, search_config).await
        {
            value["vectors_error"] = code.into();
        }
        if !outcome.learning.is_empty() {
            value["agent_notified"] = self.kick_agent().await.into();
        }
        Ok(value)
    }

    /// Asks the running agent to run the speaker recheck core requested;
    /// `false` without an agent (the request stays queued for the next
    /// worker) or when it could not be reached.
    async fn kick_agent(&self) -> bool {
        let data_dir = self.data_dir.clone();
        let library = self.lib.root().to_owned();
        blocking(move || kick_library_agent(&data_dir, &library))
            .await
            .unwrap_or(false)
    }

    /// Embeds the published windows with the configured text model
    /// (a follow-up of a committed write), reusing the server's warm local
    /// text-model cache instead of reloading the ONNX model and 17 MB
    /// tokenizer on every write; returns the error code when that failed.
    async fn refresh_vectors(
        &self,
        publications: Vec<SearchPublication>,
        config: Arc<Config>,
    ) -> Option<&'static str> {
        let lib = self.lib.clone();
        let data_dir = self.data_dir.clone();
        let secrets = Arc::clone(&self.secrets);
        let execution = self.execution.clone();
        let text_models = Arc::clone(&self.text_models);
        let result = blocking(move || {
            vectors::refresh_publications_with(&lib, &publications, &config, &data_dir, || {
                text_models.get_or_load(&config, &data_dir, secrets.as_ref(), &execution)
            })
        })
        .await;
        result.err().map(|e| e.code())
    }

    /// Retention after a committed naming or rejection, on the dedicated
    /// single-thread retention worker.
    async fn retention(&self, target: RetentionTarget) -> Result<RetentionReport> {
        let (send, answer) = oneshot::channel();
        self.retention
            .send(RetentionJob {
                target,
                reply: send,
            })
            .await
            .map_err(|_| Error::Internal("the retention worker has stopped".into()))?;
        answer
            .await
            .map_err(|_| Error::Internal("the retention worker dropped the request".into()))?
    }

    async fn report_retention(&self, target: RetentionTarget, value: &mut Value) -> Result<()> {
        match self.retention(target).await {
            Ok(report) => value["retention"] = crate::to_value(&report)?,
            Err(error) => value["retention_error"] = error.code().into(),
        }
        Ok(())
    }

    /// Search and retention for the transcript a committed identity change
    /// published; failures are reported beside its result.
    async fn after_identity(
        &self,
        target: Option<RetentionTarget>,
        config: Arc<Config>,
        value: &mut Value,
    ) -> Result<()> {
        let Some(target) = target else {
            return Ok(());
        };
        if let Some(code) = self
            .refresh_vectors(vec![target.revision().clone()], config)
            .await
        {
            value["vectors_error"] = code.into();
        }
        self.report_retention(target, value).await
    }

    async fn undo_live_name(
        &self,
        ctx: &RequestContext<RoleServer>,
        p: UndoLiveNameParams,
    ) -> Result<Value> {
        let meeting = meeting_id(&p.meeting_id)?;
        let speaker = speaker_id(&p.speaker_id)?;
        let id = meeting.clone();
        let (undone, publication, search_config) = self
            .gated_write(ctx, move |lib, config, cancel| {
                let (undone, publication, _queued) = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| crate::cmd::undo_recording_name(tx, index, &id, speaker),
                )?;
                Ok((undone, publication, config))
            })
            .await?;
        let mut value = json!({"meeting_id": meeting, "speaker_id": speaker, "undone": undone});
        self.after_identity(publication.retention_target(), search_config, &mut value)
            .await?;
        value["agent_notified"] = self.kick_agent().await.into();
        Ok(value)
    }

    async fn name(&self, ctx: &RequestContext<RoleServer>, p: NameSpeakerParams) -> Result<Value> {
        self.require_normal()?;
        let mut progress = Progress::of(ctx, 2);
        let meeting = meeting_id(&p.meeting_id)?;
        let speaker = speaker_id(&p.speaker_id)?;

        // Core queues the voice samples and any search refresh in the same
        // write: nothing here waits for a model.
        progress.phase("saving the name").await;
        let (mut value, target) = self
            .gated_write(ctx, move |lib, config, cancel| {
                let model = &config.profile.speaker_embedding;
                let outcome = ops::with_index_checked(
                    &lib,
                    || cancel.check(),
                    |tx, index| {
                        if let Some(expected) = &p.revision {
                            let current = tx.load_meeting_without_segments(&meeting)?;
                            ops::check_speaker_revision(&current, speaker, expected)?;
                        }
                        ops::name_and_queue(tx, index, &meeting, speaker, &p.person, model)
                    },
                )?;
                let mut v = crate::to_value(&outcome)?;
                v["meeting_id"] = meeting.as_str().into();
                v["person_name"] = outcome.person_name.into();
                Ok((v, outcome.retention))
            })
            .await?;

        // Committed: what follows runs whatever happens to the request.
        progress.phase("applying retention").await;
        if let Some(target) = target {
            self.report_retention(target, &mut value).await?;
        }
        value["agent_notified"] = self.kick_agent().await.into();
        Ok(value)
    }
}

/// MCP maintenance permits only the same proven reads as the handlers.
fn maintenance_tool(request: &rmcp::model::CallToolRequestParams) -> bool {
    match request.name.as_ref() {
        "get_meeting"
        | "get_transcript"
        | "list_speaker_reviews"
        | "people_review"
        | "list_templates"
        | "get_template_result"
        | "export_meeting"
        | "preview_follow_up"
        | "get_about"
        | "get_version"
        | "get_maintenance_status"
        | "get_daemon_status"
        | "get_queue_status"
        | "list_activity"
        | "get_identity_status"
        | "show_meeting_record"
        | "find_transcript"
        | "get_template_definition" => true,
        "get_app_setting" => matches!(
            request
                .arguments
                .as_ref()
                .and_then(|args| args.get("setting"))
                .and_then(Value::as_str),
            Some(
                "open_at_login"
                    | "live_identity"
                    | "uncalibrated_me_suggestions"
                    | "visual_fallback"
                    | "browser_calls",
            )
        ),
        _ => false,
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::CallToolResponse, ErrorData> {
        // A name the router lacks gets the router's own answer.
        let name = request.name.to_string();
        let routed = self.tool_router.has_route(&name);
        let access = self
            .gated_local(&context, move |_, config| {
                Ok(!routed || catalog::is_enabled(&config, &name))
            })
            .await;
        match access {
            Err(error) => return Ok(reply_value(Err(error)).into()),
            Ok(false) => return Err(protocol_error(&tool_not_enabled(&request.name))),
            Ok(true) => {}
        }
        if !maintenance_tool(&request)
            && let Err(error) = self.require_normal()
        {
            return Ok(reply_value(Err(error)).into());
        }
        let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(call).await
    }

    /// Only the tools `[mcp] tools` selects (none while MCP is off), with
    /// the cache hints `#[tool_handler]` would give.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::ListToolsResult, ErrorData> {
        let data_dir = self.data_dir.clone();
        let (bytes, served) = blocking(move || served_tools_snapshot(&data_dir))
            .await
            .map_err(|e| protocol_error(&e))?;
        {
            let mut guard = self
                .last_served_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some((bytes, served.clone()));
        }
        self.watch_tools(&context.peer);
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools: served
                .iter()
                .filter_map(|name| self.tool_router.get(name).cloned())
                .collect(),
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(rmcp::model::CacheScope::Public),
        })
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        crate::shared_config_cache()
            .load_effective(&self.data_dir)
            .ok()
            .filter(|config| catalog::is_served(config, name))
            .and_then(|_| self.tool_router.get(name).cloned())
    }

    async fn on_initialized(&self, context: rmcp::service::NotificationContext<RoleServer>) {
        let data_dir = self.data_dir.clone();
        if let Ok(snapshot) = blocking(move || served_tools_snapshot(&data_dir)).await {
            let mut guard = self
                .last_served_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.get_or_insert(snapshot);
        }
        self.watch_tools(&context.peer);
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("broscribe", env!("CARGO_PKG_VERSION")))
        .with_instructions(
            "BroScribe. Meeting ID: m- + 6 hex digits. Speaker: S2. \
             For search_meetings, search_utterances and \
             list_action_items, use limit (default 20) or page_size (both 1–500). \
             Pages: revision, next_cursor. Reuse page_size with cursor=next_cursor. Restart on cursor_stale. \
             Live suggestions are provisional. Diagnostics: counts and capabilities. \
             CLI/app: meeting deletion, speaker merges, generation. \
             Long calls support progressToken and cancellation. \
             A cancelled call gets no answer: read back what it may have changed. \
             Cite meeting ID, offset and speaker. Transcript: meeting://<id>/transcript.md.",
        )
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, ErrorData> {
        let data_dir = self.data_dir.clone();
        let allowed = blocking(move || {
            let config = crate::shared_config_cache().load_effective(&data_dir)?;
            Ok(RESOURCE_TOOLS
                .iter()
                .all(|tool| catalog::is_served(&config, tool)))
        })
        .await
        .map_err(|e| protocol_error(&e))?;
        let templates = if allowed {
            vec![
                ResourceTemplate::new(URI_TEMPLATE, "meeting-transcript")
                    .with_title("Meeting transcript")
                    .with_description(
                        "The meeting's rendered meeting.md: frontmatter and transcript.",
                    )
                    .with_mime_type(MARKDOWN),
            ]
        } else {
            Vec::new()
        };
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, ErrorData> {
        let uri = request.uri;
        let read_uri = uri.clone();
        match self
            .gated_local(&context, move |lib, config| {
                if let Some(tool) = RESOURCE_TOOLS
                    .iter()
                    .find(|t| !catalog::is_enabled(&config, t))
                {
                    return Err(tool_not_enabled(tool));
                }
                read_transcript_resource(&lib, &read_uri)
            })
            .await
        {
            Ok(md) => Ok(ReadResourceResult::new(vec![
                ResourceContents::text(md, uri).with_mime_type(MARKDOWN),
            ])
            .into()),
            Err(e) => Err(protocol_error(&e)),
        }
    }
}

// ---- helpers ----

/// Fence commands and observations to the authenticated peer on this connection.
fn agent_on_library(
    data_dir: &Path,
    library: &Path,
) -> Result<(
    broscribe_platform_native::ipc::Client,
    broscribe_ipc::DaemonState,
)> {
    let mut client = crate::cmd::daemon::connect(data_dir, std::time::Duration::from_secs(5))?
        .ok_or_else(|| {
            Error::DaemonUnavailable(
                "BroScribe Agent isn't running; run `broscribe daemon start`".into(),
            )
        })?;
    let state = client
        .call(broscribe_ipc::Call::Status)
        .map_err(crate::cmd::daemon::call_error)?;
    let state = serde_json::from_value::<broscribe_ipc::DaemonState>(state)
        .map_err(|_| Error::Internal("BroScribe Agent returned an invalid state".into()))?;
    check_agent_library(library, &state)?;
    Ok((client, state))
}

pub(crate) fn check_agent_library(
    library: &Path,
    state: &broscribe_ipc::DaemonState,
) -> Result<()> {
    let reported = Path::new(&state.library);
    if !reported.is_absolute() || state.library.contains('\u{fffd}') {
        return Err(library_changed());
    }
    check_library_path(library, reported)
}

pub(crate) fn check_library_path(library: &Path, reported: &Path) -> Result<()> {
    let expected = library.canonicalize().ok();
    let advertised = reported.canonicalize().ok();
    if expected.is_none() || expected != advertised {
        return Err(library_changed());
    }
    Ok(())
}

fn library_changed() -> Error {
    Error::Service {
        code: "library_changed",
        message:
            "BroScribe Agent is using a different library. Reconnect to use the agent’s library."
                .into(),
    }
}

pub(crate) fn kick_library_agent(data_dir: &Path, library: &Path) -> Result<bool> {
    use broscribe_platform_native::ipc::{CancelToken, Endpoint};
    let client = match agent_on_library(data_dir, library) {
        Ok((client, _)) => client,
        Err(Error::DaemonUnavailable(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    client
        .call_connected_mutating(
            &Endpoint::new(data_dir),
            broscribe_ipc::Call::KickQueue,
            &CancelToken::new(),
        )
        .map_err(crate::cmd::daemon::call_error)?;
    Ok(true)
}

pub(crate) fn recording_call(ctx: &crate::Ctx<'_>, call: broscribe_ipc::Call) -> Result<Value> {
    use broscribe_platform_native::ipc::{CallError, CancelToken, Endpoint};

    let mut library = ctx.request_library.as_ref();
    if matches!(call, broscribe_ipc::Call::RecordDiscard { .. }) {
        library = library
            .or(ctx.library_flag.as_ref())
            .or(ctx.paths.library_from_env.as_ref());
    }
    let Some(library) = library else {
        return crate::cmd::daemon::required_call(ctx, call);
    };
    ctx.check_request_cancelled()?;
    let (mut client, state) = agent_on_library(ctx.data_dir(), library)?;
    ctx.check_request_cancelled()?;
    if matches!(call, broscribe_ipc::Call::Status) {
        return crate::to_value(&state);
    }
    let result = if call.is_mutating() {
        let endpoint = Endpoint::new(ctx.data_dir());
        let cancel = ctx
            .request_cancel
            .clone()
            .map(CancelToken::from_flag)
            .unwrap_or_default();
        client.call_connected_mutating(&endpoint, call, &cancel)
    } else {
        client.call(call)
    };
    result.map_err(|error| match error {
        CallError::NotSent(error) if error.kind() == std::io::ErrorKind::Interrupted => {
            Error::Service {
                code: "cancelled",
                message: "cancelled before the agent received the request".into(),
            }
        }
        other => crate::cmd::daemon::call_error(other),
    })
}

/// Runs blocking work (files, SQLite, the library lock) off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Internal(format!("MCP worker failed: {e}")))?
}

/// A tool result: the value as structured content, or a tool error.
fn reply<T: Serialize>(result: Result<T>) -> CallToolResult {
    match result.and_then(|v| crate::to_value(&v)) {
        Ok(v) => CallToolResult::structured(v),
        Err(e) => tool_error(&e),
    }
}

/// A tool result already materialized as JSON: passes the `Value` directly to
/// `CallToolResult::structured` without deep-cloning through `serde_json::to_value`.
fn reply_value(result: Result<Value>) -> CallToolResult {
    match result {
        Ok(v) => CallToolResult::structured(v),
        Err(e) => tool_error(&e),
    }
}

/// `<code>: <message>` as text, the CLI error envelope as structured content.
fn tool_error(e: &Error) -> CallToolResult {
    tracing::debug!(code = e.code(), "tool failed: {e}");
    let mut result = CallToolResult::error(vec![ContentBlock::text(format!("{}: {e}", e.code()))]);
    result.structured_content = Some(crate::error_envelope(e));
    result
}

/// A protocol error for resource reads, the code leading the message.
fn protocol_error(e: &Error) -> ErrorData {
    let message = format!("{}: {e}", e.code());
    let data = Some(crate::error_envelope(e));
    match e {
        Error::NotFound(_) => ErrorData::resource_not_found(message, data),
        Error::InvalidInput(_)
        | Error::Service {
            code: TOOL_NOT_ENABLED,
            ..
        } => ErrorData::invalid_params(message, data),
        _ => ErrorData::internal_error(message, data),
    }
}

fn transcript_uri(id: &MeetingId) -> String {
    format!("{URI_PREFIX}{id}{URI_SUFFIX}")
}

/// A tool, or the resource backed by it, outside `[mcp] tools`.
fn tool_not_enabled(tool: &str) -> Error {
    Error::Service {
        code: TOOL_NOT_ENABLED,
        message: format!(
            "{tool} is not among the tools agents can see; choose tools in Settings › AI tools \
             or with `broscribe mcp tools set`"
        ),
    }
}

/// The tools this server lists and accepts now (none while MCP is off), paired
/// with the exact `config.toml` bytes they were parsed from.
fn served_tools_snapshot(data_dir: &Path) -> Result<ServedToolsSnapshot> {
    let path = Config::path(data_dir);
    let bytes = Config::read_optional_bytes(&path).map_err(|e| Error::io_at(&path, e))?;
    let config = Config::parse_bytes(&path, bytes.as_deref())?;
    Ok((bytes, catalog::served(&config)))
}

/// Re-reads `[mcp]` every [`TOOLS_POLL`] while the session's transport is
/// open and sends `notifications/tools/list_changed` when the served set
/// changes. An unreadable config keeps the last set it read.
async fn watch_served_tools(
    data_dir: PathBuf,
    peer: Peer<RoleServer>,
    last: Arc<Mutex<Option<ServedToolsSnapshot>>>,
) {
    let config_path = Config::path(&data_dir);
    loop {
        #[cfg(test)]
        tests::TOOL_POLLS.lock().unwrap().push(data_dir.clone());
        tokio::time::sleep(TOOLS_POLL).await;
        if peer.is_transport_closed() {
            return;
        }
        let path = config_path.clone();
        let Ok(raw) = blocking(move || {
            Config::read_optional_bytes(&path).map_err(|e| Error::io_at(&path, e))
        })
        .await
        else {
            continue;
        };
        {
            let guard = last.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_bytes, _)) = guard.as_ref()
                && cached_bytes == &raw
            {
                continue;
            }
        }
        let Ok(now) =
            Config::parse_bytes(&config_path, raw.as_deref()).map(|cfg| catalog::served(&cfg))
        else {
            continue;
        };
        let changed = {
            let mut guard = last.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                None => {
                    *guard = Some((raw, now));
                    false
                }
                Some((_, prev)) if prev == &now => {
                    *guard = Some((raw, now));
                    false
                }
                Some(_) => {
                    *guard = Some((raw, now));
                    true
                }
            }
        };
        if changed && peer.notify_tool_list_changed().await.is_err() {
            return;
        }
    }
}

/// The current config, or `mcp_disabled` unless `[mcp] enabled = true`. Re-reads
/// the raw config bytes on every admission via the shared byte-validated
/// [`broscribe_core::config::ConfigCache`] (no reopen/TOCTOU), returning an
/// `Arc<Config>` to avoid `Config::clone` on cache hits.
pub(crate) fn enabled_config(data_dir: &Path) -> Result<Arc<Config>> {
    let config = crate::shared_config_cache().load_effective(data_dir)?;
    if config.mcp_enabled() {
        Ok(config)
    } else {
        Err(Error::McpDisabled(
            "`broscribe mcp enable` turns it on".into(),
        ))
    }
}

/// A result count: 1 to [`MAX_PAGE_SIZE`], [`DEFAULT_LIMIT`] when omitted.
fn limit(n: Option<u32>) -> Result<usize> {
    let Some(n) = n else {
        return Ok(DEFAULT_LIMIT);
    };
    usize::try_from(n)
        .ok()
        .filter(|n| (1..=MAX_PAGE_SIZE).contains(n))
        .ok_or_else(|| Error::InvalidInput(format!("limit must be 1 to {MAX_PAGE_SIZE}")))
}

/// The query limit of a read that may be paged: a page takes its size from
/// the request, so it has none (and `limit` is refused beside it).
fn read_limit(n: Option<u32>, paged: bool) -> Result<Option<usize>> {
    match (paged, n) {
        (false, n) => limit(n).map(Some),
        (true, None) => Ok(None),
        (true, Some(_)) => Err(Error::InvalidInput(
            "give limit or page_size, not both".into(),
        )),
    }
}

/// The page a read asks for at `now` (none without `page_size`) and the
/// instant its relative dates resolve at: `now` for a first page or an
/// unpaged read, the first page's anchor for a continuation, so every page
/// of one read has the same date window, whichever front end asks.
fn page_at(
    page_size: Option<u32>,
    cursor: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Option<CursorRequest>, DateTime<Utc>)> {
    // Lossless: `usize` has at least 32 bits on every target.
    let page = query::page_request(page_size.map(|n| n as usize), cursor, now)?;
    let at = query::resolve_at(page.as_ref(), now);
    Ok((page, at))
}

/// A search ready for the index: the query (with its mode and vector), the
/// page asked for and the note to report.
struct PreparedSearch {
    q: SearchQuery,
    page: Option<CursorRequest>,
    note: Option<String>,
    ranking: Option<Arc<broscribe_core::index::FusedRanking>>,
}

/// Parses the search, its relative dates resolved at `now` (a continuation:
/// at its first page's anchor), and settles its mode. A continued semantic
/// or hybrid page reuses the vector and mode its cursor was issued with
/// (when this server still keeps it and the configured text model is still
/// that one) when the request names that mode or none; naming another mode
/// is `cursor_mismatch`, as the index answers for a cursor it no longer
/// matches. Otherwise the configured text model embeds the text, with the
/// requesting call's [`ExecutionContext`].
#[allow(clippy::too_many_arguments)]
fn prepare_search(
    lib: &Library,
    config: &Config,
    data_dir: &Path,
    secrets: &dyn SecretStore,
    execution: &ExecutionContext,
    kept: &QueryVectors,
    text_models: &TextModelCache,
    p: SearchUtterancesParams,
    now: DateTime<Utc>,
) -> Result<PreparedSearch> {
    if p.order {
        return Err(Error::InvalidInput(
            "search_utterances does not support `order`; use `search_meetings` to order meetings by date"
                .into(),
        ));
    }
    let (page, at) = page_at(p.filters.page_size, p.filters.cursor.as_deref(), now)?;
    let mut q = search_query(&p.filters, p.meeting_id.as_deref(), page.is_some(), at)?;
    let requested = p.mode.map(Into::into);
    let (note, ranking) = if q.text.is_some() && requested != Some(SearchMode::Keyword) {
        let model = text_models.get_or_load(config, data_dir, secrets, execution)?;
        let reused = page
            .as_ref()
            .and_then(|page| page.after.as_ref())
            .zip(model.embedder())
            .and_then(|(cursor, embedder)| kept.get(cursor, embedder.model_key()));
        match reused {
            Some(k) if requested.is_some_and(|mode| mode != k.mode) => {
                return Err(Error::Service {
                    code: CURSOR_MISMATCH,
                    message: "this page cursor belongs to a search in another mode".into(),
                });
            }
            Some(k) => {
                q.mode = k.mode;
                q.query_vector = Some(k.vector);
                (k.note, k.ranking)
            }
            None => (
                vectors::prepare_search(lib, &model, &mut q, requested)?,
                None,
            ),
        }
    } else {
        q.mode = SearchMode::Keyword;
        (None, None)
    };
    Ok(PreparedSearch {
        q,
        page,
        note,
        ranking,
    })
}

fn read_search(index: &Index, kept: &QueryVectors, s: PreparedSearch) -> Result<Value> {
    let mut value = match &s.page {
        None => {
            let results: Vec<UtteranceHit> = index
                .search(&s.q)?
                .into_iter()
                .map(UtteranceHit::of)
                .collect();
            json!({ "results": results })
        }
        Some(page) => {
            let (page, fresh_ranking) =
                index.search_page_cached(&s.q, page, s.ranking.as_deref())?;
            if let (Some(cursor), Some(vector)) = (&page.next_cursor, &s.q.query_vector) {
                kept.keep(
                    cursor.clone(),
                    KeptVector {
                        mode: s.q.mode,
                        vector: vector.clone(),
                        note: s.note.clone(),
                        ranking: fresh_ranking.map(Arc::new).or(s.ranking),
                    },
                );
            }
            query::page_value("results", page, |hit| {
                crate::to_value(&UtteranceHit::of(hit))
            })?
        }
    };
    value["mode"] = crate::to_value(&s.q.mode)?;
    value["note"] = json!(s.note);
    Ok(value)
}

/// The [`SearchQuery`] of `search_meetings` and `search_utterances`, its
/// relative dates resolved at `at`.
fn search_query(
    f: &SearchFilters,
    meeting: Option<&str>,
    paged: bool,
    at: DateTime<Utc>,
) -> Result<SearchQuery> {
    query::search_query(
        &query::SearchFilters {
            query: f.query.as_deref(),
            person: f.person.as_deref(),
            tag: f.tag.as_deref(),
            topic: f.topic.as_deref(),
            app: f.app.as_deref(),
            source: f.source.map(Into::into),
            needs_names: f.needs_names,
            has_summary: f.has_summary,
            since: f.since.as_deref(),
            until: f.until.as_deref(),
            meeting,
            limit: read_limit(f.limit, paged)?,
        },
        at,
    )
}

fn generation_status(lib: &Library, id: &MeetingId) -> Result<Value> {
    use broscribe_core::queue::{ENRICH_KIND, Queue, TEMPLATE_KIND, job_refers_to};

    let meeting = lib.load_meeting_without_words(id)?;
    let mut jobs = Vec::new();
    let template_prefix = format!("{id}/");
    if let Some(queue) = Queue::open_existing(lib.root())? {
        let snapshot = queue.snapshot()?;
        let ranks = snapshot.ranks();
        for job in &snapshot.jobs {
            let template = match job.kind.as_str() {
                TEMPLATE_KIND => job.key.strip_prefix(&template_prefix),
                ENRICH_KIND => None,
                _ => continue,
            };
            if template.is_none() && !job_refers_to(job, &meeting) {
                continue;
            }
            jobs.push(json!({
                "job_id": job.id,
                "run": job.generation_run,
                "kind": job.kind,
                "template_id": job.input.get("template_id").and_then(Value::as_str).or(template),
                "state": job.state.as_str(),
                "attempts": job.attempts,
                "error": job.error,
                "jobs_ahead": ranks.get(&job.id).copied().unwrap_or(0),
                "created_at": job.created_at,
                "updated_at": job.updated_at,
            }));
        }
    }
    let mut out = json!({ "meeting_id": id });
    out["jobs"] = Value::Array(jobs);
    Ok(out)
}

fn meeting_view(m: &Meeting, people: &PeopleLookup) -> Result<Value> {
    let speakers: Vec<Value> = m
        .speakers
        .iter()
        .map(|s| {
            let suggestion = s.suggestion.as_ref();
            json!({
                "speaker_id": s.id.to_string(),
                "name": render::speaker_label_as(m, Some(s.id), people, render::NameStyle::Json),
                "person_id": s.named_person(),
                "assignment": s.assignment,
                "revision": ops::speaker_revision(m, s),
                "score": s.voice_score(s.score),
                "talk_s": s.talk_s,
                "merged_into": ops::is_grouped_member(m, s.id)
                    .then(|| ops::effective_speaker(m, s.id).to_string()),
                "review_dismissed": ops::review_dismissed(m, s.id),
                "suggested_person_id": suggestion.map(|g| &g.person_id),
                "suggested_name": suggestion.and_then(|g| people.display_name(&g.person_id)),
                "suggested_score": s.voice_score(suggestion.map(|g| g.score)),
                "live_promotion": s.live_promotion,
                "live_suggestion_lines": s.live_suggestion_lines,
                "identity_conflict": ops::visible_identity_conflict(m, s),
            })
        })
        .collect();
    let (review_note_positions, review_notes): (Vec<_>, Vec<_>) =
        ops::visible_review_notes(m, people).unzip();
    let review_note_revisions: Vec<_> = review_note_positions
        .iter()
        .zip(&review_notes)
        .map(|(position, note)| position.map(|_| ops::review_note_revision(note)))
        .collect();
    let mut out = json!({
        "meeting_id": m.id,
        "title": m.title,
        "started_at": m.started_at,
        "duration_s": m.duration_s,
        "source": m.source,
        "import_kind": m.import_kind,
        "app": m.app,
        "tags": m.effective_tags(),
        "languages": m.languages,
        "language_effective": m.language_effective,
        "participants": m.participants,
        "speaker_groups": m.speaker_groups,
        "not_same": m.not_same,
        "recording": m.recording.as_ref().map(|r| json!({ "state": r.state, "handling": r.handling })),
        "status": m.processing.status,
        "models": m.models,
        "review_notes": review_notes,
        "live_attributions": m.live_attributions,
        "review_note_positions": review_note_positions,
        "review_note_revisions": review_note_revisions,
        "enrichment": query::enrichment_view(m, people),
        "transcript_uri": transcript_uri(&m.id),
    });
    out["speakers"] = Value::Array(speakers);
    Ok(out)
}

/// Bounded cache of recently paginated transcripts in this MCP process,
/// invalidated strictly by the on-disk [`broscribe_core::cleanup::FileVersion`]
/// of `meeting.json` and every referenced `person.md` file.
const TRANSCRIPT_CACHE_MAX: usize = 4;

#[derive(Clone, PartialEq, Eq)]
struct TranscriptCacheKey {
    library_root: PathBuf,
    meeting_id: MeetingId,
    include_words: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PersonFileState {
    Missing,
    Regular(broscribe_core::cleanup::FileVersion),
}

struct TranscriptInputs {
    meeting: Meeting,
    people: PeopleLookup,
    prepared: transcript::PreparedTranscript,
    segments_by_id: std::collections::HashMap<u32, usize>,
}

impl TranscriptInputs {
    fn new(meeting: Meeting, people: PeopleLookup, include_words: bool) -> Self {
        let prepared = transcript::PreparedTranscript::new(&meeting);
        let mut segments_by_id = if include_words {
            std::collections::HashMap::with_capacity(meeting.segments.len())
        } else {
            std::collections::HashMap::new()
        };
        if include_words {
            for (idx, seg) in meeting.segments.iter().enumerate() {
                segments_by_id.entry(seg.id).or_insert(idx);
            }
        }
        Self {
            meeting,
            people,
            prepared,
            segments_by_id,
        }
    }
}

struct CachedTranscript {
    key: TranscriptCacheKey,
    meeting_dir: PathBuf,
    meeting_path: PathBuf,
    meeting_version: broscribe_core::cleanup::FileVersion,
    person_versions: Vec<(PathBuf, PersonFileState)>,
    inputs: Arc<TranscriptInputs>,
}

static TRANSCRIPT_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::VecDeque<Arc<CachedTranscript>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));

fn file_version_if_regular(path: &Path) -> Option<broscribe_core::cleanup::FileVersion> {
    if !broscribe_core::cleanup::regular_file(path).unwrap_or(false) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    broscribe_core::cleanup::FileVersion::from_file(&file).ok()
}

/// Returns `Some(Missing)` when `path` does not exist, `Some(Regular(v))`
/// when it is a regular file, and `None` for symlinks, directories, or I/O
/// errors (which must bypass caching rather than matching a missing sentinel).
fn person_file_state(path: &Path) -> Option<PersonFileState> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let file = std::fs::File::open(path).ok()?;
            Some(PersonFileState::Regular(
                broscribe_core::cleanup::FileVersion::from_file(&file).ok()?,
            ))
        }
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(PersonFileState::Missing),
        Err(_) => None,
    }
}

fn load_transcript_inputs(
    lib: &Library,
    id: &MeetingId,
    include_words: bool,
) -> Result<Arc<TranscriptInputs>> {
    let cache_key = std::fs::canonicalize(lib.root())
        .ok()
        .map(|library_root| TranscriptCacheKey {
            library_root,
            meeting_id: id.clone(),
            include_words,
        });

    if let Some(key) = &cache_key {
        let candidate = {
            let cache = TRANSCRIPT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            cache.iter().find(|entry| entry.key == *key).cloned()
        };
        // Validate folder selection, meeting.json and referenced person.md files
        // outside the global cache mutex.
        if let Some(entry) = candidate {
            let valid = lib
                .first_meeting_candidate_dir(id)
                .ok()
                .flatten()
                .as_deref()
                == Some(entry.meeting_dir.as_path())
                && file_version_if_regular(&entry.meeting_path) == Some(entry.meeting_version)
                && entry
                    .person_versions
                    .iter()
                    .all(|(path, state)| person_file_state(path) == Some(*state));
            let mut cache = TRANSCRIPT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if valid {
                if let Some(pos) = cache.iter().position(|e| Arc::ptr_eq(e, &entry)) {
                    let hit = cache.remove(pos).expect("index valid");
                    cache.push_front(hit);
                }
                return Ok(Arc::clone(&entry.inputs));
            }
            cache.retain(|e| !Arc::ptr_eq(e, &entry));
        }
    }

    // Single-read fast path: inspect the first candidate directory without
    // pre-parsing meeting.json, falling back to authoritative lookup when an
    // earlier candidate is unpublished, mismatched, or unreadable.
    let mut cacheable = None;
    let mut loaded = None;
    if let Some(key) = cache_key
        && let Some(dir) = lib.first_meeting_candidate_dir(id)?
    {
        let meeting_path = dir.join(broscribe_core::paths::MEETING_JSON);
        if let Some(meeting_version) = file_version_if_regular(&meeting_path)
            && let Some(meeting) = if include_words {
                lib.load_meeting_candidate(&dir)?
            } else {
                lib.load_meeting_candidate_without_words(&dir)?
            }
            && meeting.id == *id
        {
            cacheable = Some((key, dir, meeting_path, meeting_version));
            loaded = Some(meeting);
        }
    }

    let meeting = match loaded {
        Some(meeting) => meeting,
        None if include_words => lib.load_meeting(id)?,
        None => lib.load_meeting_without_words(id)?,
    };
    let referenced = Library::referenced_person_ids(&meeting);
    let person_versions: Option<Vec<(PathBuf, PersonFileState)>> =
        cacheable.as_ref().and_then(|_| {
            referenced
                .iter()
                .map(|pid| {
                    let path = lib.person_dir(pid).join(broscribe_core::paths::PERSON_MD);
                    person_file_state(&path).map(|state| (path, state))
                })
                .collect()
        });
    let people = lib.people_lookup_for_ids(referenced.iter())?;
    let inputs = Arc::new(TranscriptInputs::new(meeting, people, include_words));

    // Re-verify folder selection, `meeting.json` and every referenced
    // `person.md` did not change during the read before caching.
    if let (Some((key, dir, meeting_path, meeting_version)), Some(person_versions)) =
        (cacheable, person_versions)
        && lib
            .first_meeting_candidate_dir(id)
            .ok()
            .flatten()
            .as_deref()
            == Some(dir.as_path())
        && file_version_if_regular(&meeting_path) == Some(meeting_version)
        && person_versions
            .iter()
            .all(|(path, state)| person_file_state(path) == Some(*state))
    {
        let entry = Arc::new(CachedTranscript {
            key: key.clone(),
            meeting_dir: dir,
            meeting_path,
            meeting_version,
            person_versions,
            inputs: Arc::clone(&inputs),
        });
        let mut cache = TRANSCRIPT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|existing| existing.key != key);
        if cache.len() >= TRANSCRIPT_CACHE_MAX {
            cache.pop_back();
        }
        cache.push_front(entry);
    }
    Ok(inputs)
}

/// `get_transcript`: core's one transcript projection (order, shown
/// speaker, label, attribution and filters, as the CLI `transcript` reads
/// it), in MCP field names. When `offset` or `limit` is given, returns that
/// slice along with `total` (and `next_offset` when more utterances follow).
/// `format: "text"` returns the slice as the CLI prints it.
fn transcript(lib: &Library, p: &TranscriptParams) -> Result<Value> {
    let max_count = p.limit.map(|n| limit(Some(n))).transpose()?;
    let as_text = p.format == TranscriptFormatParam::Text;
    if as_text && p.include_words {
        return Err(Error::InvalidInput(
            "text format has no word detail: omit include_words or use json".into(),
        ));
    }
    let id = meeting_id(&p.meeting_id)?;
    let from_s = p
        .from
        .as_deref()
        .map(crate::args::parse_clock)
        .transpose()?;
    let to_s = p.to.as_deref().map(crate::args::parse_clock).transpose()?;
    let inputs = load_transcript_inputs(lib, &id, p.include_words)?;
    let TranscriptInputs {
        meeting,
        people,
        prepared,
        segments_by_id,
    } = inputs.as_ref();
    let filter = TranscriptFilter {
        who: p
            .speaker
            .as_deref()
            .map(|s| transcript::resolve_who_with(lib, meeting, people, Some(prepared), s))
            .transpose()?,
        from_s,
        to_s,
    };
    let (total, mut shown) = prepared.page(meeting, people, &filter, p.offset, max_count);
    let view = p
        .translation
        .as_deref()
        .map(|lang| translation::View::new(meeting, lang))
        .transpose()?;
    let page = query::TranscriptPage::new(total, p.offset, max_count);
    let mut out = json!({
        "meeting_id": meeting.id,
        "title": meeting.title,
        "started_at": meeting.started_at,
    });
    if let Some(view) = &view {
        out["translation"] = view.header(shown.iter().map(|s| s.segment_id));
    }
    page.describe(&mut out);
    if as_text {
        if let Some(view) = &view {
            crate::cmd::read::apply_translation(view, &mut shown, None);
        }
        let lines: Vec<String> = transcript::merge_lines(&shown)
            .iter()
            .map(|line| line.display(render::NameStyle::Plain))
            .collect();
        out["text"] = lines.join("\n").into();
        return Ok(out);
    }
    let utterances: Vec<Value> = shown
        .iter()
        .map(|s| {
            let mut u = json!({
                "meeting_id": meeting.id,
                "segment_id": s.segment_id,
                "speaker_id": s.speaker.map(|id| id.to_string()),
                "speaker": s.json_speaker_label(meeting, people),
                "start": s.start,
                "end": s.end,
                "at": render::format_hms(s.start),
                "text": s.text,
            });
            if let Some(original) = s.original_speaker {
                u["original_speaker_id"] = original.to_string().into();
            }
            if s.edited {
                u["edited"] = json!(true);
            }
            if p.include_words
                && let Some(&idx) = segments_by_id.get(&s.segment_id)
                && let Some(raw) = meeting.segments.get(idx)
            {
                crate::cmd::read::attach_word_fields(&mut u, s, raw);
            }
            query::provenance(s, &mut u);
            match view.as_ref().map(|v| v.line(s.segment_id)) {
                Some(translation::Line::Current(text)) => u["translation"] = json!(text),
                Some(translation::Line::Stale) => u["translation_stale"] = json!(true),
                Some(translation::Line::Blank) | None => {}
            }
            u
        })
        .collect();
    out["utterances"] = utterances.into();
    Ok(out)
}

/// Keep `tools/list` compact without changing validation, and populate each
/// tool's annotations from [`catalog`]. Drop redundant schema metadata and
/// empty property maps, fold string enums and inline single-use `$defs`
/// (preserving `SessionEdit`).
fn compact_router<S>(mut router: ToolRouter<S>) -> ToolRouter<S> {
    for (name, route) in &mut router.map {
        compact_input_schema(Arc::make_mut(&mut route.attr.input_schema));
        debug_assert!(
            route.attr.annotations.is_none(),
            "tool {name} must declare its access in mcp::catalog"
        );
        route.attr.annotations = catalog::annotations(name);
    }
    router
}

fn compact_input_schema(root: &mut rmcp::model::JsonObject) {
    root.remove("$schema");
    if root
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|p| p.is_empty())
    {
        root.remove("properties");
    }
    compact_schema_node(root);
    inline_single_use_defs(root);
}

fn is_numeric_schema_type(ty: &Value) -> bool {
    match ty {
        Value::String(s) => matches!(s.as_str(), "integer" | "number"),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|s| matches!(s, "integer" | "number")),
        _ => false,
    }
}

fn collect_string_enum_branches(branches: &[Value]) -> Option<Vec<Value>> {
    if branches.is_empty() {
        return None;
    }
    let mut values = Vec::new();
    for branch in branches {
        let obj = branch.as_object()?;
        if obj
            .get("type")
            .is_some_and(|ty| ty.as_str() != Some("string"))
        {
            return None;
        }
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "const" | "enum" | "description"))
        {
            return None;
        }
        if let Some(Value::String(s)) = obj.get("const") {
            values.push(Value::String(s.clone()));
        } else if let Some(Value::Array(arr)) = obj.get("enum")
            && arr.iter().all(Value::is_string)
        {
            values.extend(arr.iter().cloned());
        } else {
            return None;
        }
    }
    Some(values)
}

fn compact_schema_node(obj: &mut serde_json::Map<String, Value>) {
    if obj
        .get("default")
        .is_some_and(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty))
    {
        obj.remove("default");
    }
    if obj.get("type").is_some_and(is_numeric_schema_type)
        && obj.get("format").and_then(Value::as_str).is_some_and(|f| {
            matches!(
                f,
                "uint"
                    | "uint8"
                    | "uint16"
                    | "uint32"
                    | "uint64"
                    | "int"
                    | "int8"
                    | "int16"
                    | "int32"
                    | "int64"
                    | "float"
                    | "double"
            )
        })
    {
        obj.remove("format");
    }
    for map_key in ["properties", "$defs"] {
        if let Some(Value::Object(map)) = obj.get_mut(map_key) {
            for val in map.values_mut() {
                if let Some(sub) = val.as_object_mut() {
                    compact_schema_node(sub);
                }
            }
        }
    }
    for sub_key in ["items", "additionalProperties"] {
        if let Some(Value::Object(sub)) = obj.get_mut(sub_key) {
            compact_schema_node(sub);
        }
    }
    for list_key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(list)) = obj.get_mut(list_key) {
            for item in list {
                if let Some(sub) = item.as_object_mut() {
                    compact_schema_node(sub);
                }
            }
        }
    }
    if !obj.contains_key("properties")
        && !obj.contains_key("anyOf")
        && !obj.contains_key("allOf")
        && !obj.contains_key("type")
        && !obj.contains_key("enum")
        && !obj.contains_key("const")
        && let Some(values) = obj
            .get("oneOf")
            .and_then(Value::as_array)
            .and_then(|branches| collect_string_enum_branches(branches))
    {
        obj.remove("oneOf");
        obj.insert("enum".into(), Value::Array(values));
    }
    if obj.get("type").and_then(Value::as_str) == Some("string")
        && (obj.get("const").is_some_and(Value::is_string)
            || obj
                .get("enum")
                .and_then(Value::as_array)
                .is_some_and(|values| values.iter().all(Value::is_string)))
    {
        obj.remove("type");
    }
}

fn count_refs_in_schema(
    obj: &serde_json::Map<String, Value>,
    counts: &mut BTreeMap<String, usize>,
) {
    fn walk(val: &Value, counts: &mut BTreeMap<String, usize>) {
        match val {
            Value::Object(o) => count_refs_in_schema(o, counts),
            Value::Array(a) => a.iter().for_each(|v| walk(v, counts)),
            _ => {}
        }
    }
    if let Some(name) = obj
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix("#/$defs/"))
    {
        *counts.entry(name.to_owned()).or_insert(0) += 1;
    }
    obj.values().for_each(|v| walk(v, counts));
}

fn replace_refs_in_schema(
    obj: &mut serde_json::Map<String, Value>,
    name: &str,
    target: &serde_json::Map<String, Value>,
) {
    fn walk(val: &mut Value, name: &str, target: &serde_json::Map<String, Value>) {
        match val {
            Value::Object(o) => replace_refs_in_schema(o, name, target),
            Value::Array(a) => a.iter_mut().for_each(|v| walk(v, name, target)),
            _ => {}
        }
    }
    obj.values_mut().for_each(|v| walk(v, name, target));
    if obj
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix("#/$defs/"))
        == Some(name)
    {
        obj.remove("$ref");
        for (k, v) in target {
            obj.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    if obj.contains_key("description")
        && let Some(Value::Array(any_of)) = obj.get_mut("anyOf")
    {
        for branch in any_of {
            if let Some(b) = branch.as_object_mut()
                && b.contains_key("enum")
            {
                b.remove("description");
            }
        }
    }
}

fn inline_single_use_defs(root: &mut serde_json::Map<String, Value>) {
    let max_passes = root
        .get("$defs")
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
    for _ in 0..max_passes {
        let mut counts = BTreeMap::new();
        count_refs_in_schema(root, &mut counts);
        let candidate_refs: BTreeMap<String, BTreeMap<String, usize>> = root
            .get("$defs")
            .and_then(Value::as_object)
            .map(|defs| {
                defs.iter()
                    .filter_map(|(name, val)| {
                        if name == "SessionEdit" || counts.get(name).copied() != Some(1) {
                            return None;
                        }
                        let def_obj = val.as_object()?;
                        let mut def_refs = BTreeMap::new();
                        count_refs_in_schema(def_obj, &mut def_refs);
                        (!def_refs.contains_key(name)).then(|| (name.clone(), def_refs))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Inline one leaf candidate (referencing no other candidate) per pass
        // so chained single-use `$defs` (`root -> A -> B`) collapse cleanly
        // bottom-up without ever leaving a dangling `$ref`.
        let Some(name) = candidate_refs
            .iter()
            .find(|(_, refs)| refs.keys().all(|r| !candidate_refs.contains_key(r)))
            .map(|(name, _)| name.clone())
        else {
            break;
        };
        let Some(Value::Object(def_obj)) = root
            .get_mut("$defs")
            .and_then(Value::as_object_mut)
            .and_then(|defs| defs.remove(&name))
        else {
            break;
        };
        replace_refs_in_schema(root, &name, &def_obj);
    }
    if root
        .get("$defs")
        .and_then(Value::as_object)
        .is_some_and(serde_json::Map::is_empty)
    {
        root.remove("$defs");
    }
}

/// The rendered `meeting.md` of a `meeting://<id>/transcript.md` URI, omitting
/// private Saved Notes (`notes_body`, which require an explicit read/export).
fn read_transcript_resource(lib: &Library, uri: &str) -> Result<String> {
    let id = uri
        .strip_prefix(URI_PREFIX)
        .and_then(|rest| rest.strip_suffix(URI_SUFFIX))
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "unknown resource {uri:?} (expected {URI_TEMPLATE})"
            ))
        })?;
    let mut meeting = lib.load_meeting_without_words(&meeting_id(id)?)?;
    meeting.notes_body = None;
    render::render_meeting_md(&meeting, &lib.people_lookup_for_meeting(&meeting)?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    use broscribe_core::SpeakerId;
    use broscribe_core::schema::{
        Centroid, ProcessingStatus, Segment, Source, Speaker, Track, TrackRole,
    };
    use tokio::io::{
        AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
    };

    use super::*;

    /// How long a test waits for a barrier before failing (never a claim
    /// about ordering).
    const BARRIER: Duration = Duration::from_secs(60);

    /// The data folder of every tool list poll that is about to start.
    pub(super) static TOOL_POLLS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    #[test]
    fn documented_tools_match_the_runtime_routers() {
        for (prefix, router, read_only) in [
            ("The read tools are ", Server::read_tools(), true),
            ("The write tools are ", Server::write_tools(), false),
        ] {
            let mut registered: Vec<_> = router
                .list_all()
                .into_iter()
                .map(|tool| {
                    assert_eq!(
                        tool.annotations
                            .and_then(|annotations| annotations.read_only_hint),
                        Some(read_only),
                        "{}",
                        tool.name
                    );
                    tool.name.into_owned()
                })
                .collect();
            registered.sort_unstable();
            for (name, doc) in [
                ("mcp.rs", include_str!("mcp.rs")),
                ("design.md", include_str!("../../../docs/design.md")),
            ] {
                let listed = doc
                    .lines()
                    .find_map(|line| {
                        line.trim_start_matches("//! ")
                            .trim_start_matches("- ")
                            .strip_prefix(prefix)
                    })
                    .unwrap_or_else(|| panic!("Missing tool list in {name}"));
                let mut listed: Vec<_> = listed.split('`').skip(1).step_by(2).collect();
                listed.sort_unstable();
                assert_eq!(registered, listed, "{name}: {prefix}");
            }
        }
    }

    #[test]
    fn mcp_excluded_capabilities_are_absent_from_the_router() {
        let routes = Server::read_tools() + Server::write_tools();
        for excluded in [
            "delete_meeting",
            "discard_recording",
            "resolve_recording_journal",
            "apply_retention",
            "preview_retention",
            "run_retention",
            "set_retention",
            "merge_people",
            "resume_people_merge",
            "enable_provider",
            "set_provider_key",
            "delete_provider_key",
            "set_provider_secret",
            "uninstall",
            "uninstall_broscribe",
            "install_agent_tools",
            "uninstall_agent_tools",
            "uninstall_daemon",
            "remove_daemon",
            "check_for_updates",
            "check_update",
            "install_update",
            "apply_update",
            "update_status",
            "set_library_folder",
            "switch_library",
            "set_consent_reminder",
            "disable_consent_reminder",
            "set_detection_policy",
            "set_calendar_recording_policy",
            "accept_unverified_model_license",
            "remove_model",
            "move_recording",
            "check_voice_reading",
            "delete_template",
            "reset_template",
            "delete_enrollment_reading",
            "group_speakers",
            "ungroup_speakers",
            "apply_identity_reresolution",
            "set_mcp_enabled",
            "set_maintenance_mode",
            "sign_in_calendar",
            "remove_calendar_account",
            "set_calendar_client_secret",
            "run_queue_worker",
            "prune_queue",
        ] {
            assert!(routes.get(excluded).is_none(), "excluded tool {excluded}");
        }
        fn check_schema(schema: &Value, tool: &str) {
            match schema {
                Value::Object(fields) => {
                    if let Some(properties) = fields.get("properties").and_then(Value::as_object) {
                        for excluded in [
                            "allow_unverified_license",
                            "library_path",
                            "library_folder",
                            "library_root",
                        ] {
                            assert!(
                                !properties.contains_key(excluded),
                                "{tool} accepts {excluded}"
                            );
                        }
                    }
                    assert!(
                        fields.get("const") != Some(&json!("move"))
                            && !fields
                                .get("enum")
                                .and_then(Value::as_array)
                                .is_some_and(|values| values.iter().any(|value| value == "move")),
                        "{tool} accepts move handling"
                    );
                    for value in fields.values() {
                        check_schema(value, tool);
                    }
                }
                Value::Array(entries) => {
                    for entry in entries {
                        check_schema(entry, tool);
                    }
                }
                _ => {}
            }
        }

        for tool in routes.list_all() {
            let schema = json!(tool.input_schema);
            check_schema(&schema, &tool.name);
            if tool.annotations.and_then(|a| a.destructive_hint) == Some(true)
                && tool.name != "undo_live_speaker_name"
            {
                if tool.name == "edit_meeting_session" {
                    let variants = schema["$defs"]["SessionEdit"]["oneOf"]
                        .as_array()
                        .expect("edit_meeting_session SessionEdit oneOf variants");
                    for action in ["unconfirm", "remove_sample", "replace_text"] {
                        let variant = variants
                            .iter()
                            .find(|v| v["properties"]["action"]["const"] == action)
                            .unwrap_or_else(|| {
                                panic!("edit_meeting_session missing {action} variant")
                            });
                        assert_eq!(
                            variant["properties"]["confirm"]["type"], "boolean",
                            "edit_meeting_session.{action}"
                        );
                        assert_eq!(
                            variant["properties"]["confirm"]["default"], false,
                            "edit_meeting_session.{action}"
                        );
                    }
                } else {
                    assert_eq!(
                        schema["properties"]["confirm"]["type"], "boolean",
                        "{}",
                        tool.name
                    );
                    assert_eq!(
                        schema["properties"]["confirm"]["default"], false,
                        "{}",
                        tool.name
                    );
                }
            }
            if tool.name == "enable_consent_reminder" {
                assert!(schema["properties"].get("enabled").is_none());
            }
        }
    }

    pub(super) fn deps(root: &Path) -> Deps {
        Deps {
            process: Box::new(broscribe_platform::fakes::FakeProcessProbe::new(1)),
            ..Deps::fake(root)
        }
    }

    /// One `done` meeting with two speakers (centroids of the default
    /// embedding model, no recording), written through core and indexed.
    pub(super) fn seed(lib_dir: &Path) -> MeetingId {
        let lib = Library::open(lib_dir).unwrap();
        let id = lib.new_meeting_id().unwrap();
        let started = chrono::DateTime::parse_from_rfc3339("2026-10-05T14:00:00-03:00").unwrap();
        let mut m = Meeting::new(id.clone(), Source::Import, started);
        m.title = Some("Pricing sync".into());
        m.duration_s = 20.0;
        m.tracks = vec![Track {
            id: "mixed".into(),
            role: TrackRole::Mixed,
        }];
        let model = Config::default().profile.speaker_embedding;
        for n in 1..=2u8 {
            let mut s = Speaker::new(SpeakerId::new(n.into()).unwrap(), "mixed");
            s.talk_s = 4.0;
            let vector: Vec<f32> = (0..16)
                .map(|i| if i == usize::from(n) { 1.0 } else { 0.0 })
                .collect();
            s.centroid = Some(Centroid::new(model.clone(), &vector, 3));
            m.speakers.push(s);
        }
        for (i, (spk, start, end, text)) in [
            (1u8, 0.0, 4.0, "We should ship the pricing memo"),
            (2, 5.0, 9.0, "Agreed the roadmap looks good"),
        ]
        .into_iter()
        .enumerate()
        {
            m.segments.push(Segment {
                original_text: None,
                speech_overlap: Vec::new(),
                id: u32::try_from(i).unwrap(),
                track: "mixed".into(),
                speaker: Some(SpeakerId::new(spk.into()).unwrap()),
                start,
                end,
                text: text.into(),
                words: Vec::new(),
            });
        }
        m.processing.status = ProcessingStatus::Done;
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::open(tx.root())?.upsert_meeting(tx, &m)
        })
        .unwrap();
        id
    }

    /// Every file of the library but its lock files and the rebuildable
    /// index: meetings, people, voiceprints and the queue.
    pub(super) fn library_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.ends_with(broscribe_core::paths::INDEX_DIR)
                    || path.ends_with(broscribe_core::paths::LOCK_FILE)
                {
                    continue;
                }
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    files.insert(path, bytes);
                }
            }
        }
        files
    }

    /// A client speaking raw JSON-RPC (newline-delimited), so the test
    /// controls request IDs and cancellations exactly.
    struct RawClient {
        writer: WriteHalf<DuplexStream>,
        lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
        /// Every message the server sent, in order.
        seen: Vec<Value>,
    }

    impl RawClient {
        async fn connect(io: DuplexStream) -> Self {
            let (reader, writer) = tokio::io::split(io);
            let mut client = Self {
                writer,
                lines: BufReader::new(reader).lines(),
                seen: Vec::new(),
            };
            client
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": { "name": "synthetic-client", "version": "0.0.0" },
                    },
                }))
                .await;
            assert!(client.answer(0).await.get("result").is_some());
            client
                .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
                .await;
            client
        }

        async fn send(&mut self, message: Value) {
            self.writer
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
            self.writer.flush().await.unwrap();
        }

        async fn call(&mut self, id: i64, tool: &str, arguments: Value) {
            self.send(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments },
            }))
            .await;
        }

        async fn cancel(&mut self, id: i64) {
            self.send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": id, "reason": "synthetic cancellation" },
            }))
            .await;
        }

        /// Reads messages until a notification `method` arrives.
        async fn notification(&mut self, method: &str) -> Value {
            loop {
                let line = tokio::time::timeout(BARRIER, self.lines.next_line())
                    .await
                    .expect("the server notifies in time")
                    .unwrap()
                    .expect("the server is still connected");
                let message: Value = serde_json::from_str(&line).unwrap();
                self.seen.push(message.clone());
                if message["method"] == method {
                    return message;
                }
            }
        }

        /// Reads messages until the answer to request `id`.
        async fn answer(&mut self, id: i64) -> Value {
            loop {
                let line = tokio::time::timeout(BARRIER, self.lines.next_line())
                    .await
                    .expect("the server answers in time")
                    .unwrap()
                    .expect("the server is still connected");
                let message: Value = serde_json::from_str(&line).unwrap();
                self.seen.push(message.clone());
                if message["id"] == id && message.get("method").is_none() {
                    return message;
                }
            }
        }

        /// The structured result of a successful call `id`.
        async fn ok(&mut self, id: i64) -> Value {
            let answer = self.answer(id).await;
            assert_ne!(answer["result"]["isError"], json!(true), "{answer}");
            answer["result"]["structuredContent"].clone()
        }
    }

    /// Runs `script` as a client of `server` on its own thread while this
    /// thread serves; returns once both ended.
    fn serve_script<F>(
        deps: &Deps,
        server: Server,
        requests: WorkerQueues,
        script: impl FnOnce(RawClient) -> F + Send + 'static,
    ) where
        F: Future<Output = ()>,
    {
        Config::update(&server.data_dir, |config| {
            config.mcp.enabled = Some(true);
            // Tests reach every tool; the default set is Basic.
            config
                .mcp
                .tools
                .get_or_insert(broscribe_core::config::McpToolsConfig::Preset(
                    broscribe_core::config::McpToolsPreset::All,
                ));
            Ok(())
        })
        .unwrap();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let client = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move { script(RawClient::connect(client_io).await).await });
        });
        let (reader, writer) = tokio::io::split(server_io);
        run(deps, server, requests, reader, writer, ServerRuntime::Test).unwrap();
        client.join().unwrap();
    }

    #[test]
    fn people_metadata_edit_matches_cli_and_honours_revision() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let person =
            broscribe_core::schema::Person::new(broscribe_core::PersonId::random(), "Nora Sample");
        lib.write(|tx| {
            tx.save_person(&person)?;
            Index::open(tx.root())?.upsert_person(tx, &person)
        })
        .unwrap();
        let deps = deps(dir.path());
        let (server, requests) = Server::new(&deps, lib.clone(), dir.path().join("data"));
        serve_script(&deps, server, requests, move |mut client| async move {
            client
                .call(1, "get_person", json!({"person": person.id}))
                .await;
            let original = client.ok(1).await;
            let args = json!({
                "person_id": person.id,
                "expected": original["revision"],
                "name": "Nora Fiction",
                "add_emails": ["nora@example.invalid"]
            });
            client.call(2, "edit_person", args.clone()).await;
            let edited = client.ok(2).await;
            assert!(edited["undo_id"].is_string());
            let saved = lib.load_person(&person.id).unwrap();
            assert_eq!(saved.name, "Nora Fiction");
            assert_eq!(saved.emails, ["nora@example.invalid"]);
            client.call(3, "edit_person", args).await;
            let error = client.answer(3).await;
            assert_eq!(
                error["result"]["structuredContent"]["error"]["code"],
                "stale_person"
            );
            client.call(4, "list_people", json!({})).await;
            assert_eq!(client.ok(4).await["people"][0]["name"], "Nora Fiction");
        });
    }

    #[test]
    fn short_speaker_reviews_are_listed_and_previewed_through_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        let meeting_id = seed(&library);
        let lib = Library::open_existing(&library).unwrap();
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&meeting_id)?;
            let speaker = meeting.speaker_mut(SpeakerId::new(2).unwrap()).unwrap();
            speaker.talk_s = 1.0;
            speaker.assignment = broscribe_core::schema::Assignment::None;
            speaker.person_id = None;
            speaker.suggestion = None;
            speaker.centroid = None;
            tx.save_meeting(&meeting)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        let deps = deps(dir.path());
        let (server, requests) = Server::new(&deps, lib.clone(), dir.path().join("data"));
        serve_script(&deps, server, requests, move |mut client| async move {
            client
                .call(1, "list_speaker_reviews", json!({"too_short": true}))
                .await;
            let rows = client.ok(1).await;
            assert_eq!(rows["too_short"][0]["too_short"], true);
            assert_eq!(rows["too_short"][0]["speaker_id"], "S2");
            assert!(rows["speakers"].as_array().unwrap().is_empty());
            client
                .call(2, "preview_short_speaker_reviews", json!({}))
                .await;
            let preview = client.ok(2).await;
            assert_eq!(preview["voices"], 1);
            assert_eq!(preview["targets"][0]["meeting_id"], meeting_id.as_str());
            assert_eq!(ops::review_dismissed_count(&lib).unwrap(), 0);
        });
    }

    #[test]
    fn speaker_review_tools_skip_and_restore_without_naming() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        let meeting = seed(&library);
        let deps = deps(dir.path());
        let lib = Library::open_existing(&library).unwrap();
        let original = lib.load_meeting(&meeting).unwrap();
        let (server, requests) = Server::new(&deps, lib.clone(), dir.path().join("data"));
        serve_script(&deps, server, requests, move |mut client| async move {
            let row = json!({ "meeting_id": meeting, "speaker_id": "S2" });
            client.call(1, "dismiss_speaker_review", row.clone()).await;
            let dismissed = client.ok(1).await;
            assert_eq!(dismissed["dismissed"], true);
            assert_eq!(dismissed["changed"], true);
            client
                .call(2, "list_speaker_reviews", json!({ "dismissed": true }))
                .await;
            let listed = client.ok(2).await;
            assert_eq!(listed["dismissed"], 1);
            assert_eq!(listed["speakers"][0]["speaker_id"], "S2");
            client.call(3, "restore_speaker_review", row).await;
            assert_eq!(client.ok(3).await["dismissed"], false);
            client.call(4, "list_speaker_reviews", json!({})).await;
            assert_eq!(client.ok(4).await["dismissed"], 0);
            let restored = lib.load_meeting(&meeting).unwrap();
            let id = speaker_id("S2").unwrap();
            assert_eq!(restored.speaker(id), original.speaker(id));
            assert_eq!(restored.segments, original.segments);
        });
    }

    #[test]
    fn speaker_rejection_and_voice_forget_keep_their_distinct_effects() {
        use broscribe_core::schema::{Assignment, Suggestion};

        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        let data = dir.path().join("data");
        let meeting = seed(&library);
        let deps = deps(dir.path());
        let lib = Library::open_existing(&library).unwrap();
        let (server, requests) = Server::new(&deps, lib.clone(), data);
        serve_script(&deps, server, requests, move |mut client| async move {
            client
                .call(
                    1,
                    "name_speaker",
                    json!({
                        "meeting_id": meeting, "speaker_id": "S1", "person": "Mira Fiction"
                    }),
                )
                .await;
            let named = client.ok(1).await;
            let id = broscribe_core::PersonId::parse(named["person_id"].as_str().unwrap()).unwrap();
            let s1 = speaker_id("S1").unwrap();
            let s2 = speaker_id("S2").unwrap();
            lib.write(|tx| {
                let mut saved = tx.library().load_meeting(&meeting)?;
                let speaker = saved.speaker_mut(s2).unwrap();
                speaker.assignment = Assignment::Suggested;
                speaker.suggestion = Some(Suggestion {
                    person_id: id.clone(),
                    score: 0.78,
                });
                tx.save_meeting(&saved)
            })
            .unwrap();

            client
                .call(
                    2,
                    "reject_speaker",
                    json!({
                        "meeting_id": meeting, "speaker_id": "S2", "person": id
                    }),
                )
                .await;
            let rejected = client.ok(2).await;
            assert_eq!(rejected["rejected"], json!(id), "{rejected}");
            let saved = lib.load_meeting(&meeting).unwrap();
            assert_eq!(saved.speaker(s2).unwrap().assignment, Assignment::None);
            assert_eq!(
                saved.speaker(s2).unwrap().rejected_person_ids,
                std::slice::from_ref(&id)
            );
            assert_eq!(saved.speaker(s1).unwrap().person_id.as_ref(), Some(&id));

            let enrollment = lib.person_dir(&id).join("enrollment").join("synthetic.wav");
            std::fs::create_dir_all(enrollment.parent().unwrap()).unwrap();
            std::fs::write(&enrollment, b"synthetic").unwrap();
            assert!(!lib.load_voiceprints(&id).unwrap().embeddings.is_empty());
            client
                .call(3, "forget_voice", json!({ "person": id, "confirm": true }))
                .await;
            let forgotten = client.ok(3).await;
            assert_eq!(forgotten["person_id"], json!(id));
            assert!(forgotten.get("photos").is_none());
            assert!(!enrollment.exists());
            assert!(lib.load_voiceprints(&id).unwrap().embeddings.is_empty());
            assert_eq!(lib.load_person(&id).unwrap().name, "Mira Fiction");
            let after = lib.load_meeting(&meeting).unwrap();
            assert_eq!(after.speaker(s1).unwrap().assignment, Assignment::Confirmed);
            assert_eq!(after.speaker(s1).unwrap().person_id.as_ref(), Some(&id));
            assert_eq!(after.segments, saved.segments);
        });
    }

    /// Cancel each write after its first check. A later read on the same
    /// connection verifies cancellation was processed before the writer
    /// lets go. Even bootstrapping a missing index must wait for admission.
    #[test]
    fn a_write_cancelled_while_it_waits_for_the_library_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let deps = deps(tmp.path());

        // A person with a voiceprint and a queued recheck.
        let lib = Library::open_existing(&lib_dir).unwrap();
        let (server, requests) = Server::new(&deps, lib, data_dir.clone());
        let meeting = id.clone();
        serve_script(&deps, server, requests, move |mut c| async move {
            c.call(
                1,
                "name_speaker",
                json!({ "meeting_id": meeting.as_str(), "speaker_id": "S1", "person": "Ana Example" }),
            )
            .await;
            let named = c.ok(1).await;
            assert_eq!(named["voiceprint_added"], true, "{named}");
            assert!(named["learning"]["job_id"].is_string(), "{named}");
        });
        let before = library_files(&lib_dir);
        let index = lib_dir.join(broscribe_core::paths::INDEX_DIR);
        std::fs::remove_dir_all(&index).unwrap();

        let (held_tx, held) = std_mpsc::channel();
        let (release, release_rx) = std_mpsc::channel::<()>();
        let holder_lib = lib_dir.clone();
        let holder = std::thread::spawn(move || {
            Library::open_existing(&holder_lib)
                .unwrap()
                .admit(|| {
                    held_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        held.recv_timeout(BARRIER)
            .expect("the other writer holds the library");

        let waiting = Library::open_existing(&lib_dir)
            .unwrap()
            .with_lock_wait(Duration::from_secs(3600));
        let person = waiting.list_people().unwrap().remove(0).id;
        let (mut server, requests) = Server::new(&deps, waiting, data_dir);
        let (admitted_tx, admitted) = std_mpsc::channel();
        let (ended_tx, ended) = std_mpsc::channel();
        server.hooks = Hooks {
            admitted: Some(Arc::new(move || admitted_tx.send(()).unwrap())),
            ended: Some(Arc::new(move |code| ended_tx.send(code).unwrap())),
            ..Hooks::default()
        };
        serve_script(&deps, server, requests, move |mut c| async move {
            let writes = [
                (
                    1,
                    "forget_person",
                    json!({"person": "Ana Example", "confirm": true}),
                ),
                (
                    2,
                    "keep_identification",
                    json!({
                        "meeting_id": id, "speaker_id": "S1", "person_id": person, "revision": "test"
                    }),
                ),
                (
                    3,
                    "keep_sample_outlier",
                    json!({
                        "person": person, "sample_id": "vp-test", "revision": "test"
                    }),
                ),
                (
                    4,
                    "remove_voice_sample",
                    json!({
                        "person": person, "sample_id": "vp-test", "confirm": true
                    }),
                ),
            ];
            for (request, tool, args) in &writes {
                c.call(*request, tool, args.clone()).await;
                admitted
                    .recv_timeout(BARRIER)
                    .expect("write passed its first check");
                c.cancel(*request).await;
            }
            let get = json!({ "meeting_id": id });
            c.call(5, "get_meeting", get.clone()).await;
            c.ok(5).await;
            release.send(()).unwrap();
            for _ in &writes {
                assert_eq!(
                    ended.recv_timeout(BARRIER).expect("the write ended"),
                    Some(CANCELLED),
                    "refused under the lock"
                );
            }
            c.call(6, "get_meeting", get).await;
            c.ok(6).await;
            assert!(
                !c.seen
                    .iter()
                    .any(|m| writes.iter().any(|(request, _, _)| m["id"] == *request)
                        && m.get("method").is_none()),
                "a cancelled request is never answered: {:?}",
                c.seen
            );
        });
        holder.join().unwrap();

        assert!(!index.exists(), "a cancelled write bootstrapped the index");
        assert!(
            library_files(&lib_dir) == before,
            "a cancelled write changed the library"
        );
    }

    /// Edit previews wait for a running edit without holding up the
    /// connection: other requests are answered and a waiting preview can be
    /// cancelled. One still waiting when MCP is turned off reads nothing.
    #[test]
    fn edit_previews_waiting_for_an_edit_leave_the_connection_free() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let id = seed(&lib_dir);
        let deps = deps(tmp.path());
        let lib = Library::open_existing(&lib_dir).unwrap();
        let data_dir = tmp.path().join("data");
        let (mut server, requests) = Server::new(&deps, lib, data_dir.clone());
        let (admitted_tx, admitted) = std_mpsc::channel();
        server.hooks.admitted = Some(Arc::new(move || admitted_tx.send(()).unwrap()));
        // As an edit does while it waits for the library.
        let history = Arc::clone(&server.edit_history);
        let (held_tx, held) = std_mpsc::channel();
        let (release, release_rx) = std_mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _edit = history.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        held.recv_timeout(BARRIER).expect("an edit is running");
        serve_script(&deps, server, requests, move |mut c| async move {
            let preview = json!({ "edit": {
                "action": "remove_sample", "person": "Ana Example", "sample_id": "vp-synthetic",
            }});
            c.call(1, "edit_meeting_session", preview).await;
            c.call(
                2,
                "edit_meeting_session",
                json!({ "edit": { "action": "unconfirm", "meeting": id.as_str(), "speaker": "S1" } }),
            )
            .await;
            for _ in 0..2 {
                admitted
                    .recv_timeout(BARRIER)
                    .expect("both previews reached the history");
            }
            c.cancel(1).await;
            c.call(3, "get_meeting", json!({ "meeting_id": id.as_str() }))
                .await;
            c.ok(3).await;
            Config::update(&data_dir, |config| {
                config.mcp.enabled = Some(false);
                Ok(())
            })
            .unwrap();
            release.send(()).unwrap();
            let refused = c.answer(2).await;
            let error = &refused["result"]["structuredContent"]["error"];
            assert_eq!(error["code"], "mcp_disabled", "{refused}");
            assert!(
                !c.seen
                    .iter()
                    .any(|m| m["id"] == 1 && m.get("method").is_none()),
                "a cancelled preview is never answered: {:?}",
                c.seen
            );
        });
        holder.join().unwrap();
    }

    /// A forget still running when its connection ends purges every cached
    /// photo of the person. The client goes away once the forget's blocking
    /// work ended, and that work returns only after the server's teardown
    /// (EOF, then the drain rmcp bounds) dropped the handler waiting for it,
    /// so nothing that request's async side would run afterwards can run.
    /// The person is gone and so is every cached image version: each
    /// integration's provider and account stores, flat and per generation.
    #[test]
    fn a_forget_whose_connection_ends_still_purges_every_cached_photo() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let deps = deps(tmp.path());

        let lib = Library::open_existing(&lib_dir).unwrap();
        let (server, requests) = Server::new(&deps, lib, data_dir.clone());
        let (person_tx, person) = std_mpsc::channel();
        serve_script(&deps, server, requests, move |mut c| async move {
            c.call(
                1,
                "name_speaker",
                json!({ "meeting_id": id.as_str(), "speaker_id": "S1", "person": "Ana Example" }),
            )
            .await;
            let named = c.ok(1).await;
            let person = named["person_id"].as_str().unwrap().to_owned();
            person_tx.send(person).unwrap();
        });
        let person = person.recv().unwrap();
        let name = format!("{person}.img");
        let mut photos = Vec::new();
        for integration in broscribe_integrations::IntegrationId::ALL {
            let dir = broscribe_integrations::account_dir(&data_dir, integration);
            let account = dir.join("accounts").join("a-synthetic");
            for store in [dir.join("photos"), account.join("photos")] {
                for photo in [store.join(&name), store.join("7").join(&name)] {
                    std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
                    std::fs::write(&photo, b"synthetic-photo").unwrap();
                    photos.push(photo);
                }
            }
        }

        let lib = Library::open_existing(&lib_dir).unwrap();
        let (mut server, requests) = Server::new(&deps, lib, data_dir);
        let (ended_tx, ended) = std_mpsc::channel();
        let (left_tx, left) = std_mpsc::channel();
        let left = Mutex::new(left);
        server.hooks = Hooks {
            admitted: None,
            ended: Some(Arc::new(move |code| {
                ended_tx.send(code).unwrap();
                left.lock()
                    .unwrap()
                    .recv_timeout(BARRIER)
                    .expect("the server's teardown dropped the forget's handler");
            })),
            left: Some(Arc::new(move || {
                let _ = left_tx.send(());
            })),
            ..Hooks::default()
        };
        serve_script(&deps, server, requests, move |mut c| async move {
            c.call(
                1,
                "forget_person",
                json!({ "person": "Ana Example", "confirm": true }),
            )
            .await;
            assert_eq!(
                ended.recv_timeout(BARRIER).expect("the forget ended"),
                None,
                "the forget committed"
            );
            // Gone with the answer outstanding: the server reads EOF.
            drop(c);
        });

        let lib = Library::open_existing(&lib_dir).unwrap();
        assert!(lib.list_people().unwrap().is_empty());
        assert_eq!(
            ops::find_person(&lib, &person).unwrap_err().code(),
            "not_found"
        );
        let remaining: Vec<_> = photos.iter().filter(|p| p.exists()).collect();
        assert!(remaining.is_empty(), "cached photos remain: {remaining:?}");
    }

    #[test]
    fn compact_input_schema_inlines_chained_single_use_defs() {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": { "type": "string", "const": "set_notes" },
                "outer": { "$ref": "#/$defs/Outer" },
                "mode": { "oneOf": [{ "type": "string", "const": "local" }, { "type": "string", "const": "remote" }] },
                "items": { "type": "array", "default": [], "items": { "type": "number" } },
                "confirm": { "type": "boolean", "default": false },
                "shared_direct": { "$ref": "#/$defs/Shared" },
                "tuple": {
                    "type": "array",
                    "prefixItems": [
                        { "$ref": "#/$defs/Shared" }
                    ]
                }
            },
            "$defs": {
                "Outer": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "inner": { "$ref": "#/$defs/Inner" }
                    }
                },
                "Inner": {
                    "type": "string",
                    "enum": ["alpha", "beta"]
                },
                "Shared": {
                    "type": "integer",
                    "format": "uint32"
                }
            }
        })
        .as_object()
        .unwrap()
        .clone();

        compact_input_schema(&mut schema);

        assert!(schema.get("$schema").is_none());
        assert_eq!(
            schema["properties"]["mode"],
            json!({ "enum": ["local", "remote"] })
        );
        assert!(schema["properties"]["items"].get("default").is_none());
        assert_eq!(schema["properties"]["confirm"]["default"], json!(false));
        assert_eq!(
            schema["properties"]["action"],
            json!({ "const": "set_notes" })
        );
        assert_eq!(schema.get("additionalProperties"), Some(&json!(false)));
        // 2-level single-use chain (`root -> Outer -> Inner`) inlined completely with zero dangling `$ref`.
        assert_eq!(
            schema["properties"]["outer"]["properties"]["inner"],
            json!({ "enum": ["alpha", "beta"] })
        );
        assert_eq!(
            schema["properties"]["outer"]["additionalProperties"],
            json!(false)
        );
        // `Shared` is referenced both in `properties` and `prefixItems`, so it stays in `$defs`.
        let defs = schema["$defs"].as_object().unwrap();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs["Shared"], json!({ "type": "integer" }));
        assert_eq!(
            schema["properties"]["tuple"]["prefixItems"][0]["$ref"],
            "#/$defs/Shared"
        );
    }

    #[test]
    fn tool_selection_gates_lists_calls_and_resources() {
        use broscribe_core::config::{McpToolsConfig, McpToolsPreset};
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let deps = deps(tmp.path());
        let lib = Library::open_existing(&lib_dir).unwrap();
        // Seed Basic explicitly so `serve_script` does not default to `All`.
        Config::update(&data_dir, |config| {
            config.mcp.enabled = Some(true);
            config.mcp.tools = Some(McpToolsConfig::Preset(McpToolsPreset::Basic));
            Ok(())
        })
        .unwrap();
        let (server, requests) = Server::new(&deps, lib, data_dir.clone());
        serve_script(&deps, server, requests, move |mut c| async move {
            let init = c.seen.iter().find(|m| m["id"] == 0).unwrap().clone();
            assert_eq!(
                init["result"]["capabilities"]["tools"]["listChanged"],
                json!(true)
            );
            c.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
                .await;
            let listed = c.answer(1).await;
            let mut names: Vec<&str> = listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            names.sort_unstable();
            let mut basic = catalog::BASIC.to_vec();
            basic.sort_unstable();
            assert_eq!(names, basic);

            // A routed tool outside the set is refused before its handler.
            c.call(2, "get_version", json!({})).await;
            let refused = c.answer(2).await;
            assert_eq!(refused["error"]["code"], json!(-32602), "{refused}");
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("tool_not_enabled: get_version"),
                "{refused}"
            );
            assert_eq!(
                refused["error"]["data"]["error"]["code"],
                json!("tool_not_enabled")
            );
            c.call(3, "get_meeting", json!({"meeting_id": id.to_string()}))
                .await;
            c.ok(3).await;

            c.send(json!({"jsonrpc": "2.0", "id": 4, "method": "resources/templates/list"}))
                .await;
            assert_eq!(
                c.answer(4).await["result"]["resourceTemplates"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            let uri = transcript_uri(&id);
            c.send(json!({"jsonrpc": "2.0", "id": 5, "method": "resources/read", "params": {"uri": uri}}))
                .await;
            assert!(c.answer(5).await.get("result").is_some());

            // Without get_transcript, the resource is hidden and refused.
            Config::update(&data_dir, |config| {
                config.mcp.tools = Some(McpToolsConfig::List(vec!["get_meeting".into()]));
                Ok(())
            })
            .unwrap();
            c.send(json!({"jsonrpc": "2.0", "id": 6, "method": "resources/templates/list"}))
                .await;
            assert_eq!(c.answer(6).await["result"]["resourceTemplates"], json!([]));
            c.send(json!({"jsonrpc": "2.0", "id": 7, "method": "resources/read", "params": {"uri": uri}}))
                .await;
            let refused = c.answer(7).await;
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("tool_not_enabled: get_transcript"),
                "{refused}"
            );
            c.call(8, "get_transcript", json!({"meeting_id": id.to_string()}))
                .await;
            assert_eq!(c.answer(8).await["error"]["code"], json!(-32602));

            // MCP off: nothing is listed and calls keep `mcp_disabled`.
            Config::update(&data_dir, |config| {
                config.mcp.enabled = Some(false);
                Ok(())
            })
            .unwrap();
            c.send(json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"}))
                .await;
            assert_eq!(c.answer(9).await["result"]["tools"], json!([]));
            c.call(10, "get_meeting", json!({"meeting_id": id.to_string()}))
                .await;
            let disabled = c.answer(10).await;
            assert_eq!(
                disabled["result"]["structuredContent"]["error"]["code"],
                json!("mcp_disabled"),
                "{disabled}"
            );
        });
    }

    #[test]
    fn changing_the_tool_selection_notifies_the_client() {
        use broscribe_core::config::{McpToolsConfig, McpToolsPreset};
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        seed(&lib_dir);
        let deps = deps(tmp.path());
        let lib = Library::open_existing(&lib_dir).unwrap();
        Config::update(&data_dir, |config| {
            config.mcp.enabled = Some(true);
            config.mcp.tools = Some(McpToolsConfig::Preset(McpToolsPreset::Basic));
            Ok(())
        })
        .unwrap();
        let (server, requests) = Server::new(&deps, lib, data_dir.clone());
        serve_script(&deps, server, requests, move |mut c| async move {
            // `list_tools` seeds the watcher's baseline before returning, so an
            // immediate config change afterwards still emits `list_changed`.
            c.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
                .await;
            c.answer(1).await;
            Config::update(&data_dir, |config| {
                config.mcp.tools = Some(McpToolsConfig::Preset(McpToolsPreset::Read));
                Ok(())
            })
            .unwrap();
            let changed = c.notification("notifications/tools/list_changed").await;
            assert_eq!(changed["jsonrpc"], "2.0");
            c.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
                .await;
            let listed = c.answer(2).await;
            assert_eq!(
                listed["result"]["tools"].as_array().unwrap().len(),
                catalog::entries()
                    .iter()
                    .filter(|e| e.access == catalog::Access::Reads)
                    .count()
            );
            // An unchanged set sends nothing more. The next poll to start may
            // be the first unchanged one; the third from now ends the second.
            let started = || {
                let polls = TOOL_POLLS.lock().unwrap();
                polls.iter().filter(|dir| **dir == data_dir).count()
            };
            let third = started() + 3;
            tokio::time::timeout(BARRIER, async {
                while started() < third {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("two unchanged polls end in time");
            c.send(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}))
                .await;
            c.answer(3).await;
            let notes = c
                .seen
                .iter()
                .filter(|m| m["method"] == "notifications/tools/list_changed")
                .count();
            assert_eq!(notes, 1);
        });
    }

    #[test]
    fn saved_notes_are_no_scope_of_a_search() {
        let scope = |scope| json!({ "query": "x", "in": scope });
        let read = serde_json::from_value::<SearchSummariesParams>;
        assert!(read(scope("note")).is_ok() && read(scope("saved_note")).is_err());
    }

    #[test]
    fn handshake_wire_bytes_and_schema_compaction_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let _id = seed(&lib_dir);
        let deps = deps(tmp.path());
        let lib = Library::open_existing(&lib_dir).unwrap();
        let (server, requests) = Server::new(&deps, lib, data_dir);

        let expected_read_count = Server::read_tools().list_all().len();
        let expected_write_count = Server::write_tools().list_all().len();
        let expected_total_count = expected_read_count + expected_write_count;

        // Verify tool_error produces the exact same error contract without wasted serialization.
        let err = Error::InvalidInput("synthetic invalid input".into());
        let tool_err = tool_error(&err);
        assert_eq!(tool_err.is_error, Some(true));
        assert_eq!(
            tool_err.structured_content,
            Some(crate::error_envelope(&err))
        );
        assert_eq!(
            tool_err.content,
            vec![ContentBlock::text(format!("{}: {err}", err.code()))]
        );

        serve_script(&deps, server, requests, move |mut c| async move {
            // RawClient::connect already completed `initialize` as id 0 and pushed it into `seen`.
            let init_msg = c.seen.iter().find(|m| m["id"] == 0).unwrap().clone();
            let init_bytes = serde_json::to_string(&init_msg).unwrap().len();
            let instructions = init_msg["result"]["instructions"].as_str().unwrap();
            // Baseline before NBR: 4,219 B instructions, 4,399 B initialize response.
            assert!(
                instructions.len() <= 650,
                "initialize instructions grew to {} B (budget <= 650 B)",
                instructions.len()
            );
            assert!(instructions.contains("page_size"));
            assert!(instructions.contains("cursor_stale"));
            assert!(instructions.contains("meeting://<id>/transcript.md"));

            c.send(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .await;
            let tools_msg = c.answer(1).await;
            let tools_bytes = serde_json::to_string(&tools_msg).unwrap().len();
            let handshake_bytes = init_bytes + tools_bytes;
            let tools = tools_msg["result"]["tools"].as_array().unwrap();
            assert_eq!(
                tools.len(),
                expected_total_count,
                "all registered tools must be listed"
            );
            // Baseline before NBR: tools/list 120,665 B, combined handshake 125,064 B.
            // Measured after compaction (preserving additionalProperties: false and ID source hints):
            // 86,311 B before adding edit_transcript_text, split_transcript_line and their
            // edit_meeting_session variants; ~89,700 B with those two tools included;
            // 90,379 B tools/list (91,007 B handshake) after adding get_app_language and set_app_language;
            // 92,552 B after adding try_setup's asr_only;
            // 93,412 B tools/list (94,040 B handshake) after adding get_preferred_languages, set_preferred_languages and complete_setup_step(languages);
            // 94,044 B tools/list (94,672 B handshake) after adding company/role fields and set_provider_model;
            // 92,686 B tools/list (93,473 B handshake) after get_transcript's format and shorter descriptions.
            // 94,298 B tools/list (95,085 B handshake) after search_summaries and set_meeting_date;
            // 94,573 B tools/list (95,360 B handshake) after search_summaries' `in`.
            assert!(
                tools_bytes <= 95_000,
                "tools/list grew to {tools_bytes} B (budget <= 95,000 B; baseline 120,665 B)"
            );
            assert!(
                handshake_bytes <= 95_500,
                "handshake grew to {handshake_bytes} B (budget <= 95,500 B; baseline 125,064 B)"
            );

            fn assert_schema_compacted(obj: &serde_json::Map<String, Value>, tool: &str) {
                assert_ne!(
                    obj.get("default"),
                    Some(&Value::Null),
                    "{tool} retained null default"
                );
                if obj.get("type").is_some_and(is_numeric_schema_type) {
                    assert!(
                        obj.get("format").is_none(),
                        "{tool} retained redundant numeric format {:?}",
                        obj.get("format")
                    );
                }
                for map_key in ["properties", "$defs"] {
                    if let Some(Value::Object(map)) = obj.get(map_key) {
                        for val in map.values() {
                            if let Some(sub) = val.as_object() {
                                assert_schema_compacted(sub, tool);
                            }
                        }
                    }
                }
                for sub_key in ["items", "additionalProperties"] {
                    if let Some(Value::Object(sub)) = obj.get(sub_key) {
                        assert_schema_compacted(sub, tool);
                    }
                }
                for list_key in ["anyOf", "oneOf", "allOf"] {
                    if let Some(Value::Array(list)) = obj.get(list_key) {
                        for item in list {
                            if let Some(sub) = item.as_object() {
                                assert_schema_compacted(sub, tool);
                            }
                        }
                    }
                }
            }

            fn assert_all_refs_resolve(
                val: &Value,
                defs: Option<&serde_json::Map<String, Value>>,
                tool: &str,
            ) {
                match val {
                    Value::Object(obj) => {
                        if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
                            let target = ref_str.strip_prefix("#/$defs/").unwrap_or_else(|| {
                                panic!("{tool} has unexpected $ref {ref_str:?}")
                            });
                            assert!(
                                defs.is_some_and(|d| d.contains_key(target)),
                                "{tool} has dangling $ref {ref_str:?}"
                            );
                        }
                        for child in obj.values() {
                            assert_all_refs_resolve(child, defs, tool);
                        }
                    }
                    Value::Array(arr) => {
                        for item in arr {
                            assert_all_refs_resolve(item, defs, tool);
                        }
                    }
                    _ => {}
                }
            }

            let mut read_count = 0usize;
            let mut write_count = 0usize;
            let mut destructive_confirm_count = 0usize;
            for tool in tools {
                let name = tool["name"].as_str().unwrap();
                let schema_val = &tool["inputSchema"];
                let schema = schema_val.as_object().unwrap();
                assert!(schema.get("$schema").is_none(), "{name} retained $schema");
                assert_schema_compacted(schema, name);
                assert_all_refs_resolve(
                    schema_val,
                    schema.get("$defs").and_then(Value::as_object),
                    name,
                );
                if name == "get_transcript" {
                    assert_eq!(schema["properties"]["limit"]["minimum"], json!(1));
                    assert_eq!(schema["properties"]["limit"]["maximum"], json!(500));
                }
                if name == "set_default_summary_template" {
                    assert!(
                        schema["required"]
                            .as_array()
                            .is_some_and(|r| r.contains(&json!("template"))),
                        "set_default_summary_template must require template: {schema:?}"
                    );
                    assert_eq!(
                        schema["properties"]["template"]["type"],
                        json!(["string", "null"]),
                        "set_default_summary_template template must accept string or null: {schema:?}"
                    );
                }
                if name == "set_theme" {
                    assert_eq!(
                        schema.get("additionalProperties"),
                        Some(&json!(false)),
                        "closed #[serde(deny_unknown_fields)] schema must keep additionalProperties: false"
                    );
                    let theme_desc = schema["properties"]["theme"]["description"]
                        .as_str()
                        .unwrap_or("");
                    assert!(
                        !theme_desc.contains("config::"),
                        "set_theme leaked Rust path in theme description: {theme_desc:?}"
                    );
                }
                if name == "set_app_language" {
                    assert_eq!(
                        schema.get("additionalProperties"),
                        Some(&json!(false)),
                        "set_app_language must keep additionalProperties: false"
                    );
                    let lang_prop = &schema["properties"]["language"];
                    let actual_tags: Vec<&str> = lang_prop["enum"]
                        .as_array()
                        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    assert_eq!(
                        actual_tags,
                        vec!["en-US", "pt-BR", "fr-FR", "system"],
                        "set_app_language schema must expose canonical BCP-47 tags: {schema:?}"
                    );
                    let lang_desc = lang_prop["description"].as_str().unwrap_or("");
                    assert!(
                        !lang_desc.contains("config::"),
                        "set_app_language leaked Rust path in description: {lang_desc:?}"
                    );
                }
                if matches!(name, "retry_recording" | "set_recording_title") {
                    let session_desc = schema["properties"]["session_id"]["description"]
                        .as_str()
                        .unwrap_or("");
                    assert!(
                        session_desc.contains("get_daemon_status.state.stopped[].session_id"),
                        "{name} session_id hint must cover stopped recordings: {session_desc:?}"
                    );
                }
                let ann = tool["annotations"].as_object().unwrap();
                if ann.get("readOnlyHint") == Some(&json!(true)) {
                    read_count += 1;
                    assert_ne!(
                        ann.get("destructiveHint"),
                        Some(&json!(true)),
                        "read tool {name} must not advertise destructiveHint: true"
                    );
                } else {
                    assert_eq!(ann.get("readOnlyHint"), Some(&json!(false)), "{name}");
                    write_count += 1;
                    if ann.get("destructiveHint") == Some(&json!(true))
                        && let Some(confirm) = schema
                            .get("properties")
                            .and_then(|p| p.get("confirm"))
                            .and_then(Value::as_object)
                    {
                        assert_eq!(
                            confirm.get("default"),
                            Some(&json!(false)),
                            "destructive tool {name} must keep confirm.default == false"
                        );
                        destructive_confirm_count += 1;
                    }
                }
            }
            assert_eq!(read_count, expected_read_count);
            assert_eq!(write_count, expected_write_count);
            assert!(
                destructive_confirm_count >= 6,
                "expected destructive confirmation schemas to be verified, got {destructive_confirm_count}"
            );
        });
    }

    static TRANSCRIPT_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn get_transcript_reads_a_stored_translation() {
        let _guard = TRANSCRIPT_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use broscribe_core::schema::{TranscriptTranslation, TranslatedSegment, sha256_hex};

        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let lib = Library::open_existing(&lib_dir).unwrap();
        lib.write(|tx| {
            let mut m = tx.load_meeting(&id)?;
            let segments: Vec<TranslatedSegment> = m
                .segments
                .iter()
                .map(|s| TranslatedSegment {
                    segment_id: s.id,
                    track: s.track.clone(),
                    start: s.start,
                    end: s.end,
                    source_text_sha256: sha256_hex(s.text.as_bytes()),
                    text: format!("es:{}", s.text),
                })
                .collect();
            m.translations.insert(
                "es".into(),
                TranscriptTranslation {
                    target_lang: "es".into(),
                    provider: "synthetic".into(),
                    destination: None,
                    model: None,
                    translated_at: broscribe_core::schema::now(),
                    source_fingerprint: broscribe_core::translation::source_fingerprint(&m),
                    segments,
                },
            );
            tx.save_meeting(&m)
        })
        .unwrap();
        let deps = deps(tmp.path());
        let (server, requests) = Server::new(&deps, lib, data_dir);
        serve_script(&deps, server, requests, move |mut c| async move {
            c.call(
                1,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "translation": "ES" }),
            )
            .await;
            let read = c.ok(1).await;
            assert_eq!(read["translation"]["lang"], "es");
            assert_eq!(read["translation"]["stale_segments"], 0);
            let first = &read["utterances"][0];
            assert_eq!(
                first["translation"],
                format!("es:{}", first["text"].as_str().unwrap())
            );
            // Without the parameter nothing about translations is added.
            c.call(2, "get_transcript", json!({ "meeting_id": id.as_str() }))
                .await;
            let plain = c.ok(2).await;
            assert!(plain.get("translation").is_none());
            assert!(plain["utterances"][0].get("translation").is_none());
            // A language that was never translated, and a bad tag.
            for (n, tag, code) in [(3, "fr", "not_found"), (4, "-h", "invalid_input")] {
                c.call(
                    n,
                    "get_transcript",
                    json!({ "meeting_id": id.as_str(), "translation": tag }),
                )
                .await;
                let bad = c.answer(n).await;
                assert_eq!(bad["result"]["isError"], true);
                assert_eq!(bad["result"]["structuredContent"]["error"]["code"], code);
            }
        });
    }

    #[test]
    fn cancel_generation_stops_when_the_job_kind_cannot_be_read() {
        use broscribe_core::paths::{LOCK_FILE, QUEUE_DIR};
        use broscribe_core::queue::{JobId, TRANSLATE_KIND};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let queue_lock = lib.root().join(QUEUE_DIR).join(LOCK_FILE);
        let deps = deps(tmp.path());
        let (server, requests) = Server::new(&deps, lib, tmp.path().join("data"));
        serve_script(&deps, server, requests, move |mut c| async move {
            let missing = JobId::for_key(TRANSLATE_KIND, "missing");
            c.call(
                1,
                "cancel_generation",
                json!({"job_id": missing, "run": "test"}),
            )
            .await;
            let err = c.answer(1).await;
            assert_eq!(
                err["result"]["structuredContent"]["error"]["code"],
                "not_found"
            );
        });
        // A second read inside cancel_generation would take the queue lock.
        assert!(!queue_lock.exists());
    }

    #[test]
    fn cancel_generation_refuses_translation_jobs() {
        use broscribe_core::queue::{JobState, Queue, TRANSLATE_KIND, translate_job_key};
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let lib = Library::open_existing(&lib_dir).unwrap();
        let job_id = lib
            .write(|tx| {
                Queue::open(tx.root())?.enqueue(
                    tx,
                    TRANSLATE_KIND,
                    &translate_job_key(&id, "es"),
                    json!({ "meeting_id": id, "lang": "es", "provider": "synthetic" }),
                )
            })
            .unwrap();
        let run = Queue::open(lib.root())
            .unwrap()
            .get(&job_id)
            .unwrap()
            .generation_run
            .unwrap();
        let deps = deps(tmp.path());
        let (server, requests) = Server::new(&deps, lib.clone(), data_dir);
        let call_job_id = job_id.clone();
        serve_script(&deps, server, requests, move |mut c| async move {
            c.call(
                1,
                "cancel_generation",
                json!({ "job_id": call_job_id.as_str(), "run": run }),
            )
            .await;
            let err = c.answer(1).await;
            assert_eq!(err["result"]["isError"], true);
            assert_eq!(
                err["result"]["structuredContent"]["error"]["code"],
                "invalid_input"
            );
        });
        assert_eq!(
            Queue::open(lib.root()).unwrap().get(&job_id).unwrap().state,
            JobState::Queued
        );
    }

    #[test]
    fn get_transcript_slices_and_list_templates_omits_body_optionally() {
        let _guard = TRANSCRIPT_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let lib = Library::open_existing(&lib_dir).unwrap();
        lib.write(|tx| {
            let mut m = tx.load_meeting(&id)?;
            for i in 2..6u32 {
                m.segments.push(Segment {
                    original_text: None,
                    speech_overlap: Vec::new(),
                    id: i,
                    track: "mixed".into(),
                    speaker: Some(SpeakerId::new(1).unwrap()),
                    start: f64::from(i) * 5.0,
                    end: f64::from(i) * 5.0 + 3.0,
                    text: format!("Utterance {i}"),
                    words: Vec::new(),
                });
            }
            tx.save_meeting(&m)
        })
        .unwrap();

        let deps = deps(tmp.path());
        let (server, requests) = Server::new(&deps, lib, data_dir);
        serve_script(&deps, server, requests, move |mut c| async move {
            // Default get_transcript keeps exact backwards-compatible shape (no total/next_offset).
            c.call(1, "get_transcript", json!({ "meeting_id": id.as_str() }))
                .await;
            let full = c.ok(1).await;
            assert_eq!(full["utterances"].as_array().unwrap().len(), 6);
            assert!(full.get("total").is_none());
            assert!(full.get("next_offset").is_none());

            // Sliced get_transcript returns bounded utterances with total & next_offset.
            c.call(
                2,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "offset": 1, "limit": 2 }),
            )
            .await;
            let page1 = c.ok(2).await;
            assert_eq!(page1["total"], 6);
            assert_eq!(page1["next_offset"], 3);
            assert_eq!(page1["utterances"].as_array().unwrap().len(), 2);
            assert_eq!(page1["utterances"][0]["segment_id"], 1);
            assert_eq!(page1["utterances"][1]["segment_id"], 2);

            // Final slice omits next_offset.
            c.call(
                3,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "offset": 4, "limit": 10 }),
            )
            .await;
            let last = c.ok(3).await;
            assert_eq!(last["total"], 6);
            assert!(last.get("next_offset").is_none());
            assert_eq!(last["utterances"].as_array().unwrap().len(), 2);

            // Invalid limit rejected consistently with other tools.
            c.call(
                4,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "limit": 0 }),
            )
            .await;
            let bad = c.answer(4).await;
            assert_eq!(bad["result"]["isError"], true);
            assert_eq!(
                bad["result"]["structuredContent"]["error"]["code"],
                "invalid_input"
            );

            // list_templates includes body by default, omits body when include_body: false.
            c.call(5, "list_templates", json!({})).await;
            let with_body = c.ok(5).await;
            let templates = with_body["templates"].as_array().unwrap();
            assert!(!templates.is_empty());
            assert!(templates.iter().all(|t| t["body"].is_string()));

            c.call(6, "list_templates", json!({ "include_body": false }))
                .await;
            let without_body = c.ok(6).await;
            let compact_templates = without_body["templates"].as_array().unwrap();
            assert_eq!(compact_templates.len(), templates.len());
            assert!(compact_templates.iter().all(|t| t.get("body").is_none()));
            assert!(compact_templates.iter().all(|t| t["id"].is_string()));
            assert!(
                serde_json::to_string(&without_body).unwrap().len()
                    < serde_json::to_string(&with_body).unwrap().len()
            );
        });
    }

    #[test]
    fn text_model_cache_evicts_idle_and_never_caches_remote_providers() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let d = deps(data_dir);
        let cache = TextModelCache {
            slot: Mutex::new(None),
            ttl: std::time::Duration::from_millis(20),
            wake: Arc::new(tokio::sync::Notify::new()),
        };

        // Built-in HTTP provider without `:` must never populate the local cache.
        let mut remote_cfg = Config::default();
        remote_cfg.profile.text_embedding = "openai-embeddings".into();
        let loaded = cache
            .get_or_load(&remote_cfg, data_dir, d.secrets.as_ref(), &d.execution)
            .unwrap();
        assert!(loaded.embedder().is_none());
        assert!(cache.slot.lock().unwrap().is_none());

        // An entry older than TTL is evicted immediately by `evict_if_idle`.
        *cache.slot.lock().unwrap() = Some(CachedTextModel {
            key: vectors::LocalTextModelKey {
                model_id: "fake-local".into(),
                model_dir: data_dir.join("models").join("fake-local"),
                models_bytes: None,
                verified_bytes: b"{}".to_vec(),
            },
            model: loaded,
            last_used: std::time::Instant::now() - std::time::Duration::from_secs(1),
        });
        assert!(cache.evict_if_idle().is_none());
        assert!(cache.slot.lock().unwrap().is_none());
    }

    #[test]
    fn text_model_cache_deduplicates_concurrent_loads_and_handles_retry_and_key_change() {
        use broscribe_models::text_embedding::FakeTextEmbedder;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        let tmp = tempfile::tempdir().unwrap();
        let make_key = |id: &str| vectors::LocalTextModelKey {
            model_id: id.into(),
            model_dir: tmp.path().join(id),
            models_bytes: None,
            verified_bytes: b"{}".to_vec(),
        };
        let key1 = make_key("local-a");
        let key2 = make_key("local-b");

        // 1. Concurrent cold loads for the same key load only once, share the
        //    same Arc, and stamp `last_used` at completion rather than start.
        let cache = Arc::new(TextModelCache::default());
        let loads = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let t1 = {
            let cache = Arc::clone(&cache);
            let loads = Arc::clone(&loads);
            let key = key1.clone();
            std::thread::spawn(move || {
                cache.get_or_load_local(&key, || {
                    loads.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
                    Ok(vectors::TextModel::Ready(Box::new(FakeTextEmbedder::new(
                        "local-a", 4,
                    ))))
                })
            })
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let t2 = {
            let cache = Arc::clone(&cache);
            let loads = Arc::clone(&loads);
            let key = key1.clone();
            std::thread::spawn(move || {
                cache.get_or_load_local(&key, || {
                    loads.fetch_add(1, Ordering::SeqCst);
                    Ok(vectors::TextModel::Ready(Box::new(FakeTextEmbedder::new(
                        "local-a", 4,
                    ))))
                })
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(30));
        let released_at = std::time::Instant::now();
        release_tx.send(()).unwrap();
        let m1 = t1.join().unwrap().unwrap();
        let m2 = t2.join().unwrap().unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&m1, &m2));
        assert!(
            cache
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| c.last_used >= released_at)
        );

        // 2. A failed load lets a waiting request retry and populate the cache.
        cache.clear();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let t1 = {
            let cache = Arc::clone(&cache);
            let key = key1.clone();
            std::thread::spawn(move || {
                cache.get_or_load_local(&key, || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
                    Err(Error::Inference("transient load failure".into()))
                })
            })
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let t2 = {
            let cache = Arc::clone(&cache);
            let key = key1.clone();
            std::thread::spawn(move || {
                cache.get_or_load_local(&key, || {
                    Ok(vectors::TextModel::Ready(Box::new(FakeTextEmbedder::new(
                        "local-a", 4,
                    ))))
                })
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        release_tx.send(()).unwrap();
        assert!(t1.join().unwrap().is_err());
        assert!(t2.join().unwrap().unwrap().embedder().is_some());

        // 3. Key switch replaces the cached entry, and clear() empties the slot.
        let m2 = cache
            .get_or_load_local(&key2, || {
                Ok(vectors::TextModel::Ready(Box::new(FakeTextEmbedder::new(
                    "local-b", 4,
                ))))
            })
            .unwrap();
        assert!(m2.embedder().is_some());
        assert_eq!(
            cache
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .map(|c| c.key.model_id.as_str()),
            Some("local-b")
        );
        cache.clear();
        assert!(cache.slot.lock().unwrap().is_none());
    }

    #[test]
    fn get_transcript_cache_invalidates_on_meeting_and_person_edits() {
        let _guard = TRANSCRIPT_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let lib = Library::open_existing(&lib_dir).unwrap();
        let lib_for_edits = Library::open_existing(&lib_dir).unwrap();
        let person_id = {
            let pid = lib.new_person_id();
            let person = broscribe_core::schema::Person::new(pid.clone(), "Initial Cache Person");
            lib.write(|tx| {
                tx.save_person(&person)?;
                let mut m = tx.load_meeting(&id)?;
                m.speakers[0].person_id = Some(pid.clone());
                m.speakers[0].assignment = broscribe_core::schema::Assignment::Confirmed;
                tx.save_meeting(&m)
            })
            .unwrap();
            pid
        };

        let deps = deps(tmp.path());
        let (server, requests) = Server::new(&deps, lib, data_dir);
        serve_script(&deps, server, requests, move |mut c| async move {
            // Prime the transcript cache with page 0.
            c.call(
                1,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "offset": 0, "limit": 1 }),
            )
            .await;
            let p0 = c.ok(1).await;
            assert_eq!(p0["utterances"].as_array().unwrap().len(), 1);
            let orig_speaker = p0["utterances"][0]["speaker"].as_str().unwrap().to_string();

            // Page 1 hits the cache and returns the next segment cleanly.
            c.call(
                2,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "offset": 1, "limit": 1 }),
            )
            .await;
            let p1 = c.ok(2).await;
            assert_eq!(p1["utterances"].as_array().unwrap().len(), 1);
            assert_ne!(
                p1["utterances"][0]["segment_id"],
                p0["utterances"][0]["segment_id"]
            );

            // Renaming the referenced person invalidates the cached projection immediately.
            lib_for_edits
                .write(|tx| {
                    let mut person = tx.library().load_person(&person_id)?;
                    person.name = "Renamed Cache Person".into();
                    tx.save_person(&person)
                })
                .unwrap();
            c.call(
                3,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "offset": 0, "limit": 1 }),
            )
            .await;
            let after_rename = c.ok(3).await;
            assert_ne!(
                after_rename["utterances"][0]["speaker"].as_str().unwrap(),
                orig_speaker
            );
            assert_eq!(
                after_rename["utterances"][0]["speaker"],
                "Renamed Cache Person"
            );

            // Editing meeting.json invalidates the cached projection immediately.
            lib_for_edits
                .write(|tx| {
                    let mut m = tx.load_meeting(&id)?;
                    m.segments[0].text = "Updated utterance text".into();
                    tx.save_meeting(&m)
                })
                .unwrap();
            c.call(
                4,
                "get_transcript",
                json!({ "meeting_id": id.as_str(), "offset": 0, "limit": 1 }),
            )
            .await;
            let after_edit = c.ok(4).await;
            assert_eq!(
                after_edit["utterances"][0]["text"],
                "Updated utterance text"
            );
        });
    }

    #[test]
    fn get_transcript_cache_avoids_meeting_reads_and_handles_moves_duplicates_and_isolation() {
        let _guard = TRANSCRIPT_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let lib_a_dir = tmp.path().join("lib-a");
        let lib_b_dir = tmp.path().join("lib-b");
        let id = seed(&lib_a_dir);
        let lib_a = Library::open_existing(&lib_a_dir).unwrap();
        let lib_b = Library::open(&lib_b_dir).unwrap();

        // Give meeting in lib-a a named speaker and word timings so words,
        // speaker filters, and paging all exercise real data.
        let person_id = {
            let pid = lib_a.new_person_id();
            let person = broscribe_core::schema::Person::new(pid.clone(), "Cache Speaker");
            lib_a
                .write(|tx| {
                    tx.save_person(&person)?;
                    let mut m = tx.load_meeting(&id)?;
                    m.speakers[0].person_id = Some(pid.clone());
                    m.speakers[0].assignment = broscribe_core::schema::Assignment::Confirmed;
                    for seg in &mut m.segments {
                        seg.words = vec![broscribe_core::schema::Word {
                            start: seg.start,
                            end: seg.end,
                            text: seg.text.clone(),
                        }];
                    }
                    tx.save_meeting(&m)
                })
                .unwrap();
            pid
        };
        let params =
            |offset: Option<usize>, limit: Option<u32>, speaker: Option<&str>, words: bool| {
                TranscriptParams {
                    meeting_id: id.to_string(),
                    speaker: speaker.map(str::to_owned),
                    from: None,
                    to: None,
                    offset,
                    limit,
                    include_words: words,
                    translation: None,
                    format: TranscriptFormatParam::Json,
                }
            };

        // Cold miss reads meeting.json once (not twice via meeting_dir + load).
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        let full = transcript(&lib_a, &params(None, None, None, false)).unwrap();
        #[cfg(debug_assertions)]
        assert_eq!(broscribe_core::library::meeting_reads(), 1);
        let full_rows = full["utterances"].as_array().unwrap();
        assert!(full_rows.len() >= 2);

        // Warm paginated hits perform zero meeting.json reads (one folder scan
        // checks canonical folder selection without opening meeting.json), and
        // concatenated pages match the unpaged output exactly.
        let mut paged_rows = Vec::new();
        let mut offset = 0usize;
        loop {
            #[cfg(debug_assertions)]
            broscribe_core::library::reset_read_counters();
            let page = transcript(&lib_a, &params(Some(offset), Some(1), None, false)).unwrap();
            #[cfg(debug_assertions)]
            {
                assert_eq!(broscribe_core::library::meeting_reads(), 0);
                assert_eq!(broscribe_core::library::scan_meeting_folders_count(), 1);
            }
            paged_rows.extend(page["utterances"].as_array().unwrap().iter().cloned());
            match page["next_offset"].as_u64() {
                Some(next) => offset = next as usize,
                None => break,
            }
        }
        assert_eq!(paged_rows, *full_rows);

        // Speaker-filtered reads also hit the cache with zero meeting.json reads.
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        let by_speaker = transcript(
            &lib_a,
            &params(Some(0), Some(1), Some("Cache Speaker"), false),
        )
        .unwrap();
        #[cfg(debug_assertions)]
        {
            assert_eq!(broscribe_core::library::meeting_reads(), 0);
            assert_eq!(broscribe_core::library::scan_meeting_folders_count(), 1);
        }
        assert_eq!(by_speaker["utterances"].as_array().unwrap().len(), 1);

        // Requesting include_words: true does not reuse the wordless cache entry.
        let with_words = transcript(&lib_a, &params(Some(0), Some(1), None, true)).unwrap();
        assert!(
            with_words["utterances"][0]["words"]
                .as_array()
                .is_some_and(|w| !w.is_empty())
        );

        // Library isolation: same MeetingId in lib-b returns lib-b's transcript.
        let mut other = lib_a.load_meeting(&id).unwrap();
        other.segments[0].text = "Distinct library B line".into();
        lib_b
            .write(|tx| {
                tx.create_meeting_dir(&other)?;
                tx.save_meeting(&other)
            })
            .unwrap();
        let b_res = transcript(&lib_b, &params(Some(0), Some(1), None, false)).unwrap();
        assert_eq!(b_res["utterances"][0]["text"], "Distinct library B line");

        // Fresh global person resolution: adding an alias to a person is immediately seen.
        lib_a
            .write(|tx| {
                let mut person = tx.library().load_person(&person_id)?;
                person.aliases.push("FreshAlias".into());
                tx.save_person(&person)
            })
            .unwrap();
        let by_alias =
            transcript(&lib_a, &params(Some(0), Some(1), Some("FreshAlias"), false)).unwrap();
        assert_eq!(by_alias["utterances"].as_array().unwrap().len(), 1);

        // Relocating the meeting folder invalidates the cached path and serves the moved record.
        let orig_dir = lib_a.meeting_dir(&id).unwrap();
        let moved_dir = orig_dir
            .parent()
            .unwrap()
            .join(format!("2026-06-02-moved-{}", id.short_hex()));
        std::fs::rename(&orig_dir, &moved_dir).unwrap();
        let moved_res = transcript(&lib_a, &params(Some(0), Some(1), None, false)).unwrap();
        assert_eq!(moved_res["meeting_id"], id.as_str());

        // Creating a lexicographically earlier duplicate folder with the same ID takes precedence.
        let earlier_dir = lib_a_dir
            .join("2020")
            .join("01")
            .join(format!("2020-01-01-earlier-{}", id.short_hex()));
        std::fs::create_dir_all(&earlier_dir).unwrap();
        let mut earlier_meeting = lib_a.load_meeting_at(&moved_dir).unwrap();
        earlier_meeting.segments[0].text = "Earlier duplicate canonical line".into();
        std::fs::write(
            earlier_dir.join(broscribe_core::paths::MEETING_JSON),
            serde_json::to_vec(&earlier_meeting).unwrap(),
        )
        .unwrap();
        let dup_res = transcript(&lib_a, &params(Some(0), Some(1), None, false)).unwrap();
        assert_eq!(
            dup_res["utterances"][0]["text"],
            "Earlier duplicate canonical line"
        );

        // Deleting all folders for the meeting invalidates and evicts the cache entry.
        let canonical_a = std::fs::canonicalize(&lib_a_dir).unwrap();
        std::fs::remove_dir_all(&earlier_dir).unwrap();
        std::fs::remove_dir_all(&moved_dir).unwrap();
        let err = transcript(&lib_a, &params(Some(0), Some(1), None, false)).unwrap_err();
        assert_eq!(err.code(), "not_found");
        let still_cached = TRANSCRIPT_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| {
                e.key.library_root == canonical_a && e.key.meeting_id == id && !e.key.include_words
            });
        assert!(!still_cached, "stale deleted entry must be evicted");
    }

    #[test]
    fn table_command_routes_keep_deserialization_errors_and_empty_args() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        seed(&lib_dir);
        let deps = deps(tmp.path());
        let lib = Library::open_existing(&lib_dir).unwrap();
        let (server, requests) = Server::new(&deps, lib, data_dir);

        serve_script(&deps, server, requests, |mut c| async move {
            // Fixed-route tool works with omitted arguments.
            c.send(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "get_version" },
            }))
            .await;
            let version = c.ok(1).await;
            assert!(version["version"].is_string(), "{version}");

            // Parameterized table route surfaces unknown-field errors identically to #[tool].
            c.call(2, "get_speaker_samples", json!({ "unexpected": true }))
                .await;
            let bad = c.answer(2).await;
            assert_eq!(bad["result"]["isError"], json!(true), "{bad}");
            let text = bad["result"]["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                text.starts_with("failed to deserialize parameters:"),
                "{bad}"
            );
        });
    }

    #[test]
    fn read_search_caches_fused_ranking_across_pages() {
        use broscribe_core::index::VectorCache;
        use broscribe_models::text_embedding::{FakeTextEmbedder, TextEmbedder as _};

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let id = MeetingId::parse("m-000011").unwrap();
        let mut m = broscribe_core::schema::Meeting::new(
            id.clone(),
            broscribe_core::schema::Source::Recording,
            broscribe_core::schema::now(),
        );
        for (i, text) in [
            "budget alpha window",
            "budget beta window",
            "budget gamma window",
        ]
        .into_iter()
        .enumerate()
        {
            m.segments.push(broscribe_core::schema::Segment {
                original_text: None,
                speech_overlap: Vec::new(),
                id: i as u32,
                track: "mic".into(),
                speaker: Some(SpeakerId::new((i as u32 % 2) + 1).unwrap()),
                start: (i as f64) * 5.0,
                end: (i as f64) * 5.0 + 3.0,
                text: text.into(),
                words: Vec::new(),
            });
        }
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)
        })
        .unwrap();

        let model_id = "multilingual-e5-small";
        let mut config = Config::default();
        config.profile.text_embedding = model_id.into();
        let model_dir = broscribe_models::ModelStore::new(&data_dir)
            .model_dir(model_id)
            .unwrap();
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(
            model_dir.join(broscribe_models::store::VERIFIED_MARKER),
            b"{}",
        )
        .unwrap();
        let spec = vectors::resolve_local_text_model(&config, &data_dir).unwrap();
        let embedder = FakeTextEmbedder::new(model_id, 8);
        let query_vec = embedder.embed_query("budget").unwrap();

        let ro = Index::open_readonly(lib.root()).unwrap();
        let pending = ro.pending_windows(model_id, None).unwrap();
        assert_eq!(pending.len(), 3);
        let doc_vecs = embedder
            .embed(&pending.iter().map(|p| p.text.clone()).collect::<Vec<_>>())
            .unwrap();
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| {
            cache.insert_owned(
                tx,
                model_id,
                pending
                    .into_iter()
                    .zip(doc_vecs)
                    .map(|(p, v)| (p.text_sha256, v))
                    .collect(),
            )
        })
        .unwrap();

        let text_models = TextModelCache::default();
        *text_models.slot.lock().unwrap() = Some(CachedTextModel {
            key: spec.key,
            model: Arc::new(vectors::TextModel::Ready(Box::new(embedder))),
            last_used: std::time::Instant::now(),
        });

        let expected: Vec<u32> = Index::open_readonly(lib.root())
            .unwrap()
            .search(&SearchQuery {
                text: Some("budget".into()),
                mode: SearchMode::Hybrid,
                query_vector: Some(QueryVector {
                    model: model_id.into(),
                    vector: query_vec,
                }),
                ..SearchQuery::default()
            })
            .unwrap()
            .into_iter()
            .map(|h| h.segment_id)
            .collect();
        assert_eq!(expected.len(), 3);

        let d = deps(&data_dir);
        let kept = QueryVectors::default();
        let now = Utc::now();
        #[cfg(debug_assertions)]
        broscribe_core::index::reset_fused_ranking_calls();
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..3 {
            let params = SearchUtterancesParams {
                filters: SearchFilters {
                    query: Some("budget".into()),
                    page_size: Some(1),
                    cursor: cursor.take(),
                    ..SearchFilters::default()
                },
                meeting_id: None,
                mode: Some(SearchModeParam::Hybrid),
                order: false,
            };
            let prepared = prepare_search(
                &lib,
                &config,
                &data_dir,
                d.secrets.as_ref(),
                &d.execution,
                &kept,
                &text_models,
                params,
                now,
            )
            .unwrap();
            let index = Index::open_readonly(lib.root()).unwrap();
            let reply = read_search(&index, &kept, prepared).unwrap();
            let results = reply["results"].as_array().unwrap();
            assert_eq!(results.len(), 1);
            seen.push(results[0]["segment_id"].as_u64().unwrap() as u32);
            cursor = reply["next_cursor"].as_str().map(str::to_owned);
        }
        assert!(cursor.is_none());
        assert_eq!(seen, expected);
        #[cfg(debug_assertions)]
        assert_eq!(broscribe_core::index::fused_ranking_calls(), 1);
    }

    #[test]
    fn command_jobs_reuse_servers_warm_text_model_cache() {
        use broscribe_core::index::VectorCache;
        use broscribe_models::text_embedding::{FakeTextEmbedder, TextEmbedder};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingEmbedder {
            inner: FakeTextEmbedder,
            embed_calls: Arc<AtomicUsize>,
            query_calls: Arc<AtomicUsize>,
        }

        impl TextEmbedder for CountingEmbedder {
            fn model_key(&self) -> &str {
                self.inner.model_key()
            }

            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                self.embed_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.embed(texts)
            }

            fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
                self.query_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.embed_query(query)
            }

            fn embed_query_scoped(
                &self,
                query: &str,
                scope: &broscribe_models::outbound::RequestScope<'_>,
            ) -> Result<Vec<f32>> {
                self.query_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.embed_query_scoped(query, scope)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let model_id = "multilingual-e5-small";
        Config::update(&data_dir, |config| {
            config.profile.text_embedding = model_id.into();
            Ok(())
        })
        .unwrap();
        let config = Config::load(&data_dir).unwrap();
        let model_dir = broscribe_models::ModelStore::new(&data_dir)
            .model_dir(model_id)
            .unwrap();
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(
            model_dir.join(broscribe_models::store::VERIFIED_MARKER),
            b"{}",
        )
        .unwrap();
        let spec = vectors::resolve_local_text_model(&config, &data_dir).unwrap();

        let embed_calls = Arc::new(AtomicUsize::new(0));
        let query_calls = Arc::new(AtomicUsize::new(0));
        let lib = Library::open_existing(&lib_dir).unwrap();
        let ro = Index::open_readonly(lib.root()).unwrap();
        let pending = ro.pending_windows(model_id, None).unwrap();
        assert!(!pending.is_empty());
        let seed_embedder = FakeTextEmbedder::new(model_id, 8);
        let doc_vecs = seed_embedder
            .embed(&pending.iter().map(|p| p.text.clone()).collect::<Vec<_>>())
            .unwrap();
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| {
            cache.insert_owned(
                tx,
                model_id,
                pending
                    .into_iter()
                    .zip(doc_vecs)
                    .map(|(p, v)| (p.text_sha256, v))
                    .collect(),
            )
        })
        .unwrap();

        let cached_model = Arc::new(vectors::TextModel::Ready(Box::new(CountingEmbedder {
            inner: FakeTextEmbedder::new(model_id, 8),
            embed_calls: Arc::clone(&embed_calls),
            query_calls: Arc::clone(&query_calls),
        })));

        let deps = deps(tmp.path());
        let (server, requests) = Server::new(&deps, lib.clone(), data_dir.clone());
        *server.text_models.slot.lock().unwrap() = Some(CachedTextModel {
            key: spec.key.clone(),
            model: Arc::clone(&cached_model),
            last_used: std::time::Instant::now(),
        });
        let text_models = Arc::clone(&server.text_models);
        let meeting = id.clone();

        serve_script(&deps, server, requests, move |mut c| async move {
            // 1. Read CommandJob: `list_library_meetings(include_transcripts: true)`
            //    with a word absent from the title ("Pricing sync") enters
            //    `prepare_utterance_query` and must reuse `Server::text_models`.
            c.call(
                1,
                "list_library_meetings",
                json!({ "query": "memo", "include_transcripts": true }),
            )
            .await;
            let listed = c.ok(1).await;
            assert_eq!(listed["transcript_matches"].as_array().unwrap().len(), 1);

            // 2. Write CommandJob: `edit_transcript_text` refreshes vectors via
            //    `cmd::refresh_vectors` -> `vectors::refresh_publications_with`.
            c.call(
                2,
                "get_transcript",
                json!({ "meeting_id": meeting.as_str(), "include_words": true }),
            )
            .await;
            let tr = c.ok(2).await;
            let u0 = &tr["utterances"][0];
            c.call(
                3,
                "edit_transcript_text",
                json!({
                    "meeting_id": meeting.as_str(),
                    "edits": [{
                        "fingerprint": {
                            "track": u0["track"],
                            "start": u0["start"],
                            "end": u0["end"],
                            "text_sha256": u0["text_sha256"],
                        },
                        "text": "We should ship the updated pricing memo",
                    }]
                }),
            )
            .await;
            let _edited = c.ok(3).await;
        });

        assert_eq!(
            query_calls.load(Ordering::SeqCst),
            1,
            "list_library_meetings must reuse Server::text_models"
        );
        assert_eq!(
            embed_calls.load(Ordering::SeqCst),
            1,
            "edit_transcript_text vector refresh must reuse Server::text_models"
        );
        assert!(
            text_models
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|e| Arc::ptr_eq(&e.model, &cached_model)),
            "warm TextModelCache entry must remain intact"
        );

        // 3. Direct Ctx rebuild path (`cmd/write.rs`) also reuses `request_text_models`
        //    (supplying a request cancel flag so rebuild does not install a signal watcher).
        let paths = ServerRuntime::Test.resolve_paths(&deps, &data_dir).unwrap();
        let before_rebuild = embed_calls.load(Ordering::SeqCst);
        lib.write(|tx| {
            let mut m = tx.load_meeting(&id)?;
            m.segments[1].text = "Agreed the refreshed roadmap looks good".into();
            tx.save_meeting(&m)
        })
        .unwrap();
        let mut out = Vec::new();
        let mut err = std::io::sink();
        crate::Ctx::scoped(&deps, true, None, paths, None, &mut out, &mut err, |ctx| {
            ctx.request_library = Some(lib_dir.clone());
            ctx.request_cancel = Some(Arc::new(std::sync::atomic::AtomicBool::new(false)));
            ctx.request_text_models = Some(Arc::clone(&text_models));
            crate::cmd::dispatch(
                ctx,
                crate::cli::Command::Index {
                    action: crate::cli::IndexCmd::Rebuild {
                        dry_run: false,
                        expect_search: None,
                    },
                },
            )
        })
        .unwrap();
        assert_eq!(
            embed_calls.load(Ordering::SeqCst),
            before_rebuild + 1,
            "index rebuild must reuse request_text_models"
        );
    }

    #[test]
    fn search_utterances_omits_and_rejects_order_while_search_meetings_preserves_order() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let lib = Library::open(&lib_dir).unwrap();

        let make_meeting = |id: &str, title: &str, started: &str, text: &str| {
            let mut m = Meeting::new(
                MeetingId::parse(id).unwrap(),
                Source::Import,
                chrono::DateTime::parse_from_rfc3339(started).unwrap(),
            );
            m.title = Some(title.into());
            m.tags = vec!["roadmap".into()];
            m.segments.push(Segment {
                original_text: None,
                speech_overlap: Vec::new(),
                id: 0,
                track: "mixed".into(),
                speaker: Some(SpeakerId::new(1).unwrap()),
                start: 0.0,
                end: 4.0,
                text: text.into(),
                words: Vec::new(),
            });
            m.processing.status = ProcessingStatus::Done;
            m
        };
        let earlier = make_meeting(
            "m-000021",
            "Earlier roadmap",
            "2026-01-10T10:00:00Z",
            "First milestone discussion",
        );
        let later = make_meeting(
            "m-000022",
            "Later roadmap",
            "2026-02-20T10:00:00Z",
            "Second milestone discussion",
        );
        lib.write(|tx| {
            for m in [&earlier, &later] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
            }
            Index::rebuild(tx)
        })
        .unwrap();

        let deps = deps(tmp.path());
        let (server, requests) = Server::new(&deps, lib, data_dir);
        serve_script(&deps, server, requests, move |mut c| async move {
            // 1. Inspect published schemas: `order` is on `search_meetings` only.
            c.send(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .await;
            let tools = c.answer(1).await["result"]["tools"]
                .as_array()
                .unwrap()
                .clone();
            let meetings_schema = &tools
                .iter()
                .find(|t| t["name"] == "search_meetings")
                .unwrap()["inputSchema"];
            let utterances_schema = &tools
                .iter()
                .find(|t| t["name"] == "search_utterances")
                .unwrap()["inputSchema"];
            assert!(
                meetings_schema["properties"].get("order").is_some(),
                "search_meetings must advertise order: {meetings_schema}"
            );
            assert!(
                utterances_schema["properties"].get("order").is_none(),
                "search_utterances must not advertise order: {utterances_schema}"
            );
            assert!(
                utterances_schema
                    .get("$defs")
                    .and_then(Value::as_object)
                    .is_none_or(|defs| !defs.contains_key("MeetingOrderArg")),
                "search_utterances must not retain unused MeetingOrderArg def: {utterances_schema}"
            );

            // 2. `search_meetings` preserves newest/oldest sort and paged cursors.
            c.call(
                2,
                "search_meetings",
                json!({ "tag": "roadmap", "order": "oldest", "limit": 1 }),
            )
            .await;
            assert_eq!(c.ok(2).await["results"][0]["meeting_id"], "m-000021");

            c.call(
                3,
                "search_meetings",
                json!({ "tag": "roadmap", "order": "newest", "limit": 1 }),
            )
            .await;
            assert_eq!(c.ok(3).await["results"][0]["meeting_id"], "m-000022");

            c.call(
                4,
                "search_meetings",
                json!({ "tag": "roadmap", "order": "oldest", "page_size": 1 }),
            )
            .await;
            let p1 = c.ok(4).await;
            assert_eq!(p1["results"][0]["meeting_id"], "m-000021");
            let cursor = p1["next_cursor"].as_str().unwrap().to_owned();
            c.call(
                5,
                "search_meetings",
                json!({ "tag": "roadmap", "order": "oldest", "page_size": 1, "cursor": cursor }),
            )
            .await;
            let p2 = c.ok(5).await;
            assert_eq!(p2["results"][0]["meeting_id"], "m-000022");
            assert!(p2["next_cursor"].is_null());

            // 3. `search_utterances` rejects `order` (oldest/newest/null, unpaged/paged)
            //    with `invalid_input` instead of silently returning newest first.
            for (req_id, args) in [
                (
                    6,
                    json!({ "tag": "roadmap", "order": "oldest", "limit": 1 }),
                ),
                (
                    7,
                    json!({ "tag": "roadmap", "order": "newest", "limit": 1 }),
                ),
                (
                    8,
                    json!({ "tag": "roadmap", "order": "oldest", "page_size": 1 }),
                ),
                (9, json!({ "tag": "roadmap", "order": null, "limit": 1 })),
                (
                    10,
                    json!({ "tag": "roadmap", "order": null, "page_size": 1 }),
                ),
            ] {
                c.call(req_id, "search_utterances", args).await;
                let err = c.answer(req_id).await;
                assert_eq!(err["result"]["isError"], json!(true), "{err}");
                assert_eq!(
                    err["result"]["structuredContent"]["error"]["code"], "invalid_input",
                    "{err}"
                );
            }

            // 4. `search_utterances` without `order` keeps unpaged and paged behavior.
            c.call(
                11,
                "search_utterances",
                json!({ "tag": "roadmap", "limit": 1 }),
            )
            .await;
            assert_eq!(c.ok(11).await["results"][0]["meeting_id"], "m-000022");

            c.call(
                12,
                "search_utterances",
                json!({ "tag": "roadmap", "page_size": 1 }),
            )
            .await;
            let u1 = c.ok(12).await;
            assert_eq!(u1["results"][0]["meeting_id"], "m-000022");
            let u_cursor = u1["next_cursor"].as_str().unwrap().to_owned();
            c.call(
                13,
                "search_utterances",
                json!({ "tag": "roadmap", "page_size": 1, "cursor": u_cursor }),
            )
            .await;
            let u2 = c.ok(13).await;
            assert_eq!(u2["results"][0]["meeting_id"], "m-000021");
            assert!(u2["next_cursor"].is_null());
        });
    }

    #[test]
    fn retention_does_not_block_command_dispatch_and_drains_serialized_under_lease() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc as std_mpsc;

        // Part 1: While retention is blocked, CommandJob reads complete
        // immediately, and multiple retention jobs stay on one dedicated
        // `broscribe-mcp-retention` worker thread.
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let id = seed(&lib_dir);
        let test_deps = deps(tmp.path());
        let lib = Library::open_existing(&lib_dir).unwrap();
        let (mut server, requests) = Server::new(&test_deps, lib, data_dir);

        let (entered_tx, entered) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let call_num = Arc::new(AtomicUsize::new(0));
        let thread_ids = Arc::new(Mutex::new(Vec::new()));
        let hook_calls = Arc::clone(&call_num);
        let hook_threads = Arc::clone(&thread_ids);
        server.hooks.retention = Some(Arc::new(move || {
            assert_eq!(
                std::thread::current().name(),
                Some("broscribe-mcp-retention")
            );
            hook_threads
                .lock()
                .unwrap()
                .push(std::thread::current().id());
            if hook_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = entered_tx.send(());
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(BARRIER)
                    .expect("test releases retention worker");
            }
        }));

        let meeting = id.clone();
        serve_script(&test_deps, server, requests, move |mut c| async move {
            c.call(
                1,
                "name_speaker",
                json!({ "meeting_id": meeting.as_str(), "speaker_id": "S1", "person": "Ana Example" }),
            )
            .await;
            entered
                .recv_timeout(BARRIER)
                .expect("retention worker started first job");

            // Queue a second retention job behind the blocked first one.
            c.call(
                2,
                "name_speaker",
                json!({ "meeting_id": meeting.as_str(), "speaker_id": "S2", "person": "Bruno Example" }),
            )
            .await;

            // CommandJob-routed reads must complete immediately while retention is stalled.
            c.call(
                3,
                "show_meeting_record",
                json!({ "meeting_id": meeting.as_str() }),
            )
            .await;
            let shown = c.ok(3).await;
            assert_eq!(shown["id"], meeting.as_str());

            c.send(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "get_version" },
            }))
            .await;
            assert!(c.ok(4).await["version"].is_string());

            // Release the retention worker and collect both naming replies in either arrival order.
            release_tx.send(()).unwrap();
            let mut replies = BTreeMap::new();
            for req_id in [1i64, 2] {
                if let Some(msg) = c
                    .seen
                    .iter()
                    .find(|m| m["id"] == req_id && m.get("method").is_none())
                    .cloned()
                {
                    replies.insert(req_id, msg);
                }
            }
            while replies.len() < 2 {
                let line = tokio::time::timeout(BARRIER, c.lines.next_line())
                    .await
                    .expect("the server answers in time")
                    .unwrap()
                    .expect("the server is still connected");
                let msg: Value = serde_json::from_str(&line).unwrap();
                c.seen.push(msg.clone());
                if msg.get("method").is_none()
                    && let Some(req_id) = msg["id"].as_i64()
                    && (req_id == 1 || req_id == 2)
                {
                    replies.insert(req_id, msg);
                }
            }
            for req_id in [1i64, 2] {
                let answer = &replies[&req_id];
                assert_ne!(answer["result"]["isError"], json!(true), "{answer}");
                assert!(
                    answer["result"]["structuredContent"]["retention"].is_object(),
                    "{answer}"
                );
            }
        });

        let ids = thread_ids.lock().unwrap();
        assert_eq!(ids.len(), 2, "both retention jobs must run");
        assert_eq!(
            ids[0], ids[1],
            "retention must stay on a single worker thread"
        );

        // Part 2: Client disconnect while retention is stalled still keeps
        // `ModeLease` held past protocol teardown and completes `apply_targets`
        // before `run()` returns.
        let tmp2 = tempfile::tempdir().unwrap();
        let lib_dir2 = tmp2.path().join("library");
        let data_dir2 = tmp2.path().join("data");
        let id2 = seed(&lib_dir2);
        let lib2 = Library::open_existing(&lib_dir2).unwrap();
        let audio = lib2.meeting_dir(&id2).unwrap().join("audio.wav");
        std::fs::write(&audio, b"synthetic").unwrap();
        let suggested_person = lib2.new_person_id();
        lib2.write(|tx| {
            tx.save_person(&broscribe_core::schema::Person::new(
                suggested_person.clone(),
                "Cora Example",
            ))?;
            let mut m = tx.load_meeting(&id2)?;
            m.speakers[0].person_id = Some(suggested_person.clone());
            m.speakers[0].assignment = broscribe_core::schema::Assignment::Suggested;
            m.recording = Some(broscribe_core::schema::Recording {
                state: broscribe_core::schema::RecordingState::Available,
                handling: broscribe_core::schema::Handling::Copy,
                path: "audio.wav".into(),
                original_path: None,
                sha256: broscribe_core::schema::sha256_hex(b"synthetic"),
                source_sha256: None,
                sources: Vec::new(),
                bytes: 9,
                retention_override: None,
                delete_after: None,
            });
            tx.save_meeting(&m)
        })
        .unwrap();
        broscribe_core::ledger::Store::library(lib2.root())
            .record(
                &broscribe_core::ledger::Owner::Meeting(id2.clone()),
                &audio,
                broscribe_core::ledger::Kind::Recording,
            )
            .unwrap();
        Config::update(&data_dir2, |config| {
            config.mcp.enabled = Some(true);
            config.mcp.tools = Some(broscribe_core::config::McpToolsConfig::Preset(
                broscribe_core::config::McpToolsPreset::All,
            ));
            config.retention = broscribe_core::config::Retention::DeleteImmediately {
                wait_until_named: false,
            };
            Ok(())
        })
        .unwrap();

        let (entered2_tx, entered2) = std_mpsc::channel();
        let (release2_tx, release2_rx) = std_mpsc::channel::<()>();
        let release2_rx = Mutex::new(release2_rx);
        let (teardown_tx, teardown_rx) = std_mpsc::channel();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (done_tx, done_rx) = std_mpsc::channel();
        let server_root = tmp2.path().to_path_buf();
        let server_lib = lib_dir2.clone();
        let server_data = data_dir2.clone();
        let server_thread = std::thread::spawn(move || {
            let d = deps(&server_root);
            let lease = broscribe_core::maintenance::ModeLease::acquire_with_claims(
                &server_data,
                broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                Some(&d.paths.profile_claims()),
            )
            .unwrap();
            let lib = Library::open_existing(&server_lib).unwrap();
            let (mut server, requests) = Server::new(&d, lib, server_data);
            server.hooks.retention = Some(Arc::new(move || {
                let _ = entered2_tx.send(());
                release2_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(BARRIER)
                    .expect("test releases draining retention");
            }));
            server.hooks.commands_closed = Some(Arc::new(move || {
                let _ = teardown_tx.send(());
            }));
            let (reader, writer) = tokio::io::split(server_io);
            let res = run(&d, server, requests, reader, writer, ServerRuntime::Test);
            drop(lease);
            let _ = done_tx.send(res);
        });

        let client_person = suggested_person.to_string();
        let client = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let mut c = RawClient::connect(client_io).await;
                    c.call(
                        1,
                        "reject_speaker",
                        json!({
                            "meeting_id": id2.as_str(),
                            "speaker_id": "S1",
                            "person": client_person,
                        }),
                    )
                    .await;
                    entered2
                        .recv_timeout(BARRIER)
                        .expect("retention started before client disconnects");
                    // Disconnect with retention still blocked.
                    drop(c);
                });
        });
        client.join().unwrap();

        // Synchronize deterministically on protocol teardown completing and
        // closing the command dispatcher while the retention worker is still blocked.
        teardown_rx
            .recv_timeout(BARRIER)
            .expect("protocol tore down and closed command queue");
        assert!(
            done_rx.try_recv().is_err(),
            "run() must not return while retention is still draining"
        );
        assert!(
            broscribe_core::maintenance::ModeChange::acquire(&data_dir2).is_err(),
            "ModeLease must stay held past protocol teardown while retention drains"
        );
        assert!(
            audio.exists(),
            "recording stays in place until retention unblocks"
        );

        release2_tx.send(()).unwrap();
        done_rx
            .recv_timeout(BARRIER)
            .expect("server finishes once retention drains")
            .unwrap();
        server_thread.join().unwrap();
        assert!(
            !audio.exists(),
            "retention::apply_targets must complete deletion before run() returns"
        );
        assert!(
            broscribe_core::maintenance::ModeChange::acquire(&data_dir2).is_ok(),
            "ModeLease must be released after retention drains"
        );
    }
}
