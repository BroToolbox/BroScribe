//! The queue worker behind `broscribe queue work` (plan §8 items 1, 18, 20):
//! claims queued jobs of every kind through the library queue (leases and
//! lock, so it runs safely next to other processes) and executes them until
//! nothing runnable is left.
//!
//! Job kinds:
//! - [`IMPORT_KIND`] and [`IMPORT_OTHER_AUDIO_KIND`]: a single-file import
//!   that was enqueued but not finished
//!   (crashed or failed run). Input `{"path","sha256"}` plus the optional
//!   import flags `handling`, `language`, `title`, `started_at`, `import_kind`.
//!   Prepared interactive requests never run again. Interrupted Move
//!   journals are settled separately, even after the last attempt.
//! - [`MANIFEST_KIND`]: manifest meetings. Jobs whose analysis is checkpointed
//!   (`hints.json`) are finished by running the batch's enrolment and resolve
//!   phases; jobs interrupted before that need the manifest again and are
//!   marked failed.
//! - [`CONFIRM_KIND`]: confirmation samples after the app named a speaker
//!   (the app already applied the centroid fallback). Input `{"meeting_id",
//!   "speaker_id","person_id","model"}`. Revalidates the person, the
//!   assignment, the model and forget state outside and again inside the
//!   commit; the samples replace the centroid voiceprint naming added. Voiceprint
//!   IDs are deterministic, so running a job twice changes nothing. Samples
//!   for manually named transcript lines use the same job kind and sample
//!   writer, fenced by the selected track, explicit attribution and forget state.
//!   A commit that changes the person's voiceprints first requests identity
//!   reevaluation with the meeting first ([`broscribe_core::learning`]).
//! - [`REIDENTIFY_KIND`]: identity reevaluation of one embedding model after
//!   confirmed evidence changed ([`crate::reidentify`]). Keyed by the model;
//!   input [`broscribe_core::learning::ReidentifyInput`]. A run visits at
//!   most [`crate::reidentify::MEETINGS_PER_RUN`] meetings and then goes to
//!   the back of the queue; a `done` job keeps its report.
//! - [`PLAYBACK_KIND`]: a 16 kHz mono WAV of a recording the player cannot
//!   open natively, in the profile's playback folder. Input `{"meeting_id"}`.
//! - [`VECTORS_KIND`]: search vectors of one meeting whose windows an
//!   in-process identity write changed (the app separating members from a
//!   speaker group while naming or rejecting). Input `{"meeting_id"}`, keyed
//!   by the meeting, so one job stands for any number of such writes. The job
//!   embeds the windows still missing a vector with the text model configured
//!   when it runs; without one there is nothing to embed.
//!
//! A job is runnable when it is `queued`, `running` or `analyzed`, or
//! `failed` with fewer than [`MAX_ATTEMPTS`] claims, and nobody live holds
//! its lease. Each job is tried at most once per [`work_queue`] call, except
//! a reidentify job after a successful run: it runs again when it is
//! claimable again (continued, last in line by then, or requested again by
//! a later job). `done` jobs of the confirm, playback and vectors kinds are
//! removed right away, so enqueueing the same key later runs it again.

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow::{self, Break, Continue};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use broscribe_core::identity;
use broscribe_core::index::Index;
use broscribe_core::ops::{
    ConfirmationSample, HINTS_JSON, LineConfirmationInput, SegmentFingerprint,
    SpeakerCentroidsInput, line_sample_supported, playback_cache_candidate, ready_playback_cache,
};
use broscribe_core::process::ProcessProbe;
use broscribe_core::publication::{RetentionTarget, TranscriptRevision};
use broscribe_core::queue::{
    CONFIRM_KIND, ConfirmationRequest, IMPORT_KIND, IMPORT_OTHER_AUDIO_KIND, Job, JobId, JobState,
    LeaseHandle, MANIFEST_KIND, MergeVoiceFence, Next, PLAYBACK_KIND, Queue, REPROCESS_KIND,
    StoredPercents, VECTORS_KIND,
};
use broscribe_core::retention::PLAYBACK_CACHE_DIR;
use broscribe_core::schema::{
    self, Assignment, Meeting, RecordingState, Strength, UtterancePerson, Voiceprint,
    VoiceprintKind, VoiceprintOrigin, VoiceprintSource, Voiceprints,
};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, SpeakerId, fsutil, paths};
use broscribe_models::{ModelProvider, ModelSet, SpeechModels};
use serde::{Deserialize, Serialize};

use crate::Env;
use crate::analyze::centroid_of;
use crate::audio::{
    KeptSamples, Samples as _, TARGET_RATE, decode_meeting_ranges, decode_meeting_track,
};
use crate::batch::{
    AccountingError, job_batch_active, job_deferred_in_batch, resume_batches_for_worker,
};
#[cfg(test)]
use crate::confirm::confirmation_samples;
use crate::confirm::{
    confirmation_plan, embed_confirmation_plan, embed_confirmation_turns,
    resolve_confirmation_track_path, speaker_centroid_turns,
};
use crate::enrich::{ApprovalAtSave, ENRICH_KIND, QueuedRun, automatic_confirmation};
use crate::import::{
    MoveOutcome, MoveRecovery, discard_abandoned_setup_imports, is_folder_import, is_setup_import,
    recover_due_moves, resume_import_job, setup_import_discarded,
};
use crate::recognition::JobProgress;
use crate::record::{self, RecordInput};
use crate::reidentify::{MEETINGS_PER_RUN, REIDENTIFY_KIND};
use crate::template::TEMPLATE_KIND;
use crate::translate::TRANSLATE_KIND;
use broscribe_core::queue::{
    RECORD_FINAL_KIND as FINALIZE_KIND, RECORD_PROVISIONAL_KIND as PROVISIONAL_KIND,
};

/// Every kind the worker runs, in no particular order (jobs run oldest first).
pub const WORKER_KINDS: [&str; 13] = [
    IMPORT_KIND,
    IMPORT_OTHER_AUDIO_KIND,
    MANIFEST_KIND,
    CONFIRM_KIND,
    PLAYBACK_KIND,
    VECTORS_KIND,
    FINALIZE_KIND,
    PROVISIONAL_KIND,
    ENRICH_KIND,
    TEMPLATE_KIND,
    TRANSLATE_KIND,
    REPROCESS_KIND,
    REIDENTIFY_KIND,
];
/// A `failed` job is retried until it has been claimed this many times.
pub use broscribe_core::queue::MAX_ATTEMPTS;

pub use broscribe_core::ops::playback_cache_path;

/// `event` of one progress line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerEventKind {
    JobStarted,
    Progress,
    JobDone,
    JobFailed,
    /// Nothing runnable is left; the worker is about to return.
    Idle,
}

/// One progress line of `queue work --json-progress`:
/// `{"event","job_id","kind","fraction","message"}` (absent fields omitted).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkerEvent {
    pub event: WorkerEventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meeting_id: Option<MeetingId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_attempt: Option<String>,
    /// 0.0–1.0 within the job.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retention_stop: Option<broscribe_ipc::RetentionStop>,
}

impl WorkerEvent {
    fn job(
        event: WorkerEventKind,
        job: &Job,
        fraction: Option<f64>,
        message: Option<String>,
    ) -> Self {
        Self {
            event,
            job_id: Some(job.id.to_string()),
            kind: Some(job.kind.clone()),
            meeting_id: job.meeting_id(),
            failure_attempt: None,
            fraction,
            message,
            retention_stop: None,
        }
    }

    fn idle() -> Self {
        Self {
            event: WorkerEventKind::Idle,
            job_id: None,
            kind: None,
            meeting_id: None,
            failure_attempt: None,
            fraction: None,
            message: None,
            retention_stop: None,
        }
    }
}

/// Receives the worker's events in order.
pub type EventSink<'a> = &'a mut (dyn FnMut(&WorkerEvent) + Send);

/// Runs `run` while the percents its lease stores go to `emit`, from a thread
/// of their own: the heartbeat never waits for the output.
fn with_events<T>(job: &Job, emit: EventSink<'_>, run: impl FnOnce(&StoredPercents) -> T) -> T {
    let (sender, stored) = std::sync::mpsc::channel();
    let percents = Arc::new(sender);
    std::thread::scope(|scope| {
        let events = std::thread::Builder::new().spawn_scoped(scope, move || {
            for percent in stored {
                emit(&WorkerEvent::job(
                    WorkerEventKind::Progress,
                    job,
                    Some(f64::from(percent) / 100.0),
                    None,
                ));
            }
        });
        if let Err(error) = events {
            tracing::warn!(job = %job.id, %error, "running without progress events");
        }
        // Leases hold it weakly, so the thread ends with this run.
        let percents = percents;
        run(&percents)
    })
}

#[derive(Clone)]
pub struct WorkerOptions {
    /// The app cache folder (holds the playback cache).
    pub cache_dir: PathBuf,
    /// Run at most one job.
    pub once: bool,
    pub encoder: Arc<dyn broscribe_platform::AudioEncoder + Send + Sync>,
    pub data_dir: PathBuf,
    pub secrets: Arc<dyn broscribe_platform::SecretStore>,
    /// The helper's live system-calendar opt-in, checked whenever a recording
    /// consumes native events from its durable calendar snapshot.
    pub calendar_authority: Arc<dyn broscribe_platform::CalendarAuthority>,
}

impl WorkerOptions {
    pub fn new(
        cache_dir: PathBuf,
        encoder: Arc<dyn broscribe_platform::AudioEncoder + Send + Sync>,
        data_dir: PathBuf,
        secrets: Arc<dyn broscribe_platform::SecretStore>,
        calendar_authority: Arc<dyn broscribe_platform::CalendarAuthority>,
    ) -> Self {
        Self {
            cache_dir,
            once: false,
            encoder,
            data_dir,
            secrets,
            calendar_authority,
        }
    }
}
/// Search follow-up with the originating operation's approval and publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeferredSearch {
    pub publication: crate::vectors::SearchPublication,
    pub confirmation: String,
    pub model: Option<String>,
}

impl DeferredSearch {
    fn local(publication: TranscriptRevision) -> Self {
        Self {
            publication,
            confirmation: String::new(),
            model: None,
        }
    }

    fn from_publish(
        publication: crate::vectors::SearchPublication,
        config: &broscribe_core::config::Config,
        data_dir: &std::path::Path,
    ) -> Self {
        Self {
            publication,
            confirmation: crate::vectors::search_confirmation(config, data_dir).unwrap_or_default(),
            model: Some(config.profile.text_embedding.trim().to_owned()),
        }
    }
}

/// Counts of one [`work_queue`] call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WorkerSummary {
    pub done: usize,
    pub failed: usize,
    /// Failures among the job IDs explicitly requested of [`work_jobs`] (or
    /// [`work_job`]), excluding discovered manifest siblings. `broscribe-worker
    /// run-one` checks this for its process exit status so a sibling failure
    /// does not make the daemon reconcile a deferred target job as crashed.
    #[serde(skip)]
    pub requested_failed: usize,
    /// Jobs another process took before this one could.
    pub busy: usize,
    /// Meetings completed by import, final recording or reprocess jobs
    /// (for the caller's post-identity steps, including search vectors).
    pub imported: Vec<MeetingId>,
    #[serde(skip)]
    pub(crate) search: Vec<DeferredSearch>,
    #[serde(skip)]
    pub(crate) retention: Vec<RetentionTarget>,
    /// Meetings whose confirmation jobs completed successfully.
    pub named: Vec<MeetingId>,
    /// Meetings whose identities a reidentify job changed (or repaired);
    /// retention follows them as it follows `named`, and their search
    /// vectors were queued for refresh when their windows changed.
    pub reidentified: Vec<MeetingId>,
    /// Meetings whose search vectors a refresh job brought up to date.
    pub refreshed: Vec<MeetingId>,
    /// A manifest batch was resolved: any manifest meeting may have changed.
    pub batches_resolved: bool,
    /// Retention runs after a completed job that failed; the job keeps its
    /// outcome and the queue goes on.
    pub retention_failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub retention_interruptions: Vec<crate::retention::RetentionReport>,
}

impl WorkerSummary {
    fn published_for_search(&mut self, work: DeferredSearch) {
        self.retention.extend(work.publication.retention_target());
        self.search.push(work);
    }
}

/// What running one job gave.
enum Outcome {
    Done(String),
    /// Another live process holds it.
    Busy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DecodedTrackKey {
    path: PathBuf,
    version: broscribe_core::cleanup::FileVersion,
    track_index: usize,
    sha256: String,
}

#[derive(Default)]
pub(crate) struct WorkerModels {
    meeting: Option<(broscribe_core::config::Profile, ModelSet)>,
    speech: Option<(broscribe_core::config::Profile, SpeechModels)>,
    embedder: Option<(String, Box<dyn broscribe_models::SpeakerEmbedder + Send>)>,
    text: Option<(
        crate::vectors::LocalTextModelKey,
        std::sync::Arc<crate::vectors::TextModel>,
    )>,
    /// Single-entry decoded PCM cache reused across consecutive confirmation
    /// jobs targeting the same track, bracketed by [`broscribe_core::cleanup::FileVersion`]
    /// so replaced or rewritten audio never hits a stale entry.
    decoded_track: Option<(DecodedTrackKey, Arc<KeptSamples>)>,
    /// Referenced files the current voice job verified.
    checked: crate::audio::CheckedFiles,
}

/// The longest track kept decoded between voice jobs: 256 MiB, about 70
/// minutes.
const KEPT_TRACK: usize = (256 << 20) / size_of::<f32>();

impl WorkerModels {
    /// Release all cached ML runtimes (keeping any confirmation PCM cache intact
    /// when only switching to the lightweight speaker embedder).
    fn drop_models(&mut self) {
        self.meeting = None;
        self.speech = None;
        self.embedder = None;
        self.text = None;
    }

    fn clear_decoded_track(&mut self) {
        self.decoded_track = None;
    }

    /// Release all cached model sets and decoded track buffers before heavy
    /// non-ML stages so two multi-GB runtimes never coexist in RAM.
    fn drop_all(&mut self) {
        self.drop_models();
        self.clear_decoded_track();
    }

    pub(crate) fn meeting_for(
        &mut self,
        provider: &dyn ModelProvider,
        profile: &broscribe_core::config::Profile,
    ) -> Result<&mut ModelSet> {
        self.clear_decoded_track();
        let reuse = self.meeting.as_ref().is_some_and(|(p, _)| p == profile);
        if !reuse {
            self.drop_all();
            let loaded = provider.load(profile)?;
            self.meeting = Some((profile.clone(), loaded));
        }
        Ok(&mut self.meeting.as_mut().expect("meeting models loaded").1)
    }

    pub(crate) fn speech_for(
        &mut self,
        provider: &dyn ModelProvider,
        profile: &broscribe_core::config::Profile,
    ) -> Result<&mut SpeechModels> {
        self.clear_decoded_track();
        let reuse = self.speech.as_ref().is_some_and(|(p, _)| p == profile);
        if !reuse {
            self.drop_all();
            let loaded = provider.load_speech(profile)?;
            self.speech = Some((profile.clone(), loaded));
        }
        Ok(&mut self.speech.as_mut().expect("speech models loaded").1)
    }

    /// Returns a text embedding model for `config`, reusing the cached local
    /// runtime across consecutive `refresh-vectors` jobs when the model ID,
    /// `models.toml` bytes and `.verified` marker are unchanged. Releases any
    /// other heavy runtimes before loading.
    fn text_for(
        &mut self,
        config: &broscribe_core::config::Config,
        data_dir: &Path,
        secrets: &dyn broscribe_platform::SecretStore,
        execution: &broscribe_models::ExecutionContext,
    ) -> Result<std::sync::Arc<crate::vectors::TextModel>> {
        self.clear_decoded_track();
        if let Some(spec) = crate::vectors::resolve_local_text_model(config, data_dir) {
            if let Some((cached_key, cached_model)) = &self.text
                && *cached_key == spec.key
            {
                return Ok(std::sync::Arc::clone(cached_model));
            }
            self.drop_all();
            let loaded = std::sync::Arc::new(spec.load(data_dir)?);
            if loaded.embedder().is_some() {
                self.text = Some((spec.key, std::sync::Arc::clone(&loaded)));
            }
            return Ok(loaded);
        }
        self.drop_all();
        Ok(std::sync::Arc::new(crate::vectors::text_model(
            config, data_dir, secrets, execution,
        )?))
    }

    /// Returns a speaker embedder for `model_id`, reusing the loaded
    /// `meeting.embedder` or cached standalone embedder when the ID matches.
    /// Otherwise releases all other cached runtimes before loading `model_id`
    /// so two heavy runtimes never coexist in RAM, and caches the embedder
    /// across consecutive confirmation jobs for the same model.
    fn embedder_for(
        &mut self,
        provider: &dyn ModelProvider,
        model_id: &str,
    ) -> Result<&dyn broscribe_models::SpeakerEmbedder> {
        if self
            .meeting
            .as_ref()
            .is_some_and(|(_, set)| set.embedder.model_id() == model_id)
        {
            return Ok(self.meeting.as_ref().expect("checked").1.embedder.as_ref());
        }
        let reuse_cached = self.embedder.as_ref().is_some_and(|(id, _)| id == model_id);
        if !reuse_cached {
            self.drop_models();
            let loaded = provider.load_embedder(model_id)?;
            self.embedder = Some((model_id.to_owned(), loaded));
        }
        Ok(self.embedder.as_ref().expect("embedder loaded").1.as_ref())
    }

    /// Decodes `ranges` (meeting time) of a confirmation track at 16 kHz mono,
    /// reusing the last decoded track when consecutive confirmation jobs target
    /// the same file and track and its [`broscribe_core::cleanup::FileVersion`]
    /// is unchanged. A second job that needs other ranges keeps the whole
    /// track, so jobs of one track decode it at most twice in a row. A track
    /// over [`KEPT_TRACK`] is decoded for each job instead.
    fn decode_confirmation_track(
        &mut self,
        lib: &Library,
        decoders: &broscribe_platform::DecoderChain,
        meeting: &Meeting,
        source: &crate::audio::TrackSource,
        ranges: &[crate::ranges::Range],
    ) -> Result<Option<Arc<KeptSamples>>> {
        let path = resolve_confirmation_track_path(lib, meeting, source)?;
        if !broscribe_core::cleanup::is_file(&path)? {
            if self
                .decoded_track
                .as_ref()
                .is_some_and(|(key, _)| key.path == path)
            {
                self.decoded_track = None;
            }
            return Ok(None);
        }
        let version_of = |p: &Path| {
            std::fs::File::open(p)
                .and_then(|file| broscribe_core::cleanup::FileVersion::from_file(&file))
                .ok()
        };
        let before = version_of(&path);
        let mut another = false;
        if let Some(version) = before
            && let Some((cached_key, cached_samples)) = &self.decoded_track
            && cached_key.path == path
            && cached_key.version == version
            && cached_key.track_index == source.track_index
            && cached_key.sha256 == source.sha256
        {
            if cached_samples.holds(ranges, source.offset_s) {
                return Ok(Some(Arc::clone(cached_samples)));
            }
            another = cached_samples.total() <= KEPT_TRACK;
        }
        // Drop any previously cached track before decoding its replacement so
        // peak PCM memory never holds two full tracks concurrently.
        self.decoded_track = None;
        let checked = &mut self.checked;
        let samples = Arc::new(if another {
            KeptSamples::whole(decode_meeting_track(
                lib, decoders, meeting, source, checked,
            )?)
        } else {
            decode_meeting_ranges(lib, decoders, meeting, source, ranges, checked)?
        });
        if let Some(version) = before
            && version_of(&path) == Some(version)
        {
            self.decoded_track = Some((
                DecodedTrackKey {
                    path,
                    version,
                    track_index: source.track_index,
                    sha256: source.sha256.clone(),
                },
                Arc::clone(&samples),
            ));
        } else {
            self.decoded_track = None;
        }
        Ok(Some(samples))
    }
}

/// Settle due Move journals independently of processing attempts. The
/// interrupted import may have been prepared in a foreground process that
/// no longer exists. No speech or speaker models are needed for this pass.
pub fn recover_interrupted_moves(env: &Env<'_>, opts: &WorkerOptions) -> Result<WorkerSummary> {
    recover_and_report_moves(env, opts, &[], &mut |_| {})
}

fn recover_and_report_moves(
    env: &Env<'_>,
    opts: &WorkerOptions,
    jobs: &[Job],
    emit: EventSink<'_>,
) -> Result<WorkerSummary> {
    let completed: Vec<_> = recover_due_moves(env)?
        .into_iter()
        .filter(|r| r.outcome == MoveOutcome::Completed)
        .collect();
    let mut summary = WorkerSummary {
        done: completed.len(),
        ..Default::default()
    };
    follow_up_completed_moves(env, &opts.data_dir, &completed, &mut summary);
    // The fallback worker may already have reported this exact run as
    // interrupted. Clear it only for a successfully published Move.
    for recovered in &completed {
        if let Some(job) = jobs.iter().find(|job| job.id == recovered.job_id) {
            let mut done = WorkerEvent::job(WorkerEventKind::JobDone, job, Some(1.0), None);
            done.meeting_id.clone_from(&recovered.meeting_id);
            emit(&done);
        }
    }
    if let Err(e) = apply_completed_retention(env, opts, &summary.retention) {
        let message = format!("retention after move recovery failed: {e} ({})", e.code());
        tracing::warn!("{message}");
        summary.retention_failures.push(message);
    }
    Ok(summary)
}

/// Runs runnable jobs, oldest first, until none is left (or one with
/// `once`), then emits `idle`. Per-job failures are reported as
/// `job_failed` events and recorded on the job; only queue-wide errors
/// (unreadable queue folder) end the run with an error.
pub fn work_queue(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    emit: EventSink<'_>,
) -> Result<WorkerSummary> {
    let queue = Queue::open(env.lib.root())?;
    discard_abandoned_setup_imports_logged(env);
    let mut tried: HashSet<JobId> = HashSet::new();
    let mut models = WorkerModels::default();
    let mut snap = queue.snapshot()?;
    snap.jobs.retain(|job| env.lib.can_run_job(job));
    if !snap
        .pending_work(env.probe, &|_| std::time::Duration::ZERO)
        .exhausted
        .is_empty()
    {
        env.lib.write(|tx| queue.fail_exhausted(tx, env.probe))?;
        snap = queue.snapshot()?;
        snap.jobs.retain(|job| env.lib.can_run_job(job));
    }
    let mut summary = if queue
        .pending_move_recoveries(&snap, env.probe)
        .runnable
        .is_empty()
    {
        WorkerSummary::default()
    } else {
        recover_and_report_moves(env, opts, &snap.jobs, emit)?
    };
    if opts.once && summary.done > 0 {
        emit(&WorkerEvent::idle());
        return Ok(summary);
    }
    while let Some(job) = next_job(env.lib, &queue, env.probe, &tried)? {
        tried.insert(job.id.clone());
        let before = summary.retention.len();
        dispatch(
            env,
            provider,
            opts,
            &queue,
            &job,
            &mut models,
            &mut tried,
            None,
            false,
            emit,
            &mut summary,
        );
        if let Err(e) = apply_completed_retention(env, opts, &summary.retention[before..]) {
            retention_failed(&job, &e, emit, &mut summary);
        }
        if opts.once {
            break;
        }
    }
    emit(&WorkerEvent::idle());
    Ok(summary)
}

/// Runs only job `id` (a manifest job takes the rest of its batch group
/// along), whatever its turn in the queue; `not_found` when it does not
/// exist. No `idle` event: the caller decides what comes next.
pub fn work_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    id: &JobId,
    emit: EventSink<'_>,
) -> Result<WorkerSummary> {
    work_jobs(
        env,
        provider,
        opts,
        std::slice::from_ref(id),
        &|| false,
        emit,
    )
}

/// [`work_job`] for each of `ids` in turn, with the models and audio the
/// earlier ones loaded. Ends after a failed job, or before the next one once
/// `stop` says so. A later job that may not run now is skipped: cancelled, or
/// taken by another worker, even if it waits for its retry by now.
pub fn work_jobs(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    ids: &[JobId],
    stop: &dyn Fn() -> bool,
    emit: EventSink<'_>,
) -> Result<WorkerSummary> {
    let queue = Queue::open(env.lib.root())?;
    let mut models = WorkerModels::default();
    let mut summary = WorkerSummary::default();
    let requested: HashSet<JobId> = ids.iter().cloned().collect();
    let mut swept = false;
    for (n, id) in ids.iter().enumerate() {
        if n > 0 && (summary.requested_failed > 0 || stop()) {
            break;
        }
        let job = match queue.get(id) {
            Err(Error::NotFound(_)) if ids.len() > 1 => continue,
            job => job?,
        };
        if !env.lib.can_run_job(&job) {
            continue;
        }
        if job.is_prepared_import() {
            return recover_and_report_moves(env, opts, std::slice::from_ref(&job), emit);
        }
        if !swept {
            discard_abandoned_setup_imports_logged(env);
            swept = true;
        }
        let before = summary.retention.len();
        dispatch(
            env,
            provider,
            opts,
            &queue,
            &job,
            &mut models,
            &mut HashSet::from([job.id.clone()]),
            Some(&requested),
            n > 0,
            emit,
            &mut summary,
        );
        if let Err(e) = apply_completed_retention(env, opts, &summary.retention[before..]) {
            retention_failed(&job, &e, emit, &mut summary);
        }
    }
    Ok(summary)
}

/// Startup recovery of the worker: setup Try-it imports a killed or
/// cancelled setup step left behind go, whether or not another import
/// follows. A failure is logged; the queue still runs.
fn discard_abandoned_setup_imports_logged(env: &Env<'_>) {
    match discard_abandoned_setup_imports(env.lib, env.probe) {
        Ok(out) => {
            if !out.discarded.is_empty() {
                tracing::info!(
                    "discarded {} abandoned setup import(s)",
                    out.discarded.len()
                );
            }
            // Each kept job was logged with its code by the sweep.
            if !out.unchecked.is_empty() {
                tracing::warn!(
                    "kept {} setup import(s) whose state could not be checked",
                    out.unchecked.len()
                );
            }
        }
        Err(e) => tracing::warn!("discarding abandoned setup imports: {e}"),
    }
}

/// Both the daemon's run-one path and the standalone queue worker enforce
/// retention after completion, once audio-consuming leases have been
/// released, under the policy configured now (not when the worker started).
fn apply_completed_retention(
    env: &Env<'_>,
    opts: &WorkerOptions,
    retention: &[RetentionTarget],
) -> Result<()> {
    if retention.is_empty() {
        return Ok(());
    }
    #[cfg(test)]
    if RETENTION_FAILS.get() {
        return Err(Error::Internal("failpoint retention".into()));
    }
    crate::retention::apply_targets(
        env.lib,
        &opts.data_dir,
        env.probe,
        retention,
        &opts.cache_dir,
    )
    .map(|_| ())
}

#[cfg(test)]
thread_local! {
    static RETENTION_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Reports a failed post-completion retention run as a progress event of the
/// job that triggered it; the job's own outcome stands.
fn retention_failed(job: &Job, e: &Error, emit: EventSink<'_>, summary: &mut WorkerSummary) {
    let message = format!("retention after completion failed: {e} ({})", e.code());
    tracing::warn!(job = %job.id, "{message}");
    emit(&WorkerEvent::job(
        WorkerEventKind::Progress,
        job,
        None,
        Some(message.clone()),
    ));
    summary.retention_failures.push(message);
}

/// Runs one job by kind and reports it. `later`: it was chosen with an
/// earlier job, so a voice job is claimed only if it is still due.
#[allow(clippy::too_many_arguments)]
fn dispatch(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    queue: &Queue,
    job: &Job,
    models: &mut WorkerModels,
    tried: &mut HashSet<JobId>,
    requested: Option<&HashSet<JobId>>,
    later: bool,
    emit: EventSink<'_>,
    summary: &mut WorkerSummary,
) {
    if job.kind != CONFIRM_KIND {
        models.clear_decoded_track();
    }
    if job.kind == MANIFEST_KIND {
        manifest_jobs(
            env, provider, opts, models, queue, job, tried, requested, emit, summary,
        );
        return;
    }
    // No fraction until something is measured.
    emit(&WorkerEvent::job(
        WorkerEventKind::JobStarted,
        job,
        None,
        None,
    ));
    // The meeting the claimed input names: `job` is only the listing that
    // picked the job, its input may have changed before the claim.
    let mut meeting: Option<MeetingId> = None;
    let result = match job.kind.as_str() {
        kind if broscribe_core::queue::is_import_kind(kind) => with_events(job, emit, |percents| {
            import_job(env, provider, opts, models, queue, job, percents, summary)
        }),
        CONFIRM_KIND => leased_job(
            env, provider, opts, models, queue, job, later, emit, summary,
        ),
        PLAYBACK_KIND => {
            models.drop_all();
            leased_job(
                env, provider, opts, models, queue, job, later, emit, summary,
            )
        }
        VECTORS_KIND => vectors_job(env, opts, models, queue, job, &mut meeting),
        FINALIZE_KIND | PROVISIONAL_KIND => with_events(job, emit, |percents| {
            record_job(env, provider, opts, models, queue, job, percents, summary)
        }),
        ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND => {
            models.drop_all();
            processing_job(
                env,
                provider,
                opts,
                models,
                queue,
                job,
                emit,
                &mut meeting,
                summary,
            )
        }
        REPROCESS_KIND => processing_job(
            env,
            provider,
            opts,
            models,
            queue,
            job,
            emit,
            &mut meeting,
            summary,
        ),
        REIDENTIFY_KIND => reidentify_job(env, opts, queue, job, emit, tried, summary),
        other => Err(Error::Internal(format!("no runner for job kind {other}"))),
    };
    if matches!(result, Ok(Outcome::Done(_)))
        && let Some(id) = meeting
    {
        if job.kind == REPROCESS_KIND {
            summary.imported.push(id);
        } else if job.kind == VECTORS_KIND {
            summary.refreshed.push(id);
        }
    }
    report(queue, job, result, requested, emit, summary);
}

fn report(
    queue: &Queue,
    job: &Job,
    result: Result<Outcome>,
    requested: Option<&HashSet<JobId>>,
    emit: EventSink<'_>,
    summary: &mut WorkerSummary,
) {
    match result {
        Ok(Outcome::Done(message)) => {
            summary.done += 1;
            emit(&WorkerEvent::job(
                WorkerEventKind::JobDone,
                job,
                Some(1.0),
                Some(message),
            ));
        }
        Ok(Outcome::Busy) => {
            summary.busy += 1;
            emit(&WorkerEvent::job(
                WorkerEventKind::JobDone,
                job,
                None,
                Some("left to another process".into()),
            ));
        }
        Err(e) => {
            summary.failed += 1;
            if requested.is_none_or(|ids| ids.contains(&job.id)) {
                summary.requested_failed += 1;
            }
            let mut event = WorkerEvent::job(
                WorkerEventKind::JobFailed,
                job,
                None,
                Some(format!("{} ({})", e, e.code())),
            );
            event.failure_attempt = queue
                .get(&job.id)
                .ok()
                .and_then(|stored| stored.failure_attempt_after(job));
            emit(&event);
        }
    }
}

/// The oldest runnable job not tried yet (single queue snapshot across all kinds).
fn next_job(
    lib: &Library,
    queue: &Queue,
    probe: &dyn ProcessProbe,
    tried: &HashSet<JobId>,
) -> Result<Option<Job>> {
    let mut best: Option<Job> = None;
    for job in queue.list_kinds(&WORKER_KINDS)? {
        if tried.contains(&job.id) || !lib.can_run_job(&job) || !runnable(queue, &job, probe) {
            continue;
        }
        let older = best
            .as_ref()
            .is_none_or(|b| (job.created_at, &job.id) < (b.created_at, &b.id));
        if older {
            best = Some(job);
        }
    }
    Ok(best)
}

/// Whether the worker should take `job` now (see the module docs): the
/// claim would accept it ([`Job::is_claimable`]; an interrupted or failed
/// synchronous run is the user's to retry) and its lease is free.
pub fn runnable(queue: &Queue, job: &Job, probe: &dyn ProcessProbe) -> bool {
    !job.is_prepared_import() && job.is_claimable() && lease_free(queue, job, probe)
}

/// No lease, or one its holder no longer holds (stale on either side of
/// the clock, or its process gone): [`Queue::is_held`], the one rule every
/// lease reader shares.
fn lease_free(queue: &Queue, job: &Job, probe: &dyn ProcessProbe) -> bool {
    !queue.is_held(job, probe)
}

/// Marks a job failed through a lease of its own (when free).
fn fail_job(env: &Env<'_>, queue: &Queue, id: &JobId, message: &str) -> Result<()> {
    if let Some(lease) = queue.claim(env.lib, id, env.probe)? {
        let failed = lease.fail(env.lib, message);
        let released = lease.release(env.lib);
        failed?;
        released?;
    }
    Ok(())
}

fn input<T: for<'de> Deserialize<'de>>(job: &Job) -> Result<T> {
    serde_json::from_value(job.input.clone())
        .map_err(|e| Error::InvalidInput(format!("job {} has an invalid input: {e}", job.id)))
}

/// The meeting the input names (`meeting_id`), if any.
fn input_meeting(input: &serde_json::Value) -> Option<MeetingId> {
    input
        .get("meeting_id")
        .and_then(|v| v.as_str())
        .and_then(|s| MeetingId::parse(s.trim()).ok())
}

/// Runs the final or provisional recording job from its claimed input.
/// Loading the models happens under the lease: a failure is recorded on
/// the job (counting an attempt) like any other.
#[allow(clippy::too_many_arguments)]
fn record_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    models: &mut WorkerModels,
    queue: &Queue,
    job: &Job,
    percents: &StoredPercents,
    summary: &mut WorkerSummary,
) -> Result<Outcome> {
    let Some(lease) = queue.claim(env.lib, &job.id, env.probe)? else {
        return not_claimed(queue, job);
    };
    lease.report_to(percents);
    let claimed = lease.claimed_job();
    let provisional = claimed.kind == PROVISIONAL_KIND;
    let session_id = claimed
        .input
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| (!provisional && !claimed.key.is_empty()).then(|| claimed.key.clone()));
    let approval = ApprovalAtSave::new(&opts.data_dir, schema::Source::Recording);
    let result = input::<RecordInput>(claimed).and_then(|mut parsed| {
        parsed.journal_dir = env
            .lib
            .recording_job_journal(claimed, &parsed.session_id)
            .ok_or_else(|| Error::InvalidInput("recording job has no local journal path".into()))?;
        record::run_with_publication(
            &JobProgress::new(env, &lease).env(env),
            models.meeting_for(provider, &env.config.profile)?,
            &lease,
            &parsed,
            provisional,
            opts.encoder.as_ref(),
            opts.calendar_authority.as_ref(),
            &|| approval.read(),
        )
    });
    match result {
        Ok((id, publication)) => {
            lease.release(env.lib)?;
            if !provisional
                && let Some(session_id) = session_id.as_deref()
                && let Err(error) = env
                    .lib
                    .write(|tx| queue.remove_superseded_provisional(tx, session_id, env.probe))
            {
                tracing::debug!(
                    code = error.code(),
                    session_id,
                    "could not clean up superseded provisional recording jobs"
                );
            }
            if !env.lib.meeting_exists(&id)? {
                return Ok(Outcome::Done("No audio to transcribe.".into()));
            }
            let mut note = String::new();
            if !provisional {
                summary.imported.push(id.clone());
                // Set only by the pass that saved the final transcript: a job
                // run again for a finished meeting queues nothing.
                if let Some(publication) = publication {
                    #[cfg(test)]
                    AFTER_SAVE.take().into_iter().for_each(|switch| switch());
                    match queue_auto_enrich(env, &publication, approval.still_in_force()) {
                        Ok(true) => note = "; enrichment queued".to_owned(),
                        Ok(false) => {}
                        Err(e) => note = format!("; enrichment not queued: {e}"),
                    }
                    summary.published_for_search(DeferredSearch::from_publish(
                        publication,
                        env.config,
                        &opts.data_dir,
                    ));
                }
            }
            Ok(Outcome::Done(format!(
                "{} as {id}{note}",
                if provisional {
                    "provisional transcript"
                } else {
                    "final transcript"
                }
            )))
        }
        Err(e) => {
            let _ = lease.fail(env.lib, e.to_string());
            let _ = lease.release(env.lib);
            Err(e)
        }
    }
}

/// Why a claim returned no lease: a claim that took over a crashed holder
/// with no attempts left marks the job failed (`worker crashed`), which is a
/// failure to report; anything else is another live process's job.
fn not_claimed(queue: &Queue, job: &Job) -> Result<Outcome> {
    match queue.get(&job.id) {
        Ok(j) if j.state == JobState::Failed && j.lease.is_none() => {
            Err(Error::Internal(j.error.unwrap_or_else(|| "failed".into())))
        }
        Ok(_) | Err(Error::NotFound(_)) => Ok(Outcome::Busy),
        Err(e) => Err(e),
    }
}

/// Runs an enrichment, template or reprocessing job from its claimed
/// input; `meeting` gets the meeting that input names.
#[allow(clippy::too_many_arguments)]
fn processing_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    models: &mut WorkerModels,
    queue: &Queue,
    job: &Job,
    emit: EventSink<'_>,
    meeting: &mut Option<MeetingId>,
    summary: &mut WorkerSummary,
) -> Result<Outcome> {
    let Some(lease) = queue.claim(env.lib, &job.id, env.probe)? else {
        return not_claimed(queue, job);
    };
    let claimed = lease.claimed_job();
    let kind = claimed.kind.clone();
    let claimed_input = claimed.input.clone();
    *meeting = input_meeting(&claimed_input);
    // The publication runs inside the lease-checked commit that marks the
    // job done: a worker whose lease was reclaimed publishes nothing.
    let mut reprocessed = None;
    let mut enriched = None;
    let mut fallback_note = None;
    let result = match kind.as_str() {
        ENRICH_KIND => crate::enrich::run_enrich_job(
            env,
            &claimed_input,
            &opts.data_dir,
            opts.secrets.as_ref(),
            Some(&lease),
        )
        .map(|run| {
            review_of(run, |outcome| {
                enriched = outcome.publication;
                fallback_note = outcome.template_fallback;
                outcome.needs_review
            })
        }),
        TEMPLATE_KIND => crate::template::run_template_job(
            env,
            &claimed_input,
            &opts.data_dir,
            opts.secrets.as_ref(),
            Some(&lease),
        )
        .map(|run| review_of(run, |o| o.needs_review)),
        TRANSLATE_KIND => crate::translate::run_translate_job(
            env,
            &claimed_input,
            &opts.data_dir,
            opts.secrets.as_ref(),
            Some(&lease),
        )
        .map(|_| QueuedRun::Ran(Vec::new())),
        _ => with_events(job, emit, |percents| {
            lease.report_to(percents);
            crate::reprocess::run_reprocess_job_leased(
                env,
                &claimed_input,
                provider,
                Some(models),
                &lease,
            )
        })
        .map(|out| {
            if let Some(publication) = out.publication {
                reprocessed = Some(DeferredSearch {
                    publication,
                    confirmation: claimed_input["search_confirmation"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    model: None,
                });
            }
            out.skipped
                .map_or_else(|| QueuedRun::Ran(out.needs_review), QueuedRun::Skipped)
        }),
    };
    match result {
        Ok(run) => {
            // Outcomes that published nothing (skipped) are closed here.
            lease.commit(env.lib, JobState::Done, |_, _| Ok(()))?;
            lease.release(env.lib)?;
            env.lib
                .write(|tx| queue.remove_finished(tx, &kind, env.probe))?;
            if let Some(work) = reprocessed {
                summary.published_for_search(work);
            }
            let mut retention_stop = None;
            if let Some(revision) = &enriched {
                if let Some(approval) = claimed_input.get("retention_confirmation") {
                    let retained = crate::retention::PublicationConfirmation::deserialize(approval)
                        .map_err(|error| {
                            Error::Internal(format!("reading retention confirmation: {error}"))
                        })
                        .and_then(|approval| {
                            crate::retention::apply_confirmed_publications(
                                env.lib,
                                &opts.data_dir,
                                env.probe,
                                std::slice::from_ref(revision),
                                &opts.cache_dir,
                                &approval,
                            )
                        });
                    match retained {
                        Ok(report) => {
                            if let Some(stop) = &report.interruption {
                                retention_stop = Some(stop.reason.clone());
                                summary.retention_interruptions.push(report);
                            }
                        }
                        Err(error) => retention_failed(job, &error, emit, summary),
                    }
                } else {
                    summary.retention.extend(revision.retention_target());
                }
            }
            let mut message = match run {
                QueuedRun::Ran(needs_review) => {
                    let mut message = completion_message(&kind, &needs_review);
                    if let Some(note) = &fallback_note {
                        message.push_str("; ");
                        message.push_str(note);
                    }
                    if let Some(revision) = &enriched {
                        message.push_str(&auto_templates_note(env, opts, &claimed_input, revision));
                    }
                    message
                }
                QueuedRun::Skipped(reason) => format!("{kind} skipped: {reason}"),
            };
            if let Some(reason) = retention_stop {
                let note = format!("Retention stopped because {}.", reason.words());
                message.push_str(". ");
                message.push_str(&note);
                emit(&WorkerEvent {
                    retention_stop: Some(broscribe_ipc::RetentionStop::from(&reason)),
                    ..WorkerEvent::job(WorkerEventKind::Progress, job, None, Some(note))
                });
            }
            Ok(Outcome::Done(message))
        }
        Err(error) => {
            if matches!(kind.as_str(), ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND)
                && matches!(
                    error.code(),
                    "consent_required"
                        | broscribe_core::publication::STALE_TRANSCRIPT
                        | crate::enrich::TEMPLATE_CHANGED
                )
            {
                let _ = lease.fail_terminal(env.lib, error.to_string());
            } else {
                let _ = lease.fail(env.lib, error.to_string());
            }
            let _ = lease.release(env.lib);
            Err(error)
        }
    }
}

/// A generation job's run as the references it left for review.
fn review_of<T>(
    run: QueuedRun<T>,
    needs_review: impl FnOnce(T) -> Vec<String>,
) -> QueuedRun<Vec<String>> {
    match run {
        QueuedRun::Ran(out) => QueuedRun::Ran(needs_review(out)),
        QueuedRun::Skipped(reason) => QueuedRun::Skipped(reason),
    }
}

/// After an automatic enrichment (claimed input `"auto": true`) succeeded,
/// queues `[templates] auto` under the current policy and consent
/// ([`crate::template::queue_auto_templates`]); returns a note for the
/// completion message (empty when nothing was queued). A failure to queue
/// leaves the enrichment's own success standing.
fn auto_templates_note(
    env: &Env<'_>,
    opts: &WorkerOptions,
    input: &serde_json::Value,
    revision: &TranscriptRevision,
) -> String {
    let auto = input.get("auto").and_then(serde_json::Value::as_bool) == Some(true);
    if !auto {
        return String::new();
    }
    let expected = input
        .get("provider_confirmation")
        .and_then(serde_json::Value::as_str);
    match crate::template::queue_auto_templates_bound(env.lib, &opts.data_dir, revision, expected) {
        Ok(ids) if ids.is_empty() => String::new(),
        Ok(ids) => format!("; templates queued: {}", ids.join(", ")),
        Err(e) => {
            tracing::warn!("automatic templates not queued: {}", e.code());
            format!("; templates not queued: {}", e.code())
        }
    }
}

/// `<kind> complete`, plus the references the job left for the user to check.
fn completion_message(kind: &str, needs_review: &[String]) -> String {
    if needs_review.is_empty() {
        return format!("{kind} complete");
    }
    format!(
        "{kind} complete; {} item(s) need review: {}",
        needs_review.len(),
        needs_review.join("; ")
    )
}

// ---- import ----

/// Resumes a queued single-file import with the options stored in it when it
/// was enqueued ([`resume_import_job`] claims it itself and records failures
/// on it); its attempts are kept. A completed recovery applies the
/// `auto_enrich` policy the interrupted import never reached, also for the
/// other files' moves the import's recovery completed, whatever this job's
/// own outcome. Models that fail to load never hold interrupted moves
/// back ([`import_without_models`]).
#[allow(clippy::too_many_arguments)]
fn import_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    models: &mut WorkerModels,
    queue: &Queue,
    job: &Job,
    percents: &StoredPercents,
    summary: &mut WorkerSummary,
) -> Result<Outcome> {
    // A missing source is left to the import: it first recovers an
    // interrupted `move` import of that file.
    let mut completed = Vec::new();
    let result = if job.kind == IMPORT_OTHER_AUDIO_KIND {
        let speech = match models.speech_for(provider, &env.config.profile) {
            Ok(speech) => speech,
            Err(e) => return import_without_models(env, opts, queue, job, e, summary),
        };
        resume_import_job(env, speech, job, &mut completed, percents)
    } else {
        let set = match models.meeting_for(provider, &env.config.profile) {
            Ok(set) => set,
            Err(e) => return import_without_models(env, opts, queue, job, e, summary),
        };
        resume_import_job(env, set, job, &mut completed, percents)
    };
    // Their jobs are gone: these follow-ups are the only ones they get.
    let notes = follow_up_completed_moves(env, &opts.data_dir, &completed, summary);
    let outcome = match result {
        Ok(o) => o,
        Err(Error::LibraryBusy(_)) => return not_claimed(queue, job),
        // Its setup session ended: dropped, not failed.
        Err(_) if setup_import_discarded(queue, job) => {
            return Ok(Outcome::Done(
                "discarded: its setup session ended or its recording is gone".into(),
            ));
        }
        Err(e) => {
            // Errors before the import claimed the job (missing or
            // unreadable source, invalid input) leave it untouched: record
            // them so the attempts limit applies.
            match queue.get(&job.id) {
                Ok(j) if j.updated_at == job.updated_at => {
                    fail_job(env, queue, &job.id, &e.to_string())?;
                }
                _ => {}
            }
            return Err(e);
        }
    };
    let mut kept_folders = outcome.kept_job_folders.clone();
    if outcome.already_exists || outcome.recovered {
        // `import_file` returns early for a known file, or one its move
        // recovery just published, without touching the job: close it here
        // so it is not picked up again.
        let sources: Vec<_> = std::iter::once(outcome.source_path.as_path())
            .chain(completed.iter().map(|r| r.source.as_path()))
            .collect();
        queue.warm_references_for(&job.kind, env.probe);
        let cleaned = env.lib.write(|tx| {
            match queue.get(&job.id) {
                Ok(j) if j.state != JobState::Done => {
                    queue.set_state(tx, &job.id, JobState::Done, None)?;
                }
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            queue.remove_finished_preserving_report(tx, &job.kind, env.probe, &sources)
        })?;
        for kept in cleaned.kept {
            if !kept_folders
                .iter()
                .any(|existing| existing.path == kept.path)
            {
                kept_folders.push(kept);
            }
        }
    }
    let mut message = if outcome.already_exists {
        format!("already imported as {}", outcome.meeting_id)
    } else {
        summary.imported.push(outcome.meeting_id.clone());
        let mut message = format!("imported as {}", outcome.meeting_id);
        if let Some(publication) = outcome.publication {
            let single = !is_folder_import(&job.input) && !is_setup_import(&job.input);
            if single && job.kind == IMPORT_KIND && outcome.enrichment_allowed {
                match queue_auto_enrich(
                    env,
                    &publication,
                    automatic_confirmation(&opts.data_dir, schema::Source::Import),
                ) {
                    Ok(true) => message.push_str("; enrichment queued"),
                    Ok(false) => {}
                    Err(e) => message.push_str(&format!("; enrichment not queued: {e}")),
                }
            }
            summary.published_for_search(if outcome.use_configured_search {
                DeferredSearch::from_publish(publication, env.config, &opts.data_dir)
            } else {
                DeferredSearch::local(publication)
            });
        }
        message
    };
    if outcome.copied_from_managed_storage {
        message.push_str(". Copied into the library from BroScribe storage.");
    }
    if !kept_folders.is_empty() {
        let count = kept_folders.len();
        let suffix = if count == 1 { "" } else { "s" };
        message.push_str(&format!(
            ". Kept {count} finished import folder{suffix} in place ({})",
            kept_folders[0].reason
        ));
    }
    for note in notes {
        message.push_str("; ");
        message.push_str(&note);
    }
    Ok(Outcome::Done(message))
}

/// The import's models could not be loaded (`error`). Interrupted `move`
/// imports are settled anyway ([`recover_due_moves`] needs no models, and the
/// user's files must not wait on them) and the meetings they completed get
/// their follow-ups. Then the failure is recorded on this job through a
/// lease of its own, so its attempts count and a model that never loads
/// stops retrying it ([`MAX_ATTEMPTS`]). A job its own recovery finished
/// is done.
fn import_without_models(
    env: &Env<'_>,
    opts: &WorkerOptions,
    queue: &Queue,
    job: &Job,
    error: Error,
    summary: &mut WorkerSummary,
) -> Result<Outcome> {
    let notes = match recover_due_moves(env) {
        Ok(recovered) => {
            let completed: Vec<MoveRecovery> = recovered
                .into_iter()
                .filter(|r| r.outcome == MoveOutcome::Completed)
                .collect();
            follow_up_completed_moves(env, &opts.data_dir, &completed, summary)
        }
        Err(e) => {
            tracing::warn!("settling interrupted moves failed: {}", e.code());
            Vec::new()
        }
    };
    match queue.get(&job.id) {
        Ok(j) if j.state != JobState::Done => {}
        Ok(_) | Err(Error::NotFound(_)) => {
            let mut message = "nothing left to import: the job was finished meanwhile".to_owned();
            for note in notes {
                message.push_str("; ");
                message.push_str(&note);
            }
            return Ok(Outcome::Done(message));
        }
        Err(e) => return Err(e),
    }
    if let Some(pending) = crate::import::pending_move_recovery(queue, &job.id)? {
        return Err(pending);
    }
    fail_job(
        env,
        queue,
        &job.id,
        &format!("loading the models failed: {error}"),
    )?;
    Err(error)
}

/// Follow-ups of the interrupted `move` imports of other files that an
/// import's recovery completed: each meeting joins `imported` (search
/// vectors and retention after completion) and gets the enrichment its own
/// job would have queued ([`queue_auto_enrich`], by that job's folder
/// classification). Returns one note per meeting, also logged.
fn follow_up_completed_moves(
    env: &Env<'_>,
    data_dir: &Path,
    completed: &[MoveRecovery],
    summary: &mut WorkerSummary,
) -> Vec<String> {
    let mut notes = Vec::new();
    for r in completed {
        let Some(id) = &r.meeting_id else {
            continue;
        };
        summary.imported.push(id.clone());
        let mut note = format!(
            "interrupted import of {} completed as {id}",
            r.source.display()
        );
        if r.source_kept_in_managed_storage {
            note.push_str(", original kept in BroScribe storage");
        }
        if let Some(publication) = &r.publication {
            if !r.folder && r.enrichment_allowed {
                match queue_auto_enrich(
                    env,
                    publication,
                    automatic_confirmation(data_dir, schema::Source::Import),
                ) {
                    Ok(true) => note.push_str(", enrichment queued"),
                    Ok(false) => {}
                    Err(e) => note.push_str(&format!(", enrichment not queued: {e}")),
                }
            }
            summary.published_for_search(DeferredSearch::local(publication.clone()));
        }
        tracing::info!("{note}");
        notes.push(note);
    }
    notes
}

/// Queues enrichment of a meeting just published, a single-file import or a
/// recording's final transcript, under `approval`: what the settings of now
/// allow, not those the worker started with, which can be many minutes old. A
/// meeting without any text is left alone. Returns whether a job was queued.
fn queue_auto_enrich(
    env: &Env<'_>,
    revision: &TranscriptRevision,
    approval: Result<Option<String>>,
) -> Result<bool> {
    let Some(confirmation) = approval? else {
        return Ok(false);
    };
    let meeting = env.lib.load_meeting(revision.meeting())?;
    if !meeting.import_kind.is_meeting() || !crate::enrich::has_input(&meeting) {
        return Ok(false);
    }
    env.lib
        .write(|tx| crate::enrich::enqueue_enrich(tx, revision, Some(&confirmation)))?;
    Ok(true)
}

#[cfg(test)]
thread_local! {
    /// Runs once between the save of a final transcript and its summary.
    static AFTER_SAVE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

// ---- manifest meetings ----

/// Finishes every runnable manifest job together: checkpointed ones through
/// the batch's enrolment and resolve phases (an empty manifest resumes the
/// jobs in the queue), the others are marked failed.
#[allow(clippy::too_many_arguments)]
fn manifest_jobs(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    models: &mut WorkerModels,
    queue: &Queue,
    first: &Job,
    tried: &mut HashSet<JobId>,
    requested: Option<&HashSet<JobId>>,
    emit: EventSink<'_>,
    summary: &mut WorkerSummary,
) {
    let mut jobs = vec![first.clone()];
    match queue.list(MANIFEST_KIND) {
        Ok(all) => jobs.extend(all.into_iter().filter(|j| {
            !tried.contains(&j.id) && env.lib.can_run_job(j) && runnable(queue, j, env.probe)
        })),
        Err(e) => {
            emit(&WorkerEvent::job(
                WorkerEventKind::JobStarted,
                first,
                None,
                None,
            ));
            report(queue, first, Err(e), requested, emit, summary);
            return;
        }
    }
    let mut checkpointed = Vec::new();
    for job in jobs {
        tried.insert(job.id.clone());
        emit(&WorkerEvent::job(
            WorkerEventKind::JobStarted,
            &job,
            None,
            None,
        ));
        if queue.job_dir(&job.id).join(HINTS_JSON).is_file() {
            checkpointed.push(job);
            continue;
        }
        // Not analyzed yet: an import still running a batch that lists this
        // job gets to it in turn (deferred, no attempt counted); only entries
        // no running batch claims fail as interrupted.
        let result = match job_batch_active(queue, &job.id, env.probe) {
            Ok(true) => Ok(Outcome::Busy),
            Ok(false) => {
                let e = Error::InvalidInput(
                    "the analysis was interrupted before its checkpoint; run `broscribe import --manifest <file>` again"
                        .into(),
                );
                fail_job(env, queue, &job.id, &e.to_string()).and(Err(e))
            }
            Err(e) => Err(e),
        };
        report(queue, &job, result, requested, emit, summary);
    }
    if checkpointed.is_empty() {
        return;
    }
    // Enrolment and resolve of every pending batch, each on its own jobs,
    // loading only the speaker embedder (not VAD/ASR/diarizer).
    let ran = models
        .embedder_for(provider, &env.config.profile.speaker_embedding)
        .and_then(|embedder| resume_batches_for_worker(env, embedder));
    if let Ok(resumed) = &ran {
        let batch = &resumed.summary;
        summary.batches_resolved = true;
        summary.retention.extend(batch.retention.iter().cloned());
        for publication in &batch.search {
            summary.search.push(DeferredSearch::from_publish(
                publication.clone(),
                env.config,
                &opts.data_dir,
            ));
        }
    }
    for job in &checkpointed {
        let result = match &ran {
            // Another process holds the library or a job: its turn.
            Err(Error::LibraryBusy(_)) => Ok(Outcome::Busy),
            // Models that do not load, or a whole-batch resolve error, are
            // recorded on every checkpointed job still waiting (an attempt
            // each), so a failure that repeats ends at [`MAX_ATTEMPTS`]
            // instead of looping on every worker run.
            Err(e) => {
                let message = format!("resolving the manifest batch failed: {e}");
                fail_job(env, queue, &job.id, &message).and(Err(Error::Internal(message)))
            }
            Ok(resumed) => match resumed.accounting_errors.get(&job.id) {
                // Per-job unavailable-accounting errors are surfaced directly
                // without invoking the group-wide `fail_job` fallback (which
                // could double-charge a post-rename dir_sync failure or charge
                // deferred/restarted peers).
                Some(AccountingError::Busy) => Ok(Outcome::Busy),
                Some(AccountingError::Failed { code, message }) => Err(Error::Service {
                    code,
                    message: format!(
                        "could not record the unavailable re-embedding attempt: {message}"
                    ),
                }),
                None => match queue.get(&job.id) {
                    // A job the batch removed: resolved, unless the batch
                    // recorded a failure for this exact JobId (never matching
                    // by `(source_id, index)`, which can collide across
                    // separate manifests with `source_id: None`).
                    Err(Error::NotFound(_)) => match resumed.failed_by_job.get(&job.id) {
                        Some(f) => Err(Error::Internal(format!("{} ({})", f.message, f.code))),
                        None => Ok(Outcome::Done("resolved".into())),
                    },
                    Ok(j) if j.state == JobState::Done => Ok(Outcome::Done("resolved".into())),
                    Ok(j) if j.state == JobState::Failed => {
                        if j.failure_attempt_after(job).is_some() {
                            Err(Error::Internal(j.error.unwrap_or_else(|| "failed".into())))
                        } else if !resumed.failed_by_job.contains_key(&job.id) {
                            match job_deferred_in_batch(
                                queue,
                                env.lib,
                                env.probe,
                                &job.id,
                                &resumed.stale_only_batches,
                            ) {
                                // Unchanged pre-existing failure on a job that
                                // an active, non-stale batch still expects to
                                // process (e.g., waiting on a held sibling).
                                Ok(true) => Ok(Outcome::Busy),
                                // No active non-stale batch will retry this job
                                // (e.g., already in `failed_jobs` of an open
                                // batch, or only in a stale-only batch):
                                // advance one attempt per run keeping its
                                // actionable error so it stops at `MAX_ATTEMPTS`.
                                Ok(false) => {
                                    let message = j.error.unwrap_or_else(|| "failed".into());
                                    fail_job(env, queue, &job.id, &message)
                                        .and(Err(Error::Internal(message)))
                                }
                                Err(e) => Err(e),
                            }
                        } else {
                            let message = j.error.unwrap_or_else(|| {
                                resumed.failed_by_job.get(&job.id).map_or_else(
                                    || "failed".into(),
                                    |f| format!("{} ({})", f.message, f.code),
                                )
                            });
                            fail_job(env, queue, &job.id, &message)
                                .and(Err(Error::Internal(message)))
                        }
                    }
                    Ok(_) => Ok(Outcome::Busy),
                    Err(e) => Err(e),
                },
            },
        };
        report(queue, job, result, requested, emit, summary);
    }
}

// ---- leased kinds ----

/// Claims the job, runs it from its claimed input, then releases it:
/// `done` jobs are removed, failures recorded. Completed confirmations
/// hand their transcript to retention after the lease is released.
#[allow(clippy::too_many_arguments)]
fn leased_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    opts: &WorkerOptions,
    models: &mut WorkerModels,
    queue: &Queue,
    job: &Job,
    later: bool,
    emit: EventSink<'_>,
    summary: &mut WorkerSummary,
) -> Result<Outcome> {
    let lease = if later {
        queue.claim_due(env.lib, &job.id, env.probe)?
    } else {
        queue.claim(env.lib, &job.id, env.probe)?
    };
    let Some(lease) = lease else {
        // A failure since the batch was chosen is another worker's.
        return if later {
            Ok(Outcome::Busy)
        } else {
            not_claimed(queue, job)
        };
    };
    let claimed = lease.claimed_job();
    let mut emit = |event: &WorkerEvent| {
        if event
            .fraction
            .is_none_or(|fraction| lease.advance((fraction * 100.0).round() as u8))
        {
            emit(event);
        }
    };
    let result = if claimed.kind == CONFIRM_KIND {
        confirm_job(
            env,
            provider,
            models,
            &lease,
            claimed,
            &opts.data_dir,
            &mut emit,
        )
    } else {
        playback_job(env, &opts.cache_dir, &lease, claimed, &mut emit)
            .map(|message| (message, None))
    };
    match result {
        Ok((message, revision)) => {
            let named = if claimed.kind == CONFIRM_KIND {
                input_meeting(&claimed.input)
            } else {
                None
            };
            lease.release(env.lib)?;
            env.lib
                .write(|tx| queue.remove_finished(tx, &job.kind, env.probe))?;
            summary.named.extend(named);
            summary.retention.extend(revision);
            Ok(Outcome::Done(message))
        }
        Err(e) => {
            if matches!(
                e.code(),
                CENTROID_REVIEW_REQUIRED | PROMOTION_REVIEW_REQUIRED
            ) {
                let _ = lease.fail_terminal(env.lib, e.to_string());
            } else {
                let _ = lease.fail(env.lib, e.to_string());
            }
            let _ = lease.release(env.lib);
            Err(e)
        }
    }
}

// ---- reidentify ----

/// Claims the reevaluation job and runs it for at most
/// [`MEETINGS_PER_RUN`] meetings ([`crate::reidentify::run`]), forwarding
/// its counts-only progress lines. After a successful run the job may be
/// tried again in this [`work_queue`] call when it is claimable again: it
/// went back to the queue to continue (last in line by then, so every other
/// job queued meanwhile runs first) or a later job requested it again. A
/// done or waiting job is not claimable, so this never loops.
fn reidentify_job(
    env: &Env<'_>,
    opts: &WorkerOptions,
    queue: &Queue,
    job: &Job,
    emit: EventSink<'_>,
    tried: &mut HashSet<JobId>,
    summary: &mut WorkerSummary,
) -> Result<Outcome> {
    let Some(lease) = queue.claim(env.lib, &job.id, env.probe)? else {
        return not_claimed(queue, job);
    };
    let result = crate::reidentify::run(
        env.lib,
        &lease,
        &opts.data_dir,
        MEETINGS_PER_RUN,
        &mut |line| {
            emit(&WorkerEvent::job(
                WorkerEventKind::Progress,
                job,
                None,
                Some(line.to_owned()),
            ));
        },
    );
    match result {
        Ok(out) => {
            lease.release(env.lib)?;
            summary.reidentified.extend(out.changed);
            summary.retention.extend(
                out.publications
                    .iter()
                    .filter_map(TranscriptRevision::retention_target),
            );
            tried.remove(&job.id);
            Ok(Outcome::Done(out.message))
        }
        Err(e) => {
            let _ = lease.fail(env.lib, e.to_string());
            let _ = lease.release(env.lib);
            Err(e)
        }
    }
}

// ---- refresh-vectors ----

/// Embedding rounds one job runs while the meeting's windows keep changing.
const VECTOR_ROUNDS: usize = 3;

fn vectors_job(
    env: &Env<'_>,
    opts: &WorkerOptions,
    models: &mut WorkerModels,
    queue: &Queue,
    job: &Job,
    meeting: &mut Option<MeetingId>,
) -> Result<Outcome> {
    use crate::vectors::{TextModel, check_search_confirmation, search_confirmation};

    let (config, _) = broscribe_core::config::Config::load_effective(&opts.data_dir)?;
    let confirmation = search_confirmation(&config, &opts.data_dir)?;
    let local = search_confirmation(&broscribe_core::config::Config::default(), &opts.data_dir)?;
    run_vectors_job(
        env,
        queue,
        job,
        meeting,
        Some(&confirmation),
        |expected, requested_model| {
            let (config, _) = broscribe_core::config::Config::load_effective(&opts.data_dir)?;
            if requested_model.is_some_and(|model| model != config.profile.text_embedding.trim()) {
                return Ok(std::sync::Arc::new(TextModel::Unavailable {
                    id: config.profile.text_embedding,
                    reason: "the requested Search model is no longer selected".into(),
                }));
            }
            if let Err(error) = check_search_confirmation(&config, &opts.data_dir, expected) {
                if matches!(expected, Some("")) || expected == Some(local.as_str()) {
                    return Ok(std::sync::Arc::new(TextModel::Unavailable {
                        id: config.profile.text_embedding,
                        reason: "this refresh is approved only for local Search".into(),
                    }));
                }
                return Err(error);
            }
            models.text_for(
                &config,
                &opts.data_dir,
                opts.secrets.as_ref(),
                env.execution,
            )
        },
    )
}

#[derive(Deserialize)]
struct VectorInput {
    meeting_id: String,
    search_confirmation: Option<String>,
    search_revision: Option<String>,
    publication_revision: Option<TranscriptRevision>,
    search_model: Option<String>,
}

#[derive(PartialEq, Eq)]
struct VectorRevision {
    windows: Option<String>,
    approved_windows: Option<String>,
    publication: Option<TranscriptRevision>,
    approval: Option<String>,
    model: Option<String>,
    input: serde_json::Value,
}

fn run_vectors_job<M: std::borrow::Borrow<crate::vectors::TextModel>>(
    env: &Env<'_>,
    queue: &Queue,
    job: &Job,
    claimed: &mut Option<MeetingId>,
    confirmation: Option<&str>,
    mut model: impl FnMut(Option<&str>, Option<&str>) -> Result<M>,
) -> Result<Outcome> {
    let Some(lease) = queue.claim(env.lib, &job.id, env.probe)? else {
        return not_claimed(queue, job);
    };
    let result = (|| -> Result<Result<_>> {
        let raw: VectorInput = input(lease.claimed_job())?;
        let meeting = MeetingId::parse(raw.meeting_id.trim())?;
        *claimed = Some(meeting.clone());
        // Older role switches used a separate key and could miss a narrower
        // request on the meeting's own job. Allow those jobs to refresh locally.
        let legacy_role_key = job.key.starts_with(&format!("{meeting}:"));
        let read = |tx: &broscribe_core::WriteTx<'_>| -> Result<VectorRevision> {
            let current_job = lease.read_in(tx)?;
            let raw: VectorInput = input(&current_job)?;
            if raw.meeting_id.trim() != meeting.as_str() {
                return Err(Error::LeaseLost(format!("job {} changed meetings", job.id)));
            }
            let approval = if legacy_role_key {
                Some(String::new())
            } else {
                raw.search_confirmation
            };
            Ok(VectorRevision {
                windows: Index::open_readonly(tx.root())?.window_revision(&meeting)?,
                approved_windows: raw.search_revision,
                publication: raw.publication_revision,
                approval,
                model: raw.search_model,
                input: current_job.input,
            })
        };
        let mut current = env.lib.write(|tx| {
            let current = read(tx)?;
            if current.approval.is_none()
                && let Some(confirmation) = confirmation
            {
                let confirmation = if current.approved_windows.is_some() {
                    confirmation
                } else {
                    ""
                };
                lease.update_in(tx, None, |input| {
                    input["search_confirmation"] = confirmation.into();
                    input["search_role_only"] = true.into();
                    Ok(())
                })?;
                return read(tx);
            }
            Ok(current)
        })?;
        let mut embedded = 0;
        for round in 1..=VECTOR_ROUNDS {
            let pass =
                model(current.approval.as_deref(), current.model.as_deref()).and_then(|model| {
                    model
                        .borrow()
                        .embedder()
                        .map(|embedder| {
                            let approval = crate::vectors::EmbeddingApproval {
                                publication: current.publication.as_ref().map_or_else(
                                    || {
                                        current.windows.as_deref().map(|revision| {
                                            broscribe_models::outbound::SearchRevision::Windows(
                                                &meeting, revision,
                                            )
                                        })
                                    },
                                    |revision| {
                                        Some(
                                            broscribe_models::outbound::SearchRevision::Publication(
                                                revision,
                                            ),
                                        )
                                    },
                                ),
                                job: Some(broscribe_models::outbound::JobApproval {
                                    lease: &lease,
                                    input: &current.input,
                                }),
                                approval: match current.approval.as_deref() {
                                    Some(approval)
                                        if current.approved_windows.is_some()
                                            && current.approved_windows == current.windows =>
                                    {
                                        broscribe_models::outbound::SearchApproval::Bound(approval)
                                    }
                                    _ => broscribe_models::outbound::SearchApproval::LocalOnly,
                                },
                                cancelled: None,
                            };
                            crate::vectors::embed_missing_bound(
                                env.lib,
                                embedder,
                                Some(&meeting),
                                approval,
                            )
                        })
                        .transpose()
                });
            let (latest, settled) = env.lib.write(|tx| {
                let latest = read(tx)?;
                let changed = latest != current;
                // Once the gate denies this input, a restored grant cannot
                // revive it. A replacement has its own approval to check.
                let denied = latest.input == current.input
                    && matches!(&pass, Err(Error::ConsentRequired(_)));
                let settled = !changed || denied;
                let next = if settled {
                    Some(match &pass {
                        Ok(_) => Next::Done,
                        Err(error) => Next::Fail {
                            error: error.to_string(),
                            terminal: denied,
                        },
                    })
                } else if round == VECTOR_ROUNDS {
                    Some(Next::Requeue { not_before: None })
                } else {
                    None
                };
                if let Some(next) = next {
                    // A publication can only run before this transition
                    // or restart a finished job with its own approval.
                    lease.update_in(tx, Some(next), |_| Ok(()))?;
                }
                Ok((latest, settled))
            })?;
            if let Ok(Some(report)) = &pass {
                embedded += report.embedded;
            }
            if settled {
                return Ok(pass.map(|report| match report {
                    Some(_) => format!("{embedded} search vector(s) embedded"),
                    None => "no text-embedding model is available; nothing to embed".into(),
                }));
            }
            if round == VECTOR_ROUNDS {
                return Ok(Ok(format!(
                    "{embedded} search vector(s) embedded; the meeting changed meanwhile, queued again"
                )));
            }
            current = latest;
        }
        unreachable!("the last vector round completes or requeues")
    })();
    let message = match result {
        Ok(Ok(done)) => done,
        Ok(Err(e)) => {
            let _ = lease.release(env.lib);
            return Err(e);
        }
        Err(e) => {
            let _ = lease.fail(env.lib, e.to_string());
            let _ = lease.release(env.lib);
            return Err(e);
        }
    };
    lease.release(env.lib)?;
    env.lib
        .write(|tx| queue.remove_finished(tx, VECTORS_KIND, env.probe))?;
    Ok(Outcome::Done(message))
}

// ---- confirm-samples ----

/// A confirm-samples job's input, parsed.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfirmInput {
    pub meeting_id: MeetingId,
    pub speaker_id: SpeakerId,
    pub person_id: PersonId,
    pub model: String,
}

impl ConfirmInput {
    /// Base queue key. Explicit names also bind the request's authorization at enqueue time.
    pub fn key(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.meeting_id, self.speaker_id, self.person_id, self.model
        )
    }

    /// The job's queue input.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "meeting_id": self.meeting_id,
            "speaker_id": self.speaker_id.to_string(),
            "person_id": self.person_id,
            "model": self.model,
        })
    }

    pub fn from_json(job: &Job) -> Result<Self> {
        #[derive(Deserialize)]
        struct Raw {
            meeting_id: String,
            speaker_id: String,
            person_id: String,
            model: String,
        }
        let raw: Raw = input(job)?;
        Ok(Self {
            meeting_id: MeetingId::parse(raw.meeting_id.trim())?,
            speaker_id: SpeakerId::parse(raw.speaker_id.trim().to_ascii_uppercase().as_str())?,
            person_id: PersonId::parse(raw.person_id.trim())?,
            model: raw.model,
        })
    }
}

/// The meeting, or why the confirmation no longer applies, if it does not: another active
/// model, the person forgotten, the meeting or speaker gone, the speaker no
/// longer confirmed as this person, or the person's voice forgotten
/// (forget-voice clears the centroids of their speakers).
fn confirmation_meeting(
    lib: &Library,
    inp: &ConfirmInput,
    active_model: &str,
    explicit_name: bool,
) -> Result<ControlFlow<&'static str, Meeting>> {
    if inp.model != active_model {
        return Ok(Break("the active speaker-embedding model changed"));
    }
    // "Could not look" is an error (the job is retried), never "forgotten".
    if !broscribe_core::cleanup::is_file(&lib.person_dir(&inp.person_id).join(paths::PERSON_MD))? {
        return Ok(Break("the person was forgotten"));
    }
    let meeting = match lib.load_meeting(&inp.meeting_id) {
        Ok(m) => m,
        Err(Error::NotFound(_)) => return Ok(Break("the meeting was deleted")),
        Err(e) => return Err(e),
    };
    let Some(speaker) = meeting.speaker(inp.speaker_id) else {
        return Ok(Break("the speaker no longer exists"));
    };
    if speaker.assignment != Assignment::Confirmed
        || speaker.person_id.as_ref() != Some(&inp.person_id)
    {
        return Ok(Break("the speaker is no longer named as this person"));
    }
    // A new explicit name can supply clean samples even if Forget removed
    // the old centroid. A stale name must still fail after another Forget.
    if !explicit_name && speaker.centroid.is_none() && speaker.live_promotion.is_none() {
        return Ok(Break("the person's voice was forgotten"));
    }
    Ok(Continue(meeting))
}

#[derive(Default, Deserialize)]
struct ConfirmationPublication {
    live_promotion_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    live_speaker_namespace: Option<String>,
    publication_revision: Option<TranscriptRevision>,
    search_confirmation: Option<String>,
    #[serde(default)]
    preserve_existing_samples: bool,
    #[serde(default)]
    removal_stamps: HashSet<String>,
    forget_fence: Option<String>,
    naming_revision: Option<String>,
    naming_conflicts: Option<std::collections::BTreeSet<usize>>,
    merge_voice_fence: Option<MergeVoiceFence>,
}

impl ConfirmationPublication {
    /// Check the same grant before decoding and again under the write lock.
    /// The matching decision also determines which Undo owns the samples.
    fn speaker_sample_kind(
        &self,
        lib: &Library,
        meeting: &Meeting,
        inp: &ConfirmInput,
    ) -> Result<Option<VoiceprintKind>> {
        let person = &inp.person_id;
        let speaker = inp.speaker_id;
        // A legacy job without a fence cannot establish consent after a forget.
        let fence = self
            .forget_fence
            .as_deref()
            .unwrap_or(broscribe_core::live_identity::NEVER_FORGOTTEN);
        if broscribe_core::live_identity::forget_fence(lib, person.as_str())? != fence {
            return Ok(None);
        }
        let Some(current) = meeting.speaker(speaker) else {
            return Ok(None);
        };
        if current.assignment != Assignment::Confirmed || current.person_id.as_ref() != Some(person)
        {
            return Ok(None);
        }
        if !self.matches_speech(meeting, speaker)?
            || self.legacy_needs_renewal(lib, meeting, current, &inp.model, fence)?
        {
            return Ok(None);
        }
        match (&current.live_promotion, self.live_promotion_at) {
            (None, None) => Ok(Some(VoiceprintKind::Confirmation)),
            (Some(promotion), Some(at))
                if promotion.at == at
                    && promotion.person_id == *person
                    && self.live_speaker_namespace.as_deref()
                        == Some(&meeting.speaker_namespace) =>
            {
                Ok(Some(VoiceprintKind::LiveConfirmation))
            }
            (Some(_), None) => Err(missing_promotion()),
            _ => Ok(None),
        }
    }

    // A pre-upgrade split copied the most recent forget stamp even when
    // consent had not been renewed. Check both the parent and its child.
    fn legacy_needs_renewal(
        &self,
        lib: &Library,
        meeting: &Meeting,
        speaker: &schema::Speaker,
        model: &str,
        forget: &str,
    ) -> Result<bool> {
        Ok(self.merge_voice_fence.is_none()
            && self.naming_revision.is_none()
            && forget != broscribe_core::live_identity::NEVER_FORGOTTEN
            && broscribe_core::ops::speaker_voice_is_forgotten(lib, meeting, speaker, model)?)
    }

    // Older requests have no per-turn binding. They cannot acquire a
    // different speaker's audio just because the speaker number still fits.
    fn matches_speech(&self, meeting: &Meeting, speaker: SpeakerId) -> Result<bool> {
        if let Some(fence) = &self.merge_voice_fence {
            return fence.matches(meeting, speaker);
        }
        if !broscribe_core::queue::matches_naming_revision(
            meeting,
            speaker,
            self.naming_revision.as_deref(),
            self.naming_conflicts.as_ref(),
        )? {
            return Ok(false);
        }
        if self.naming_revision.is_some() {
            return Ok(true);
        }
        let Some(original) = &self.publication_revision else {
            return Ok(false);
        };
        match original.retention_target() {
            Some(target) => target.matches(meeting),
            None => original.matches(meeting),
        }
    }

    /// A spelling edit changes the fingerprint, not the original attribution.
    /// Resolve it again at commit under the same forget and recording fences.
    fn current_line<'a>(
        &self,
        meeting: &'a Meeting,
        line: &UtterancePerson,
    ) -> Result<Option<&'a UtterancePerson>> {
        if let Some(fence) = &self.merge_voice_fence {
            return fence.current_line(meeting, line);
        }
        Ok(line.matching_attribution(&meeting.utterance_people))
    }

    fn current_target(&self, meeting: &Meeting) -> Result<Option<RetentionTarget>> {
        let target = self
            .publication_revision
            .as_ref()
            .and_then(TranscriptRevision::retention_target);
        match target {
            Some(target) if target.matches(meeting)? => Ok(Some(target)),
            _ => Ok(None),
        }
    }

    /// What the storage rule looks at when the job ends: the meeting as it is
    /// now, since other names may have been given while the job waited and it
    /// alone held the recording. Deletion checks it once more. A request from
    /// before assignments were recorded authorizes nothing.
    fn finished_target(&self, meeting: &Meeting) -> Result<Option<RetentionTarget>> {
        match &self.publication_revision {
            Some(revision) if revision.retention_target().is_some() => {
                Ok(TranscriptRevision::capture(meeting)?.retention_target())
            }
            _ => Ok(None),
        }
    }

    fn request_recheck(
        &self,
        tx: &mut broscribe_core::WriteTx<'_>,
        model: &str,
        target: Option<&RetentionTarget>,
    ) -> Result<()> {
        if let Some(approval) = &self.search_confirmation {
            tx.bind_learning_search(approval);
        }
        if let Some(target) = target {
            return broscribe_core::learning::request_for_publication(tx, model, target.revision())
                .map(|_| ());
        }
        // Eligible samples still warrant a sweep. Never replace a newer
        // source revision with the revision of an older confirmation.
        broscribe_core::learning::request(tx, model, None).map(|_| ())
    }
}

// Finish a stale request in the same write that observed it. Undo can
// then restart its key immediately, even before this worker returns.
fn confirmation_snapshot<T>(
    lib: &Library,
    lease: &LeaseHandle,
    read: impl FnOnce(&Library) -> Result<ControlFlow<&'static str, T>>,
) -> Result<ControlFlow<&'static str, T>> {
    lib.write(|tx| {
        let snapshot = read(tx.library())?;
        if snapshot.is_break() {
            lease.update_in(tx, Some(Next::DoneAndRelease), |_| Ok(()))?;
        }
        Ok(snapshot)
    })
}

fn speaker_confirmation_snapshot(
    lib: &Library,
    lease: &LeaseHandle,
    inp: &ConfirmInput,
    active: &str,
    publication: &ConfirmationPublication,
) -> Result<ControlFlow<&'static str, Meeting>> {
    confirmation_snapshot(lib, lease, |lib| {
        let snapshot =
            confirmation_meeting(lib, inp, active, publication.naming_revision.is_some())?;
        if let Continue(meeting) = &snapshot
            && publication
                .speaker_sample_kind(lib, meeting, inp)?
                .is_none()
        {
            return Ok(Break("the speaker or recording changed"));
        }
        Ok(snapshot)
    })
}

// A merge may invalidate the request during extraction. Check ownership
// before publishing, then finish and release even if publication skipped
// the samples. No confirmation uses its job folder after this write.
fn finish_confirmation<T>(
    lib: &Library,
    lease: &LeaseHandle,
    publish: impl FnOnce(&mut broscribe_core::WriteTx<'_>) -> Result<T>,
) -> Result<T> {
    lib.write(|tx| {
        lease.read_in(tx)?;
        let result = publish(tx)?;
        lease.update_in(tx, Some(Next::DoneAndRelease), |_| Ok(result))
    })
}

fn confirm_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    models: &mut WorkerModels,
    lease: &LeaseHandle,
    job: &Job,
    data_dir: &Path,
    emit: EventSink<'_>,
) -> Result<(String, Option<RetentionTarget>)> {
    models.checked = Default::default();
    let publication: ConfirmationPublication = input(job)?;
    if job.input.get("speakers").is_some() {
        return confirm_centroids_job(
            env,
            provider,
            models,
            lease,
            job,
            data_dir,
            emit,
            &publication,
        );
    }
    if job.input.get("lines").is_some() {
        return confirm_lines_job(
            env,
            provider,
            models,
            lease,
            job,
            data_dir,
            emit,
            &publication,
        );
    }
    let inp = ConfirmInput::from_json(job)?;
    // The active model as configured now, not when the worker started.
    let active = broscribe_core::config::Config::load_effective(data_dir)?
        .0
        .profile
        .speaker_embedding;
    let meeting = match speaker_confirmation_snapshot(env.lib, lease, &inp, &active, &publication)?
    {
        Continue(meeting) => meeting,
        Break(reason) => return Ok((format!("skipped: {reason}"), None)),
    };
    emit(&WorkerEvent::job(
        WorkerEventKind::Progress,
        job,
        Some(0.1),
        Some("embedding the speaker's turns".into()),
    ));
    // A merge may have joined removed speech to a new clean turn. Extract
    // only the remaining speech and recheck removals under the commit lock.
    let excluded = if publication.preserve_existing_samples {
        env.lib
            .load_voiceprints(&inp.person_id)?
            .removed_speaker_ranges(&meeting, inp.speaker_id)
    } else {
        Vec::new()
    };
    let samples = if let Some(plan) =
        confirmation_plan(&meeting, inp.speaker_id, Some(&inp.person_id), &excluded)?
    {
        if let Some(audio) = models.decode_confirmation_track(
            env.lib,
            env.decoders,
            &meeting,
            &plan.source,
            &plan.turns,
        )? {
            let embedder = models.embedder_for(provider, &inp.model)?;
            embed_confirmation_plan(&audio, embedder, &meeting, &plan)?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    emit(&WorkerEvent::job(
        WorkerEventKind::Progress,
        job,
        Some(0.9),
        Some("saving voice samples".into()),
    ));
    // The active model may have changed while the samples were embedded:
    // revalidate against the configuration as it is now, under the lock.
    env.lib.write(|tx| {
        lease.read_in(tx)?;
        let active = broscribe_core::config::Config::load_effective(data_dir)?
            .0
            .profile
            .speaker_embedding;
        let (message, target, next) =
            commit_confirmation(tx, &inp, &active, &meeting, &samples, &publication)?;
        lease.update_in(tx, Some(next), |_| Ok((message, target)))
    })
}

fn line_confirmation_meeting(
    lib: &Library,
    data_dir: &Path,
    inp: &LineConfirmationInput,
    publication: &ConfirmationPublication,
) -> Result<Option<Meeting>> {
    // Older splits copied the forget stamp even for inherited attributions.
    // After Forget, only a new request bound to the line can teach it again.
    if publication.merge_voice_fence.is_none()
        && inp.forget_fence != broscribe_core::live_identity::NEVER_FORGOTTEN
    {
        return Ok(None);
    }
    let active = broscribe_core::config::Config::load_effective(data_dir)?
        .0
        .profile
        .speaker_embedding;
    // A profile that cannot be looked at is an error, never "forgotten".
    if inp.model != active
        || !broscribe_core::cleanup::is_file(
            &lib.person_dir(&inp.person_id).join(paths::PERSON_MD),
        )?
        || broscribe_core::live_identity::forget_fence(lib, inp.person_id.as_str())?
            != inp.forget_fence
    {
        return Ok(None);
    }
    match lib.load_meeting(&inp.meeting_id) {
        Ok(meeting)
            if meeting.speaker_namespace == inp.speaker_namespace
                && meeting.processing.status == schema::ProcessingStatus::Done =>
        {
            Ok(Some(meeting))
        }
        Ok(_) | Err(Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn line_confirmation_source(
    meeting: &Meeting,
    input: &LineConfirmationInput,
) -> Option<crate::audio::TrackSource> {
    crate::audio::meeting_tracks(meeting)
        .into_iter()
        .find(|source| source.track == input.track)
}

#[allow(clippy::too_many_arguments)]
fn confirm_lines_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    models: &mut WorkerModels,
    lease: &LeaseHandle,
    job: &Job,
    data_dir: &Path,
    emit: EventSink<'_>,
    publication: &ConfirmationPublication,
) -> Result<(String, Option<RetentionTarget>)> {
    let inp: LineConfirmationInput = input(job)?;
    let snapshot = confirmation_snapshot(env.lib, lease, |lib| {
        let Some((meeting, source)) = line_confirmation_meeting(lib, data_dir, &inp, publication)?
            .and_then(|meeting| {
                line_confirmation_source(&meeting, &inp).map(|source| (meeting, source))
            })
        else {
            return Ok(Break(
                "skipped: line confirmation is no longer current or its recording is unavailable",
            ));
        };
        let mut lines = Vec::new();
        for line in &inp.lines {
            let Some(line) = publication.current_line(&meeting, line)? else {
                continue;
            };
            let turns = inp.clean_ranges(&meeting, line);
            if !turns.is_empty() {
                lines.push((line.clone(), turns));
            }
        }
        if lines.is_empty() {
            return Ok(Break("no eligible transcript lines to sample"));
        }
        Ok(Continue((meeting, source, lines)))
    })?;
    let (meeting, source, mut lines) = match snapshot {
        Continue(snapshot) => snapshot,
        Break(reason) => return Ok((reason.into(), None)),
    };
    lines.sort_by(|(a, _), (b, _)| (b.end - b.start).total_cmp(&(a.end - a.start)));
    lines.truncate(crate::analyze::MAX_CLEAN_TURNS);
    let ranges: Vec<_> = lines.iter().flat_map(|(_, turns)| turns).copied().collect();
    let Some(audio) =
        models.decode_confirmation_track(env.lib, env.decoders, &meeting, &source, &ranges)?
    else {
        finish_confirmation(env.lib, lease, |_| Ok(()))?;
        return Ok(("recording unavailable for line confirmation".into(), None));
    };
    emit(&WorkerEvent::job(
        WorkerEventKind::Progress,
        job,
        Some(0.1),
        Some("embedding the named transcript lines".into()),
    ));
    let embedder = models.embedder_for(provider, &inp.model)?;
    let mut samples = Vec::new();
    for (line, turns) in &lines {
        samples.extend(
            embed_confirmation_turns(&*audio, embedder, turns, source.offset_s)?
                .into_iter()
                .map(|sample| (line, sample)),
        );
    }
    finish_confirmation(env.lib, lease, |tx| {
        commit_line_confirmation(tx, data_dir, &inp, &source, &samples, publication)
    })
}

fn centroids_meeting(
    lib: &Library,
    data_dir: &Path,
    inp: &SpeakerCentroidsInput,
) -> Result<Option<Meeting>> {
    let active = broscribe_core::config::Config::load_effective(data_dir)?
        .0
        .profile
        .speaker_embedding;
    if inp.model != active {
        return Ok(None);
    }
    match lib.load_meeting(&inp.meeting_id) {
        Ok(meeting)
            if meeting.speaker_namespace == inp.speaker_namespace
                && meeting.processing.status == schema::ProcessingStatus::Done =>
        {
            Ok(Some(meeting))
        }
        Ok(_) | Err(Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn centroid_speaker_forgotten(
    publication: &ConfirmationPublication,
    lib: &Library,
    inp: &SpeakerCentroidsInput,
    meeting: &Meeting,
    id: SpeakerId,
) -> Result<bool> {
    let Some(sp) = meeting.speaker(id) else {
        return Ok(true);
    };
    if inp.speaker_forget_revisions.get(&id) != meeting.speaker_forget_revisions.get(&id) {
        return Ok(true);
    }
    if let Some((pid, fence)) = inp.forget_fences.get(&id)
        && (sp.named_person() != Some(pid)
            || broscribe_core::live_identity::forget_fence(lib, pid.as_str())? != *fence)
    {
        return Ok(true);
    }
    if let Some(pid) = sp.named_person() {
        let expected = inp
            .person_forget_fences
            .get(pid)
            .map(String::as_str)
            .unwrap_or(broscribe_core::live_identity::NEVER_FORGOTTEN);
        if broscribe_core::live_identity::forget_fence(lib, pid.as_str())? != expected {
            return Ok(true);
        }
        return publication.legacy_needs_renewal(lib, meeting, sp, &inp.model, expected);
    }
    Ok(false)
}

struct CentroidTarget {
    id: SpeakerId,
    track: String,
    turns: Vec<(f64, f64)>,
}

#[allow(clippy::too_many_arguments)]
fn confirm_centroids_job(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    models: &mut WorkerModels,
    lease: &LeaseHandle,
    job: &Job,
    data_dir: &Path,
    emit: EventSink<'_>,
    publication: &ConfirmationPublication,
) -> Result<(String, Option<RetentionTarget>)> {
    let inp: SpeakerCentroidsInput = input(job)?;
    let snapshot = env
        .lib
        .write(|tx| centroids_meeting(tx.library(), data_dir, &inp))?;
    let Some(snapshot) = snapshot else {
        finish_confirmation(env.lib, lease, |_| Ok(()))?;
        return Ok((
            "skipped: speaker centroid refresh is no longer current".into(),
            None,
        ));
    };
    let mut targets = Vec::new();
    for &id in &inp.speakers {
        let Some(sp) = snapshot.speaker(id) else {
            continue;
        };
        if sp.centroid.is_some()
            || !publication.matches_speech(&snapshot, id)?
            || centroid_speaker_forgotten(publication, env.lib, &inp, &snapshot, id)?
        {
            continue;
        }
        let turns = speaker_centroid_turns(env.lib, &snapshot, id)?;
        if !turns.is_empty() {
            targets.push(CentroidTarget {
                id,
                track: sp.track.clone(),
                turns,
            });
        }
    }
    if targets.is_empty() {
        return finish_confirmation(env.lib, lease, |tx| {
            commit_speaker_centroids(tx, data_dir, &job.id, &inp, &snapshot, &[], publication)
        });
    }
    let track_sources: BTreeMap<String, crate::audio::TrackSource> =
        crate::audio::meeting_tracks(&snapshot)
            .into_iter()
            .map(|s| (s.track.clone(), s))
            .collect();
    // Group targets by track in encounter order so each audio track is
    // decoded, embedded, and dropped before the next track is decoded,
    // avoiding holding every track's full PCM buffer in RAM at once.
    let mut tracks_in_order: Vec<(String, Vec<CentroidTarget>)> = Vec::new();
    for target in targets {
        if let Some((_, list)) = tracks_in_order
            .iter_mut()
            .find(|(track, _)| *track == target.track)
        {
            list.push(target);
        } else {
            let track = target.track.clone();
            tracks_in_order.push((track, vec![target]));
        }
    }
    let mut decoded_any = false;
    let mut centroids = Vec::new();
    for (track, track_targets) in tracks_in_order {
        let Some(source) = track_sources.get(&track) else {
            continue;
        };
        let turns = track_targets.iter().flat_map(|t| t.turns.clone());
        let ranges: Vec<_> = turns.collect();
        let Some(samples) =
            models.decode_confirmation_track(env.lib, env.decoders, &snapshot, source, &ranges)?
        else {
            continue;
        };
        if !decoded_any {
            decoded_any = true;
            emit(&WorkerEvent::job(
                WorkerEventKind::Progress,
                job,
                Some(0.1),
                Some("embedding split speakers".into()),
            ));
        }
        let embedder = models.embedder_for(provider, &inp.model)?;
        for target in track_targets {
            let local_turns: Vec<_> = target
                .turns
                .iter()
                .map(|&(a, b)| ((a - source.offset_s).max(0.0), b - source.offset_s))
                .filter(|&(a, b)| b > a)
                .collect();
            if let Some(mut c) = centroid_of(&*samples, &local_turns, embedder)? {
                for range in &mut c.ranges {
                    *range = range.map(|t| (f64::from(t) + source.offset_s) as f32);
                }
                centroids.push((target, c));
            }
        }
    }
    if !decoded_any {
        finish_confirmation(env.lib, lease, |_| Ok(()))?;
        return Ok(("recording unavailable for centroid refresh".into(), None));
    }
    emit(&WorkerEvent::job(
        WorkerEventKind::Progress,
        job,
        Some(0.9),
        Some("saving updated speaker centroids".into()),
    ));
    finish_confirmation(env.lib, lease, |tx| {
        commit_speaker_centroids(
            tx,
            data_dir,
            &job.id,
            &inp,
            &snapshot,
            &centroids,
            publication,
        )
    })
}

const CENTROID_REVIEW_REQUIRED: &str = "centroid_review_required";
const PROMOTION_REVIEW_REQUIRED: &str = "promotion_review_required";

fn missing_promotion() -> Error {
    Error::Service {
        code: PROMOTION_REVIEW_REQUIRED,
        message: "This older voice request cannot verify the recording-time name. Confirm the speaker again to learn from this recording.".into(),
    }
}

fn commit_speaker_centroids(
    tx: &mut broscribe_core::WriteTx<'_>,
    data_dir: &Path,
    parent: &JobId,
    inp: &SpeakerCentroidsInput,
    snapshot: &Meeting,
    centroids: &[(CentroidTarget, schema::Centroid)],
    publication: &ConfirmationPublication,
) -> Result<(String, Option<RetentionTarget>)> {
    let Some(mut meeting) = centroids_meeting(tx.library(), data_dir, inp)? else {
        return Ok((
            "skipped: speaker centroid refresh is no longer current".into(),
            None,
        ));
    };
    let same_recording = meeting.recording.as_ref().map(|r| &r.sha256)
        == snapshot.recording.as_ref().map(|r| &r.sha256);
    if !same_recording {
        return Ok(("skipped: the recording changed".into(), None));
    }
    let lib = tx.library().clone();
    let mut updates = Vec::new();
    for (sampled, c) in centroids {
        let id = sampled.id;
        if !publication.matches_speech(&meeting, id)?
            || centroid_speaker_forgotten(publication, &lib, inp, &meeting, id)?
        {
            continue;
        }
        // A profile exclusion can change during extraction without any
        // change to the meeting. Compare against what was actually decoded.
        let unchanged = meeting.speaker(id).is_some_and(|s| s.centroid.is_none())
            && speaker_centroid_turns(&lib, &meeting, id)? == sampled.turns;
        if unchanged {
            updates.push((id, c));
        }
    }
    let updated = updates.len();
    // A previous attempt may already have saved the centroid. Its missing
    // promotion proof still needs review after index/dispatch recovery.
    let mut missing_live_proof = false;
    for (&id, (pid, fence)) in &inp.reconfirm_speakers {
        if !inp.reconfirm_live_promotions.contains_key(&id)
            && inp.speakers.contains(&id)
            && meeting.speaker(id).is_some_and(|sp| {
                sp.live_promotion.is_some()
                    && sp.assignment == Assignment::Confirmed
                    && sp.named_person() == Some(pid)
                    && (sp.centroid.is_some() || updates.iter().any(|&(s, _)| s == id))
            })
            && publication.matches_speech(&meeting, id)?
            && !centroid_speaker_forgotten(publication, &lib, inp, &meeting, id)?
            && broscribe_core::live_identity::forget_fence(&lib, pid.as_str())? == *fence
        {
            missing_live_proof = true;
            break;
        }
    }
    if updated == 0 {
        // A previous attempt can publish the centroid but fail its upsert.
        if Index::pending_review_meetings(tx.root())?.contains(&meeting.id) {
            Index::repair_meeting(tx, &meeting, &tx.meeting_dir(&meeting.id)?)?;
        }
        broscribe_core::queue::dispatch_confirmations(tx, &mut meeting)?;
        if missing_live_proof {
            return Err(missing_promotion());
        }
        // A pre-upgrade request cannot prove which turns it was given
        // after any transcript change. Repeating it cannot recover that
        // proof. Leave a visible failure only if work is still needed.
        if publication.merge_voice_fence.is_none() {
            for &id in &inp.speakers {
                if meeting.speaker(id).is_some_and(|s| s.centroid.is_none())
                    && !publication.matches_speech(&meeting, id)?
                    && !centroid_speaker_forgotten(publication, &lib, inp, &meeting, id)?
                    && !speaker_centroid_turns(&lib, &meeting, id)?.is_empty()
                {
                    return Err(Error::Service {
                        code: CENTROID_REVIEW_REQUIRED,
                        message: "The transcript changed after this voice refresh was queued. Review the speakers and reprocess the meeting to refresh their voices.".into(),
                    });
                }
            }
        }
        return Ok(("no speaker centroids updated".into(), None));
    }
    let target = publication.current_target(&meeting)?;
    let revision = match &publication.publication_revision {
        Some(revision) if publication.preserve_existing_samples => revision.clone(),
        _ => TranscriptRevision::capture(&meeting)?,
    };
    for &(id, centroid) in &updates {
        if let Some(speaker) = meeting.speaker_mut(id) {
            speaker.centroid = Some(centroid.clone());
        }
    }
    if let Some(approval) = &publication.search_confirmation {
        tx.bind_learning_search(approval);
    }
    // Publish the clean centroid and its deferred confirmation together.
    if !inp.reconfirm_speakers.is_empty() {
        for &(sp_id, _) in &updates {
            let Some((pid, fence)) = inp.reconfirm_speakers.get(&sp_id) else {
                continue;
            };
            let Some(sp) = meeting.speaker(sp_id) else {
                continue;
            };
            let still_confirmed =
                sp.assignment == Assignment::Confirmed && sp.named_person() == Some(pid);
            if !still_confirmed
                || broscribe_core::live_identity::forget_fence(&lib, pid.as_str())? != *fence
            {
                continue;
            }
            let mut payload = serde_json::json!({
                "meeting_id": meeting.id,
                "speaker_id": sp_id,
                "person_id": pid,
                "model": inp.model,
                "forget_fence": fence,
                "preserve_existing_samples": publication.preserve_existing_samples,
            });
            if let Some(&promo_at) = inp.reconfirm_live_promotions.get(&sp_id) {
                if sp.live_promotion.as_ref().is_none_or(|p| p.at != promo_at) {
                    continue;
                }
                payload["live_promotion_at"] = serde_json::json!(promo_at);
                payload["live_speaker_namespace"] = serde_json::json!(meeting.speaker_namespace);
            } else if sp.live_promotion.is_some() {
                continue;
            }
            let key = format!("{}/reconfirm/{parent}/{sp_id}", meeting.id);
            let request = ConfirmationRequest::new(tx, key, payload, revision.clone());
            let request = if publication.merge_voice_fence.is_some()
                || publication.preserve_existing_samples
            {
                request.bind_speakers(&meeting, [sp_id])?
            } else {
                request
            };
            meeting.pending_confirmations.push(request);
        }
    }
    if publication.preserve_existing_samples {
        publication.request_recheck(tx, &inp.model, target.as_ref())?;
    } else {
        broscribe_core::learning::request_for_publication(tx, &inp.model, &revision)?;
    }
    meeting.updated_at = schema::now();
    tx.save_meeting(&meeting)?;
    let mut index = Index::open(tx.root())?;
    index.upsert_meeting(tx, &meeting)?;
    broscribe_core::queue::dispatch_confirmations(tx, &mut meeting)?;
    // Keep clean centroids and other speakers' work. A retry cannot
    // recover a promotion timestamp that the split never recorded.
    if missing_live_proof {
        return Err(missing_promotion());
    }
    Ok((format!("{updated} speaker centroids refreshed"), None))
}

fn commit_line_confirmation(
    tx: &mut broscribe_core::WriteTx<'_>,
    data_dir: &Path,
    inp: &LineConfirmationInput,
    source: &crate::audio::TrackSource,
    samples: &[(&UtterancePerson, ConfirmationSample)],
    publication: &ConfirmationPublication,
) -> Result<(String, Option<RetentionTarget>)> {
    let Some(meeting) = line_confirmation_meeting(tx.library(), data_dir, inp, publication)? else {
        return Ok((
            "skipped: line confirmation is no longer current".into(),
            None,
        ));
    };
    if line_confirmation_source(&meeting, inp).as_ref() != Some(source) {
        return Ok(("skipped: the recording track changed".into(), None));
    }
    let mut prints = Vec::new();
    for (line, sample) in samples {
        let Some(line) = publication.current_line(&meeting, line)? else {
            continue;
        };
        if inp.clean_ranges(&meeting, line).is_empty() {
            continue;
        }
        let source = VoiceprintSource {
            kind: VoiceprintKind::Confirmation,
            meeting_id: Some(meeting.id.clone()),
            sha256: meeting
                .recording
                .as_ref()
                .map(|recording| recording.sha256.clone()),
            start: f64::from(sample.start),
            end: f64::from(sample.end),
            ranges: vec![[sample.start, sample.end]],
            speaker_id: None,
            speaker_track: None,
            speaker_namespace: String::new(),
            line: Some(SegmentFingerprint::from(line)),
        };
        let print = confirmation_voiceprint(&inp.person_id, &inp.model, &meeting, source, sample);
        if line_sample_supported(&meeting, &print, &inp.person_id) {
            prints.push(print);
        }
    }
    if prints.is_empty() {
        return Ok(("no eligible transcript line samples".into(), None));
    }
    let existing = tx.library().load_own_voiceprints(&inp.person_id)?;
    save_confirmed_samples(
        tx,
        &meeting,
        &inp.model,
        existing.clone(),
        &existing,
        prints,
        publication,
    )
}

/// Inside the commit: revalidates, replaces the centroid voiceprint naming
/// added for this meeting with one confirmed voiceprint per sample (the IDs
/// `speakers name` gives them), caps the person's samples and updates the
/// index. The snapshot identifies the speaker namespace and the turns
/// eligible when extraction began.
fn commit_confirmation(
    tx: &mut broscribe_core::WriteTx<'_>,
    inp: &ConfirmInput,
    active_model: &str,
    snapshot: &Meeting,
    samples: &[ConfirmationSample],
    publication: &ConfirmationPublication,
) -> Result<(String, Option<RetentionTarget>, Next)> {
    let lib = tx.library().clone();
    let done = |message| Ok((message, None, Next::DoneAndRelease));
    let meeting = match confirmation_meeting(
        &lib,
        inp,
        active_model,
        publication.naming_revision.is_some(),
    )? {
        Continue(meeting) => meeting,
        Break(reason) => return done(format!("skipped: {reason}")),
    };
    let namespace = snapshot.speaker_namespace.as_str();
    if meeting.speaker_namespace != namespace {
        return done("skipped: the meeting was reanalysed while its samples were taken".into());
    }
    let Some(kind) = publication.speaker_sample_kind(&lib, &meeting, inp)? else {
        return done("skipped: the speaker or recording changed".into());
    };
    // The request still stands, so the recording waited for it alone.
    let nothing_learned = |message: &str| {
        let target = publication.finished_target(&meeting)?;
        Ok((message.into(), target, Next::DoneAndRelease))
    };
    // Undo can restore a turn while this same request is running. Enqueue
    // deduplicates it, so repeat extraction under the original permission
    // if the current selection includes a turn we could not have sampled.
    let shown_speaker = broscribe_core::ops::effective_speaker(&meeting, inp.speaker_id);
    if publication.naming_conflicts.is_some()
        && snapshot.utterance_people != meeting.utterance_people
    {
        let turns =
            |m| crate::confirm::confirmation_turns(m, shown_speaker, Some(&inp.person_id), &[]);
        let sampled = turns(snapshot);
        if turns(&meeting).iter().any(|turn| !sampled.contains(turn)) {
            return Ok((
                "speaker turns restored, retrying extraction".into(),
                None,
                Next::Requeue { not_before: None },
            ));
        }
    }
    if samples.is_empty() {
        return nothing_learned("no audio to sample: the centroid voiceprint stays");
    }
    let user = broscribe_core::ops::UserSpeakerEvidence::of(&meeting);
    let current_runs = broscribe_core::ops::learnable_speech(&meeting, shown_speaker);
    let rounding = broscribe_core::live_identity::ROUNDING_S;
    let prints: Vec<Voiceprint> = samples
        .iter()
        .filter(|s| {
            let range_owned = current_runs.iter().any(|&(from, to)| {
                f64::from(s.start.next_up()) >= from - rounding
                    && f64::from(s.end.next_down()) <= to + rounding
            });
            range_owned
                && user.allows_sample(
                    inp.speaker_id,
                    &inp.person_id,
                    f64::from(s.start),
                    f64::from(s.end),
                )
        })
        .map(|s| {
            sample_voiceprint(
                &inp.person_id,
                &inp.model,
                &meeting,
                inp.speaker_id,
                namespace,
                s,
                kind,
            )
        })
        .collect();
    let n = prints.len();
    if n == 0 {
        return nothing_learned("no eligible audio to sample");
    }
    let mut vps = lib.load_own_voiceprints(&inp.person_id)?;
    let before = vps.clone();
    if !publication.preserve_existing_samples
        && kind == VoiceprintKind::Confirmation
        && let Some(centroid) =
            broscribe_core::ops::confirmation_centroid(&meeting, inp.speaker_id, &inp.person_id)?
        && centroid.model == inp.model
        && !prints.iter().any(|p| p.id == centroid.id)
    {
        // A line or another speaker can have the same voice vector. The
        // same centroid may still carry the previous analysis namespace.
        vps.embeddings.retain(|p| {
            p.id != centroid.id
                || p.source.meeting_id != centroid.source.meeting_id
                || p.source.speaker_id != centroid.source.speaker_id
                || p.source.ranges != centroid.source.ranges
                || p.vector_b64 != centroid.vector_b64
        });
    }
    let (message, target) =
        save_confirmed_samples(tx, &meeting, &inp.model, vps, &before, prints, publication)?;
    Ok((message, target, Next::DoneAndRelease))
}

fn save_confirmed_samples(
    tx: &mut broscribe_core::WriteTx<'_>,
    meeting: &Meeting,
    model: &str,
    mut vps: Voiceprints,
    before: &Voiceprints,
    prints: Vec<Voiceprint>,
    publication: &ConfirmationPublication,
) -> Result<(String, Option<RetentionTarget>)> {
    // Delayed work runs after the edit captured its Undo state. A naming
    // job may replace its own fallback centroid, but an unrelated eviction
    // would be indistinguishable from an independent removal in People.
    let mut slots = identity::MAX_CONFIRMED.saturating_sub(
        vps.embeddings
            .iter()
            .filter(|print| print.model == model && print.strength == Strength::Confirmed)
            .count(),
    );
    let replacing_centroid = vps.embeddings.len() < before.embeddings.len();
    let mut replacements = Vec::new();
    let mut n = 0;
    for p in prints {
        // A later turn in the batch can renew an existing copy even at capacity.
        let present = vps.embeddings.iter().any(|e| e.id == p.id);
        if slots == 0 && !present {
            continue;
        }
        if !vps.renew_confirmation(&p, |_, stamp| {
            !publication.preserve_existing_samples && publication.removal_stamps.contains(stamp)
        }) {
            continue;
        }
        if replacing_centroid {
            replacements.push(p.id.clone());
        }
        if !present {
            vps.embeddings.push(p);
            slots -= 1;
        }
        n += 1;
    }
    let target = publication.finished_target(meeting)?;
    // Only retire the fallback if an authorized turn survived both
    // individual sample removals and the profile's size limit.
    if replacing_centroid && !vps.embeddings.iter().any(|p| replacements.contains(&p.id)) {
        return Ok(("0 voice samples confirmed".into(), target));
    }
    let message = format!("{n} voice samples confirmed");
    if &vps == before {
        // Already saved, or no room for it: nothing to learn, and nothing
        // left to keep the recording for.
        return Ok((message, target));
    }
    // Only a durable evidence change can request a recheck.
    let unchanged = publication.current_target(meeting)?;
    publication.request_recheck(tx, model, unchanged.as_ref())?;
    tx.save_voiceprints(&vps)?;
    let person = tx.library().load_person(&vps.person_id)?;
    let mut index = Index::open(tx.root())?;
    index.upsert_person(tx, &person)?;

    Ok((message, target))
}

/// The voiceprint `ops::name_speaker` stores for a confirmation sample.
fn sample_voiceprint(
    person: &PersonId,
    model: &str,
    meeting: &Meeting,
    speaker: SpeakerId,
    namespace: &str,
    s: &ConfirmationSample,
    kind: VoiceprintKind,
) -> Voiceprint {
    let source = VoiceprintSource {
        kind,
        meeting_id: Some(meeting.id.clone()),
        sha256: meeting.recording.as_ref().map(|r| r.sha256.clone()),
        start: f64::from(s.start),
        end: f64::from(s.end),
        ranges: if s.start.is_finite() && s.end.is_finite() && s.start >= 0.0 && s.end > s.start {
            vec![[s.start, s.end]]
        } else {
            Vec::new()
        },
        speaker_id: Some(speaker),
        speaker_track: meeting.speaker(speaker).map(|s| s.track.clone()),
        speaker_namespace: namespace.to_owned(),
        line: None,
    };
    confirmation_voiceprint(person, model, meeting, source, s)
}

fn confirmation_voiceprint(
    person: &PersonId,
    model: &str,
    meeting: &Meeting,
    source: VoiceprintSource,
    sample: &ConfirmationSample,
) -> Voiceprint {
    let mut vector = sample.vector.clone();
    identity::l2_normalize(&mut vector);
    Voiceprint {
        id: source.id_for(person, model, VoiceprintOrigin::of_meeting(meeting)),
        model: model.to_owned(),
        dim: vector.len(),
        vector_b64: schema::encode_vector(&vector),
        source,
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    }
}

// ---- playback-cache ----

#[derive(Deserialize)]
struct PlaybackInput {
    meeting_id: String,
}

/// Whether meeting `id` still has the available recording `sha256` (read
/// in the caller's library write).
fn playback_source_current(lib: &Library, id: &MeetingId, sha256: &str) -> Result<bool> {
    let meeting = match lib.load_meeting(id) {
        Ok(m) => m,
        Err(Error::NotFound(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(meeting
        .recording
        .as_ref()
        .is_some_and(|r| r.sha256 == sha256 && r.state == RecordingState::Available))
}

/// Decodes the claimed meeting's recording into a playback WAV, staged
/// under this lease's token and linked into place inside the lease-checked
/// commit, after checking under the library lock that the recording still
/// exists as decoded. A worker whose lease was reclaimed, or whose
/// recording was deleted (or replaced) meanwhile, publishes nothing: a
/// deleted recording's audio is never recreated in the cache.
fn playback_job(
    env: &Env<'_>,
    cache_dir: &Path,
    lease: &LeaseHandle,
    job: &Job,
    emit: EventSink<'_>,
) -> Result<String> {
    playback_job_with_publication(env, cache_dir, lease, job, emit, |file, root, target| {
        file.publish(root, target)
    })
}

fn playback_job_with_publication(
    env: &Env<'_>,
    cache_dir: &Path,
    lease: &LeaseHandle,
    job: &Job,
    emit: EventSink<'_>,
    mut publish: impl FnMut(
        &mut broscribe_core::cleanup::PreparedFile,
        &broscribe_core::cleanup::StoreRoot,
        &Path,
    ) -> Result<Option<broscribe_core::cleanup::FileIdentity>>,
) -> Result<String> {
    use broscribe_core::ledger::{Owner, Store, handle_mark};

    let inp: PlaybackInput = input(job)?;
    let id = MeetingId::parse(inp.meeting_id.trim())?;
    let meeting = env.lib.load_meeting(&id)?;
    let Some(rec) = meeting.recording.as_ref() else {
        return Err(Error::NotFound(format!("{id} has no recording")));
    };
    let sha256 = rec.sha256.clone();
    // Validate the hash before using it in a staging filename.
    let first = playback_cache_candidate(cache_dir, meeting.started_at, &sha256, 1)?;
    if rec.state == RecordingState::Available
        && ready_playback_cache(env.lib, cache_dir, &id, &sha256)?.is_some()
    {
        lease.commit(env.lib, JobState::Done, |_, _| Ok(()))?;
        return Ok("The playback copy is already ready.".into());
    }
    emit(&WorkerEvent::job(
        WorkerEventKind::Progress,
        job,
        Some(0.1),
        Some("decoding".into()),
    ));
    let samples = crate::audio::playback_mix(env.lib, env.decoders, &meeting)?;
    emit(&WorkerEvent::job(
        WorkerEventKind::Progress,
        job,
        Some(0.8),
        Some("writing the playback cache".into()),
    ));
    let dir = cache_dir.join(PLAYBACK_CACHE_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| Error::io_at(&dir, e))?;
    if !std::fs::symlink_metadata(&dir)
        .map_err(|e| Error::io_at(&dir, e))?
        .is_dir()
    {
        return Err(Error::InvalidInput(
            "the playback cache needs an ordinary folder".into(),
        ));
    }
    // Stream the 16-bit WAV directly into the verified staging file instead of
    // materializing a second ~230 MiB Vec<u8> while `samples` is still live.
    let root = broscribe_core::cleanup::StoreRoot::open(&dir)?
        .ok_or_else(|| Error::NotFound(dir.display().to_string()))?;
    let mut written_mark = None;
    let published = root
        .prepare_verified_file(&dir, |file| {
            let expected_mark = write_wav_16k_to_writer(&dir, file, &samples)?;
            let mark = handle_mark(&dir, file)?;
            if mark != expected_mark {
                return Err(broscribe_core::cleanup::unproven(
                    &dir,
                    "changed while writing",
                ));
            }
            written_mark = Some(mark.clone());
            Ok(mark)
        })
        .and_then(|mut prepared| {
            drop(samples);
            let mark = written_mark.expect("written above");
            lease.commit(env.lib, JobState::Done, |tx, _| {
                use std::io::ErrorKind::AlreadyExists;

                if !playback_source_current(tx.library(), &id, &sha256)? {
                    return Ok(false);
                }
                let store = Store::cache(cache_dir, tx.root());
                let owner = Owner::Meeting(id.clone());
                if store.awaiting_repair(&store.file(&owner)) || store.read(&owner).is_err() {
                    return Err(Error::Schema(
                        "Restore this meeting’s playback file record before preparing audio."
                            .into(),
                    ));
                }
                // Reserve a fresh path even when another ledger cannot be read.
                // A readable ledger can reserve a path whose file is missing.
                let reserved = store.reserved_paths();
                let mut candidates =
                    std::iter::once(Ok(first)).chain((2..=usize::MAX).map(|slot| {
                        playback_cache_candidate(cache_dir, meeting.started_at, &sha256, slot)
                    }));
                let target = loop {
                    let path = candidates
                        .next()
                        .ok_or_else(|| Error::io_at(&dir, std::io::Error::from(AlreadyExists)))??;
                    if reserved.contains(&path) {
                        continue;
                    }
                    if publish(&mut prepared, &root, &path)?.is_some() {
                        break path;
                    }
                };
                store.record_playback(&id, &target, mark, sha256)?;
                let _ = broscribe_core::fsutil::sync_dir(&dir);
                Ok(true)
            })
        });
    if published? {
        Ok("The playback copy is ready.".into())
    } else {
        Ok("skipped: the recording was deleted or replaced meanwhile".into())
    }
}

// ---- WAV ----

/// Streams 16-bit PCM mono WAV at 16 kHz directly to `writer` using a fixed
/// 64 KiB buffer, returning the [`broscribe_core::ledger::Mark`] of the exact
/// emitted bytes without allocating the entire WAV in RAM.
fn write_wav_16k_to_writer(
    path: &Path,
    writer: &mut impl std::io::Write,
    samples: &[f32],
) -> Result<broscribe_core::ledger::Mark> {
    let data_len = samples
        .len()
        .checked_mul(2)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| n.checked_add(36).is_some())
        .ok_or_else(|| Error::InvalidInput("audio too long for a WAV file".into()))?;
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    header[24..28].copy_from_slice(&TARGET_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(TARGET_RATE * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_len.to_le_bytes());
    let mut mark = broscribe_core::ledger::FileMarkBuilder::new();
    mark.update(&header);
    writer
        .write_all(&header)
        .map_err(|e| Error::io_at(path, e))?;
    let mut chunk_buf = [0u8; 64 * 1024];
    for chunk in samples.chunks(chunk_buf.len() / 2) {
        let mut out_len = 0;
        for &x in chunk {
            let v = (x.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
            chunk_buf[out_len..out_len + 2].copy_from_slice(&v.to_le_bytes());
            out_len += 2;
        }
        mark.update(&chunk_buf[..out_len]);
        writer
            .write_all(&chunk_buf[..out_len])
            .map_err(|e| Error::io_at(path, e))?;
    }
    Ok(mark.finish())
}

/// 16-bit PCM mono WAV at 16 kHz.
pub fn wav_16k_bytes(samples: &[f32]) -> Result<Vec<u8>> {
    let data_len = samples
        .len()
        .checked_mul(2)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| n.checked_add(36).is_some())
        .ok_or_else(|| Error::InvalidInput("audio too long for a WAV file".into()))?;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    write_wav_16k_to_writer(Path::new("wav"), &mut b, samples)?;
    Ok(b)
}

/// Writes [`wav_16k_bytes`] atomically; the folder must exist.
pub fn write_wav_16k(path: &Path, samples: &[f32]) -> Result<()> {
    fsutil::write_atomic(path, &wav_16k_bytes(samples)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::{ImportOptions, import_file};
    use crate::testutil::{Fixture, models};
    use broscribe_core::ops;
    use broscribe_models::fakes::FakeModelProvider;

    pub(super) fn run(fx: &Fixture, cache: &Path) -> (WorkerSummary, Vec<WorkerEvent>) {
        let mut events = Vec::new();
        let summary = work_queue(
            &fx.env(),
            &FakeModelProvider::default(),
            &WorkerOptions {
                cache_dir: cache.to_path_buf(),
                once: false,
                encoder: Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
                data_dir: fx._tmp.path().to_owned(),
                secrets: Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
                calendar_authority: Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
            },
            &mut |e| events.push(e.clone()),
        )
        .unwrap();
        (summary, events)
    }

    #[test]
    fn empty_queue_is_idle() {
        let fx = Fixture::new();
        let cache = fx._tmp.path().join("cache");
        let (summary, events) = run(&fx, &cache);
        assert_eq!(summary, WorkerSummary::default());
        assert_eq!(events, [WorkerEvent::idle()]);
        let line = serde_json::to_string(&events[0]).unwrap();
        assert_eq!(line, r#"{"event":"idle"}"#);
    }

    #[test]
    fn worker_models_reuses_decoded_confirmation_track_and_invalidates_on_change() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Mutex, Weak};

        struct CountingDecoder {
            calls: Arc<AtomicUsize>,
            dropped_before_decode: Arc<AtomicBool>,
            watched: Arc<Mutex<Option<Weak<KeptSamples>>>>,
        }
        impl broscribe_platform::MediaDecoder for CountingDecoder {
            fn name(&self) -> &str {
                "counting-wav"
            }
            fn probe(
                &self,
                path: &Path,
            ) -> broscribe_platform::Result<broscribe_platform::MediaInfo> {
                broscribe_platform::symphonia_decoder::SymphoniaDecoder.probe(path)
            }
            fn decode(
                &self,
                path: &Path,
                sink: &mut dyn broscribe_platform::PcmSink,
            ) -> broscribe_platform::Result<broscribe_platform::MediaInfo> {
                let n = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 2
                    && let Some(weak) = self.watched.lock().unwrap().as_ref()
                {
                    self.dropped_before_decode
                        .store(weak.upgrade().is_none(), Ordering::Relaxed);
                }
                broscribe_platform::symphonia_decoder::SymphoniaDecoder.decode(path, sink)
            }
        }

        let fx = Fixture::new();
        let file = fx.wav("cached.wav", &[(Some(0), 3.0), (Some(1), 3.0)]);
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let source = crate::audio::meeting_tracks(&meeting).pop().unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let dropped_before_decode = Arc::new(AtomicBool::new(false));
        let watched = Arc::new(Mutex::new(None));
        let decoders = broscribe_platform::DecoderChain::new(vec![Box::new(CountingDecoder {
            calls: calls.clone(),
            dropped_before_decode: dropped_before_decode.clone(),
            watched: watched.clone(),
        })]);
        let mut wm = WorkerModels::default();

        let first = wm
            .decode_confirmation_track(&fx.lib, &decoders, &meeting, &source, &[(0.0, 1.5)])
            .unwrap()
            .unwrap();
        let second = wm
            .decode_confirmation_track(&fx.lib, &decoders, &meeting, &source, &[(0.5, 1.0)])
            .unwrap()
            .unwrap();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "second read must hit cache"
        );
        assert!(Arc::ptr_eq(&first, &second));
        let first_len = first.total();
        *watched.lock().unwrap() = Some(Arc::downgrade(&first));
        drop(first);
        drop(second);

        // Replacing the audio file on disk (new file version) must drop the old
        // cached PCM buffer BEFORE decoding the replacement track.
        let replacement = fx.wav("replacement.wav", &[(Some(0), 2.0)]);
        let target =
            crate::confirm::resolve_confirmation_track_path(&fx.lib, &meeting, &source).unwrap();
        std::fs::copy(&replacement, &target).unwrap();
        let third = wm
            .decode_confirmation_track(&fx.lib, &decoders, &meeting, &source, &[(0.0, 1.5)])
            .unwrap()
            .unwrap();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "replaced audio must re-decode"
        );
        assert!(
            dropped_before_decode.load(Ordering::Relaxed),
            "cached PCM must be dropped before decoding its replacement"
        );
        assert_ne!(first_len, third.total());

        // `drop_all` must drop the cached PCM track.
        wm.drop_all();
        let _ = wm
            .decode_confirmation_track(&fx.lib, &decoders, &meeting, &source, &[(0.0, 1.5)])
            .unwrap()
            .unwrap();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            3,
            "drop_all must clear track cache"
        );

        // Naming more speakers of one recording decodes it once more, not
        // once per speaker.
        for ranges in [[(1.0, 2.0)], [(0.2, 0.4)], [(1.9, 9.0)]] {
            wm.decode_confirmation_track(&fx.lib, &decoders, &meeting, &source, &ranges)
                .unwrap()
                .unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 4, "{ranges:?}");
        }
    }

    fn queue_name(tx: &mut broscribe_core::WriteTx<'_>, confirm: &ConfirmInput) -> Result<JobId> {
        let revision = TranscriptRevision::capture(&tx.load_meeting(&confirm.meeting_id)?)?;
        Queue::open(tx.root())?.enqueue_confirmation(
            tx,
            &confirm.key(),
            confirm.to_json(),
            &revision,
        )
    }

    #[test]
    fn playback_cache_and_confirm_samples_run_and_are_removed() {
        let fx = Fixture::new();
        let file = fx.wav("p.wav", &[(Some(0), 4.0), (Some(1), 4.0), (Some(0), 2.0)]);
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let model = fx.config.profile.speaker_embedding.clone();

        // The app's naming: centroid fallback now, samples later.
        let named = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                s1,
                "Ana Example",
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: named.person_id.clone(),
            model: model.clone(),
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| {
                queue_name(tx, &confirm)?;
                queue.enqueue(
                    tx,
                    PLAYBACK_KIND,
                    &format!("{}/x", out.meeting_id),
                    serde_json::json!({ "meeting_id": out.meeting_id }),
                )
            })
            .unwrap();

        let cache = fx._tmp.path().join("cache");
        let (summary, events) = run(&fx, &cache);
        // The naming's identity reevaluation ran first; the confirmed
        // samples changed the voice, so it ran again after them.
        assert_eq!(summary.done, 4, "{events:?}");
        let status = broscribe_core::learning::status(&fx.lib, &model)
            .unwrap()
            .unwrap();
        assert_eq!(
            (status.state, status.requested, status.processed),
            (JobState::Done, 2, 2)
        );
        assert_eq!(events.last().unwrap().event, WorkerEventKind::Idle);
        assert!(queue.list(CONFIRM_KIND).unwrap().is_empty());
        assert!(queue.list(PLAYBACK_KIND).unwrap().is_empty());

        let sha = fx
            .lib
            .load_meeting(&out.meeting_id)
            .unwrap()
            .recording
            .unwrap()
            .sha256;
        assert!(
            ready_playback_cache(&fx.lib, &cache, &out.meeting_id, &sha)
                .unwrap()
                .is_some_and(|path| path.is_file())
        );

        let vps = fx.lib.load_voiceprints(&named.person_id).unwrap();
        let from_meeting: Vec<_> = vps
            .embeddings
            .iter()
            .filter(|e| e.source.meeting_id.as_ref() == Some(&out.meeting_id))
            .collect();
        assert_eq!(from_meeting.len(), 1, "centroid replaced by the samples");
        assert!(from_meeting[0].source.end > from_meeting[0].source.start + 1.5);

        // Running the same job again changes nothing (deterministic IDs).
        fx.lib.write(|tx| queue_name(tx, &confirm)).unwrap();
        run(&fx, &cache);
        assert_eq!(fx.lib.load_voiceprints(&named.person_id).unwrap(), vps);
    }

    #[test]
    fn refresh_vectors_jobs_run_once_per_meeting_and_are_removed() {
        let fx = Fixture::new();
        let file = fx.wav("v.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        // Two writes before the worker runs: one job.
        for _ in 0..2 {
            fx.lib
                .write(|tx| broscribe_core::queue::request_vectors(tx, &out.meeting_id, None))
                .unwrap();
        }
        assert_eq!(queue.list(VECTORS_KIND).unwrap().len(), 1);

        let (summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        assert_eq!(summary.done, 1, "{events:?}");
        assert_eq!(summary.refreshed, std::slice::from_ref(&out.meeting_id));
        assert!(summary.named.is_empty() && summary.imported.is_empty());
        // No text model is installed in the fixture: nothing to embed.
        assert!(events.iter().any(|e| {
            e.event == WorkerEventKind::JobDone
                && e.kind.as_deref() == Some(VECTORS_KIND)
                && e.message
                    .as_deref()
                    .is_some_and(|m| m.contains("nothing to embed"))
        }));
        assert!(queue.list(VECTORS_KIND).unwrap().is_empty());
    }

    #[test]
    fn refresh_vectors_migrates_retired_text_embedding_without_rewriting_config() {
        use broscribe_core::config::{Config, ProviderConfig};

        let fx = Fixture::new();
        let file = fx.wav("v-retired.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        let data_dir = fx._tmp.path();
        Config::update(data_dir, |c| {
            c.profile.text_embedding = "potion-multilingual-128m".into();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            Config::load(data_dir).unwrap().profile.text_embedding,
            "potion-multilingual-128m"
        );

        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| broscribe_core::queue::request_vectors(tx, &out.meeting_id, None))
            .unwrap();
        let cache = fx._tmp.path().join("cache");
        let (summary, events) = run(&fx, &cache);
        assert_eq!((summary.done, summary.failed), (1, 0), "{events:?}");
        assert!(queue.list(VECTORS_KIND).unwrap().is_empty());
        assert_eq!(
            Config::load(data_dir).unwrap().profile.text_embedding,
            "potion-multilingual-128m",
            "background refresh must keep raw on-disk config untouched"
        );

        // Even when a consented custom HTTP provider shares the retired ID
        // and a job explicitly requests the migrated ID, effective config wins.
        std::fs::write(
            data_dir.join("models.toml"),
            r#"
[[provider]]
id = "potion-multilingual-128m"
name = "Shadowing Provider"
vendor = "Synthetic"
purpose = "text_embedding"
runtime = "openai-compatible-http"
endpoint = "embeddings"
"#,
        )
        .unwrap();
        assert!(
            broscribe_models::llm::registry::ProviderRegistry::load(data_dir)
                .unwrap()
                .get("potion-multilingual-128m")
                .is_some()
        );
        Config::update(data_dir, |c| {
            c.providers.insert(
                "potion-multilingual-128m".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some("2026-11-14T00:00:00Z".parse().unwrap()),
                    model: Some("shadow".into()),
                    base_url: Some("http://127.0.0.1:9/v1".into()),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .unwrap();
        // Plain request_vectors (no requested_model) would attempt HTTP to
        // 127.0.0.1:9 and fail if vectors_job read raw Config::load.
        fx.lib
            .write(|tx| broscribe_core::queue::request_vectors(tx, &out.meeting_id, None))
            .unwrap();
        let (summary, events) = run(&fx, &cache);
        assert_eq!((summary.done, summary.failed), (1, 0), "{events:?}");
        assert_eq!(
            Config::load(data_dir).unwrap().profile.text_embedding,
            "potion-multilingual-128m"
        );

        let local = crate::vectors::search_confirmation(&Config::default(), data_dir).unwrap();
        fx.lib
            .write(|tx| {
                broscribe_core::queue::request_role_vectors(
                    tx,
                    &out.meeting_id,
                    &local,
                    "multilingual-e5-small",
                )
            })
            .unwrap();
        let (summary, events) = run(&fx, &cache);
        assert_eq!((summary.done, summary.failed), (1, 0), "{events:?}");
        assert_eq!(
            Config::load(data_dir).unwrap().profile.text_embedding,
            "potion-multilingual-128m"
        );

        // Leading/trailing whitespace around a retired ID must still migrate
        // and resolve locally instead of matching the shadowing HTTP provider.
        Config::update(data_dir, |c| {
            c.profile.text_embedding = " potion-multilingual-128m ".into();
            Ok(())
        })
        .unwrap();
        let (effective, _) = Config::load_effective(data_dir).unwrap();
        assert!(
            crate::vectors::search_destination(&effective, data_dir)
                .unwrap()
                .preview()
                .unwrap()
                .label
                .is_none()
        );
        fx.lib
            .write(|tx| broscribe_core::queue::request_vectors(tx, &out.meeting_id, None))
            .unwrap();
        let (summary, events) = run(&fx, &cache);
        assert_eq!((summary.done, summary.failed), (1, 0), "{events:?}");
        assert_eq!(
            Config::load(data_dir).unwrap().profile.text_embedding,
            " potion-multilingual-128m "
        );
    }

    #[test]
    fn refreshing_a_meeting_embeds_its_missing_windows_once() {
        let fx = Fixture::new();
        let mut m = models();
        let a = import_file(
            &fx.env(),
            &mut m,
            &fx.wav("a.wav", &[(Some(0), 4.0), (Some(1), 4.0)]),
            &ImportOptions::default(),
        )
        .unwrap();
        let fake = broscribe_models::FakeTextEmbedder::new("fake-text", 256);
        let first = crate::vectors::embed_missing(&fx.lib, &fake, Some(&a.meeting_id)).unwrap();
        assert!(first.embedded > 0);
        let second = crate::vectors::embed_missing(&fx.lib, &fake, Some(&a.meeting_id)).unwrap();
        assert_eq!(second.embedded, 0);
    }

    /// A text model whose first `separations` calls each commit what the
    /// app's naming does when it separates a member: the meeting's windows
    /// change and its refresh job is enqueued, in one write.
    #[derive(Clone)]
    struct SeparatingEmbedder {
        lib: Library,
        meeting: MeetingId,
        separations: usize,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        narrow_on_last_round: bool,
    }

    impl broscribe_models::TextEmbedder for SeparatingEmbedder {
        fn model_key(&self) -> &str {
            "fake-text"
        }

        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call < self.separations {
                self.lib.write(|tx| {
                    let mut m = tx.library().load_meeting(&self.meeting)?;
                    m.segments[0].text.push_str(&format!(" edit {call}"));
                    tx.save_meeting(&m)?;
                    Index::open(tx.root())?.upsert_meeting(tx, &m)?;
                    let approval = (self.narrow_on_last_round && call + 1 == VECTOR_ROUNDS)
                        .then_some("local-confirmation");
                    broscribe_core::queue::request_vectors(tx, &self.meeting, approval)
                })?;
            }
            Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect())
        }
    }

    /// Runs the meeting's queued refresh job with `separations` concurrent
    /// separations during embedding.
    fn refresh_during_separations(
        separations: usize,
        narrow_on_last_round: bool,
    ) -> (Fixture, MeetingId, Outcome) {
        let fx = Fixture::new();
        let mut m = models();
        let out = import_file(
            &fx.env(),
            &mut m,
            &fx.wav("c.wav", &[(Some(0), 4.0), (Some(1), 4.0)]),
            &ImportOptions::default(),
        )
        .unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| {
                broscribe_core::queue::request_vectors(
                    tx,
                    &out.meeting_id,
                    narrow_on_last_round.then_some("remote-confirmation"),
                )
            })
            .unwrap();
        let job = queue.get(&id).unwrap();
        let embedder = SeparatingEmbedder {
            lib: fx.lib.clone(),
            meeting: out.meeting_id.clone(),
            separations,
            calls: Default::default(),
            narrow_on_last_round,
        };
        let mut claimed = None;
        let outcome = run_vectors_job(&fx.env(), &queue, &job, &mut claimed, None, |_, _| {
            Ok(crate::vectors::TextModel::Ready(Box::new(embedder.clone())))
        })
        .unwrap();
        assert_eq!(claimed.as_ref(), Some(&out.meeting_id));
        (fx, out.meeting_id, outcome)
    }

    /// Window texts of `meeting` with no `fake-text` vector.
    fn missing_vectors(fx: &Fixture, meeting: &MeetingId) -> usize {
        let fake = broscribe_models::FakeTextEmbedder::new("fake-text", 4);
        crate::vectors::embed_missing(&fx.lib, &fake, Some(meeting))
            .unwrap()
            .pending
    }

    #[test]
    fn a_separation_during_embedding_is_embedded_by_the_same_job() {
        let (fx, meeting, outcome) = refresh_during_separations(1, false);
        let Outcome::Done(message) = outcome else {
            panic!("not done");
        };
        assert!(!message.contains("queued again"), "{message}");
        // The separation's enqueue found the running job; the job saw the
        // windows move and embedded the new ones before finishing.
        let queue = Queue::open(fx.lib.root()).unwrap();
        assert!(queue.list(VECTORS_KIND).unwrap().is_empty());
        assert_eq!(missing_vectors(&fx, &meeting), 0);
    }

    #[test]
    fn separations_outlasting_the_rounds_requeue_with_the_latest_approval() {
        let (fx, _meeting, outcome) = refresh_during_separations(VECTOR_ROUNDS, true);
        let Outcome::Done(message) = outcome else {
            panic!("not done");
        };
        assert!(message.contains("queued again"), "{message}");
        let jobs = Queue::open(fx.lib.root())
            .unwrap()
            .list(VECTORS_KIND)
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, JobState::Queued);
        assert_eq!(jobs[0].input["search_confirmation"], "");
    }

    #[test]
    fn switching_between_local_search_models_during_embedding_refreshes_both() {
        use broscribe_core::queue::request_role_vectors;
        use broscribe_models::{FakeTextEmbedder, TextEmbedder};

        struct SwitchModel(Library, MeetingId);
        impl TextEmbedder for SwitchModel {
            fn model_key(&self) -> &str {
                "local-a"
            }
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                self.0
                    .write(|tx| request_role_vectors(tx, &self.1, "local", "local-b"))?;
                Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
            }
        }

        let fx = Fixture::new();
        let path = fx.wav("switch.wav", &[(Some(0), 6.0)]);
        let meeting = import_file(&fx.env(), &mut models(), &path, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| request_role_vectors(tx, &meeting, "local", "local-a"))
            .unwrap();
        let mut claimed = None;
        let mut used = Vec::new();
        run_vectors_job(
            &fx.env(),
            &queue,
            &queue.get(&job).unwrap(),
            &mut claimed,
            None,
            |approval, selected| {
                assert_eq!(approval, Some("local"));
                let model: Box<dyn TextEmbedder> = match selected {
                    Some("local-a") => Box::new(SwitchModel(fx.lib.clone(), meeting.clone())),
                    Some("local-b") => Box::new(FakeTextEmbedder::new("local-b", 2)),
                    _ => panic!("missing requested model"),
                };
                Ok(crate::vectors::TextModel::Ready(model))
            },
        )
        .unwrap();
        let index = Index::open_readonly(fx.lib.root()).unwrap();
        used.extend(
            ["local-a", "local-b"]
                .into_iter()
                .filter(|model| index.has_vectors(model).unwrap()),
        );
        assert_eq!(used, ["local-a", "local-b"]);
        assert!(queue.list(VECTORS_KIND).unwrap().is_empty());
    }

    #[test]
    fn vector_refusal_does_not_fail_a_replacement_request() {
        use broscribe_core::queue::request_role_vectors;

        let fx = Fixture::new();
        let path = fx.wav("replacement.wav", &[(Some(0), 6.0)]);
        let meeting = import_file(&fx.env(), &mut models(), &path, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| request_role_vectors(tx, &meeting, "first", "first"))
            .unwrap();
        let mut claimed = None;
        run_vectors_job(
            &fx.env(),
            &queue,
            &queue.get(&job).unwrap(),
            &mut claimed,
            None,
            |approval, selected| {
                if selected == Some("first") {
                    fx.lib.write(|tx| {
                        request_role_vectors(tx, &meeting, "replacement", "replacement")
                    })?;
                    return Err(Error::ConsentRequired("synthetic Search denial".into()));
                }
                assert_eq!(selected, Some("replacement"));
                assert_eq!(approval, Some("replacement"));
                Ok(crate::vectors::TextModel::Ready(Box::new(
                    broscribe_models::FakeTextEmbedder::new("replacement", 2),
                )))
            },
        )
        .unwrap();
        let index = Index::open_readonly(fx.lib.root()).unwrap();
        assert!(index.has_vectors("replacement").unwrap());
        assert!(queue.list(VECTORS_KIND).unwrap().is_empty());
    }

    #[test]
    fn confirm_after_forget_commits_nothing() {
        let fx = Fixture::new();
        let file = fx.wav("f.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let model = fx.config.profile.speaker_embedding.clone();
        let named = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                s1,
                "Bo Example",
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        ops::with_index(&fx.lib, |tx, index| {
            ops::forget_voice(tx, index, named.person_id.as_str())
        })
        .unwrap();
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: named.person_id.clone(),
            model,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| queue.enqueue(tx, CONFIRM_KIND, &confirm.key(), confirm.to_json()))
            .unwrap();
        let (summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        // The reevaluation the naming and the forget requested ran too.
        assert_eq!(summary.done, 2, "{events:?}");
        let done = events
            .iter()
            .find(|e| {
                e.event == WorkerEventKind::JobDone && e.kind.as_deref() == Some(CONFIRM_KIND)
            })
            .unwrap();
        assert!(
            done.message.as_deref().unwrap().starts_with("skipped"),
            "{done:?}"
        );
        assert!(
            fx.lib
                .load_voiceprints(&named.person_id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    /// Cleanup class: a profile that cannot be looked at is not a forgotten
    /// person. Read as absent, the confirmation was dropped as stale ("the
    /// person was forgotten") and its samples never learned; it is an error
    /// instead, so the job is retried and says why.
    #[test]
    #[cfg(unix)]
    fn an_unreachable_profile_is_no_forgotten_person() {
        use std::os::unix::fs::PermissionsExt as _;
        let fx = Fixture::new();
        let file = fx.wav("m.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let model = fx.config.profile.speaker_embedding.clone();
        let named = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                s1,
                "Di Example",
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: named.person_id.clone(),
            model: model.clone(),
        };
        assert!(
            confirmation_meeting(&fx.lib, &confirm, &model, false)
                .unwrap()
                .is_continue()
        );
        let dir = fx.lib.person_dir(&named.person_id);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unknown = confirmation_meeting(&fx.lib, &confirm, &model, false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(unknown.unwrap_err().code(), "io");
    }

    /// The first analysis averages every clean stretch, also music on hold or
    /// words that turn out to be someone else's. Naming confirms no voice from
    /// those, not even one an automatic name had saved or a new voice model
    /// copied. The speaker's own turns still teach their voice.
    #[test]
    fn naming_never_confirms_a_voice_without_words() {
        struct Case {
            name: &'static str,
            /// Transcript lines: speaker, start and end.
            lines: &'static [(u32, f64, f64)],
            clean: &'static [[f64; 2]],
            /// The stretches behind the first centroid.
            learned: &'static [[f32; 2]],
            switch_model: bool,
            /// Audio no confirmed sample may hold.
            foreign: [f32; 2],
            /// Whether a voice is confirmed at once, and after the queue ran.
            confirmed: [bool; 2],
        }
        let music = Case {
            name: "two short replies and music on hold",
            lines: &[(1, 0.0, 1.2), (1, 2.0, 3.2)],
            clean: &[[0.0, 1.2], [2.0, 3.2], [10.0, 14.0]],
            learned: &[[10.0, 14.0]],
            switch_model: false,
            foreign: [10.0, 14.0],
            confirmed: [false, false],
        };
        let someone_else = Case {
            name: "a stretch that is mostly someone else's line",
            lines: &[(1, 0.0, 1.2), (1, 2.0, 3.2), (2, 3.2, 12.0)],
            clean: &[[0.0, 1.2], [2.0, 6.0]],
            learned: &[[2.0, 6.0]],
            foreign: [3.2, 12.0],
            ..music
        };
        let early_word = Case {
            name: "the next speaker's first word starts early",
            lines: &[(1, 0.0, 3.8), (2, 3.9, 5.0)],
            clean: &[[0.0, 4.0]],
            learned: &[[0.0, 4.0]],
            foreign: [4.0, 14.0],
            confirmed: [true, true],
            ..music
        };
        let early_words = Case {
            name: "an early first word after each of two turns",
            lines: &[(1, 0.0, 2.6), (1, 6.0, 8.6), (2, 2.7, 4.0), (2, 8.7, 11.0)],
            clean: &[[0.0, 3.0], [6.0, 9.0]],
            learned: &[[0.0, 3.0], [6.0, 9.0]],
            foreign: [9.0, 14.0],
            confirmed: [true, true],
            ..music
        };
        let switched = Case {
            name: "a new voice model after an automatic name",
            lines: &[(1, 0.0, 3.0), (1, 5.0, 8.0)],
            clean: &[[0.0, 3.0], [5.0, 8.0], [10.0, 14.0]],
            learned: &[[0.0, 3.0], [5.0, 8.0], [10.0, 14.0]],
            switch_model: true,
            confirmed: [true, true],
            ..music
        };
        for (case, auto) in [
            (&music, false),
            (&music, true),
            (&someone_else, false),
            (&someone_else, true),
            (&early_word, false),
            (&early_word, true),
            (&early_words, false),
            (&early_words, true),
            (&switched, true),
        ] {
            let mut fx = Fixture::new();
            let voices = [
                (Some(0), 4.0),
                (None, 1.0),
                (Some(0), 3.0),
                (None, 2.0),
                (Some(1), 4.0),
            ];
            let file = fx.wav("hold.wav", &voices);
            let out =
                import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
            let id = &out.meeting_id;
            let [s1, s2] = [1, 2].map(|n| SpeakerId::new(n).unwrap());
            let person = schema::Person::new(fx.lib.new_person_id(), "Di Example");
            let model = fx.config.profile.speaker_embedding.clone();
            ops::with_index(&fx.lib, |tx, index| {
                let meeting = tx.update_meeting(id, |m| {
                    let base = m.segments[0].clone();
                    m.segments.clear();
                    for (i, &(speaker, start, end)) in case.lines.iter().enumerate() {
                        m.segments.push(schema::Segment {
                            id: i as u32,
                            speaker: Some(SpeakerId::new(speaker)?),
                            start,
                            end,
                            text: format!("Synthetic {i}"),
                            words: Vec::new(),
                            ..base.clone()
                        });
                    }
                    m.speaker_mut(s2).unwrap().clean_speech = vec![[6.0, 12.0]];
                    let sp = m.speaker_mut(s1).unwrap();
                    sp.clean_speech = case.clean.to_vec();
                    sp.centroid.as_mut().unwrap().ranges = case.learned.to_vec();
                    if auto {
                        sp.assignment = Assignment::Auto;
                        sp.person_id = Some(person.id.clone());
                    }
                    Ok(())
                })?;
                index.upsert_meeting(tx, &meeting)?;
                tx.save_person(&person)?;
                index.upsert_person(tx, &person)?;
                if auto {
                    let weak = ops::weak_sample(&meeting, s1, &person.id)?.unwrap();
                    tx.upsert_voiceprints(&person.id, vec![weak])?;
                }
                if let Some(line) = meeting.segments.get(2) {
                    let line = [ops::segment_fingerprint(line)];
                    ops::set_utterance_people(tx, index, id, &line, Some("Bo Example"), &model)?;
                }
                Ok(())
            })
            .unwrap();
            if case.switch_model {
                fx.config.profile.speaker_embedding = "wespeaker-resnet34-lm".into();
                fx.config.save(fx._tmp.path()).unwrap();
                let next = FakeModelProvider::default()
                    .load_embedder(&fx.config.profile.speaker_embedding)
                    .unwrap();
                let report = crate::reembed::reembed(&fx.lib, &fx.chain, next.as_ref()).unwrap();
                assert_eq!(report.voiceprints_added, 1);
            }
            let model = fx.config.profile.speaker_embedding.clone();
            ops::with_index(&fx.lib, |tx, index| {
                ops::name_speaker(tx, index, id, s1, person.id.as_str(), Vec::new(), &model)
            })
            .unwrap();
            let check = |when: &str, expected: bool| {
                let name = format!("{}, automatic name: {auto}, {when}", case.name);
                let prints = fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
                let confirmed: Vec<_> = prints
                    .iter()
                    .filter(|p| p.strength == Strength::Confirmed)
                    .flat_map(|p| p.source.audio_ranges())
                    .collect();
                assert_eq!(!confirmed.is_empty(), expected, "{name}: {confirmed:?}");
                let [from, to] = case.foreign;
                let foreign = |&[a, b]: &[f32; 2]| b.min(to) - a.max(from) > 0.5;
                assert!(!confirmed.iter().any(foreign), "{name}: {confirmed:?}");
                let meeting = fx.lib.load_meeting(id).unwrap();
                let speaker = meeting.speaker(s1).unwrap();
                assert_eq!(speaker.assignment, Assignment::Confirmed, "{name}");
                assert_eq!(speaker.person_id.as_ref(), Some(&person.id), "{name}");
                // What naming just learned is never offered for removal.
                let model = &fx.config.profile.speaker_embedding;
                let saved = ops::check_saved_voices(&fx.lib, Some(&person.id), model).unwrap();
                assert_eq!(saved.samples, [], "{name}");
            };
            check("at once", case.confirmed[0]);
            let confirm = ConfirmInput {
                meeting_id: id.clone(),
                speaker_id: s1,
                person_id: person.id.clone(),
                model,
            };
            fx.lib.write(|tx| queue_name(tx, &confirm)).unwrap();
            run(&fx, &fx._tmp.path().join("cache"));
            check("after the queue ran", case.confirmed[1]);
        }
    }

    /// A folder that cannot be opened now is no deleted recording: the job
    /// fails and learns the voice on its retry.
    #[test]
    #[cfg(unix)]
    fn a_voice_job_retries_a_recording_it_cannot_reach() {
        use std::os::unix::fs::PermissionsExt as _;
        let fx = Fixture::new();
        let file = fx.wav("m.wav", &[(Some(0), 4.0), (Some(1), 4.0), (Some(0), 2.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let model = fx.config.profile.speaker_embedding.clone();
        let named = ops::with_index(&fx.lib, |tx, index| {
            tx.update_meeting(&out.meeting_id, |m| {
                let recording = m.recording.as_mut().unwrap();
                recording.sources = vec![schema::RecordingSource {
                    path: file.clone(),
                    track_index: 0,
                    offset_s: 0.0,
                    sha256: recording.sha256.clone(),
                }];
                Ok(())
            })?;
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                s1,
                "Di Example",
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: named.person_id.clone(),
            model,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib.write(|tx| queue_name(tx, &confirm)).unwrap();
        let prints = || fx.lib.load_voiceprints(&named.person_id).unwrap();
        let fallback = prints();

        let folder = |mode| {
            std::fs::set_permissions(&fx.input, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let cache = fx._tmp.path().join("cache");
        folder(0o000);
        let (summary, _) = run(&fx, &cache);
        let direct = confirmation_samples(
            &fx.lib,
            &fx.chain,
            models().embedder.as_ref(),
            &out.meeting_id,
            s1,
        );
        folder(0o700);
        assert_eq!(summary.failed, 1);
        assert_eq!(queue.list(CONFIRM_KIND).unwrap()[0].state, JobState::Failed);
        assert_eq!(direct.map_err(|e| e.code()).unwrap_err(), "io");
        assert_eq!(prints(), fallback);

        // Another recording at the same path teaches nothing either.
        let original = std::fs::read(&file).unwrap();
        let other = fx.wav("other.wav", &[(Some(2), 4.0), (Some(3), 6.0)]);
        std::fs::copy(&other, &file).unwrap();
        let (summary, _) = run(&fx, &cache);
        assert_eq!(summary.failed, 1);
        let failed = queue.list(CONFIRM_KIND).unwrap().remove(0).error.unwrap();
        assert!(failed.ends_with(ops::RECORDING_CHANGED), "{failed}");
        assert_eq!(prints(), fallback);
        std::fs::write(&file, original).unwrap();

        let _ = run(&fx, &cache);
        assert!(queue.list(CONFIRM_KIND).unwrap().is_empty());
        assert_ne!(prints(), fallback, "the retry learns the turns");
    }

    #[test]
    fn confirm_commit_rechecks_the_model_configured_at_commit_time() {
        let fx = Fixture::new();
        let file = fx.wav("m.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let model = fx.config.profile.speaker_embedding.clone();
        let named = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                s1,
                "Cy Example",
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        let before = fx.lib.load_voiceprints(&named.person_id).unwrap();
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: named.person_id.clone(),
            model,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| queue.enqueue(tx, CONFIRM_KIND, &confirm.key(), confirm.to_json()))
            .unwrap();
        // The worker started with the old configuration; the user switched
        // the embedding model since.
        let mut switched = fx.config.clone();
        switched.profile.speaker_embedding = "another-embedder".into();
        switched.save(fx._tmp.path()).unwrap();
        let (summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        // The naming's reevaluation also stops: its model is no longer active.
        assert_eq!(summary.done, 2, "{events:?}");
        let done = events
            .iter()
            .find(|e| {
                e.event == WorkerEventKind::JobDone && e.kind.as_deref() == Some(CONFIRM_KIND)
            })
            .unwrap();
        assert_eq!(
            done.message.as_deref(),
            Some("skipped: the active speaker-embedding model changed")
        );
        assert_eq!(fx.lib.load_voiceprints(&named.person_id).unwrap(), before);
    }

    #[test]
    fn confirm_commit_refuses_samples_taken_before_a_reanalysis() {
        let fx = Fixture::new();
        let file = fx.wav("r.wav", &[(Some(0), 4.0), (Some(1), 4.0), (Some(0), 2.0)]);
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let model = fx.config.profile.speaker_embedding.clone();
        let named = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                s1,
                "Eva Example",
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: named.person_id.clone(),
            model: model.clone(),
        };
        let sampled_under = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let samples =
            confirmation_samples(&fx.lib, &fx.chain, m.embedder.as_ref(), &out.meeting_id, s1)
                .unwrap();
        assert!(!samples.is_empty());
        // A reanalysis renumbered the speakers while the samples were taken.
        let reanalysed = "reanalysed";
        fx.lib
            .write(|tx| {
                let mut meeting = tx.library().load_meeting(&out.meeting_id)?;
                meeting.speaker_namespace = reanalysed.into();
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let publication = ConfirmationPublication {
            publication_revision: Some(
                TranscriptRevision::capture(&fx.lib.load_meeting(&out.meeting_id).unwrap())
                    .unwrap()
                    .search_only(),
            ),
            ..Default::default()
        };
        let before = fx.lib.load_voiceprints(&named.person_id).unwrap();
        let (message, target, _) = fx
            .lib
            .write(|tx| {
                commit_confirmation(tx, &confirm, &model, &sampled_under, &samples, &publication)
            })
            .unwrap();
        assert!(message.starts_with("skipped"), "{message}");
        assert!(target.is_none());
        assert_eq!(fx.lib.load_voiceprints(&named.person_id).unwrap(), before);

        // Taken under the current analysis: stamped with its namespace.
        let (message, target, _) = fx
            .lib
            .write(|tx| {
                let current = tx.load_meeting(&out.meeting_id)?;
                commit_confirmation(tx, &confirm, &model, &current, &samples, &publication)
            })
            .unwrap();
        assert!(message.ends_with("voice samples confirmed"), "{message}");
        assert!(
            target.is_none(),
            "legacy request carries no assignment fence"
        );
        let stamped: Vec<_> = fx
            .lib
            .load_voiceprints(&named.person_id)
            .unwrap()
            .embeddings
            .into_iter()
            .filter(|e| e.source.meeting_id.as_ref() == Some(&out.meeting_id))
            .map(|e| (e.source.speaker_id, e.source.speaker_namespace))
            .collect();
        assert!(!stamped.is_empty());
        assert!(
            stamped
                .iter()
                .all(|(s, ns)| *s == Some(s1) && ns == reanalysed),
            "{stamped:?}"
        );
    }

    #[test]
    fn confirm_accepts_a_job_for_the_model_activated_after_the_worker_started() {
        let fx = Fixture::new();
        let file = fx.wav("n.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let named = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                s1,
                "Di Example",
                Vec::new(),
                &fx.config.profile.speaker_embedding,
            )
        })
        .unwrap();
        // The user switched the embedding model after the worker started
        // (its `env.config` still names the old one); the app queued the
        // confirmation for the new model.
        let mut switched = fx.config.clone();
        switched.profile.speaker_embedding = "another-embedder".into();
        switched.save(fx._tmp.path()).unwrap();
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: named.person_id.clone(),
            model: "another-embedder".into(),
        };
        fx.lib.write(|tx| queue_name(tx, &confirm)).unwrap();
        let (summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        // The old model's reevaluation ends, the new samples request one
        // for the new model.
        assert_eq!(summary.done, 3, "{events:?}");
        assert_eq!(summary.named, std::slice::from_ref(&out.meeting_id));
        let done = events
            .iter()
            .find(|e| {
                e.event == WorkerEventKind::JobDone && e.kind.as_deref() == Some(CONFIRM_KIND)
            })
            .unwrap();
        assert!(
            !done.message.as_deref().unwrap().starts_with("skipped"),
            "{done:?}"
        );
    }

    /// Enqueues a setup Try-it import of a session no longer current, with
    /// the staged copy a killed child left behind.
    fn abandoned_setup_import(fx: &Fixture, name: &str) -> JobId {
        let path = fx.wav(name, &[(Some(0), 3.0)]);
        let (sha, _) = crate::audio::file_sha256(&path).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let input = serde_json::json!({
            "path": path,
            "sha256": sha,
            "handling": "copy",
            "setup_session": (fx._tmp.path(), "ended-session"),
        });
        let id = fx
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, input))
            .unwrap();
        let staged = queue.job_dir(&id).join("audio.wav");
        std::fs::copy(&path, &staged).unwrap();
        fx.lib
            .write(|tx| queue.record_owned_file(tx, &id, &staged))
            .unwrap();
        id
    }

    #[test]
    fn worker_start_discards_abandoned_setup_imports_without_another_import() {
        let fx = Fixture::new();
        let id = abandoned_setup_import(&fx, "killed-try.wav");
        let queue = Queue::open(fx.lib.root()).unwrap();
        let (summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        assert_eq!(summary.failed, 0, "{events:?}");
        assert!(!queue.job_dir(&id).exists());
        assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
    }

    #[test]
    fn discarded_setup_import_is_reported_done_not_failed() {
        let fx = Fixture::new();
        let id = abandoned_setup_import(&fx, "ended-try.wav");
        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &WorkerOptions {
                cache_dir: fx._tmp.path().join("cache"),
                once: false,
                encoder: Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
                data_dir: fx._tmp.path().to_owned(),
                secrets: Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
                calendar_authority: Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
            },
            &id,
            &mut |e| events.push(e.clone()),
        )
        .unwrap();
        assert_eq!((summary.done, summary.failed), (1, 0), "{events:?}");
        let done = events
            .iter()
            .find(|e| e.event == WorkerEventKind::JobDone)
            .unwrap();
        assert!(
            done.message.as_deref().unwrap().starts_with("discarded"),
            "{done:?}"
        );
        assert!(!Queue::open(fx.lib.root()).unwrap().job_dir(&id).exists());
    }

    #[test]
    fn conflicted_move_survives_a_worker_run_on_an_already_imported_replacement() {
        use crate::import::{MOVE_CONFLICT, MOVE_FAIL_AT, MoveJournal, MoveStep};
        use broscribe_core::schema::Handling;
        let fx = Fixture::new();
        // Already in the library: the file that will take the original path.
        let replacement = fx.wav("replacement.wav", &[(Some(0), 5.0)]);
        import_file(
            &fx.env(),
            &mut models(),
            &replacement,
            &ImportOptions::default(),
        )
        .unwrap();
        let source = fx.wav("moved.wav", &[(Some(0), 3.0)]);
        // The move stops after the original went into the job folder.
        MOVE_FAIL_AT.set(Some(MoveStep::Verified));
        let opts = ImportOptions {
            handling: Some(Handling::Move),
            ..Default::default()
        };
        import_file(&fx.env(), &mut models(), &source, &opts).unwrap_err();
        MOVE_FAIL_AT.set(None);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue
            .list(IMPORT_KIND)
            .unwrap()
            .into_iter()
            .find(|j| j.state != JobState::Done)
            .unwrap();
        let dir = queue.job_dir(&job.id);
        let journal = MoveJournal::load(fx.lib.root(), &dir, crate::import::MOVE_JOURNAL).unwrap();
        let moved = std::fs::read(&journal.staged).unwrap();
        // Another, already imported, file now holds the original path.
        std::fs::copy(&replacement, &source).unwrap();

        let cache = fx._tmp.path().join("cache");
        run(&fx, &cache);
        run(&fx, &cache);
        assert_eq!(std::fs::read(&journal.staged).unwrap(), moved);
        assert!(dir.join(MOVE_CONFLICT).is_file());
        let kept = queue.get(&job.id).unwrap();
        assert_eq!(kept.state, JobState::Failed);
        assert!(kept.keeps_file());
        assert!(
            kept.error
                .as_deref()
                .unwrap()
                .contains("out of the library folder"),
            "{kept:?}"
        );
        // Importing the kept file itself is refused and leaves it intact.
        let refused = import_file(
            &fx.env(),
            &mut models(),
            &journal.staged,
            &ImportOptions::default(),
        )
        .unwrap_err();
        assert!(
            refused.to_string().contains("inside the library folder"),
            "{refused}"
        );
        assert_eq!(std::fs::read(&journal.staged).unwrap(), moved);
    }

    #[test]
    fn processing_job_reports_references_that_need_review() {
        use broscribe_core::schema::{Enrichment, Speaker};
        let fx = Fixture::new();
        let file = fx.wav("r.wav", &[(Some(0), 4.0), (None, 1.0), (Some(1), 4.0)]);
        let id = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let ghost = SpeakerId::new(9).unwrap();
        ops::with_index(&fx.lib, |tx, index| {
            let mut m = tx.library().load_meeting(&id)?;
            // A speaker that matches no voice after reanalysis.
            m.speakers.push(Speaker::new(ghost, "t0"));
            m.enrichment = Some(Enrichment {
                provider: "fake".into(),
                model: None,
                requested_model: None,
                model_reported: false,
                created_at: schema::now(),
                stale: false,
                revision: broscribe_core::index::windows::meeting_window_revision(&m),
                attribution_revision: String::new(),
                line_people: Default::default(),
                summary: "{{S9}} agreed.".into(),
                topics: vec![],
                keywords: vec![],
                tags: vec![],
                decisions: vec![],
                actions: vec![],
                instructions: None,
                template_id: None,
                template_name: None,
            });
            tx.save_meeting(&m)?;
            index.upsert_meeting(tx, &m)
        })
        .unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    REPROCESS_KIND,
                    id.as_str(),
                    serde_json::json!({ "meeting_id": id }),
                )
            })
            .unwrap();
        let (summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        assert_eq!(summary.done, 1, "{events:?}");
        let done = events
            .iter()
            .find(|e| e.event == WorkerEventKind::JobDone)
            .unwrap();
        let message = done.message.as_deref().unwrap();
        assert!(
            message.starts_with("reprocess complete; 1 item(s) need review: ")
                && message.contains("S9"),
            "{message}"
        );
    }

    #[test]
    fn failed_jobs_are_retried_up_to_max_attempts() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    PLAYBACK_KIND,
                    "m-missing/x",
                    serde_json::json!({ "meeting_id": "m-000000" }),
                )
            })
            .unwrap();
        let cache = fx._tmp.path().join("cache");
        for _ in 0..MAX_ATTEMPTS {
            let (summary, _) = run(&fx, &cache);
            assert_eq!(summary.failed, 1);
        }
        let (summary, events) = run(&fx, &cache);
        assert_eq!(summary, WorkerSummary::default());
        assert_eq!(events, [WorkerEvent::idle()]);
        let job = &queue.list(PLAYBACK_KIND).unwrap()[0];
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.attempts, MAX_ATTEMPTS);
    }

    #[test]
    fn generation_approval_failure_waits_for_a_new_request() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = MeetingId::random();
        let input = serde_json::json!({
            "meeting_id": id,
            "provider_confirmation": "no-longer-approved",
        });
        let job = fx
            .lib
            .write(|tx| queue.restart_finished(tx, ENRICH_KIND, id.as_str(), input.clone()))
            .unwrap();
        let cache = fx._tmp.path().join("cache");
        let (summary, _) = run(&fx, &cache);
        assert_eq!(summary.failed, 1);
        let refused = queue.get(&job).unwrap();
        assert_eq!(refused.state, JobState::Failed);
        assert!(
            refused
                .error
                .unwrap()
                .contains(broscribe_core::publication::PROVIDER_APPROVAL_CHANGED)
        );
        assert!(!queue.get(&job).unwrap().is_claimable());
        assert_eq!(run(&fx, &cache).0, WorkerSummary::default());

        let restarted = fx
            .lib
            .write(|tx| queue.restart_finished(tx, ENRICH_KIND, id.as_str(), input))
            .unwrap();
        assert_eq!(restarted, job);
        assert!(queue.get(&job).unwrap().is_claimable());
    }

    #[test]
    fn retention_failure_is_reported_and_the_queue_goes_on() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        for (name, seconds) in [("first.wav", 3.0), ("second.wav", 4.0)] {
            let file = fx.wav(name, &[(Some(0), seconds)]);
            let (sha, _) = crate::audio::file_sha256(&file).unwrap();
            fx.lib
                .write(|tx| {
                    queue.enqueue(
                        tx,
                        IMPORT_KIND,
                        &sha,
                        serde_json::json!({"path": file, "handling": "copy"}),
                    )
                })
                .unwrap();
        }
        RETENTION_FAILS.set(true);
        let (summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        RETENTION_FAILS.set(false);
        assert_eq!(summary.done, 2, "{events:?}");
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.imported.len(), 2);
        assert_eq!(summary.retention_failures.len(), 2);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event == WorkerEventKind::Progress
                    && e.message
                        .as_deref()
                        .is_some_and(|m| m.starts_with("retention after completion failed")))
                .count(),
            2
        );
        assert_eq!(events.last(), Some(&WorkerEvent::idle()));
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 2);
    }

    #[test]
    fn import_failing_every_time_stops_at_max_attempts() {
        struct RejectDiarizer;
        impl broscribe_models::Diarizer for RejectDiarizer {
            fn diarize(&self, _: &[f32]) -> Result<Vec<broscribe_models::DiarSegment>> {
                Err(Error::Inference("synthetic diarizer failure".into()))
            }
        }
        struct BrokenProvider;
        impl ModelProvider for BrokenProvider {
            fn load(&self, profile: &broscribe_core::config::Profile) -> Result<ModelSet> {
                let mut set = FakeModelProvider::default().load(profile)?;
                set.diarizer = Box::new(RejectDiarizer);
                Ok(set)
            }
            fn load_vad(&self, model_id: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
                FakeModelProvider::default().load_vad(model_id)
            }
            fn load_asr(&self, model_id: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
                FakeModelProvider::default().load_asr(model_id)
            }
            fn load_embedder(
                &self,
                model_id: &str,
            ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
                FakeModelProvider::default().load_embedder(model_id)
            }
        }
        let fx = Fixture::new();
        let file = fx.wav("always-fails.wav", &[(Some(0), 3.0)]);
        let (sha, _) = crate::audio::file_sha256(&file).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    &sha,
                    serde_json::json!({"path": file, "handling": "copy"}),
                )
            })
            .unwrap();
        let opts = WorkerOptions {
            cache_dir: fx._tmp.path().join("cache"),
            once: false,
            encoder: Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            data_dir: fx._tmp.path().to_owned(),
            secrets: Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            calendar_authority: Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        };
        for attempt in 1..=MAX_ATTEMPTS {
            let summary = work_queue(&fx.env(), &BrokenProvider, &opts, &mut |_| {}).unwrap();
            assert_eq!(summary.failed, 1, "attempt {attempt}");
            let job = queue.get(&id).unwrap();
            assert_eq!((job.state, job.attempts), (JobState::Failed, attempt));
        }
        // Exhausted: automatic retries stop; only the user can restart it.
        let mut events = Vec::new();
        let summary = work_queue(&fx.env(), &BrokenProvider, &opts, &mut |e| {
            events.push(e.clone())
        })
        .unwrap();
        assert_eq!(summary, WorkerSummary::default());
        assert_eq!(events, [WorkerEvent::idle()]);
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Failed, MAX_ATTEMPTS));
    }

    #[test]
    fn wav_header_is_16k_mono_pcm() {
        let b = wav_16k_bytes(&[0.0, 1.0, -1.0]).unwrap();
        assert_eq!(b.len(), 44 + 6);
        assert_eq!(&b[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes([b[24], b[25], b[26], b[27]]), 16_000);
    }

    #[test]
    fn work_job_runs_only_that_job() {
        let fx = Fixture::new();
        let file = fx.wav("w.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let (first, second) = fx
            .lib
            .write(|tx| {
                let input = serde_json::json!({ "meeting_id": out.meeting_id });
                let a = queue.enqueue(tx, PLAYBACK_KIND, "a", input.clone())?;
                let b = queue.enqueue(tx, PLAYBACK_KIND, "b", input)?;
                Ok((a, b))
            })
            .unwrap();
        let opts = WorkerOptions {
            cache_dir: fx._tmp.path().join("cache"),
            once: false,
            encoder: Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            data_dir: fx._tmp.path().to_owned(),
            secrets: Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            calendar_authority: Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        };
        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &second,
            &mut |e| events.push(e.clone()),
        )
        .unwrap();
        assert_eq!(summary.done, 1, "{events:?}");
        assert!(
            events
                .iter()
                .all(|e| e.job_id.as_deref() == Some(second.as_str()))
        );
        assert!(matches!(queue.get(&second), Err(Error::NotFound(_))));
        assert_eq!(queue.get(&first).unwrap().state, JobState::Queued);

        let missing = JobId::for_key(PLAYBACK_KIND, "nope");
        let err = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &missing,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err.code(), "not_found");
    }

    #[test]
    fn import_and_reprocess_workers_apply_retention_after_completion() {
        for queue_work in [false, true] {
            for reprocess in [false, true] {
                let mut fx = Fixture::new();
                let file = fx.wav("retained.wav", &[(Some(0), 4.0)]);
                let queue = Queue::open(fx.lib.root()).unwrap();
                let id =
                    if reprocess {
                        let out =
                            import_file(&fx.env(), &mut models(), &file, &ImportOptions::default())
                                .unwrap();
                        fx.lib
                            .write(|tx| {
                                tx.update_meeting(&out.meeting_id, |meeting| {
                                    meeting.segments[0].text = "Previous synthetic text".into();
                                    Ok(())
                                })?;
                                queue.enqueue(tx, REPROCESS_KIND, out.meeting_id.as_str(),
                        serde_json::json!({"meeting_id": out.meeting_id, "asr_only": true}))
                            })
                            .unwrap()
                    } else {
                        let (sha, _) = crate::audio::file_sha256(&file).unwrap();
                        fx.lib
                            .write(|tx| {
                                queue.enqueue(
                                    tx,
                                    IMPORT_KIND,
                                    &sha,
                                    serde_json::json!({"path": file, "handling": "copy"}),
                                )
                            })
                            .unwrap()
                    };
                fx.config.retention = broscribe_core::config::Retention::DeleteImmediately {
                    wait_until_named: false,
                };
                fx.config.save(fx._tmp.path()).unwrap();
                let opts = WorkerOptions::new(
                    fx._tmp.path().join("cache"),
                    Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
                    fx._tmp.path().to_owned(),
                    Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
                    Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
                );
                let summary = if queue_work {
                    work_queue(&fx.env(), &FakeModelProvider::default(), &opts, &mut |_| {})
                } else {
                    work_job(
                        &fx.env(),
                        &FakeModelProvider::default(),
                        &opts,
                        &id,
                        &mut |_| {},
                    )
                }
                .unwrap();
                assert_eq!(summary.done, 1);
                assert_eq!(summary.imported.len(), 1);
                let meeting = fx.lib.load_meeting(&summary.imported[0]).unwrap();
                assert_eq!(
                    meeting.recording.unwrap().state,
                    schema::RecordingState::Deleted
                );
            }
        }
    }

    #[test]
    fn queue_retention_runs_before_following_enrichment() {
        let mut fx = Fixture::new();
        let file = fx.wav("before-enrich.wav", &[(Some(0), 4.0)]);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let (sha, _) = crate::audio::file_sha256(&file).unwrap();
        fx.lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    &sha,
                    serde_json::json!({"path": file, "handling": "copy"}),
                )
            })
            .unwrap();
        fx.config.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(fx._tmp.path()).unwrap();
        let opts = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let mut checked = false;
        work_queue(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &mut |event| {
                if event.kind.as_deref() == Some(IMPORT_KIND)
                    && event.event == WorkerEventKind::JobDone
                {
                    let dirs = fx.lib.list_meeting_dirs().unwrap();
                    let meeting = fx.lib.load_meeting_at(&dirs[0]).unwrap();
                    fx.lib
                        .write(|tx| {
                            crate::enrich::enqueue_enrich(
                                tx,
                                &TranscriptRevision::capture(&meeting)?,
                                None,
                            )
                        })
                        .unwrap();
                } else if event.kind.as_deref() == Some(ENRICH_KIND)
                    && event.event == WorkerEventKind::JobStarted
                {
                    let dirs = fx.lib.list_meeting_dirs().unwrap();
                    assert_eq!(
                        fx.lib
                            .load_meeting_at(&dirs[0])
                            .unwrap()
                            .recording
                            .unwrap()
                            .state,
                        schema::RecordingState::Deleted
                    );
                    checked = true;
                }
            },
        )
        .unwrap();
        assert!(checked);
    }

    #[test]
    fn resumed_manifest_workers_apply_retention_only_to_changed_publications() {
        for (queue_work, replay) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut fx = Fixture::new();
            let wav = fx.wav("manifest-retention.wav", &[(Some(0), 4.0)]);
            let path = fx.input.join("manifest.json");
            fsutil::write_json_atomic(
                &path,
                &serde_json::json!({
                    "format": "broscribe-import-manifest", "version": 1,
                    "meetings": [{"audio_path": wav}]
                }),
            )
            .unwrap();
            let manifest = crate::manifest::read(&path).unwrap();
            if replay {
                crate::batch::import_manifest(
                    &fx.env(),
                    &mut models(),
                    &manifest,
                    &crate::batch::BatchOptions::default(),
                )
                .unwrap();
            }
            crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::AfterPhase1));
            assert!(
                crate::batch::import_manifest(
                    &fx.env(),
                    &mut models(),
                    &manifest,
                    &crate::batch::BatchOptions::default()
                )
                .is_err()
            );
            let queue = Queue::open(fx.lib.root()).unwrap();
            let id = queue.list(MANIFEST_KIND).unwrap()[0].id.clone();
            fx.config.retention = broscribe_core::config::Retention::DeleteImmediately {
                wait_until_named: false,
            };
            fx.config.save(fx._tmp.path()).unwrap();
            let opts = WorkerOptions::new(
                fx._tmp.path().join("cache"),
                Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
                fx._tmp.path().to_owned(),
                Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
                Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
            );
            let summary = if queue_work {
                work_queue(&fx.env(), &FakeModelProvider::default(), &opts, &mut |_| {})
            } else {
                work_job(
                    &fx.env(),
                    &FakeModelProvider::default(),
                    &opts,
                    &id,
                    &mut |_| {},
                )
            }
            .unwrap();
            assert!(summary.batches_resolved);
            assert_eq!(summary.done, 1);
            assert_eq!(summary.search.len(), 1);
            assert_eq!(summary.retention.len(), usize::from(!replay));
            let dirs = fx.lib.list_meeting_dirs().unwrap();
            let meeting = fx.lib.load_meeting_at(&dirs[0]).unwrap();
            let recording = meeting.recording.unwrap();
            assert_eq!(dirs[0].join(recording.path).is_file(), replay);
        }
    }

    #[test]
    fn clearing_a_line_before_confirmation_claim_preserves_due_audio() {
        let mut fx = Fixture::new();
        let file = fx.wav("cleared-line-retention.wav", &[(Some(0), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let id = &out.meeting_id;
        let meeting = fx.lib.load_meeting(id).unwrap();
        let audio = fx.lib.meeting_audio_path(&meeting).unwrap().unwrap();
        let line = ops::segment_fingerprint(&meeting.segments[0]);
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        let model = &fx.config.profile.speaker_embedding;
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            ops::set_utterance_people(
                tx,
                index,
                id,
                std::slice::from_ref(&line),
                Some(person.id.as_str()),
                model,
            )?;
            Ok(())
        })
        .unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let jobs = queue.list(CONFIRM_KIND).unwrap();
        assert_eq!(jobs.len(), 1);
        ops::with_index(&fx.lib, |tx, index| {
            ops::set_utterance_people(tx, index, id, &[line], None, model)?;
            Ok(())
        })
        .unwrap();
        fx.config.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(fx._tmp.path()).unwrap();
        assert!(audio.is_file());

        let opts = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &jobs[0].id,
            &mut |_| (),
        )
        .unwrap();
        assert_eq!(summary.done, 1);
        assert!(
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
        assert!(audio.is_file());
    }

    #[test]
    fn confirmation_worker_applies_retention_after_samples_commit() {
        confirmation_worker_retention(false, false);
    }

    #[test]
    fn confirmation_worker_retention_skips_a_transcript_changed_after_commit() {
        confirmation_worker_retention(true, false);
    }

    #[test]
    fn confirmation_worker_keeps_audio_when_person_is_forgotten_before_commit() {
        confirmation_worker_retention_with_forget(false, false, Some(false));
    }

    #[test]
    fn confirmation_worker_keeps_audio_when_person_is_forgotten_after_commit() {
        confirmation_worker_retention_with_forget(false, false, Some(true));
    }

    #[test]
    fn legacy_confirmation_worker_samples_without_applying_retention() {
        confirmation_worker_retention(false, true);
    }

    fn confirmation_worker_retention(supersede: bool, legacy: bool) {
        confirmation_worker_retention_with_forget(supersede, legacy, None);
    }

    fn confirmation_worker_retention_with_forget(
        supersede: bool,
        legacy: bool,
        forget_after_commit: Option<bool>,
    ) {
        let mut fx = Fixture::new();
        let file = fx.wav("named-retention.wav", &[(Some(0), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let before = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let audio = fx.lib.meeting_audio_path(&before).unwrap().unwrap();
        let model = fx.config.profile.speaker_embedding.clone();
        let speaker = fx.lib.load_meeting(&out.meeting_id).unwrap().speakers[0].id;
        let named = ops::with_index(&fx.lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &out.meeting_id,
                speaker,
                "Ari Example",
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        let input = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: speaker,
            person_id: named.person_id.clone(),
            model,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                let revision = TranscriptRevision::capture(&tx.load_meeting(&out.meeting_id)?)?;
                if legacy {
                    // Pre-assignment jobs carry the transcript but cannot authorize retention.
                    let mut payload = input.to_json();
                    payload["publication_revision"] = serde_json::json!(revision.search_only());
                    return queue.enqueue(tx, CONFIRM_KIND, &input.key(), payload);
                }
                queue.enqueue_confirmation(tx, &input.key(), input.to_json(), &revision)
            })
            .unwrap();
        fx.config.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: forget_after_commit.is_none(),
        };
        fx.config.save(fx._tmp.path()).unwrap();
        let opts = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let mut completion = None;
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &job,
            &mut |event| {
                if event.event == WorkerEventKind::JobDone {
                    completion = event.message.clone();
                }
                if (forget_after_commit == Some(false) && event.fraction == Some(0.9))
                    || (forget_after_commit == Some(true)
                        && event.event == WorkerEventKind::JobDone)
                {
                    ops::with_index(&fx.lib, |tx, index| {
                        ops::forget_person(tx, index, named.person_id.as_str())
                    })
                    .unwrap();
                }
                if supersede && event.event == WorkerEventKind::JobDone {
                    ops::with_index(&fx.lib, |tx, index| {
                        let mut meeting = tx.load_meeting(&out.meeting_id)?;
                        meeting.segments[0].text = "A later synthetic transcript.".into();
                        tx.save_meeting(&meeting)?;
                        index.upsert_meeting(tx, &meeting)
                    })
                    .unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(summary.named, std::slice::from_ref(&out.meeting_id));
        let saved = fx.lib.load_meeting(&out.meeting_id).unwrap();
        assert_eq!(
            saved.recording.unwrap().state,
            if supersede || legacy || forget_after_commit.is_some() {
                schema::RecordingState::Available
            } else {
                schema::RecordingState::Deleted
            }
        );
        if let Some(after) = forget_after_commit {
            assert!(audio.is_file());
            assert!(saved.speakers[0].person_id.is_none());
            assert_eq!(
                completion.as_deref(),
                Some(if after {
                    "1 voice samples confirmed"
                } else {
                    "skipped: the person was forgotten"
                })
            );
            return;
        }
        assert_eq!(completion.as_deref(), Some("1 voice samples confirmed"));
        let prints = fx.lib.load_voiceprints(&named.person_id).unwrap();
        assert!(
            prints
                .embeddings
                .iter()
                .any(|v| v.source.kind == VoiceprintKind::Confirmation)
        );
    }

    #[test]
    fn untimed_line_learns_only_its_speakers_turn_and_revalidates_that_range() {
        let fx = Fixture::new();
        let file = fx.wav("adjacent-speakers.wav", &[(Some(0), 3.0), (Some(1), 2.0)]);
        let mut set = models();
        set.asr = Box::new(broscribe_models::fakes::FakeAsr::new(&["Synthetic line"]));
        let meeting_id = import_file(&fx.env(), &mut set, &file, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let model = &fx.config.profile.speaker_embedding;
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        let fingerprint = ops::with_index(&fx.lib, |tx, index| {
            let mut meeting = tx.library().load_meeting(&meeting_id)?;
            let turn_owner = meeting.speakers[0].id;
            let line = &mut meeting.segments[0];
            line.speaker = Some(turn_owner);
            line.start = 0.0;
            line.end = 5.0;
            line.words.clear();
            let fingerprint = ops::segment_fingerprint(line);
            meeting.segments.truncate(1);
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)?;
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            ops::set_utterance_people(
                tx,
                index,
                &meeting_id,
                std::slice::from_ref(&fingerprint),
                Some(person.id.as_str()),
                model,
            )?;
            Ok(fingerprint)
        })
        .unwrap();
        run(&fx, &fx._tmp.path().join("cache"));
        let evidence = fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
        assert_eq!(evidence.len(), 1, "{evidence:?}");
        assert_eq!(evidence[0].source.line.as_ref(), Some(&fingerprint));
        assert_eq!(evidence[0].source.ranges, [[0.0, 3.0]]);

        // The same line remains after reanalysis, but its speaker has less
        // clean audio and can no longer support the original sample.
        fx.lib
            .write(|tx| {
                let mut meeting = tx.library().load_meeting(&meeting_id)?;
                let before = meeting.utterance_people.clone();
                let speaker = meeting.segments[0].speaker.unwrap();
                meeting.speaker_mut(speaker).unwrap().clean_speech = vec![[0.0, 2.0]];
                ops::withdraw_line_samples(tx, &before, &meeting, None).map(|_| ())
            })
            .unwrap();
        assert!(
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn line_samples_recheck_the_embedded_range_at_commit() {
        let fx = Fixture::new();
        let file = fx.wav("line-coverage-race.wav", &[(Some(0), 3.0)]);
        let meeting_id = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        let queue = Queue::open(fx.lib.root()).unwrap();
        ops::with_index(&fx.lib, |tx, index| {
            let meeting = tx.library().load_meeting(&meeting_id)?;
            let line = ops::segment_fingerprint(&meeting.segments[0]);
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            ops::set_utterance_people(
                tx,
                index,
                &meeting_id,
                &[line],
                Some(person.id.as_str()),
                &fx.config.profile.speaker_embedding,
            )?;
            Ok(())
        })
        .unwrap();
        let job = &queue.list(CONFIRM_KIND).unwrap()[0];
        let opts = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &job.id,
            &mut |event| {
                if event.event == WorkerEventKind::Progress {
                    // The worker has captured the old coverage. Publish shorter
                    // coverage with the same speaker and line before it commits.
                    fx.lib
                        .write(|tx| {
                            tx.update_meeting(&meeting_id, |meeting| {
                                meeting.speakers[0].clean_speech = vec![[0.0, 2.0]];
                                Ok(())
                            })
                        })
                        .unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(summary.done, 1, "{summary:?}");
        assert!(
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn transcript_lines_learn_clean_audio_and_undo_or_reassignment_withdraws_it() {
        let fx = Fixture::new();
        let file = fx.wav("line-confirmation.wav", &[(Some(0), 8.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let meeting_id = out.meeting_id;
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let (fingerprints, speaker, first, second) = ops::with_index(&fx.lib, |tx, index| {
            let mut meeting = tx.library().load_meeting(&meeting_id)?;
            let mut clean = meeting.segments[0].clone();
            clean.start = 0.0;
            clean.end = 3.0;
            clean.words.clear();
            clean.speech_overlap.clear();
            let speaker = clean.speaker.unwrap();
            let mut overlap = clean.clone();
            overlap.id += 1;
            overlap.start = 3.0;
            overlap.end = 6.0;
            overlap.speech_overlap = vec![[4.0, 5.0]];
            let mut short = clean.clone();
            short.id += 2;
            short.start = 6.0;
            short.end = 7.0;
            meeting.segments = vec![clean, overlap, short];
            let fingerprints = meeting
                .segments
                .iter()
                .map(ops::segment_fingerprint)
                .collect::<Vec<_>>();
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)?;
            let first = schema::Person::new(tx.library().new_person_id(), "Synthetic Iris");
            let second = schema::Person::new(tx.library().new_person_id(), "Synthetic Kai");
            for person in [&first, &second] {
                tx.save_person(person)?;
                index.upsert_person(tx, person)?;
            }
            Ok((fingerprints, speaker, first.id, second.id))
        })
        .unwrap();
        let write_lines = |person: &PersonId| {
            ops::with_index(&fx.lib, |tx, index| {
                ops::record_review_edit(tx, index, model, |tx, index| {
                    ops::set_utterance_people(
                        tx,
                        index,
                        &meeting_id,
                        &fingerprints,
                        Some(person.as_str()),
                        model,
                    )
                })
            })
            .unwrap()
            .1
            .unwrap()
        };
        let prints = |person: &PersonId| fx.lib.load_voiceprints(person).unwrap().embeddings;
        let generation = || {
            let queue = Queue::open(fx.lib.root()).unwrap();
            queue
                .get(&broscribe_core::learning::job_id(model))
                .ok()
                .as_ref()
                .and_then(broscribe_core::learning::ReidentifyInput::of)
                .map_or(0, |input| input.requested)
        };

        ops::with_index(&fx.lib, |tx, index| {
            ops::set_utterance_people(
                tx,
                index,
                &meeting_id,
                &fingerprints[2..],
                Some(first.as_str()),
                model,
            )
        })
        .unwrap();
        assert!(
            Queue::open(fx.lib.root())
                .unwrap()
                .list(CONFIRM_KIND)
                .unwrap()
                .is_empty()
        );
        ops::with_index(&fx.lib, |tx, index| {
            ops::set_utterance_people(tx, index, &meeting_id, &fingerprints[2..], None, model)
        })
        .unwrap();

        let mut edit = write_lines(&first);
        let before_samples = generation();
        run(&fx, &cache);
        assert!(generation() > before_samples);
        let evidence = prints(&first);
        assert_eq!(evidence.len(), 1, "{evidence:?}");
        assert_eq!(evidence[0].source.kind, VoiceprintKind::Confirmation);
        assert_eq!(evidence[0].source.line.as_ref(), Some(&fingerprints[0]));
        assert_eq!(evidence[0].strength, Strength::Confirmed);
        let meeting = fx.lib.load_meeting(&meeting_id).unwrap();
        assert_eq!(
            meeting.speaker(speaker).unwrap().assignment,
            Assignment::None
        );
        let pool = ops::load_person_samples(&fx.lib, model).unwrap();
        assert!(pool.for_meeting(&meeting_id).is_empty());
        assert_eq!(pool.for_meeting(&MeetingId::random())[0].person_id, first);

        let mut older = evidence[0].clone();
        older.id.push_str("-older-model");
        older.model = "earlier-model".into();
        fx.lib
            .write(|tx| tx.upsert_voiceprints(&first, vec![older]))
            .unwrap();
        let before_undo = generation();
        edit.replay(&fx.lib, false).unwrap();
        assert!(prints(&first).is_empty());
        assert!(generation() > before_undo);
        edit.replay(&fx.lib, true).unwrap();
        run(&fx, &cache);
        assert_eq!(prints(&first).len(), 1);

        let _edit_second = write_lines(&second);
        assert!(prints(&first).is_empty());
        // Clear while the replacement is queued. It must not publish samples.
        ops::with_index(&fx.lib, |tx, index| {
            ops::set_utterance_people(tx, index, &meeting_id, &fingerprints, None, model)
        })
        .unwrap();
        run(&fx, &cache);
        assert!(prints(&second).is_empty());

        let _stale_after_forget = write_lines(&second);
        ops::with_index(&fx.lib, |tx, index| {
            ops::forget_voice(tx, index, second.as_str())
        })
        .unwrap();
        run(&fx, &cache);
        assert!(prints(&second).is_empty());
    }

    #[test]
    fn recording_time_name_uses_clean_sample_worker_and_undo_withdraws_its_voice() {
        use broscribe_core::live_identity::{
            self, LiveAction, LiveAttribution, LiveOutcome, LiveRange,
        };
        let fx = Fixture::new();
        let file = fx.wav("synthetic-live-name.wav", &[(Some(0), 6.0)]);
        let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let model = fx.config.profile.speaker_embedding.clone();
        let profile = schema::Person::new(fx.lib.new_person_id(), "Synthetic Rowan");
        ops::with_index(&fx.lib, |tx, index| {
            tx.save_person(&profile)?;
            index.upsert_person(tx, &profile)?;
            let mut meeting = tx.library().load_meeting(&out.meeting_id)?;
            let base = meeting.clone();
            let mut second = meeting.segments[0].clone();
            let middle = (second.start + second.end) / 2.0;
            meeting.segments[0].end = middle;
            meeting.segments[0].words.clear();
            second.start = middle;
            second.id = 1;
            second.words.clear();
            meeting.segments.push(second);
            for segment in &meeting.segments {
                let fp = ops::segment_fingerprint(segment);
                let decision = u64::from(segment.id) + 1;
                meeting.live_attributions.push(LiveAttribution {
                    turn_id: format!("synthetic-{decision}"),
                    decision,
                    action: LiveAction::Name,
                    person_id: Some(profile.id.clone()),
                    range: LiveRange {
                        track: fp.track.clone(),
                        from_sample: (fp.start * 16_000.0) as u64,
                        to_sample: (fp.end * 16_000.0) as u64,
                        from: None,
                        to: None,
                    },
                    from_s: Some(fp.start),
                    to_s: Some(fp.end),
                    supported: vec![[fp.start, fp.end]],
                    outcome: LiveOutcome::Applied,
                    at: schema::now(),
                    user_override: false,
                    forget_fence: None,
                });
                meeting.utterance_people.push(schema::UtterancePerson {
                    track: fp.track,
                    start: fp.start,
                    end: fp.end,
                    text_sha256: fp.text_sha256,
                    person_id: profile.id.clone(),
                    at: schema::now(),
                    live_decision: Some(decision),
                });
            }
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            assert_eq!(live_identity::speaker_namings(&meeting).len(), 1);
            ops::sync_live_promotions(tx, Some(&base), &meeting, &model)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let (_summary, events) = run(&fx, &fx._tmp.path().join("cache"));
        assert!(
            events
                .iter()
                .any(|event| event.event == WorkerEventKind::JobDone
                    && event.kind.as_deref() == Some(CONFIRM_KIND))
        );
        let prints = fx.lib.load_voiceprints(&profile.id).unwrap();
        assert!(!prints.embeddings.is_empty());
        assert!(prints.embeddings.iter().all(|print| print.source.kind
            == VoiceprintKind::LiveConfirmation
            && print.strength == Strength::Confirmed));
        let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let naming = &live_identity::speaker_namings(&meeting)[0];
        ops::with_index(&fx.lib, |tx, index| {
            ops::undo_live_promotion(tx, index, &meeting.id, naming)
        })
        .unwrap();
        run(&fx, &fx._tmp.path().join("cache"));
        assert!(
            fx.lib
                .load_voiceprints(&profile.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
        let saved = fx.lib.load_meeting(&meeting.id).unwrap();
        assert!(live_identity::speaker_namings(&saved).is_empty());
        assert_eq!(saved.utterance_people.len(), 2);
    }
}

#[cfg(test)]
mod record_worker_tests {
    use super::*;
    use crate::testutil::Fixture;
    use broscribe_capture::journal::{JournalWriter, SessionMeta, Track};
    use broscribe_core::maintenance::{ModeLease, PROFILE_MARKER};
    use broscribe_models::fakes::{FakeModelProvider, sine};
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::Ordering::SeqCst;

    fn profile_lease(fx: &Fixture, profile: &Path) -> Arc<ModeLease> {
        Arc::new(
            ModeLease::acquire_with_claims(
                profile,
                std::time::Duration::ZERO,
                Some(&fx._tmp.path().join("claims")),
            )
            .unwrap(),
        )
    }

    fn run_profile_job(fx: &Fixture, profile: &Path, id: &JobId) -> WorkerSummary {
        let admission = profile_lease(fx, profile);
        let cache = broscribe_core::fsutil::stable_path(
            &broscribe_core::maintenance::profile_storage(profile, &profile.join("cache")),
        );
        let lib = fx
            .lib
            .clone()
            .with_mode_lease(admission)
            .unwrap()
            .with_playback_cache(&cache);
        let options = WorkerOptions::new(
            cache,
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            profile.to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let env = Env {
            lib: &lib,
            ..fx.env()
        };
        work_job(
            &env,
            &FakeModelProvider::default(),
            &options,
            id,
            &mut |_| {},
        )
        .unwrap()
    }

    fn move_and_copy_profile(fx: &Fixture, original: &Path) -> (PathBuf, PathBuf) {
        let copy = fx._tmp.path().join("copy");
        fs::create_dir(&copy).unwrap();
        fs::copy(original.join(PROFILE_MARKER), copy.join(PROFILE_MARKER)).unwrap();
        drop(profile_lease(fx, &copy));
        let intermediate = fx._tmp.path().join("intermediate");
        fs::rename(original, &intermediate).unwrap();
        drop(profile_lease(fx, &intermediate));
        let moved = fx._tmp.path().join("moved");
        fs::rename(intermediate, &moved).unwrap();
        drop(profile_lease(fx, &moved));
        (moved, copy)
    }

    #[test]
    fn r42_moved_profile_runs_provisional_and_final_recording_jobs() {
        let mut fx = Fixture::new();
        fx.chain = broscribe_platform::DecoderChain::new(vec![Box::new(
            broscribe_platform::encoder::FakeEncodedDecoder,
        )]);
        let original = fx._tmp.path().canonicalize().unwrap().join("original");
        let lib = fx
            .lib
            .clone()
            .with_mode_lease(profile_lease(&fx, &original))
            .unwrap();
        let session = "synthetic-session";
        let mut writer = JournalWriter::create(
            &original.join("journal"),
            session,
            SessionMeta {
                library_root: Some(lib.root().canonicalize().unwrap()),
                setup: Some("headphones".into()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        writer.begin_segment(Track::Mic, 0, None, 16000, 0).unwrap();
        writer
            .append(Track::Mic, 0, &sine(200.0, 2.0, 0.2))
            .unwrap();
        let journal_dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let enqueue = |kind, key, cutoff| {
            lib.write(|tx| {
                queue.enqueue(
                    tx,
                    kind,
                    key,
                    serde_json::to_value(RecordInput {
                        session_id: session.into(),
                        journal_dir: journal_dir.clone(),
                        cutoff,
                    })
                    .unwrap(),
                )
            })
            .unwrap()
        };
        let provisional = enqueue(
            PROVISIONAL_KIND,
            "synthetic-session@mic0",
            Some(broscribe_ipc::ChunkCutoff {
                chunks: BTreeMap::from([(broscribe_ipc::Track::Mic, 0)]),
                recording_s: 2.0,
            }),
        );
        let final_job = enqueue(broscribe_core::queue::RECORD_FINAL_KIND, session, None);
        drop(lib);
        let (moved, copy) = move_and_copy_profile(&fx, &original);
        for id in [&provisional, &final_job] {
            assert_eq!(run_profile_job(&fx, &copy, id).done, 0);
            assert_eq!(queue.get(id).unwrap().state, JobState::Queued);
        }
        let draft = run_profile_job(&fx, &moved, &provisional);
        let summary = run_profile_job(&fx, &moved, &final_job);
        assert_eq!(
            (draft.done, summary.done),
            (1, 1),
            "{:?}",
            queue.get(&final_job).unwrap().error
        );
        let meeting = fx.lib.load_meeting(&summary.imported[0]).unwrap();
        assert_eq!(meeting.processing.status, schema::ProcessingStatus::Done);
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
        for id in [&provisional, &final_job] {
            assert_eq!(
                queue.get(id).unwrap().recording_journal(session),
                Some(journal_dir.as_path())
            );
        }
    }

    #[test]
    fn final_recording_completion_removes_superseded_failed_provisional_job() {
        let mut fx = Fixture::new();
        fx.chain = broscribe_platform::DecoderChain::new(vec![Box::new(
            broscribe_platform::encoder::FakeEncodedDecoder,
        )]);
        let session = "s-20260109-120000-cafe";
        let journal_root = fx._tmp.path().join("journal");
        let mut writer = JournalWriter::create(
            &journal_root,
            session,
            SessionMeta {
                library_root: Some(fx.lib.root().canonicalize().unwrap()),
                setup: Some("headphones".into()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        writer.begin_segment(Track::Mic, 0, None, 16000, 0).unwrap();
        writer
            .append(Track::Mic, 0, &sine(200.0, 2.0, 0.2))
            .unwrap();
        let journal_dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let (provisional, final_job) = fx
            .lib
            .write(|tx| {
                let provisional = queue.enqueue(
                    tx,
                    PROVISIONAL_KIND,
                    &format!("{session}@mic0"),
                    serde_json::to_value(RecordInput {
                        session_id: session.into(),
                        journal_dir: journal_dir.clone(),
                        cutoff: Some(broscribe_ipc::ChunkCutoff {
                            chunks: BTreeMap::from([(broscribe_ipc::Track::Mic, 0)]),
                            recording_s: 2.0,
                        }),
                    })
                    .unwrap(),
                )?;
                let final_job = queue.enqueue(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    session,
                    serde_json::to_value(RecordInput {
                        session_id: session.into(),
                        journal_dir: journal_dir.clone(),
                        cutoff: None,
                    })
                    .unwrap(),
                )?;
                Ok((provisional, final_job))
            })
            .unwrap();

        let lease = queue
            .claim(&fx.lib, &provisional, &fx.probe)
            .unwrap()
            .unwrap();
        lease
            .fail_terminal(&fx.lib, "worker exited without completing the job")
            .unwrap();
        lease.release(&fx.lib).unwrap();
        assert!(queue.job_dir(&provisional).exists());

        let options = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &options,
            &final_job,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(summary.done, 1);
        assert_eq!(queue.get(&final_job).unwrap().state, JobState::Done);
        assert!(
            !queue.job_dir(&provisional).exists(),
            "completing record-final should clean up superseded failed record-provisional"
        );
    }

    /// The fake models with a [`crate::testutil::PacedAsr`].
    struct Paced<'a>(&'a Library, &'a [Option<f64>]);

    impl ModelProvider for Paced<'_> {
        fn load(&self, profile: &broscribe_core::config::Profile) -> Result<ModelSet> {
            let mut models = FakeModelProvider::default().load(profile)?;
            models.asr = crate::testutil::paced(self.0, self.1);
            Ok(models)
        }
        fn load_vad(&self, model: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
            FakeModelProvider::default().load_vad(model)
        }
        fn load_asr(&self, model: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
            FakeModelProvider::default().load_asr(model)
        }
        fn load_embedder(
            &self,
            model: &str,
        ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
            FakeModelProvider::default().load_embedder(model)
        }
    }

    #[test]
    fn recording_import_and_reprocessing_report_their_recognised_speech() {
        let mut fx = Fixture::new();
        fx.chain = broscribe_platform::DecoderChain::new(vec![
            Box::new(broscribe_platform::encoder::FakeEncodedDecoder),
            Box::new(broscribe_platform::symphonia_decoder::SymphoniaDecoder::new()),
        ]);
        let options = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let queue = Queue::open(fx.lib.root()).unwrap();
        let _beats = crate::testutil::FastHeartbeats::start();
        // What the queue stores before each piece, and what the worker tells.
        let run = |kind: &str, key: &str, input: serde_json::Value, script: &[Option<f64>]| {
            let id = fx
                .lib
                .write(|tx| queue.enqueue(tx, kind, key, input))
                .unwrap();
            let mut told = Vec::new();
            let summary = work_job(
                &fx.env(),
                &Paced(&fx.lib, script),
                &options,
                &id,
                &mut |event| match event.event {
                    WorkerEventKind::JobStarted => assert_eq!(event.fraction, None),
                    WorkerEventKind::Progress => told.extend(event.fraction.map(Some)),
                    WorkerEventKind::JobFailed => eprintln!("{event:?}"),
                    _ => {}
                },
            )
            .unwrap();
            assert_eq!(summary.done, 1);
            // The run may end before a heartbeat stores its last percent.
            told.retain(|fraction| *fraction != Some(0.9));
            let mut stored: Vec<_> = script.iter().copied().filter(Option::is_some).collect();
            stored.dedup();
            assert_eq!(told, stored);
            summary.imported[0].clone()
        };

        let speech = [(Some(0), 2.0), (None, 2.0), (Some(0), 2.0)];
        let path = fx.wav("progress.wav", &speech);
        let half = [None, Some(0.45)];
        let meeting = run(
            IMPORT_KIND,
            &crate::audio::file_sha256(&path).unwrap().0,
            serde_json::json!({ "path": path, "handling": "copy" }),
            &half,
        );
        run(
            REPROCESS_KIND,
            meeting.as_str(),
            serde_json::json!({ "meeting_id": meeting }),
            &half,
        );
        // An import without a worker, as the app runs it.
        let mut models = crate::testutil::models();
        models.asr = crate::testutil::paced(&fx.lib, &half);
        crate::import::import_file(
            &fx.env(),
            &mut models,
            &fx.wav("direct.wav", &[(Some(1), 2.0), (None, 2.0), (Some(1), 2.0)]),
            &crate::import::ImportOptions::default(),
        )
        .unwrap();

        // The number starts when both tracks are measured, with what is done.
        let silence = [(None, 6.0)];
        for (session, mic, expected) in [
            ("s-20260109-120000-beef", &silence[..], &half[..]),
            (
                "s-20260109-130000-beef",
                &speech[..],
                &[None, None, Some(0.45), Some(0.67)][..],
            ),
        ] {
            let mut writer = JournalWriter::create(
                &fx._tmp.path().join("journal"),
                session,
                SessionMeta {
                    library_root: Some(fx.lib.root().canonicalize().unwrap()),
                    setup: Some("headphones".into()),
                    ..Default::default()
                },
                2.0,
                std::process::id(),
            )
            .unwrap();
            for (track, turns) in [(Track::Mic, mic), (Track::System, &speech[..])] {
                writer.begin_segment(track, 0, None, 16000, 0).unwrap();
                writer
                    .append(track, 0, &crate::testutil::conversation(turns))
                    .unwrap();
            }
            let journal_dir = writer.dir().to_owned();
            writer.finish(6_000_000_000, "user").unwrap();
            run(
                FINALIZE_KIND,
                session,
                serde_json::to_value(RecordInput {
                    session_id: session.into(),
                    journal_dir,
                    cutoff: None,
                })
                .unwrap(),
                expected,
            );
        }
    }

    #[test]
    fn r42_moved_profile_prepares_its_playback_cache() {
        let fx = Fixture::new();
        let meeting = crate::import::import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &fx.wav("playback.wav", &[(Some(0), 2.0)]),
            &crate::import::ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let hash = fx
            .lib
            .load_meeting(&meeting)
            .unwrap()
            .recording
            .unwrap()
            .sha256;
        let original = fx._tmp.path().canonicalize().unwrap().join("original");
        let lib = fx
            .lib
            .clone()
            .with_mode_lease(profile_lease(&fx, &original))
            .unwrap()
            .with_playback_cache(&original.join("cache"));
        let job = broscribe_core::ops::enqueue_playback_cache(&lib, &meeting, &hash).unwrap();
        drop(lib);
        let (moved, copy) = move_and_copy_profile(&fx, &original);
        assert_eq!(run_profile_job(&fx, &copy, &job).done, 0);
        let queue = Queue::open(fx.lib.root()).unwrap();
        assert_eq!(queue.get(&job).unwrap().state, JobState::Queued);
        assert_eq!(run_profile_job(&fx, &moved, &job).done, 1);
        let cache = ready_playback_cache(&fx.lib, &moved.join("cache"), &meeting, &hash)
            .unwrap()
            .unwrap();
        assert_eq!(&fs::read(cache).unwrap()[..4], b"RIFF");
        assert!(!original.exists());
    }

    #[test]
    fn worker_dispatches_canonical_provisional_job_without_final_completion() {
        let fixture = Fixture::new();
        let mut writer = JournalWriter::create(
            &fixture._tmp.path().join("journal"),
            "worker-session",
            SessionMeta {
                library_root: Some(fixture.lib.root().canonicalize().unwrap()),
                setup: Some("headphones".into()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        for track in Track::ALL {
            writer.begin_segment(track, 0, None, 16000, 0).unwrap();
            writer.append(track, 0, &sine(200.0, 2.0, 0.2)).unwrap();
        }
        let input = broscribe_ipc::RecordJobInput {
            session_id: "worker-session".into(),
            journal_dir: writer.dir().to_owned(),
            cutoff: Some(broscribe_ipc::ChunkCutoff {
                chunks: BTreeMap::from([
                    (broscribe_ipc::Track::Mic, 0),
                    (broscribe_ipc::Track::System, 0),
                ]),
                recording_s: 2.0,
            }),
        };
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let id = fixture
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    PROVISIONAL_KIND,
                    "worker-session@mic0.system0",
                    serde_json::to_value(&input).unwrap(),
                )
            })
            .unwrap();
        let options = WorkerOptions::new(
            fixture._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fixture._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let mut events = Vec::new();
        let summary = work_job(
            &fixture.env(),
            &FakeModelProvider::default(),
            &options,
            &id,
            &mut |event| events.push(event.clone()),
        )
        .unwrap();
        assert_eq!(summary.done, 1, "{events:?}");
        assert!(summary.imported.is_empty());
        assert!(writer.dir().exists());
        let dirs = fixture.lib.list_meeting_dirs().unwrap();
        assert_eq!(dirs.len(), 1);
        assert_eq!(
            fixture
                .lib
                .load_meeting_at(&dirs[0])
                .unwrap()
                .processing
                .status,
            schema::ProcessingStatus::Provisional
        );
        assert_eq!(queue.get(&id).unwrap().state, JobState::Done);
    }

    /// A stopped recording of synthetic tones with its draft and final jobs.
    fn stopped_recording(fx: &mut Fixture, session: &str) -> [JobId; 2] {
        fx.chain = broscribe_platform::DecoderChain::new(vec![Box::new(
            broscribe_platform::encoder::FakeEncodedDecoder,
        )]);
        let meta = SessionMeta {
            library_root: Some(fx.lib.root().canonicalize().unwrap()),
            setup: Some("headphones".into()),
            ..Default::default()
        };
        let journal = fx._tmp.path().join("journal");
        let mut writer =
            JournalWriter::create(&journal, session, meta, 2.0, std::process::id()).unwrap();
        for track in Track::ALL {
            writer.begin_segment(track, 0, None, 16000, 0).unwrap();
            writer.append(track, 0, &sine(200.0, 2.0, 0.2)).unwrap();
        }
        let journal_dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let cutoff = broscribe_ipc::ChunkCutoff {
            chunks: BTreeMap::from([
                (broscribe_ipc::Track::Mic, 0),
                (broscribe_ipc::Track::System, 0),
            ]),
            recording_s: 2.0,
        };
        let input = |cutoff| {
            serde_json::to_value(RecordInput {
                session_id: session.into(),
                journal_dir: journal_dir.clone(),
                cutoff,
            })
            .unwrap()
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| {
                let draft_key = RecordInput::provisional_key(session, &cutoff);
                Ok([
                    queue.enqueue(
                        tx,
                        PROVISIONAL_KIND,
                        &draft_key,
                        input(Some(cutoff.clone())),
                    )?,
                    queue.enqueue(tx, FINALIZE_KIND, session, input(None))?,
                ])
            })
            .unwrap()
    }

    /// Recorded meetings are summarized through one consented loopback server,
    /// and a template follows each summary.
    fn recorded_summaries(base_url: String) -> (Fixture, WorkerOptions) {
        let mut fx = Fixture::new();
        fx.config.providers.insert(
            "openai-http".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some(base_url),
                ..Default::default()
            },
        );
        fx.config.templates.auto = vec!["bant".into()];
        fx.config.auto_enrich = broscribe_core::config::AutoEnrich::Off;
        fx.config.save(fx._tmp.path()).unwrap();
        switch_recorded(fx._tmp.path(), &[true]);
        fx.config = broscribe_core::config::Config::load(fx._tmp.path()).unwrap();
        let opts = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        (fx, opts)
    }

    fn run_one(fx: &Fixture, opts: &WorkerOptions, id: &JobId) -> WorkerSummary {
        work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            opts,
            id,
            &mut |_| {},
        )
        .unwrap()
    }

    fn summary_reply() -> serde_json::Value {
        serde_json::json!({
            "summary": "Synthetic tones.", "topics": [], "keywords": [], "tags": [],
            "decisions": [], "actions": []
        })
    }

    /// The setting is off by default and in every file v0.6.0 wrote. Then
    /// nothing is queued or sent for a recording, even while single imports
    /// are summarized. On, the final transcript is sent once, its automatic
    /// templates follow, and a provider that fails costs the recording nothing.
    #[test]
    fn recorded_meetings_are_sent_only_after_the_user_turns_that_on() {
        for (recorded, answers) in [(false, false), (true, true), (true, false)] {
            let (url, calls) = crate::enrich::tests::serve_chat_counted(&summary_reply());
            let dead = "http://127.0.0.1:9/v1".to_owned();
            let (mut fx, opts) = recorded_summaries(if recorded && !answers { dead } else { url });
            if !recorded {
                fx.config.auto_enrich = broscribe_core::config::AutoEnrich::New;
                fx.config.approve_recorded(None);
                fx.config.save(fx._tmp.path()).unwrap();
            }
            let saved =
                fs::read_to_string(broscribe_core::config::Config::path(fx._tmp.path())).unwrap();
            assert_eq!(saved.contains("auto_enrich_recorded"), recorded);

            let [draft, last] = stopped_recording(&mut fx, "s-20260109-120000-cafe");
            let queue = Queue::open(fx.lib.root()).unwrap();
            assert_eq!(run_one(&fx, &opts, &draft).done, 1);
            assert!(queue.list(ENRICH_KIND).unwrap().is_empty(), "a draft");
            let saved = run_one(&fx, &opts, &last);
            assert_eq!((saved.done, saved.failed), (1, 0));
            let jobs = queue.list(ENRICH_KIND).unwrap();
            assert_eq!(jobs.len(), usize::from(recorded));
            if let [job] = &jobs[..] {
                assert_eq!(job.input["auto"], true);
                assert_eq!(run_one(&fx, &opts, &job.id).done, usize::from(answers));
                let templates = queue.list(TEMPLATE_KIND).unwrap();
                assert_eq!(templates.len(), usize::from(answers));
                assert!(templates.iter().all(|job| job.input["auto"] == true));
            } else {
                super::tests::run(&fx, &opts.cache_dir);
            }
            assert_eq!(calls.load(SeqCst), usize::from(answers));
            let meeting = fx.lib.load_meeting(&saved.imported[0]).unwrap();
            assert_eq!(meeting.processing.status, schema::ProcessingStatus::Done);
            assert!(meeting.recording.is_some() && !meeting.segments.is_empty());
            assert_eq!(meeting.enrichment.is_some(), answers);
        }
    }

    /// Switching off withdraws a summary and a template that wait, also when
    /// it is on again before the worker takes them. What counts is the file
    /// when the transcript is saved, not the one the worker started with.
    #[test]
    fn switching_recorded_summaries_off_withdraws_what_waits_for_good() {
        use broscribe_core::config::Config;
        let (url, calls) = crate::enrich::tests::serve_chat_counted(&summary_reply());
        let (mut fx, opts) = recorded_summaries(url);
        let [_, last] = stopped_recording(&mut fx, "s-20260109-120000-cafe");
        let dir = fx._tmp.path();
        let switch = |on| {
            switch_recorded(dir, &[on]);
            Config::load(dir).unwrap()
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        let waiting = |kind| {
            let jobs = queue.list(kind).unwrap();
            assert_eq!(jobs.len(), 1, "{kind}");
            jobs.into_iter().next().unwrap()
        };

        switch(false);
        let saved = run_one(&fx, &opts, &last);
        assert!(queue.list(ENRICH_KIND).unwrap().is_empty(), "off meanwhile");

        let id = &saved.imported[0];
        let revision = TranscriptRevision::capture(&fx.lib.load_meeting(id).unwrap()).unwrap();
        let summarize = || {
            let approval = automatic_confirmation(dir, schema::Source::Recording);
            queue_auto_enrich(&fx.env(), &revision, approval).unwrap()
        };
        switch(true);
        assert!(summarize());
        switch(false);
        assert!(!summarize());
        let config = switch(true);
        // v0.6.0 compares the whole confirmation with the provider's alone.
        let registry = broscribe_models::llm::ProviderRegistry::load(dir).unwrap();
        let (_, provider) = crate::enrich::llm_confirmation(&config, &registry, None).unwrap();
        let refused_before = |job: &Job| job.input["provider_confirmation"] != provider.as_str();
        let job = waiting(ENRICH_KIND);
        assert!(refused_before(&job));
        assert_eq!(run_one(&fx, &opts, &job.id).done, 1);
        assert_eq!(calls.load(SeqCst), 0, "the summary was withdrawn");

        // One queued under the new opt-in runs, also where a withdrawn one waits.
        assert!(summarize());
        switch(false);
        switch(true);
        assert!(summarize());
        assert_eq!(run_one(&fx, &opts, &waiting(ENRICH_KIND).id).done, 1);
        assert_eq!(calls.load(SeqCst), 1);

        let template = waiting(TEMPLATE_KIND);
        assert!(refused_before(&template));
        switch(false);
        switch(true);
        assert_eq!(run_one(&fx, &opts, &template.id).done, 1);
        assert_eq!(calls.load(SeqCst), 1, "the template was withdrawn");
        let meeting = fx.lib.load_meeting(id).unwrap();
        assert!(meeting.enrichment.is_some() && meeting.template_results.is_empty());
    }

    /// Switches summaries of recorded meetings in the settings on disk, on
    /// for the providers of now.
    fn switch_recorded(dir: &Path, states: &[bool]) {
        let registry = broscribe_models::llm::ProviderRegistry::load(dir).unwrap();
        for on in states {
            broscribe_core::config::Config::update(dir, |config| {
                let to = crate::enrich::recorded_recipients(config, &registry)?;
                config.approve_recorded(on.then_some(&to));
                Ok(())
            })
            .unwrap();
        }
    }

    /// What counts is the approval while the transcript was saved. Switched on
    /// before its summary is queued, also off and on again, is for later ones.
    #[test]
    fn a_switch_after_the_save_never_sends_that_recording() {
        for (at_save, after) in [
            (false, vec![true]),
            (true, vec![false, true]),
            (true, vec![]),
        ] {
            let (url, calls) = crate::enrich::tests::serve_chat_counted(&summary_reply());
            let (mut fx, opts) = recorded_summaries(url);
            fx.config.templates.auto.clear();
            fx.config.save(fx._tmp.path()).unwrap();
            switch_recorded(fx._tmp.path(), &[at_save]);
            let [_, last] = stopped_recording(&mut fx, "s-20260109-120000-cafe");
            let dir = fx._tmp.path().to_owned();
            let sent = usize::from(after.is_empty());
            AFTER_SAVE.set(Some(Box::new(move || switch_recorded(&dir, &after))));
            assert_eq!(run_one(&fx, &opts, &last).done, 1);
            assert!(AFTER_SAVE.take().is_none(), "the pause was reached");
            super::tests::run(&fx, &opts.cache_dir);
            assert_eq!(calls.load(SeqCst), sent, "on at the save: {at_save}");
        }
    }

    /// Off and on again while a summary runs stops it before its next request.
    #[test]
    fn a_switch_during_a_summary_stops_its_next_request() {
        let dir = Arc::new(std::sync::Mutex::new(std::path::PathBuf::new()));
        let at = dir.clone();
        // Without a summary the reply is refused and would be asked for again.
        let (url, calls) =
            crate::enrich::tests::serve_chat_with(&serde_json::json!({}), move || {
                switch_recorded(&at.lock().unwrap(), &[false, true]);
            });
        let (mut fx, opts) = recorded_summaries(url);
        *dir.lock().unwrap() = fx._tmp.path().to_owned();
        let [_, last] = stopped_recording(&mut fx, "s-20260109-120000-cafe");
        let saved = run_one(&fx, &opts, &last);
        let job = Queue::open(fx.lib.root())
            .unwrap()
            .list(ENRICH_KIND)
            .unwrap();
        assert_eq!(run_one(&fx, &opts, &job[0].id).failed, 1);
        assert_eq!(calls.load(SeqCst), 1);
        let meeting = fx.lib.load_meeting(&saved.imported[0]).unwrap();
        assert!(meeting.enrichment.is_none());
    }

    #[test]
    fn daemon_final_job_applies_retention_after_recording_completion() {
        let mut fx = Fixture::new();
        fx.chain = broscribe_platform::DecoderChain::new(vec![Box::new(
            broscribe_platform::encoder::FakeEncodedDecoder,
        )]);
        fx.config.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(fx._tmp.path()).unwrap();
        let mut writer = JournalWriter::create(
            &fx._tmp.path().join("journal"),
            "final-worker",
            SessionMeta {
                library_root: Some(fx.lib.root().canonicalize().unwrap()),
                setup: Some("headphones".into()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        for track in Track::ALL {
            writer.begin_segment(track, 0, None, 16000, 0).unwrap();
            writer.append(track, 0, &sine(200.0, 2.0, 0.2)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = broscribe_ipc::RecordJobInput {
            session_id: "final-worker".into(),
            journal_dir: dir.clone(),
            cutoff: None,
        };
        use broscribe_core::ledger::{Kind, Owner, Store};
        Store::journal(dir.parent().unwrap(), fx.lib.root())
            .record(
                &Owner::Session(input.session_id.clone()),
                &dir,
                Kind::Journal,
            )
            .unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    "final-worker",
                    serde_json::to_value(&input).unwrap(),
                )
            })
            .unwrap();
        let opts = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &id,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(summary.done, 1);
        assert_eq!(summary.imported.len(), 1);
        let meeting = fx.lib.load_meeting(&summary.imported[0]).unwrap();
        assert_eq!(meeting.processing.status, schema::ProcessingStatus::Done);
        assert_eq!(
            meeting.recording.unwrap().state,
            schema::RecordingState::Deleted
        );
        assert!(!dir.exists());
    }

    #[test]
    fn empty_final_job_keeps_an_unlisted_journal_without_publishing_a_meeting() {
        let mut fx = Fixture::new();
        fx.config.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        fx.config.save(fx._tmp.path()).unwrap();
        let writer = JournalWriter::create(
            &fx._tmp.path().join("journal"),
            "empty-worker",
            SessionMeta {
                library_root: Some(fx.lib.root().canonicalize().unwrap()),
                setup: Some("headphones".into()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        let dir = writer.dir().to_owned();
        writer.finish(0, "user").unwrap();
        let input = broscribe_ipc::RecordJobInput {
            session_id: "empty-worker".into(),
            journal_dir: dir.clone(),
            cutoff: None,
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    "empty-worker",
                    serde_json::to_value(&input).unwrap(),
                )
            })
            .unwrap();
        let opts = WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &opts,
            &id,
            &mut |event| events.push(event.clone()),
        )
        .unwrap();
        assert_eq!(summary.done, 1);
        assert!(summary.imported.is_empty());
        assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
        assert!(broscribe_core::lifecycle::retained_journal_is_finished(&dir).unwrap());
        assert!(
            events
                .iter()
                .any(|e| e.message.as_deref() == Some("No audio to transcribe."))
        );
    }
}

#[cfg(test)]
mod follow_up_tests {
    use broscribe_core::config::{ProviderConfig, Retention};
    use broscribe_models::fakes::FakeModelProvider;
    use broscribe_platform::fakes::FakeProcessProbe;

    use super::*;
    use crate::import::{ImportOptions, import_file};
    use crate::testutil::{Fixture, models};

    fn options(fx: &Fixture) -> WorkerOptions {
        WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        )
    }

    fn run_job(fx: &Fixture, id: &JobId) -> (WorkerSummary, Vec<WorkerEvent>) {
        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &options(fx),
            id,
            &mut |e| events.push(e.clone()),
        )
        .unwrap();
        (summary, events)
    }

    /// A queued import of `file`, as an interrupted import leaves it.
    fn queued_import(fx: &Fixture, file: &Path, extra: serde_json::Value) -> JobId {
        let (sha, _) = crate::audio::file_sha256(file).unwrap();
        let mut input = serde_json::json!({"path": file, "handling": "copy"});
        if let (Some(input), Some(extra)) = (input.as_object_mut(), extra.as_object()) {
            input.extend(extra.clone());
        }
        let queue = Queue::open(fx.lib.root()).unwrap();
        fx.lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, input))
            .unwrap()
    }

    #[derive(Default)]
    struct SpeechOnly(std::sync::atomic::AtomicUsize);

    impl ModelProvider for SpeechOnly {
        fn load(&self, _: &broscribe_core::config::Profile) -> Result<ModelSet> {
            panic!("Other audio must not load meeting models")
        }

        fn load_speech(&self, profile: &broscribe_core::config::Profile) -> Result<SpeechModels> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            FakeModelProvider::default().load_speech(profile)
        }

        fn load_vad(&self, _: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
            unreachable!()
        }

        fn load_asr(&self, _: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
            unreachable!()
        }

        fn load_embedder(
            &self,
            _: &str,
        ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
            panic!("Other audio must not load a speaker embedder")
        }
    }

    #[test]
    fn prepared_moves_recover_without_retranscribing_or_enriching_other_audio() {
        use crate::import::{
            ImportOptions, MOVE_FAIL_AT, MOVE_JOURNAL, MoveStep, save_transcript,
            transcribe_file_ephemeral,
        };
        use broscribe_core::queue::JOB_JSON;
        use std::sync::atomic::Ordering;

        for kind in broscribe_core::queue::IMPORT_KINDS {
            assert!(WORKER_KINDS.contains(&kind));
        }
        for step in [MoveStep::Verified, MoveStep::Committed] {
            let mut fx = Fixture::new();
            fx.config.providers.insert(
                "openai-http".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some(schema::now()),
                    model: Some("synthetic-model".into()),
                    base_url: Some("http://127.0.0.1:9/v1".into()),
                    ..Default::default()
                },
            );
            let _search = remote_search(&mut fx);
            let import = ImportOptions {
                kind: schema::ImportKind::OtherAudio,
                handling: Some(schema::Handling::Move),
                ..Default::default()
            };
            let source = fx.wav("prepared.wav", &[(Some(0), 2.0)]);
            let original = std::fs::read(&source).unwrap();
            let provider = SpeechOnly::default();
            let prepared =
                transcribe_file_ephemeral(&fx.config, &fx.chain, &provider, &source, &import)
                    .unwrap();
            MOVE_FAIL_AT.set(Some(step));
            let err = save_transcript(
                &fx.env(),
                &provider,
                &source,
                &import,
                prepared,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(err.to_string().contains("failpoint"), "{err}");

            let queue = Queue::open(fx.lib.root()).unwrap();
            let mut job = queue.list(IMPORT_OTHER_AUDIO_KIND).unwrap().pop().unwrap();
            assert!(job.is_prepared_import());
            assert!(!runnable(&queue, &job, &fx.probe));
            let journal = queue.job_dir(&job.id).join(MOVE_JOURNAL);
            let record = queue.job_dir(&job.id).join(JOB_JSON);
            let lease = queue
                .claim_move_recovery(&fx.lib, &job.id, &fx.probe)
                .unwrap()
                .unwrap();
            lease
                .defer_move_recovery(&fx.lib, "synthetic backoff")
                .unwrap();
            lease.release(&fx.lib).unwrap();
            let opts = options(&fx);
            let run = || work_queue(&fx.env(), &provider, &opts, &mut |_| {}).unwrap();
            assert_eq!(run(), WorkerSummary::default());
            assert!(journal.is_file());

            // A different file can be transcribed during the backoff. It
            // must neither settle this Move early nor schedule a summary.
            let other = fx.wav("other.wav", &[(Some(1), 2.0)]);
            let (sha, _) = crate::audio::file_sha256(&other).unwrap();
            fx.lib
                .write(|tx| {
                    let input = serde_json::json!({
                        "path": other, "handling": "copy", "import_kind": "other_audio"
                    });
                    queue.enqueue(tx, IMPORT_OTHER_AUDIO_KIND, &sha, input)
                })
                .unwrap();
            let mixed = run();
            assert_eq!((mixed.done, mixed.failed), (1, 0), "{mixed:?}");
            assert_eq!(mixed.search.len(), 1);
            assert_eq!(
                mixed.search[0].confirmation,
                crate::vectors::search_confirmation(&fx.config, &opts.data_dir).unwrap()
            );
            assert_eq!(provider.0.load(Ordering::Relaxed), 2);
            assert!(journal.is_file());
            assert!(queue.list(ENRICH_KIND).unwrap().is_empty());

            // The import's own retry is exhausted. An idle queue still
            // settles the Move, without running a recognizer.
            job = queue.get(&job.id).unwrap();
            job.not_before = Some(schema::now() - chrono::TimeDelta::seconds(1));
            job.attempts = MAX_ATTEMPTS;
            fsutil::write_json_atomic(&record, &job).unwrap();
            let mut events = Vec::new();
            let settled = work_queue(&fx.env(), &provider, &opts, &mut |event| {
                events.push(event.clone());
            })
            .unwrap();
            assert!(!journal.exists());
            assert_eq!(provider.0.load(Ordering::Relaxed), 2);
            assert_eq!(settled.failed, 0);
            assert!(queue.list(ENRICH_KIND).unwrap().is_empty());
            let done = events
                .iter()
                .find(|event| event.event == WorkerEventKind::JobDone);
            if step == MoveStep::Committed {
                assert_eq!(settled.imported.len(), 1);
                let done = done.unwrap();
                assert_eq!(done.job_id.as_deref(), Some(job.id.as_str()));
                assert_eq!(done.kind.as_deref(), Some(IMPORT_OTHER_AUDIO_KIND));
                assert_eq!(done.meeting_id.as_ref(), settled.imported.first());
                assert_eq!(settled.search.len(), 1);
                assert!(settled.search[0].confirmation.is_empty());
                assert_eq!(
                    fx.lib
                        .load_meeting(&settled.imported[0])
                        .unwrap()
                        .import_kind,
                    schema::ImportKind::OtherAudio
                );
                assert!(!source.exists());
            } else {
                assert!(done.is_none());
                assert!(settled.imported.is_empty());
                assert_eq!(std::fs::read(&source).unwrap(), original);
                let rolled_back = queue.get(&job.id).unwrap();
                assert!(!rolled_back.is_claimable());
                assert!(rolled_back.not_before.is_none());
            }
            assert_eq!(run(), WorkerSummary::default());
        }
    }

    fn remote_search(fx: &mut Fixture) -> std::net::TcpListener {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let id = "openai-embeddings";
        fx.config.profile.text_embedding = id.into();
        fx.config.providers.insert(
            id.into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(schema::now()),
                base_url: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
                model: Some("synthetic-search".into()),
                ..Default::default()
            },
        );
        fx.config.save(fx._tmp.path()).unwrap();
        listener
    }

    fn assert_no_outbound(listener: &std::net::TcpListener) {
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn draining_the_queue_cannot_send_a_newer_local_revision_as_an_import_follow_up() {
        use broscribe_core::config::Profile;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ChangingAnalysis(AtomicUsize);

        impl ModelProvider for ChangingAnalysis {
            fn load(&self, profile: &Profile) -> Result<ModelSet> {
                let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
                let words = if first {
                    ["initial", "analysis"]
                } else {
                    ["local", "revision"]
                };
                FakeModelProvider {
                    asr_words: words.into_iter().map(str::to_owned).collect(),
                    schedule: vec![broscribe_models::DiarSegment {
                        start_s: 0.0,
                        end_s: 5.0,
                        speaker: 0,
                    }],
                    ..Default::default()
                }
                .load(profile)
            }

            fn load_vad(&self, id: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
                FakeModelProvider::default().load_vad(id)
            }

            fn load_asr(&self, id: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
                FakeModelProvider::default().load_asr(id)
            }

            fn load_embedder(
                &self,
                id: &str,
            ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
                FakeModelProvider::default().load_embedder(id)
            }
        }

        let mut fx = Fixture::new();
        let local = crate::vectors::search_confirmation(&fx.config, fx._tmp.path()).unwrap();
        let listener = remote_search(&mut fx);
        let source = fx.wav("drain.wav", &[(Some(0), 5.0)]);
        let import = queued_import(&fx, &source, serde_json::json!({}));
        let opts = options(&fx);
        let mut events = Vec::new();
        let summary = work_queue(
            &fx.env(),
            &ChangingAnalysis(AtomicUsize::new(0)),
            &opts,
            &mut |event| {
                events.push(event.clone());
                if event.event == WorkerEventKind::JobDone
                    && event.job_id.as_deref() == Some(import.as_str())
                {
                    let meetings = fx.lib.list_meeting_ids().unwrap();
                    assert_eq!(meetings.len(), 1);
                    fx.lib
                        .write(|tx| {
                            crate::reprocess::enqueue_reprocess_request(
                                tx,
                                &meetings[0],
                                None,
                                &crate::reprocess::SpeechProfile::from(&fx.config.profile),
                                crate::reprocess::ReprocessOptions {
                                    asr_only: true,
                                    ..Default::default()
                                },
                                Some(&local),
                            )
                        })
                        .unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!((summary.done, summary.failed), (2, 0), "{events:?}");
        assert_eq!(summary.search.len(), 2);
        assert_ne!(
            summary.search[0].publication.windows(),
            summary.search[1].publication.windows()
        );
        crate::vectors::refresh_completed(
            &fx.lib,
            &summary,
            &opts.data_dir,
            opts.secrets.as_ref(),
            &fx.execution,
        )
        .unwrap();
        assert_no_outbound(&listener);
    }

    #[test]
    fn deferred_import_does_not_send_a_second_workers_local_reprocess_or_recheck() {
        use crate::vectors::{refresh_completed, search_confirmation};
        use broscribe_core::learning::{REIDENTIFY_KIND, ReidentifyInput};

        let mut fx = Fixture::new();
        // This is the approval the second worker's reprocessing was given.
        let local = search_confirmation(&fx.config, fx._tmp.path()).unwrap();
        let listener = remote_search(&mut fx);
        let source = fx.wav("source.wav", &[(Some(0), 5.0)]);
        let provider = FakeModelProvider {
            schedule: vec![broscribe_models::DiarSegment {
                start_s: 0.0,
                end_s: 5.0,
                speaker: 0,
            }],
            ..Default::default()
        };
        let queue = Queue::open(fx.lib.root()).unwrap();
        let opts = options(&fx);
        let run = |id: &JobId, models: &FakeModelProvider| {
            let mut events = Vec::new();
            let summary = work_job(&fx.env(), models, &opts, id, &mut |event| {
                events.push(event.clone());
            })
            .unwrap();
            assert_eq!(summary.failed, 0, "{events:?}");
            summary
        };
        let import = queued_import(&fx, &source, serde_json::json!({}));
        let first = run(&import, &provider);
        assert_eq!(first.search.len(), 1);
        let id = &first.imported[0];
        let revised = FakeModelProvider {
            asr_words: vec!["local".into(), "revision".into()],
            ..provider.clone()
        };

        // Add an explicitly attributed line and the confirmed sample it
        // supplied. That line disappears when the second worker transcribes.
        let mut speaker_model = String::new();
        let person = schema::Person::new(fx.lib.new_person_id(), "Rina Example");
        let target = fx.wav("other.wav", &[(Some(0), 6.0)]);
        let target = run(
            &queued_import(&fx, &target, serde_json::json!({})),
            &provider,
        );
        let target = &target.imported[0];
        let run_two = fx
            .lib
            .write(|tx| {
                let mut source = tx.load_meeting(id)?;
                let line = broscribe_core::ops::segment_fingerprint(&source.segments[0]);
                source.utterance_people.push(schema::UtterancePerson {
                    track: line.track.clone(),
                    start: line.start,
                    end: line.end,
                    text_sha256: line.text_sha256.clone(),
                    person_id: person.id.clone(),
                    live_decision: None,
                    at: schema::now(),
                });
                let speaker = &source.speakers[0];
                let centroid = speaker.centroid.as_ref().unwrap();
                speaker_model.clone_from(&centroid.model);
                tx.save_person(&person)?;
                tx.upsert_voiceprints(
                    &person.id,
                    vec![Voiceprint {
                        id: "synthetic-attributed-line".into(),
                        model: speaker_model.clone(),
                        dim: centroid.dim,
                        vector_b64: centroid.vector_b64.clone(),
                        source: VoiceprintSource {
                            kind: VoiceprintKind::Confirmation,
                            meeting_id: Some(id.clone()),
                            sha256: Some(source.recording.as_ref().unwrap().sha256.clone()),
                            start: line.start,
                            end: line.end,
                            ranges: Vec::new(),
                            speaker_id: Some(speaker.id),
                            speaker_track: None,
                            speaker_namespace: source.speaker_namespace.clone(),
                            line: Some(line),
                        },
                        device: None,
                        strength: Strength::Confirmed,
                        created_at: schema::now(),
                    }],
                )?;
                let mut other = tx.load_meeting(target)?;
                other.speakers[0].assignment = schema::Assignment::Auto;
                other.speakers[0].person_id = Some(person.id.clone());
                tx.save_meeting(&source)?;
                tx.save_meeting(&other)?;
                let mut index = Index::open(tx.root())?;
                index.upsert_meeting(tx, &source)?;
                index.upsert_meeting(tx, &other)?;
                assert_eq!(
                    index.window_revision(id)?.as_deref(),
                    Some(first.search[0].publication.windows()),
                    "the first worker's publication is still current before reprocessing",
                );
                // An existing broader learning job must also become local-only.
                let broad = crate::vectors::search_confirmation(&fx.config, fx._tmp.path())?;
                broscribe_core::learning::request_all_with_search(
                    tx,
                    [speaker_model.clone()].into_iter().collect(),
                    Some(&broad),
                )?;
                crate::reprocess::enqueue_reprocess_request(
                    tx,
                    id,
                    None,
                    &crate::reprocess::SpeechProfile::from(&fx.config.profile),
                    crate::reprocess::ReprocessOptions {
                        asr_only: true,
                        ..Default::default()
                    },
                    Some(&local),
                )
            })
            .unwrap();

        let (second, recheck) = std::thread::scope(|threads| {
            threads
                .spawn(|| {
                    let second = run(&run_two, &revised);
                    let recheck = queue.list(REIDENTIFY_KIND).unwrap().pop().unwrap();
                    let input = ReidentifyInput::of(&recheck).unwrap();
                    assert_eq!(input.search_confirmation.as_deref(), Some(""));
                    assert!(
                        fx.lib
                            .load_voiceprints(&person.id)
                            .unwrap()
                            .embeddings
                            .is_empty()
                    );
                    (second, run(&recheck.id, &revised))
                })
                .join()
                .unwrap()
        });
        assert_ne!(
            second.search[0].publication.windows(),
            first.search[0].publication.windows()
        );
        assert!(
            fx.lib
                .load_meeting(id)
                .unwrap()
                .segments
                .iter()
                .any(|line| line.text.contains("local"))
        );
        assert!(recheck.reidentified.contains(target));
        assert!(
            fx.lib.load_meeting(target).unwrap().speakers[0]
                .named_person()
                .is_none()
        );

        // The Search role remains remote and fully consented throughout.
        refresh_completed(
            &fx.lib,
            &first,
            &opts.data_dir,
            opts.secrets.as_ref(),
            &fx.execution,
        )
        .unwrap();
        refresh_completed(
            &fx.lib,
            &second,
            &opts.data_dir,
            opts.secrets.as_ref(),
            &fx.execution,
        )
        .unwrap();
        for job in queue.list(VECTORS_KIND).unwrap() {
            run(&job.id, &revised);
        }
        assert_no_outbound(&listener);
    }

    #[test]
    fn recovered_single_imports_follow_auto_enrich_but_folder_files_do_not() {
        for folder in [false, true] {
            let mut fx = Fixture::new();
            fx.config.providers.insert(
                "openai-http".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some(schema::now()),
                    model: Some("synthetic-model".into()),
                    base_url: Some("http://127.0.0.1:9/v1".into()),
                    ..Default::default()
                },
            );
            fx.config.save(fx._tmp.path()).unwrap();
            let file = fx.wav("recovered.wav", &[(Some(0), 4.0)]);
            let id = queued_import(&fx, &file, serde_json::json!({ "folder": folder }));
            let (summary, _) = run_job(&fx, &id);
            assert_eq!(summary.imported.len(), 1, "folder: {folder}");
            let queue = Queue::open(fx.lib.root()).unwrap();
            let enrich = queue.list(ENRICH_KIND).unwrap();
            assert_eq!(enrich.len(), usize::from(!folder), "folder: {folder}");
        }
    }

    #[test]
    fn a_move_published_before_the_interruption_gets_its_follow_ups() {
        use crate::import::{ImportOptions, MOVE_FAIL_AT, MoveStep, import_file};
        use crate::testutil::models;
        for step in [MoveStep::Committed, MoveStep::SourceDeleted] {
            let mut fx = Fixture::new();
            fx.config.providers.insert(
                "openai-http".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some(schema::now()),
                    model: Some("synthetic-model".into()),
                    base_url: Some("http://127.0.0.1:9/v1".into()),
                    ..Default::default()
                },
            );
            fx.config.save(fx._tmp.path()).unwrap();
            let file = fx.wav("moved.wav", &[(Some(0), 4.0)]);
            let opts = ImportOptions {
                handling: Some(schema::Handling::Move),
                ..Default::default()
            };
            MOVE_FAIL_AT.set(Some(step));
            import_file(&fx.env(), &mut models(), &file, &opts).unwrap_err();
            MOVE_FAIL_AT.set(None);
            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = queue
                .list(IMPORT_KIND)
                .unwrap()
                .into_iter()
                .find(|j| runnable(&queue, j, &fx.probe))
                .unwrap_or_else(|| panic!("{step:?}: no runnable import job"));
            let (summary, events) = run_job(&fx, &job.id);
            assert_eq!(summary.imported.len(), 1, "{step:?}: {events:?}");
            assert_eq!(summary.failed, 0, "{step:?}");
            assert_eq!(queue.list(ENRICH_KIND).unwrap().len(), 1, "{step:?}");
            assert!(queue.list(IMPORT_KIND).unwrap().is_empty(), "{step:?}");
        }
    }

    #[test]
    fn an_unrelated_import_gives_the_moves_its_recovery_completes_their_follow_ups() {
        use crate::import::{ImportOptions, MOVE_FAIL_AT, MoveStep, import_file, import_folder};
        use crate::testutil::models;
        for folder in [false, true] {
            let mut fx = Fixture::new();
            fx.config.providers.insert(
                "openai-http".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some(schema::now()),
                    model: Some("synthetic-model".into()),
                    base_url: Some("http://127.0.0.1:9/v1".into()),
                    ..Default::default()
                },
            );
            fx.config.save(fx._tmp.path()).unwrap();
            let opts = ImportOptions {
                handling: Some(schema::Handling::Move),
                ..Default::default()
            };
            // A move import published its meeting, then crashed.
            MOVE_FAIL_AT.set(Some(MoveStep::Committed));
            if folder {
                let dir = fx.input.join("batch");
                std::fs::create_dir_all(&dir).unwrap();
                fx.wav("batch/moved.wav", &[(Some(0), 4.0)]);
                let report = import_folder(&fx.env(), &mut models(), &dir, &opts).unwrap();
                assert_eq!(report.failed.len(), 1, "folder: {folder}");
            } else {
                let file = fx.wav("moved.wav", &[(Some(0), 4.0)]);
                import_file(&fx.env(), &mut models(), &file, &opts).unwrap_err();
            }
            MOVE_FAIL_AT.set(None);
            let other = fx.wav("unrelated.wav", &[(Some(1), 5.0)]);
            let id = queued_import(&fx, &other, serde_json::json!({}));
            let (summary, events) = run_job(&fx, &id);
            assert_eq!(summary.failed, 0, "folder: {folder}: {events:?}");
            // Both meetings get vectors and retention after completion…
            assert_eq!(summary.imported.len(), 2, "folder: {folder}: {events:?}");
            let handlings: Vec<_> = summary
                .imported
                .iter()
                .map(|m| fx.lib.load_meeting(m).unwrap().recording.unwrap().handling)
                .collect();
            assert!(
                handlings.contains(&schema::Handling::Move)
                    && handlings.contains(&schema::Handling::Copy),
                "folder: {folder}: {handlings:?}"
            );
            // …and enrichment by their own job's classification.
            let queue = Queue::open(fx.lib.root()).unwrap();
            let enrich = queue.list(ENRICH_KIND).unwrap();
            assert_eq!(enrich.len(), 1 + usize::from(!folder), "folder: {folder}");
            assert!(
                queue.list(IMPORT_KIND).unwrap().is_empty(),
                "folder: {folder}"
            );
        }
    }

    #[test]
    fn retention_follows_the_policy_configured_when_the_job_completes() {
        let mut fx = Fixture::new();
        // The worker started under immediate deletion; the user has since
        // switched to keeping recordings.
        fx.config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let mut current = fx.config.clone();
        current.retention = Retention::KeepForever;
        current.save(fx._tmp.path()).unwrap();
        let file = fx.wav("kept.wav", &[(Some(0), 4.0)]);
        let id = queued_import(&fx, &file, serde_json::json!({}));
        let (summary, _) = run_job(&fx, &id);
        assert_eq!(summary.imported.len(), 1);
        let meeting = fx.lib.load_meeting(&summary.imported[0]).unwrap();
        assert_ne!(
            meeting.recording.unwrap().state,
            schema::RecordingState::Deleted
        );
    }

    #[test]
    fn a_claim_that_fails_a_crashed_job_is_reported_as_failed() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    ENRICH_KIND,
                    "crashed",
                    serde_json::json!({ "meeting_id": "m-0000a1" }),
                )
            })
            .unwrap();
        // Dead workers took it over until one attempt is left, then died
        // holding it.
        let mut pid = 4242;
        while queue.get(&id).unwrap().attempts + 1 < MAX_ATTEMPTS
            || queue.get(&id).unwrap().lease.is_none()
        {
            drop(
                queue
                    .claim(&fx.lib, &id, &FakeProcessProbe::new(pid))
                    .unwrap()
                    .unwrap(),
            );
            pid += 1;
        }
        let (summary, events) = run_job(&fx, &id);
        assert_eq!((summary.failed, summary.busy), (1, 0));
        assert!(events.iter().any(|e| {
            e.event == WorkerEventKind::JobFailed
                && e.message
                    .as_deref()
                    .is_some_and(|m| m.contains("worker crashed"))
        }));
    }

    #[test]
    fn queued_enrich_reports_deleted_template_fallback_in_job_done_event() {
        use std::io::{BufRead, BufReader, Read, Write};

        let mut fx = Fixture::new();
        let id = fx.lib.new_meeting_id().unwrap();
        let mut m = schema::Meeting::new(id.clone(), schema::Source::Import, schema::now());
        m.processing.status = schema::ProcessingStatus::Done;
        m.duration_s = 10.0;
        m.speakers
            .push(schema::Speaker::new(SpeakerId::new(1).unwrap(), "t0"));
        m.segments.push(schema::Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: 0,
            track: "t0".into(),
            speaker: Some(SpeakerId::new(1).unwrap()),
            start: 0.0,
            end: 4.0,
            text: "Synthetic status update.".into(),
            words: Vec::new(),
        });
        fx.lib
            .write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Index::open(tx.root())?.upsert_meeting(tx, &m)
            })
            .unwrap();

        broscribe_core::templates::save_user(
            fx._tmp.path(),
            "weekly",
            "Weekly focus",
            "",
            "Focus on weekly status.",
        )
        .unwrap();

        let reply = serde_json::json!({
            "summary": "{{S1}} gave a synthetic update.",
            "topics": ["status"],
            "keywords": [],
            "tags": [],
            "decisions": [],
            "actions": [],
        });
        let body = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": reply.to_string()}}]
        })
        .to_string();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut req = vec![0u8; len];
                let _ = reader.read_exact(&mut req);
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(http.as_bytes());
            }
        });

        fx.config.providers.insert(
            "openai-http".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some(format!("http://127.0.0.1:{port}/v1")),
                ..Default::default()
            },
        );
        fx.config.save(fx._tmp.path()).unwrap();
        let registry = broscribe_models::llm::ProviderRegistry::load(fx._tmp.path()).unwrap();
        let (_, confirmation) =
            crate::enrich::llm_confirmation(&fx.config, &registry, None).unwrap();

        let job = fx
            .lib
            .write(|tx| {
                crate::enrich::enqueue_enrich_request(
                    tx,
                    &id,
                    None,
                    None,
                    None,
                    Some("weekly"),
                    Some(&confirmation),
                    None,
                )
            })
            .unwrap();
        broscribe_core::templates::delete_user(fx._tmp.path(), "weekly").unwrap();

        let (summary, events) = run_job(&fx, &job);
        assert_eq!((summary.done, summary.failed), (1, 0), "{events:?}");
        let stored = fx.lib.load_meeting(&id).unwrap().enrichment.unwrap();
        assert_eq!((stored.template_id, stored.template_name), (None, None));
        let done = events
            .iter()
            .find(|e| e.event == WorkerEventKind::JobDone && e.kind.as_deref() == Some(ENRICH_KIND))
            .expect("JobDone event");
        assert!(
            done.message
                .as_deref()
                .is_some_and(|msg| msg.contains("template weekly is unavailable (not_found)")),
            "{done:?}"
        );
    }

    #[test]
    fn entries_of_a_running_manifest_import_wait_without_failing() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    MANIFEST_KIND,
                    "waiting",
                    serde_json::json!({ "batch": "running-batch", "index": 1 }),
                )
            })
            .unwrap();
        let importer = 4242;
        let batch_file = queue.dir().join("batch-running-batch.json");
        let write_batch = || {
            fsutil::write_json_atomic(
                &batch_file,
                &serde_json::json!({
                    "id": "running-batch",
                    "created_at": schema::now(),
                    "jobs": [id],
                    "sealed": true,
                    "owner": importer,
                }),
            )
            .unwrap();
        };
        write_batch();
        // The importer is alive: the entry waits for its turn.
        fx.probe.set_alive(importer, true);
        for _ in 0..MAX_ATTEMPTS + 1 {
            let (summary, _) = run_job(&fx, &id);
            assert_eq!((summary.failed, summary.busy), (0, 1));
        }
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
        // The importer died before the entry's checkpoint: interrupted.
        fx.probe.set_alive(importer, false);
        let (summary, _) = run_job(&fx, &id);
        assert_eq!(summary.failed, 1);
        assert_eq!(queue.get(&id).unwrap().state, JobState::Failed);
    }

    #[test]
    fn entries_reused_by_a_running_batch_wait_after_their_first_batch_died() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        // Batch A enqueued the entry, then died before its checkpoint.
        let id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    MANIFEST_KIND,
                    "shared",
                    serde_json::json!({ "batch": "batch-a", "index": 0 }),
                )
            })
            .unwrap();
        let (dead, importer) = (4241, 4242);
        for (batch, owner) in [("batch-a", dead), ("batch-b", importer)] {
            fsutil::write_json_atomic(
                &queue.dir().join(format!("batch-{batch}.json")),
                &serde_json::json!({
                    "id": batch,
                    "created_at": schema::now(),
                    "jobs": [id],
                    "sealed": true,
                    "owner": owner,
                }),
            )
            .unwrap();
        }
        // Batch B, running now, lists the same job: it waits for B.
        fx.probe.set_alive(importer, true);
        for _ in 0..MAX_ATTEMPTS + 1 {
            let (summary, _) = run_job(&fx, &id);
            assert_eq!((summary.failed, summary.busy), (0, 1));
        }
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
    }

    /// Models that never load.
    struct BrokenModels;

    impl ModelProvider for BrokenModels {
        fn load(&self, _: &broscribe_core::config::Profile) -> Result<ModelSet> {
            Err(Error::Inference("synthetic models are missing".into()))
        }
        fn load_vad(&self, _: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
            Err(Error::Inference("synthetic models are missing".into()))
        }
        fn load_asr(&self, _: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
            Err(Error::Inference("synthetic models are missing".into()))
        }
        fn load_embedder(
            &self,
            _: &str,
        ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
            Err(Error::Inference("synthetic models are missing".into()))
        }
    }

    fn run_broken(fx: &Fixture, id: &JobId) -> WorkerSummary {
        work_job(&fx.env(), &BrokenModels, &options(fx), id, &mut |_| {}).unwrap()
    }

    /// Standalone `queue work` with models that fail to load: the import's
    /// failure is recorded on its job (an attempt each, so it stops at the
    /// limit), and an interrupted move of another file is still completed
    /// and followed up.
    #[test]
    fn a_model_load_failure_is_recorded_and_moves_still_recover() {
        use crate::import::{ImportOptions, MOVE_FAIL_AT, MoveStep, import_file};
        use crate::testutil::models;
        let fx = Fixture::new();
        let moved = fx.wav("moved.wav", &[(Some(0), 4.0)]);
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        import_file(
            &fx.env(),
            &mut models(),
            &moved,
            &ImportOptions {
                handling: Some(schema::Handling::Move),
                ..Default::default()
            },
        )
        .unwrap_err();
        MOVE_FAIL_AT.set(None);
        let other = fx.wav("other.wav", &[(Some(1), 4.0)]);
        let id = queued_import(&fx, &other, serde_json::json!({}));
        let summary = run_broken(&fx, &id);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.imported.len(), 1, "the interrupted move completed");
        let recovered = &summary.imported[0];
        let index = Index::open_readonly(fx.lib.root()).unwrap();
        assert!(
            !index
                .pending_windows("synthetic-local", Some(recovered))
                .unwrap()
                .is_empty()
        );
        assert_eq!(summary.search.len(), 1);
        assert!(summary.search[0].confirmation.is_empty());
        crate::vectors::refresh_completed_with(&fx.lib, &summary, fx._tmp.path(), |_| {
            Ok(crate::vectors::TextModel::Ready(Box::new(
                broscribe_models::FakeTextEmbedder::new("synthetic-local", 4),
            )))
        })
        .unwrap();
        assert!(
            Index::open_readonly(fx.lib.root())
                .unwrap()
                .pending_windows("synthetic-local", Some(recovered))
                .unwrap()
                .is_empty()
        );
        let queue = Queue::open(fx.lib.root()).unwrap();
        // The interrupted move's own job is settled (done or gone).
        assert!(
            queue
                .list(IMPORT_KIND)
                .unwrap()
                .iter()
                .all(|j| j.id == id || j.state == JobState::Done)
        );
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Failed, 1));
        assert!(
            job.error
                .as_deref()
                .is_some_and(|e| e.contains("loading the models failed"))
        );
        for _ in 1..MAX_ATTEMPTS {
            run_broken(&fx, &id);
        }
        let job = queue.get(&id).unwrap();
        assert_eq!(job.attempts, MAX_ATTEMPTS);
        assert!(!job.is_claimable(), "no endless retries");
    }

    #[test]
    fn a_voice_batch_loads_its_model_once_and_ends_at_a_failure_or_a_stop() {
        struct Counting(std::sync::atomic::AtomicUsize);
        impl ModelProvider for Counting {
            fn load(&self, profile: &broscribe_core::config::Profile) -> Result<ModelSet> {
                BrokenModels.load(profile)
            }
            fn load_vad(&self, id: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
                BrokenModels.load_vad(id)
            }
            fn load_asr(&self, id: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
                BrokenModels.load_asr(id)
            }
            fn load_embedder(
                &self,
                id: &str,
            ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                FakeModelProvider::default().load_embedder(id)
            }
        }

        let fx = Fixture::new();
        let voices = [0, 1, 2].map(|voice| [(Some(voice), 4.0), (None, 1.0)]);
        let file = fx.wav("voices.wav", voices.as_flattened());
        let meeting = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let queue = Queue::open(fx.lib.root()).unwrap();
        let name = |n: u32| {
            broscribe_core::ops::with_index(&fx.lib, |tx, index| {
                broscribe_core::ops::name_and_queue(
                    tx,
                    index,
                    &meeting,
                    SpeakerId::new(n).unwrap(),
                    &format!("Voice Example {n}"),
                    &fx.config.profile.speaker_embedding,
                )
            })
            .unwrap();
        };
        let waiting = || {
            let jobs = queue.list(CONFIRM_KIND).unwrap();
            let queued = jobs.into_iter().filter(|j| j.state == JobState::Queued);
            queued.map(|j| j.id).collect::<Vec<_>>()
        };
        let run = |ids: &[JobId], models: &dyn ModelProvider, stop: bool| {
            let done = work_jobs(&fx.env(), models, &options(&fx), ids, &|| stop, &mut |_| {});
            let done = done.unwrap();
            (done.done, done.failed)
        };
        (1..=3).for_each(name);

        let ids = waiting();
        assert_eq!(ids.len(), 3);
        assert_eq!(run(&ids, &BrokenModels, false), (0, 1));
        assert_eq!(waiting(), ids[1..], "the rest was not claimed");

        let models = Counting(0.into());
        assert_eq!(run(&ids[1..], &models, true), (1, 0));
        assert_eq!(waiting(), ids[2..], "the job that ran ended first");

        name(2);
        let cancelled = JobId::for_key(CONFIRM_KIND, "cancelled");
        let mut ids = waiting();
        assert_eq!(ids.len(), 2);
        ids.insert(1, cancelled);
        assert_eq!(run(&ids, &models, false), (2, 0));
        assert_eq!(models.0.into_inner(), 2, "once for each batch");

        // Another worker fails the second job right before its claim.
        [1, 2].into_iter().for_each(name);
        let ids = waiting();
        let mut emit = |event: &WorkerEvent| {
            let second = event.job_id.as_deref() == Some(ids[1].as_str());
            if second && event.event == WorkerEventKind::JobStarted {
                let lease = queue.claim(&fx.lib, &ids[1], fx.env().probe);
                let lease = lease.unwrap().unwrap();
                lease.fail(&fx.lib, "synthetic").unwrap();
                lease.release(&fx.lib).unwrap();
            }
        };
        let models = FakeModelProvider::default();
        let done = work_jobs(
            &fx.env(),
            &models,
            &options(&fx),
            &ids,
            &|| false,
            &mut emit,
        );
        let done = done.unwrap();
        assert_eq!((done.done, done.busy, done.failed), (1, 1, 0));
        let attempts = queue.get(&ids[1]).unwrap().attempts;
        assert_eq!(attempts, 1, "it waits for its retry");
    }

    /// A checkpointed manifest entry whose resolve keeps failing (here the
    /// models never load) counts an attempt per run and stops at the limit.
    #[test]
    fn a_checkpointed_manifest_entry_failing_to_resolve_stops_at_the_limit() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| queue.enqueue(tx, MANIFEST_KIND, "synthetic-entry", serde_json::json!({})))
            .unwrap();
        std::fs::write(queue.job_dir(&id).join(HINTS_JSON), b"{}").unwrap();
        for attempt in 1..=MAX_ATTEMPTS {
            let summary = run_broken(&fx, &id);
            assert_eq!(summary.failed, 1);
            let job = queue.get(&id).unwrap();
            assert_eq!((job.state, job.attempts), (JobState::Failed, attempt));
        }
        assert!(!queue.get(&id).unwrap().is_claimable());
        assert!(!runnable(&queue, &queue.get(&id).unwrap(), &fx.probe));
    }

    #[test]
    fn manifest_resume_loads_only_speaker_embedder_when_asr_is_unavailable() {
        use crate::batch::{BatchOptions, FAIL_AT, FailPoint, import_manifest};
        use crate::manifest::{Manifest, ManifestMeeting};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct EmbedderOnly {
            loads: AtomicUsize,
            embedder_loads: AtomicUsize,
        }
        impl ModelProvider for EmbedderOnly {
            fn load(&self, profile: &broscribe_core::config::Profile) -> Result<ModelSet> {
                self.loads.fetch_add(1, Ordering::Relaxed);
                BrokenModels.load(profile)
            }
            fn load_vad(&self, id: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
                BrokenModels.load_vad(id)
            }
            fn load_asr(&self, id: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
                BrokenModels.load_asr(id)
            }
            fn load_embedder(
                &self,
                id: &str,
            ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
                self.embedder_loads.fetch_add(1, Ordering::Relaxed);
                FakeModelProvider::default().load_embedder(id)
            }
        }

        let fx = Fixture::new();
        let file = fx.wav("call.wav", &[(Some(0), 4.0)]);
        let man = Manifest {
            id: "embedder-only-batch".into(),
            generated_at: None,
            people: Vec::new(),
            meetings: vec![ManifestMeeting {
                index: 0,
                audio_path: file,
                sources: Vec::new(),
                per_participant: false,
                source_id: Some("embedder-only-0".into()),
                title: Some("Synthetic Resume".into()),
                started_at: None,
                ended_at: None,
                duration_s: None,
                language: None,
                participants: Vec::new(),
                hints: Vec::new(),
            }],
            issues: Vec::new(),
        };
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(
            &fx.env(),
            &mut crate::testutil::models(),
            &man,
            &BatchOptions::default(),
        )
        .unwrap_err();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = queue.list(MANIFEST_KIND).unwrap().remove(0).id;

        let provider = EmbedderOnly {
            loads: AtomicUsize::new(0),
            embedder_loads: AtomicUsize::new(0),
        };
        let summary = work_job(&fx.env(), &provider, &options(&fx), &id, &mut |_| {}).unwrap();
        assert_eq!((summary.done, summary.failed), (1, 0));
        assert_eq!(
            provider.loads.load(Ordering::Relaxed),
            0,
            "manifest resume must not load full ModelSet (VAD/ASR/diarizer)"
        );
        assert_eq!(provider.embedder_loads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn llm_jobs_drop_cached_speech_models_while_reprocess_and_consecutive_speech_reuse_them() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TrackedAsr {
            inner: Box<dyn broscribe_models::Asr + Send>,
            drops: Arc<AtomicUsize>,
        }
        impl Drop for TrackedAsr {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }
        impl broscribe_models::Asr for TrackedAsr {
            fn transcribe(&self, samples_16k: &[f32]) -> Result<broscribe_models::AsrOutput> {
                self.inner.transcribe(samples_16k)
            }
            fn transcribe_with(
                &self,
                samples_16k: &[f32],
                language: Option<&str>,
            ) -> Result<broscribe_models::AsrOutput> {
                self.inner.transcribe_with(samples_16k, language)
            }
            fn accepts_hotwords(&self) -> bool {
                self.inner.accepts_hotwords()
            }
            fn set_hotwords(&mut self, words: &[String]) -> Result<()> {
                self.inner.set_hotwords(words)
            }
        }

        struct TrackingProvider {
            loads: AtomicUsize,
            drops: Arc<AtomicUsize>,
        }
        impl ModelProvider for TrackingProvider {
            fn load(&self, profile: &broscribe_core::config::Profile) -> Result<ModelSet> {
                self.loads.fetch_add(1, Ordering::Relaxed);
                let mut set = FakeModelProvider::default().load(profile)?;
                set.asr = Box::new(TrackedAsr {
                    inner: set.asr,
                    drops: self.drops.clone(),
                });
                Ok(set)
            }
            fn load_vad(&self, id: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
                FakeModelProvider::default().load_vad(id)
            }
            fn load_asr(&self, id: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
                FakeModelProvider::default().load_asr(id)
            }
            fn load_embedder(
                &self,
                id: &str,
            ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
                FakeModelProvider::default().load_embedder(id)
            }
        }

        let fx = Fixture::new();
        let file1 = fx.wav("first.wav", &[(Some(0), 4.0)]);
        let file2 = fx.wav("second.wav", &[(Some(1), 4.0)]);
        let j_import1 = queued_import(&fx, &file1, serde_json::json!({}));
        let j_import2 = queued_import(&fx, &file2, serde_json::json!({}));
        let provider = TrackingProvider {
            loads: AtomicUsize::new(0),
            drops: Arc::new(AtomicUsize::new(0)),
        };

        // 1. Consecutive speech jobs reuse the cached ModelSet without dropping.
        let mut models = WorkerModels::default();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let mut summary = WorkerSummary::default();
        let mut tried = std::collections::HashSet::new();
        for id in [&j_import1, &j_import2] {
            let job = queue.get(id).unwrap();
            dispatch(
                &fx.env(),
                &provider,
                &options(&fx),
                &queue,
                &job,
                &mut models,
                &mut tried,
                None,
                false,
                &mut |_| {},
                &mut summary,
            );
        }
        assert_eq!(provider.loads.load(Ordering::Relaxed), 1);
        assert_eq!(provider.drops.load(Ordering::Relaxed), 0);
        assert!(models.meeting.is_some());

        // 2. Reprocessing reuses the cached speech ModelSet without dropping it.
        let meeting_id = fx.lib.list_meeting_ids().unwrap().remove(0);
        let j_reprocess = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    REPROCESS_KIND,
                    meeting_id.as_str(),
                    serde_json::json!({ "meeting_id": meeting_id }),
                )
            })
            .unwrap();
        dispatch(
            &fx.env(),
            &provider,
            &options(&fx),
            &queue,
            &queue.get(&j_reprocess).unwrap(),
            &mut models,
            &mut tried,
            None,
            false,
            &mut |_| {},
            &mut summary,
        );
        assert_eq!(provider.loads.load(Ordering::Relaxed), 1);
        assert_eq!(provider.drops.load(Ordering::Relaxed), 0);
        assert!(models.meeting.is_some());

        // 3. Each LLM job kind drops cached speech runtimes on entry.
        for (idx, kind) in [ENRICH_KIND, TEMPLATE_KIND, TRANSLATE_KIND]
            .into_iter()
            .enumerate()
        {
            models
                .meeting_for(&provider, &fx.config.profile)
                .expect("reload cached meeting models");
            let drops_before = provider.drops.load(Ordering::Relaxed);
            let j_llm = fx
                .lib
                .write(|tx| {
                    queue.enqueue(
                        tx,
                        kind,
                        &format!("llm-drop-{idx}"),
                        serde_json::json!({ "meeting_id": meeting_id }),
                    )
                })
                .unwrap();
            dispatch(
                &fx.env(),
                &provider,
                &options(&fx),
                &queue,
                &queue.get(&j_llm).unwrap(),
                &mut models,
                &mut tried,
                None,
                false,
                &mut |_| {},
                &mut summary,
            );
            assert!(
                models.meeting.is_none(),
                "{kind} must drop cached speech models"
            );
            assert_eq!(
                provider.drops.load(Ordering::Relaxed),
                drops_before + 1,
                "{kind} must release the speech ModelSet"
            );
        }
    }

    /// The worker processes the input its claim captured: a request that
    /// replaced the input after the listing that picked the job wins.
    #[test]
    fn a_job_runs_the_input_it_claimed_not_the_one_it_was_listed_with() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let a = MeetingId::parse("m-0000a1").unwrap();
        let b = MeetingId::parse("m-0000b2").unwrap();
        let id = fx
            .lib
            .write(|tx| broscribe_core::queue::request_vectors(tx, &a, None))
            .unwrap();
        let listed = queue.get(&id).unwrap();
        let lease = queue.claim(&fx.lib, &id, fx.env().probe).unwrap().unwrap();
        lease
            .set_input(&fx.lib, serde_json::json!({ "meeting_id": b }))
            .unwrap();
        lease.release(&fx.lib).unwrap();
        let mut claimed = None;
        let outcome = run_vectors_job(&fx.env(), &queue, &listed, &mut claimed, None, |_, _| {
            Ok(crate::vectors::TextModel::Unavailable {
                id: "synthetic-text".into(),
                reason: "synthetic".into(),
            })
        })
        .unwrap();
        assert!(matches!(outcome, Outcome::Done(_)));
        assert_eq!(claimed, Some(b));
    }

    /// An imported meeting and its queued playback-cache job.
    fn playback_setup(fx: &Fixture) -> (MeetingId, JobId, PathBuf) {
        use crate::import::{ImportOptions, import_file};
        let meeting = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &fx.wav("playback.wav", &[(Some(0), 2.0)]),
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    PLAYBACK_KIND,
                    meeting.as_str(),
                    serde_json::json!({ "meeting_id": meeting }),
                )
            })
            .unwrap();
        (meeting, job, options(fx).cache_dir)
    }

    fn playback_files(cache: &Path) -> Vec<PathBuf> {
        match std::fs::read_dir(cache.join(PLAYBACK_CACHE_DIR)) {
            Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn r50_prepare_audio_checks_only_its_own_playback_ledger() {
        use broscribe_core::ledger::{Owner, Store, repair_file};

        for (own, awaiting_repair) in [(false, false), (false, true), (true, false), (true, true)] {
            let fx = Fixture::new();
            let (id, job, cache) = playback_setup(&fx);
            let store = Store::cache(&cache, fx.lib.root());
            let ledger_owner = if own {
                id.clone()
            } else {
                "m-ffaaaa".parse().unwrap()
            };
            let ledger = store.file(&Owner::Meeting(ledger_owner));
            let (path, contents): (_, &[u8]) = if awaiting_repair {
                (repair_file(&ledger), br#"{"written":[]}"#)
            } else {
                (ledger, b"{ damaged")
            };
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();

            let queue = Queue::open(fx.lib.root()).unwrap();
            let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let result = playback_job(&fx.env(), &cache, &lease, lease.claimed_job(), &mut |_| {});
            if own {
                assert!(matches!(result, Err(Error::Schema(_))), "{result:?}");
                assert!(playback_files(&cache).is_empty());
            } else {
                result.unwrap();
                let sha = fx.lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
                let ready = ready_playback_cache(&fx.lib, &cache, &id, &sha)
                    .unwrap()
                    .unwrap();
                assert_eq!(playback_files(&cache), [ready]);
            }
            assert_eq!(std::fs::read(path).unwrap(), contents);
        }
    }

    #[test]
    fn r47_readable_playback_names_are_unique_and_bound_to_the_full_hash() {
        use broscribe_core::ledger::{Kind, Owner, Store};

        for collides in [false, true] {
            let fx = Fixture::new();
            let (id, job, cache) = playback_setup(&fx);
            let meeting = fx.lib.load_meeting(&id).unwrap();
            let sha = meeting.recording.unwrap().sha256;
            let date = meeting.started_at.with_timezone(&chrono::Local);
            let stem = format!("{}-{}", date.format("%Y-%m-%d-%H%M"), &sha[..8]);
            let folder = cache.join(PLAYBACK_CACHE_DIR);
            let first = folder.join(format!("{stem}.wav"));
            let second = folder.join(format!("{stem}-2.wav"));
            let other: MeetingId = "m-ffaaaa".parse().unwrap();
            if collides {
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(&first, b"existing bytes").unwrap();
                // Another meeting still lists the second name even though
                // its file disappeared. Do not publish into that slot.
                std::fs::write(&second, b"another meeting's bytes").unwrap();
                Store::cache(&cache, fx.lib.root())
                    .record(&Owner::Meeting(other.clone()), &second, Kind::PlaybackCache)
                    .unwrap();
                std::fs::remove_file(&second).unwrap();
            }

            let queue = Queue::open(fx.lib.root()).unwrap();
            let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            playback_job(&fx.env(), &cache, &lease, lease.claimed_job(), &mut |_| {}).unwrap();
            let ready = ready_playback_cache(&fx.lib, &cache, &id, &sha)
                .unwrap()
                .unwrap();
            if collides {
                assert_eq!(ready, folder.join(format!("{stem}-3.wav")));
                assert_eq!(std::fs::read(&first).unwrap(), b"existing bytes");
                assert!(!second.exists());
            } else {
                assert_eq!(ready, first);
            }

            let different_sha = format!(
                "{}{}",
                &sha[..63],
                if sha.ends_with('0') { '1' } else { '0' }
            );
            assert_eq!(
                ready_playback_cache(&fx.lib, &cache, &id, &different_sha).unwrap(),
                None
            );
            assert_eq!(
                ready_playback_cache(&fx.lib, &cache, &other, &sha).unwrap(),
                None
            );
            std::fs::write(&ready, b"replacement").unwrap();
            assert_eq!(
                ready_playback_cache(&fx.lib, &cache, &id, &sha).unwrap(),
                None
            );
        }
    }

    #[test]
    fn r39_playback_does_not_claim_existing_cache_files() {
        use broscribe_core::ledger::{Kind, Owner, Store};

        for modified in [false, true] {
            let fx = Fixture::new();
            let (id, job, cache) = playback_setup(&fx);
            let sha = fx.lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
            let target = playback_cache_path(&cache, &sha);
            let store = Store::cache(&cache, fx.lib.root());
            let owner = Owner::Meeting(id.clone());
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, b"previous bytes").unwrap();
            if modified {
                store.record(&owner, &target, Kind::PlaybackCache).unwrap();
            }
            let before = store.read(&owner).unwrap();
            std::fs::write(&target, b"user bytes").unwrap();
            let queue = Queue::open(fx.lib.root()).unwrap();
            let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            playback_job(&fx.env(), &cache, &lease, lease.claimed_job(), &mut |_| {}).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"user bytes");
            let fresh = ready_playback_cache(&fx.lib, &cache, &id, &sha)
                .unwrap()
                .expect("prepared cache is listed");
            assert_ne!(fresh, target);
            assert_eq!(&std::fs::read(&fresh).unwrap()[..4], b"RIFF");
            let mut after = store.read(&owner).unwrap().unwrap();
            after.entries.retain(|entry| store.resolve(entry) != fresh);
            assert_eq!(
                after.entries,
                before.map(|ledger| ledger.entries).unwrap_or_default(),
                "modified: {modified}"
            );
        }
    }

    #[test]
    fn r39_playback_keeps_a_file_that_appears_during_decode() {
        let fx = Fixture::new();
        let (id, job, cache) = playback_setup(&fx);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let sha = meeting.recording.unwrap().sha256;
        let target = playback_cache_candidate(&cache, meeting.started_at, &sha, 1).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        playback_job(&fx.env(), &cache, &lease, lease.claimed_job(), &mut |_| {
            std::fs::write(&target, b"concurrent bytes").unwrap();
        })
        .unwrap();
        assert!(std::fs::read(&target).unwrap() == b"concurrent bytes");
        let fresh = ready_playback_cache(&fx.lib, &cache, &id, &sha)
            .unwrap()
            .unwrap();
        assert_ne!(fresh, target);
        assert_eq!(playback_files(&cache).len(), 2);
    }

    #[test]
    fn playback_without_hard_links_publishes_only_its_own_file() {
        use broscribe_core::ledger::{Owner, Store, file_mark};

        for already_exists in [false, true] {
            let fx = Fixture::new();
            let (id, job, cache) = playback_setup(&fx);
            let meeting = fx.lib.load_meeting(&id).unwrap();
            let sha = meeting.recording.unwrap().sha256;
            let target = playback_cache_candidate(&cache, meeting.started_at, &sha, 1).unwrap();
            let queue = Queue::open(fx.lib.root()).unwrap();
            let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            playback_job_with_publication(
                &fx.env(),
                &cache,
                &lease,
                lease.claimed_job(),
                &mut |_| {},
                |prepared, root, path| {
                    prepared.publish_with(root, path, |file, path| {
                        if already_exists && path.file_name() == target.file_name() {
                            std::fs::write(path, b"concurrent bytes").unwrap();
                        }
                        Err(unsupported(file))
                    })
                },
            )
            .unwrap();
            let ledger = Store::cache(&cache, fx.lib.root())
                .read(&Owner::Meeting(id))
                .unwrap();
            let bytes = std::fs::read(&target).unwrap();
            let ledger = ledger.unwrap();
            assert_eq!(ledger.entries.len(), 1);
            let published = cache.join(&ledger.entries[0].path);
            assert_eq!(ledger.entries[0].mark, file_mark(&published).unwrap());
            if already_exists {
                assert_eq!(bytes, b"concurrent bytes");
                assert_ne!(published, target);
                assert_eq!(playback_files(&cache).len(), 2);
            } else {
                assert_eq!(published, target);
                assert_eq!(playback_files(&cache), [target]);
            }
            assert_eq!(&std::fs::read(published).unwrap()[..4], b"RIFF");
        }
    }

    fn unsupported(file: tempfile::NamedTempFile) -> tempfile::PersistError {
        tempfile::PersistError {
            error: std::io::ErrorKind::Unsupported.into(),
            file,
        }
    }

    /// r42 C42-4: a file restored at the staging name before publication is
    /// neither published as ready (link path) nor removed (copy fallback).
    #[test]
    fn r67_playback_publishes_and_cleans_only_its_own_staged_file() {
        use broscribe_core::ledger::{Owner, Store};

        for linked in [true, false] {
            let fx = Fixture::new();
            let (id, job, cache) = playback_setup(&fx);
            let queue = Queue::open(fx.lib.root()).unwrap();
            let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let restored = std::cell::RefCell::new(None);
            let result = playback_job_with_publication(
                &fx.env(),
                &cache,
                &lease,
                lease.claimed_job(),
                &mut |_| {},
                |prepared, root, path| {
                    prepared.publish_with(root, path, |file, path| {
                        let staged = file.path().to_owned();
                        std::fs::remove_file(&staged).unwrap();
                        std::fs::write(&staged, b"restored synthetic bytes").unwrap();
                        *restored.borrow_mut() = Some(staged);
                        if linked {
                            file.persist_noclobber(path)
                        } else {
                            Err(unsupported(file))
                        }
                    })
                },
            );
            let restored = restored.into_inner().unwrap();
            let ledger = Store::cache(&cache, fx.lib.root())
                .read(&Owner::Meeting(id))
                .unwrap();
            if linked {
                assert!(result.is_err(), "linked: {result:?}");
                assert!(ledger.is_none_or(|l| l.entries.is_empty()), "nothing ready");
            } else {
                assert_eq!(
                    std::fs::read(&restored).unwrap(),
                    b"restored synthetic bytes",
                    "the restored file stays"
                );
                let ledger = ledger.unwrap();
                let published = cache.join(&ledger.entries[0].path);
                assert_eq!(&std::fs::read(published).unwrap()[..4], b"RIFF");
            }
        }
    }

    /// A worker whose lease was reclaimed while it decoded publishes no
    /// playback cache and leaves no staged file behind.
    #[test]
    fn a_playback_cache_whose_lease_was_lost_publishes_nothing() {
        let fx = Fixture::new();
        let (_, job, cache) = playback_setup(&fx);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let holder = queue
            .claim(&fx.lib, &job, &FakeProcessProbe::new(100))
            .unwrap()
            .unwrap();
        let _taker = queue
            .claim(&fx.lib, &job, &FakeProcessProbe::new(200))
            .unwrap()
            .unwrap();
        let err = playback_job(
            &fx.env(),
            &cache,
            &holder,
            holder.claimed_job(),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err.code(), "lease_lost");
        assert!(
            playback_files(&cache).is_empty(),
            "{:?}",
            playback_files(&cache)
        );
    }

    /// A recording deleted while its playback cache was being prepared is
    /// never recreated in the cache; the job ends without it.
    #[test]
    fn a_deleted_recording_never_gets_its_playback_cache_back() {
        let fx = Fixture::new();
        let (meeting, job, cache) = playback_setup(&fx);
        fx.lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&meeting)?;
                m.recording.as_mut().unwrap().state = RecordingState::Deleted;
                tx.save_meeting(&m)
            })
            .unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let message =
            playback_job(&fx.env(), &cache, &lease, lease.claimed_job(), &mut |_| {}).unwrap();
        assert!(message.starts_with("skipped"), "{message}");
        assert!(
            playback_files(&cache).is_empty(),
            "{:?}",
            playback_files(&cache)
        );
        lease.release(&fx.lib).unwrap();
        assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
    }

    #[test]
    fn split_merged_voices_reembeds_clean_centroids_and_recognises_second_person() {
        use crate::import::{ImportOptions, import_file};
        use crate::testutil::models;
        use broscribe_core::ops;

        let fx = Fixture::new();
        let model = fx.config.profile.speaker_embedding.clone();
        assert!(
            fx.config
                .thresholds(&model)
                .and_then(|t| t.auto_name)
                .is_some()
        );

        let cache = fx._tmp.path().join("cache");
        let mut m = models();
        let s1 = SpeakerId::new(1).unwrap();

        // Enrol Ana (voice 0) and Bruno (voice 1) from separate clean meetings.
        let ana_wav = fx.wav("ana.wav", &[(Some(0), 4.0)]);
        let ana_out = import_file(&fx.env(), &mut m, &ana_wav, &ImportOptions::default()).unwrap();
        let ana = ops::with_index(&fx.lib, |tx, idx| {
            let samples = confirmation_samples(
                tx.library(),
                &fx.chain,
                m.embedder.as_ref(),
                &ana_out.meeting_id,
                s1,
            )?;
            ops::name_speaker(
                tx,
                idx,
                &ana_out.meeting_id,
                s1,
                "Ana Example",
                samples,
                &model,
            )
        })
        .unwrap();

        let bruno_wav = fx.wav("bruno.wav", &[(Some(3), 4.0)]);
        let bruno_out =
            import_file(&fx.env(), &mut m, &bruno_wav, &ImportOptions::default()).unwrap();
        let bruno = ops::with_index(&fx.lib, |tx, idx| {
            let samples = confirmation_samples(
                tx.library(),
                &fx.chain,
                m.embedder.as_ref(),
                &bruno_out.meeting_id,
                s1,
            )?;
            ops::name_speaker(
                tx,
                idx,
                &bruno_out.meeting_id,
                s1,
                "Bruno Example",
                samples,
                &model,
            )
        })
        .unwrap();

        let ana_vec = fx.lib.load_voiceprints(&ana.person_id).unwrap().embeddings[0]
            .vector()
            .unwrap();
        let bruno_vec = fx
            .lib
            .load_voiceprints(&bruno.person_id)
            .unwrap()
            .embeddings[0]
            .vector()
            .unwrap();
        let ab = identity::cosine(&ana_vec, &bruno_vec);
        assert!(
            ab < 0.5,
            "Ana and Bruno should be distinct voices, got cosine {ab}"
        );

        // Import a meeting containing Ana [0..3s] followed immediately by Bruno [3..6s].
        // Simulate diarization having merged both voices into a single S1 segment.
        let mixed_wav = fx.wav("mixed.wav", &[(Some(0), 3.0), (Some(3), 3.0)]);
        let mixed_out =
            import_file(&fx.env(), &mut m, &mixed_wav, &ImportOptions::default()).unwrap();
        let words = vec![
            schema::Word {
                text: "Ana".into(),
                start: 0.0,
                end: 1.5,
            },
            schema::Word {
                text: "speaks.".into(),
                start: 1.5,
                end: 3.0,
            },
            schema::Word {
                text: "Bruno".into(),
                start: 3.0,
                end: 4.5,
            },
            schema::Word {
                text: "replies.".into(),
                start: 4.5,
                end: 6.0,
            },
        ];
        fx.lib
            .write(|tx| {
                let mut meeting = tx.library().load_meeting(&mixed_out.meeting_id)?;
                let track = meeting.speakers[0].track.clone();
                let mut sp1 = schema::Speaker::new(s1, &track);
                sp1.talk_s = 6.0;
                sp1.clean_speech = vec![[0.0, 6.0]];
                sp1.centroid = meeting.speakers[0].centroid.clone();
                meeting.speakers = vec![sp1];
                meeting.segments = vec![schema::Segment {
                    id: 0,
                    track,
                    speaker: Some(s1),
                    start: 0.0,
                    end: 6.0,
                    text: "Ana speaks. Bruno replies.".into(),
                    original_text: None,
                    words,
                    speech_overlap: Vec::new(),
                }];
                tx.save_meeting(&meeting)?;
                Index::open(tx.root())?.upsert_meeting(tx, &meeting)
            })
            .unwrap();

        // Confirm S1 as Ana before splitting — this stores a contaminated [0..6s] sample.
        ops::with_index(&fx.lib, |tx, idx| {
            let samples = confirmation_samples(
                tx.library(),
                &fx.chain,
                m.embedder.as_ref(),
                &mixed_out.meeting_id,
                s1,
            )?;
            ops::name_speaker(
                tx,
                idx,
                &mixed_out.meeting_id,
                s1,
                "Ana Example",
                samples,
                &model,
            )
        })
        .unwrap();
        super::tests::run(&fx, &cache);

        // Now split the merged line at word 2 ("Bruno", t = 3.0s) into a new voice!
        let before_split = fx.lib.load_meeting(&mixed_out.meeting_id).unwrap();
        let spec =
            ops::plan_line_split(&before_split, &[0], 2, ops::SplitSpeakerTarget::NewSpeaker)
                .unwrap();
        let outcome = ops::with_index(&fx.lib, |tx, idx| {
            ops::split_transcript_line(tx, idx, &mixed_out.meeting_id, &spec, &model)
        })
        .unwrap();
        assert!(outcome.speaker_created);
        assert!(outcome.voiceprints_withdrawn >= 1);
        assert!(outcome.reembed_queued);

        // Run the background worker: it refreshes centroids for S1 and S2, refreshes
        // Ana's confirmation sample using only [0..3s], and runs reidentify.
        let (summary, events) = super::tests::run(&fx, &cache);
        assert!(summary.done >= 2, "{events:?}");

        let after = fx.lib.load_meeting(&mixed_out.meeting_id).unwrap();
        let sp1 = after.speaker(s1).unwrap();
        let sp2 = after.speaker(outcome.new_speaker).unwrap();
        // S1 has a clean voice-0 centroid, S2 has a clean voice-1 centroid.
        let c1 = sp1
            .centroid
            .as_ref()
            .expect("S1 centroid refreshed")
            .vector()
            .unwrap();
        let c2 = sp2
            .centroid
            .as_ref()
            .expect("S2 centroid computed")
            .vector()
            .unwrap();
        assert!(identity::cosine(&c1, &ana_vec) > 0.9, "S1 matches Ana");
        assert!(identity::cosine(&c2, &bruno_vec) > 0.9, "S2 matches Bruno");
        assert!(identity::cosine(&c1, &c2) < 0.5, "S1 and S2 are distinct");

        // Reidentify automatically recognised S2 as Bruno!
        assert_eq!(sp2.person_id.as_ref(), Some(&bruno.person_id));
        assert_eq!(sp2.assignment, Assignment::Auto);

        // Ana's samples from this meeting cover only [0..3s] (no Bruno contamination).
        let ana_vps = fx.lib.load_voiceprints(&ana.person_id).unwrap();
        let mixed_samples: Vec<_> = ana_vps
            .embeddings
            .iter()
            .filter(|vp| vp.source.meeting_id.as_ref() == Some(&mixed_out.meeting_id))
            .collect();
        assert!(!mixed_samples.is_empty());
        assert!(
            mixed_samples.iter().all(|vp| vp.source.end <= 3.05),
            "Ana's samples must not include Bruno's audio: {mixed_samples:?}"
        );
    }

    #[test]
    fn split_centroid_job_never_rebuilds_a_forgotten_voice_and_drops_stale_in_flight_confirmation()
    {
        use crate::import::{ImportOptions, import_file};
        use crate::testutil;
        use broscribe_core::ops;

        let fx = Fixture::new();
        let cache = fx._tmp.path().join("cache");
        let model = fx.config.profile.speaker_embedding.clone();
        let mut m = testutil::models();

        // Import a meeting with voice 0 [0..3s] and voice 3 [3..6s] merged on one segment.
        let wav = fx.wav("merged.wav", &[(Some(0), 3.0), (Some(3), 3.0)]);
        let out = import_file(&fx.env(), &mut m, &wav, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let mut meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
        meeting.speakers.truncate(1);
        meeting.speakers[0].id = s1;
        meeting.speakers[0].clean_speech = vec![[0.0, 6.0]];
        meeting.speakers[0].talk_s = 6.0;
        let audio = testutil::conversation(&[(Some(0), 3.0), (Some(3), 3.0)]);
        meeting.speakers[0].centroid =
            crate::analyze::centroid_of(&audio, &[(0.0, 6.0)], m.embedder.as_ref()).unwrap();
        meeting.segments = vec![schema::Segment {
            id: 0,
            track: "t0".into(),
            speaker: Some(s1),
            start: 0.0,
            end: 6.0,
            text: "First voice. Second voice.".into(),
            original_text: None,
            words: vec![
                schema::Word {
                    text: "First".into(),
                    start: 0.0,
                    end: 1.5,
                },
                schema::Word {
                    text: "voice.".into(),
                    start: 1.5,
                    end: 3.0,
                },
                schema::Word {
                    text: "Second".into(),
                    start: 3.0,
                    end: 4.5,
                },
                schema::Word {
                    text: "voice.".into(),
                    start: 4.5,
                    end: 6.0,
                },
            ],
            speech_overlap: Vec::new(),
        }];
        fx.lib
            .write(|tx| {
                tx.save_meeting(&meeting)?;
                Index::rebuild(tx)
            })
            .unwrap();

        let ana = ops::with_index(&fx.lib, |tx, idx| {
            let samples = confirmation_samples(
                tx.library(),
                &fx.chain,
                m.embedder.as_ref(),
                &out.meeting_id,
                s1,
            )?;
            ops::name_speaker(tx, idx, &out.meeting_id, s1, "Ana Example", samples, &model)
        })
        .unwrap();
        // Capture pre-split confirmation samples (covering [0..6s]) before splitting.
        let pre_split_samples =
            confirmation_samples(&fx.lib, &fx.chain, m.embedder.as_ref(), &out.meeting_id, s1)
                .unwrap();
        assert!(!pre_split_samples.is_empty());

        // Split [0..6s] at word 2 (3.0s) — queues centroid refresh & deferred reconfirm for S1.
        let before_split = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let spec =
            ops::plan_line_split(&before_split, &[0], 2, ops::SplitSpeakerTarget::NewSpeaker)
                .unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::split_transcript_line(tx, idx, &out.meeting_id, &spec, &model)
        })
        .unwrap();

        // An in-flight confirmation job that sampled [0..6s] before the split must NOT commit.
        let confirm = ConfirmInput {
            meeting_id: out.meeting_id.clone(),
            speaker_id: s1,
            person_id: ana.person_id.clone(),
            model: model.clone(),
        };
        // Temporarily restore a dummy centroid so confirmation_meeting doesn't short-circuit first,
        // exercising the range-ownership filter directly.
        fx.lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&out.meeting_id)?;
                m.speaker_mut(s1).unwrap().centroid =
                    Some(schema::Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 1));
                tx.save_meeting(&m)
            })
            .unwrap();
        let commit = |publication_revision| {
            let (message, target, _) = fx
                .lib
                .write(|tx| {
                    commit_confirmation(
                        tx,
                        &confirm,
                        &model,
                        &before_split,
                        &pre_split_samples,
                        &ConfirmationPublication {
                            publication_revision,
                            ..Default::default()
                        },
                    )
                })
                .unwrap();
            (message, target.is_some())
        };
        let original = TranscriptRevision::capture(&before_split).unwrap();
        assert!(commit(None).0.starts_with("skipped"));
        assert!(commit(Some(original)).0.starts_with("skipped"));
        // Even a current revision cannot authorize the old combined audio.
        let current =
            TranscriptRevision::capture(&fx.lib.load_meeting(&out.meeting_id).unwrap()).unwrap();
        // With nothing to learn, the recording need not wait any longer.
        assert_eq!(
            commit(Some(current)),
            ("no eligible audio to sample".into(), true)
        );
        // Restore centroid to None, then run forget-voice for Ana BEFORE queue work runs.
        fx.lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&out.meeting_id)?;
                m.speaker_mut(s1).unwrap().centroid = None;
                tx.save_meeting(&m)
            })
            .unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, ana.person_id.as_str())
        })
        .unwrap();

        // Now run the queued centroid worker: S1 (Ana, forgotten) must stay centroid=None
        // and Ana must stay with 0 voiceprints, while S2 (unnamed) still gets its centroid.
        let _ = super::tests::run(&fx, &cache);
        let after = fx.lib.load_meeting(&out.meeting_id).unwrap();
        assert!(
            after.speaker(s1).unwrap().centroid.is_none(),
            "forgotten voice centroid must not be recreated"
        );
        assert!(
            fx.lib
                .load_voiceprints(&ana.person_id)
                .unwrap()
                .embeddings
                .is_empty(),
            "forgotten voice must not receive new confirmation samples"
        );
        assert!(
            after
                .speaker(SpeakerId::new(2).unwrap())
                .unwrap()
                .centroid
                .is_some(),
            "unforgotten newly split speaker still receives its centroid"
        );
    }

    #[test]
    fn merge_never_rebuilds_a_forgotten_voice_through_worker_undo_or_redo() {
        use crate::import::{ImportOptions, import_file};
        use crate::testutil;
        use broscribe_core::ops;

        let fx = Fixture::new();
        let cache = fx._tmp.path().join("cache");
        let model = fx.config.profile.speaker_embedding.clone();
        let mut m = testutil::models();

        let wav = fx.wav("forgotten-merge.wav", &[(Some(0), 3.0), (Some(1), 3.0)]);
        let out = import_file(&fx.env(), &mut m, &wav, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();

        let ana = ops::with_index(&fx.lib, |tx, idx| {
            let samples = confirmation_samples(
                tx.library(),
                &fx.chain,
                m.embedder.as_ref(),
                &out.meeting_id,
                s1,
            )?;
            ops::name_speaker(
                tx,
                idx,
                &out.meeting_id,
                s1,
                "Synthetic Ana",
                samples,
                &model,
            )
        })
        .unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, ana.person_id.as_str())
        })
        .unwrap();

        let before_merge = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let spec = ops::plan_line_merge(&before_merge, &[0], ops::MergeKeep::First).unwrap();
        let (_outcome, edit) = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &model, |tx, idx| {
                ops::merge_transcript_lines(
                    tx,
                    idx,
                    &out.meeting_id,
                    &spec,
                    &model,
                    &fx.config.live,
                )
            })
        })
        .unwrap();
        let mut edit = edit.expect("merge produces Undo receipt");

        let _ = super::tests::run(&fx, &cache);
        let after_merge = fx.lib.load_meeting(&out.meeting_id).unwrap();
        assert!(after_merge.speaker(s1).unwrap().centroid.is_none());
        assert!(
            fx.lib
                .load_voiceprints(&ana.person_id)
                .unwrap()
                .embeddings
                .is_empty()
        );
        assert!(after_merge.speaker(s2).is_none());

        edit.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        let after_undo = fx.lib.load_meeting(&out.meeting_id).unwrap();
        assert!(after_undo.speaker(s1).unwrap().centroid.is_none());
        assert!(
            fx.lib
                .load_voiceprints(&ana.person_id)
                .unwrap()
                .embeddings
                .is_empty()
        );

        edit.replay(&fx.lib, true).unwrap();
        let _ = super::tests::run(&fx, &cache);
        let after_redo = fx.lib.load_meeting(&out.meeting_id).unwrap();
        assert!(after_redo.speaker(s1).unwrap().centroid.is_none());
        assert!(
            fx.lib
                .load_voiceprints(&ana.person_id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn chained_merges_keep_pending_line_confirmations() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        // Join from the left, or from the right when both earlier lines
        // already carry the same explicit correction on different speakers.
        for (first_join, drop_correction) in [(0, false), (1, false), (0, true)] {
            let fx = Fixture::new();
            let cache = fx._tmp.path().join("cache");
            let model = fx.config.profile.speaker_embedding.clone();
            let wav = fx.wav(
                "chained.wav",
                &[
                    (Some(0), 4.0),
                    (None, 1.0),
                    (Some(1), 4.0),
                    (None, 1.0),
                    (Some(2), 4.0),
                ],
            );
            let out = import_file(
                &fx.env(),
                &mut crate::testutil::models(),
                &wav,
                &ImportOptions::default(),
            )
            .unwrap();
            let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
            let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Ana");
            let lines: Vec<_> = meeting
                .segments
                .iter()
                .map(ops::segment_fingerprint)
                .collect();
            assert_eq!(lines.len(), 3);
            ops::with_index(&fx.lib, |tx, idx| {
                tx.save_person(&person)?;
                idx.upsert_person(tx, &person)?;
                ops::set_utterance_people(
                    tx,
                    idx,
                    &meeting.id,
                    &lines[..=first_join],
                    Some(person.id.as_str()),
                    &model,
                )?;
                Ok(())
            })
            .unwrap();
            let _ = super::tests::run(&fx, &cache);
            let merge_next = |segment, keep| {
                ops::with_index(&fx.lib, |tx, idx| {
                    let current = tx.load_meeting(&meeting.id)?;
                    let spec = ops::plan_line_merge(&current, &[segment], keep)?;
                    ops::record_review_edit(tx, idx, &model, |tx, idx| {
                        ops::merge_transcript_lines(
                            tx,
                            idx,
                            &meeting.id,
                            &spec,
                            &model,
                            &fx.config.live,
                        )
                    })
                })
                .unwrap()
                .1
                .unwrap()
            };
            let mut first = merge_next(first_join as u32, ops::MergeKeep::First);
            let check = |count| {
                let _ = super::tests::run(&fx, &cache);
                let learned = fx.lib.load_voiceprints(&person.id).unwrap();
                assert_eq!(learned.embeddings.len(), count);
                for line in &lines[..count] {
                    assert!(
                        learned
                            .embeddings
                            .iter()
                            .any(|vp| vp.source.line.as_ref() == Some(line))
                    );
                }
            };
            if drop_correction {
                // B was learned between two edits. Redo its withdrawal both
                // before and after the first merge's worker learns B again.
                let mut replay = |second: &mut ops::ReviewEdit, remaining| {
                    check(remaining);
                    for finish_first in [false, true] {
                        second.replay(&fx.lib, false).unwrap();
                        first.replay(&fx.lib, false).unwrap();
                        check(1);
                        first.replay(&fx.lib, true).unwrap();
                        if finish_first {
                            check(2);
                        }
                        second.replay(&fx.lib, true).unwrap();
                        check(remaining);
                    }
                };
                check(2);
                let mut second = merge_next(0, ops::MergeKeep::Second);
                replay(&mut second, 0);
                second.replay(&fx.lib, false).unwrap();
                check(2);
                let mut clear = ops::with_index(&fx.lib, |tx, idx| {
                    ops::record_review_edit(tx, idx, &model, |tx, idx| {
                        ops::set_utterance_people(tx, idx, &meeting.id, &lines[1..2], None, &model)
                    })
                })
                .unwrap()
                .1
                .unwrap();
                replay(&mut clear, 1);
                // A separate decision in People must survive both the
                // receipt and the worker scheduled by attribution replay.
                clear.replay(&fx.lib, false).unwrap();
                check(2);
                let removed = fx
                    .lib
                    .load_voiceprints(&person.id)
                    .unwrap()
                    .embeddings
                    .into_iter()
                    .find(|p| p.source.line.as_ref() == Some(&lines[1]))
                    .unwrap();
                fx.lib
                    .write(|tx| ops::remove_voice_sample(tx, &person.id, &removed.id))
                    .unwrap();
                clear.replay(&fx.lib, true).unwrap();
                clear.replay(&fx.lib, false).unwrap();
                check(1);
                assert!(
                    fx.lib
                        .load_voiceprints(&person.id)
                        .unwrap()
                        .explicitly_removed(&removed)
                );
                continue;
            }
            let mut second = merge_next(0, ops::MergeKeep::First);
            check(3);
            second.replay(&fx.lib, false).unwrap();
            check(2 + first_join);
            second.replay(&fx.lib, true).unwrap();
            check(3);
        }
    }

    fn three_turns_with_confirmed_first() -> (Fixture, MeetingId, PersonId) {
        confirmed_first_with_turns(&[1, 2, 3])
    }

    fn confirmed_first_with_turns(labels: &[u32]) -> (Fixture, MeetingId, PersonId) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;

        let fx = Fixture::new();
        let model = fx.config.profile.speaker_embedding.clone();
        let tones: Vec<_> = labels
            .iter()
            .map(|&s| (Some(s as usize - 1), 3.0))
            .collect();
        let wav = fx.wav("redo-merge.wav", &tones);
        let mut models = crate::testutil::models();
        let out = import_file(&fx.env(), &mut models, &wav, &ImportOptions::default()).unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        fx.lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&out.meeting_id)?;
                let centroid = meeting.speaker(s1).unwrap().centroid.clone().unwrap();
                set_test_turns(&mut meeting, labels);
                meeting.speaker_mut(s1).unwrap().centroid = Some(centroid);
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let person = ops::with_index(&fx.lib, |tx, idx| {
            let samples = confirmation_samples(
                tx.library(),
                &fx.chain,
                models.embedder.as_ref(),
                &out.meeting_id,
                s1,
            )?;
            ops::name_speaker(
                tx,
                idx,
                &out.meeting_id,
                s1,
                "Synthetic Ana",
                samples,
                &model,
            )
        })
        .unwrap()
        .person_id;
        (fx, out.meeting_id, person)
    }

    #[test]
    fn replay_unconfirm_preserves_a_sample_removed_in_people() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let original = fx.lib.load_voiceprints(&person).unwrap().embeddings[0].clone();
        let kept = fx.lib.person_dir(&person).join("identity-checks.json");
        let entry = format!("sample/{}/{model}", original.id);
        fsutil::write_json_atomic(&kept, &serde_json::json!({entry: "kept"})).unwrap();
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::unconfirm_speaker(
                    tx,
                    idx,
                    &id,
                    SpeakerId::new(1).unwrap(),
                    Some(person.as_str()),
                    model,
                    None,
                )
            })
        })
        .unwrap()
        .1
        .unwrap();
        edit.replay(&fx.lib, false).unwrap();
        assert!(kept.exists());
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person, &original.id))
            .unwrap();
        assert!(!kept.exists());
        for redo in [true, false] {
            edit.replay(&fx.lib, redo).unwrap();
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            let prints = fx.lib.load_voiceprints(&person).unwrap();
            assert!(prints.explicitly_removed(&original));
            assert!(prints.embeddings.is_empty());
            assert!(!kept.exists());
        }
    }

    #[test]
    fn legacy_split_after_forget_cannot_renew_its_own_permission() {
        use broscribe_core::{live_identity, ops};
        let (fx, id, person) = three_turns_with_confirmed_first();
        let first = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())?;
            let mut meeting = tx.load_meeting(&id)?;
            // Before the upgrade, Forget kept the name but wrote only the
            // person tombstone. A subsequent split copied that very stamp.
            meeting.speaker_forget_revisions.clear();
            tx.save_meeting(&meeting)?;
            let target = ops::SplitSpeakerTarget::Speaker { speaker_id: first };
            let spec = ops::plan_line_split(&meeting, &[2], 2, target)?;
            ops::split_transcript_line(tx, idx, &id, &spec, model)?;
            let split = tx.load_meeting(&id)?;
            let fence = live_identity::forget_fence(tx.library(), person.as_str())?;
            assert_ne!(fence, live_identity::NEVER_FORGOTTEN);
            assert!(split.speaker(first).unwrap().centroid.is_none());
            let input = serde_json::json!({
                "meeting_id": id, "model": model, "speaker_namespace": split.speaker_namespace,
                "speakers": [first], "forget_fences": {"S1": [person, fence]},
                "person_forget_fences": live_identity::forget_fences(tx.library())?,
                "reconfirm_speakers": {"S1": [person, fence]},
                "publication_revision": TranscriptRevision::capture(&split)?,
            });
            queue.enqueue(tx, CONFIRM_KIND, &format!("{id}/centroids/legacy"), input)
        })
        .unwrap();
        let (_, events) = run_job(&fx, &job);
        assert!(!events.iter().any(|e| e.event == WorkerEventKind::Progress));
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert!(meeting.speaker(first).unwrap().centroid.is_none());
        assert!(meeting.pending_confirmations.is_empty());
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );

        // An already queued child with the same stamp cannot pass consent
        // to the next merge either.
        ops::with_index(&fx.lib, |tx, idx| {
            let input = serde_json::json!({
                "meeting_id": id, "model": model, "speaker_id": first, "person_id": person,
                "forget_fence": live_identity::forget_fence(tx.library(), person.as_str())?,
                "publication_revision": TranscriptRevision::capture(&meeting)?,
            });
            queue.enqueue(
                tx,
                CONFIRM_KIND,
                &format!("{id}/reconfirm/legacy/S1"),
                input,
            )?;
            let spec = ops::plan_line_merge(&meeting, &[0], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
        })
        .unwrap();
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let merged = fx.lib.load_meeting(&id).unwrap();
        assert!(merged.speaker(first).unwrap().centroid.is_none());
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn legacy_split_line_after_forget_cannot_teach_a_voice_or_authorize_a_merge() {
        use broscribe_core::{live_identity, ops};
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let job = ops::with_index(&fx.lib, |tx, idx| {
            let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[fp], Some(person.as_str()), model)?;
            ops::forget_voice(tx, idx, person.as_str())?;
            let mut spec = ops::plan_line_split(
                &tx.load_meeting(&id)?,
                &[1],
                1,
                ops::SplitSpeakerTarget::NewSpeaker,
            )?;
            spec.split_segment.as_mut().unwrap().split_at_s = Some(5.0);
            ops::split_transcript_line(tx, idx, &id, &spec, model)?;
            let split = tx.load_meeting(&id)?;
            // Older versions queued the retained half with the latest forget
            // stamp, even when nobody had confirmed the line again.
            let line = &split.utterance_people[0];
            let input = LineConfirmationInput {
                meeting_id: id.clone(),
                person_id: person.clone(),
                model: model.clone(),
                speaker_namespace: split.speaker_namespace.clone(),
                forget_fence: live_identity::forget_fence(tx.library(), person.as_str())?,
                track: line.track.clone(),
                lines: vec![line.clone()],
            };
            assert!(!input.clean_ranges(&split, line).is_empty());
            Queue::open(tx.root())?.enqueue_confirmation(
                tx,
                &format!("{id}/line/legacy"),
                serde_json::json!(input),
                &TranscriptRevision::capture(&split)?,
            )
        })
        .unwrap();
        correct_segment(&fx, &id, model, 1);
        let (summary, events) = run_job(&fx, &job);
        assert_eq!(summary.done, 1);
        let samples = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
        assert!(samples().is_empty());
        assert!(!events.iter().any(|e| e.event == WorkerEventKind::Progress));
        ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[1], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
        })
        .unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(samples().is_empty());
    }

    #[test]
    fn legacy_centroid_without_promotion_time_keeps_the_centroid_and_requests_review() {
        use broscribe_core::{live_identity, ops};
        let (fx, id, person) = three_turns_with_confirmed_first();
        let speaker = SpeakerId::new(2).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx.lib.write(|tx| {
            let mut meeting = tx.load_meeting(&id)?;
            set_test_turns(&mut meeting, &[1, 2, 2]);
            mark_live_lines(&mut meeting, 1..3, &person);
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            assert!(meeting.speaker(speaker).unwrap().live_promotion.is_some());
            tx.save_meeting(&meeting)?;
            let input = serde_json::json!({
                "meeting_id": id, "model": fx.config.profile.speaker_embedding,
                "speaker_namespace": meeting.speaker_namespace, "speakers": [speaker],
                "reconfirm_speakers": { (speaker.to_string()): [person, live_identity::NEVER_FORGOTTEN] },
                "publication_revision": TranscriptRevision::capture(&meeting)?,
            });
            queue.enqueue(tx, CONFIRM_KIND, &format!("{id}/centroids/legacy"), input)
        }).unwrap();
        let before = fx.lib.load_voiceprints(&person).unwrap();
        run_job(&fx, &job);
        let job = queue.get(&job).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert!(!job.claimable_state());
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert!(meeting.speaker(speaker).unwrap().centroid.is_some());
        assert!(meeting.pending_confirmations.is_empty());
        assert_eq!(queue.list(CONFIRM_KIND).unwrap().len(), 1);
        // Replay the same input after publication, as on a retry following
        // failed indexing. No centroid needs extraction this time.
        let retry = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    CONFIRM_KIND,
                    &format!("{id}/centroids/retry"),
                    job.input,
                )
            })
            .unwrap();
        run_job(&fx, &retry);
        let retry = queue.get(&retry).unwrap();
        assert_eq!(retry.state, JobState::Failed);
        assert!(!retry.claimable_state());
        assert_eq!(fx.lib.load_voiceprints(&person).unwrap(), before);
    }

    #[test]
    fn stale_legacy_centroid_request_surfaces_for_review_after_a_note() {
        let (fx, id, _) = three_turns_with_confirmed_first();
        let speaker = SpeakerId::new(2).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = fx
            .lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                let input = serde_json::json!({
                    "meeting_id": id,
                    "model": fx.config.profile.speaker_embedding,
                    "speaker_namespace": meeting.speaker_namespace,
                    "speakers": [speaker],
                    "publication_revision": TranscriptRevision::capture(&meeting)?,
                });
                let job =
                    queue.enqueue(tx, CONFIRM_KIND, &format!("{id}/centroids/legacy"), input)?;
                meeting.notes.push(schema::Note {
                    at_s: 2.0,
                    text: "A later synthetic note".into(),
                });
                tx.save_meeting(&meeting)?;
                Ok(job)
            })
            .unwrap();
        run_job(&fx, &job);
        let job = queue.get(&job).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert!(!job.claimable_state());
        assert!(
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(speaker)
                .unwrap()
                .centroid
                .is_none()
        );
    }

    fn run_centroid_refresh(fx: &Fixture) {
        let first = SpeakerId::new(1).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let parent = queue
            .list(CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .find(|job| job.key.contains("/centroids/"))
            .unwrap();
        run_job(fx, &parent.id);
        assert!(
            queue
                .list(CONFIRM_KIND)
                .unwrap()
                .iter()
                .any(|job| job.input["speaker_id"] == first.to_string()
                    && job.state == JobState::Queued)
        );
    }

    fn merge_profiles(
        fx: &Fixture,
        keep: &PersonId,
        source: &PersonId,
    ) -> broscribe_core::ops::ReviewEdit {
        use broscribe_core::ops;
        let model = &fx.config.profile.speaker_embedding;
        let pair = ops::PersonPair::new(keep.clone(), source.clone());
        let request = ops::MergePeople {
            revision: ops::preview_person_merge(&fx.lib, &pair, model)
                .unwrap()
                .revision,
            keep: keep.clone(),
            source: source.clone(),
        };
        ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_people(tx, idx, &request, model, None)
            })
        })
        .unwrap()
        .1
        .unwrap()
    }

    fn forgotten_profiles(legacy: bool) -> (Fixture, MeetingId, PersonId, PersonId) {
        use broscribe_core::ops;
        let (fx, id, source) = three_turns_with_confirmed_first();
        let keep = ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, source.as_str())?;
            if legacy {
                // Older libraries stored the decision only on the source profile.
                let mut meeting = tx.load_meeting(&id)?;
                meeting.speaker_forget_revisions.clear();
                tx.save_meeting(&meeting)?;
            }
            ops::add_person(
                tx,
                idx,
                &ops::NewPersonSpec {
                    name: "Synthetic Bo".into(),
                    emails: vec![],
                    notes: String::new(),
                    ..ops::NewPersonSpec::default()
                },
            )
        })
        .unwrap()
        .id;
        (fx, id, source, keep)
    }

    #[test]
    fn undo_profile_merge_cannot_leave_later_confirmation_on_the_survivor() {
        use broscribe_core::ops;
        let (fx, id, source) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let speaker = SpeakerId::new(2).unwrap();
        let keep = ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, speaker, source.as_str(), vec![], model)?;
            ops::name_speaker(
                tx,
                idx,
                &id,
                SpeakerId::new(3).unwrap(),
                "Synthetic Bo",
                vec![],
                model,
            )
        })
        .unwrap()
        .person_id;
        let mut merge = merge_profiles(&fx, &keep, &source);
        // No centroid and no prior Forget. The worker alone supplies the
        // samples and a repeat in the session must still be reversible.
        let original = fx.lib.load_voiceprints(&keep).unwrap();
        let mut renewal = confirm_in_session(&fx, &id, speaker, &keep);
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        assert_ne!(fx.lib.load_voiceprints(&keep).unwrap(), original);
        renewal.replay(&fx.lib, false).unwrap();
        assert_eq!(fx.lib.load_voiceprints(&keep).unwrap(), original);
        let samples = confirmation_samples(
            &fx.lib,
            &fx.chain,
            crate::testutil::models().embedder.as_ref(),
            &id,
            speaker,
        )
        .unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, speaker, keep.as_str(), samples, model)
        })
        .unwrap();
        let before = fx.lib.load_voiceprints(&keep).unwrap();
        assert!(
            before
                .embeddings
                .iter()
                .any(|vp| vp.source.speaker_id == Some(speaker))
        );
        assert_eq!(
            merge.clone().replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        // A later line correction can contradict the sample without
        // removing it from the survivor or changing its speaker.
        ops::with_index(&fx.lib, |tx, idx| {
            let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Kit"), model)
        })
        .unwrap();
        assert_eq!(fx.lib.load_voiceprints(&keep).unwrap(), before);
        let corrected = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(
            merge.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), corrected);
        assert_eq!(fx.lib.load_voiceprints(&keep).unwrap(), before);
    }

    fn confirm_in_session(
        fx: &Fixture,
        id: &MeetingId,
        speaker: SpeakerId,
        person: &PersonId,
    ) -> broscribe_core::ops::ReviewEdit {
        use broscribe_core::ops;
        let model = &fx.config.profile.speaker_embedding;
        ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::name_speaker(tx, idx, id, speaker, person.as_str(), vec![], model)?;
                let input = ConfirmInput {
                    meeting_id: id.clone(),
                    speaker_id: speaker,
                    person_id: person.clone(),
                    model: model.clone(),
                };
                let revision = TranscriptRevision::capture(&tx.load_meeting(id)?)?;
                Queue::open(tx.root())?.enqueue_confirmation(
                    tx,
                    &input.key(),
                    input.to_json(),
                    &revision,
                )
            })
        })
        .unwrap()
        .1
        .expect("a new learning decision needs its own Undo")
    }

    #[test]
    fn undo_repeated_confirmation_resumes_the_first_renewal_after_forget() {
        use broscribe_core::ops;
        for forget_again in [false, true] {
            let (fx, id, person) = three_turns_with_confirmed_first();
            let speaker = SpeakerId::new(1).unwrap();
            let model = &fx.config.profile.speaker_embedding;
            let forget = || {
                ops::with_index(&fx.lib, |tx, idx| {
                    ops::forget_voice(tx, idx, person.as_str())
                })
                .unwrap();
            };
            let drain = || {
                let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
                fx.lib.load_voiceprints(&person).unwrap().embeddings.len()
            };
            forget();
            let mut first = confirm_in_session(&fx, &id, speaker, &person);
            let pending = || {
                Queue::open(fx.lib.root())
                    .unwrap()
                    .list(CONFIRM_KIND)
                    .unwrap()
                    .into_iter()
                    .filter(Job::claimable_state)
                    .map(|job| (job.key, job.input))
                    .collect::<Vec<_>>()
            };
            let original = pending();
            assert_eq!(original.len(), 1);
            let mut repeat = confirm_in_session(&fx, &id, speaker, &person);
            assert_eq!(drain(), 1);
            repeat.replay(&fx.lib, false).unwrap();
            let meeting = fx.lib.load_meeting(&id).unwrap();
            let sp = meeting.speaker(speaker).unwrap();
            assert!(sp.centroid.is_none());
            assert!(
                fx.lib
                    .load_voiceprints(&person)
                    .unwrap()
                    .embeddings
                    .is_empty()
            );
            assert!(!ops::speaker_voice_is_forgotten(&fx.lib, &meeting, sp, model).unwrap());
            assert_eq!(pending(), original);
            if forget_again {
                forget();
                assert_eq!(drain(), 0);
                assert_eq!(
                    repeat.replay(&fx.lib, true).unwrap_err().code(),
                    "identity_edit_changed"
                );
            } else {
                first.replay(&fx.lib, false).unwrap();
                assert_eq!(drain(), 0);
                first.replay(&fx.lib, true).unwrap();
                assert_eq!(drain(), 1);
                repeat.replay(&fx.lib, true).unwrap();
                repeat.replay(&fx.lib, false).unwrap();
                assert!(pending().is_empty());
                assert_eq!(drain(), 1);
            }
        }
    }

    #[test]
    fn undo_rename_resumes_the_previous_persons_pending_confirmation() {
        check_displaced_name(false);
    }

    #[test]
    fn undo_unconfirm_resumes_the_previous_persons_pending_confirmation() {
        check_displaced_name(true);
    }

    fn check_displaced_name(unconfirm: bool) {
        use broscribe_core::ops;
        let (fx, id, first) = three_turns_with_confirmed_first();
        let speaker = SpeakerId::new(1).unwrap();
        let other = schema::Person::new(fx.lib.new_person_id(), "Synthetic Kit");
        ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&other)?;
            ops::forget_voice(tx, idx, first.as_str())
        })
        .unwrap();
        let _first = confirm_in_session(&fx, &id, speaker, &first);
        let mut edit = if unconfirm {
            let model = &fx.config.profile.speaker_embedding;
            ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::unconfirm_speaker(tx, idx, &id, speaker, Some(first.as_str()), model, None)
                })
            })
            .unwrap()
            .1
            .unwrap()
        } else {
            confirm_in_session(&fx, &id, speaker, &other.id)
        };
        let drain = || {
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            [&first, &other.id].map(|p| fx.lib.load_voiceprints(p).unwrap().embeddings.len())
        };
        let after = if unconfirm { [0, 0] } else { [0, 1] };
        assert_eq!(drain(), after);
        for redo in [false, true, false] {
            edit.replay(&fx.lib, redo).unwrap();
            assert_eq!(drain(), if redo { after } else { [1, 0] });
        }
    }

    #[test]
    fn undo_repeat_excludes_a_removed_part_of_a_model_split_turn() {
        check_repeated_confirmation(1, true);
    }

    #[test]
    fn undo_repeated_confirmation_restores_the_first_pending_centroid() {
        check_repeated_confirmation(0, false);
    }

    #[test]
    fn undo_repeated_confirmation_respects_turns_removed_in_people() {
        check_repeated_confirmation(1, false);
        check_repeated_confirmation(2, false);
    }

    // Keep the worker path intact, including its limit on the size of
    // individual embeddings. Only the time scale differs from a long turn.
    struct SixSecondModel;

    impl ModelProvider for SixSecondModel {
        fn load(&self, profile: &broscribe_core::config::Profile) -> Result<ModelSet> {
            FakeModelProvider::default().load(profile)
        }
        fn load_vad(&self, model: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
            FakeModelProvider::default().load_vad(model)
        }
        fn load_asr(&self, model: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
            FakeModelProvider::default().load_asr(model)
        }
        fn load_embedder(
            &self,
            model: &str,
        ) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
            let mut embedder = broscribe_models::fakes::ToneEmbedder::new(model, 16);
            embedder.max_samples = Some(6 * 16_000);
            Ok(Box::new(embedder))
        }
    }

    fn two_sample_speaker(model_split: bool) -> (Fixture, MeetingId, PersonId) {
        let (fx, id, person) = three_turns_with_confirmed_first();
        let first = SpeakerId::new(1).unwrap();
        fx.lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                let mut centroid = meeting.speaker(first).unwrap().centroid.clone().unwrap();
                if model_split {
                    // One run split at 4.5s, inside the second diarization interval.
                    set_test_turns(&mut meeting, &[1, 1, 1]);
                    centroid.ranges = vec![[0.0, 3.0], [3.5, 9.0]];
                } else {
                    set_test_turns(&mut meeting, &[1, 2, 1]);
                    centroid.ranges = vec![[0.0, 2.9], [6.1, 9.0]];
                }
                meeting.speaker_mut(first).unwrap().centroid = Some(centroid);
                tx.save_meeting(&meeting)?;
                tx.save_voiceprints(&Voiceprints::empty(person.clone()))
            })
            .unwrap();
        (fx, id, person)
    }

    #[test]
    fn legacy_removal_releases_only_explicitly_confirmed_track_and_range() {
        check_legacy_track_removal(false);
    }

    #[test]
    fn profile_merge_keeps_its_own_track_under_a_legacy_removal() {
        check_legacy_track_removal(true);
    }

    fn check_legacy_track_removal(merge: bool) {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let a = SpeakerId::new(1).unwrap();
        let b = SpeakerId::new(2).unwrap();
        let mut meeting = fx.lib.load_meeting(&id).unwrap();
        meeting.tracks = ["t0", "t1"]
            .map(|id| schema::Track {
                id: id.into(),
                role: schema::TrackRole::Participant,
            })
            .into();
        meeting.speaker_mut(b).unwrap().track = "t1".into();
        meeting.segments[1].track = "t1".into();
        let original = fx.lib.load_voiceprints(&person).unwrap().embeddings[0].clone();
        let source = schema::Person::new(fx.lib.new_person_id(), "Synthetic Robin");
        let owner = if merge { &source.id } else { &person };
        // This older sample predates reanalysis. Its speaker number no
        // longer proves which of the simultaneous tracks it came from.
        let mut old = original.clone();
        old.source.speaker_track = None;
        old.source.speaker_namespace = "previous".into();
        // Exercise both a partial renewal and a whole-track exception
        // that must survive a save and reload with an empty range list.
        let end = if merge { 3. } else { 5. };
        old.source.end = end;
        old.source.ranges = vec![[0., end as f32]];
        old.id = old
            .source
            .id_for(owner, &old.model, VoiceprintOrigin::of_meeting(&meeting));
        fx.lib
            .write(|tx| {
                tx.save_meeting(&meeting)?;
                if merge {
                    tx.save_person(&source)?;
                }
                let mut prints = Voiceprints::empty(owner.clone());
                prints.upsert(vec![old.clone()]);
                tx.save_voiceprints(&prints)?;
                ops::remove_voice_sample(tx, owner, &old.id)?;
                Ok(())
            })
            .unwrap();
        let mut removed = fx.lib.load_voiceprints(owner).unwrap();
        assert_eq!(removed.removed_speaker_ranges(&meeting, a), [(0., end)]);
        assert_eq!(removed.removed_speaker_ranges(&meeting, b), [(0., end)]);
        assert!(!removed.renew_confirmation(&original, |_, _| false));
        let mut edit = if merge {
            merge_profiles(&fx, &person, owner)
        } else {
            let edit = confirm_in_session(&fx, &id, a, &person);
            super::tests::run(&fx, &fx._tmp.path().join("cache"));
            edit
        };
        let check = || {
            let prints = fx.lib.load_voiceprints(&person).unwrap();
            assert!(prints.embeddings.iter().any(|e| e.id == original.id));
            assert!(!prints.explicitly_removed(&original));
            let remaining = prints.removed_speaker_ranges(&meeting, a);
            if merge {
                assert!(remaining.is_empty());
            } else {
                assert_eq!(remaining, [(3., end)]);
            }
            assert_eq!(prints.removed_speaker_ranges(&meeting, b), [(0., end)]);
        };
        check();
        edit.replay(&fx.lib, false).unwrap();
        let undone = fx.lib.load_voiceprints(owner).unwrap();
        assert_eq!(undone.removed_speaker_ranges(&meeting, a), [(0., end)]);
        assert_eq!(undone.removed_speaker_ranges(&meeting, b), [(0., end)]);
        edit.replay(&fx.lib, true).unwrap();
        check();
    }

    #[test]
    fn speaker_removals_follow_the_recording_track_across_overlapping_turns() {
        let (fx, id, person) = three_turns_with_confirmed_first();
        let mut meeting = fx.lib.load_meeting(&id).unwrap();
        let a = SpeakerId::new(1).unwrap();
        let b = SpeakerId::new(2).unwrap();
        meeting.speaker_mut(b).unwrap().track = "t1".into();
        let sample = |speaker, start, end| {
            sample_voiceprint(
                &person,
                &fx.config.profile.speaker_embedding,
                &meeting,
                speaker,
                &meeting.speaker_namespace,
                &ConfirmationSample {
                    start,
                    end,
                    vector: vec![0., 1.],
                    namespace: None,
                },
                VoiceprintKind::Confirmation,
            )
        };
        let original = sample(a, 0., 4.);
        assert_ne!(original.id, sample(b, 0., 4.).id);
        let mut prints = Voiceprints::empty(person.clone());
        prints.upsert(vec![original.clone()]);
        fx.lib
            .write(|tx| {
                tx.save_voiceprints(&prints)?;
                broscribe_core::ops::remove_voice_sample(tx, &person, &original.id)?;
                Ok(())
            })
            .unwrap();
        let mut prints = fx.lib.load_voiceprints(&person).unwrap();
        assert_eq!(prints.removed_speaker_ranges(&meeting, a), [(0., 4.)]);
        assert!(prints.removed_speaker_ranges(&meeting, b).is_empty());
        assert!(prints.renew_confirmation(&sample(b, 1., 5.), |_, _| true));
        assert_eq!(prints.removed_speaker_ranges(&meeting, a), [(0., 4.)]);
        assert!(!prints.renew_confirmation(&sample(a, 1., 5.), |_, _| false));
        assert!(prints.renew_confirmation(&sample(a, 1., 5.), |_, _| true));
        assert_eq!(prints.removed_speaker_ranges(&meeting, a), [(0., 1.)]);
    }

    #[test]
    fn removing_a_pending_centroid_blocks_its_queued_turns_until_confirmed_again() {
        for split in [false, true] {
            let (fx, id, person) = two_sample_speaker(split);
            let speaker = SpeakerId::new(1).unwrap();
            let drain =
                || work_queue(&fx.env(), &SixSecondModel, &options(&fx), &mut |_| {}).unwrap();
            let prints = || fx.lib.load_voiceprints(&person).unwrap();
            let _first = confirm_in_session(&fx, &id, speaker, &person);
            let fallback = prints().embeddings.remove(0);
            fx.lib
                .write(|tx| broscribe_core::ops::remove_voice_sample(tx, &person, &fallback.id))
                .unwrap();
            let removed = prints();
            assert!(removed.embeddings.is_empty());
            drain();
            assert_eq!(prints(), removed);
            let mut renewal = confirm_in_session(&fx, &id, speaker, &person);
            drain();
            assert_eq!(prints().embeddings.len(), 2);
            renewal.replay(&fx.lib, false).unwrap();
            assert!(prints().explicitly_removed(&fallback));
            assert!(prints().embeddings.is_empty());

            // Direct naming supplies the extracted turns in the same write.
            let model = &fx.config.profile.speaker_embedding;
            let embedder = SixSecondModel.load_embedder(model).unwrap();
            let turns =
                confirmation_samples(&fx.lib, &fx.chain, embedder.as_ref(), &id, speaker).unwrap();
            broscribe_core::ops::with_index(&fx.lib, |tx, idx| {
                broscribe_core::ops::name_speaker(
                    tx,
                    idx,
                    &id,
                    speaker,
                    person.as_str(),
                    turns,
                    model,
                )
            })
            .unwrap();
            assert_eq!(prints().embeddings.len(), 2);
            assert!(prints().removed_confirmations.is_empty());
        }
    }

    fn remove_in_session(
        fx: &Fixture,
        person: &PersonId,
        sample: &str,
    ) -> broscribe_core::ops::ReviewEdit {
        use broscribe_core::ops;
        let model = &fx.config.profile.speaker_embedding;
        ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, _| {
                ops::remove_voice_sample(tx, person, sample)
            })
        })
        .unwrap()
        .1
        .unwrap()
    }

    #[test]
    fn undo_centroid_removal_refuses_a_later_turn_removal_and_keeps_its_review_cleared() {
        use broscribe_core::ops;
        let (fx, id, person) = two_sample_speaker(true);
        let speaker = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let _first = confirm_in_session(&fx, &id, speaker, &person);
        let fallback = prints().embeddings.remove(0);
        let kept = fx.lib.person_dir(&person).join("identity-checks.json");
        let entry = format!("sample/{}/{model}", fallback.id);
        fsutil::write_json_atomic(&kept, &serde_json::json!({entry: "kept"})).unwrap();
        let mut removal = remove_in_session(&fx, &person, &fallback.id);
        assert!(!kept.exists());
        removal.replay(&fx.lib, false).unwrap();
        assert!(kept.exists());
        removal.replay(&fx.lib, true).unwrap();
        let mut other = confirm_in_session(&fx, &id, speaker, &person);
        work_queue(&fx.env(), &SixSecondModel, &options(&fx), &mut |_| {}).unwrap();
        let learned = prints();
        assert_eq!(learned.embeddings.len(), 2);
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person, &learned.embeddings[0].id))
            .unwrap();
        other.replay(&fx.lib, false).unwrap();
        let before = prints();
        assert_eq!(before.removed_confirmations.len(), 2);
        assert_eq!(
            removal.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(prints(), before);
        assert!(!kept.exists());
        let _fresh = confirm_in_session(&fx, &id, speaker, &person);
        work_queue(&fx.env(), &SixSecondModel, &options(&fx), &mut |_| {}).unwrap();
        assert_eq!(prints().embeddings.len(), 2);
        assert!(prints().removed_confirmations.is_empty());
    }

    #[test]
    fn redo_removal_refuses_turns_learned_while_the_centroid_was_restored() {
        let (fx, id, person) = two_sample_speaker(false);
        let _name = confirm_in_session(&fx, &id, SpeakerId::new(1).unwrap(), &person);
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let fallback = prints().embeddings.remove(0);
        let mut removal = remove_in_session(&fx, &person, &fallback.id);
        removal.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let learned = prints();
        assert_eq!(learned.embeddings.len(), 2);
        assert!(!learned.embeddings.contains(&fallback));
        assert_eq!(
            removal.replay(&fx.lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(prints(), learned);
    }

    #[test]
    fn profile_merge_keeps_the_uncovered_part_of_a_speaker_removal() {
        use broscribe_core::ops;
        let (fx, id, source) = two_sample_speaker(true);
        let model = &fx.config.profile.speaker_embedding;
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let _name = confirm_in_session(&fx, &id, SpeakerId::new(1).unwrap(), &source);
        drain();
        let sample = fx
            .lib
            .load_voiceprints(&source)
            .unwrap()
            .embeddings
            .remove(0);
        assert_eq!((sample.source.start, sample.source.end), (0., 9.));
        let right = ops::with_index(&fx.lib, |tx, idx| {
            ops::remove_voice_sample(tx, &source, &sample.id)?;
            let spec = ops::plan_line_split(
                &tx.load_meeting(&id)?,
                &[0, 1, 2],
                3,
                ops::SplitSpeakerTarget::NewSpeaker,
            )?;
            ops::split_transcript_line(tx, idx, &id, &spec, model)
        })
        .unwrap()
        .new_speaker;
        let keep = schema::Person::new(fx.lib.new_person_id(), "Synthetic Kit");
        fx.lib.write(|tx| tx.save_person(&keep)).unwrap();
        let _right = confirm_in_session(&fx, &id, right, &keep.id);
        drain();
        let prints = || fx.lib.load_voiceprints(&keep.id).unwrap();
        let right_only = prints().embeddings;
        assert_eq!(right_only.len(), 1);
        assert_eq!(
            (right_only[0].source.start, right_only[0].source.end),
            (3., 9.)
        );
        let mut merge = merge_profiles(&fx, &keep.id, &source);
        merge.replay(&fx.lib, false).unwrap();
        merge.replay(&fx.lib, true).unwrap();
        let mut renewal = confirm_in_session(&fx, &id, SpeakerId::new(1).unwrap(), &keep.id);
        drain();
        assert!(prints().removed_confirmations.is_empty());
        assert_eq!(prints().embeddings.len(), 2);
        renewal.replay(&fx.lib, false).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::Second)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
        })
        .unwrap();
        drain();
        assert_eq!(prints().embeddings, right_only);
        assert_eq!(
            prints().removed_speaker_ranges(
                &fx.lib.load_meeting(&id).unwrap(),
                SpeakerId::new(1).unwrap()
            ),
            [(0., 3.)]
        );
    }

    #[test]
    fn profile_merge_respects_removals_inside_a_pending_centroid() {
        use broscribe_core::ops;
        for split in [false, true] {
            let (fx, id, source) = two_sample_speaker(split);
            let speaker = SpeakerId::new(1).unwrap();
            let keep = schema::Person::new(fx.lib.new_person_id(), "Synthetic Kit");
            fx.lib.write(|tx| tx.save_person(&keep)).unwrap();
            let _pending = confirm_in_session(&fx, &id, speaker, &source);
            let mut merge = merge_profiles(&fx, &keep.id, &source);
            merge.replay(&fx.lib, false).unwrap();
            let mut other = confirm_in_session(&fx, &id, speaker, &keep.id);
            work_queue(&fx.env(), &SixSecondModel, &options(&fx), &mut |_| {}).unwrap();
            let prints = || fx.lib.load_voiceprints(&keep.id).unwrap();
            let learned = prints();
            assert_eq!(learned.embeddings.len(), 2);
            for turn in learned.embeddings.iter().take(if split { 1 } else { 2 }) {
                fx.lib
                    .write(|tx| ops::remove_voice_sample(tx, &keep.id, &turn.id))
                    .unwrap();
            }
            other.replay(&fx.lib, false).unwrap();
            let removed = prints();
            assert!(removed.embeddings.is_empty());
            let original = fx.lib.load_voiceprints(&source).unwrap();
            assert_eq!(original.embeddings.len(), 1);
            assert_eq!(
                merge.replay(&fx.lib, true).unwrap_err().code(),
                "identity_edit_changed"
            );
            assert_eq!(prints(), removed);
            assert_eq!(fx.lib.load_voiceprints(&source).unwrap(), original);
            let _fresh = merge_profiles(&fx, &keep.id, &source);
            assert_eq!(prints(), removed);
        }
    }

    fn switch_voice_model(fx: &mut Fixture, model: &str) {
        fx.config.profile.speaker_embedding = model.into();
        fx.config.save(fx._tmp.path()).unwrap();
        let next = broscribe_models::fakes::ToneEmbedder::new(model, 16);
        crate::reembed::reembed(&fx.lib, &fx.chain, &next).unwrap();
    }

    #[test]
    fn undo_repeated_line_after_model_switch_respects_the_original_grant() {
        use broscribe_core::ops;
        for forget in [true, false] {
            let (mut fx, id, _) = confirmed_first_with_turns(&[1, 2, 1]);
            let original = fx.config.profile.speaker_embedding.clone();
            let next = "wespeaker-resnet34-lm";
            let drain = |fx: &Fixture| super::tests::run(fx, &fx._tmp.path().join("cache"));
            let line = ops::segment_fingerprint(&fx.lib.load_meeting(&id).unwrap().segments[1]);
            let lines = std::slice::from_ref(&line);
            let person = ops::with_index(&fx.lib, |tx, idx| {
                ops::set_utterance_people(tx, idx, &id, lines, Some("Synthetic Bo"), &original)
            })
            .unwrap()
            .utterance_people[0]
                .person_id
                .clone();
            drain(&fx);
            assert_eq!(
                fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
                1
            );
            if forget {
                ops::with_index(&fx.lib, |tx, idx| {
                    ops::forget_voice(tx, idx, person.as_str())
                })
                .unwrap();
            }
            let mut renewal = ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, &original, |tx, idx| {
                    ops::set_utterance_people(tx, idx, &id, lines, Some(person.as_str()), &original)
                })
            })
            .unwrap()
            .1
            .unwrap();
            drain(&fx);
            switch_voice_model(&mut fx, next);
            let prints = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
            let copies = prints();
            assert_eq!(copies.len(), 2);
            assert!(copies.iter().any(|vp| vp.model == next));
            for redo in [false, true, false] {
                renewal.replay(&fx.lib, redo).unwrap();
                drain(&fx);
                if forget && !redo {
                    assert!(prints().is_empty());
                } else {
                    assert_eq!(prints(), copies);
                }
            }
            ops::with_index(&fx.lib, |tx, idx| {
                let spec =
                    ops::plan_line_merge(&tx.load_meeting(&id)?, &[1], ops::MergeKeep::First)?;
                ops::merge_transcript_lines(tx, idx, &id, &spec, next, &fx.config.live)
            })
            .unwrap();
            drain(&fx);
            assert_eq!(prints().iter().any(|p| p.source.start == 6.), !forget);
        }
    }

    fn removed_in_second_model() -> (Fixture, MeetingId, PersonId) {
        let (mut fx, id, person) = two_sample_speaker(false);
        let original = fx.config.profile.speaker_embedding.clone();
        let _name = confirm_in_session(&fx, &id, SpeakerId::new(1).unwrap(), &person);
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let second = "wespeaker-resnet34-lm";
        switch_voice_model(&mut fx, second);
        let prints = fx.lib.load_voiceprints(&person).unwrap();
        let removed = prints
            .embeddings
            .iter()
            .find(|p| p.model == second && p.source.start == 0.)
            .unwrap();
        fx.lib
            .write(|tx| broscribe_core::ops::remove_voice_sample(tx, &person, &removed.id))
            .unwrap();
        switch_voice_model(&mut fx, &original);
        let prints = fx.lib.load_voiceprints(&person).unwrap();
        assert_eq!(prints.removed_confirmations.len(), 1);
        assert!(
            prints
                .embeddings
                .iter()
                .any(|p| p.model == original && prints.explicitly_removed(p))
        );
        (fx, id, person)
    }

    #[test]
    fn undo_second_model_copy_removal_restores_only_that_copy() {
        let (mut fx, _, person) = removed_in_second_model();
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let before = prints();
        let copy = before
            .embeddings
            .iter()
            .find(|p| before.explicitly_removed(p))
            .unwrap();
        let mut removal = remove_in_session(&fx, &person, &copy.id);
        let after = prints();
        assert!(!after.embeddings.contains(copy));
        for redo in [false, true, false] {
            removal.replay(&fx.lib, redo).unwrap();
            let current = prints();
            let expected = if redo { &after } else { &before };
            assert_eq!(current.embeddings, expected.embeddings);
            assert!(current.explicitly_removed(copy));
        }
        switch_voice_model(&mut fx, "wespeaker-resnet34-lm");
        assert_eq!(
            fx.lib.load_voiceprints(&person).unwrap().embeddings,
            before.embeddings
        );
        // A new decision for the same turn still invalidates the old edit.
        let _later = remove_in_session(&fx, &person, &copy.id);
        let latest = fx.lib.load_voiceprints(&person).unwrap();
        assert_eq!(
            removal.replay(&fx.lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_voiceprints(&person).unwrap(), latest);
    }

    #[test]
    fn undo_renewal_restores_removal_even_when_the_turn_already_exists() {
        let (mut fx, id, person) = removed_in_second_model();
        // Renewing an existing turn needs no free slot in the active model.
        let model = &fx.config.profile.speaker_embedding;
        let mut before = fx.lib.load_voiceprints(&person).unwrap();
        let count = before
            .embeddings
            .iter()
            .filter(|p| p.model == *model)
            .count();
        let full = full_voice_profile(&person, model, crate::testutil::models().embedder.dim());
        before
            .embeddings
            .extend(full.embeddings.into_iter().skip(count));
        fx.lib.write(|tx| tx.save_voiceprints(&before)).unwrap();
        let mut edit = confirm_in_session(&fx, &id, SpeakerId::new(1).unwrap(), &person);
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        assert!(prints().removed_confirmations.is_empty());
        for redo in [false, true, false] {
            edit.replay(&fx.lib, redo).unwrap();
            let current = prints();
            assert_eq!(current.embeddings, before.embeddings);
            assert_eq!(current.removed_confirmations.is_empty(), redo);
        }
        switch_voice_model(&mut fx, "wespeaker-resnet34-lm");
        assert_eq!(
            fx.lib.load_voiceprints(&person).unwrap().embeddings,
            before.embeddings
        );
    }

    #[test]
    fn profile_merge_replay_preserves_an_existing_cross_model_removal() {
        let (fx, _, keep) = removed_in_second_model();
        let source = schema::Person::new(fx.lib.new_person_id(), "Synthetic Robin");
        fx.lib.write(|tx| tx.save_person(&source)).unwrap();
        let before = fx.lib.load_voiceprints(&keep).unwrap();
        let mut merge = merge_profiles(&fx, &keep, &source.id);
        for redo in [false, true] {
            merge.replay(&fx.lib, redo).unwrap();
            assert_eq!(fx.lib.load_voiceprints(&keep).unwrap(), before);
        }
    }

    #[test]
    fn correcting_one_line_preserves_pending_learning_after_sample_removal() {
        check_narrowed_renewal(false, false);
    }

    #[test]
    fn correcting_one_line_preserves_pending_learning_after_forget() {
        check_narrowed_renewal(true, false);
    }

    #[test]
    fn undo_correction_during_narrowed_extraction_resumes_both_turns() {
        check_narrowed_renewal(false, true);
    }

    fn check_narrowed_renewal(forget: bool, undo_during_extraction: bool) {
        use broscribe_core::ops;
        let (fx, id, person) = two_sample_speaker(false);
        let model = &fx.config.profile.speaker_embedding;
        let speaker = SpeakerId::new(1).unwrap();
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let _name = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let original = prints();
        assert_eq!(original.embeddings.len(), 2);
        if forget {
            ops::with_index(&fx.lib, |tx, idx| {
                ops::forget_voice(tx, idx, person.as_str())
            })
            .unwrap();
        } else {
            for sample in &original.embeddings {
                fx.lib
                    .write(|tx| ops::remove_voice_sample(tx, &person, &sample.id))
                    .unwrap();
            }
        }
        let _renewal = confirm_in_session(&fx, &id, speaker, &person);
        let mut correction = ops::with_index(&fx.lib, |tx, idx| {
            let line = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[2]);
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::set_utterance_people(tx, idx, &id, &[line], Some("Synthetic Bo"), model)
            })
        })
        .unwrap()
        .1
        .unwrap();
        if undo_during_extraction {
            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = queue
                .list(CONFIRM_KIND)
                .unwrap()
                .into_iter()
                .find(|j| j.state == JobState::Queued && j.input["naming_revision"].is_string())
                .unwrap();
            let lease = queue.claim(&fx.lib, &job.id, &fx.probe).unwrap().unwrap();
            let mut undone = false;
            confirm_job(
                &fx.env(),
                &FakeModelProvider::default(),
                &mut WorkerModels::default(),
                &lease,
                lease.claimed_job(),
                fx._tmp.path(),
                &mut |event| {
                    if event.fraction == Some(0.9) {
                        correction.replay(&fx.lib, false).unwrap();
                        undone = true;
                    }
                },
            )
            .unwrap();
            assert!(undone);
            lease.release(&fx.lib).unwrap();
            let retry = queue.get(&job.id).unwrap();
            assert!(runnable(&queue, &retry, &fx.probe));
            assert_eq!(retry.input, job.input);
        } else {
            drain();
            let narrowed = prints();
            for sample in &original.embeddings {
                let corrected = sample.source.start > 0.;
                assert_eq!(narrowed.explicitly_removed(sample), !forget && corrected);
                assert_eq!(
                    narrowed.embeddings.iter().any(|e| e.id == sample.id),
                    !corrected
                );
            }
            correction.replay(&fx.lib, false).unwrap();
        }
        drain();
        let restored = prints();
        for sample in &original.embeddings {
            assert!(restored.embeddings.iter().any(|e| e.id == sample.id));
            assert!(!restored.explicitly_removed(sample));
        }
    }

    #[test]
    fn undo_completed_renewal_after_clearing_a_conflict_restores_removals() {
        use broscribe_core::ops;
        let (fx, id, person) = confirmed_first_with_turns(&[1, 2, 1]);
        let speaker = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let removed = prints().embeddings;
        assert_eq!(removed.len(), 2);
        for sample in &removed {
            fx.lib
                .write(|tx| ops::remove_voice_sample(tx, &person, &sample.id))
                .unwrap();
        }
        let correct = |name| {
            ops::with_index(&fx.lib, |tx, idx| {
                let line = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[2]);
                ops::set_utterance_people(tx, idx, &id, &[line], name, model)
            })
            .unwrap();
        };
        correct(Some("Synthetic Bo"));
        let mut renewal = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        let learned = prints().embeddings;
        assert_eq!(learned.len(), 1);
        assert_eq!((learned[0].source.start, learned[0].source.end), (0., 3.));

        // Clearing the correction invalidates extraction, but the first
        // turn has already been renewed by this decision.
        correct(None);
        renewal.replay(&fx.lib, false).unwrap();
        let undone = prints();
        ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
        })
        .unwrap();
        drain();
        let merged = prints();
        let ranges: Vec<_> = merged
            .embeddings
            .iter()
            .map(|p| (p.source.start, p.source.end))
            .collect();
        assert_eq!(ranges, [(3., 6.)]);
        assert!(undone.embeddings.is_empty());
        for sample in &removed {
            assert!(undone.explicitly_removed(sample));
            assert!(merged.explicitly_removed(sample));
        }
    }

    #[test]
    fn correction_only_merge_cannot_expand_a_pending_confirmation() {
        check_pending_confirmation_scope(false);
    }

    #[test]
    fn correction_only_merge_cannot_expand_a_forgotten_voice_renewal() {
        check_pending_confirmation_scope(true);
    }

    fn restricted_speaker_renewal() -> (
        Fixture,
        MeetingId,
        PersonId,
        broscribe_core::ops::ReviewEdit,
    ) {
        use broscribe_core::ops;
        let (fx, id, person) = confirmed_first_with_turns(&[1, 1, 2, 1]);
        let speaker = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())?;
            let line = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[line], Some("Synthetic Bo"), model)
        })
        .unwrap();
        let restricted = confirm_in_session(&fx, &id, speaker, &person);
        super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let allowed = fx.lib.load_voiceprints(&person).unwrap().embeddings;
        assert_eq!(allowed.len(), 1);
        assert_eq!(allowed[0].source.start, 9.);
        (fx, id, person, restricted)
    }

    fn evict_second_copy(fx: &Fixture, person: &PersonId, renewed: &Voiceprint) -> Vec<Voiceprint> {
        let model = &fx.config.profile.speaker_embedding;
        // Both turns have the same tone. Diverse samples from another
        // meeting displace the second copy at the profile limit.
        let mut profile = fx.lib.load_voiceprints(person).unwrap();
        let other = full_voice_profile(person, model, renewed.dim);
        for mut sample in other.embeddings.into_iter().skip(1) {
            let mut vector = vec![0.; renewed.dim];
            (vector[0], vector[1]) = (sample.source.start as f32 * 0.05).sin_cos();
            sample.vector_b64 = schema::encode_vector(&vector);
            profile.embeddings.push(sample);
        }
        broscribe_core::ops::cap_confirmed_voiceprints(&mut profile, model).unwrap();
        assert_eq!(profile.embeddings.len(), identity::MAX_CONFIRMED);
        assert!(!profile.embeddings.contains(renewed));
        fx.lib.write(|tx| tx.save_voiceprints(&profile)).unwrap();
        profile.embeddings
    }

    #[test]
    fn undo_line_renewal_after_eviction_restores_only_the_line_removal() {
        use broscribe_core::ops;
        let (fx, id, person) = confirmed_first_with_turns(&[1, 2, 1]);
        let model = &fx.config.profile.speaker_embedding;
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let confirm = || {
            ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[0]);
                    ops::set_utterance_people(tx, idx, &id, &[fp], Some(person.as_str()), model)
                })
            })
            .unwrap()
            .1
            .unwrap()
        };
        let speaker = prints()
            .embeddings
            .into_iter()
            .find(|p| p.source.start == 0.)
            .unwrap();
        remove_in_session(&fx, &person, &speaker.id);
        confirm();
        drain();
        let line = prints()
            .embeddings
            .into_iter()
            .find(|p| p.source.line.is_some())
            .unwrap();
        assert!(prints().explicitly_removed(&speaker));
        remove_in_session(&fx, &person, &line.id);
        let mut renewal = confirm();
        drain();
        assert!(prints().explicitly_removed(&speaker));
        assert!(!prints().explicitly_removed(&line));
        let renewed = prints()
            .embeddings
            .into_iter()
            .find(|p| p.id == line.id)
            .unwrap();
        let expected = evict_second_copy(&fx, &person, &renewed);
        for redo in [false, true, false] {
            renewal.replay(&fx.lib, redo).unwrap();
            drain();
            let current = prints();
            assert!(current.explicitly_removed(&speaker));
            assert_eq!(current.explicitly_removed(&line), !redo);
            assert_eq!(current.embeddings, expected);
        }
    }

    #[test]
    fn undo_partial_renewal_withdraws_a_centroid_that_used_excluded_speech() {
        check_undo_partial_renewal(false);
    }

    #[test]
    fn undo_renewal_after_eviction_restores_excluded_speech() {
        check_undo_partial_renewal(true);
    }

    fn check_undo_partial_renewal(evict: bool) {
        use broscribe_core::ops;
        let (fx, id, person, _) = restricted_speaker_renewal();
        let speaker = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let centroid = || {
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(speaker)
                .unwrap()
                .centroid
                .clone()
        };
        let allowed = prints().embeddings;
        ops::with_index(&fx.lib, |tx, idx| {
            let line = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[line], None, model)
        })
        .unwrap();
        let mut renewal = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        let renewed = prints()
            .embeddings
            .into_iter()
            .find(|p| p.source.start == 0.)
            .unwrap();
        assert_eq!(renewed.source.end, 6.);
        let mut merge = ops::with_index(&fx.lib, |tx, idx| {
            let spec =
                ops::plan_line_merge(&tx.load_meeting(&id)?, &[0, 1], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        merge.replay(&fx.lib, false).unwrap();
        drain();
        assert_eq!(centroid().unwrap().ranges, [[0., 6.], [9., 12.]]);
        let expected = if evict {
            evict_second_copy(&fx, &person, &renewed)
        } else {
            allowed
        };
        let check = || {
            let current = prints();
            assert!(current.explicitly_removed(&renewed));
            assert_eq!(current.embeddings, expected);
            assert!(centroid().is_none_or(|c| c.ranges == [[9., 12.]]));
        };
        for redo in [false, true, false] {
            renewal.replay(&fx.lib, redo).unwrap();
            if redo {
                drain();
                assert!(!prints().explicitly_removed(&renewed));
                assert_eq!(prints().embeddings.contains(&renewed), !evict);
            } else {
                check();
                drain();
                check();
            }
        }
    }

    #[test]
    fn completed_renewal_after_forget_keeps_excluded_speech_out_of_a_merge() {
        use broscribe_core::ops;
        let (fx, id, person, mut restricted) = restricted_speaker_renewal();
        let speaker = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let samples = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
        let allowed = samples();
        let mut merge = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let check = || {
            drain();
            assert_eq!(samples(), allowed);
            let m = fx.lib.load_meeting(&id).unwrap();
            if let Some(c) = &m.speaker(speaker).unwrap().centroid {
                assert!(c.ranges.iter().all(|r| r[0] >= 9.));
            }
        };
        check();
        for redo in [false, true] {
            merge.replay(&fx.lib, redo).unwrap();
            check();
        }
        let centroid = || {
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(speaker)
                .unwrap()
                .centroid
                .clone()
        };
        let compatible = centroid().unwrap();
        let mut fresh = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        assert!(
            samples()
                .iter()
                .any(|p| p.source.start == 0. && p.source.end == 6.)
        );
        fresh.replay(&fx.lib, false).unwrap();
        check();
        assert_eq!(centroid(), Some(compatible));
        merge.replay(&fx.lib, false).unwrap();
        check();
        // Merge Undo rebuilt the centroid from the authorized turn. Undo
        // of the name itself must also withdraw that derived evidence.
        assert!(centroid().is_some());
        for redo in [false, true, false] {
            restricted.replay(&fx.lib, redo).unwrap();
            if redo {
                check();
            } else {
                assert!(samples().is_empty() && centroid().is_none());
                drain();
                assert!(samples().is_empty() && centroid().is_none());
            }
        }
    }

    fn check_pending_confirmation_scope(forget: bool) {
        use broscribe_core::ops;
        let (fx, id, person) = two_sample_speaker(true);
        let speaker = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let _name = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        let original = prints().embeddings[0].clone();
        assert_eq!((original.source.start, original.source.end), (0., 9.));
        ops::with_index(&fx.lib, |tx, idx| {
            if forget {
                ops::forget_voice(tx, idx, person.as_str())?;
            } else {
                ops::remove_voice_sample(tx, &person, &original.id)?;
            }
            let line = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[line], Some("Synthetic Bo"), model)
        })
        .unwrap();
        let _renewal = confirm_in_session(&fx, &id, speaker, &person);
        ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
        })
        .unwrap();
        drain();
        // Only People removed this exact sample. In both cases the
        // restricted name leaves the excluded speech protected.
        assert_eq!(prints().removal_stamp(&original).is_some(), !forget);
        assert!(prints().explicitly_removed(&original));
        assert!(prints().embeddings.is_empty());
        let _fresh = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        assert!(!prints().explicitly_removed(&original));
        assert!(prints().embeddings.iter().any(|e| e.id == original.id));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum MergeTiming {
        BeforeClaim,
        AfterClaim,
        DuringExtraction,
    }

    fn undo_displaced_confirmation(
        fx: &Fixture,
        timing: MergeTiming,
        removed: &Voiceprint,
        person: &PersonId,
        merge: impl Fn() -> broscribe_core::ops::ReviewEdit + Sync,
    ) -> broscribe_core::ops::ReviewEdit {
        let still_removed = || {
            fx.lib
                .load_voiceprints(person)
                .unwrap()
                .explicitly_removed(removed)
        };
        if timing == MergeTiming::BeforeClaim {
            let mut edit = merge();
            super::tests::run(fx, &fx._tmp.path().join("cache"));
            assert!(still_removed());
            edit.replay(&fx.lib, false).unwrap();
            return edit;
        }

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue
            .list(CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .find(|j| j.state == JobState::Queued && j.input["removal_stamps"].is_array())
            .unwrap();
        let lease = queue.claim(&fx.lib, &job.id, &fx.probe).unwrap().unwrap();
        let mut edit = (timing == MergeTiming::AfterClaim).then(&merge);
        confirm_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &mut WorkerModels::default(),
            &lease,
            lease.claimed_job(),
            fx._tmp.path(),
            &mut |event| {
                // Extraction has selected its source and released the library lock.
                if event.event == WorkerEventKind::Progress && edit.is_none() {
                    edit = Some(merge());
                }
            },
        )
        .unwrap();
        let mut edit = edit.expect("worker did not begin extraction");
        assert!(still_removed());
        assert_eq!(queue.get(&job.id).unwrap().state, JobState::Done);
        // Undo before leased_job drops its old handle. The next worker
        // must be able to claim the renewed request immediately.
        edit.replay(&fx.lib, false).unwrap();
        let restarted = queue.get(&job.id).unwrap();
        assert_eq!(restarted.state, JobState::Queued);
        assert!(runnable(&queue, &restarted, &fx.probe));
        let next = queue.claim(&fx.lib, &job.id, &fx.probe).unwrap().unwrap();
        lease.release(&fx.lib).unwrap();
        // The old handle must leave its successor's lease alone.
        fx.lib.write(|tx| next.read_in(tx)).unwrap();
        next.release(&fx.lib).unwrap();
        edit
    }

    #[test]
    fn undo_merge_resumes_a_displaced_explicit_speaker_renewal() {
        check_displaced_speaker_renewal(MergeTiming::BeforeClaim);
    }

    #[test]
    fn undo_merge_while_a_stale_speaker_job_is_held() {
        check_displaced_speaker_renewal(MergeTiming::AfterClaim);
    }

    #[test]
    fn undo_merge_after_speaker_extraction() {
        check_displaced_speaker_renewal(MergeTiming::DuringExtraction);
    }

    fn check_displaced_speaker_renewal(timing: MergeTiming) {
        use broscribe_core::ops;
        for keep in [ops::MergeKeep::First, ops::MergeKeep::Second] {
            let keeping_first = matches!(keep, ops::MergeKeep::First);
            let (fx, id, person) = two_sample_speaker(false);
            let speaker = SpeakerId::new(1).unwrap();
            let model = &fx.config.profile.speaker_embedding;
            let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
            let _name = confirm_in_session(&fx, &id, speaker, &person);
            drain();
            let prints = || fx.lib.load_voiceprints(&person).unwrap();
            let first = prints()
                .embeddings
                .into_iter()
                .find(|p| p.source.start == 0.)
                .unwrap();
            fx.lib
                .write(|tx| ops::remove_voice_sample(tx, &person, &first.id))
                .unwrap();
            let _renewal = confirm_in_session(&fx, &id, speaker, &person);
            let mut edit = undo_displaced_confirmation(&fx, timing, &first, &person, || {
                ops::with_index(&fx.lib, |tx, idx| {
                    let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], keep)?;
                    ops::record_review_edit(tx, idx, model, |tx, idx| {
                        ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
                    })
                })
                .unwrap()
                .1
                .unwrap()
            });
            drain();
            let restored = prints();
            assert!(!restored.explicitly_removed(&first));
            assert!(restored.embeddings.iter().any(|e| e.id == first.id));
            edit.replay(&fx.lib, true).unwrap();
            drain();
            assert_eq!(
                prints().embeddings.iter().any(|e| e.id == first.id),
                keeping_first
            );
            edit.replay(&fx.lib, false).unwrap();
            drain();
            assert!(prints().embeddings.iter().any(|e| e.id == first.id));
        }
    }

    #[test]
    fn merge_refresh_keeps_removed_speech_out_after_switching_models() {
        use broscribe_core::ops;
        let (mut fx, id, person) = two_sample_speaker(false);
        let speaker = SpeakerId::new(1).unwrap();
        let drain = |fx: &Fixture| super::tests::run(fx, &fx._tmp.path().join("cache"));
        let _name = confirm_in_session(&fx, &id, speaker, &person);
        drain(&fx);
        let first = fx
            .lib
            .load_voiceprints(&person)
            .unwrap()
            .embeddings
            .into_iter()
            .find(|p| p.source.start == 0.)
            .unwrap();
        assert_eq!(first.source.end, 3.);
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person, &first.id))
            .unwrap();
        let model = "wespeaker-resnet34-lm";
        switch_voice_model(&mut fx, model);
        let prints = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
        assert!(
            prints()
                .iter()
                .any(|p| p.model == model && p.source.start == 6.)
        );
        ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
        })
        .unwrap();
        drain(&fx);
        assert!(prints().iter().all(|p| p.source.start >= 3.));
        assert!(
            prints()
                .iter()
                .any(|p| p.model == model && (p.source.start, p.source.end) == (3., 9.))
        );
        let mut renewal = confirm_in_session(&fx, &id, speaker, &person);
        drain(&fx);
        assert!(
            prints()
                .iter()
                .any(|p| p.model == model && p.source.start == 0.)
        );
        renewal.replay(&fx.lib, false).unwrap();
        drain(&fx);
        assert!(prints().iter().all(|p| p.source.start >= 3.));
    }

    fn split_removed_speech() -> (Fixture, MeetingId, PersonId, SpeakerId) {
        use broscribe_core::ops;
        let (fx, id, person) = two_sample_speaker(true);
        let model = &fx.config.profile.speaker_embedding;
        let speaker = SpeakerId::new(1).unwrap();
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let _name = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let whole = prints().embeddings.remove(0);
        assert_eq!((whole.source.start, whole.source.end), (0., 9.));
        let right = ops::with_index(&fx.lib, |tx, idx| {
            ops::remove_voice_sample(tx, &person, &whole.id)?;
            let spec = ops::plan_line_split(
                &tx.load_meeting(&id)?,
                &[0, 1, 2],
                3,
                ops::SplitSpeakerTarget::NewSpeaker,
            )?;
            ops::split_transcript_line(tx, idx, &id, &spec, model)
        })
        .unwrap()
        .new_speaker;
        drain();
        (fx, id, person, right)
    }

    #[test]
    fn undo_one_split_renewal_keeps_completed_sibling() {
        check_split_renewals(false);
    }

    #[test]
    fn undo_one_split_renewal_keeps_queued_sibling() {
        check_split_renewals(true);
    }

    fn check_split_renewals(queued: bool) {
        use broscribe_core::ops;
        let (fx, id, person, right) = split_removed_speech();
        let model = &fx.config.profile.speaker_embedding;
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let mut first = confirm_in_session(&fx, &id, SpeakerId::new(1).unwrap(), &person);
        let mut second = if queued {
            // Complete the second confirmation before the first job runs.
            let embedder = SixSecondModel.load_embedder(model).unwrap();
            let samples =
                confirmation_samples(&fx.lib, &fx.chain, embedder.as_ref(), &id, right).unwrap();
            ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::name_speaker(tx, idx, &id, right, person.as_str(), samples, model)
                })
            })
            .unwrap()
            .1
            .unwrap()
        } else {
            let edit = confirm_in_session(&fx, &id, right, &person);
            drain();
            edit
        };
        assert_eq!(prints().embeddings.len(), if queued { 1 } else { 2 });
        second.replay(&fx.lib, false).unwrap();
        drain();
        let left = prints();
        assert_eq!(left.embeddings.len(), 1);
        assert_eq!(left.embeddings[0].source.start, 0.);
        assert_eq!(
            left.removed_speaker_ranges(
                &fx.lib.load_meeting(&id).unwrap(),
                SpeakerId::new(1).unwrap()
            ),
            [(3.5, 9.)]
        );
        first.replay(&fx.lib, false).unwrap();
        assert!(prints().embeddings.is_empty());
        first.replay(&fx.lib, true).unwrap();
        second.replay(&fx.lib, true).unwrap();
        drain();
        assert_eq!(prints().embeddings.len(), 2);
        assert!(prints().removed_confirmations.is_empty());
    }

    #[test]
    fn confirming_after_split_renews_only_the_supplied_speech() {
        use broscribe_core::ops;
        let (fx, id, person, _) = split_removed_speech();
        let model = &fx.config.profile.speaker_embedding;
        let speaker = SpeakerId::new(1).unwrap();
        let drain = || super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let check = |renewed: bool| {
            let saved = prints();
            assert_eq!(saved.embeddings.len(), usize::from(renewed));
            if renewed {
                let s = &saved.embeddings[0].source;
                assert_eq!((s.start, s.end), (0., 3.));
            }
            assert_eq!(
                saved.removed_speaker_ranges(
                    &fx.lib.load_meeting(&id).unwrap(),
                    SpeakerId::new(1).unwrap()
                ),
                if renewed {
                    vec![(3.5, 9.)]
                } else {
                    vec![(0., 3.), (3.5, 9.)]
                }
            );
        };
        check(false);
        let mut edit = confirm_in_session(&fx, &id, speaker, &person);
        drain();
        check(true);
        for redo in [false, true, false] {
            edit.replay(&fx.lib, redo).unwrap();
            drain();
            check(redo);
        }
        let embedder = SixSecondModel.load_embedder(model).unwrap();
        let samples =
            confirmation_samples(&fx.lib, &fx.chain, embedder.as_ref(), &id, speaker).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, speaker, person.as_str(), samples, model)
        })
        .unwrap();
        check(true);
    }

    #[test]
    fn redo_after_an_independent_renewal_and_removal() {
        check_redo_after_removal(false);
    }

    #[test]
    fn redo_after_removal_and_model_switch_keeps_the_old_fallback_out() {
        check_redo_after_removal(true);
    }

    fn check_redo_after_removal(switch_model: bool) {
        let (mut fx, id, person) = two_sample_speaker(false);
        let speaker = SpeakerId::new(1).unwrap();
        let drain = |fx: &Fixture| {
            work_queue(&fx.env(), &SixSecondModel, &options(fx), &mut |_| {}).unwrap()
        };
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let mut original = confirm_in_session(&fx, &id, speaker, &person);
        original.replay(&fx.lib, false).unwrap();
        let mut other = confirm_in_session(&fx, &id, speaker, &person);
        drain(&fx);
        let learned = prints();
        assert_eq!(learned.embeddings.len(), 2);
        for turn in learned.embeddings {
            fx.lib
                .write(|tx| broscribe_core::ops::remove_voice_sample(tx, &person, &turn.id))
                .unwrap();
        }
        other.replay(&fx.lib, false).unwrap();
        let removed = prints();
        assert!(removed.embeddings.is_empty());
        assert_eq!(removed.removed_confirmations.len(), 2);
        if switch_model {
            let model = "wespeaker-resnet34-lm";
            fx.config.profile.speaker_embedding = model.into();
            let next = broscribe_models::fakes::ToneEmbedder::new(model, 8);
            crate::reembed::reembed(&fx.lib, &fx.chain, &next).unwrap();
            let meeting = fx.lib.load_meeting(&id).unwrap();
            assert_eq!(
                meeting
                    .speaker(speaker)
                    .unwrap()
                    .centroid
                    .as_ref()
                    .unwrap()
                    .model,
                model
            );
        }
        original.replay(&fx.lib, true).unwrap();
        assert_eq!(prints(), removed);
        drain(&fx);
        assert_eq!(prints(), removed);
    }

    #[test]
    fn redo_repeated_confirmation_cannot_restore_independently_removed_turns() {
        for (model_split, count) in [(false, 2), (true, 1)] {
            let (fx, id, person) = two_sample_speaker(model_split);
            let speaker = SpeakerId::new(1).unwrap();
            let drain =
                || work_queue(&fx.env(), &SixSecondModel, &options(&fx), &mut |_| {}).unwrap();
            let prints = || fx.lib.load_voiceprints(&person).unwrap();
            let _original = confirm_in_session(&fx, &id, speaker, &person);
            drain();
            let learned = prints();
            assert_eq!(learned.embeddings.len(), 2);

            let mut repeat = confirm_in_session(&fx, &id, speaker, &person);
            assert_eq!(prints(), learned);
            repeat.replay(&fx.lib, false).unwrap();
            assert_eq!(prints(), learned);
            for turn in learned.embeddings.iter().take(count) {
                fx.lib
                    .write(|tx| broscribe_core::ops::remove_voice_sample(tx, &person, &turn.id))
                    .unwrap();
            }
            let removed = prints();
            assert_eq!(removed.embeddings.len(), 2 - count);
            for redo in [true, false, true] {
                repeat.replay(&fx.lib, redo).unwrap();
                assert_eq!(prints(), removed);
                drain();
                assert_eq!(prints(), removed);
            }
        }
    }

    fn check_repeated_confirmation(removed: usize, model_split: bool) {
        let (fx, id, person) = two_sample_speaker(model_split);
        let first = SpeakerId::new(1).unwrap();
        let drain = || work_queue(&fx.env(), &SixSecondModel, &options(&fx), &mut |_| {}).unwrap();
        let mut original = confirm_in_session(&fx, &id, first, &person);
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let pending = prints();
        assert_eq!(pending.embeddings.len(), 1);
        let mut repeat = confirm_in_session(&fx, &id, first, &person);
        assert_eq!(prints(), pending);
        drain();
        let learned = prints();
        assert_eq!(learned.embeddings.len(), 2);
        if model_split {
            assert!(learned.embeddings.iter().any(|p| p.source.end == 4.5));
        }
        if removed > 0 {
            for turn in learned.embeddings.iter().take(removed) {
                fx.lib
                    .write(|tx| broscribe_core::ops::remove_voice_sample(tx, &person, &turn.id))
                    .unwrap();
            }
            let decisions = prints().removed_confirmations;
            // Neither the combined fallback nor a later worker may
            // bring back any part of the removed speech.
            let check = || {
                let current = prints();
                assert_eq!(current.removed_confirmations, decisions);
                assert!(current.embeddings.iter().all(|vp| {
                    learned.embeddings[removed..]
                        .iter()
                        .any(|kept| kept.id == vp.id)
                }));
                current.embeddings.len()
            };
            for redo in [false, true, false] {
                repeat.replay(&fx.lib, redo).unwrap();
                check();
                drain();
                assert_eq!(check(), 2 - removed);
            }
            return;
        }
        repeat.replay(&fx.lib, false).unwrap();
        assert_eq!(prints(), pending);
        repeat.replay(&fx.lib, true).unwrap();
        assert_eq!(prints(), learned);
        repeat.replay(&fx.lib, false).unwrap();
        original.replay(&fx.lib, false).unwrap();
        assert!(prints().embeddings.is_empty());
    }

    #[test]
    fn undo_same_name_after_removing_a_turn_in_people() {
        use broscribe_core::ops;
        for (completed, repeated) in [(false, false), (true, false), (true, true)] {
            let (fx, id, person) = three_turns_with_confirmed_first();
            let first = SpeakerId::new(1).unwrap();
            let sample = fx
                .lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .remove(0);
            fx.lib
                .write(|tx| {
                    let mut m = tx.load_meeting(&id)?;
                    let saved = m.speaker(first).unwrap().clone();
                    set_test_turns(&mut m, &[1, 2, 1]);
                    let speaker = m.speaker_mut(first).unwrap();
                    speaker.centroid = saved.centroid;
                    speaker.centroid.as_mut().unwrap().ranges = vec![[0.0, 3.0], [6.0, 9.0]];
                    speaker.person_id = saved.person_id;
                    speaker.assignment = saved.assignment;
                    speaker.live_speaker_override = true;
                    tx.save_meeting(&m)?;
                    ops::remove_voice_sample(tx, &person, &sample.id)?;
                    Ok(())
                })
                .unwrap();
            let mut edit = confirm_in_session(&fx, &id, first, &person);
            let run = || {
                let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            };
            let check = |removed: bool| {
                let vps = fx.lib.load_voiceprints(&person).unwrap();
                assert_eq!(vps.explicitly_removed(&sample), removed);
                assert_eq!(vps.embeddings.is_empty(), removed);
                assert_eq!(vps.embeddings.iter().any(|vp| vp.id == sample.id), !removed);
            };
            if repeated {
                let mut repeat = confirm_in_session(&fx, &id, first, &person);
                run();
                check(false);
                // Both confirmations authorized the same removed turn.
                // Undoing only the second must preserve the first renewal.
                for redo in [false, true, false] {
                    repeat.replay(&fx.lib, redo).unwrap();
                    run();
                    check(false);
                }
            } else if completed {
                run();
                check(false);
            }
            edit.replay(&fx.lib, false).unwrap();
            run();
            check(true);
            edit.replay(&fx.lib, true).unwrap();
            run();
            check(false);
            edit.replay(&fx.lib, false).unwrap();
            check(true);
        }
    }

    #[test]
    fn undo_same_name_renewal_before_and_after_learning() {
        use broscribe_core::ops;
        for (completed, full) in [(false, false), (true, false), (true, true)] {
            let (fx, id, source, keep) = forgotten_profiles(false);
            let first = SpeakerId::new(1).unwrap();
            let model = &fx.config.profile.speaker_embedding;
            if full {
                let dim = crate::testutil::models().embedder.dim();
                let existing = full_voice_profile(&keep, model, dim);
                fx.lib.write(|tx| tx.save_voiceprints(&existing)).unwrap();
            }
            let mut merge = merge_profiles(&fx, &keep, &source);
            let baseline = fx.lib.load_voiceprints(&keep).unwrap();
            let mut renewal = confirm_in_session(&fx, &id, first, &keep);
            let run = || {
                let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            };
            let learned = || {
                fx.lib
                    .load_voiceprints(&keep)
                    .unwrap()
                    .embeddings
                    .iter()
                    .any(|vp| vp.source.meeting_id.as_ref() == Some(&id))
            };
            if completed {
                run();
            }
            assert_eq!(learned(), completed && !full);
            // Another session cannot move this speech out from under the renewal.
            assert_eq!(
                merge.clone().replay(&fx.lib, false).unwrap_err().code(),
                "identity_edit_changed"
            );
            renewal.replay(&fx.lib, false).unwrap();
            run();
            assert_eq!(fx.lib.load_voiceprints(&keep).unwrap(), baseline);
            let m = fx.lib.load_meeting(&id).unwrap();
            let sp = m.speaker(first).unwrap();
            assert_eq!(sp.named_person(), Some(&keep));
            assert!(ops::speaker_voice_is_forgotten(&fx.lib, &m, sp, model).unwrap());
            merge.replay(&fx.lib, false).unwrap();
            assert_eq!(
                fx.lib
                    .load_meeting(&id)
                    .unwrap()
                    .speaker(first)
                    .unwrap()
                    .named_person(),
                Some(&source)
            );
            merge.replay(&fx.lib, true).unwrap();
            renewal.replay(&fx.lib, true).unwrap();
            run();
            assert_eq!(learned(), !full);
            renewal.replay(&fx.lib, false).unwrap();
            assert_eq!(fx.lib.load_voiceprints(&keep).unwrap(), baseline);
        }
    }

    #[test]
    fn profile_merge_preserves_a_legacy_speaker_forget_until_explicit_renewal() {
        use broscribe_core::ops;
        let (fx, id, source, keep) = forgotten_profiles(true);
        let first = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let mut merge = merge_profiles(&fx, &keep, &source);
        let forgotten = || {
            let m = fx.lib.load_meeting(&id).unwrap();
            ops::speaker_voice_is_forgotten(&fx.lib, &m, m.speaker(first).unwrap(), model).unwrap()
        };
        assert!(forgotten());
        merge.replay(&fx.lib, false).unwrap();
        assert!(forgotten());
        merge.replay(&fx.lib, true).unwrap();
        let mut lines = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let prints = || fx.lib.load_voiceprints(&keep).unwrap().embeddings;
        for redo in [None, Some(false), Some(true)] {
            if let Some(redo) = redo {
                lines.replay(&fx.lib, redo).unwrap();
            }
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            let meeting = fx.lib.load_meeting(&id).unwrap();
            let speaker = meeting.speaker(first).unwrap();
            assert_eq!(speaker.named_person(), Some(&keep));
            assert!(prints().is_empty(), "replay={redo:?}");
            assert!(speaker.centroid.is_none());
        }
        let samples = confirmation_samples(
            &fx.lib,
            &fx.chain,
            crate::testutil::models().embedder.as_ref(),
            &id,
            first,
        )
        .unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, first, keep.as_str(), samples, model)
        })
        .unwrap();
        assert!(!prints().is_empty());
        assert!(!forgotten());
    }

    #[test]
    fn redo_profile_merge_respects_a_new_removal_on_the_survivor() {
        check_new_profile_removal(false);
    }

    #[test]
    fn redo_profile_merge_preserves_a_new_removal_on_the_source() {
        check_new_profile_removal(true);
    }

    fn check_new_profile_removal(on_source: bool) {
        use broscribe_core::ops;
        let (fx, id, keep) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let attribute = |segment: usize, name: &str| {
            let result = ops::with_index(&fx.lib, |tx, idx| {
                let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[segment]);
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::set_utterance_people(tx, idx, &id, &[fp], Some(name), model)
                })
            })
            .unwrap();
            let _ = super::tests::run(&fx, &cache);
            result
        };
        let source = attribute(1, "Synthetic Bo").0.utterance_people[0]
            .person_id
            .clone();
        let mut merge = merge_profiles(&fx, &keep, &source);
        merge.replay(&fx.lib, false).unwrap();

        // A second session restores the transcript but leaves a People removal in place.
        let (owner, segment) = if on_source { (&source, 2) } else { (&keep, 1) };
        let (meeting, edit) = attribute(segment, owner.as_str());
        let fp = ops::segment_fingerprint(&meeting.segments[segment]);
        let sample = fx
            .lib
            .load_voiceprints(owner)
            .unwrap()
            .embeddings
            .into_iter()
            .find(|p| p.source.line.as_ref() == Some(&fp))
            .unwrap();
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, owner, &sample.id))
            .unwrap();
        edit.unwrap().replay(&fx.lib, false).unwrap();
        assert!(
            fx.lib
                .load_voiceprints(owner)
                .unwrap()
                .explicitly_removed(&sample)
        );

        let snapshot = || {
            (
                fx.lib.load_meeting(&id).unwrap(),
                fx.lib.load_voiceprints(&keep).unwrap(),
                fx.lib.load_voiceprints(&source).unwrap(),
            )
        };
        let before = snapshot();
        assert_eq!(before.0.utterance_people[0].person_id, source);
        assert!(before.2.embeddings.iter().any(|p| p.source.line.is_some()));
        assert_eq!(
            merge.replay(&fx.lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(snapshot(), before);
    }

    #[test]
    fn profile_merge_keeps_a_forgotten_line_private_through_undo() {
        check_profile_merge_line_consent(true);
    }

    #[test]
    fn profile_merge_keeps_a_removed_line_sample_out_through_undo() {
        check_profile_merge_line_consent(false);
    }

    fn check_profile_merge_line_consent(forget: bool) {
        use broscribe_core::ops;
        let (fx, id, keep) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let confirm = |name: &str| {
            let m = ops::with_index(&fx.lib, |tx, idx| {
                let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
                ops::set_utterance_people(tx, idx, &id, &[fp], Some(name), model)
            })
            .unwrap();
            let _ = super::tests::run(&fx, &cache);
            m.utterance_people[0].person_id.clone()
        };
        let source = confirm("Synthetic Bo");
        let sample = fx
            .lib
            .load_voiceprints(&source)
            .unwrap()
            .embeddings
            .remove(0);
        assert!(sample.source.line.is_some());
        if forget {
            ops::with_index(&fx.lib, |tx, idx| {
                ops::forget_voice(tx, idx, source.as_str())
            })
            .unwrap();
        } else {
            fx.lib
                .write(|tx| ops::remove_voice_sample(tx, &source, &sample.id))
                .unwrap();
        }
        let mut merge = merge_profiles(&fx, &keep, &source);
        let removed = |id| {
            fx.lib
                .load_voiceprints(id)
                .unwrap()
                .explicitly_removed(&sample)
        };
        assert_eq!(removed(&keep), !forget);
        merge.replay(&fx.lib, false).unwrap();
        assert!(!removed(&keep));
        assert_eq!(removed(&source), !forget);
        merge.replay(&fx.lib, true).unwrap();
        assert_eq!(removed(&keep), !forget);
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[1], ops::MergeKeep::Second)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        edit.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert_eq!(
            fx.lib.load_meeting(&id).unwrap().utterance_people[0].person_id,
            keep
        );
        let learned = || {
            fx.lib
                .load_voiceprints(&keep)
                .unwrap()
                .embeddings
                .iter()
                .any(|vp| vp.source.line.is_some())
        };
        assert!(!learned());
        let attribute = |name| {
            ops::with_index(&fx.lib, |tx, idx| {
                let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::set_utterance_people(tx, idx, &id, &[fp], name, model)
                })
            })
            .unwrap()
            .1
            .expect("reconfirming a line needs its own Undo")
        };
        let mut renewal = attribute(Some(keep.as_str()));
        if !forget {
            let mut clear = attribute(None);
            let _ = super::tests::run(&fx, &cache);
            assert!(!learned());
            clear.replay(&fx.lib, false).unwrap();
            let mut repeat = attribute(Some(keep.as_str()));
            let _ = super::tests::run(&fx, &cache);
            assert!(learned());
            for redo in [false, true, false] {
                repeat.replay(&fx.lib, redo).unwrap();
                let _ = super::tests::run(&fx, &cache);
                assert!(learned());
                assert!(!removed(&keep));
            }
            for redo in [true, false] {
                clear.replay(&fx.lib, redo).unwrap();
                let _ = super::tests::run(&fx, &cache);
                assert_eq!(learned(), !redo);
            }
        }
        renewal.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(!learned());
        assert_eq!(removed(&keep), !forget);
        for _ in 0..2 {
            renewal.replay(&fx.lib, true).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(learned());
            assert!(!removed(&keep));
            renewal.replay(&fx.lib, false).unwrap();
            assert!(!learned());
            assert_eq!(removed(&keep), !forget);
        }
        merge.replay(&fx.lib, false).unwrap();
        assert_eq!(removed(&source), !forget);
    }

    #[test]
    fn queued_line_confirmation_cannot_reverse_a_later_removal() {
        check_displaced_line_renewal(MergeTiming::BeforeClaim);
    }

    #[test]
    fn undo_merge_after_line_extraction() {
        check_displaced_line_renewal(MergeTiming::DuringExtraction);
    }

    fn check_displaced_line_renewal(timing: MergeTiming) {
        use broscribe_core::ops;
        let (fx, id, _) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let confirm = || {
            ops::with_index(&fx.lib, |tx, idx| {
                let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
                ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Bo"), model)
            })
            .unwrap()
            .utterance_people[0]
                .person_id
                .clone()
        };
        let person = confirm();
        let _ = super::tests::run(&fx, &cache);
        let sample = fx.lib.load_voiceprints(&person).unwrap().embeddings[0].clone();
        confirm();
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person, &sample.id))
            .unwrap();
        correct_segment(&fx, &id, model, 1);
        let _ = super::tests::run(&fx, &cache);
        let removed = fx.lib.load_voiceprints(&person).unwrap();
        assert!(removed.explicitly_removed(&sample));
        assert!(removed.embeddings.is_empty());

        confirm();
        let mut edit = undo_displaced_confirmation(&fx, timing, &sample, &person, || {
            ops::with_index(&fx.lib, |tx, idx| {
                let spec =
                    ops::plan_line_merge(&tx.load_meeting(&id)?, &[1], ops::MergeKeep::Second)?;
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
                })
            })
            .unwrap()
            .1
            .unwrap()
        });
        let _ = super::tests::run(&fx, &cache);
        let renewed = fx.lib.load_voiceprints(&person).unwrap();
        assert!(!renewed.explicitly_removed(&sample));
        assert_eq!(renewed.embeddings.len(), 1);
        edit.replay(&fx.lib, true).unwrap();
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn removing_line_and_speaker_samples_of_the_same_audio_blocks_an_older_job() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let confirm = || {
            ops::with_index(&fx.lib, |tx, idx| {
                let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[0]);
                ops::set_utterance_people(tx, idx, &id, &[fp], Some(person.as_str()), model)
            })
            .unwrap();
        };
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let remove = |key: &str| {
            fx.lib
                .write(|tx| ops::remove_voice_sample(tx, &person, key))
                .unwrap();
        };
        let speaker = prints().embeddings.remove(0);
        confirm();
        let _ = super::tests::run(&fx, &cache);
        let line = prints()
            .embeddings
            .into_iter()
            .find(|p| p.source.line.is_some())
            .unwrap();
        assert_eq!(
            (speaker.source.start, speaker.source.end),
            (line.source.start, line.source.end)
        );
        remove(&speaker.id);
        confirm();
        remove(&line.id);
        let _ = super::tests::run(&fx, &cache);
        assert!(prints().embeddings.is_empty());
        confirm();
        let _ = super::tests::run(&fx, &cache);
        let renewed = prints();
        assert_eq!(renewed.embeddings[0].id, line.id);
        assert!(renewed.explicitly_removed(&speaker));
    }

    #[test]
    fn redo_sample_removal_rejects_a_line_rekeyed_by_an_independent_edit() {
        use broscribe_core::ops;
        let (fx, id, _) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let person = ops::with_index(&fx.lib, |tx, idx| {
            let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Bo"), model)
        })
        .unwrap()
        .utterance_people[0]
            .person_id
            .clone();
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let sample = prints().embeddings.remove(0);
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, _| {
                ops::remove_voice_sample(tx, &person, &sample.id)
            })
        })
        .unwrap()
        .1
        .unwrap();
        edit.replay(&fx.lib, false).unwrap();
        correct_segment(&fx, &id, model, 1);
        let corrected = prints();
        assert_ne!(corrected.embeddings[0].id, sample.id);
        assert_eq!(
            edit.replay(&fx.lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(prints(), corrected);
    }

    #[test]
    fn undo_sample_removal_respects_a_slot_filled_by_merge_learning() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let prints = || fx.lib.load_voiceprints(&person).unwrap();
        let mut full = prints();
        let original = full.embeddings[0].clone();
        for n in 1..identity::MAX_CONFIRMED {
            let mut unrelated = original.clone();
            unrelated.source.meeting_id = Some(fx.lib.new_meeting_id().unwrap());
            unrelated.source.sha256 = None;
            unrelated.id = format!("unrelated-{n}");
            full.embeddings.push(unrelated);
        }
        fx.lib.write(|tx| tx.save_voiceprints(&full)).unwrap();
        let mut removal = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)?;
            ops::record_review_edit(tx, idx, model, |tx, _| {
                ops::remove_voice_sample(tx, &person, &original.id)
            })
        })
        .unwrap()
        .1
        .unwrap();
        assert_eq!(prints().embeddings.len(), identity::MAX_CONFIRMED - 1);
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let refilled = prints();
        assert_eq!(refilled.embeddings.len(), identity::MAX_CONFIRMED);
        assert!(
            full.embeddings[1..]
                .iter()
                .all(|p| refilled.embeddings.contains(p))
        );
        let new = refilled
            .embeddings
            .iter()
            .find(|p| p.source.meeting_id.as_ref() == Some(&id))
            .unwrap();
        assert_eq!((new.source.start, new.source.end), (3.0, 6.0));
        assert_eq!(
            removal.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(prints(), refilled);
    }

    #[test]
    fn redo_split_keeps_renewed_line_learning_until_another_forget() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())?;
            let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[fp], Some(person.as_str()), model)
        })
        .unwrap();
        let check = |end| {
            let _ = super::tests::run(&fx, &cache);
            let prints = fx.lib.load_voiceprints(&person).unwrap();
            assert_eq!(prints.embeddings.len(), 1);
            assert_eq!(prints.embeddings[0].source.line.as_ref().unwrap().end, end);
        };
        check(6.0);
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let mut spec = ops::plan_line_split(
                &tx.load_meeting(&id)?,
                &[1],
                1,
                ops::SplitSpeakerTarget::NewSpeaker,
            )?;
            spec.split_segment.as_mut().unwrap().split_at_s = Some(5.0);
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::split_transcript_line(tx, idx, &id, &spec, model)
            })
        })
        .unwrap()
        .1
        .unwrap();
        check(5.0);
        edit.replay(&fx.lib, false).unwrap();
        check(6.0);
        edit.replay(&fx.lib, true).unwrap();
        check(5.0);
        edit.replay(&fx.lib, false).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())
        })
        .unwrap();
        assert_eq!(
            edit.replay(&fx.lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        let _ = super::tests::run(&fx, &cache);
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn redo_split_withdraws_only_audio_transferred_after_undo() {
        use broscribe_core::ops;
        // Split at a segment boundary and inside the second segment.
        for (words, boundary) in [(3, 3.0), (4, 4.5)] {
            let (fx, id, person) = three_turns_with_confirmed_first();
            let cache = fx._tmp.path().join("cache");
            let model = &fx.config.profile.speaker_embedding;
            let samples = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
            let original = samples()[0].id.clone();
            let mut split = ops::with_index(&fx.lib, |tx, idx| {
                let merge =
                    ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
                ops::merge_transcript_lines(tx, idx, &id, &merge, model, &fx.config.live)?;
                let mut spec = ops::plan_line_split(
                    &tx.load_meeting(&id)?,
                    &[0, 1],
                    words,
                    ops::SplitSpeakerTarget::NewSpeaker,
                )?;
                if let Some(part) = &mut spec.split_segment {
                    part.split_at_s = Some(boundary);
                }
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::split_transcript_line(tx, idx, &id, &spec, model)
                })
            })
            .unwrap()
            .1
            .unwrap();
            split.replay(&fx.lib, false).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(
                samples()
                    .iter()
                    .any(|p| p.source.start == 0.0 && p.source.end == 6.0)
            );

            split.replay(&fx.lib, true).unwrap();
            let check = || {
                let current = samples();
                assert!(
                    current.iter().all(|p| p.source.end <= boundary),
                    "split at {boundary}"
                );
                assert!(current.iter().any(|p| p.id == original));
            };
            check();
            let _ = super::tests::run(&fx, &cache);
            check();
        }
    }

    #[test]
    fn redo_split_keeps_the_unchanged_turn_learned_after_a_merge() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let cache = fx._tmp.path().join("cache");
        let model = &fx.config.profile.speaker_embedding;
        let first = SpeakerId::new(1).unwrap();
        let mut split = ops::with_index(&fx.lib, |tx, idx| {
            let merge = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &merge, model, &fx.config.live)?;
            let mut spec = ops::plan_line_split(
                &tx.load_meeting(&id)?,
                &[2],
                1,
                ops::SplitSpeakerTarget::Speaker { speaker_id: first },
            )?;
            spec.split_segment.as_mut().unwrap().split_at_s = Some(7.5);
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::split_transcript_line(tx, idx, &id, &spec, model)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let _ = super::tests::run(&fx, &cache);
        let samples = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
        let joined = samples()
            .into_iter()
            .find(|p| p.source.start == 0.0 && p.source.end == 6.0)
            .unwrap();
        split.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(samples().iter().all(|p| p.source.end <= 6.0));
        split.replay(&fx.lib, true).unwrap();
        assert!(samples().contains(&joined));
    }

    #[test]
    fn split_refresh_survives_redo_and_a_second_edit_after_renewal() {
        use broscribe_core::ops;
        enum Next {
            Redo,
            Merge,
            UndoSecondSplit,
        }
        for (next, refresh_first, forget) in [
            (Next::Merge, true, false),
            (Next::Merge, true, true),
            (Next::Merge, false, false),
            (Next::Redo, false, false),
            (Next::UndoSecondSplit, false, false),
            (Next::UndoSecondSplit, true, false),
        ] {
            let (fx, id, person) = three_turns_with_confirmed_first();
            let model = &fx.config.profile.speaker_embedding;
            let first = SpeakerId::new(1).unwrap();
            let cache = fx._tmp.path().join("cache");
            let (_, edit) = ops::with_index(&fx.lib, |tx, idx| {
                ops::forget_voice(tx, idx, person.as_str())?;
                let mut m = tx.load_meeting(&id)?;
                set_test_turns(&mut m, &[1, 1, 1]);
                let mut centroid = schema::Centroid::new(model, &[0.6, 0.8], 1);
                centroid.ranges = vec![[0.0, 9.0]];
                m.speaker_mut(first).unwrap().centroid = Some(centroid);
                tx.save_meeting(&m)?;
                idx.upsert_meeting(tx, &m)?;
                ops::name_speaker(tx, idx, &id, first, person.as_str(), vec![], model)?;
                let spec = ops::plan_line_split(
                    &tx.load_meeting(&id)?,
                    &[0, 1],
                    3,
                    ops::SplitSpeakerTarget::NewSpeaker,
                )?;
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::split_transcript_line(tx, idx, &id, &spec, model)
                })
            })
            .unwrap();
            assert!(
                fx.lib
                    .load_voiceprints(&person)
                    .unwrap()
                    .embeddings
                    .is_empty()
            );
            if refresh_first {
                run_centroid_refresh(&fx);
            }
            if matches!(next, Next::Redo) {
                let mut edit = edit.unwrap();
                edit.replay(&fx.lib, false).unwrap();
                let _ = super::tests::run(&fx, &cache);
                edit.replay(&fx.lib, true).unwrap();
            } else if matches!(next, Next::UndoSecondSplit) {
                let mut later = ops::with_index(&fx.lib, |tx, idx| {
                    let mut spec = ops::plan_line_split(
                        &tx.load_meeting(&id)?,
                        &[2],
                        1,
                        ops::SplitSpeakerTarget::NewSpeaker,
                    )?;
                    spec.split_segment.as_mut().unwrap().split_at_s = Some(7.5);
                    ops::record_review_edit(tx, idx, model, |tx, idx| {
                        ops::split_transcript_line(tx, idx, &id, &spec, model)
                    })
                })
                .unwrap()
                .1
                .unwrap();
                // Both the earlier centroid job and its child can have expired.
                let _ = super::tests::run(&fx, &cache);
                later.replay(&fx.lib, false).unwrap();
            } else {
                // Move another turn away while either job is still pending.
                ops::with_index(&fx.lib, |tx, idx| {
                    if forget {
                        ops::forget_voice(tx, idx, person.as_str())?;
                    }
                    let spec =
                        ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::Second)?;
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
                })
                .unwrap();
            }
            let _ = super::tests::run(&fx, &cache);
            let m = fx.lib.load_meeting(&id).unwrap();
            let centroid = m.speaker(first).unwrap().centroid.as_ref();
            let samples = fx.lib.load_voiceprints(&person).unwrap();
            assert_eq!(centroid.is_some(), !forget, "refresh={refresh_first}");
            assert_eq!(samples.embeddings.is_empty(), forget);
            if !forget && matches!(next, Next::Merge) {
                assert_eq!(centroid.unwrap().ranges, [[6.0, 9.0]]);
            }
        }
    }

    #[test]
    fn undo_shortening_a_displayed_line_preserves_both_samples_and_keep() {
        use broscribe_core::ops;
        let (fx, id, _) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let person = ops::with_index(&fx.lib, |tx, idx| {
            let mut m = tx.load_meeting(&id)?;
            set_test_turns(&mut m, &[1, 1, 3]);
            tx.save_meeting(&m)?;
            let fps = m.segments[..2]
                .iter()
                .map(ops::segment_fingerprint)
                .collect::<Vec<_>>();
            ops::set_utterance_people(tx, idx, &id, &fps, Some("Synthetic Bo"), model)
        })
        .unwrap()
        .utterance_people[0]
            .person_id
            .clone();
        let _ = super::tests::run(&fx, &cache);
        let prints = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
        let original = prints();
        assert_eq!(original.len(), 2);
        let first = original
            .iter()
            .find(|p| p.source.line.as_ref().unwrap().start == 0.0)
            .unwrap();
        let kept = fx.lib.person_dir(&person).join("identity-checks.json");
        let entry = format!("sample/{}/{model}", first.id);
        let decision = serde_json::json!({entry: "kept"});
        fsutil::write_json_atomic(&kept, &decision).unwrap();
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let edits = ops::plan_line_text_edits(&tx.load_meeting(&id)?, &[0, 1], "Shortened")?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::edit_transcript_text(tx, idx, &id, &edits, None, Some(model))
            })
        })
        .unwrap()
        .1
        .unwrap();
        for _ in 0..2 {
            let _ = super::tests::run(&fx, &cache);
            assert_eq!(prints().len(), 1);
            edit.replay(&fx.lib, false).unwrap();
            let restored = prints();
            assert_eq!(restored.len(), 2);
            assert!(original.iter().all(|sample| restored.contains(sample)));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&std::fs::read(&kept).unwrap())
                    .unwrap(),
                decision
            );
            edit.replay(&fx.lib, true).unwrap();
        }
    }

    #[test]
    fn renaming_after_forgetting_a_different_person_refreshes_the_speaker() {
        use broscribe_core::ops;
        for drain_before_split in [true, false] {
            let (fx, id, person) = three_turns_with_confirmed_first();
            let model = &fx.config.profile.speaker_embedding;
            let first = SpeakerId::new(1).unwrap();
            let queue = Queue::open(fx.lib.root()).unwrap();
            let cache = fx._tmp.path().join("cache");
            let name = || {
                ops::with_index(&fx.lib, |tx, idx| {
                    let named =
                        ops::name_speaker(tx, idx, &id, first, person.as_str(), vec![], model)?;
                    let input = ConfirmInput {
                        meeting_id: id.clone(),
                        speaker_id: named.speaker_id,
                        person_id: named.person_id,
                        model: model.clone(),
                    };
                    let revision = TranscriptRevision::capture(&tx.load_meeting(&id)?)?;
                    queue.enqueue_confirmation(tx, &input.key(), input.to_json(), &revision)
                })
                .unwrap()
            };
            let old = name();
            if drain_before_split {
                let _ = super::tests::run(&fx, &cache);
            } else {
                // Simulate the interval between worker completion and cleanup.
                fx.lib
                    .write(|tx| queue.set_state(tx, &old, JobState::Done, None))
                    .unwrap();
            }
            ops::with_index(&fx.lib, |tx, idx| {
                let other = ops::name_speaker(tx, idx, &id, first, "Synthetic Bo", vec![], model)?;
                ops::forget_person(tx, idx, other.person_id.as_str())
            })
            .unwrap();
            let prints = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
            let renewed = name();
            assert!(prints().is_empty());
            if drain_before_split {
                let _ = super::tests::run(&fx, &cache);
                assert!(
                    !prints().is_empty(),
                    "a fresh name can learn without the old centroid"
                );
                assert_ne!(old, renewed);
                // A new explicit request also restarts identical completed work.
                let done = name();
                fx.lib
                    .write(|tx| queue.set_state(tx, &done, JobState::Done, None))
                    .unwrap();
                let repeated = name();
                assert_eq!(queue.get(&repeated).unwrap().state, JobState::Queued);
                let _ = super::tests::run(&fx, &cache);
            }
            ops::with_index(&fx.lib, |tx, idx| {
                let mut spec = ops::plan_line_split(
                    &tx.load_meeting(&id)?,
                    &[0],
                    1,
                    ops::SplitSpeakerTarget::NewSpeaker,
                )?;
                spec.split_segment.as_mut().unwrap().split_at_s = Some(1.75);
                ops::split_transcript_line(tx, idx, &id, &spec, model)
            })
            .unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(
                fx.lib
                    .load_meeting(&id)
                    .unwrap()
                    .speaker(first)
                    .unwrap()
                    .centroid
                    .is_some()
            );
            assert!(prints().iter().any(|vp| vp.source.end == 1.75));
        }
    }

    #[test]
    fn split_or_merge_respects_a_pending_session_name_and_a_later_forget() {
        use broscribe_core::ops;
        for (merge_after_spelling, forget_again) in
            [(false, true), (false, false), (true, true), (true, false)]
        {
            let (fx, id, person) = three_turns_with_confirmed_first();
            let model = &fx.config.profile.speaker_embedding;
            let first = SpeakerId::new(1).unwrap();
            ops::with_index(&fx.lib, |tx, idx| {
                // The first queued request loses its authorization at Forget.
                // The new explicit name uses the same meeting, speaker and person.
                let old = ConfirmInput {
                    meeting_id: id.clone(),
                    speaker_id: first,
                    person_id: person.clone(),
                    model: model.clone(),
                };
                let revision = TranscriptRevision::capture(&tx.load_meeting(&id)?)?;
                Queue::open(tx.root())?.enqueue_confirmation(
                    tx,
                    &old.key(),
                    old.to_json(),
                    &revision,
                )?;
                ops::forget_voice(tx, idx, person.as_str())?;
                let named = ops::name_speaker(tx, idx, &id, first, person.as_str(), vec![], model)?;
                let input = ConfirmInput {
                    meeting_id: id.clone(),
                    speaker_id: named.speaker_id,
                    person_id: named.person_id,
                    model: model.clone(),
                };
                let m = tx.load_meeting(&id)?;
                assert!(m.speaker(first).unwrap().centroid.is_none());
                Queue::open(tx.root())?.enqueue_confirmation(
                    tx,
                    &input.key(),
                    input.to_json(),
                    &TranscriptRevision::capture(&m)?,
                )?;
                Ok(())
            })
            .unwrap();
            if merge_after_spelling {
                // Editing the third speaker changes the transcript revision
                // without changing the first speaker's recording or turns.
                ops::with_index(&fx.lib, |tx, idx| {
                    let edits = ops::plan_line_text_edits(
                        &tx.load_meeting(&id)?,
                        &[2],
                        "Revised sentence.",
                    )?;
                    ops::edit_transcript_text(tx, idx, &id, &edits, None, Some(model))
                })
                .unwrap();
            }
            ops::with_index(&fx.lib, |tx, idx| {
                if forget_again {
                    ops::forget_voice(tx, idx, person.as_str())?;
                }
                if merge_after_spelling {
                    let spec =
                        ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)?;
                    return Ok(());
                }
                let mut spec = ops::plan_line_split(
                    &tx.load_meeting(&id)?,
                    &[0],
                    1,
                    ops::SplitSpeakerTarget::NewSpeaker,
                )?;
                spec.split_segment.as_mut().unwrap().split_at_s = Some(1.75);
                ops::split_transcript_line(tx, idx, &id, &spec, model)?;
                Ok(())
            })
            .unwrap();
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            let m = fx.lib.load_meeting(&id).unwrap();
            assert_eq!(m.speaker(first).unwrap().centroid.is_none(), forget_again);
            assert_eq!(
                fx.lib
                    .load_voiceprints(&person)
                    .unwrap()
                    .embeddings
                    .is_empty(),
                forget_again
            );
        }
    }

    #[test]
    fn undo_split_keeps_a_new_line_correction_on_the_right_half() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let mut spec = ops::plan_line_split(
                &tx.load_meeting(&id)?,
                &[0],
                1,
                ops::SplitSpeakerTarget::NewSpeaker,
            )?;
            spec.split_segment.as_mut().unwrap().split_at_s = Some(1.5);
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::split_transcript_line(tx, idx, &id, &spec, model)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let corrected = ops::with_index(&fx.lib, |tx, idx| {
            let m = tx.load_meeting(&id)?;
            let right = m.segments.iter().find(|s| s.start == 1.5).unwrap();
            ops::set_utterance_people(
                tx,
                idx,
                &id,
                &[ops::segment_fingerprint(right)],
                Some("Synthetic Bo"),
                model,
            )
        })
        .unwrap();
        assert_eq!(
            edit.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), corrected);
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn undo_sample_removal_rechecks_the_line_or_speaker_after_a_merge() {
        use broscribe_core::ops;
        for line in [true, false] {
            let (fx, id, mut person) = three_turns_with_confirmed_first();
            let model = &fx.config.profile.speaker_embedding;
            if line {
                let corrected = ops::with_index(&fx.lib, |tx, idx| {
                    let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
                    ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Bo"), model)
                })
                .unwrap();
                person = corrected.utterance_people[0].person_id.clone();
                let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            }
            let original = fx.lib.load_voiceprints(&person).unwrap().embeddings[0].clone();
            assert_eq!(original.source.line.is_some(), line);
            let mut removal = ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, model, |tx, _| {
                    ops::remove_voice_sample(tx, &person, &original.id)
                })
            })
            .unwrap()
            .1
            .unwrap();
            // Before the merge the same receipt is reversible.
            removal.replay(&fx.lib, false).unwrap();
            assert!(
                fx.lib
                    .load_voiceprints(&person)
                    .unwrap()
                    .embeddings
                    .contains(&original)
            );
            removal.replay(&fx.lib, true).unwrap();
            ops::with_index(&fx.lib, |tx, idx| {
                let spec = ops::plan_line_merge(
                    &tx.load_meeting(&id)?,
                    &[u32::from(line)],
                    ops::MergeKeep::Second,
                )?;
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
            .unwrap();
            assert_eq!(
                removal.replay(&fx.lib, false).unwrap_err().code(),
                "identity_edit_changed"
            );
            let prints = fx.lib.load_voiceprints(&person).unwrap();
            assert!(prints.explicitly_removed(&original));
            assert!(prints.embeddings.is_empty());
        }
    }

    #[test]
    fn split_does_not_restore_a_removed_sample_from_an_untouched_turn() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let sample = fx.lib.load_voiceprints(&person).unwrap().embeddings[0].clone();
        ops::with_index(&fx.lib, |tx, idx| {
            let mut m = tx.load_meeting(&id)?;
            let first = SpeakerId::new(1).unwrap();
            let name = m.speaker(first).unwrap().clone();
            set_test_turns(&mut m, &[1, 2, 1]);
            let sp = m.speaker_mut(first).unwrap();
            sp.assignment = name.assignment;
            sp.person_id = name.person_id;
            sp.centroid = name.centroid;
            tx.save_meeting(&m)?;
            idx.upsert_meeting(tx, &m)?;
            ops::remove_voice_sample(tx, &person, &sample.id)?;
            let mut spec = ops::plan_line_split(&m, &[2], 1, ops::SplitSpeakerTarget::NewSpeaker)?;
            spec.split_segment.as_mut().unwrap().split_at_s = Some(7.5);
            ops::split_transcript_line(tx, idx, &id, &spec, model)
        })
        .unwrap();
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = fx.lib.load_voiceprints(&person).unwrap();
        assert!(prints.explicitly_removed(&sample));
        assert!(prints.embeddings.iter().all(|p| p.id != sample.id));
    }

    #[test]
    fn undo_correction_only_merge_rechecks_the_confirmed_owner() {
        use broscribe_core::ops;
        for rename in [true, false] {
            let (fx, id, ana) = three_turns_with_confirmed_first();
            let model = &fx.config.profile.speaker_embedding;
            let first = SpeakerId::new(1).unwrap();
            let original = fx.lib.load_voiceprints(&ana).unwrap();
            assert_eq!(original.embeddings.len(), 1);
            // Both turns belong to the same speaker. Only the second
            // line has a correction, so the first still teaches Ana.
            let corrected = ops::with_index(&fx.lib, |tx, idx| {
                let join =
                    ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
                ops::merge_transcript_lines(tx, idx, &id, &join, model, &fx.config.live)?;
                let line = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
                ops::set_utterance_people(tx, idx, &id, &[line], Some("Synthetic Bo"), model)
            })
            .unwrap();
            let bo = &corrected.utterance_people[0].person_id;
            assert_eq!(fx.lib.load_voiceprints(&ana).unwrap(), original);
            let mut edit = ops::with_index(&fx.lib, |tx, idx| {
                let join = ops::plan_line_merge(&corrected, &[0], ops::MergeKeep::Second)?;
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::merge_transcript_lines(tx, idx, &id, &join, model, &fx.config.live)
                })
            })
            .unwrap()
            .1
            .unwrap();
            assert!(fx.lib.load_voiceprints(&ana).unwrap().embeddings.is_empty());
            if !rename {
                edit.replay(&fx.lib, false).unwrap();
                assert_eq!(fx.lib.load_voiceprints(&ana).unwrap(), original);
                edit.replay(&fx.lib, true).unwrap();
            }
            ops::with_index(&fx.lib, |tx, idx| {
                if rename {
                    ops::name_speaker(tx, idx, &id, first, bo.as_str(), vec![], model)?;
                } else {
                    ops::unconfirm_speaker(tx, idx, &id, first, Some(ana.as_str()), model, None)?;
                }
                Ok(())
            })
            .unwrap();
            let after = fx.lib.load_meeting(&id).unwrap();
            let samples = |person| fx.lib.load_voiceprints(person).unwrap();
            let before = (samples(&ana), samples(bo));
            assert!(before.0.embeddings.is_empty());
            assert_ne!(after.speaker(first).unwrap().named_person(), Some(&ana));
            let undo = edit.replay(&fx.lib, false);
            assert!(
                !samples(&ana).embeddings.contains(&original.embeddings[0]),
                "Undo restored the former owner's original confirmation"
            );
            assert_eq!(undo.unwrap_err().code(), "identity_edit_changed");
            assert_eq!(fx.lib.load_meeting(&id).unwrap(), after);
            assert_eq!((samples(&ana), samples(bo)), before);
        }
    }

    #[test]
    fn undo_unconfirm_respects_a_later_line_correction() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::unconfirm_speaker(
                    tx,
                    idx,
                    &id,
                    SpeakerId::new(1).unwrap(),
                    Some(person.as_str()),
                    model,
                    None,
                )
            })
        })
        .unwrap()
        .1
        .unwrap();
        let corrected = ops::with_index(&fx.lib, |tx, idx| {
            let line = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[0]);
            ops::set_utterance_people(tx, idx, &id, &[line], Some("Synthetic Bo"), model)
        })
        .unwrap();
        assert_eq!(
            edit.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), corrected);
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn split_refreshes_an_automatic_match_in_a_later_meeting_after_renewal() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let first = SpeakerId::new(1).unwrap();
        let mut models = crate::testutil::models();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())?;
            let samples = confirmation_samples(
                tx.library(),
                &fx.chain,
                models.embedder.as_ref(),
                &id,
                first,
            )?;
            ops::name_speaker(tx, idx, &id, first, person.as_str(), samples, model)
        })
        .unwrap();
        assert!(
            !fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
        let wav = fx.wav("later.wav", &[(Some(0), 3.0), (Some(1), 3.0)]);
        let later = import_file(&fx.env(), &mut models, &wav, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        ops::with_index(&fx.lib, |tx, idx| {
            let mut m = tx.load_meeting(&later)?;
            set_test_turns(&mut m, &[1, 1]);
            let sp = m.speaker_mut(first).unwrap();
            sp.assignment = Assignment::Auto;
            sp.auto_source = Some(schema::AutoNameSource::Voice);
            sp.person_id = Some(person.clone());
            let mut centroid = schema::Centroid::new(model, &[0.6, 0.8], 1);
            centroid.ranges = vec![[0.0, 6.0]];
            sp.centroid = Some(centroid);
            tx.save_meeting(&m)?;
            idx.upsert_meeting(tx, &m)?;
            let spec = ops::plan_line_split(&m, &[0, 1], 3, ops::SplitSpeakerTarget::NewSpeaker)?;
            ops::split_transcript_line(tx, idx, &later, &spec, model)
        })
        .unwrap();
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let m = fx.lib.load_meeting(&later).unwrap();
        assert!(m.speaker(first).unwrap().centroid.is_some());
    }

    #[test]
    fn replay_split_allows_naming_before_the_centroid_refresh() {
        use broscribe_core::ops;
        let (fx, id, _) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[1], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
        })
        .unwrap();
        let _ = super::tests::run(&fx, &cache);
        let (outcome, edit) = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_split(
                &tx.load_meeting(&id)?,
                &[1, 2],
                3,
                ops::SplitSpeakerTarget::NewSpeaker,
            )?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::split_transcript_line(tx, idx, &id, &spec, model)
            })
        })
        .unwrap();
        let mut edit = edit.unwrap();
        let (_, events) = super::tests::run(&fx, &cache);
        let refreshed = || {
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(outcome.new_speaker)
                .unwrap()
                .centroid
                .is_some()
        };
        assert!(refreshed(), "{events:?}");
        edit.replay(&fx.lib, false).unwrap();
        edit.replay(&fx.lib, true).unwrap();
        assert!(!refreshed());
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(
                tx,
                idx,
                &id,
                outcome.new_speaker,
                "Synthetic Bo",
                vec![],
                model,
            )
        })
        .unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(refreshed(), "naming must not discard the pending refresh");
    }

    #[test]
    fn chained_merge_replay_restores_pending_work_for_an_emptied_speaker() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let cache = fx._tmp.path().join("cache");
        let original = fx.lib.load_voiceprints(&person).unwrap().embeddings[0].clone();
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person, &original.id))
            .unwrap();
        let merge = |keep| {
            ops::with_index(&fx.lib, |tx, idx| {
                let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], keep)?;
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
                })
            })
            .unwrap()
            .1
            .unwrap()
        };
        let mut first = merge(ops::MergeKeep::First);
        let mut second = merge(ops::MergeKeep::Second);
        let _ = super::tests::run(&fx, &cache);
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
        second.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        let prints = fx.lib.load_voiceprints(&person).unwrap();
        assert!(prints.explicitly_removed(&original));
        assert!(
            prints.embeddings.iter().any(|vp| vp.source.end > 3.5),
            "Undo refreshes AB"
        );
        first.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn chained_merge_replay_reissues_confirmation_for_the_restored_audio() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let cache = fx._tmp.path().join("cache");
        let model = fx.config.profile.speaker_embedding.clone();
        let original = fx.lib.load_voiceprints(&person).unwrap().embeddings[0]
            .id
            .clone();
        let merge_next = || {
            ops::with_index(&fx.lib, |tx, idx| {
                let meeting = tx.load_meeting(&id)?;
                let spec = ops::plan_line_merge(&meeting, &[0], ops::MergeKeep::First)?;
                ops::record_review_edit(tx, idx, &model, |tx, idx| {
                    ops::merge_transcript_lines(
                        tx,
                        idx,
                        &meeting.id,
                        &spec,
                        &model,
                        &fx.config.live,
                    )
                })
            })
            .unwrap()
            .1
            .unwrap()
        };
        let mut first = merge_next();
        let mut second = merge_next();
        let learned_after = |time| {
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .iter()
                .any(|sample| sample.source.end > time)
        };
        let _ = super::tests::run(&fx, &cache);
        assert!(learned_after(6.5));
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person, &original))
            .unwrap();
        second.replay(&fx.lib, false).unwrap();
        assert!(!learned_after(6.5), "Undo withdraws ABC");
        let _ = super::tests::run(&fx, &cache);
        assert!(
            learned_after(3.5) && !learned_after(6.5),
            "Undo refreshes AB"
        );
        first.replay(&fx.lib, false).unwrap();
        assert!(!learned_after(3.5));
        let _ = super::tests::run(&fx, &cache);
        assert!(
            !fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .iter()
                .any(|vp| vp.id == original),
            "Undo must not relearn a sample removed in People"
        );
        first.replay(&fx.lib, true).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(
            learned_after(3.5) && !learned_after(6.5),
            "Redo refreshes AB"
        );
        second.replay(&fx.lib, true).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(learned_after(6.5), "Redo refreshes ABC");

        // This sample did not exist in either merge receipt.
        let abc = fx
            .lib
            .load_voiceprints(&person)
            .unwrap()
            .embeddings
            .into_iter()
            .find(|sample| sample.source.end > 6.5)
            .unwrap()
            .id;
        let mut removal = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &model, |tx, _| {
                ops::remove_voice_sample(tx, &person, &abc)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let has_abc = || {
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .iter()
                .any(|vp| vp.id == abc)
        };
        assert!(!has_abc());
        // The user undoes both decisions in order, then redoes them.
        // Background learning may complete on either side of removal Redo.
        for finish_first in [false, true] {
            removal.replay(&fx.lib, false).unwrap();
            assert!(has_abc());
            second.replay(&fx.lib, false).unwrap();
            assert!(!has_abc());
            second.replay(&fx.lib, true).unwrap();
            if finish_first {
                let _ = super::tests::run(&fx, &cache);
                assert!(has_abc());
            }
            removal.replay(&fx.lib, true).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(!has_abc());
        }
        second.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        second.replay(&fx.lib, true).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(
            !has_abc(),
            "Redo must not relearn a later sample removed in People"
        );
    }

    #[test]
    fn replay_distinguishes_moved_samples_from_manual_removals() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let fx = Fixture::new();
        let cache = fx._tmp.path().join("cache");
        let model = fx.config.profile.speaker_embedding.clone();
        let wav = fx.wav("same-person.wav", &[(Some(0), 6.0)]);
        let mut models = crate::testutil::models();
        let out = import_file(&fx.env(), &mut models, &wav, &ImportOptions::default()).unwrap();
        let id = &out.meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let second = SpeakerId::new(2).unwrap();
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Ana");
        fx.lib
            .write(|tx| {
                tx.save_person(&person)?;
                let mut m = tx.load_meeting(id)?;
                let centroid = m.speaker(first).unwrap().centroid.clone().unwrap();
                set_test_turns(&mut m, &[1, 2]);
                m.segments[0].end = 2.5;
                m.speakers[0].clean_speech = vec![[0.0, 2.5]];
                m.speakers[0].talk_s = 2.5;
                // Empty text is hidden in the transcript. The unassigned
                // interval still separates the worker's two audio ranges.
                let mut gap = m.segments[0].clone();
                gap.id = 2;
                gap.start = 2.5;
                gap.end = 3.0;
                gap.speaker = None;
                gap.text.clear();
                m.segments.insert(1, gap);
                for sp in &mut m.speakers {
                    sp.centroid = Some(centroid.clone());
                    sp.assignment = Assignment::Confirmed;
                    sp.person_id = Some(person.id.clone());
                }
                tx.save_meeting(&m)?;
                let samples = confirmation_samples(
                    tx.library(),
                    &fx.chain,
                    models.embedder.as_ref(),
                    id,
                    second,
                )?;
                let sample = sample_voiceprint(
                    &person.id,
                    &model,
                    &m,
                    second,
                    &m.speaker_namespace,
                    &samples[0],
                    VoiceprintKind::Confirmation,
                );
                tx.upsert_voiceprints(&person.id, vec![sample])?;
                Ok(())
            })
            .unwrap();
        let prints = || fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
        let moved = prints()[0].id.clone();
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(id)?, &[0], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, &model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, id, &spec, &model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        edit.replay(&fx.lib, false).unwrap();
        edit.replay(&fx.lib, true).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(
            prints()
                .iter()
                .any(|vp| vp.id == moved && vp.source.speaker_id == Some(first))
        );
        let mut removal = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, &model, |tx, _| {
                ops::remove_voice_sample(tx, &person.id, &moved)
            })
        })
        .unwrap()
        .1
        .unwrap();
        edit.replay(&fx.lib, false).unwrap();
        assert!(
            !prints().iter().any(|vp| vp.id == moved),
            "Undo must respect a manual removal after a speaker change"
        );
        edit.replay(&fx.lib, true).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(!prints().iter().any(|vp| vp.id == moved));
        let mut renewal = ops::with_index(&fx.lib, |tx, idx| {
            let samples =
                confirmation_samples(tx.library(), &fx.chain, models.embedder.as_ref(), id, first)?;
            ops::record_review_edit(tx, idx, &model, |tx, idx| {
                ops::name_speaker(tx, idx, id, first, person.id.as_str(), samples, &model)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let renewed = || {
            let profile = fx.lib.load_voiceprints(&person.id).unwrap();
            profile
                .embeddings
                .iter()
                .any(|p| p.id == moved && !profile.explicitly_removed(p))
        };
        assert!(renewed());
        renewal.replay(&fx.lib, false).unwrap();
        assert!(!renewed());
        removal.replay(&fx.lib, false).unwrap();
        assert!(renewed());
        removal.replay(&fx.lib, true).unwrap();
        assert!(!renewed());
        renewal.replay(&fx.lib, true).unwrap();
        assert!(renewed());
        // A separate deletion of the same sample wins over the old receipt.
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person.id, &moved))
            .unwrap();
        assert_eq!(
            removal.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert!(!renewed());
    }

    fn correct_segment(
        fx: &Fixture,
        id: &MeetingId,
        model: &str,
        index: usize,
    ) -> broscribe_core::ops::ReviewEdit {
        use broscribe_core::ops;
        ops::with_index(&fx.lib, |tx, idx| {
            let meeting = tx.load_meeting(id)?;
            let edits = [ops::SegmentTextEdit {
                fingerprint: ops::segment_fingerprint(&meeting.segments[index]),
                text: "Updated spelling.".into(),
            }];
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::edit_transcript_text(tx, idx, id, &edits, None, Some(model))
            })
        })
        .unwrap()
        .1
        .expect("spelling edit produces Undo receipt")
    }

    // One three-second transcript turn per tone, independent of fake ASR boundaries.
    fn set_test_turns(m: &mut Meeting, labels: &[u32]) {
        let base = m.segments[0].clone();
        m.segments.clear();
        m.speakers.clear();
        for (i, label) in labels.iter().copied().enumerate() {
            let id = SpeakerId::new(label).unwrap();
            let start = i as f64 * 3.0;
            let mut seg = base.clone();
            seg.text = format!("Synthetic line {i}");
            seg.id = i as u32;
            seg.start = start;
            seg.end = start + 3.0;
            seg.speaker = Some(id);
            seg.speech_overlap.clear();
            seg.words.clear();
            m.segments.push(seg);
            if m.speaker(id).is_none() {
                m.speakers.push(schema::Speaker::new(id, &base.track));
            }
            let sp = m.speaker_mut(id).unwrap();
            sp.talk_s += 3.0;
            sp.clean_speech.push([start, start + 3.0]);
        }
    }

    #[test]
    fn split_confirmation_cannot_relearn_after_forget_and_reprocessing() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let first = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        ops::with_index(&fx.lib, |tx, idx| {
            let target = ops::SplitSpeakerTarget::Speaker { speaker_id: first };
            let spec = ops::plan_line_split(&tx.load_meeting(&id)?, &[2], 2, target)?;
            ops::split_transcript_line(tx, idx, &id, &spec, model)
        })
        .unwrap();
        let request = Queue::open(fx.lib.root())
            .unwrap()
            .list(CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .find(|job| job.input["speaker_id"] == first.to_string())
            .unwrap();
        assert_eq!(
            request.input["forget_fence"],
            broscribe_core::live_identity::forget_fence(&fx.lib, person.as_str()).unwrap()
        );
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())
        })
        .unwrap();
        crate::reprocess::reprocess(
            &fx.env(),
            &mut crate::testutil::models(),
            &id,
            Default::default(),
        )
        .unwrap();
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let speaker = meeting.speaker(first).unwrap();
        assert_eq!(speaker.named_person(), Some(&person));
        assert!(speaker.centroid.is_some());
        run_job(&fx, &request.id);
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn reprocessing_a_forgotten_voice_does_not_authorize_merge_learning() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())
        })
        .unwrap();
        crate::reprocess::reprocess(
            &fx.env(),
            &mut crate::testutil::models(),
            &id,
            Default::default(),
        )
        .unwrap();
        let before = fx.lib.load_meeting(&id).unwrap();
        let speaker = before.speaker(before.segments[0].speaker.unwrap()).unwrap();
        assert_eq!(speaker.named_person(), Some(&person));
        assert!(before.speaker_forget_revisions.contains_key(&speaker.id));
        assert!(
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .is_empty()
        );
        let spec =
            ops::plan_line_merge(&before, &[before.segments[0].id], ops::MergeKeep::First).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        for redo in [None, Some(false), Some(true)] {
            if let Some(redo) = redo {
                edit.replay(&fx.lib, redo).unwrap();
            }
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            assert!(
                fx.lib
                    .load_voiceprints(&person)
                    .unwrap()
                    .embeddings
                    .is_empty(),
                "replay={redo:?}"
            );
        }
    }

    #[test]
    fn forget_person_blocks_centroid_refresh_before_and_after_a_merge() {
        use broscribe_core::ops;
        for forget_first in [false, true] {
            let (fx, id, _) = three_turns_with_confirmed_first();
            let model = &fx.config.profile.speaker_embedding;
            let moved = SpeakerId::new(2).unwrap();
            let kept = SpeakerId::new(3).unwrap();
            ops::with_index(&fx.lib, |tx, idx| {
                let mut meeting = tx.load_meeting(&id)?;
                set_test_turns(&mut meeting, &[2, 3, 2]);
                let mut centroid = schema::Centroid::new(model, &[0.6, 0.8], 1);
                centroid.ranges = vec![[0.0, 3.0]];
                meeting.speaker_mut(moved).unwrap().centroid = Some(centroid);
                tx.save_meeting(&meeting)?;
                idx.upsert_meeting(tx, &meeting)
            })
            .unwrap();
            let forget = || {
                ops::with_index(&fx.lib, |tx, idx| {
                    let name =
                        ops::name_speaker(tx, idx, &id, moved, "Synthetic Bo", vec![], model)?;
                    ops::forget_person(tx, idx, name.person_id.as_str())
                })
                .unwrap();
            };
            if forget_first {
                forget();
            }
            let mut edit = ops::with_index(&fx.lib, |tx, idx| {
                let spec =
                    ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::Second)?;
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
                })
            })
            .unwrap()
            .1
            .unwrap();
            if !forget_first {
                forget();
            }
            let drain = || {
                let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
                let meeting = fx.lib.load_meeting(&id).unwrap();
                assert!(
                    meeting.speaker(moved).unwrap().centroid.is_none(),
                    "forget_first={forget_first}"
                );
                meeting
            };
            assert!(drain().speaker(kept).unwrap().centroid.is_some());
            if forget_first {
                for redo in [false, true] {
                    edit.replay(&fx.lib, redo).unwrap();
                    drain();
                }
                // Returning a turn to this same anonymous speaker is not consent.
                ops::with_index(&fx.lib, |tx, idx| {
                    let target = ops::SplitSpeakerTarget::Speaker { speaker_id: moved };
                    let spec = ops::plan_line_split(&tx.load_meeting(&id)?, &[0, 1], 3, target)?;
                    ops::split_transcript_line(tx, idx, &id, &spec, model)
                })
                .unwrap();
                drain();
                // A new confirmation with samples authorizes this speaker again.
                let samples = confirmation_samples(
                    &fx.lib,
                    &fx.chain,
                    crate::testutil::models().embedder.as_ref(),
                    &id,
                    moved,
                )
                .unwrap();
                assert!(!samples.is_empty());
                ops::with_index(&fx.lib, |tx, idx| {
                    ops::name_speaker(tx, idx, &id, moved, "Synthetic Cy", samples, model)?;
                    let spec =
                        ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::Second)?;
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
                })
                .unwrap();
                let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
                assert!(
                    fx.lib
                        .load_meeting(&id)
                        .unwrap()
                        .speaker(moved)
                        .unwrap()
                        .centroid
                        .is_some()
                );
            } else {
                assert_eq!(
                    edit.replay(&fx.lib, false).unwrap_err().code(),
                    "identity_edit_changed"
                );
                drain();
            }
        }
    }

    #[test]
    fn replay_renewed_voice_refreshes_the_surviving_turn() {
        use broscribe_core::ops;
        let (fx, id, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let first = SpeakerId::new(1).unwrap();
        let cache = fx._tmp.path().join("cache");
        let (_, edit) = ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.as_str())?;
            let mut meeting = tx.load_meeting(&id)?;
            set_test_turns(&mut meeting, &[1, 2, 1]);
            let mut centroid = schema::Centroid::new(model, &[0.6, 0.8], 1);
            centroid.ranges = vec![[0.0, 3.0]];
            meeting.speaker_mut(first).unwrap().centroid = Some(centroid);
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            ops::name_speaker(tx, idx, &id, first, person.as_str(), vec![], model)?;
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::Second)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap();
        let mut edit = edit.unwrap();
        // Let the first refresh expire on Undo before processing Redo.
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
        let queue = Queue::open(fx.lib.root()).unwrap();
        let refresh = queue
            .list(CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .find(|job| job.key.contains("/centroids/"))
            .unwrap();
        edit.replay(&fx.lib, false).unwrap();
        run_job(&fx, &refresh.id);
        edit.replay(&fx.lib, true).unwrap();
        let _ = super::tests::run(&fx, &cache);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        let centroid = meeting.speaker(first).unwrap().centroid.as_ref().unwrap();
        assert_eq!(centroid.ranges, [[6.0, 9.0]]);
        let prints = fx.lib.load_voiceprints(&person).unwrap();
        assert!(prints.embeddings.iter().any(|vp| vp.source.start >= 6.0));
    }

    #[test]
    fn successive_merges_refresh_only_the_remaining_voice_unless_forgotten() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        for (renew, refresh_first, forget) in [
            (false, false, false),
            (true, false, false),
            (true, false, true),
            (true, true, false),
            (true, true, true),
        ] {
            let fx = Fixture::new();
            let cache = fx._tmp.path().join("cache");
            let model = fx.config.profile.speaker_embedding.clone();
            let wav = fx.wav(
                "successive.wav",
                &[
                    (Some(0), 3.0),
                    (Some(1), 3.0),
                    (Some(0), 3.0),
                    (Some(2), 3.0),
                    (Some(0), 3.0),
                ],
            );
            let out = import_file(
                &fx.env(),
                &mut crate::testutil::models(),
                &wav,
                &ImportOptions::default(),
            )
            .unwrap();
            let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Ana");
            let first = SpeakerId::new(1).unwrap();
            ops::with_index(&fx.lib, |tx, idx| {
                tx.save_person(&person)?;
                idx.upsert_person(tx, &person)?;
                if renew {
                    ops::forget_voice(tx, idx, person.id.as_str())?;
                }
                let mut m = tx.load_meeting(&out.meeting_id)?;
                set_test_turns(&mut m, &[1, 2, 1, 3, 1]);
                let sp = m.speaker_mut(first).unwrap();
                sp.assignment = Assignment::Confirmed;
                sp.person_id = Some(person.id.clone());
                let mut centroid = schema::Centroid::new(&model, &[0.6, 0.8], 3);
                centroid.ranges = vec![[0.0, 3.0], [6.0, 9.0], [12.0, 15.0]];
                sp.centroid = Some(centroid);
                tx.save_meeting(&m)?;
                idx.upsert_meeting(tx, &m)?;
                if renew {
                    ops::name_speaker(tx, idx, &m.id, first, person.id.as_str(), vec![], &model)?;
                }
                Ok(())
            })
            .unwrap();
            for segment in [0, 2] {
                if segment == 2 && refresh_first {
                    // Finish the centroid refresh, leaving its confirmation queued.
                    run_centroid_refresh(&fx);
                }
                ops::with_index(&fx.lib, |tx, idx| {
                    if segment == 2 && forget {
                        ops::forget_voice(tx, idx, person.id.as_str())?;
                    }
                    let m = tx.load_meeting(&out.meeting_id)?;
                    let spec = ops::plan_line_merge(&m, &[segment], ops::MergeKeep::Second)?;
                    ops::merge_transcript_lines(tx, idx, &m.id, &spec, &model, &fx.config.live)
                })
                .unwrap();
            }
            let _ = super::tests::run(&fx, &cache);
            let m = fx.lib.load_meeting(&out.meeting_id).unwrap();
            let restored = m.speaker(first).unwrap().centroid.as_ref();
            let learned = fx.lib.load_voiceprints(&person.id).unwrap();
            if forget {
                assert!(restored.is_none() && learned.embeddings.is_empty());
            } else {
                assert_eq!(
                    restored.expect("refresh the remaining turn").ranges,
                    [[12.0, 15.0]]
                );
                assert!(!learned.embeddings.is_empty());
                assert!(learned.embeddings.iter().all(|vp| vp.source.start >= 12.0));
            }
        }
    }

    #[test]
    fn successive_merges_preserve_queued_speaker_and_centroid_work() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;

        for (deferred, lose_turn) in [(false, false), (true, false), (false, true)] {
            let fx = Fixture::new();
            let cache = fx._tmp.path().join("cache");
            let model = fx.config.profile.speaker_embedding.clone();
            let wav = fx.wav(
                "independent-merges.wav",
                &[
                    (Some(0), 3.0),
                    (Some(1), 3.0),
                    (Some(2), 3.0),
                    (Some(3), 3.0),
                ],
            );
            let out = import_file(
                &fx.env(),
                &mut crate::testutil::models(),
                &wav,
                &ImportOptions::default(),
            )
            .unwrap();
            let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Ana");
            let first = SpeakerId::new(1).unwrap();
            fx.lib
                .write(|tx| {
                    tx.save_person(&person)?;
                    let mut meeting = tx.load_meeting(&out.meeting_id)?;
                    let mut centroid = meeting.speaker(first).unwrap().centroid.clone();
                    // The last turn can belong to S1 but lie outside the centroid.
                    if lose_turn {
                        centroid.as_mut().unwrap().ranges = vec![[0.0, 3.0]];
                    }
                    set_test_turns(&mut meeting, &[1, 2, 3, if lose_turn { 1 } else { 4 }]);
                    let speaker = meeting.speaker_mut(first).unwrap();
                    speaker.assignment = Assignment::Confirmed;
                    speaker.person_id = Some(person.id.clone());
                    if !deferred {
                        speaker.centroid = centroid;
                    }
                    tx.save_meeting(&meeting)
                })
                .unwrap();
            for segment in [0, 2] {
                let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
                let spec =
                    ops::plan_line_merge(&meeting, &[segment], ops::MergeKeep::First).unwrap();
                ops::with_index(&fx.lib, |tx, idx| {
                    ops::merge_transcript_lines(
                        tx,
                        idx,
                        &meeting.id,
                        &spec,
                        &model,
                        &fx.config.live,
                    )
                })
                .unwrap();
            }
            // Correcting a word does not move the audio being learned.
            correct_segment(&fx, &out.meeting_id, &model, 0);
            let _ = super::tests::run(&fx, &cache);
            let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
            assert!(
                meeting.speaker(first).unwrap().centroid.is_some(),
                "deferred={deferred}"
            );
            assert!(
                fx.lib
                    .load_voiceprints(&person.id)
                    .unwrap()
                    .embeddings
                    .iter()
                    .any(|sample| sample.source.end > 3.5),
                "the first merge still learns from its own audio, deferred={deferred} lose_turn={lose_turn}"
            );
        }
    }

    fn full_voice_profile(person: &PersonId, model: &str, dim: usize) -> Voiceprints {
        let other = Meeting::new(
            MeetingId::parse("m-222222").unwrap(),
            schema::Source::Import,
            schema::now(),
        );
        let mut sample = ConfirmationSample {
            start: 0.0,
            end: 2.0,
            vector: vec![0.0; dim],
            namespace: None,
        };
        sample.vector[0] = 1.0;
        let speaker = SpeakerId::new(1).unwrap();
        let mut existing = Voiceprints::empty(person.clone());
        for _ in 0..identity::MAX_CONFIRMED {
            existing.embeddings.push(sample_voiceprint(
                person,
                model,
                &other,
                speaker,
                "",
                &sample,
                VoiceprintKind::Confirmation,
            ));
            sample.start += 2.0;
            sample.end += 2.0;
        }
        existing
    }

    #[test]
    fn merge_confirmation_at_the_cap_keeps_samples_from_other_meetings() {
        let fx = Fixture::new();
        let model = fx.config.profile.speaker_embedding.clone();
        let person = schema::Person::new(fx.lib.new_person_id(), "Robin Synthetic");
        let meeting = Meeting::new(
            MeetingId::parse("m-111111").unwrap(),
            schema::Source::Import,
            schema::now(),
        );
        let existing = full_voice_profile(&person.id, &model, 2);
        let candidate = sample_voiceprint(
            &person.id,
            &model,
            &meeting,
            SpeakerId::new(1).unwrap(),
            "",
            &ConfirmationSample {
                start: 0.0,
                end: 1.0,
                vector: vec![0.0, 1.0],
                namespace: None,
            },
            VoiceprintKind::Confirmation,
        );
        fx.lib
            .write(|tx| {
                tx.save_person(&person)?;
                tx.save_voiceprints(&existing)?;
                // Also when the job would have replaced the naming's fallback.
                let mut with_fallback = existing.clone();
                with_fallback.embeddings.push(candidate.clone());
                for before in [&existing, &with_fallback] {
                    let (message, target) = save_confirmed_samples(
                        tx,
                        &meeting,
                        &model,
                        existing.clone(),
                        before,
                        vec![candidate.clone()],
                        &ConfirmationPublication {
                            preserve_existing_samples: true,
                            publication_revision: Some(TranscriptRevision::capture(&meeting)?),
                            ..Default::default()
                        },
                    )?;
                    assert_eq!(message, "0 voice samples confirmed");
                    assert!(target.is_some(), "the recording need not wait");
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(fx.lib.load_voiceprints(&person.id).unwrap(), existing);
    }

    fn mark_live_lines(meeting: &mut Meeting, range: std::ops::Range<usize>, person: &PersonId) {
        use broscribe_core::live_identity::{LiveAction, LiveAttribution, LiveOutcome, LiveRange};
        use broscribe_core::ops;
        for segment in &meeting.segments[range] {
            let fp = ops::segment_fingerprint(segment);
            let decision = u64::from(segment.id) + 1;
            meeting.live_attributions.push(LiveAttribution {
                turn_id: format!("synthetic-{decision}"),
                decision,
                action: LiveAction::Name,
                person_id: Some(person.clone()),
                range: LiveRange {
                    track: fp.track.clone(),
                    from_sample: (fp.start * 16_000.0) as u64,
                    to_sample: (fp.end * 16_000.0) as u64,
                    from: None,
                    to: None,
                },
                from_s: Some(fp.start),
                to_s: Some(fp.end),
                supported: vec![[fp.start, fp.end]],
                outcome: LiveOutcome::Applied,
                at: schema::now(),
                user_override: false,
                forget_fence: None,
            });
            meeting.utterance_people.push(schema::UtterancePerson {
                track: fp.track,
                start: fp.start,
                end: fp.end,
                text_sha256: fp.text_sha256,
                person_id: person.clone(),
                at: schema::now(),
                live_decision: Some(decision),
            });
        }
    }

    #[test]
    fn undo_merge_after_live_suggestion_becomes_a_promotion() {
        check_reevaluated_live_merge(LiveMerge::Promote);
        check_reevaluated_live_merge(LiveMerge::CombineSuggestions);
    }

    #[test]
    fn undo_merge_after_manual_correction_conflicts_with_live_decisions() {
        check_reevaluated_live_merge(LiveMerge::Conflict);
    }

    #[test]
    fn undo_merge_after_a_manual_line_gains_a_live_suggestion() {
        check_reevaluated_live_merge(LiveMerge::Suggest);
    }

    enum LiveMerge {
        Promote,
        CombineSuggestions,
        Conflict,
        Suggest,
    }

    fn check_reevaluated_live_merge(case: LiveMerge) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::{live_identity::LiveOutcome, ops};
        let fx = Fixture::new();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("live-reevaluate.wav", &[(Some(0), 9.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let second = SpeakerId::new(2).unwrap();
        let mut a = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        a.needs_review = true;
        let b = schema::Person::new(fx.lib.new_person_id(), "Synthetic Jade");
        let (first_line, keep, target) = match case {
            LiveMerge::Promote | LiveMerge::Conflict => {
                (&[0, 1][..], ops::MergeKeep::Second, second)
            }
            LiveMerge::CombineSuggestions | LiveMerge::Suggest => {
                (&[0][..], ops::MergeKeep::First, first)
            }
        };
        let before = ops::with_index(&fx.lib, |tx, idx| {
            for person in [&a, &b] {
                tx.save_person(person)?;
                idx.upsert_person(tx, person)?;
            }
            let mut meeting = tx.load_meeting(&id)?;
            if target == second {
                set_test_turns(&mut meeting, &[1, 1, 2]);
                mark_live_lines(&mut meeting, 0..3, &a.id);
                if matches!(case, LiveMerge::Conflict) {
                    meeting.live_attributions.pop();
                    meeting.utterance_people[2].person_id = b.id.clone();
                    meeting.utterance_people[2].live_decision = None;
                }
            } else {
                set_test_turns(&mut meeting, &[1, 2, 2]);
                mark_live_lines(&mut meeting, 0..2, &a.id);
                if matches!(case, LiveMerge::Suggest) {
                    meeting.live_attributions.remove(0);
                    meeting.utterance_people[0].live_decision = None;
                }
            }
            crate::live_identity::recheck_meeting(tx.library(), &mut meeting)?;
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            assert_eq!(
                meeting.speaker(first).unwrap().live_promotion.is_some(),
                target == second
            );
            assert_eq!(
                meeting.speaker(target).unwrap().live_suggestion_lines,
                matches!(case, LiveMerge::Promote | LiveMerge::CombineSuggestions).then_some(1)
            );
            ops::sync_live_promotions(tx, None, &meeting, model)?;
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            Ok(meeting)
        })
        .unwrap();
        let cache = fx._tmp.path().join("cache");
        let _ = super::tests::run(&fx, &cache);
        let needs_review = || fx.lib.load_person(&a.id).unwrap().needs_review;
        let before_review = needs_review();
        assert_eq!(before_review, target == first);
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, first_line, keep)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let edited = fx.lib.load_meeting(&id).unwrap();
        let still_suggested = matches!(case, LiveMerge::Suggest);
        assert_eq!(needs_review(), still_suggested);
        let _ = super::tests::run(&fx, &cache);
        crate::reresolve::re_resolve(&fx.lib, model, None).unwrap();
        let checked = fx.lib.load_meeting(&id).unwrap();
        let destination = checked.speaker(target).unwrap();
        if matches!(case, LiveMerge::Conflict) {
            assert_eq!(checked.live_attributions.len(), 2);
            assert!(
                checked
                    .live_attributions
                    .iter()
                    .all(|r| r.user_override && r.outcome == LiveOutcome::Conflicting)
            );
        } else if matches!(case, LiveMerge::Suggest) {
            assert_eq!(destination.live_suggestion_lines, Some(1));
            assert_eq!(destination.suggestion.as_ref().unwrap().person_id, a.id);
            assert!(destination.live_promotion.is_none());
        } else {
            assert_eq!(
                destination.live_promotion.as_ref().unwrap().decision_ids,
                if target == second {
                    &[1, 2, 3][..]
                } else {
                    &[1, 2][..]
                }
            );
        }
        edit.replay(&fx.lib, false).unwrap();
        let undone = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(needs_review(), before_review);
        assert_eq!(undone.live_attributions, before.live_attributions);
        assert_eq!(undone.utterance_people, before.utterance_people);
        assert_eq!(
            undone.speaker(first).unwrap().live_promotion,
            before.speaker(first).unwrap().live_promotion
        );
        edit.replay(&fx.lib, true).unwrap();
        assert_eq!(needs_review(), still_suggested);
        let redone = fx.lib.load_meeting(&id).unwrap();
        for meeting in [edited, redone] {
            assert_eq!(meeting.live_attributions, checked.live_attributions);
            let actual = meeting.speaker(target).unwrap();
            assert_eq!(actual.live_promotion, destination.live_promotion);
            assert_eq!(
                actual.live_suggestion_lines,
                destination.live_suggestion_lines
            );
        }
    }

    fn recheck_matching_voice(fx: &Fixture) {
        let thresholds = broscribe_core::config::Thresholds {
            auto_name: Some(0.95),
            ..Default::default()
        };
        crate::reresolve::re_resolve(
            &fx.lib,
            &fx.config.profile.speaker_embedding,
            Some(&thresholds),
        )
        .unwrap();
    }

    #[test]
    fn undo_merge_after_refreshing_a_voice_suggestion() {
        check_refreshed_voice_suggestion(false);
    }

    #[test]
    fn undo_split_after_refreshing_a_voice_suggestion() {
        check_refreshed_voice_suggestion(true);
    }

    fn check_refreshed_voice_suggestion(split: bool) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;

        let (fx, _, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("suggested-voice.wav", &[(Some(0), 9.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            let mut meeting = tx.load_meeting(&id)?;
            let mut centroid = meeting.speaker(first).unwrap().centroid.clone().unwrap();
            set_test_turns(&mut meeting, &[1, 2, 1]);
            centroid.ranges = vec![[0.0, 3.0], [6.0, 9.0]];
            meeting.speaker_mut(first).unwrap().centroid = Some(centroid);
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let recheck = || {
            crate::reresolve::re_resolve(&fx.lib, model, None).unwrap();
            let meeting = fx.lib.load_meeting(&id).unwrap();
            let speaker = meeting.speaker(first).unwrap();
            assert_eq!(speaker.assignment, Assignment::Suggested);
            assert_eq!(speaker.auto_source, Some(schema::AutoNameSource::Voice));
            assert_eq!(speaker.suggestion.as_ref().unwrap().person_id, person);
            meeting
        };
        let before = recheck();
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                if split {
                    let mut spec = ops::plan_line_split(
                        &before,
                        &[0],
                        1,
                        ops::SplitSpeakerTarget::NewSpeaker,
                    )?;
                    spec.split_segment.as_mut().unwrap().split_at_s = Some(1.5);
                    ops::split_transcript_line(tx, idx, &id, &spec, model)?;
                } else {
                    let spec = ops::plan_line_merge(&before, &[0], ops::MergeKeep::Second)?;
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)?;
                }
                Ok(())
            })
        })
        .unwrap()
        .1
        .unwrap();
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let refreshed = recheck();
        assert_ne!(
            refreshed.speaker(first).unwrap().centroid,
            before.speaker(first).unwrap().centroid
        );
        edit.replay(&fx.lib, false).unwrap();
        assert_eq!(
            fx.lib.load_meeting(&id).unwrap().speaker(first),
            before.speaker(first)
        );
        edit.replay(&fx.lib, true).unwrap();
        let redone = fx.lib.load_meeting(&id).unwrap();
        let speaker = redone.speaker(first).unwrap();
        assert_eq!(speaker.assignment, Assignment::None);
        assert_eq!(speaker.auto_source, None);
        assert_eq!(speaker.score, None);
    }

    #[test]
    fn redo_merge_before_the_split_speaker_suggestion_returns() {
        check_split_speaker_redo(Assignment::Suggested, broscribe_core::ops::MergeKeep::First);
    }

    #[test]
    fn redo_merge_before_the_split_speaker_auto_match_returns() {
        check_split_speaker_redo(Assignment::Auto, broscribe_core::ops::MergeKeep::First);
    }

    #[test]
    fn redo_merge_before_the_split_speaker_refresh_keeps_its_voice() {
        for assignment in [Assignment::Suggested, Assignment::Auto] {
            check_split_speaker_redo(assignment, broscribe_core::ops::MergeKeep::Second);
        }
    }

    fn check_split_speaker_redo(assignment: Assignment, keep: broscribe_core::ops::MergeKeep) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let (fx, _, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("split-again.wav", &[(Some(1), 3.0), (Some(0), 3.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let load = || fx.lib.load_meeting(&id).unwrap();
        let (out, split) = ops::with_index(&fx.lib, |tx, idx| {
            let mut m = tx.load_meeting(&id)?;
            set_test_turns(&mut m, &[1, 1]);
            tx.save_meeting(&m)?;
            idx.upsert_meeting(tx, &m)?;
            let spec = ops::plan_line_split(&m, &[0, 1], 3, ops::SplitSpeakerTarget::NewSpeaker)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::split_transcript_line(tx, idx, &id, &spec, model)
            })
        })
        .unwrap();
        let mut split = split.unwrap();
        let new = out.new_speaker;
        let weak = || {
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .into_iter()
                .filter(|vp| {
                    vp.source.kind == VoiceprintKind::Auto
                        && vp.source.meeting_id.as_ref() == Some(&id)
                        && vp.source.speaker_id == Some(new)
                })
                .collect::<Vec<_>>()
        };
        let identify = || {
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            if assignment == Assignment::Auto {
                recheck_matching_voice(&fx);
            } else {
                crate::reresolve::re_resolve(&fx.lib, model, None).unwrap();
            }
            assert_eq!(load().speaker(new).unwrap().assignment, assignment);
        };
        identify();
        let original = weak();
        assert_eq!(original.len(), usize::from(assignment == Assignment::Auto));
        let mut merge = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], keep)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let merged = load();
        let first = SpeakerId::new(1).unwrap();
        let (kept, removed) = match keep {
            ops::MergeKeep::First => (first, new),
            ops::MergeKeep::Second => (new, first),
        };
        let centroid = merged.speaker(kept).unwrap().centroid.as_ref().unwrap();
        assert!(merged.speaker(removed).is_none());
        let merged_samples = weak();
        assert_eq!(
            merged_samples.len(),
            if kept == new { original.len() } else { 0 }
        );
        for refresh in [false, true] {
            merge.replay(&fx.lib, false).unwrap();
            assert_eq!(weak(), original);
            split.replay(&fx.lib, false).unwrap();
            assert!(weak().is_empty());
            split.replay(&fx.lib, true).unwrap();
            assert_eq!(load().speaker(new).unwrap().assignment, Assignment::None);
            if refresh {
                identify();
            }
            merge.replay(&fx.lib, true).unwrap();
            if !refresh {
                assert_eq!(weak(), merged_samples);
            }
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            let redone = load();
            assert_eq!(redone.segments, merged.segments);
            assert!(redone.speaker(removed).is_none());
            assert_eq!(
                redone.speaker(kept).unwrap().centroid.as_ref(),
                Some(centroid)
            );
            if kept != new {
                assert!(weak().is_empty());
            }
        }
        // A rejection is independent of the refresh and must keep the speaker.
        merge.replay(&fx.lib, false).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::reject_suggestion(tx, idx, &id, new, Some(person.as_str()), model, None)
        })
        .unwrap();
        let rejected = load();
        assert_eq!(
            merge.replay(&fx.lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(load(), rejected);
        assert!(weak().is_empty());
    }

    #[test]
    fn undo_merge_after_the_kept_voice_loses_its_only_reference() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;

        let fx = Fixture::new();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("one-voice.wav", &[(Some(0), 6.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let second = SpeakerId::new(2).unwrap();
        let person = ops::with_index(&fx.lib, |tx, idx| {
            let mut meeting = tx.load_meeting(&id)?;
            let mut centroid = meeting.speaker(first).unwrap().centroid.clone().unwrap();
            set_test_turns(&mut meeting, &[1, 2]);
            centroid.ranges = vec![[0.0, 3.0]];
            meeting.speaker_mut(first).unwrap().centroid = Some(centroid.clone());
            centroid.ranges = vec![[3.0, 6.0]];
            meeting.speaker_mut(second).unwrap().centroid = Some(centroid);
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            ops::name_speaker(tx, idx, &id, second, "Synthetic Ana", Vec::new(), model)
        })
        .unwrap()
        .person_id;
        recheck_matching_voice(&fx);
        let load = || fx.lib.load_meeting(&id).unwrap();
        let samples = || fx.lib.load_voiceprints(&person).unwrap().embeddings;
        let original = load();
        assert_eq!(
            ops::auto_person(original.speaker(first).unwrap()),
            Some(&person)
        );
        let evidence = samples();
        assert_eq!(evidence.len(), 2);
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&original, &[0], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        for _ in 0..2 {
            recheck_matching_voice(&fx);
            assert_eq!(load().speaker(first).unwrap().assignment, Assignment::None);
            assert!(samples().is_empty());
            edit.replay(&fx.lib, false).unwrap();
            assert_eq!(load().speakers, original.speakers);
            assert_eq!(samples(), evidence);
            recheck_matching_voice(&fx);
            edit.replay(&fx.lib, true).unwrap();
        }
        // A user rejecting that same match also clears the name, but the
        // older merge must now leave the decision and the profile alone.
        ops::with_index(&fx.lib, |tx, idx| {
            ops::reject_suggestion(tx, idx, &id, first, Some(person.as_str()), model, None)
        })
        .unwrap();
        let rejected = load();
        assert!(
            rejected
                .speaker(first)
                .unwrap()
                .rejected_person_ids
                .contains(&person)
        );
        let remaining = samples();
        assert_eq!(
            edit.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(load(), rejected);
        assert_eq!(samples(), remaining);
    }

    #[test]
    fn undo_merge_after_moving_the_voice_that_caused_a_conflict() {
        check_moved_conflicting_voice(false);
    }

    #[test]
    fn split_drops_the_voice_conflict_even_without_a_new_match() {
        check_moved_conflicting_voice(true);
    }

    fn check_moved_conflicting_voice(split: bool) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let (fx, reference, ana) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let mut models = crate::testutil::models();
        let first = SpeakerId::new(1).unwrap();
        let second = SpeakerId::new(2).unwrap();
        let wav = fx.wav("mixed-speaker.wav", &[(Some(1), 9.0), (Some(0), 6.0)]);
        let id = import_file(&fx.env(), &mut models, &wav, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let load = || fx.lib.load_meeting(&id).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            if !split {
                // Only this variant has a reference for the remaining speech.
                let samples = confirmation_samples(
                    tx.library(),
                    &fx.chain,
                    models.embedder.as_ref(),
                    &reference,
                    second,
                )?;
                ops::name_speaker(tx, idx, &reference, second, "Synthetic Bo", samples, model)?;
            }
            let mut m = tx.load_meeting(&id)?;
            // The mixed speaker was identified using only Ana's turn.
            let mut centroid = m.speaker(second).unwrap().centroid.clone().unwrap();
            centroid.ranges = vec![[9.0, 12.0]];
            set_test_turns(&mut m, &[1, 2, 1, 1, 3]);
            m.speaker_mut(first).unwrap().centroid = Some(centroid);
            tx.save_meeting(&m)?;
            idx.upsert_meeting(tx, &m)?;
            // A separate unlabeled turn supplies clean speech after the edit.
            let fp = ops::segment_fingerprint(&m.segments[if split { 0 } else { 2 }]);
            ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Bo"), model)
        })
        .unwrap();
        let drain = || {
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            recheck_matching_voice(&fx);
        };
        drain();
        let before = load();
        let original = before.speaker(first).unwrap();
        assert_eq!(
            original.identity_conflict.as_ref().unwrap().candidate,
            Some(ana)
        );
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                if split {
                    let spec = ops::plan_line_split(
                        &before,
                        &[2, 3],
                        3,
                        ops::SplitSpeakerTarget::NewSpeaker,
                    )?;
                    ops::split_transcript_line(tx, idx, &id, &spec, model)?;
                } else {
                    let spec = ops::plan_line_merge(&before, &[3], ops::MergeKeep::Second)?;
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)?;
                }
                Ok(())
            })
        })
        .unwrap()
        .1
        .unwrap();
        let pending = load();
        assert!(pending.speaker(first).unwrap().centroid.is_none());
        assert!(pending.speaker(first).unwrap().identity_conflict.is_none());
        drain();
        let refreshed = load();
        let speaker = refreshed.speaker(first).unwrap();
        assert!(speaker.centroid.is_some());
        assert!(speaker.identity_conflict.is_none());
        assert_eq!(
            ops::auto_person(speaker),
            (!split).then_some(&before.utterance_people[0].person_id)
        );
        edit.replay(&fx.lib, false).unwrap();
        assert_eq!(load().speaker(first).unwrap(), original);
        edit.replay(&fx.lib, true).unwrap();
        assert!(load().speaker(first).unwrap().identity_conflict.is_none());
        assert_eq!(load().utterance_people, before.utterance_people);
    }

    #[test]
    fn undo_merge_after_a_competing_voice_matches_a_retained_line() {
        check_voice_after_moving_a_turn(TurnMatch::Corrected);
    }

    #[test]
    fn undo_split_after_a_merge_refresh_finds_a_conflicting_voice() {
        check_voice_after_moving_a_turn(TurnMatch::SplitWhileRefreshing);
    }

    #[test]
    fn undo_merge_after_auto_naming_does_not_restore_weak_evidence_on_redo() {
        check_voice_after_moving_a_turn(TurnMatch::FirstMatch);
    }

    #[test]
    fn undo_merge_after_rematching_the_same_voice_with_a_shorter_span() {
        check_voice_after_moving_a_turn(TurnMatch::Rematch { moved: 1 });
    }

    #[test]
    fn undo_merge_after_rematching_the_same_voice_with_a_gap() {
        check_voice_after_moving_a_turn(TurnMatch::Rematch { moved: 3 });
    }

    enum TurnMatch {
        FirstMatch,
        Corrected,
        SplitWhileRefreshing,
        Rematch { moved: u32 },
    }

    fn check_voice_after_moving_a_turn(case: TurnMatch) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let split = matches!(case, TurnMatch::SplitWhileRefreshing);
        let corrected = split || matches!(case, TurnMatch::Corrected);
        let moved = match case {
            TurnMatch::Rematch { moved } => moved,
            _ => 1,
        };
        let (fx, _, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let turns: &[_] = if split {
            // S2's old centroid comes from the turn that the merge moves.
            &[(Some(0), 3.0), (Some(1), 3.0), (Some(0), 12.0)]
        } else {
            &[(Some(0), 18.0)]
        };
        let wav = fx.wav("remaining-turn.wav", turns);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let second = SpeakerId::new(2).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            let mut meeting = tx.load_meeting(&id)?;
            let centroid = match case {
                TurnMatch::SplitWhileRefreshing => {
                    meeting.speaker(second).unwrap().centroid.clone()
                }
                TurnMatch::Rematch { .. } => {
                    let mut old = meeting.speaker(first).unwrap().centroid.clone().unwrap();
                    old.ranges = vec![[3.0, 6.0], [9.0, 12.0], [15.0, 18.0]];
                    Some(old)
                }
                _ => None,
            };
            // Even with a corrected line, S2 has a separate clean turn to match.
            set_test_turns(&mut meeting, &[1, 2, 3, 2, 3, 2]);
            meeting.speaker_mut(second).unwrap().centroid = centroid;
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            if !split {
                ops::name_speaker(tx, idx, &id, first, person.as_str(), Vec::new(), model)?;
            }
            if corrected {
                let fp = ops::segment_fingerprint(&meeting.segments[3]);
                ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Bo"), model)?;
            }
            Ok(())
        })
        .unwrap();
        if corrected {
            // Keep the label but remove its competing voice reference in People.
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            let other = &fx.lib.load_meeting(&id).unwrap().utterance_people[0].person_id;
            let sample = &fx.lib.load_voiceprints(other).unwrap().embeddings[0].id;
            fx.lib
                .write(|tx| ops::remove_voice_sample(tx, other, sample))
                .unwrap();
        }
        let weak = || {
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .into_iter()
                .filter(|vp| {
                    vp.source.kind == VoiceprintKind::Auto
                        && vp.source.meeting_id.as_ref() == Some(&id)
                        && vp.source.speaker_id == Some(second)
                })
                .collect::<Vec<_>>()
        };
        if matches!(case, TurnMatch::Rematch { .. }) {
            recheck_matching_voice(&fx);
        }
        let original = weak();
        assert_eq!(
            original.len(),
            usize::from(matches!(case, TurnMatch::Rematch { .. }))
        );
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let meeting = tx.load_meeting(&id)?;
            if split {
                assert!(meeting.speaker(second).unwrap().centroid.is_some());
            }
            let spec = ops::plan_line_merge(&meeting, &[moved - 1], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        assert!(weak().is_empty());
        let pending = fx.lib.load_meeting(&id).unwrap();
        if split {
            // Separate another turn before the merge's centroid job runs.
            let speaker = pending.speaker(second).unwrap();
            assert!(speaker.centroid.is_none());
            assert!(speaker.identity_conflict.is_none());
            let mut spec =
                ops::plan_line_split(&pending, &[5], 2, ops::SplitSpeakerTarget::NewSpeaker)
                    .unwrap();
            spec.split_segment.as_mut().unwrap().split_at_s = Some(17.0);
            edit = ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::split_transcript_line(tx, idx, &id, &spec, model)
                })
            })
            .unwrap()
            .1
            .unwrap();
        }
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        recheck_matching_voice(&fx);
        let checked = fx.lib.load_meeting(&id).unwrap();
        let speaker = checked.speaker(second).unwrap();
        if corrected {
            assert_eq!(
                speaker.identity_conflict.as_ref().unwrap().candidate,
                Some(person.clone())
            );
        } else {
            assert_eq!(ops::auto_person(speaker), Some(&person));
            assert_eq!(weak().len(), 1);
            if let Some(old) = original.first() {
                let current = &weak()[0];
                assert_ne!(old.source.ranges, current.source.ranges);
                assert_eq!(old.id == current.id, moved == 3);
            }
        }
        edit.replay(&fx.lib, false).unwrap();
        assert_eq!(weak(), original);
        if split {
            let undone = fx.lib.load_meeting(&id).unwrap();
            assert_eq!(undone.segments, pending.segments);
            assert_eq!(undone.utterance_people, pending.utterance_people);
        }
        edit.replay(&fx.lib, true).unwrap();
        let redone = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(redone.segments, checked.segments);
        assert_eq!(ops::auto_person(redone.speaker(second).unwrap()), None);
        assert!(weak().is_empty());
        if corrected {
            // A new manual correction can yield the same competing voice.
            // Its changed line evidence must still block the original Undo.
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
            ops::with_index(&fx.lib, |tx, idx| {
                let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[3]);
                ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Kit"), model)
            })
            .unwrap();
            recheck_matching_voice(&fx);
            let changed = fx.lib.load_meeting(&id).unwrap();
            assert!(changed.speaker(second).unwrap().identity_conflict.is_some());
            assert_eq!(
                edit.replay(&fx.lib, false).unwrap_err().code(),
                "identity_edit_changed"
            );
            assert_eq!(fx.lib.load_meeting(&id).unwrap(), changed);
        }
    }

    #[test]
    fn undo_merge_after_two_manual_labels_become_one_and_a_voice_matches() {
        use broscribe_core::ops;
        let (fx, reference, person) = three_turns_with_confirmed_first();
        let model = &fx.config.profile.speaker_embedding;
        let first = SpeakerId::new(1).unwrap();
        let wav = fx.wav("two-labels.wav", &[(Some(0), 6.0)]);
        let id = crate::import::import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &Default::default(),
        )
        .unwrap()
        .meeting_id;
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let mut meeting = tx.load_meeting(&id)?;
            set_test_turns(&mut meeting, &[1, 1]);
            meeting.speaker_mut(first).unwrap().centroid = tx
                .load_meeting(&reference)?
                .speaker(first)
                .unwrap()
                .centroid
                .clone();
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            for (seg, name) in meeting
                .segments
                .iter()
                .zip(["Synthetic Bo", "Synthetic Kit"])
            {
                let fp = ops::segment_fingerprint(seg);
                ops::set_utterance_people(tx, idx, &id, &[fp], Some(name), model)?;
            }
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        for redo in [false, true] {
            recheck_matching_voice(&fx);
            let meeting = fx.lib.load_meeting(&id).unwrap();
            let conflict = meeting
                .speaker(first)
                .unwrap()
                .identity_conflict
                .as_ref()
                .unwrap();
            assert_eq!(conflict.candidate.as_ref(), Some(&person));
            edit.replay(&fx.lib, redo).unwrap();
            let lines = fx.lib.load_meeting(&id).unwrap().utterance_people;
            assert_eq!(lines[0].person_id == lines[1].person_id, redo);
        }
    }

    #[test]
    fn undo_merge_after_a_voice_match_on_an_unchanged_speaker() {
        check_correction_only_merge(VoiceMatch::BeforeMerge);
    }

    #[test]
    fn undo_merge_after_the_first_voice_match_removes_the_conflicting_name() {
        check_correction_only_merge(VoiceMatch::AfterMerge);
    }

    #[test]
    fn undo_merge_after_forgetting_a_conflict_candidate_is_refused() {
        check_correction_only_merge(VoiceMatch::Forgotten);
    }

    enum VoiceMatch {
        BeforeMerge,
        AfterMerge,
        Forgotten,
    }

    fn check_correction_only_merge(case: VoiceMatch) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let (fx, reference, person) = three_turns_with_confirmed_first();
        let first = SpeakerId::new(1).unwrap();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("correction-only.wav", &[(Some(0), 3.0), (Some(1), 3.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        ops::with_index(&fx.lib, |tx, idx| {
            let mut meeting = tx.load_meeting(&id)?;
            set_test_turns(&mut meeting, &[1, 1]);
            meeting.speaker_mut(first).unwrap().centroid = tx
                .load_meeting(&reference)?
                .speaker(first)
                .unwrap()
                .centroid
                .clone();
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let speaker = || {
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(first)
                .unwrap()
                .clone()
        };
        let weak = || {
            fx.lib
                .load_voiceprints(&person)
                .unwrap()
                .embeddings
                .iter()
                .any(|vp| {
                    vp.source.kind == VoiceprintKind::Auto
                        && vp.source.meeting_id.as_ref() == Some(&id)
                })
        };
        if !matches!(case, VoiceMatch::AfterMerge) {
            recheck_matching_voice(&fx);
            assert_eq!(ops::auto_person(&speaker()), Some(&person));
        }
        let other = ops::with_index(&fx.lib, |tx, idx| {
            let fp = ops::segment_fingerprint(&tx.load_meeting(&id)?.segments[1]);
            ops::set_utterance_people(tx, idx, &id, &[fp], Some("Synthetic Bo"), model)
        })
        .unwrap()
        .utterance_people[0]
            .person_id
            .clone();
        if !matches!(case, VoiceMatch::AfterMerge) {
            let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        }
        let conflict = speaker().identity_conflict;
        assert_eq!(conflict.is_none(), matches!(case, VoiceMatch::AfterMerge));
        let original = fx.lib.load_voiceprints(&other).unwrap().embeddings;
        assert_eq!(original.is_empty(), matches!(case, VoiceMatch::AfterMerge));
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[0], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        assert!(speaker().identity_conflict.is_none());
        if matches!(case, VoiceMatch::Forgotten) {
            ops::with_index(&fx.lib, |tx, idx| {
                ops::forget_person(tx, idx, person.as_str())
            })
            .unwrap();
            let forgotten = fx.lib.load_meeting(&id).unwrap();
            assert_eq!(
                edit.replay(&fx.lib, false).unwrap_err().code(),
                "identity_edit_changed"
            );
            assert_eq!(fx.lib.load_meeting(&id).unwrap(), forgotten);
            return;
        }
        recheck_matching_voice(&fx);
        assert_eq!(ops::auto_person(&speaker()), Some(&person));
        assert!(weak());
        edit.replay(&fx.lib, false).unwrap();
        assert_eq!(ops::auto_person(&speaker()), None);
        assert_eq!(
            speaker().identity_conflict.unwrap().candidate,
            Some(person.clone())
        );
        if conflict.is_some() {
            assert_eq!(speaker().identity_conflict, conflict);
        }
        assert_eq!(
            fx.lib.load_voiceprints(&other).unwrap().embeddings,
            original
        );
        assert!(!weak());
        edit.replay(&fx.lib, true).unwrap();
        assert!(speaker().identity_conflict.is_none());
        assert!(!weak());
        if matches!(case, VoiceMatch::AfterMerge) {
            return;
        }

        // Confirming that very same match is a separate user decision.
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, first, person.as_str(), Vec::new(), model)
        })
        .unwrap();
        let confirmed = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(
            edit.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), confirmed);
    }

    #[test]
    fn undo_merge_after_a_shared_conflict_unlocks_another_live_name() {
        check_shared_promotion(SharedPromotion::Manual);
    }

    #[test]
    fn undo_merge_after_another_meeting_accepted_the_profile() {
        check_shared_promotion(SharedPromotion::AcceptedElsewhere);
    }

    #[test]
    fn redo_manual_confirmation_after_the_original_job_expired() {
        check_shared_promotion(SharedPromotion::Pending);
    }

    enum SharedPromotion {
        Manual,
        Pending,
        AcceptedElsewhere,
    }

    fn check_shared_promotion(case: SharedPromotion) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let accepted_elsewhere = matches!(case, SharedPromotion::AcceptedElsewhere);
        let fx = Fixture::new();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("shared-conflict.wav", &[(Some(0), 15.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let a = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        let mut b = schema::Person::new(fx.lib.new_person_id(), "Synthetic Jade");
        b.needs_review = true;
        let c = schema::Person::new(fx.lib.new_person_id(), "Synthetic Kit");
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            for person in [&a, &b, &c] {
                tx.save_person(person)?;
                idx.upsert_person(tx, person)?;
            }
            let mut meeting = tx.load_meeting(&id)?;
            let mut centroid = meeting.speaker(first).unwrap().centroid.clone().unwrap();
            set_test_turns(&mut meeting, &[1, 2, 3, 1, 1]);
            centroid.ranges = vec![[0.0, 3.0], [9.0, 15.0]];
            meeting.speaker_mut(first).unwrap().centroid = Some(centroid);
            // The first decision names both S1 and S2. A manual correction on
            // S3 will override it, leaving only the last two names on S1.
            mark_live_lines(&mut meeting, 0..1, &a.id);
            meeting.live_attributions[0].to_s = Some(6.0);
            meeting.live_attributions[0].range.to_sample = 6 * 16_000;
            mark_live_lines(&mut meeting, 2..3, &c.id);
            meeting.live_attributions.pop();
            meeting.utterance_people.last_mut().unwrap().live_decision = None;
            mark_live_lines(&mut meeting, 3..5, &b.id);
            crate::live_identity::recheck_meeting(tx.library(), &mut meeting)?;
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            assert!(meeting.speaker(first).unwrap().identity_conflict.is_some());
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            let spec = ops::plan_line_merge(&meeting, &[1], ops::MergeKeep::Second)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let learned = || {
            fx.lib
                .load_voiceprints(&b.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|vp| {
                    vp.source.kind == VoiceprintKind::LiveConfirmation
                        && vp.source.speaker_id == Some(first)
                })
        };
        let check_promoted = || {
            let meeting = fx.lib.load_meeting(&id).unwrap();
            let promo = meeting
                .speaker(first)
                .unwrap()
                .live_promotion
                .as_ref()
                .unwrap();
            assert_eq!(promo.person_id, b.id);
            assert_eq!(promo.decision_ids, [4, 5]);
            assert!(!fx.lib.load_person(&b.id).unwrap().needs_review);
            let cache = fx._tmp.path().join("cache");
            let _ = super::tests::run(&fx, &cache);
            crate::reresolve::re_resolve(&fx.lib, model, None).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(learned());
        };
        check_promoted();
        if accepted_elsewhere {
            let wav = fx.wav("other-confirmation.wav", &[(Some(1), 3.0)]);
            let other = import_file(
                &fx.env(),
                &mut crate::testutil::models(),
                &wav,
                &ImportOptions::default(),
            )
            .unwrap()
            .meeting_id;
            ops::with_index(&fx.lib, |tx, idx| {
                ops::name_speaker(tx, idx, &other, first, b.id.as_str(), Vec::new(), model)
            })
            .unwrap();
        }
        edit.replay(&fx.lib, false).unwrap();
        let undone = fx.lib.load_meeting(&id).unwrap();
        assert!(undone.speaker(first).unwrap().identity_conflict.is_some());
        assert_eq!(
            fx.lib.load_person(&b.id).unwrap().needs_review,
            !accepted_elsewhere
        );
        assert!(!learned());
        edit.replay(&fx.lib, true).unwrap();
        check_promoted();
        if accepted_elsewhere {
            return;
        }

        // The user explicitly confirms the same person the merge promoted.
        let promoted = fx.lib.load_meeting(&id).unwrap();
        let samples = || fx.lib.load_voiceprints(&b.id).unwrap().embeddings;
        let live_samples = samples();
        let mut confirmation = ops::with_index(&fx.lib, |tx, idx| {
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                let named =
                    ops::name_speaker(tx, idx, &id, first, b.id.as_str(), Vec::new(), model)?;
                let input = ConfirmInput {
                    meeting_id: id.clone(),
                    speaker_id: named.speaker_id,
                    person_id: named.person_id,
                    model: model.clone(),
                };
                Queue::open(tx.root())?.enqueue_confirmation(
                    tx,
                    &input.key(),
                    input.to_json(),
                    &TranscriptRevision::capture(&tx.load_meeting(&id)?)?,
                )
            })
        })
        .unwrap()
        .1
        .unwrap();
        let cache = fx._tmp.path().join("cache");
        if matches!(case, SharedPromotion::Pending) {
            confirmation.replay(&fx.lib, false).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert_eq!(samples(), live_samples);
            assert_eq!(live_samples.len(), 2);
            // Redo resumes the original request, without renewing a removal
            // made while the manual confirmation was undone.
            fx.lib
                .write(|tx| ops::remove_voice_sample(tx, &b.id, &live_samples[0].id))
                .unwrap();
            confirmation.replay(&fx.lib, true).unwrap();
            let _ = super::tests::run(&fx, &cache);
            let restored = samples();
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].source.kind, VoiceprintKind::Confirmation);
            assert_eq!(restored[0].source.ranges, live_samples[1].source.ranges);
            confirmation.replay(&fx.lib, false).unwrap();
            assert_eq!(samples(), live_samples[1..]);
            return;
        }
        let _ = super::tests::run(&fx, &cache);
        let manual_samples = samples();
        assert_eq!(manual_samples.len(), 2);
        assert!(!learned());
        assert!(
            manual_samples
                .iter()
                .any(|p| p.source.kind == VoiceprintKind::Confirmation)
        );
        let confirmed = fx.lib.load_meeting(&id).unwrap();
        assert!(confirmed.speaker(first).unwrap().live_promotion.is_none());
        assert_eq!(
            edit.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), confirmed);
        assert!(!fx.lib.load_person(&b.id).unwrap().needs_review);

        confirmation.replay(&fx.lib, false).unwrap();
        assert_eq!(samples(), live_samples);
        assert_eq!(
            fx.lib.load_meeting(&id).unwrap().speaker(first),
            promoted.speaker(first)
        );
        confirmation.replay(&fx.lib, true).unwrap();
        assert_eq!(samples(), manual_samples);
        confirmation.replay(&fx.lib, false).unwrap();
        assert_eq!(samples(), live_samples);
        edit.replay(&fx.lib, false).unwrap();
        assert!(samples().is_empty());
        assert!(fx.lib.load_person(&b.id).unwrap().needs_review);
        edit.replay(&fx.lib, true).unwrap();
        confirmation.replay(&fx.lib, true).unwrap();
        assert_eq!(samples(), manual_samples);
        assert_eq!(
            fx.lib.load_meeting(&id).unwrap().speaker(first),
            confirmed.speaker(first)
        );
        // Removing a turn in People also retires its recording-time version.
        let removed = &manual_samples[0];
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &b.id, &removed.id))
            .unwrap();
        confirmation.replay(&fx.lib, false).unwrap();
        let remaining = samples();
        assert_eq!(remaining.len(), 1);
        assert!(live_samples.contains(&remaining[0]));
        assert_ne!(remaining[0].source.ranges, removed.source.ranges);
    }

    #[test]
    fn undo_merge_after_overriding_a_live_decision_shared_with_another_speaker() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::{live_identity::LiveOutcome, ops};

        for conflict in [true, false] {
            let (fx, reference, competing) = three_turns_with_confirmed_first();
            let model = &fx.config.profile.speaker_embedding;
            let wav = fx.wav("shared-decision.wav", &[(Some(0), 12.0)]);
            let id = import_file(
                &fx.env(),
                &mut crate::testutil::models(),
                &wav,
                &ImportOptions::default(),
            )
            .unwrap()
            .meeting_id;
            let first = SpeakerId::new(1).unwrap();
            let a = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
            let b = schema::Person::new(fx.lib.new_person_id(), "Synthetic Jade");
            let before = ops::with_index(&fx.lib, |tx, idx| {
                for person in [&a, &b] {
                    tx.save_person(person)?;
                    idx.upsert_person(tx, person)?;
                }
                let mut meeting = tx.load_meeting(&id)?;
                set_test_turns(&mut meeting, &[1, 1, 2, 3]);
                if !conflict {
                    meeting.speaker_mut(first).unwrap().centroid = tx
                        .load_meeting(&reference)?
                        .speaker(first)
                        .unwrap()
                        .centroid
                        .clone();
                }
                // One recording-time decision covers the first two speakers.
                mark_live_lines(&mut meeting, 0..1, &a.id);
                let record = &mut meeting.live_attributions[0];
                record.to_s = Some(9.0);
                record.range.to_sample = 9 * 16_000;
                if conflict {
                    mark_live_lines(&mut meeting, 3..4, &b.id);
                    meeting.live_attributions.pop();
                    meeting.utterance_people.last_mut().unwrap().live_decision = None;
                }
                crate::live_identity::recheck_meeting(tx.library(), &mut meeting)?;
                ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
                ops::sync_live_promotions(tx, None, &meeting, model)?;
                tx.save_meeting(&meeting)?;
                idx.upsert_meeting(tx, &meeting)?;
                Ok(meeting)
            })
            .unwrap();
            let promotion = before
                .speaker(first)
                .unwrap()
                .live_promotion
                .as_ref()
                .unwrap();
            assert_eq!(promotion.decision_ids, [1]);
            assert_eq!(promotion.line_count, 2);
            let cache = fx._tmp.path().join("cache");
            let _ = super::tests::run(&fx, &cache);
            let samples = || {
                fx.lib
                    .load_voiceprints(&a.id)
                    .unwrap()
                    .embeddings
                    .into_iter()
                    .filter(|vp| {
                        vp.source.kind == VoiceprintKind::LiveConfirmation
                            && vp.source.speaker_id == Some(first)
                    })
                    .collect::<Vec<_>>()
            };
            let saved = samples();
            assert!(!saved.is_empty());
            let mut edit = ops::with_index(&fx.lib, |tx, idx| {
                let spec =
                    ops::plan_line_merge(&tx.load_meeting(&id)?, &[2], ops::MergeKeep::Second)?;
                ops::record_review_edit(tx, idx, model, |tx, idx| {
                    ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
                })
            })
            .unwrap()
            .1
            .unwrap();
            let check_withdrawn = || {
                let meeting = fx.lib.load_meeting(&id).unwrap();
                let record = &meeting.live_attributions[0];
                assert!(record.user_override);
                assert_eq!(
                    record.outcome,
                    if conflict {
                        LiveOutcome::Conflicting
                    } else {
                        LiveOutcome::Applied
                    }
                );
                assert!(meeting.speaker(first).unwrap().live_promotion.is_none());
                assert!(samples().is_empty());
            };
            check_withdrawn();
            let _ = super::tests::run(&fx, &cache);
            recheck_matching_voice(&fx);
            if !conflict {
                let checked = fx.lib.load_meeting(&id).unwrap();
                let derived = checked
                    .speaker(first)
                    .unwrap()
                    .identity_conflict
                    .as_ref()
                    .unwrap();
                assert_eq!(derived.candidate, Some(competing));
            }
            check_withdrawn();
            edit.replay(&fx.lib, false).unwrap();
            let undone = fx.lib.load_meeting(&id).unwrap();
            assert_eq!(
                undone.speaker(first).unwrap().live_promotion.as_ref(),
                Some(promotion)
            );
            assert_eq!(undone.utterance_people, before.utterance_people);
            assert_eq!(samples(), saved);
            edit.replay(&fx.lib, true).unwrap();
            check_withdrawn();
            if conflict {
                // Undoing a different name on an unnamed speaker leaves its
                // override in place. Never convert a live name to a manual one.
                let mut name = ops::with_index(&fx.lib, |tx, idx| {
                    ops::record_review_edit(tx, idx, model, |tx, idx| {
                        ops::name_speaker(tx, idx, &id, first, b.id.as_str(), Vec::new(), model)
                    })
                })
                .unwrap()
                .1
                .unwrap();
                name.replay(&fx.lib, false).unwrap();
                let unnamed = fx.lib.load_meeting(&id).unwrap();
                assert!(unnamed.speaker(first).unwrap().live_speaker_override);
                assert_eq!(
                    edit.replay(&fx.lib, false).unwrap_err().code(),
                    "identity_edit_changed"
                );
                assert_eq!(fx.lib.load_meeting(&id).unwrap(), unnamed);
                assert!(samples().is_empty());
            }
        }
    }

    #[test]
    fn undo_merge_after_rechecking_a_surviving_live_promotion() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let fx = Fixture::new();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("live-survivor.wav", &[(Some(0), 12.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&person)?;
            idx.upsert_person(tx, &person)?;
            let mut meeting = tx.load_meeting(&id)?;
            set_test_turns(&mut meeting, &[1, 1, 2, 1]);
            mark_live_lines(&mut meeting, 0..2, &person.id);
            mark_live_lines(&mut meeting, 3..4, &person.id);
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            ops::sync_live_promotions(tx, None, &meeting, model)?;
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let cache = fx._tmp.path().join("cache");
        let _ = super::tests::run(&fx, &cache);
        let last_sample = || {
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|vp| {
                    vp.source.kind == VoiceprintKind::LiveConfirmation && vp.source.start >= 9.0
                })
        };
        assert!(last_sample());
        let promotion = || {
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(first)
                .unwrap()
                .live_promotion
                .clone()
                .unwrap()
        };
        let original = promotion();
        assert_eq!(original.decision_ids, [1, 2, 4]);
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            let spec = ops::plan_line_merge(&tx.load_meeting(&id)?, &[2], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        assert!(!last_sample());
        let edited = promotion();
        fx.lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let checked = promotion();
        assert_eq!(checked.line_count, 2);
        assert_eq!(checked.decision_ids, [1, 2]);
        assert_eq!(checked.at, original.at);
        edit.replay(&fx.lib, false).unwrap();
        assert_eq!(promotion(), original);
        assert!(last_sample());
        edit.replay(&fx.lib, true).unwrap();
        assert_eq!(promotion(), checked);
        assert!(!last_sample());
        assert_eq!(edited, checked);
    }

    #[test]
    fn pending_recording_time_name_survives_asr_realignment() {
        use crate::import::{ImportOptions, import_file};
        use crate::reprocess::{ReprocessOptions, reprocess};
        use broscribe_core::ops;
        let fx = Fixture::new();
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav(
            "live-asr.wav",
            &[
                (Some(0), 3.0),
                (None, 1.0),
                (Some(0), 3.0),
                (None, 1.0),
                (Some(0), 3.0),
            ],
        );
        let mut models = crate::testutil::models();
        let id = import_file(&fx.env(), &mut models, &wav, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        let (promotion, end) = ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&person)?;
            idx.upsert_person(tx, &person)?;
            let mut meeting = tx.load_meeting(&id)?;
            assert!(meeting.segments.len() >= 3, "{}", meeting.segments.len());
            // The first two segments support the live name. Only the third
            // segment ends at a different time in the first transcript.
            meeting.segments[2].end -= 0.25;
            meeting.segments[2].words.clear();
            mark_live_lines(&mut meeting, 0..2, &person.id);
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            let promotion = meeting
                .speaker(first)
                .unwrap()
                .live_promotion
                .clone()
                .unwrap();
            ops::sync_live_promotions(tx, None, &meeting, model)?;
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            Ok((promotion, meeting.segments[2].end))
        })
        .unwrap();
        reprocess(
            &fx.env(),
            &mut models,
            &id,
            ReprocessOptions {
                asr_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        let updated = fx.lib.load_meeting(&id).unwrap();
        assert_ne!(updated.segments[2].end, end);
        assert_eq!(
            updated.speaker(first).unwrap().live_promotion.as_ref(),
            Some(&promotion)
        );
        let _ = super::tests::run(&fx, &fx._tmp.path().join("cache"));
        let prints = fx.lib.load_voiceprints(&person.id).unwrap();
        assert!(
            prints
                .embeddings
                .iter()
                .any(|vp| vp.source.kind == VoiceprintKind::LiveConfirmation)
        );
    }

    #[test]
    fn undo_merge_reissues_a_live_confirmation_that_expired_before_undo() {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let (fx, reference, competing) = three_turns_with_confirmed_first();
        let cache = fx._tmp.path().join("cache");
        let model = &fx.config.profile.speaker_embedding;
        let wav = fx.wav("live-undo.wav", &[(Some(0), 12.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let first = SpeakerId::new(1).unwrap();
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&person)?;
            idx.upsert_person(tx, &person)?;
            let mut meeting = tx.load_meeting(&id)?;
            set_test_turns(&mut meeting, &[1, 1, 2, 1]);
            meeting.speaker_mut(first).unwrap().centroid = tx
                .load_meeting(&reference)?
                .speaker(first)
                .unwrap()
                .centroid
                .clone();
            mark_live_lines(&mut meeting, 1..2, &person.id);
            mark_live_lines(&mut meeting, 3..4, &person.id);
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            assert!(meeting.speaker(first).unwrap().live_promotion.is_some());
            ops::sync_live_promotions(tx, None, &meeting, model)?;
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            let spec = ops::plan_line_merge(&meeting, &[0], ops::MergeKeep::First)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                ops::merge_transcript_lines(tx, idx, &id, &spec, model, &fx.config.live)
            })
        })
        .unwrap()
        .1
        .unwrap();
        let samples = || fx.lib.load_voiceprints(&person.id).unwrap().embeddings;
        let drain = || {
            let _ = super::tests::run(&fx, &cache);
        };
        drain();
        assert!(samples().is_empty());
        // The surviving recording-time line still suggests a different person.
        recheck_matching_voice(&fx);
        let checked = fx.lib.load_meeting(&id).unwrap();
        let speaker = checked.speaker(first).unwrap();
        assert_eq!(speaker.live_suggestion_lines, Some(1));
        assert_eq!(
            speaker.identity_conflict.as_ref().unwrap().candidate,
            Some(competing)
        );
        edit.replay(&fx.lib, false).unwrap();
        assert!(samples().is_empty());
        drain();
        let learned = samples();
        let live = learned
            .iter()
            .find(|vp| vp.source.kind == VoiceprintKind::LiveConfirmation)
            .unwrap();
        edit.replay(&fx.lib, true).unwrap();
        drain();
        assert!(samples().is_empty());
        edit.replay(&fx.lib, false).unwrap();
        drain();
        assert!(samples().iter().any(|vp| vp.id == live.id));
        fx.lib
            .write(|tx| ops::remove_voice_sample(tx, &person.id, &live.id))
            .unwrap();
        edit.replay(&fx.lib, true).unwrap();
        edit.replay(&fx.lib, false).unwrap();
        drain();
        assert!(samples().iter().all(|vp| vp.id != live.id));
        edit.replay(&fx.lib, true).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::forget_voice(tx, idx, person.id.as_str())
        })
        .unwrap();
        assert_eq!(
            edit.replay(&fx.lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        drain();
        assert!(samples().is_empty());
    }

    #[test]
    fn redo_split_retracts_live_samples_outside_the_moved_turn() {
        check_live_retraction(false);
    }

    #[test]
    fn redo_line_clear_retracts_live_samples_without_moving_audio() {
        check_live_retraction(true);
    }

    fn check_live_retraction(clear_line: bool) {
        use crate::import::{ImportOptions, import_file};
        use broscribe_core::ops;
        let fx = Fixture::new();
        let model = &fx.config.profile.speaker_embedding;
        let s1 = SpeakerId::new(1).unwrap();
        let cache = fx._tmp.path().join("cache");
        let wav = fx.wav("live-split.wav", &[(Some(0), 15.0)]);
        let id = import_file(
            &fx.env(),
            &mut crate::testutil::models(),
            &wav,
            &ImportOptions::default(),
        )
        .unwrap()
        .meeting_id;
        let person = schema::Person::new(fx.lib.new_person_id(), "Synthetic Iris");
        let mut edit = ops::with_index(&fx.lib, |tx, idx| {
            tx.save_person(&person)?;
            idx.upsert_person(tx, &person)?;
            let mut meeting = tx.load_meeting(&id)?;
            set_test_turns(&mut meeting, &[1, 2, 3, 1, 1]);
            mark_live_lines(&mut meeting, 3..5, &person.id);
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
            assert!(meeting.speaker(s1).unwrap().live_promotion.is_some());
            tx.save_meeting(&meeting)?;
            idx.upsert_meeting(tx, &meeting)?;
            let merge = ops::plan_line_merge(&meeting, &[0], ops::MergeKeep::First)?;
            ops::merge_transcript_lines(tx, idx, &id, &merge, model, &fx.config.live)?;
            let merged = tx.load_meeting(&id)?;
            ops::record_review_edit(tx, idx, model, |tx, idx| {
                if clear_line {
                    let line = ops::segment_fingerprint(&merged.segments[4]);
                    ops::set_utterance_people(tx, idx, &id, &[line], None, model)?;
                } else {
                    let spec = ops::plan_line_split(
                        &merged,
                        &[3, 4],
                        3,
                        ops::SplitSpeakerTarget::NewSpeaker,
                    )?;
                    ops::split_transcript_line(tx, idx, &id, &spec, model)?;
                }
                Ok(())
            })
        })
        .unwrap()
        .1
        .unwrap();
        let live_samples = || {
            fx.lib
                .load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .into_iter()
                .filter(|p| p.source.kind == VoiceprintKind::LiveConfirmation)
                .collect::<Vec<_>>()
        };
        edit.replay(&fx.lib, false).unwrap();
        let _ = super::tests::run(&fx, &cache);
        assert!(live_samples().iter().any(|p| p.source.end <= 6.0));
        edit.replay(&fx.lib, true).unwrap();
        assert!(
            fx.lib
                .load_meeting(&id)
                .unwrap()
                .speaker(s1)
                .unwrap()
                .live_promotion
                .is_none()
        );
        assert!(live_samples().is_empty());
        let _ = super::tests::run(&fx, &cache);
        assert!(live_samples().is_empty());
        let drained = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(drained.utterance_people.len(), 1);
        assert_eq!(drained.utterance_people[0].start, drained.segments[3].start);

        edit.replay(&fx.lib, false).unwrap();
        ops::with_index(&fx.lib, |tx, idx| {
            ops::name_speaker(tx, idx, &id, s1, person.id.as_str(), Vec::new(), model)
        })
        .unwrap();
        let manual = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(
            edit.replay(&fx.lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), manual);
    }

    #[test]
    fn merge_into_live_promoted_speaker_preserves_live_confirmation_provenance_until_retraction() {
        use crate::import::{ImportOptions, import_file};
        use crate::testutil;
        use broscribe_core::live_identity;
        use broscribe_core::ops;

        for clear_centroid_for_deferred_path in [false, true] {
            let fx = Fixture::new();
            let cache = fx._tmp.path().join("cache");
            let model = fx.config.profile.speaker_embedding.clone();
            let s1 = SpeakerId::new(1).unwrap();
            let mut m = testutil::models();
            let wav = fx.wav(
                if clear_centroid_for_deferred_path {
                    "live-merge-deferred.wav"
                } else {
                    "live-merge-immediate.wav"
                },
                &[(Some(0), 6.0), (None, 0.5), (Some(1), 3.0)],
            );
            let out = import_file(&fx.env(), &mut m, &wav, &ImportOptions::default()).unwrap();
            let profile = schema::Person::new(
                fx.lib.new_person_id(),
                if clear_centroid_for_deferred_path {
                    "Synthetic Iris"
                } else {
                    "Synthetic Nora"
                },
            );
            ops::with_index(&fx.lib, |tx, index| {
                tx.save_person(&profile)?;
                index.upsert_person(tx, &profile)?;
                let mut meeting = tx.library().load_meeting(&out.meeting_id)?;
                // Ensure S1 has two live-named segments followed by S2's segment.
                let base_s1 = meeting
                    .segments
                    .iter()
                    .find(|seg| seg.speaker == Some(s1))
                    .cloned()
                    .unwrap_or_else(|| meeting.segments[0].clone());
                let mid = (base_s1.start + base_s1.end) / 2.0;
                let mut seg0 = base_s1.clone();
                seg0.id = 0;
                seg0.speaker = Some(s1);
                seg0.end = mid;
                seg0.words.clear();
                let mut seg1 = base_s1;
                seg1.id = 1;
                seg1.speaker = Some(s1);
                seg1.start = mid;
                seg1.words.clear();
                let mut seg2 = meeting
                    .segments
                    .iter()
                    .find(|seg| seg.speaker != Some(s1))
                    .cloned()
                    .unwrap_or_else(|| meeting.segments[1].clone());
                seg2.id = 2;
                meeting.segments = vec![seg0, seg1, seg2];
                mark_live_lines(&mut meeting, 0..2, &profile.id);
                if clear_centroid_for_deferred_path {
                    ops::forget_voice(tx, index, profile.id.as_str())?;
                    let fence = live_identity::forget_fence(tx.library(), profile.id.as_str())?;
                    for decision in &mut meeting.live_attributions {
                        decision.forget_fence = Some(fence.clone());
                    }
                }
                ops::reconcile_live_speakers(tx.library(), &mut meeting, &fx.config.live)?;
                assert_eq!(
                    live_identity::speaker_namings(&meeting).len(),
                    1,
                    "{meeting:?}"
                );
                if clear_centroid_for_deferred_path {
                    meeting.speaker_mut(s1).unwrap().centroid = None;
                    ops::sync_live_promotions(tx, None, &meeting, &model)?;
                }
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();

            if clear_centroid_for_deferred_path {
                ops::with_index(&fx.lib, |tx, idx| {
                    let edits = ops::plan_line_text_edits(
                        &tx.load_meeting(&out.meeting_id)?,
                        &[2],
                        "Edited second voice.",
                    )?;
                    ops::edit_transcript_text(tx, idx, &out.meeting_id, &edits, None, Some(&model))
                })
                .unwrap();
            }
            let before_merge = fx.lib.load_meeting(&out.meeting_id).unwrap();
            // A split queued by the previous version carried a publication
            // revision, but no timestamp for the recording-time name.
            let legacy = |meeting: &Meeting| {
                let input = serde_json::json!({
                    "meeting_id": meeting.id, "speaker_id": s1, "person_id": profile.id,
                    "model": model, "publication_revision": TranscriptRevision::capture(meeting).unwrap(),
                });
                let key = ops::reconfirm_job_key(&meeting.id, s1, &profile.id, &model);
                fx.lib
                    .write(|tx| Queue::open(tx.root())?.enqueue(tx, CONFIRM_KIND, &key, input))
                    .unwrap()
            };
            let old_job = (!clear_centroid_for_deferred_path).then(|| legacy(&before_merge));
            let spec = ops::plan_line_merge(&before_merge, &[0], ops::MergeKeep::First).unwrap();
            ops::with_index(&fx.lib, |tx, idx| {
                ops::merge_transcript_lines(
                    tx,
                    idx,
                    &out.meeting_id,
                    &spec,
                    &model,
                    &fx.config.live,
                )
            })
            .unwrap();

            if let Some(job) = old_job {
                // Neither the old revision nor an unchanged revision can
                // turn a live promotion into a manual confirmation.
                let before = fx.lib.load_voiceprints(&profile.id).unwrap();
                let (stale, _) = run_job(&fx, &job);
                assert_eq!(stale.done, 1);
                assert_eq!(fx.lib.load_voiceprints(&profile.id).unwrap(), before);
                let current = legacy(&fx.lib.load_meeting(&out.meeting_id).unwrap());
                let (unproven, _) = run_job(&fx, &current);
                assert_eq!(unproven.failed, 1);
                assert!(
                    !Queue::open(fx.lib.root())
                        .unwrap()
                        .get(&current)
                        .unwrap()
                        .claimable_state()
                );
                assert_eq!(fx.lib.load_voiceprints(&profile.id).unwrap(), before);
            } else {
                let queue = Queue::open(fx.lib.root()).unwrap();
                let parent = queue
                    .list(CONFIRM_KIND)
                    .unwrap()
                    .into_iter()
                    .find(|job| job.input.get("speakers").is_some())
                    .unwrap();
                let key = format!("{}/reconfirm/{}/{s1}", out.meeting_id, parent.id);
                let blocker = queue.job_dir(&JobId::for_key(CONFIRM_KIND, &key));
                std::fs::write(&blocker, b"synthetic obstruction").unwrap();
                let (summary, _) = super::tests::run(&fx, &cache);
                assert!(summary.failed > 0);
                let pending = fx.lib.load_meeting(&out.meeting_id).unwrap();
                assert!(pending.speaker(s1).unwrap().centroid.is_some());
                assert_eq!(pending.pending_confirmations[0].key, key);
                std::fs::remove_file(blocker).unwrap();
                fx.lib
                    .write(|tx| queue.enqueue(tx, CONFIRM_KIND, &parent.key, parent.input))
                    .unwrap();
            }
            let _ = super::tests::run(&fx, &cache);
            let speaker_prints: Vec<_> = fx
                .lib
                .load_voiceprints(&profile.id)
                .unwrap()
                .embeddings
                .into_iter()
                .filter(|vp| {
                    vp.source.meeting_id.as_ref() == Some(&out.meeting_id)
                        && vp.source.speaker_id == Some(s1)
                        && vp.source.line.is_none()
                })
                .collect();
            assert!(
                !speaker_prints.is_empty(),
                "path deferred={clear_centroid_for_deferred_path}"
            );
            assert!(
                speaker_prints
                    .iter()
                    .all(|vp| vp.source.kind == VoiceprintKind::LiveConfirmation),
                "speaker confirmation must stay LiveConfirmation (deferred={clear_centroid_for_deferred_path}): {speaker_prints:?}"
            );

            let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
            let naming = live_identity::speaker_namings(&meeting)
                .into_iter()
                .find(|n| n.speaker_id == s1)
                .unwrap();
            ops::with_index(&fx.lib, |tx, idx| {
                ops::undo_live_promotion(tx, idx, &out.meeting_id, &naming)
            })
            .unwrap();
            assert!(
                fx.lib
                    .load_voiceprints(&profile.id)
                    .unwrap()
                    .embeddings
                    .iter()
                    .all(
                        |vp| !(vp.source.meeting_id.as_ref() == Some(&out.meeting_id)
                            && vp.source.speaker_id == Some(s1)
                            && vp.source.line.is_none())
                    ),
                "undo_live_promotion must retract all LiveConfirmation speaker prints"
            );
        }
    }

    #[test]
    fn merge_never_rebuilds_a_forgotten_voice_through_line_attribution_or_replay() {
        use crate::import::{ImportOptions, import_file};
        use crate::testutil;
        use broscribe_core::ops;

        // Cases (a1: different shown speakers -> S2, a2: same shown speaker S1 -> S1,
        // and b: drop retained forgotten correction then Undo).
        for case in ["inherit-cross", "inherit-same", "drop-then-undo"] {
            let fx = Fixture::new();
            let cache = fx._tmp.path().join("cache");
            let model = fx.config.profile.speaker_embedding.clone();
            let mut m = testutil::models();

            let wav = fx.wav(
                &format!("forgotten-line-{case}.wav"),
                &[(Some(0), 3.0), (Some(1), 3.0)],
            );
            let out = import_file(&fx.env(), &mut m, &wav, &ImportOptions::default()).unwrap();
            let s1 = SpeakerId::new(1).unwrap();
            if case == "inherit-same" {
                ops::with_index(&fx.lib, |tx, idx| {
                    let mut meeting = tx.library().load_meeting(&out.meeting_id)?;
                    for seg in &mut meeting.segments {
                        seg.speaker = Some(s1);
                    }
                    let clean_speech: Vec<[f64; 2]> =
                        meeting.segments.iter().map(|s| [s.start, s.end]).collect();
                    if let Some(sp) = meeting.speaker_mut(s1) {
                        sp.clean_speech = clean_speech;
                    }
                    tx.save_meeting(&meeting)?;
                    idx.upsert_meeting(tx, &meeting)
                })
                .unwrap();
            }

            let loaded = fx.lib.load_meeting(&out.meeting_id).unwrap();
            assert!(loaded.segments.len() >= 2, "{case}");
            let kept_seg_idx = 1usize;
            let fp1 = ops::segment_fingerprint(&loaded.segments[kept_seg_idx]);

            let ana = schema::Person::new(fx.lib.new_person_id(), "Synthetic Ana");
            ops::with_index(&fx.lib, |tx, idx| {
                tx.save_person(&ana)?;
                idx.upsert_person(tx, &ana)?;
                ops::set_utterance_people(
                    tx,
                    idx,
                    &out.meeting_id,
                    &[fp1],
                    Some(ana.id.as_str()),
                    &model,
                )?;
                Ok(())
            })
            .unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(
                !fx.lib
                    .load_voiceprints(&ana.id)
                    .unwrap()
                    .embeddings
                    .is_empty(),
                "{case}: pre-forget line confirmation sample must exist"
            );

            // `forget_voice` clears voiceprints and writes tombstone while retaining `utterance_people`.
            ops::with_index(&fx.lib, |tx, idx| {
                ops::forget_voice(tx, idx, ana.id.as_str())
            })
            .unwrap();
            assert!(
                fx.lib
                    .load_meeting(&out.meeting_id)
                    .unwrap()
                    .utterance_people
                    .iter()
                    .any(|up| up.person_id == ana.id),
                "{case}: line correction stays after forget_voice"
            );

            let before_merge = fx.lib.load_meeting(&out.meeting_id).unwrap();
            let keep = if case == "drop-then-undo" {
                ops::MergeKeep::First
            } else {
                ops::MergeKeep::Second
            };
            let spec = ops::plan_line_merge(&before_merge, &[0], keep).unwrap();
            let (_outcome, edit) = ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, &model, |tx, idx| {
                    ops::merge_transcript_lines(
                        tx,
                        idx,
                        &out.meeting_id,
                        &spec,
                        &model,
                        &fx.config.live,
                    )
                })
            })
            .unwrap();
            let mut edit = edit.expect("merge produces Undo receipt");

            let _ = super::tests::run(&fx, &cache);
            assert!(
                fx.lib
                    .load_voiceprints(&ana.id)
                    .unwrap()
                    .embeddings
                    .is_empty(),
                "{case}: initial merge must never recreate forgotten voice"
            );

            edit.replay(&fx.lib, false).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(
                fx.lib
                    .load_voiceprints(&ana.id)
                    .unwrap()
                    .embeddings
                    .is_empty(),
                "{case}: Undo must never recreate forgotten voice"
            );
            if case == "drop-then-undo" {
                assert!(
                    fx.lib
                        .load_meeting(&out.meeting_id)
                        .unwrap()
                        .utterance_people
                        .iter()
                        .any(|up| up.person_id == ana.id),
                    "Undo of dropped correction restores label without rebuilding voiceprints"
                );
            }

            edit.replay(&fx.lib, true).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert!(
                fx.lib
                    .load_voiceprints(&ana.id)
                    .unwrap()
                    .embeddings
                    .is_empty(),
                "{case}: Redo must never recreate forgotten voice"
            );
            if case != "drop-then-undo" {
                correct_segment(&fx, &out.meeting_id, &model, 0);
                let _ = super::tests::run(&fx, &cache);
                assert!(
                    fx.lib
                        .load_voiceprints(&ana.id)
                        .unwrap()
                        .embeddings
                        .is_empty(),
                    "{case}: correcting text does not renew consent for inherited speech"
                );
            }
        }

        // Unrelated renewed line in the same meeting must not grant Undo/Redo consent
        // to an un-renewed pre-forget line, whereas merging into the renewed line itself
        // learns on execution and replays across Undo/Redo under the same forget fence.
        for case in [
            "unrelated-renewed-drop-preforget",
            "unrelated-renewed-keep-preforget",
            "renewed-line-merges-and-replays",
            "pending-renewed-drop",
            "pending-renewed-keep",
            "pending-unrelated",
            "pending-forgotten-again",
        ] {
            let fx = Fixture::new();
            let cache = fx._tmp.path().join("cache");
            let model = fx.config.profile.speaker_embedding.clone();
            let mut m = testutil::models();

            let wav = fx.wav(
                &format!("forgotten-line-{case}.wav"),
                &[
                    (Some(0), 4.0),
                    (None, 1.0),
                    (Some(1), 4.0),
                    (None, 1.0),
                    (Some(2), 4.0),
                ],
            );
            let out = import_file(&fx.env(), &mut m, &wav, &ImportOptions::default()).unwrap();
            let loaded = fx.lib.load_meeting(&out.meeting_id).unwrap();
            assert!(loaded.segments.len() >= 3, "{case}");
            let fp0 = ops::segment_fingerprint(&loaded.segments[0]);
            let fp1 = ops::segment_fingerprint(&loaded.segments[1]);
            let fp2 = ops::segment_fingerprint(&loaded.segments[2]);

            let ana = schema::Person::new(fx.lib.new_person_id(), "Synthetic Ana");
            ops::with_index(&fx.lib, |tx, idx| {
                tx.save_person(&ana)?;
                idx.upsert_person(tx, &ana)?;
                ops::set_utterance_people(
                    tx,
                    idx,
                    &out.meeting_id,
                    std::slice::from_ref(&fp0),
                    Some(ana.id.as_str()),
                    &model,
                )?;
                Ok(())
            })
            .unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert_eq!(
                fx.lib.load_voiceprints(&ana.id).unwrap().embeddings.len(),
                1
            );

            ops::with_index(&fx.lib, |tx, idx| {
                ops::forget_voice(tx, idx, ana.id.as_str())
            })
            .unwrap();

            // Explicitly renew an unrelated line (segment 2) after forget_voice.
            ops::with_index(&fx.lib, |tx, idx| {
                ops::set_utterance_people(
                    tx,
                    idx,
                    &out.meeting_id,
                    std::slice::from_ref(&fp2),
                    Some(ana.id.as_str()),
                    &model,
                )?;
                Ok(())
            })
            .unwrap();
            if !case.starts_with("pending-") {
                let _ = super::tests::run(&fx, &cache);
                let renewed_prints = fx.lib.load_voiceprints(&ana.id).unwrap().embeddings;
                assert_eq!(renewed_prints.len(), 1, "{case}: expected vp_C only");
                assert_eq!(renewed_prints[0].source.line.as_ref(), Some(&fp2));
            }

            let before_merge = fx.lib.load_meeting(&out.meeting_id).unwrap();
            let spec = match case {
                "unrelated-renewed-drop-preforget" => {
                    ops::plan_line_merge(&before_merge, &[0], ops::MergeKeep::Second).unwrap()
                }
                "unrelated-renewed-keep-preforget" | "pending-unrelated" => {
                    ops::plan_line_merge(&before_merge, &[0], ops::MergeKeep::First).unwrap()
                }
                "pending-renewed-drop" => {
                    ops::plan_line_merge(&before_merge, &[1], ops::MergeKeep::First).unwrap()
                }
                _ => ops::plan_line_merge(&before_merge, &[1], ops::MergeKeep::Second).unwrap(),
            };
            let (_outcome, edit) = ops::with_index(&fx.lib, |tx, idx| {
                ops::record_review_edit(tx, idx, &model, |tx, idx| {
                    ops::merge_transcript_lines(
                        tx,
                        idx,
                        &out.meeting_id,
                        &spec,
                        &model,
                        &fx.config.live,
                    )
                })
            })
            .unwrap();
            let mut edit = edit.expect("merge produces Undo receipt");

            let line_sources = || {
                fx.lib
                    .load_voiceprints(&ana.id)
                    .unwrap()
                    .embeddings
                    .into_iter()
                    .map(|vp| vp.source.line)
                    .collect::<Vec<_>>()
            };

            if case == "pending-forgotten-again" {
                ops::with_index(&fx.lib, |tx, idx| {
                    ops::forget_voice(tx, idx, ana.id.as_str())
                })
                .unwrap();
                let _ = super::tests::run(&fx, &cache);
                assert!(line_sources().is_empty());
                assert!(edit.replay(&fx.lib, false).is_err());
                continue;
            }
            let _ = super::tests::run(&fx, &cache);
            if case.starts_with("pending-") {
                let expected = match case {
                    "pending-renewed-drop" => vec![],
                    "pending-renewed-keep" => vec![Some(fp1), Some(fp2.clone())],
                    _ => vec![Some(fp2.clone())],
                };
                let check_merged = || {
                    let sources = line_sources();
                    assert_eq!(sources.len(), expected.len(), "{case}: merged");
                    assert!(expected.iter().all(|fp| sources.contains(fp)));
                };
                check_merged();
                edit.replay(&fx.lib, false).unwrap();
                let _ = super::tests::run(&fx, &cache);
                assert_eq!(line_sources(), vec![Some(fp2.clone())], "{case}: Undo");
                edit.replay(&fx.lib, true).unwrap();
                let _ = super::tests::run(&fx, &cache);
                check_merged();
                continue;
            }
            if case == "renewed-line-merges-and-replays" {
                let sources = line_sources();
                assert_eq!(sources.len(), 2, "{case}: merge creates sample for seg 1");
                assert!(sources.contains(&Some(fp1.clone())));
                assert!(sources.contains(&Some(fp2.clone())));
                // This edit sees an already learned sample. Merge Undo withdraws
                // it, and spelling Redo may run before or after it returns.
                let mut spelling = correct_segment(&fx, &out.meeting_id, &model, 1);
                for finish_first in [false, true] {
                    spelling.replay(&fx.lib, false).unwrap();
                    edit.replay(&fx.lib, false).unwrap();
                    edit.replay(&fx.lib, true).unwrap();
                    if finish_first {
                        let _ = super::tests::run(&fx, &cache);
                        assert!(line_sources().contains(&Some(fp1.clone())));
                    }
                    spelling.replay(&fx.lib, true).unwrap();
                    let _ = super::tests::run(&fx, &cache);
                    let updated = fx.lib.load_meeting(&out.meeting_id).unwrap();
                    assert_eq!(updated.segments[1].text, "Updated spelling.");
                    let corrected = ops::segment_fingerprint(&updated.segments[1]);
                    assert!(line_sources().contains(&Some(corrected)));
                    assert_eq!(line_sources().len(), 2);
                }
                spelling.replay(&fx.lib, false).unwrap();
            } else {
                assert_eq!(
                    line_sources(),
                    vec![Some(fp2.clone())],
                    "{case}: initial merge must keep only unrelated vp_C"
                );
            }

            edit.replay(&fx.lib, false).unwrap();
            let _ = super::tests::run(&fx, &cache);
            assert_eq!(
                line_sources(),
                vec![Some(fp2.clone())],
                "{case}: Undo must leave only unrelated vp_C"
            );

            edit.replay(&fx.lib, true).unwrap();
            // Correct the moved segment before the authorized job has run.
            let spelling = (case == "renewed-line-merges-and-replays")
                .then(|| correct_segment(&fx, &out.meeting_id, &model, 1));
            let _ = super::tests::run(&fx, &cache);
            if let Some(mut spelling) = spelling {
                let sources = line_sources();
                assert_eq!(sources.len(), 2, "{case}: Redo re-creates sample for seg 1");
                let updated = fx.lib.load_meeting(&out.meeting_id).unwrap();
                let corrected = ops::segment_fingerprint(&updated.segments[1]);
                assert_ne!(corrected, fp1);
                assert!(sources.contains(&Some(corrected.clone())));
                assert!(sources.contains(&Some(fp2.clone())));
                // The worker saved a sample after the spelling edit's receipt.
                // Undo and Redo must rekey it without needing the recording.
                for (redo, expected) in [(false, fp1), (true, corrected)] {
                    spelling.replay(&fx.lib, redo).unwrap();
                    let sources = line_sources();
                    assert_eq!(
                        sources.len(),
                        2,
                        "spelling replay lost evidence, redo={redo}"
                    );
                    assert!(sources.contains(&Some(expected)));
                    assert!(sources.contains(&Some(fp2.clone())));
                }
            } else {
                assert_eq!(
                    line_sources(),
                    vec![Some(fp2)],
                    "{case}: Redo must keep only unrelated vp_C"
                );
            }
        }
    }
}
