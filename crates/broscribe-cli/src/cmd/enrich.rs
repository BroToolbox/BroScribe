//! `enrich <meeting>|--all [--provider id] [--model m] [--yes]
//! [--instructions-stdin] [--template <id>|--no-template]`,
//! `enrich <meeting> --queue`, `enrich instructions show|set --stdin|clear`,
//! `enrich template show|set <id>|clear` and the enrichment that follows
//! imports (plan M2 §2, §9.8): single imports enrich on their own when
//! `auto_enrich = "new"` and a provider is enabled with consent; batches
//! (folders, manifests) only with `--enrich`. Transcript text goes only to
//! providers the user enabled.
//!
//! Instructions (what summaries should focus on) come from stdin for one run
//! (empty text: none) or, without `--instructions-stdin`, from the saved
//! `[enrichment] instructions`, read when the run starts; never from argv.
//!
//! Every enrichment holds the meeting's `enrich` queue job: `--queue` leaves
//! it to the background worker; the synchronous form claims it and runs it
//! here, so two requests for one meeting never run at once (`library_busy`).
//! The first Ctrl-C (or SIGTERM) stops a synchronous run before its next
//! provider call and marks its job failed; a second one quits at once.
//! `--all` stopped that way still reports what it finished: the meetings
//! enriched (and saved) before the interruption keep their results and get
//! their search vectors and retention, the meeting in flight saved nothing
//! and the rest were not started; the report says `"status":
//! "interrupted"` and the exit code is 130.

use std::io::IsTerminal;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::config::{Config, validate_model_name};
use broscribe_core::confirmation::{self, Preview};
use broscribe_core::index::Index;
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::schema::{ImportKind, Meeting};
use broscribe_core::templates;
use broscribe_core::{Error, Library, MeetingId, Result, ops};
use broscribe_models::llm::ProviderRegistry;
use broscribe_pipeline::Env;
use broscribe_pipeline::enrich::{
    EnrichOutcome, InteractiveEnrich, SUMMARY_ALREADY_EXISTS, auto_enrich_applies, enqueue_enrich,
    enqueue_enrich_request, enqueue_requested_enrich, llm_confirmation, run_enrich_interactive,
};
use broscribe_pipeline::retention::PublicationConfirmation;
use serde_json::{Value, json};

use super::{confirm_on_terminal, meeting_id};
use crate::cli::{DefaultTemplateCmd, EnrichArgs, InstructionsCmd};
use crate::{Ctx, to_value};

/// Exit code of an `enrich --all` the user interrupted, after it reported
/// what it finished (as a shell reports a command stopped by Ctrl-C).
const INTERRUPTED_EXIT: i32 = 130;

pub(super) fn env<'a>(ctx: &'a Ctx<'_>, lib: &'a Library, config: &'a Config) -> Env<'a> {
    Env {
        lib,
        config,
        decoders: &ctx.deps.decoder,
        probe: ctx.deps.process.as_ref(),
        execution: &ctx.deps.execution,
        progress: Some(ctx.pipeline_progress()),
    }
}

/// Sets `cancelled` on the first interrupt or termination request, telling
/// the user `notice` (what stops, and when); exits with 130 on the second
/// (the job's lease then goes stale and the queue marks it failed, never
/// re-running it). Returns once the signal handlers are installed, so a
/// Ctrl-C during the work that follows is always this watcher's.
pub(super) fn watch_interrupts(
    cancelled: Arc<AtomicBool>,
    notice: &'static str,
    notes: crate::BackgroundNotes,
) {
    use broscribe_platform_native::ipc::termination;
    use std::task::Poll;
    let (armed, listening) = std::sync::mpsc::sync_channel::<()>(1);
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async {
            // The first poll installs the handlers.
            let mut first = std::pin::pin!(termination());
            let polled = std::future::poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx))).await;
            let _ = armed.send(());
            let signalled = match polled {
                Poll::Ready(result) => result,
                Poll::Pending => first.await,
            };
            if signalled.is_err() {
                return;
            }
            cancelled.store(true, Ordering::SeqCst);
            notes.push(notice.to_owned());
            if termination().await.is_ok() {
                std::process::exit(130);
            }
        });
    });
    // Also returns when the watcher could not start (its sender dropped).
    let _ = listening.recv();
}

/// What the first Ctrl-C does to a synchronous enrichment or template run.
pub(super) const PROVIDER_STOP_NOTICE: &str = "Stopping before the next provider call; press \
     Ctrl-C again to quit now (the job is then marked failed).";

fn has_input(meeting: &Meeting) -> bool {
    meeting.segments.iter().any(|s| !s.text.trim().is_empty())
        || meeting.notes.iter().any(|n| !n.text.trim().is_empty())
        || !meeting.bookmarks.is_empty()
}

fn eligible_for_enrichment(meeting: &Meeting, missing_only: bool) -> bool {
    meeting.import_kind == ImportKind::Meeting
        && if missing_only {
            meeting.enrichment.is_none()
        } else {
            meeting.enrichment.is_none() || ops::enrichment_is_stale(meeting)
        }
        && has_input(meeting)
}

/// Meetings with transcript or user context and no current enrichment.
fn meetings_to_enrich(lib: &Library, missing_only: bool) -> Result<Vec<TranscriptRevision>> {
    let mut revisions = Vec::new();
    let mut capture_verified =
        |dir: &std::path::Path, expected_id: &broscribe_core::MeetingId| -> Result<()> {
            let meeting = lib.load_meeting_at(dir)?;
            if meeting.id == *expected_id && eligible_for_enrichment(&meeting, missing_only) {
                revisions.push(TranscriptRevision::capture(&meeting)?);
            }
            Ok(())
        };
    if missing_only {
        // Scan the authoritative files for both preview and execution. A
        // preview must not use Index::open_readonly, which can migrate.
        for dir in lib.list_meeting_dirs()? {
            let probe = lib.load_meeting_without_words_at(&dir)?;
            if eligible_for_enrichment(&probe, true) {
                capture_verified(&dir, &probe.id)?;
            }
        }
        revisions.sort_by(|a, b| a.meeting().cmp(b.meeting()));
        revisions.dedup_by(|a, b| a.meeting() == b.meeting());
    } else {
        let index = Index::open_readonly(lib.root())?;
        let pending = Index::pending_review_state(lib.root())?;
        if !pending.rebuild {
            let mut seen = std::collections::HashSet::new();
            let mut lookup = None;
            let mut find = |id: &MeetingId| -> Result<Option<(std::path::PathBuf, Meeting)>> {
                if lookup.is_none() {
                    lookup = Some(lib.meeting_lookup_tolerant()?);
                }
                match lookup.as_ref().expect("initialized").find_without_words(id) {
                    Ok(found) => Ok(Some(found)),
                    Err(Error::NotFound(_)) => Ok(None),
                    Err(e) => Err(e),
                }
            };
            for (id, rel_dir) in index.unenriched_meeting_dirs()? {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let dir = lib.root().join(&rel_dir);
                let probe = match lib.load_meeting_without_words_at(&dir) {
                    Ok(m) if m.id == id => Some((dir, m)),
                    _ => find(&id)?,
                };
                if let Some((dir, probe)) = probe
                    && eligible_for_enrichment(&probe, false)
                {
                    capture_verified(&dir, &id)?;
                }
            }
            for id in pending.meetings {
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some((dir, probe)) = find(&id)?
                    && eligible_for_enrichment(&probe, false)
                {
                    capture_verified(&dir, &id)?;
                }
            }
        } else {
            let lookup = lib.meeting_lookup_tolerant()?;
            for id in index.meeting_ids()? {
                let (dir, probe) = lookup.find_without_words(&id)?;
                if eligible_for_enrichment(&probe, false) {
                    capture_verified(&dir, &id)?;
                }
            }
        }
    }
    Ok(revisions)
}

fn manifest_entry_matches(
    entry: &broscribe_pipeline::manifest::ManifestMeeting,
    hash: Option<&broscribe_pipeline::batch::EntryHash>,
    path: &std::path::Path,
    meeting: &Meeting,
    canonical_original: Option<&std::path::Path>,
) -> bool {
    let Some(recording) = &meeting.recording else {
        return false;
    };
    if entry
        .source_id
        .as_ref()
        .zip(meeting.source_id.as_ref())
        .is_some_and(|(a, b)| a != b)
    {
        return false;
    }
    if let Some(hash) = hash {
        hash.matches(recording)
    } else {
        // The import may have consumed its source; use its durable
        // source ID or original path in that case.
        entry
            .source_id
            .as_ref()
            .is_some_and(|id| meeting.source_id.as_ref() == Some(id))
            || canonical_original.is_some_and(|p| p == path)
    }
}

/// Selects completed entries of this manifest only, including resumed
/// imports whose source was moved or deleted by retention. Existing audio
/// is matched by content, not merely by its file name.
pub(super) fn unenriched_manifest_meetings(
    lib: &Library,
    manifest: &broscribe_pipeline::manifest::Manifest,
) -> Result<Vec<TranscriptRevision>> {
    struct Candidate {
        dir: std::path::PathBuf,
        id: MeetingId,
        source_id: Option<String>,
        recording: broscribe_core::schema::Recording,
        canonical_original: Option<std::path::PathBuf>,
    }

    let mut candidates = Vec::new();
    for dir in lib.list_meeting_dirs()? {
        let m = lib.load_meeting_without_words_at(&dir)?;
        if m.processing.status == broscribe_core::schema::ProcessingStatus::Done
            && eligible_for_enrichment(&m, false)
            && let Some(recording) = m.recording
        {
            let canonical_original = recording
                .original_path
                .as_ref()
                .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()));
            candidates.push(Candidate {
                dir,
                id: m.id,
                source_id: m.source_id,
                recording,
                canonical_original,
            });
        }
    }
    // Index lightweight candidates by digest, source_id and original path so
    // matching stays O(E + M) instead of O(E × M) while preserving exact
    // directory scan order and full-record verification on hits.
    let mut by_sha: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    let mut by_source_id: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    let mut by_original: std::collections::HashMap<&std::path::Path, Vec<usize>> =
        std::collections::HashMap::new();
    for (idx, c) in candidates.iter().enumerate() {
        by_sha
            .entry(c.recording.sha256.as_str())
            .or_default()
            .push(idx);
        if let Some(src_sha) = c.recording.source_sha256.as_deref()
            && src_sha != c.recording.sha256.as_str()
        {
            by_sha.entry(src_sha).or_default().push(idx);
        }
        if let Some(sid) = c.source_id.as_deref() {
            by_source_id.entry(sid).or_default().push(idx);
        }
        if let Some(orig) = c.canonical_original.as_deref() {
            by_original.entry(orig).or_default().push(idx);
        }
    }

    let mut revisions: Vec<TranscriptRevision> = Vec::new();
    let mut seen_ids: std::collections::HashSet<MeetingId> = std::collections::HashSet::new();
    for entry in &manifest.meetings {
        let path = entry
            .audio_path
            .canonicalize()
            .unwrap_or_else(|_| entry.audio_path.clone());
        let sources_exist = if entry.sources.is_empty() {
            entry.audio_path.is_file()
        } else {
            entry.sources.iter().all(|source| source.path.is_file())
        };
        let hash = sources_exist
            .then(|| broscribe_pipeline::batch::entry_hash(entry))
            .transpose()?;
        let mut matched_indices: Vec<usize> = Vec::new();
        if let Some(hash) = &hash {
            for h in hash.hashes() {
                if let Some(list) = by_sha.get(h) {
                    matched_indices.extend_from_slice(list);
                }
            }
        } else {
            if let Some(sid) = entry.source_id.as_deref()
                && let Some(list) = by_source_id.get(sid)
            {
                matched_indices.extend_from_slice(list);
            }
            if let Some(list) = by_original.get(path.as_path()) {
                matched_indices.extend_from_slice(list);
            }
        }
        matched_indices.sort_unstable();
        matched_indices.dedup();
        for idx in matched_indices {
            let c = &candidates[idx];
            if entry
                .source_id
                .as_ref()
                .zip(c.source_id.as_ref())
                .is_some_and(|(a, b)| a != b)
            {
                continue;
            }
            if seen_ids.contains(&c.id) {
                continue;
            }
            let full = lib.load_meeting_at(&c.dir)?;
            let full_original = full
                .recording
                .as_ref()
                .and_then(|r| r.original_path.as_ref())
                .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()));
            if full.id == c.id
                && full.processing.status == broscribe_core::schema::ProcessingStatus::Done
                && eligible_for_enrichment(&full, false)
                && manifest_entry_matches(
                    entry,
                    hash.as_ref(),
                    &path,
                    &full,
                    full_original.as_deref(),
                )
            {
                seen_ids.insert(c.id.clone());
                revisions.push(TranscriptRevision::capture(&full)?);
            }
        }
    }
    Ok(revisions)
}

fn outcome_line(o: &EnrichOutcome) -> String {
    let mut line = format!(
        "Enriched {} with {}: {} decision(s), {} action(s), {} topic(s)",
        o.meeting_id, o.provider, o.decisions, o.actions, o.topics
    );
    if o.user_status_kept > 0 {
        line.push_str(&format!(
            ", {} user-set status(es) kept",
            o.user_status_kept
        ));
    }
    if o.stale_user_actions > 0 {
        line.push_str(&format!(
            ", {} user-set action(s) no longer produced (kept)",
            o.stale_user_actions
        ));
    }
    if o.stale {
        line.push_str(" (the transcript changed meanwhile: marked stale)");
    }
    for issue in &o.issues {
        line.push_str(&format!("\nNote: {issue}"));
    }
    if !o.needs_review.is_empty() {
        line.push_str("\nNeeds review (speaker references cleared by concurrent analysis):");
        for r in &o.needs_review {
            line.push_str(&format!("\n  {r}"));
        }
    }
    line
}

/// What the synchronous runs over `ids` gave.
#[derive(Debug, Default)]
struct Batch {
    /// Enriched and saved under their jobs' leases.
    done: Vec<EnrichOutcome>,
    /// `{meeting_id, job_id}`: a worker claimed the job first.
    queued: Vec<Value>,
    skipped_existing: usize,
    /// `{meeting_id, code, message}` (`--all` only; one meeting fails the
    /// command instead).
    failed: Vec<Value>,
    /// `{meeting_id, code, message}` of the run the interruption stopped:
    /// nothing was saved for it (`--all` only).
    interrupted: Option<Value>,
    /// Meetings never started because of the interruption (`--all` only).
    not_started: Vec<MeetingId>,
}

impl Batch {
    /// The interruption left work undone. A Ctrl-C after the last meeting
    /// was saved stopped nothing.
    fn stopped(&self) -> bool {
        self.interrupted.is_some() || !self.not_started.is_empty()
    }
}

/// Runs `run_one` for each of `ids` in order until `cancelled`. With one
/// meeting (`all == false`) any error is the command's error, as before;
/// with `--all`, an error while `cancelled` is set is the interrupted run
/// (the rest are `not_started`) and any other is listed under `failed`.
fn enrich_each(
    ids: &[MeetingId],
    all: bool,
    cancelled: &AtomicBool,
    mut run_one: impl FnMut(&MeetingId) -> Result<InteractiveEnrich>,
) -> Result<Batch> {
    let mut batch = Batch::default();
    for (i, id) in ids.iter().enumerate() {
        if cancelled.load(Ordering::SeqCst) {
            batch.not_started.extend_from_slice(&ids[i..]);
            break;
        }
        match run_one(id) {
            // Published under the job's lease: durable even when the
            // interruption came during the run.
            Ok(InteractiveEnrich::Ran(o)) => batch.done.push(*o),
            Ok(InteractiveEnrich::Queued(job)) => {
                batch
                    .queued
                    .push(json!({ "meeting_id": id, "job_id": job }));
            }
            Err(e)
                if !all
                    || (e.code() == confirmation::CHANGED_CODE
                        && batch.done.is_empty()
                        && batch.queued.is_empty()) =>
            {
                return Err(e);
            }
            Err(e) if e.code() == confirmation::CHANGED_CODE => {
                batch
                    .failed
                    .push(json!({ "meeting_id": id, "code": e.code(), "message": e.to_string() }));
                batch.not_started.extend_from_slice(&ids[i + 1..]);
                break;
            }
            Err(e) if e.code() == SUMMARY_ALREADY_EXISTS => batch.skipped_existing += 1,
            Err(e) if cancelled.load(Ordering::SeqCst) => {
                batch.interrupted = Some(json!({
                    "meeting_id": id, "code": e.code(), "message": e.to_string()
                }));
                batch.not_started.extend_from_slice(&ids[i + 1..]);
                break;
            }
            Err(e) => batch.failed.push(json!({
                "meeting_id": id, "code": e.code(), "message": e.to_string()
            })),
        }
    }
    Ok(batch)
}

fn summary_destinations(
    ctx: &Ctx<'_>,
    config: &Config,
    a: &EnrichArgs,
    expected: Option<&str>,
) -> Result<Preview<Vec<String>>> {
    use broscribe_models::outbound::llm_preview;
    confirmation::admit(expected, || {
        let registry = ProviderRegistry::load(ctx.data_dir())?;
        llm_preview(config, &registry, a.provider.as_deref()).map_err(|error| {
            if expected.is_some() {
                confirmation::changed()
            } else {
                error
            }
        })
    })
}

fn bulk_preview(
    ctx: &Ctx<'_>,
    lib: &Library,
    config: &Config,
    a: &EnrichArgs,
    revisions: &[TranscriptRevision],
) -> Result<Preview<Value>> {
    let count = revisions.len();
    let template_id = match a.template_choice() {
        Some("") => None,
        Some(id) => Some(id),
        None => config
            .enrichment
            .default_template
            .as_deref()
            .filter(|id| !id.is_empty()),
    };
    let mut report = json!({
        "dry_run": true,
        "meetings": count,
        "template": template_id.map(|id| {
            let name = templates::get(ctx.data_dir(), id).ok().map(|t| t.name);
            json!({ "id": id, "name": name })
        }),
    });
    if count > 0 {
        match summary_destinations(ctx, config, a, None) {
            Ok(preview) => {
                report["summary_providers"] = json!(preview.label);
                report["provider_confirmation"] = json!(preview.token);
            }
            Err(error) => report["summary_provider_issue"] = json!(error.to_string()),
        }
        let ids: Vec<_> = revisions
            .iter()
            .map(|revision| revision.meeting().clone())
            .collect();
        report["after_save"] = super::after_identity_preview(ctx, lib, config, &ids)?;
    }
    super::maintenance_preview(
        lib,
        "bulk-summary",
        report,
        &(revisions, &a.provider, &a.model, template_id),
    )
}

pub(super) fn run(ctx: &mut Ctx<'_>, a: EnrichArgs) -> Result<()> {
    if let Some(m) = &a.model {
        validate_model_name(m)?;
    }
    if let Some(id) = &a.retry_template {
        // Keep the worker's Standard fallback for a deleted template on retry.
        templates::validate_id(id)?;
    }
    if let Some(id) = &a.template {
        templates::validate_id(id)?;
        templates::get(ctx.data_dir(), id)?;
    }
    let instructions = if a.instructions_stdin {
        Some(ctx.input_text("enrich --instructions-stdin")?)
    } else {
        None
    };
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    if a.queue {
        return queue(ctx, &lib, &a, instructions.as_deref());
    }
    let select_revisions = || match (&a.meeting, a.all) {
        (Some(m), false) => Ok(vec![TranscriptRevision::capture(
            &lib.load_meeting(&meeting_id(m)?)?,
        )?]),
        (None, true) => meetings_to_enrich(&lib, a.missing_only),
        _ => Err(Error::InvalidInput("give one meeting ID or --all".into())),
    };
    if a.dry_run {
        let revisions = select_revisions()?;
        let count = revisions.len();
        let value = super::preview_value(bulk_preview(ctx, &lib, &config, &a, &revisions)?);
        return ctx.emit(value, |out| {
            writeln!(out, "{count} meeting(s) would be summarised.")
        });
    }
    let (config, revisions, destinations, search) = if let Some(expected) = &a.expect_preview {
        lib.admit(|| {
            ctx.check_request_cancelled()?;
            let config = ctx.config()?;
            let revisions = select_revisions()?;
            let shown = confirmation::admit(Some(expected.as_str()), || {
                bulk_preview(ctx, &lib, &config, &a, &revisions)
            })?
            .label;
            let number = revisions.len();
            let destinations = if number == 0 {
                None
            } else {
                let token = shown["provider_confirmation"]
                    .as_str()
                    .ok_or_else(confirmation::changed)?;
                if a.expect_providers
                    .as_deref()
                    .is_some_and(|expected| expected != token)
                {
                    return Err(confirmation::changed());
                }
                Some(Preview {
                    label: serde_json::from_value(shown["summary_providers"].clone())
                        .map_err(|_| confirmation::changed())?,
                    token: token.to_owned(),
                })
            };
            let search = &shown["after_save"];
            if a.expect_search
                .as_deref()
                .is_some_and(|expected| search["search_confirmation"].as_str() != Some(expected))
            {
                return Err(confirmation::changed());
            }
            Ok((config, revisions, destinations, search.clone()))
        })?
    } else if a.expect_search.is_some() || a.expect_providers.is_some() {
        lib.admit(|| {
            ctx.check_request_cancelled()?;
            let config = ctx.config()?;
            let revisions = select_revisions()?;
            let destinations =
                summary_destinations(ctx, &config, &a, a.expect_providers.as_deref())?;
            let search = confirmation::admit(a.expect_search.as_deref(), || {
                broscribe_pipeline::vectors::search_preview(&config, ctx.data_dir())
            })?;
            let search = json!({
                "remote_search_provider": search.label,
                "search_confirmation": search.token,
            });
            Ok((config, revisions, Some(destinations), search))
        })?
    } else {
        let revisions = select_revisions()?;
        let destinations = summary_destinations(ctx, &config, &a, None)?;
        let search = super::search_preview(ctx, &config)?;
        (config, revisions, Some(destinations), search)
    };
    let ids: Vec<_> = revisions
        .iter()
        .map(|revision| revision.meeting().clone())
        .collect();
    if a.all && !ids.is_empty() && !a.yes {
        let search = search["remote_search_provider"]
            .as_str()
            .map_or_else(String::new, |name| {
                format!(" Missing search vectors can send transcript excerpts to {name}.")
            });
        let names = destinations
            .as_ref()
            .map_or_else(String::new, |shown| shown.label.join(", "));
        let question = format!(
            "Send the transcripts of {} meeting(s) to {names}?{search} [y/N]",
            ids.len(),
        );
        let interactive = !ctx.json && std::io::stdin().is_terminal();
        if !interactive {
            return Err(Error::InvalidInput(format!(
                "enrich --all would send {} meeting(s) to {names}; add --yes to confirm",
                ids.len(),
            )));
        }
        if !confirm_on_terminal(ctx, &question)? {
            return Err(Error::InvalidInput("nothing was enriched".into()));
        }
    }
    let expected_search = a.expect_search.as_deref().or_else(|| {
        (a.expect_preview.is_some() || (a.all && !a.yes))
            .then(|| search["search_confirmation"].as_str())
            .flatten()
    });
    let retention = search["retention"]["preview_confirmation"]
        .as_str()
        .map(|token| PublicationConfirmation {
            scope: ids.clone(),
            token: token.to_owned(),
        });
    let cancelled = Arc::new(AtomicBool::new(false));
    if !ids.is_empty() {
        watch_interrupts(
            cancelled.clone(),
            PROVIDER_STOP_NOTICE,
            ctx.background_notes(),
        );
    }
    let revisions_by_meeting: std::collections::HashMap<_, _> =
        revisions.iter().map(|rev| (rev.meeting(), rev)).collect();
    let batch_template = a.template_choice().map(str::to_owned).or_else(|| {
        a.expect_preview.as_ref().map(|_| {
            config
                .enrichment
                .default_template
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or("")
                .to_owned()
        })
    });
    let batch = enrich_each(&ids, a.all, &cancelled, |id| {
        let provider_token = a
            .expect_providers
            .as_deref()
            .or_else(|| destinations.as_ref().map(|shown| shown.token.as_str()));
        run_enrich_interactive(
            &env(ctx, &lib, &config),
            ctx.data_dir(),
            ctx.deps.secrets.as_ref(),
            revisions_by_meeting[id],
            a.provider.as_deref(),
            a.model.as_deref(),
            instructions.as_deref(),
            batch_template.as_deref(),
            &cancelled,
            a.missing_only,
            provider_token,
            retention.as_ref(),
            || check_summary_admission(ctx, &a, expected_search, provider_token).map(drop),
        )
    })?;
    // Follow-ups of what was saved, interrupted or not (a second Ctrl-C
    // still quits at once).
    let publications: Vec<_> = batch
        .done
        .iter()
        .filter_map(|outcome| outcome.publication.clone())
        .collect();
    let retention_result =
        super::retain_confirmed_publications(ctx, &lib, &publications, retention.as_ref());
    if !a.all
        && let [only] = batch.queued.as_slice()
    {
        // The background worker claimed the job first: it runs it.
        let job = only["job_id"].clone();
        return ctx.emit(json!({ "queued": true, "job_id": job }), |out| {
            writeln!(
                out,
                "The background worker is enriching {}: job {}",
                ids[0],
                job.as_str().unwrap_or_default()
            )
        });
    }
    let stopped = batch.stopped();
    let mut value = json!({
        "status": if stopped { "interrupted" } else { "complete" },
        "enriched": to_value(&batch.done)?,
        "failed": batch.failed,
    });
    if let Some(result) = retention_result {
        value["retention"] = result;
    }
    if a.missing_only {
        value["skipped_existing"] = json!(batch.skipped_existing);
    }
    if a.all {
        value["queued"] = json!(batch.queued);
        value["interrupted"] = batch.interrupted.clone().unwrap_or(Value::Null);
        value["not_started"] = json!(batch.not_started);
    }
    ctx.emit(value, |out| write_batch(out, ids.is_empty(), &batch))?;
    if stopped {
        ctx.exit_code = Some(INTERRUPTED_EXIT);
    }
    Ok(())
}

fn write_batch(out: &mut dyn std::io::Write, none: bool, b: &Batch) -> std::io::Result<()> {
    if none {
        writeln!(out, "Nothing to enrich.")?;
    }
    for o in &b.done {
        writeln!(out, "{}", outcome_line(o))?;
    }
    for q in &b.queued {
        writeln!(
            out,
            "Left to the background worker {}: job {}",
            q["meeting_id"].as_str().unwrap_or_default(),
            q["job_id"].as_str().unwrap_or_default()
        )?;
    }
    if b.skipped_existing > 0 {
        writeln!(
            out,
            "Skipped {} meeting(s) that already have a summary.",
            b.skipped_existing
        )?;
    }
    for f in &b.failed {
        writeln!(
            out,
            "Failed {}: [{}] {}",
            f["meeting_id"].as_str().unwrap_or_default(),
            f["code"].as_str().unwrap_or_default(),
            f["message"].as_str().unwrap_or_default()
        )?;
    }
    if let Some(i) = &b.interrupted {
        writeln!(
            out,
            "Interrupted {}: nothing was saved for it.",
            i["meeting_id"].as_str().unwrap_or_default()
        )?;
    }
    if !b.not_started.is_empty() {
        let ids: Vec<String> = b.not_started.iter().map(ToString::to_string).collect();
        writeln!(
            out,
            "Not started (interrupted): {} meeting(s): {}",
            ids.len(),
            ids.join(", ")
        )?;
    }
    Ok(())
}

/// `enrich <meeting> --queue`: enqueues (or restarts a finished) `enrich`
/// job for the background worker and wakes it. `library_busy` while one
/// is queued or running. No provider is opened here; the worker checks
/// consent again when it starts.
fn check_summary_admission(
    ctx: &Ctx<'_>,
    a: &EnrichArgs,
    search: Option<&str>,
    providers: Option<&str>,
) -> Result<String> {
    ctx.check_request_cancelled()?;
    let config = ctx.config()?;
    if let Some(search) = search {
        broscribe_pipeline::vectors::admit_search(&config, ctx.data_dir(), Some(search))?;
    }
    Ok(summary_destinations(ctx, &config, a, providers)?.token)
}

fn queue(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    a: &EnrichArgs,
    instructions: Option<&str>,
) -> Result<()> {
    let id = meeting_id(
        a.meeting
            .as_deref()
            .ok_or_else(|| Error::InvalidInput("--queue needs one meeting ID".into()))?,
    )?;
    let (job, baseline, run) = lib.write_admitted(
        || {
            check_summary_admission(
                ctx,
                a,
                a.expect_search.as_deref(),
                a.expect_providers.as_deref(),
            )
        },
        |tx, confirmation| {
            let baseline = tx
                .library()
                .load_meeting(&id)?
                .enrichment
                .map(|result| result.created_at);
            let job = enqueue_enrich_request(
                tx,
                &id,
                a.provider.as_deref(),
                a.model.as_deref(),
                instructions,
                a.template_choice(),
                Some(&confirmation),
            )?;
            let run = broscribe_core::queue::Queue::open(tx.root())?
                .get(&job)?
                .generation_run;
            Ok((job, baseline, run))
        },
    )?;
    if let Err(e) = super::kick_agent(ctx) {
        ctx.note(format!(
            "note: enrichment queued but the agent could not be notified: {e}"
        ));
    }
    ctx.emit(
        json!({ "queued": true, "job_id": job, "baseline": baseline, "run": run }),
        |out| writeln!(out, "Queued the enrichment of {id}: job {job}"),
    )
}

/// `enrich instructions show|set --stdin|clear`: the saved default
/// instructions, `{"instructions": string|null, "default_template": string|null}`.
/// Saved on a fresh copy of the config under the data directory's config
/// lock; no library is opened or created.
pub(super) fn instructions(ctx: &mut Ctx<'_>, action: InstructionsCmd) -> Result<()> {
    let saved = match action {
        InstructionsCmd::Show => ctx.config()?.enrichment,
        InstructionsCmd::Set { .. } => {
            let text = ctx.input_text("enrich instructions set")?;
            let value = (!text.is_empty()).then_some(text);
            Config::update(ctx.data_dir(), |c| {
                ctx.check_request_cancelled()?;
                c.enrichment.instructions = value;
                Ok(())
            })?
            .0
            .enrichment
        }
        InstructionsCmd::Clear => {
            Config::update(ctx.data_dir(), |c| {
                ctx.check_request_cancelled()?;
                c.enrichment.instructions = None;
                Ok(())
            })?
            .0
            .enrichment
        }
    };
    ctx.emit(
        json!({
            "instructions": saved.instructions,
            "default_template": saved.default_template,
        }),
        |out| {
            match &saved.instructions {
                Some(text) => writeln!(out, "{text}")?,
                None => writeln!(
                    out,
                    "No saved instructions: summaries use the built-in focus."
                )?,
            }
            match &saved.default_template {
                Some(id) => writeln!(out, "Default template: {id}"),
                None => Ok(()),
            }
        },
    )
}

/// `enrich template show|set <id>|clear`: the saved default summary
/// template, `{"default_template": {"id", "name"}|null}` (`name` is `null`
/// when the template no longer exists: runs then write the standard
/// summary). `set` takes only a template defined under the config lock, so a
/// concurrent delete cannot leave a dangling default.
pub(super) fn default_template(ctx: &mut Ctx<'_>, action: DefaultTemplateCmd) -> Result<()> {
    let data_dir = ctx.data_dir();
    let saved = match action {
        DefaultTemplateCmd::Show => ctx.config()?.enrichment.default_template,
        DefaultTemplateCmd::Set { id } => {
            Config::update(data_dir, |c| {
                ctx.check_request_cancelled()?;
                c.enrichment.default_template = Some(templates::get(data_dir, &id)?.id);
                Ok(())
            })?
            .0
            .enrichment
            .default_template
        }
        DefaultTemplateCmd::Clear { expect } => {
            Config::update(data_dir, |c| {
                ctx.check_request_cancelled()?;
                if expect.is_some() && c.enrichment.default_template != expect {
                    return Err(Error::InvalidInput(
                        "The default template changed. Review it before clearing it.".into(),
                    ));
                }
                c.enrichment.default_template = None;
                Ok(())
            })?
            .0
            .enrichment
            .default_template
        }
    };
    let name = saved
        .as_deref()
        .and_then(|id| templates::get(data_dir, id).ok())
        .map(|t| t.name);
    let shown = saved.as_ref().map(|id| json!({ "id": id, "name": name }));
    ctx.emit(json!({ "default_template": shown }), |out| match &saved {
        Some(id) => match &name {
            Some(name) => writeln!(out, "Summaries follow the template {name} ({id})."),
            None => writeln!(
                out,
                "The default template {id} no longer exists: summaries are standard."
            ),
        },
        None => writeln!(out, "No default template: summaries are standard."),
    })
}

/// Queue enrichment after import/reprocessing. Provider discovery happens
/// before the library transaction; network/model work belongs to the worker.
/// `requested` (`import --enrich`) queues a pass the user asked for, never
/// `auto`; otherwise the pass is automatic (`auto_enrich`) and the worker
/// checks that policy again when it runs. `Null` when nothing was tried,
/// else `{queued: [job ID], failed: [{meeting_id, code, message}], errors:
/// [{code, message}]}`: `failed` holds the refused meetings and `errors`
/// the queue transaction's failure, if it did not finish.
pub(super) fn queue_after_import(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    revisions: &[TranscriptRevision],
    requested_confirmation: Option<&str>,
    missing_or_stale: bool,
) -> Value {
    if revisions.is_empty() {
        return Value::Null;
    }
    let automatic_confirmation;
    let confirmation = match requested_confirmation {
        Some(confirmed) => confirmed,
        None => {
            let confirmation = ProviderRegistry::load(ctx.data_dir()).and_then(|registry| {
                if auto_enrich_applies(config, &registry) {
                    llm_confirmation(config, &registry, None).map(|(_, token)| Some(token))
                } else {
                    Ok(None)
                }
            });
            match confirmation {
                Ok(Some(confirmed)) => {
                    automatic_confirmation = confirmed;
                    &automatic_confirmation
                }
                Ok(None) => return Value::Null,
                Err(e) => {
                    ctx.note(format!("note: enrichment not queued: {e}"));
                    return Value::Null;
                }
            }
        }
    };
    // Queue writes are durable files: one refused meeting cannot roll back
    // the earlier ones. Keep their outcomes even if the transaction fails.
    let mut jobs = Vec::new();
    let mut failed = Vec::new();
    let error = lib
        .write(|tx| {
            for revision in revisions {
                let result = (|| {
                    // A manifest or duplicate may resolve to an earlier speech-only
                    // import. Only an explicit single-meeting request can enrich it.
                    let current = revision.require_current(tx)?;
                    if current.import_kind == ImportKind::OtherAudio {
                        return Ok(None);
                    }
                    if missing_or_stale
                        && (!has_input(&current)
                            || (current.enrichment.is_some()
                                && !ops::enrichment_is_stale(&current)))
                    {
                        return Ok(None);
                    }
                    if requested_confirmation.is_some() {
                        enqueue_requested_enrich(tx, revision, Some(confirmation)).map(Some)
                    } else {
                        enqueue_enrich(tx, revision, Some(confirmation)).map(Some)
                    }
                })();
                match result {
                    Ok(Some(job)) => jobs.push(job),
                    Ok(None) => {}
                    Err(error) => failed.push((revision.meeting(), error)),
                }
            }
            Ok(())
        })
        .err();
    if !jobs.is_empty()
        && let Err(e) = super::kick_agent(ctx)
    {
        ctx.note(format!(
            "note: enrichment queued but daemon could not be notified: {e}"
        ));
    }
    let failed: Vec<_> = failed
        .into_iter()
        .map(|(id, error)| {
            ctx.note(format!("note: enrichment not queued for {id}: {error}"));
            json!({"meeting_id": id, "code": error.code(), "message": error.to_string()})
        })
        .collect();
    let errors: Vec<_> = error
        .into_iter()
        .map(|error| {
            ctx.note(format!(
                "note: enrichment queue transaction did not finish: {error}"
            ));
            json!({"code": error.code(), "message": error.to_string()})
        })
        .collect();
    json!({"queued": jobs, "failed": failed, "errors": errors})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(id: &str, needs_review: Vec<String>) -> EnrichOutcome {
        EnrichOutcome {
            publication: None,
            meeting_id: MeetingId::parse(id).unwrap(),
            provider: "fake".into(),
            model: None,
            chunks: 1,
            topics: 1,
            keywords: 0,
            tags: 0,
            decisions: 1,
            actions: 1,
            user_status_kept: 0,
            stale_user_actions: 0,
            stale: true,
            issues: Vec::new(),
            template_fallback: None,
            needs_review,
            attempts: Vec::new(),
        }
    }

    fn ids(raw: &[&str]) -> Vec<MeetingId> {
        raw.iter().map(|id| MeetingId::parse(id).unwrap()).collect()
    }

    fn interrupted() -> Error {
        Error::Service {
            code: "interrupted",
            message: "enrichment was interrupted; nothing was saved".into(),
        }
    }

    #[test]
    fn human_output_lists_references_that_need_review() {
        let o = outcome("m-0000a1", vec!["action a1 owner: S2".into()]);
        let text = outcome_line(&o);
        assert!(text.contains("Needs review"), "{text}");
        assert!(text.contains("  action a1 owner: S2"), "{text}");
        assert_eq!(
            to_value(&o).unwrap()["needs_review"][0],
            "action a1 owner: S2"
        );
    }

    #[test]
    fn missing_only_reads_files_and_leaves_existing_summaries_out() {
        use broscribe_core::schema::{Note, Source, now};

        let tmp = tempfile::tempdir().unwrap();
        let library = Library::open(tmp.path()).unwrap();
        let mk = |id: &str, summarised: bool, note: bool| {
            let mut meeting = Meeting::new(MeetingId::parse(id).unwrap(), Source::Import, now());
            if note {
                meeting.notes.push(Note {
                    at_s: 0.,
                    text: "Synthetic notes".into(),
                });
            }
            if summarised {
                meeting.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "synthetic",
                        "created_at": now(),
                        "summary": "A synthetic summary",
                        "stale": true
                    }))
                    .unwrap(),
                );
            }
            library
                .write(|tx| {
                    tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)
                })
                .unwrap();
            meeting.id
        };
        let expected = mk("m-0000a1", false, true);
        mk("m-0000a2", true, true);
        mk("m-0000a3", false, false);
        let index = Index::path(library.root());
        std::fs::remove_dir_all(library.root().join(broscribe_core::paths::INDEX_DIR)).unwrap();
        assert!(!index.exists());
        assert_eq!(
            meetings_to_enrich(&library, true).unwrap()[0].meeting(),
            &expected
        );
        assert!(!index.exists(), "the preview must not create an index");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_meeting_missing_from_the_index_is_read_once_to_check_it() {
        use broscribe_core::library::{meeting_reads, reset_read_counters};
        use broscribe_core::schema::{Source, now};

        let tmp = tempfile::tempdir().unwrap();
        let library = Library::open(tmp.path()).unwrap();
        library.write(|tx| Index::rebuild(tx).map(drop)).unwrap();
        // It has nothing to summarise, so no second, verified read follows.
        let meeting = Meeting::new(MeetingId::random(), Source::Import, now());
        library
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        reset_read_counters();
        assert!(meetings_to_enrich(&library, false).unwrap().is_empty());
        assert_eq!(meeting_reads(), 1);
    }

    #[test]
    fn interrupted_all_keeps_what_was_saved_and_names_the_rest() {
        let all = ids(&["m-0000a1", "m-0000a2", "m-0000a3", "m-0000a4"]);
        let cancelled = AtomicBool::new(false);
        let mut calls = Vec::new();
        let batch = enrich_each(&all, true, &cancelled, |id| {
            calls.push(id.clone());
            match id.as_str() {
                "m-0000a1" => Ok(InteractiveEnrich::Ran(Box::new(outcome(
                    "m-0000a1",
                    Vec::new(),
                )))),
                // Ctrl-C arrives during the second run, which saves nothing.
                _ => {
                    cancelled.store(true, Ordering::SeqCst);
                    Err(interrupted())
                }
            }
        })
        .unwrap();
        assert_eq!(calls, all[..2], "nothing is sent after the interruption");
        assert!(batch.stopped());
        let done: Vec<&str> = batch.done.iter().map(|o| o.meeting_id.as_str()).collect();
        assert_eq!(
            done,
            ["m-0000a1"],
            "the saved meeting is reported, not dropped"
        );
        let stopped = batch.interrupted.as_ref().unwrap();
        assert_eq!(stopped["meeting_id"], "m-0000a2");
        assert_eq!(stopped["code"], "interrupted");
        assert!(batch.failed.is_empty(), "an interruption is not a failure");
        assert_eq!(batch.not_started, all[2..]);
        let mut text = Vec::new();
        write_batch(&mut text, false, &batch).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("Enriched m-0000a1"), "{text}");
        assert!(text.contains("Interrupted m-0000a2"), "{text}");
        assert!(text.contains("2 meeting(s): m-0000a3, m-0000a4"), "{text}");
    }

    #[test]
    fn interruption_after_the_last_save_stops_nothing() {
        let all = ids(&["m-0000a1"]);
        let cancelled = AtomicBool::new(false);
        let batch = enrich_each(&all, true, &cancelled, |id| {
            cancelled.store(true, Ordering::SeqCst);
            Ok(InteractiveEnrich::Ran(Box::new(outcome(
                id.as_str(),
                Vec::new(),
            ))))
        })
        .unwrap();
        assert!(!batch.stopped());
        assert_eq!(batch.done.len(), 1);
    }

    #[test]
    fn all_lists_failures_and_goes_on_but_one_meeting_fails_the_command() {
        let all = ids(&["m-0000a1", "m-0000a2"]);
        let cancelled = AtomicBool::new(false);
        let batch = enrich_each(&all, true, &cancelled, |id| match id.as_str() {
            "m-0000a1" => Err(Error::ConsentRequired("fake".into())),
            _ => Ok(InteractiveEnrich::Ran(Box::new(outcome(
                "m-0000a2",
                Vec::new(),
            )))),
        })
        .unwrap();
        assert_eq!(batch.failed.len(), 1);
        assert_eq!(batch.failed[0]["code"], "consent_required");
        assert_eq!(batch.done.len(), 1);
        assert!(!batch.stopped());

        let one = ids(&["m-0000a1"]);
        cancelled.store(false, Ordering::SeqCst);
        let err = enrich_each(&one, false, &cancelled, |_| {
            cancelled.store(true, Ordering::SeqCst);
            Err(interrupted())
        })
        .unwrap_err();
        assert_eq!(err.code(), "interrupted");
    }
}
