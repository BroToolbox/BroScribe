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
//! "interrupted"` and the exit code is 130. When an approval check
//! (`confirmation_changed` or `template_changed`) stops `--all` after earlier
//! outcomes, it keeps those outcomes, emits `"status": "refused"` with
//! `"refused"` and any `"not_started"` IDs, and exits with 1 (a refusal before
//! any outcome returns a plain error).

use std::io::IsTerminal;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::config::{Config, validate_model_name};
use broscribe_core::confirmation::{self, Preview};
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::schema::{ImportKind, Meeting, Source};
use broscribe_core::templates;
use broscribe_core::{Error, Library, MeetingId, Result, ops};
use broscribe_models::llm::ProviderRegistry;
use broscribe_pipeline::Env;
use broscribe_pipeline::enrich::{
    ApprovalAtSave, EnrichOutcome, InteractiveEnrich, SUMMARY_ALREADY_EXISTS, TEMPLATE_CHANGED,
    TemplateSnapshot, automatic_confirmation, enqueue_enrich, enqueue_enrich_request,
    enqueue_requested_enrich, has_input, resolve_template_snapshot, run_enrich_interactive,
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
            let Ok(guard) = signalled else {
                return;
            };
            cancelled.store(true, Ordering::SeqCst);
            notes.push(notice.to_owned());
            // Release any Windows session-end handshake before waiting for a
            // second signal so sign-out does not stall for the full grace window.
            guard.release();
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

fn eligible_for_enrichment(meeting: &Meeting, missing_only: bool) -> bool {
    meeting.import_kind == ImportKind::Meeting
        && if missing_only {
            meeting.enrichment.is_none()
        } else {
            meeting.enrichment.is_none() || ops::enrichment_is_stale(meeting)
        }
        && has_input(meeting)
}

/// One eligible meeting bound to both its transcript revision and the digest
/// of any existing summary that would be replaced.
#[derive(Clone, Debug, serde::Serialize)]
struct EnrichTarget {
    revision: TranscriptRevision,
    existing_enrichment: Option<String>,
}

impl EnrichTarget {
    fn capture(meeting: &Meeting) -> Result<Self> {
        Ok(Self {
            revision: TranscriptRevision::capture(meeting)?,
            existing_enrichment: meeting
                .enrichment
                .as_ref()
                .map(confirmation::digest)
                .transpose()?,
        })
    }

    fn meeting(&self) -> &MeetingId {
        self.revision.meeting()
    }
}

fn replacing_count(targets: &[EnrichTarget]) -> usize {
    targets
        .iter()
        .filter(|target| target.existing_enrichment.is_some())
        .count()
}

/// A meeting folder or calendar branch that could not be read during a
/// batch scan. Included in the preview digest so approval reflects what was
/// omitted.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct UnreadableMeeting {
    code: &'static str,
    message: String,
}

#[derive(Clone, Debug, Default)]
struct EnrichSelection {
    targets: Vec<EnrichTarget>,
    unreadable: Vec<UnreadableMeeting>,
}

/// Meetings with transcript or user context and no current enrichment.
/// Always scans the authoritative files for both preview and execution so a
/// preview never opens or migrates the index and both scopes discover targets
/// through the same path.
///
/// Scans in bounded parallel waves while preserving deterministic ID order.
/// For `missing_only`, prefilters on metadata without materializing segments
/// or words (`load_meeting_without_segments_at`) and fully loads only
/// survivors. Unreadable calendar branches or meetings are collected in
/// canonical order alongside targets instead of aborting the scan.
fn meetings_to_enrich(lib: &Library, missing_only: bool) -> Result<EnrichSelection> {
    let scanned = if missing_only {
        lib.filter_map_meeting_homes(
            Library::load_meeting_without_segments_at,
            |lib, dir, probe| {
                if probe.import_kind != ImportKind::Meeting || probe.enrichment.is_some() {
                    return Ok(None);
                }
                let meeting = lib.load_meeting_at(dir)?;
                if meeting.id == probe.id && eligible_for_enrichment(&meeting, true) {
                    Ok(Some(EnrichTarget::capture(&meeting)?))
                } else {
                    Ok(None)
                }
            },
        )?
    } else {
        lib.filter_map_meeting_homes(Library::load_meeting_without_words_at, |lib, dir, probe| {
            if !eligible_for_enrichment(&probe, false) {
                return Ok(None);
            }
            let meeting = lib.load_meeting_at(dir)?;
            if meeting.id == probe.id && eligible_for_enrichment(&meeting, false) {
                Ok(Some(EnrichTarget::capture(&meeting)?))
            } else {
                Ok(None)
            }
        })?
    };
    let mut selection = EnrichSelection::default();
    let mut seen = std::collections::HashSet::new();
    for item in scanned {
        match item {
            Ok(target) => {
                if seen.insert(target.meeting().clone()) {
                    selection.targets.push(target);
                }
            }
            Err(error) => selection.unreadable.push(UnreadableMeeting {
                code: error.code(),
                message: error.to_string(),
            }),
        }
    }
    selection
        .unreadable
        .sort_by(|a, b| a.code.cmp(b.code).then_with(|| a.message.cmp(&b.message)));
    Ok(selection)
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

    let scanned =
        lib.filter_map_meeting_homes(Library::load_meeting_without_words_at, |_, dir, m| {
            if m.processing.status == broscribe_core::schema::ProcessingStatus::Done
                && eligible_for_enrichment(&m, false)
                && let Some(recording) = m.recording
            {
                let canonical_original = recording
                    .original_path
                    .as_ref()
                    .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()));
                Ok(Some(Candidate {
                    dir: dir.to_path_buf(),
                    id: m.id,
                    source_id: m.source_id,
                    recording,
                    canonical_original,
                }))
            } else {
                Ok(None)
            }
        })?;
    let mut candidates = Vec::new();
    for item in scanned {
        match item {
            Ok(candidate) => candidates.push(candidate),
            Err(error) => tracing::warn!(
                code = error.code(),
                "skipping unreadable meeting while matching manifest for enrichment"
            ),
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
            let full = match lib.load_meeting_at(&c.dir) {
                Ok(meeting) => meeting,
                Err(error) => {
                    tracing::warn!(
                        code = error.code(),
                        "skipping unreadable meeting while verifying manifest entry for enrichment"
                    );
                    continue;
                }
            };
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
    /// `{meeting_id, code, message}` of the run whose approval refusal
    /// (`confirmation_changed` or `template_changed`) stopped the batch after
    /// earlier outcomes (`--all` only).
    refused: Option<Value>,
    /// `{meeting_id, code, message}` of the run the interruption stopped:
    /// nothing was saved for it (`--all` only).
    interrupted: Option<Value>,
    /// Whether a signal (`cancelled`) stopped the loop before finishing `ids`.
    cancelled: bool,
    /// Meetings never started because of an interruption or approval refusal
    /// (`--all` only).
    not_started: Vec<MeetingId>,
}

impl Batch {
    fn has_outcomes(&self) -> bool {
        !self.done.is_empty()
            || !self.queued.is_empty()
            || !self.failed.is_empty()
            || self.skipped_existing > 0
    }

    /// A signal interruption left work undone. A Ctrl-C after the last
    /// meeting was saved stopped nothing, and an approval refusal is not a
    /// signal interruption.
    fn stopped(&self) -> bool {
        self.interrupted.is_some() || (self.cancelled && !self.not_started.is_empty())
    }

    /// An approval check (`confirmation_changed` or `template_changed`)
    /// stopped the batch after earlier outcomes.
    fn approval_refused(&self) -> bool {
        self.refused.is_some()
    }

    fn status(&self) -> &'static str {
        if self.stopped() {
            "interrupted"
        } else if self.approval_refused() {
            "refused"
        } else {
            "complete"
        }
    }
}

/// Runs `run_one` for each of `ids` in order until `cancelled` or an approval
/// refusal. With one meeting (`all == false`) any error is the command's
/// error, as before; with `--all`, an approval refusal on the first outcome
/// fails the command directly, while a mid-batch approval refusal preserves
/// all earlier outcomes and stops without faking Ctrl-C. An error while
/// `cancelled` is set is the interrupted run (the rest are `not_started`) and
/// any other error is listed under `failed`.
fn enrich_each(
    ids: &[MeetingId],
    all: bool,
    cancelled: &AtomicBool,
    mut run_one: impl FnMut(&MeetingId) -> Result<InteractiveEnrich>,
) -> Result<Batch> {
    let mut batch = Batch::default();
    for (i, id) in ids.iter().enumerate() {
        if cancelled.load(Ordering::SeqCst) {
            batch.cancelled = true;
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
                    || (matches!(e.code(), confirmation::CHANGED_CODE | TEMPLATE_CHANGED)
                        && !batch.has_outcomes()) =>
            {
                return Err(e);
            }
            Err(e) if matches!(e.code(), confirmation::CHANGED_CODE | TEMPLATE_CHANGED) => {
                let refusal = json!({
                    "meeting_id": id, "code": e.code(), "message": e.to_string()
                });
                batch.failed.push(refusal.clone());
                batch.refused = Some(refusal);
                batch.not_started.extend_from_slice(&ids[i + 1..]);
                break;
            }
            Err(e) if e.code() == SUMMARY_ALREADY_EXISTS => batch.skipped_existing += 1,
            Err(e) if cancelled.load(Ordering::SeqCst) => {
                batch.cancelled = true;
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
        let registry = ProviderRegistry::load_with_config(ctx.data_dir(), config)?;
        llm_preview(config, &registry, a.provider.as_deref()).map_err(|error| {
            if expected.is_some() {
                confirmation::changed()
            } else {
                error
            }
        })
    })
}

fn note_unreadable(ctx: &mut Ctx<'_>, unreadable: &[UnreadableMeeting]) {
    for item in unreadable {
        ctx.note(format!(
            "note: skipped unreadable meeting: {}",
            item.message
        ));
    }
}

fn bulk_preview(
    ctx: &Ctx<'_>,
    lib: &Library,
    config: &Config,
    a: &EnrichArgs,
    selection: &EnrichSelection,
) -> Result<(Preview<Value>, TemplateSnapshot)> {
    let targets = &selection.targets;
    let count = targets.len();
    let replacing = replacing_count(targets);
    let missing = count - replacing;
    let scope = if a.missing_only_scope() {
        "missing_only"
    } else {
        "missing_and_outdated"
    };
    let tpl = resolve_template_snapshot(a.template_choice(), config, ctx.data_dir())?;
    let mut report = json!({
        "dry_run": true,
        "scope": scope,
        "meetings": count,
        "missing": missing,
        "replacing": replacing,
        "unreadable": selection.unreadable.len(),
        "template": tpl
            .id
            .as_deref()
            .map(|id| json!({ "id": id, "name": tpl.name })),
    });
    if count > 0 {
        match summary_destinations(ctx, config, a, None) {
            Ok(preview) => {
                report["summary_providers"] = json!(preview.label);
                report["provider_confirmation"] = json!(preview.token);
            }
            Err(error) => report["summary_provider_issue"] = json!(error.to_string()),
        }
        let ids: Vec<_> = targets
            .iter()
            .map(|target| target.meeting().clone())
            .collect();
        report["after_save"] = super::after_identity_preview(ctx, lib, config, &ids)?;
    }
    let preview = super::maintenance_preview(
        lib,
        "bulk-summary",
        report,
        &(
            scope,
            targets,
            &selection.unreadable,
            &a.provider,
            &a.model,
            tpl.id.as_deref(),
            &tpl.digest,
        ),
    )?;
    Ok((preview, tpl))
}

pub(super) fn run(ctx: &mut Ctx<'_>, a: EnrichArgs) -> Result<()> {
    run_with_confirm(ctx, a, |ctx, question| {
        if ctx.json || !std::io::stdin().is_terminal() {
            return Ok(None);
        }
        confirm_on_terminal(ctx, question).map(Some)
    })
}

fn run_with_confirm(
    ctx: &mut Ctx<'_>,
    a: EnrichArgs,
    confirm: impl FnOnce(&mut Ctx<'_>, &str) -> Result<Option<bool>>,
) -> Result<()> {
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
    let missing_only = a.missing_only_scope();
    let select_targets = || match (&a.meeting, a.all) {
        (Some(m), false) => Ok(EnrichSelection {
            targets: vec![EnrichTarget::capture(&lib.load_meeting(&meeting_id(m)?)?)?],
            unreadable: Vec::new(),
        }),
        (None, true) => meetings_to_enrich(&lib, missing_only),
        _ => Err(Error::InvalidInput("give one meeting ID or --all".into())),
    };
    if a.dry_run {
        let selection = select_targets()?;
        note_unreadable(ctx, &selection.unreadable);
        let count = selection.targets.len();
        let replacing = replacing_count(&selection.targets);
        let missing = count - replacing;
        let unreadable = selection.unreadable.len();
        let (preview, _) = bulk_preview(ctx, &lib, &config, &a, &selection)?;
        let value = super::preview_value(preview);
        return ctx.emit(value, |out| {
            if replacing > 0 {
                writeln!(
                    out,
                    "{count} meeting(s) would be summarised ({missing} without a summary, {replacing} replacing outdated summaries)."
                )?;
            } else {
                writeln!(out, "{count} meeting(s) would be summarised.")?;
            }
            if unreadable > 0 {
                writeln!(out, "Skipped {unreadable} unreadable meeting(s).")?;
            }
            Ok(())
        });
    }
    let (config, selection, destinations, search, tpl) = if let Some(expected) = &a.expect_preview {
        lib.admit(|| {
            ctx.check_request_cancelled()?;
            let config = ctx.config()?;
            let selection = select_targets()?;
            let mut admitted_tpl = None;
            let shown = confirmation::admit(Some(expected.as_str()), || {
                let (preview, tpl) = bulk_preview(ctx, &lib, &config, &a, &selection)?;
                admitted_tpl = Some(tpl);
                Ok(preview)
            })?
            .label;
            let tpl = admitted_tpl.ok_or_else(confirmation::changed)?;
            let number = selection.targets.len();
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
            Ok((config, selection, destinations, search.clone(), tpl))
        })?
    } else if a.expect_search.is_some() || a.expect_providers.is_some() {
        lib.admit(|| {
            ctx.check_request_cancelled()?;
            let config = ctx.config()?;
            let selection = select_targets()?;
            let destinations =
                summary_destinations(ctx, &config, &a, a.expect_providers.as_deref())?;
            let search = confirmation::admit(a.expect_search.as_deref(), || {
                broscribe_pipeline::vectors::search_preview(&config, ctx.data_dir())
            })?;
            let search = json!({
                "remote_search_provider": search.label,
                "search_confirmation": search.token,
            });
            let tpl = resolve_template_snapshot(a.template_choice(), &config, ctx.data_dir())?;
            Ok((config, selection, Some(destinations), search, tpl))
        })?
    } else {
        let selection = select_targets()?;
        let destinations = summary_destinations(ctx, &config, &a, None)?;
        let search = super::search_preview(ctx, &config)?;
        let tpl = resolve_template_snapshot(a.template_choice(), &config, ctx.data_dir())?;
        (config, selection, Some(destinations), search, tpl)
    };
    let EnrichSelection {
        targets,
        unreadable,
    } = selection;
    note_unreadable(ctx, &unreadable);
    let ids: Vec<_> = targets
        .iter()
        .map(|target| target.meeting().clone())
        .collect();
    let replacing = replacing_count(&targets);
    if a.all && !ids.is_empty() && !a.yes {
        let search = search["remote_search_provider"]
            .as_str()
            .map_or_else(String::new, |name| {
                format!(" Missing search vectors can send transcript excerpts to {name}.")
            });
        let names = destinations
            .as_ref()
            .map_or_else(String::new, |shown| shown.label.join(", "));
        let replace_note = if replacing > 0 {
            format!(" ({replacing} replacing outdated summaries)")
        } else {
            String::new()
        };
        let question = format!(
            "Send the dates and transcripts of {} meeting(s){replace_note}, with your word list, to {names}?{search} [y/N]",
            ids.len(),
        );
        match confirm(ctx, &question)? {
            None => {
                return Err(Error::InvalidInput(format!(
                    "enrich --all would send the dates and transcripts of {} meeting(s){replace_note}, with your word list, to {names}; add --yes to confirm",
                    ids.len(),
                )));
            }
            Some(false) => {
                return Err(Error::InvalidInput("nothing was enriched".into()));
            }
            Some(true) => {}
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
    let targets_by_meeting: std::collections::HashMap<_, _> = targets
        .iter()
        .map(|target| (target.meeting(), target))
        .collect();
    let batch = enrich_each(&ids, a.all, &cancelled, |id| {
        let target = targets_by_meeting[id];
        let provider_token = a
            .expect_providers
            .as_deref()
            .or_else(|| destinations.as_ref().map(|shown| shown.token.as_str()));
        // Every `--all` batch binds each planned meeting's prior summary digest
        // (even without `--expect-preview`) so a worker completion or user edit
        // after selection cannot be silently overwritten.
        let expected_enrichment = a.all.then_some(target.existing_enrichment.as_deref());
        run_enrich_interactive(
            &env(ctx, &lib, &config),
            ctx.data_dir(),
            ctx.deps.secrets.as_ref(),
            &target.revision,
            a.provider.as_deref(),
            a.model.as_deref(),
            instructions.as_deref(),
            Some(tpl.pinned_choice()),
            &cancelled,
            missing_only,
            expected_enrichment,
            provider_token,
            Some(tpl.digest.as_str()),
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
    let refused = batch.approval_refused();
    let mut value = json!({
        "status": batch.status(),
        "enriched": to_value(&batch.done)?,
        "failed": batch.failed,
    });
    if let Some(result) = retention_result {
        value["retention"] = result;
    }
    if missing_only || batch.skipped_existing > 0 {
        value["skipped_existing"] = json!(batch.skipped_existing);
    }
    if a.all {
        value["queued"] = json!(batch.queued);
        value["interrupted"] = batch.interrupted.clone().unwrap_or(Value::Null);
        if let Some(refusal) = &batch.refused {
            value["refused"] = refusal.clone();
        }
        value["not_started"] = json!(batch.not_started);
        value["unreadable"] = json!(unreadable.len());
    }
    ctx.emit(value, |out| {
        write_batch(out, ids.is_empty(), unreadable.len(), &batch)
    })?;
    if stopped {
        ctx.exit_code = Some(INTERRUPTED_EXIT);
    } else if refused {
        ctx.exit_code = Some(1);
    }
    Ok(())
}

fn write_batch(
    out: &mut dyn std::io::Write,
    none: bool,
    unreadable: usize,
    b: &Batch,
) -> std::io::Result<()> {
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
    if unreadable > 0 {
        writeln!(out, "Skipped {unreadable} unreadable meeting(s).")?;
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
        let reason = if b.approval_refused() {
            "approval changed"
        } else {
            "interrupted"
        };
        writeln!(
            out,
            "Not started ({reason}): {} meeting(s): {}",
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
            let config = ctx.config()?;
            let confirmation = check_summary_admission(
                ctx,
                a,
                a.expect_search.as_deref(),
                a.expect_providers.as_deref(),
            )?;
            let tpl = resolve_template_snapshot(a.template_choice(), &config, ctx.data_dir())?;
            Ok((confirmation, tpl))
        },
        |tx, (confirmation, tpl)| {
            let baseline = tx
                .library()
                .load_meeting(&id)?
                .enrichment
                .map(|result| result.created_at);
            // Pin the resolved template choice (including Standard `""`) so
            // config edits before worker claim keep what was queued while a
            // deleted template still falls back to Standard.
            let job = enqueue_enrich_request(
                tx,
                &id,
                a.provider.as_deref(),
                a.model.as_deref(),
                instructions,
                Some(tpl.pinned_choice()),
                Some(&confirmation),
                Some(tpl.digest.as_str()),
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

/// Who approved the summary of meetings that were just saved.
#[derive(Clone, Copy)]
pub(super) enum Approval<'a> {
    /// The user, for this command (`import --enrich`): never `auto`.
    Requested(&'a str),
    /// The settings of now, for imports.
    Settings,
    /// The settings when the transcript was saved, which must still approve.
    AtSave(&'a ApprovalAtSave<'a>),
}

impl<'a> From<Option<&'a str>> for Approval<'a> {
    fn from(requested: Option<&'a str>) -> Self {
        requested.map_or(Self::Settings, Self::Requested)
    }
}

/// Queue enrichment after import/reprocessing. Provider discovery happens
/// before the library transaction; network/model work belongs to the worker,
/// which checks an automatic pass again when it runs. `Null` when nothing was
/// tried, else `{queued: [job ID], failed: [{meeting_id, code, message}],
/// errors: [{code, message}]}`: `failed` holds the refused meetings and
/// `errors` the queue transaction's failure, if it did not finish.
pub(super) fn queue_after_import(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    revisions: &[TranscriptRevision],
    approval: Approval<'_>,
    missing_or_stale: bool,
) -> Value {
    if revisions.is_empty() {
        return Value::Null;
    }
    let confirmation = match approval {
        Approval::Requested(confirmed) => Ok(Some(confirmed.to_owned())),
        Approval::Settings => automatic_confirmation(ctx.data_dir(), Source::Import),
        Approval::AtSave(approval) => approval.still_in_force(),
    };
    let confirmation = match confirmation {
        Ok(Some(confirmed)) => confirmed,
        Ok(None) => return Value::Null,
        Err(e) => {
            ctx.note(format!("note: enrichment not queued: {e}"));
            return Value::Null;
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
                    if matches!(approval, Approval::Requested(_)) {
                        enqueue_requested_enrich(tx, revision, Some(&confirmation)).map(Some)
                    } else {
                        enqueue_enrich(tx, revision, Some(&confirmation)).map(Some)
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
    use broscribe_core::index::Index;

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
            meetings_to_enrich(&library, true).unwrap().targets[0].meeting(),
            &expected
        );
        assert!(!index.exists(), "the preview must not create an index");
    }

    #[test]
    fn f33_include_outdated_scans_authoritative_files_for_missing_and_stale_only() {
        use broscribe_core::schema::{ImportKind, Note, Source, now};

        let tmp = tempfile::tempdir().unwrap();
        let library = Library::open(tmp.path()).unwrap();
        let mk = |id: &str, kind: ImportKind, state: &str| {
            let mut meeting = Meeting::new(MeetingId::parse(id).unwrap(), Source::Import, now());
            meeting.import_kind = kind;
            meeting.notes.push(Note {
                at_s: 0.,
                text: "Synthetic notes".into(),
            });
            match state {
                "missing" => {}
                "stale" => {
                    meeting.enrichment = Some(
                        serde_json::from_value(json!({
                            "provider": "synthetic",
                            "created_at": now(),
                            "summary": "Outdated synthetic summary",
                            "stale": true
                        }))
                        .unwrap(),
                    );
                }
                "current" => {
                    let rev = broscribe_core::index::meeting_window_revision(&meeting);
                    meeting.enrichment = Some(
                        serde_json::from_value(json!({
                            "provider": "synthetic",
                            "created_at": now(),
                            "summary": "Current synthetic summary",
                            "stale": false,
                            "revision": rev
                        }))
                        .unwrap(),
                    );
                }
                _ => unreachable!(),
            }
            library
                .write(|tx| {
                    tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)
                })
                .unwrap();
            meeting.id
        };
        let missing = mk("m-0000b1", ImportKind::Meeting, "missing");
        let stale = mk("m-0000b2", ImportKind::Meeting, "stale");
        let _current = mk("m-0000b3", ImportKind::Meeting, "current");
        let _other = mk("m-0000b4", ImportKind::OtherAudio, "missing");

        // Remove the index completely: authoritative scan works for BOTH scopes
        // without creating or migrating the SQLite index.
        let index_dir = library.root().join(broscribe_core::paths::INDEX_DIR);
        let _ = std::fs::remove_dir_all(&index_dir);
        let index = Index::path(library.root());
        assert!(!index.exists());

        let only_missing = meetings_to_enrich(&library, true).unwrap().targets;
        assert_eq!(only_missing.len(), 1);
        assert_eq!(only_missing[0].meeting(), &missing);
        assert!(only_missing[0].existing_enrichment.is_none());

        let with_outdated = meetings_to_enrich(&library, false).unwrap().targets;
        let found: std::collections::HashMap<_, _> = with_outdated
            .iter()
            .map(|t| (t.meeting().clone(), t.existing_enrichment.is_some()))
            .collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found.get(&missing), Some(&false));
        assert_eq!(found.get(&stale), Some(&true));
        assert!(
            !index.exists(),
            "include-outdated discovery must not create an index"
        );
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
        assert!(
            meetings_to_enrich(&library, false)
                .unwrap()
                .targets
                .is_empty()
        );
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
        write_batch(&mut text, false, 0, &batch).unwrap();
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

    #[test]
    fn f33_batch_continues_after_per_meeting_summary_changed_and_skips_worker_wins() {
        use broscribe_pipeline::enrich::SUMMARY_CHANGED;

        let all = ids(&["m-0000a1", "m-0000a2", "m-0000a3"]);
        let cancelled = AtomicBool::new(false);
        let mut seen = Vec::new();
        let batch = enrich_each(&all, true, &cancelled, |id| {
            seen.push(id.clone());
            match id.as_str() {
                "m-0000a2" => Err(Error::Service {
                    code: SUMMARY_CHANGED,
                    message: "This meeting's summary changed after the preview.".into(),
                }),
                other => Ok(InteractiveEnrich::Ran(Box::new(outcome(other, Vec::new())))),
            }
        })
        .unwrap();
        assert_eq!(seen, all, "remaining meetings must still run");
        assert!(!batch.stopped(), "per-meeting drift must not exit 130");
        assert!(batch.not_started.is_empty());
        assert_eq!(batch.done.len(), 2);
        assert_eq!(batch.failed.len(), 1);
        assert_eq!(batch.failed[0]["meeting_id"], "m-0000a2");
        assert_eq!(batch.failed[0]["code"], SUMMARY_CHANGED);

        let skipped = enrich_each(&all, true, &cancelled, |id| match id.as_str() {
            "m-0000a2" => Err(Error::Service {
                code: SUMMARY_ALREADY_EXISTS,
                message: "This meeting already has an up-to-date summary.".into(),
            }),
            other => Ok(InteractiveEnrich::Ran(Box::new(outcome(other, Vec::new())))),
        })
        .unwrap();
        assert!(!skipped.stopped());
        assert_eq!(skipped.done.len(), 2);
        assert_eq!(skipped.skipped_existing, 1);
        assert!(skipped.failed.is_empty());
    }

    #[test]
    fn f33_body_edit_during_confirmation_is_refused_without_sending() {
        use std::sync::atomic::AtomicUsize;

        use broscribe_core::config::ProviderConfig;
        use broscribe_core::schema::{Note, Source, now};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deps = crate::Deps {
            decoder: broscribe_platform::DecoderChain::new(vec![Box::new(
                broscribe_platform::symphonia_decoder::SymphoniaDecoder::new(),
            )]),
            ..crate::Deps::fake(root)
        };
        let mut paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        paths.data_dir = root.join("data");
        paths.cache_dir = root.join("cache");
        paths.library_from_env = None;
        paths.default_library_dir = root.join("library");
        std::fs::create_dir_all(&paths.data_dir).unwrap();

        let library = Library::open(&paths.default_library_dir).unwrap();
        let mut meeting =
            Meeting::new(MeetingId::parse("m-0000c1").unwrap(), Source::Import, now());
        meeting.import_kind = ImportKind::Meeting;
        meeting.notes.push(Note {
            at_s: 0.0,
            text: "Synthetic transcript line.".into(),
        });
        library
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = hits.clone();
        let stop_bg = stop.clone();
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Read, Write};
            let reply_json = json!({
                "choices": [{
                    "message": {
                        "content": json!({
                            "title": null,
                            "summary": "Unexpected provider call.",
                            "decisions": [],
                            "actions": [],
                            "topics": [],
                            "keywords": [],
                            "tags": []
                        }).to_string()
                    }
                }]
            })
            .to_string();
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let mut stream = stream.unwrap();
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut payload = vec![0u8; len];
                reader.read_exact(&mut payload).unwrap();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_json}",
                    reply_json.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });

        let mut config = Config::default();
        config.providers.insert(
            "openai-http".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(now()),
                base_url: Some(format!("http://127.0.0.1:{port}/v1")),
                model: Some("gpt-test".into()),
                ..ProviderConfig::default()
            },
        );
        config.enrichment.default_template = Some("weekly-confirm".into());
        config.save(&paths.data_dir).unwrap();

        // Case 1: `--all --expect-preview` followed by a body-only template edit
        // during the interactive `[y/N]` prompt (after `lib.admit` succeeded).
        templates::save_user(
            &paths.data_dir,
            "weekly-confirm",
            "Weekly confirm",
            "",
            "Original approved body.",
        )
        .unwrap();
        let mut dry_out = Vec::new();
        let mut dry_err = Vec::new();
        Ctx::scoped(
            &deps,
            true,
            None,
            paths.clone(),
            None,
            &mut dry_out,
            &mut dry_err,
            |ctx| {
                run(
                    ctx,
                    EnrichArgs {
                        all: true,
                        dry_run: true,
                        ..Default::default()
                    },
                )
            },
        )
        .unwrap();
        let preview: Value = serde_json::from_slice(&dry_out).unwrap();
        let preview_token = preview["preview_confirmation"].as_str().unwrap().to_owned();

        let data_dir = paths.data_dir.clone();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = Ctx::scoped(
            &deps,
            false,
            None,
            paths.clone(),
            None,
            &mut out,
            &mut err,
            |ctx| {
                run_with_confirm(
                    ctx,
                    EnrichArgs {
                        all: true,
                        expect_preview: Some(preview_token),
                        ..Default::default()
                    },
                    |_, _| {
                        templates::save_user(
                            &data_dir,
                            "weekly-confirm",
                            "Weekly confirm",
                            "",
                            "Mutated during preview confirmation.",
                        )?;
                        Ok(Some(true))
                    },
                )
            },
        );
        assert_eq!(res.unwrap_err().code(), TEMPLATE_CHANGED);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Case 2: plain `--all` (no `--expect-preview`) followed by a body-only
        // edit during the interactive `[y/N]` prompt.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = Ctx::scoped(
            &deps,
            false,
            None,
            paths.clone(),
            None,
            &mut out,
            &mut err,
            |ctx| {
                run_with_confirm(
                    ctx,
                    EnrichArgs {
                        all: true,
                        ..Default::default()
                    },
                    |_, _| {
                        templates::save_user(
                            &data_dir,
                            "weekly-confirm",
                            "Weekly confirm",
                            "",
                            "Mutated during plain terminal confirmation.",
                        )?;
                        Ok(Some(true))
                    },
                )
            },
        );
        assert_eq!(res.unwrap_err().code(), TEMPLATE_CHANGED);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(
            library
                .load_meeting(&meeting.id)
                .unwrap()
                .enrichment
                .is_none()
        );

        stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        server.join().unwrap();
    }

    #[test]
    fn unreadable_meeting_is_reported_and_skipped_in_batch_and_manifest_enrich() {
        use broscribe_core::config::ProviderConfig;
        use broscribe_core::schema::{
            Handling, Note, ProcessingStatus, Recording, RecordingState, Source, now, sha256_hex,
        };
        use broscribe_pipeline::manifest::{Manifest, ManifestMeeting};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deps = crate::Deps::fake(root);
        let paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "openai-http".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(now()),
                base_url: Some("http://127.0.0.1:9/v1".into()),
                model: Some("gpt-test".into()),
                ..ProviderConfig::default()
            },
        );
        config.save(&paths.data_dir).unwrap();
        let library = Library::open(&paths.default_library_dir).unwrap();

        let audio_bytes = b"synthetic-manifest-audio";
        let source_audio = root.join("synthetic-manifest.m4a");
        std::fs::write(&source_audio, audio_bytes).unwrap();

        let valid_id = MeetingId::parse("m-0000d1").unwrap();
        let mut valid = Meeting::new(valid_id.clone(), Source::Import, now());
        valid.processing.status = ProcessingStatus::Done;
        valid.source_id = Some("src-valid-1".into());
        valid.notes.push(Note {
            at_s: 0.0,
            text: "Synthetic note for valid meeting.".into(),
        });
        valid.recording = Some(Recording {
            path: std::path::PathBuf::from("audio.m4a"),
            handling: Handling::Copy,
            original_path: Some(source_audio.clone()),
            sha256: sha256_hex(audio_bytes),
            source_sha256: None,
            bytes: audio_bytes.len() as u64,
            sources: Vec::new(),
            state: RecordingState::Available,
            retention_override: None,
            delete_after: None,
        });

        let bad_id = MeetingId::parse("m-0000d2").unwrap();
        let mut bad = Meeting::new(bad_id, Source::Import, now());
        bad.processing.status = ProcessingStatus::Done;
        let bad_dir = library
            .write(|tx| {
                tx.create_meeting_dir(&valid)?;
                tx.save_meeting(&valid)?;
                let bad_dir = tx.create_meeting_dir(&bad)?;
                tx.save_meeting(&bad)?;
                Ok(bad_dir)
            })
            .unwrap();
        std::fs::write(
            bad_dir.join(broscribe_core::paths::MEETING_JSON),
            b"{truncated-meeting-json",
        )
        .unwrap();

        let dry_preview = || {
            let mut out = Vec::new();
            let mut err = Vec::new();
            Ctx::scoped(
                &deps,
                true,
                None,
                paths.clone(),
                None,
                &mut out,
                &mut err,
                |ctx| {
                    run(
                        ctx,
                        EnrichArgs {
                            all: true,
                            dry_run: true,
                            ..Default::default()
                        },
                    )
                },
            )
            .unwrap();
            (
                serde_json::from_slice::<Value>(&out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };

        // 1. `enrich --all --dry-run` succeeds, reports `unreadable: 1`, and prints a note.
        let (preview, err_text) = dry_preview();
        assert_eq!(preview["meetings"], 1, "{preview}");
        assert_eq!(preview["unreadable"], 1, "{preview}");
        assert!(
            preview["provider_confirmation"].is_string(),
            "provider must be configured so approval tests bind unreadable entries: {preview}"
        );
        assert!(
            err_text.contains("skipped unreadable meeting"),
            "expected unreadable note on stderr: {err_text}"
        );
        let token = preview["preview_confirmation"].as_str().unwrap().to_owned();
        let (repeat_preview, _) = dry_preview();
        assert_eq!(
            repeat_preview["preview_confirmation"], token,
            "unchanged unreadable omissions must keep a stable preview token"
        );

        // 2. Replacing the omitted home with a different unreadable meeting keeps
        //    `unreadable: 1` but changes the preview token (exact omission binding).
        std::fs::remove_dir_all(&bad_dir).unwrap();
        let mut other_bad =
            Meeting::new(MeetingId::parse("m-0000d3").unwrap(), Source::Import, now());
        other_bad.processing.status = ProcessingStatus::Done;
        let other_bad_dir = library
            .write(|tx| {
                let dir = tx.create_meeting_dir(&other_bad)?;
                tx.save_meeting(&other_bad)?;
                Ok(dir)
            })
            .unwrap();
        std::fs::write(
            other_bad_dir.join(broscribe_core::paths::MEETING_JSON),
            b"{truncated-meeting-json",
        )
        .unwrap();
        let (swapped_preview, _) = dry_preview();
        assert_eq!(swapped_preview["unreadable"], 1, "{swapped_preview}");
        assert_ne!(
            swapped_preview["preview_confirmation"].as_str().unwrap(),
            token,
            "swapping which unreadable meeting was omitted must invalidate the token"
        );

        // 3. Removing the unreadable meeting invalidates the approval token on `--expect-preview`.
        std::fs::remove_dir_all(&other_bad_dir).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = Ctx::scoped(
            &deps,
            true,
            None,
            paths.clone(),
            None,
            &mut out,
            &mut err,
            |ctx| {
                run(
                    ctx,
                    EnrichArgs {
                        all: true,
                        yes: true,
                        expect_preview: Some(token),
                        ..Default::default()
                    },
                )
            },
        );
        assert_eq!(res.unwrap_err().code(), confirmation::CHANGED_CODE);

        // 4. `unenriched_manifest_meetings` skips the unreadable folder and matches the valid one.
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(
            bad_dir.join(broscribe_core::paths::MEETING_JSON),
            b"{truncated-meeting-json",
        )
        .unwrap();
        let manifest = Manifest {
            id: "0123456789abcdef".into(),
            generated_at: None,
            people: Vec::new(),
            meetings: vec![ManifestMeeting {
                index: 0,
                audio_path: source_audio,
                sources: Vec::new(),
                per_participant: false,
                source_id: Some("src-valid-1".into()),
                title: None,
                started_at: None,
                ended_at: None,
                duration_s: None,
                language: None,
                participants: Vec::new(),
                hints: Vec::new(),
            }],
            issues: Vec::new(),
        };
        let revisions = unenriched_manifest_meetings(&library, &manifest).unwrap();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].meeting(), &valid_id);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn missing_only_prefilter_skips_segments_on_summarized_meetings_in_parallel() {
        use broscribe_core::library::{reset_read_counters, transcript_reads};
        use broscribe_core::schema::{Segment, Source, Word, now};

        let tmp = tempfile::tempdir().unwrap();
        let library = Library::open(tmp.path()).unwrap();

        // 20 meetings (>= 16 exercises `read_each` multi-threaded workers):
        // 18 already summarized (with segments/words) and 2 unsummarized.
        let missing_ids = [
            MeetingId::parse("m-000e00").unwrap(),
            MeetingId::parse("m-000e12").unwrap(),
        ];
        library
            .write(|tx| {
                for n in 0..20usize {
                    let id = MeetingId::parse(&format!("m-000e{n:02x}")).unwrap();
                    let mut m = Meeting::new(id.clone(), Source::Import, now());
                    m.segments.push(Segment {
                        id: 1,
                        track: "t0".into(),
                        speaker: None,
                        start: 0.0,
                        end: 1.0,
                        text: "First synthetic line.".into(),
                        original_text: None,
                        words: vec![Word {
                            text: "First".into(),
                            start: 0.0,
                            end: 0.5,
                        }],
                        speech_overlap: Vec::new(),
                    });
                    m.segments.push(Segment {
                        id: 2,
                        track: "t0".into(),
                        speaker: None,
                        start: 1.0,
                        end: 2.0,
                        text: "Second synthetic line.".into(),
                        original_text: None,
                        words: vec![Word {
                            text: "Second".into(),
                            start: 1.0,
                            end: 1.5,
                        }],
                        speech_overlap: Vec::new(),
                    });
                    if !missing_ids.contains(&id) {
                        let rev = broscribe_core::index::meeting_window_revision(&m);
                        m.enrichment = Some(
                            serde_json::from_value(json!({
                                "provider": "synthetic",
                                "created_at": now(),
                                "summary": "Already summarized.",
                                "stale": false,
                                "revision": rev
                            }))
                            .unwrap(),
                        );
                    }
                    tx.create_meeting_dir(&m)?;
                    tx.save_meeting(&m)?;
                }
                Ok(())
            })
            .unwrap();

        reset_read_counters();
        let selection = meetings_to_enrich(&library, true).unwrap();
        assert!(selection.unreadable.is_empty());
        let found: Vec<_> = selection
            .targets
            .iter()
            .map(|t| t.meeting().clone())
            .collect();
        assert_eq!(found, missing_ids);
        // Only the 2 unsummarized survivors materialize their segments/words (2 segs, 2 words each).
        assert_eq!(transcript_reads(), (4, 4));
    }

    #[test]
    fn approval_refusal_keeps_prior_outcomes_and_avoids_false_interrupt_exit() {
        use broscribe_core::config::ProviderConfig;
        use broscribe_core::schema::{Note, Source, now};
        use std::sync::atomic::AtomicUsize;

        // 1. Unit checks on `enrich_each` (first, middle after failed/skipped, last, real cancel).
        let all = ids(&["m-0000f1", "m-0000f2", "m-0000f3", "m-0000f4"]);
        let cancelled = AtomicBool::new(false);

        // First-row refusal returns `Err` directly when nothing was processed.
        let err = enrich_each(&all, true, &cancelled, |_| {
            Err(Error::Service {
                code: TEMPLATE_CHANGED,
                message: "template changed".into(),
            })
        })
        .unwrap_err();
        assert_eq!(err.code(), TEMPLATE_CHANGED);

        // Middle-row refusal after earlier `failed` + `skipped_existing` keeps all outcomes
        // and reports `refused` rather than `interrupted`.
        let mid = enrich_each(&all, true, &cancelled, |id| match id.as_str() {
            "m-0000f1" => Err(Error::ConsentRequired("fake".into())),
            "m-0000f2" => Err(Error::Service {
                code: SUMMARY_ALREADY_EXISTS,
                message: "already summarized".into(),
            }),
            "m-0000f3" => Err(confirmation::changed()),
            _ => unreachable!("must stop after approval refusal"),
        })
        .unwrap();
        assert!(!mid.stopped());
        assert!(mid.approval_refused());
        assert_eq!(mid.status(), "refused");
        assert!(mid.interrupted.is_none());
        assert_eq!(mid.skipped_existing, 1);
        assert_eq!(mid.failed.len(), 2);
        assert_eq!(mid.failed[0]["meeting_id"], "m-0000f1");
        assert_eq!(mid.failed[1]["meeting_id"], "m-0000f3");
        assert_eq!(
            mid.refused.as_ref().unwrap()["code"],
            confirmation::CHANGED_CODE
        );
        assert_eq!(mid.not_started, vec![all[3].clone()]);
        let mut text = Vec::new();
        write_batch(&mut text, false, 0, &mid).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("Not started (approval changed)"), "{text}");

        // Last-row refusal still reports `refused` (never `complete`).
        let last = enrich_each(&all[..2], true, &cancelled, |id| match id.as_str() {
            "m-0000f1" => Ok(InteractiveEnrich::Ran(Box::new(outcome(
                "m-0000f1",
                Vec::new(),
            )))),
            _ => Err(Error::Service {
                code: TEMPLATE_CHANGED,
                message: "template changed".into(),
            }),
        })
        .unwrap();
        assert!(!last.stopped());
        assert!(last.approval_refused());
        assert_eq!(last.status(), "refused");
        assert_eq!(last.done.len(), 1);
        assert!(last.not_started.is_empty());

        // Real Ctrl-C between meetings still reports `interrupted`.
        let real_cancel = AtomicBool::new(false);
        let interrupted_between = enrich_each(&all[..2], true, &real_cancel, |id| {
            real_cancel.store(true, Ordering::SeqCst);
            Ok(InteractiveEnrich::Ran(Box::new(outcome(
                id.as_str(),
                Vec::new(),
            ))))
        })
        .unwrap();
        assert!(interrupted_between.stopped());
        assert!(!interrupted_between.approval_refused());
        assert_eq!(interrupted_between.status(), "interrupted");
        assert_eq!(interrupted_between.not_started, vec![all[1].clone()]);

        // 2. End-to-end `run_with_confirm`: editing the template mid-batch exits 1
        //    with `status: "refused"` for both middle-row and last-row refusals.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deps = crate::Deps::fake(root);
        let mut paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        paths.data_dir = root.join("data");
        paths.cache_dir = root.join("cache");
        paths.library_from_env = None;
        paths.default_library_dir = root.join("library");
        std::fs::create_dir_all(&paths.data_dir).unwrap();

        let library = Library::open(&paths.default_library_dir).unwrap();
        library
            .write(|tx| {
                for id_str in ["m-0000f1", "m-0000f2", "m-0000f3"] {
                    let mut m =
                        Meeting::new(MeetingId::parse(id_str).unwrap(), Source::Import, now());
                    m.notes.push(Note {
                        at_s: 0.0,
                        text: format!("Synthetic note for {id_str}."),
                    });
                    tx.create_meeting_dir(&m)?;
                    tx.save_meeting(&m)?;
                }
                Ok(())
            })
            .unwrap();

        templates::save_user(
            &paths.data_dir,
            "mid-edit",
            "Mid edit",
            "",
            "Body version 1.",
        )
        .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = hits.clone();
        let stop_bg = stop.clone();
        let data_bg = paths.data_dir.clone();
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Read, Write};
            let reply_json = json!({
                "choices": [{
                    "message": {
                        "content": json!({
                            "title": null,
                            "summary": "Synthetic summary.",
                            "decisions": [],
                            "actions": [],
                            "topics": [],
                            "keywords": [],
                            "tags": []
                        }).to_string()
                    }
                }]
            })
            .to_string();
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let mut stream = stream.unwrap();
                let n = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let mut payload = vec![0u8; len];
                reader.read_exact(&mut payload).unwrap();
                // Mutate the template body after each completed provider call so
                // the very next meeting in the batch hits `template_changed`.
                templates::save_user(
                    &data_bg,
                    "mid-edit",
                    "Mid edit",
                    "",
                    &format!("Mutated body after call {n}."),
                )
                .unwrap();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_json}",
                    reply_json.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });

        let mut config = Config::default();
        config.providers.insert(
            "openai-http".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(now()),
                base_url: Some(format!("http://127.0.0.1:{port}/v1")),
                model: Some("gpt-test".into()),
                ..ProviderConfig::default()
            },
        );
        config.enrichment.default_template = Some("mid-edit".into());
        config.save(&paths.data_dir).unwrap();

        // Run 1 (3 targets): m-0000f1 succeeds, m-0000f2 refused, m-0000f3 not_started -> exit 1.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut exit_code = None;
        Ctx::scoped(
            &deps,
            true,
            None,
            paths.clone(),
            None,
            &mut out,
            &mut err,
            |ctx| {
                run(
                    ctx,
                    EnrichArgs {
                        all: true,
                        yes: true,
                        ..Default::default()
                    },
                )
                .unwrap();
                exit_code = ctx.exit_code;
            },
        );
        let first: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(exit_code, Some(1), "middle refusal must exit 1: {first}");
        assert_eq!(first["status"], "refused", "{first}");
        assert_eq!(first["enriched"].as_array().unwrap().len(), 1, "{first}");
        assert_eq!(first["refused"]["meeting_id"], "m-0000f2", "{first}");
        assert_eq!(first["refused"]["code"], TEMPLATE_CHANGED, "{first}");
        assert!(first["interrupted"].is_null(), "{first}");
        assert_eq!(first["not_started"], json!(["m-0000f3"]), "{first}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Run 2 (2 remaining targets: m-0000f2, m-0000f3): m-0000f2 succeeds, last-row m-0000f3
        // refused with empty `not_started` -> still exits 1 with `status: "refused"`.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut exit_code = None;
        Ctx::scoped(
            &deps,
            true,
            None,
            paths.clone(),
            None,
            &mut out,
            &mut err,
            |ctx| {
                run(
                    ctx,
                    EnrichArgs {
                        all: true,
                        yes: true,
                        ..Default::default()
                    },
                )
                .unwrap();
                exit_code = ctx.exit_code;
            },
        );
        let second: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(exit_code, Some(1), "last-row refusal must exit 1: {second}");
        assert_eq!(second["status"], "refused", "{second}");
        assert_eq!(second["enriched"].as_array().unwrap().len(), 1, "{second}");
        assert_eq!(second["refused"]["meeting_id"], "m-0000f3", "{second}");
        assert_eq!(second["refused"]["code"], TEMPLATE_CHANGED, "{second}");
        assert_eq!(second["not_started"], json!([]), "{second}");
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        server.join().unwrap();
    }
}
