//! Importing media files into the library (design §6.5): one file, or each
//! media file of a folder as its own meeting. Every import runs as a queue
//! job (one of [`IMPORT_KINDS`], key = content SHA-256): analysis outside the
//! lock, then one commit through the job's lease.
//!
//! `move` handling (plan §9.9) is journaled in the job folder
//! ([`MOVE_JOURNAL`]) before any destructive step: on the same volume the
//! original is renamed into the job folder; across volumes it is copied,
//! synced and verified (SHA-256) and deleted only after the meeting is
//! published. [`recover_moves`] finishes or rolls back an interrupted move
//! from wherever the file is (original place, job folder or meeting
//! folder). A file that turns out to be in the library already is never
//! deleted.

use std::fs::{self, File};
use std::io::{ErrorKind, Seek as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use broscribe_core::index::Index;
use broscribe_core::ledger::{self, Mark, RecordingReferences, ReferenceProtection};
use broscribe_core::process::ProcessProbe;
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::queue::{
    self, IMPORT_KIND, IMPORT_KINDS, IMPORT_OTHER_AUDIO_KIND, Job, JobId, JobState, LeaseHandle,
    MAX_ATTEMPTS, Queue, StoredPercents,
};
use broscribe_core::schema::{
    Handling, ImportKind, LanguageSpan, Meeting, ModelsUsed, Participant, Processing,
    ProcessingStatus, Recording, RecordingState, Source, TitleSource, Track, TrackRole,
};
use broscribe_core::{Error, Library, MeetingId, Result, WriteTx, cleanup, fsutil, paths};
use broscribe_models::{ModelSet, SpeechModels};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use crate::Env;
use crate::analyze::{AnalyzeOptions, TRACK_ID, analyze_with_languages};
use crate::audio::{CheckedFiles, decode_16k, file_sha256, hash_audio};
use crate::finish::{KnownMeetings, audio_ext, file_mtime, finish_meeting, title_from_path};
use crate::recognition::JobProgress;

pub use broscribe_core::import_files::MEDIA_EXTENSIONS;
use broscribe_core::import_files::folder_media;

mod prepared;
use prepared::ImportAnalysis;
pub use prepared::{PreparedImport, save_transcript, transcribe_file_ephemeral};

fn job_kind(kind: ImportKind) -> &'static str {
    match kind {
        ImportKind::Meeting => IMPORT_KIND,
        ImportKind::OtherAudio => IMPORT_OTHER_AUDIO_KIND,
    }
}

fn input_kind(input: &serde_json::Value) -> Result<ImportKind> {
    input
        .get("import_kind")
        .or_else(|| input.get("kind"))
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map(|kind| kind.unwrap_or_default())
        .map_err(|_| Error::InvalidInput("unknown import kind".into()))
}

fn import_jobs(queue: &Queue) -> Result<Vec<Job>> {
    queue.list_kinds(&IMPORT_KINDS)
}

/// Loaded once for a file or folder. Other audio never needs speaker models.
pub enum ImportModels<'a> {
    Meeting(&'a mut ModelSet),
    Speech(&'a mut SpeechModels),
}

impl<'a> From<&'a mut ModelSet> for ImportModels<'a> {
    fn from(models: &'a mut ModelSet) -> Self {
        Self::Meeting(models)
    }
}

impl<'a> From<&'a mut SpeechModels> for ImportModels<'a> {
    fn from(models: &'a mut SpeechModels) -> Self {
        Self::Speech(models)
    }
}

/// Flags of one import; unset fields fall back to the file and the config.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ImportOptions {
    #[serde(alias = "import_kind")]
    pub kind: ImportKind,
    /// `None`: the configured handling.
    pub handling: Option<Handling>,
    /// BCP 47 tag; `None`: the configured default language.
    pub language: Option<String>,
    /// Use recognition's language detection even if a default is configured.
    pub auto_language: bool,
    pub title: Option<String>,
    /// Meeting start; `None`: container creation time, else file mtime.
    pub started_at: Option<DateTime<FixedOffset>>,
    /// `started_at` was taken from the file earlier; nobody gave it. Jobs
    /// queued before this was recorded do not say, so they count as guessed.
    #[serde(default = "guessed")]
    pub started_at_guessed: bool,
    pub participants: Vec<Participant>,
    /// Setup Try-it imports are fenced under the library commit lock.
    pub setup_session: Option<(PathBuf, String)>,
}

fn guessed() -> bool {
    true
}

/// Result of importing one file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ImportOutcome {
    pub import_kind: ImportKind,
    pub meeting_id: MeetingId,
    #[serde(skip)]
    pub publication: Option<TranscriptRevision>,
    #[serde(skip)]
    pub enrichment_allowed: bool,
    /// A fresh publication can use the initiating Search selection, even
    /// for Other Audio. Recovered Moves and index repairs stay local.
    #[serde(skip)]
    pub use_configured_search: bool,
    pub source_path: PathBuf,
    /// The file was already in the library (same SHA-256): nothing changed.
    pub already_exists: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub copied_from_managed_storage: bool,
    /// An interrupted `move` import of this file was published by this
    /// call's recovery: the meeting is new to the caller, who still owes it
    /// the follow-ups the interrupted import never reached (vectors,
    /// retention, enrichment). Never set together with `already_exists`.
    pub recovered: bool,
    pub title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub duration_s: f64,
    pub segments: usize,
    pub speakers: usize,
    /// Speakers named automatically.
    pub auto_named: usize,
    pub suggested: usize,
    pub processing_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_job_folders: Vec<broscribe_core::queue::KeptJobFolder>,
}

impl ImportOutcome {
    fn existing(meeting: &Meeting, path: &Path) -> Self {
        Self {
            import_kind: meeting.import_kind,
            meeting_id: meeting.id.clone(),
            publication: None,
            enrichment_allowed: false,
            use_configured_search: false,
            source_path: path.to_owned(),
            already_exists: true,
            copied_from_managed_storage: false,
            recovered: false,
            title: meeting.title.clone(),
            started_at: meeting.started_at,
            duration_s: meeting.duration_s,
            segments: meeting.segments.len(),
            speakers: meeting.speakers.len(),
            auto_named: count(meeting, broscribe_core::schema::Assignment::Auto),
            suggested: count(meeting, broscribe_core::schema::Assignment::Suggested),
            processing_ms: meeting.processing.duration_ms,
            kept_job_folders: Vec::new(),
        }
    }
}

fn count(m: &Meeting, a: broscribe_core::schema::Assignment) -> usize {
    m.speakers.iter().filter(|s| s.assignment == a).count()
}

/// Result of importing a folder: one outcome per media file, failures kept.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FolderReport {
    pub imported: Vec<ImportOutcome>,
    pub failed: Vec<ImportFailure>,
    /// Interrupted `move` imports of other files that this import's
    /// recovery completed ([`MoveOutcome::Completed`]): their meetings are
    /// new to the caller, who owes them the follow-ups of their own import.
    pub completed_moves: Vec<MoveRecovery>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ImportFailure {
    pub path: PathBuf,
    pub code: &'static str,
    pub message: String,
}

/// Resolves the handling of manifest imports, where `move` is not
/// available yet (single-file and folder imports support it).
pub(crate) fn check_handling(handling: Handling) -> Result<Handling> {
    match handling {
        Handling::Move => Err(Error::Unsupported(
            "move handling is not available for manifest imports; use copy or reference".into(),
        )),
        h => Ok(h),
    }
}

pub(crate) fn absolute(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(|e| Error::io_at(path, e))
}

/// The job input of an import; `folder` marks one file of a folder import
/// (a batch), which never enriches on its own when the worker recovers it.
fn import_input(
    env: &Env<'_>,
    path: &Path,
    sha: &str,
    opts: &ImportOptions,
    folder: bool,
) -> Result<serde_json::Value> {
    let created_at = env.decoders.probe(path).ok().and_then(|i| i.created_at);
    let language = if opts.auto_language {
        None
    } else {
        opts.language
            .as_ref()
            .or(env.config.default_language.as_ref())
    };
    Ok(serde_json::json!({
        "path": path,
        "import_kind": opts.kind,
        "sha256": sha,
        "handling": opts.handling.unwrap_or(env.config.import_handling),
        "language": language,
        "title": opts.title.clone().or_else(|| title_from_path(path)),
        "title_is_user": opts.title.is_some(),
        "started_at": opts.started_at.or(created_at).or_else(|| file_mtime(path)).unwrap_or_else(broscribe_core::schema::now),
        "started_at_guessed": opts.started_at.is_none() || opts.started_at_guessed,
        "participants": opts.participants,
        "setup_session": opts.setup_session,
        "folder": folder,
    }))
}

/// Whether an import job's input marks it as one file of a folder import.
pub(crate) fn is_folder_import(input: &serde_json::Value) -> bool {
    input
        .get("folder")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Imports one file as one meeting: hash → dedupe → metadata → handling →
/// analysis → merge → identity resolution → save (`done`) → index.
/// Interrupted moves are recovered first ([`recover_moves`]); when `path`
/// is one of them and its meeting was already saved, that meeting is
/// returned as existing. Other files' moves that recovery completed are not
/// reported: callers that run import follow-ups use
/// [`import_file_with_recoveries`].
///
/// `opts` are resolved afresh and written over any earlier job of the same
/// file that no live process holds: a re-run takes the caller's new flags,
/// and an explicit re-run of a failed job starts its attempts over.
pub fn import_file<'m>(
    env: &Env<'_>,
    models: impl Into<ImportModels<'m>>,
    path: &Path,
    opts: &ImportOptions,
) -> Result<ImportOutcome> {
    import_file_with_recoveries(env, models, path, opts, &mut Vec::new())
}

/// [`import_file`], adding to `completed` every interrupted `move` import of
/// another file that its recovery completed ([`MoveOutcome::Completed`]),
/// also when the import itself fails: those meetings are new to the caller,
/// who owes them the follow-ups their interrupted import never reached.
pub fn import_file_with_recoveries<'m>(
    env: &Env<'_>,
    models: impl Into<ImportModels<'m>>,
    path: &Path,
    opts: &ImportOptions,
    completed: &mut Vec<MoveRecovery>,
) -> Result<ImportOutcome> {
    import(
        env,
        ImportAnalysis::Compute(&mut models.into()),
        path,
        Request::Direct(opts, false, &|| Ok(())),
        completed,
        true,
    )
}

/// Imports supported media without recovering other import jobs or moving originals.
/// `check` can refuse it under the library lock, before anything is queued
/// or copied; from there the import finishes.
pub fn import_media_without_moves<'m>(
    env: &Env<'_>,
    models: impl Into<ImportModels<'m>>,
    path: &Path,
    opts: &ImportOptions,
    check: &dyn Fn() -> Result<()>,
) -> Result<ImportOutcome> {
    import(
        env,
        ImportAnalysis::Compute(&mut models.into()),
        path,
        Request::Direct(opts, false, check),
        &mut Vec::new(),
        false,
    )
}

/// Both the requested file and its resolved target must be supported media.
pub fn is_media_source(path: &Path) -> bool {
    use broscribe_core::import_files::is_media;
    is_media(path)
        && path
            .canonicalize()
            .is_ok_and(|target| target.is_file() && is_media(&target))
}

/// Decoder diagnostics can contain raw input details. Keep the stable
/// error category when reporting a failure to an MCP client.
pub(crate) fn redact_decode_error(error: Error) -> Error {
    match error {
        Error::Decode(_) => Error::Decode("could not decode the media".into()),
        other => other,
    }
}

/// Resumes queued import `job` with the options stored in it when it was
/// enqueued (handling, title and whether the user typed it, language,
/// date, participants). Its attempts are kept. Other files' moves its
/// recovery completed go to `completed`, as in [`import_file_with_recoveries`].
pub(crate) fn resume_import_job<'m>(
    env: &Env<'_>,
    models: impl Into<ImportModels<'m>>,
    job: &Job,
    completed: &mut Vec<MoveRecovery>,
    percents: &StoredPercents,
) -> Result<ImportOutcome> {
    let path = job
        .input
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| Error::InvalidInput(format!("job {} has no source path", job.id)))?;
    import(
        env,
        ImportAnalysis::Compute(&mut models.into()),
        &path,
        Request::Resume(job, percents),
        completed,
        true,
    )
}

/// Where an import's options come from.
enum Request<'a> {
    /// A caller's direct import: these options win. `true`: one file of a
    /// folder import. The check admits it under the library lock.
    Direct(&'a ImportOptions, bool, &'a dyn Fn() -> Result<()>),
    /// The worker resuming a queued job: its stored input wins.
    Resume(&'a Job, &'a StoredPercents),
}

impl Request<'_> {
    fn is_copy(&self, default: Handling) -> bool {
        match self {
            Self::Direct(opts, ..) => opts.handling.unwrap_or(default) == Handling::Copy,
            Self::Resume(job, _) => job.input["handling"]
                .as_str()
                .map_or(default == Handling::Copy, |handling| handling == "copy"),
        }
    }

    fn folder(&self) -> bool {
        match self {
            Request::Direct(_, folder, _) => *folder,
            Request::Resume(job, _) => is_folder_import(&job.input),
        }
    }
}

fn import(
    env: &Env<'_>,
    analysis: ImportAnalysis<'_, '_>,
    path: &Path,
    request: Request<'_>,
    completed: &mut Vec<MoveRecovery>,
    recover_interrupted_moves: bool,
) -> Result<ImportOutcome> {
    import_among(
        env,
        analysis,
        path,
        request,
        completed,
        recover_interrupted_moves,
        &mut KnownMeetings::default(),
    )
}

fn import_among(
    env: &Env<'_>,
    analysis: ImportAnalysis<'_, '_>,
    path: &Path,
    request: Request<'_>,
    completed: &mut Vec<MoveRecovery>,
    recover_interrupted_moves: bool,
    known: &mut KnownMeetings,
) -> Result<ImportOutcome> {
    if let Request::Resume(job, _) = &request {
        validate_resumable(job)?;
    }
    if !recover_interrupted_moves {
        if let Request::Direct(opts, ..) = request {
            check_handling(opts.handling.unwrap_or(env.config.import_handling))?;
        }
        if !is_media_source(path) {
            return Err(Error::InvalidInput(
                "choose a supported audio or video file".into(),
            ));
        }
    }
    if request.is_copy(env.config.import_handling) {
        refuse_library_source(env, path)?;
    }
    let source = fsutil::stable_path(path);
    let setup =
        discard_setup_imports_where(env.lib, env.probe, &[&source], setup_import_abandoned)?;
    for id in setup.discarded {
        env.say(format_args!(
            "discarded an abandoned setup recording import (job {id})"
        ));
    }
    for (id, code) in setup.unchecked {
        env.say(format_args!(
            "kept a setup recording import (job {id}): whether it was abandoned could not be \
             checked ({code})"
        ));
    }
    if let Request::Resume(job, _) = &request
        && is_setup_import(&job.input)
        && matches!(
            Queue::open(env.lib.root())?.get(&job.id),
            Err(Error::NotFound(_))
        )
    {
        return Err(Error::InvalidInput(
            "setup import discarded: its setup session ended or its recording is gone".into(),
        ));
    }
    // Every completed recovery is handed over before anything else can
    // fail: its job is gone, so nothing else would give it its follow-ups.
    // A folder's earlier file may already have recovered this one and
    // removed its source. Only that folder shares a single recovery list.
    let start = if matches!(request, Request::Direct(_, true, _)) {
        0
    } else {
        completed.len()
    };
    if recover_interrupted_moves {
        completed.extend(
            recover_moves_preserving(env, Some(&source), matches!(request, Request::Resume(..)))?
                .into_iter()
                .filter(|r| r.outcome == MoveOutcome::Completed),
        );
    }
    if let Request::Resume(job, _) = &request
        && let Ok(current) = Queue::open(env.lib.root())?.get(&job.id)
        && current.keeps_file()
    {
        return Err(Error::AlreadyExists(current.error.unwrap_or_else(|| {
            format!("job {} keeps the only copy of a moved file", job.id)
        })));
    }
    if !path.exists()
        && let Some(i) = (start..completed.len()).find(|&i| same_file(&completed[i].source, path))
        && let Some(id) = completed[i].meeting_id.clone()
    {
        let m = env.lib.load_meeting(&id)?;
        // Recovery can remove the original before we hash it below. A path
        // match alone must not claim another recording's completed Move.
        if let ImportAnalysis::Prepared(_, transcript) = &analysis {
            let recording = m.recording.as_ref().ok_or_else(|| {
                Error::InvalidInput("The recovered import has no recording to verify.".into())
            })?;
            transcript.verify_source(&recording.sha256, recording.bytes)?;
        }
        // This file's own recovery: its outcome is this call's result.
        let r = completed.remove(i);
        if is_unfinished(env, &m)?
            && let Some(sha) = m.recording.as_ref().map(|r| r.sha256.clone())
        {
            return finish_unfinished(env, &r.source, &sha, &m.id, &request, true);
        }
        // Published by this recovery, not a duplicate: the interrupted
        // import never reached its follow-ups.
        env.say(format_args!(
            "{}: imported as {} (interrupted move completed)",
            path.display(),
            m.id
        ));
        return Ok(ImportOutcome {
            already_exists: false,
            recovered: true,
            publication: r.publication,
            enrichment_allowed: r.enrichment_allowed,
            ..ImportOutcome::existing(&m, &r.source)
        });
    }
    let path = absolute(path)?;
    if !path.is_file() {
        return Err(Error::InvalidInput(format!(
            "not a file: {}",
            path.display()
        )));
    }
    let mut checked = CheckedFiles::default();
    let (sha, bytes) = checked.hash(&path)?;
    if let ImportAnalysis::Prepared(_, transcript) = &analysis {
        transcript.verify_source(&sha, bytes)?;
    }
    // A queued job runs only on the content it was queued for: never
    // complete it through another file's dedupe.
    if let Request::Resume(job, _) = &request
        && job.key != sha
    {
        return Err(Error::InvalidInput(format!(
            "{} changed since it was queued; import it again",
            path.display()
        )));
    }
    if recover_interrupted_moves && let Some(queue) = Queue::open_existing(env.lib.root())? {
        for kind in IMPORT_KINDS {
            if let Some(error) = pending_move_recovery(&queue, &JobId::for_key(kind, &sha))? {
                return Err(error);
            }
        }
    }
    if let Some(m) = known.find_by_sha(env.lib, &sha, bytes)? {
        if is_unfinished(env, &m)? {
            if !recover_interrupted_moves
                && m.recording
                    .as_ref()
                    .is_some_and(|r| r.handling == Handling::Move)
            {
                return Err(Error::InvalidInput("an incomplete Move import exists for this recording; finish it in BroScribe or the CLI".into()));
            }
            return finish_unfinished(env, &path, &sha, &m.id, &request, recover_interrupted_moves);
        }
        env.say(format_args!(
            "{}: already imported as {}",
            path.display(),
            m.id
        ));
        return Ok(ImportOutcome::existing(&m, &path));
    }
    let queue = Queue::open(env.lib.root())?;
    let (lease, stored) = match request {
        Request::Direct(opts, folder, check) => {
            // Probe the media before taking the library lock.
            let mut input = import_input(env, &path, &sha, opts, folder)?;
            if matches!(analysis, ImportAnalysis::Prepared(..)) {
                input["interactive"] = true.into();
                input["prepared"] = true.into();
            }
            let lease = claim_direct(
                env,
                &queue,
                &path,
                &sha,
                &input,
                check,
                recover_interrupted_moves,
            )?;
            (lease, input)
        }
        Request::Resume(job, percents) => {
            let lease = claim_to_resume(env, &queue, &job.id, &path)?;
            lease.report_to(percents);
            match resumed_input(env, &lease, job, &path, &sha) {
                Ok(input) => (lease, input),
                Err(e) => {
                    let _ = lease.fail(env.lib, e.to_string());
                    let _ = lease.release(env.lib);
                    return Err(e);
                }
            }
        }
    };
    let (handling, resolved) = match resolved_options(&stored) {
        Ok(r) => r,
        Err(e) => {
            let _ = lease.fail(env.lib, e.to_string());
            let _ = lease.release(env.lib);
            return Err(e);
        }
    };
    let result = run_import(
        &JobProgress::new(env, &lease).env(env),
        analysis,
        &lease,
        &path,
        &sha,
        bytes,
        handling,
        &resolved,
        known,
        &mut checked,
    );
    let mut result = if recover_interrupted_moves {
        result
    } else {
        result.map_err(redact_decode_error)
    };
    let sources: Vec<_> = std::iter::once(path.as_path())
        .chain(completed.iter().map(|r| r.source.as_path()))
        .collect();
    match &mut result {
        Ok(outcome) => {
            lease.release(env.lib)?;
            let kind = job_kind(resolved.kind);
            queue.warm_references_for(kind, env.probe);
            let cleaned = env.lib.write(|tx| {
                queue.remove_finished_preserving_report(tx, kind, env.probe, &sources)
            })?;
            report_kept_job_folders(env, outcome, cleaned.kept);
        }
        Err(e)
            if resolved.setup_session.is_some()
                && handling != Handling::Move
                && !is_move_failpoint(e) =>
        {
            // A setup Try-it recording is temporary: its import is never
            // retried, so its job and staged copy go now.
            discard_setup_import(env.lib, &queue, lease, env.probe, &sources)?;
        }
        Err(e) => {
            let mut message = e.to_string();
            let mut verification_blocked = e.code() == cleanup::CANNOT_INSPECT;
            // Put a moved file back (or finish a published move) now, still
            // under this attempt's lease. A crash leaves this to recovery.
            if handling == Handling::Move && !is_move_failpoint(e) {
                match settle_move(env, &lease, is_folder_import(&stored)) {
                    Ok(Some(r)) => {
                        if let Some(note) = r.conflict_note() {
                            message = format!("{message}; {note}");
                        }
                    }
                    Ok(None) => {}
                    Err(error) if error.code() == cleanup::CANNOT_INSPECT => {
                        verification_blocked = true;
                        message = error.to_string();
                    }
                    Err(_) => {}
                }
            }
            let id = lease.id().clone();
            let _ = if handling == Handling::Move && verification_blocked {
                lease.defer_move_recovery(env.lib, message)
            } else {
                fail_move(env, &queue, &lease, message, false)
            };
            let _ = lease.release(env.lib);
            if !verification_blocked {
                let _ = note_stranded_move(env, &queue, &id);
            }
        }
    }
    result
}

fn validate_resumable(job: &Job) -> Result<()> {
    if job.input["prepared"] == true {
        return Err(Error::InvalidInput(
            "Save the prepared transcript again to retry this import.".into(),
        ));
    }
    if job.kind != job_kind(input_kind(&job.input)?) {
        return Err(Error::InvalidInput(
            "queued import kind does not match the job".into(),
        ));
    }
    Ok(())
}

/// The input of a resumed job, from the record captured under its claim
/// ([`LeaseHandle::claimed_job`]), never from the listing it was scheduled
/// from: a job whose key or source changed since then is refused. One
/// enqueued by an older build has no resolved handling: its missing choices
/// are resolved now and stored.
fn resumed_input(
    env: &Env<'_>,
    lease: &LeaseHandle,
    listed: &Job,
    path: &Path,
    sha: &str,
) -> Result<serde_json::Value> {
    let claimed = lease.claimed_job();
    validate_resumable(claimed)?;
    fn source(job: &Job) -> Option<&str> {
        job.input.get("path").and_then(serde_json::Value::as_str)
    }
    if claimed.key != sha || claimed.key != listed.key || source(claimed) != source(listed) {
        return Err(Error::InvalidInput(format!(
            "{} changed since it was queued; import it again",
            path.display()
        )));
    }
    let input = claimed.input.clone();
    if input.get("handling").is_some_and(|h| !h.is_null()) {
        return Ok(input);
    }
    let folder = is_folder_import(&input);
    let opts: ImportOptions = serde_json::from_value(input)
        .map_err(|e| Error::InvalidInput(format!("invalid import options: {e}")))?;
    let input = import_input(env, path, sha, &opts, folder)?;
    lease.set_input(env.lib, input.clone())?;
    Ok(input)
}

/// The handling and options a job's input resolved, as stored.
fn resolved_options(input: &serde_json::Value) -> Result<(Handling, ImportOptions)> {
    let mut resolved: ImportOptions = serde_json::from_value(input.clone())
        .map_err(|e| Error::InvalidInput(format!("invalid import options: {e}")))?;
    let handling = resolved.handling.ok_or_else(|| {
        Error::InvalidInput("queued import is missing its resolved handling".into())
    })?;
    // A file-derived title is derived again, never stored as the user's.
    if input
        .get("title_is_user")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        resolved.title = None;
    }
    Ok((handling, resolved))
}

/// A setup Try-it import of a temporary recording (never a `move`, whose
/// staged file is the user's original).
pub(crate) fn is_setup_import(input: &serde_json::Value) -> bool {
    input.get("setup_session").is_some_and(|s| !s.is_null())
        && input.get("handling").and_then(serde_json::Value::as_str) != Some("move")
}

/// The `(data_dir, session)` a setup Try-it import was fenced on.
fn setup_session_of(input: &serde_json::Value) -> Option<(PathBuf, String)> {
    serde_json::from_value::<Option<(PathBuf, String)>>(
        input.get("setup_session").cloned().unwrap_or_default(),
    )
    .ok()
    .flatten()
}

/// Whether a setup Try-it import can no longer publish: `Ok(true)` when it
/// is proven that its session was cancelled or replaced, or that its
/// temporary recording is gone; `Ok(false)` when it may still publish (or
/// is no setup import). When neither is proven and the recording or the
/// config could not be read, whether it was abandoned is unknown: an
/// error, and the job and its staged copy stay (design.md, "Deletion and
/// cleanup invariants" 2).
fn setup_import_abandoned(input: &serde_json::Value) -> Result<bool> {
    let Some((data_dir, session)) = setup_session_of(input) else {
        return Ok(false);
    };
    let gone = match input.get("path").and_then(serde_json::Value::as_str) {
        None => Ok(true),
        Some(p) => cleanup::is_file(Path::new(p)).map(|file| !file),
    };
    if matches!(gone, Ok(true)) {
        return Ok(true);
    }
    let ended = broscribe_core::config::Config::load(&data_dir)
        .map(|c| c.setup.voice_session.as_ref() != Some(&session));
    match (gone, ended) {
        (_, Ok(true)) => Ok(true),
        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
        (Ok(_), Ok(false)) => Ok(false),
    }
}

/// Whether queued `job` was a setup Try-it import that has been discarded
/// because its session ended or its recording is gone (not a failure).
/// Only when that is proven: an import whose recording could not be
/// checked failed and says why.
pub(crate) fn setup_import_discarded(queue: &Queue, job: &Job) -> bool {
    is_setup_import(&job.input)
        && matches!(setup_import_abandoned(&job.input), Ok(true))
        && matches!(queue.get(&job.id), Err(Error::NotFound(_)))
}

/// What a sweep of setup Try-it imports did: identifiers and error codes
/// only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupDiscards {
    /// Discarded jobs (record and staged copy gone).
    pub discarded: Vec<JobId>,
    /// Jobs kept, with their staged copies, because whether their session
    /// ended or their recording is gone could not be checked (the error
    /// code); a later sweep decides again.
    pub unchecked: Vec<(JobId, &'static str)>,
}

/// Removes a setup import's job folder (input, staged copy) through its
/// lease: marked done, then removed with the other finished imports.
fn discard_setup_import(
    lib: &Library,
    queue: &Queue,
    lease: LeaseHandle,
    probe: &dyn ProcessProbe,
    sources: &[&Path],
) -> Result<()> {
    let kind = lease.claimed_job().kind.clone();
    let committed = lease.commit(lib, JobState::Done, |_, _| Ok(()));
    let released = lease.release(lib);
    committed?;
    released?;
    queue.warm_references_for(&kind, probe);
    lib.write(|tx| queue.remove_finished_preserving(tx, &kind, probe, sources))
        .map(|_| ())
}

/// Discards the setup imports `select` picks (job and staged audio) unless
/// a live process may still write into their folder: the one holder rule
/// ([`broscribe_core::cleanup::Holder::live`]: the holder runs, or it is
/// alive and renewed within the grace), decided under the queue lock by
/// the claim that takes the job over ([`Queue::claim_for_cleanup`]), since
/// the takeover replaces the earlier holder's lease (a killed child's
/// fresh lease is taken over, as any claim takes it over, which fences its
/// commits). A job no claim will run again (failed with no attempts left)
/// is closed and removed under the library lock once no holder may still
/// write into it ([`Queue::holder_may_write`]). A job left now is decided
/// again by the next sweep (before every import, at worker and app start).
/// A job `select` cannot decide on stays and is reported.
fn discard_setup_imports_where(
    lib: &Library,
    probe: &dyn ProcessProbe,
    sources: &[&Path],
    select: impl Fn(&serde_json::Value) -> Result<bool>,
) -> Result<SetupDiscards> {
    let queue = Queue::open(lib.root())?;
    let mut out = SetupDiscards::default();
    let mut selected = |job: &Job| {
        if !lib.can_run_job(job) || job.state == JobState::Done || !is_setup_import(&job.input) {
            return false;
        }
        match select(&job.input) {
            Ok(discard) => discard,
            Err(e) => {
                tracing::warn!(
                    job = %job.id,
                    code = e.code(),
                    "setup recording import kept: whether it was abandoned could not be checked"
                );
                out.unchecked.push((job.id.clone(), e.code()));
                false
            }
        }
    };
    for job in import_jobs(&queue)? {
        if !selected(&job) {
            continue;
        }
        // A direct import can reuse this kind and hash after another sweep.
        // Only the current job can authorize its own removal.
        match queue.claim_for_cleanup(lib, &job.id, probe) {
            Err(Error::NotFound(_)) => continue,
            Err(e) => return Err(e),
            Ok(Some(lease)) => {
                if !selected(lease.claimed_job()) {
                    lease.release(lib)?;
                    continue;
                }
                discard_setup_import(lib, &queue, lease, probe, sources)?;
            }
            Ok(None) => {
                let closed = lib.write(|tx| match queue.get(&job.id) {
                    Ok(j)
                        if j.state == JobState::Failed
                            && j.attempts >= MAX_ATTEMPTS
                            && selected(&j)
                            && !queue.holder_may_write(
                                &j,
                                probe,
                                broscribe_core::schema::now(),
                            ) =>
                    {
                        queue.set_state(tx, &job.id, JobState::Done, j.error)?;
                        queue.remove_finished_preserving(tx, &job.kind, probe, sources)?;
                        Ok(true)
                    }
                    Ok(_) | Err(Error::NotFound(_)) => Ok(false),
                    Err(e) => Err(e),
                })?;
                if !closed {
                    continue;
                }
            }
        }
        out.discarded.push(job.id);
    }
    Ok(out)
}

/// Discards the setup Try-it imports of setup session `session` (job and
/// staged audio), never `move` imports. Call it after the setup child of
/// that session was killed and reaped: a still-live holder keeps its job.
/// Returns the discarded jobs.
pub fn discard_session_imports(
    lib: &Library,
    probe: &dyn ProcessProbe,
    session: &str,
) -> Result<Vec<JobId>> {
    discard_setup_imports_where(lib, probe, &[], |input| {
        Ok(setup_session_of(input).is_some_and(|(_, s)| s == session))
    })
    .map(|out| out.discarded)
}

/// Discards setup Try-it imports a cancelled or killed setup step left
/// behind (job and staged audio), unless a live process still holds them.
/// Ordinary imports keep their recovery data. Runs before every import and
/// at worker and app start. Returns the discarded jobs, and the ones kept
/// because whether they were abandoned could not be checked.
pub fn discard_abandoned_setup_imports(
    lib: &Library,
    probe: &dyn ProcessProbe,
) -> Result<SetupDiscards> {
    discard_setup_imports_where(lib, probe, &[], setup_import_abandoned)
}

/// Whether `path` (which may no longer exist) names the canonical `source`.
fn same_file(source: &Path, path: &Path) -> bool {
    if let Ok(p) = fs::canonicalize(path) {
        return p == source;
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    match (fs::canonicalize(parent), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name) == source,
        _ => false,
    }
}

/// A meeting saved by an interrupted or failed import: finished on the next
/// import of the same file instead of being returned as is.
fn is_unfinished(env: &Env<'_>, m: &Meeting) -> Result<bool> {
    if matches!(
        m.processing.status,
        ProcessingStatus::Analyzed | ProcessingStatus::Failed
    ) {
        return Ok(true);
    }
    if m.processing.status != ProcessingStatus::Done {
        return Ok(false);
    }
    // Older imports could save `done` before indexing and sample syncing.
    // An unfinished durable job proves that publication needs repair.
    let Some(recording) = &m.recording else {
        return Ok(false);
    };
    let queue = Queue::open(env.lib.root())?;
    match queue.get(&broscribe_core::queue::JobId::for_key(
        job_kind(m.import_kind),
        &recording.sha256,
    )) {
        Ok(job) => Ok(job.state != JobState::Done),
        Err(Error::NotFound(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Claims import job `id` for a resume. A claim refused because it just
/// failed the job (a crashed holder's last attempt) or because the job
/// failed for good reports that failure; otherwise another process holds it.
fn claim_to_resume(env: &Env<'_>, queue: &Queue, id: &JobId, path: &Path) -> Result<LeaseHandle> {
    if let Some(lease) = queue.claim(env.lib, id, env.probe)? {
        return Ok(lease);
    }
    match queue.get(id) {
        Ok(job) if job.state == JobState::Failed && job.lease.is_none() => {
            Err(Error::Internal(format!(
                "import of {} failed: {}",
                path.display(),
                job.error.as_deref().unwrap_or("no attempts left")
            )))
        }
        Ok(_) | Err(Error::NotFound(_)) => Err(Error::LibraryBusy(format!(
            "{} is being imported by another process (job {id})",
            path.display()
        ))),
        Err(e) => Err(e),
    }
}

/// Enqueues and claims the import job of `sha` for a caller's direct
/// request, with `input` and attempts afresh. A claim that took over a
/// crashed holder with no attempts left failed the job; this explicit
/// re-run restarts it.
fn claim_direct(
    env: &Env<'_>,
    queue: &Queue,
    path: &Path,
    sha: &str,
    input: &serde_json::Value,
    check: &dyn Fn() -> Result<()>,
    recover_interrupted_moves: bool,
) -> Result<LeaseHandle> {
    let kind = job_kind(input_kind(input)?);
    let enqueue = |check: &dyn Fn() -> Result<()>| {
        env.lib.write_checked(check, |tx| {
            // The two job IDs deliberately differ so older workers cannot
            // diarize other audio. They still share one content claim.
            for candidate in IMPORT_KINDS {
                let id = JobId::for_key(candidate, sha);
                let dir = queue.job_dir(&id);
                if (!recover_interrupted_moves || candidate != kind)
                    && (cleanup::present(&dir.join(MOVE_JOURNAL))? || cleanup::present(&dir.join(MOVE_CONFLICT))?) {
                    return Err(Error::InvalidInput(
                        "an incomplete Move import exists for this recording; finish it in BroScribe or the CLI".into(),
                    ));
                }
                if candidate != kind {
                    match queue.get(&id) {
                        Ok(job) if job.claimable_state() || job.keeps_file() => {
                            return Err(Error::LibraryBusy("This file is already queued for another kind of import.".into()));
                        }
                        Ok(_) | Err(Error::NotFound(_)) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            queue.enqueue(tx, kind, sha, input.clone())
        })
    };
    let job = enqueue(check)?;
    let mut lease = queue.claim(env.lib, &job, env.probe)?;
    if lease.is_none() && queue.get(&job)?.state == JobState::Failed {
        enqueue(&|| Ok(()))?;
        lease = queue.claim(env.lib, &job, env.probe)?;
    }
    let lease = lease.ok_or_else(|| {
        Error::LibraryBusy(format!(
            "{} is being imported by another process",
            path.display()
        ))
    })?;
    if let Err(e) = lease.restart(env.lib, input.clone()) {
        let _ = lease.release(env.lib);
        return Err(e);
    }
    Ok(lease)
}

/// Finishes meeting `id`, saved by an earlier import of `sha` that did not
/// finalize it, under the import job of `sha`. A worker resume claims its
/// own job and keeps its attempts; a direct call enqueues the job (a new
/// one, or an explicit restart of a failed one).
fn finish_unfinished(
    env: &Env<'_>,
    path: &Path,
    sha: &str,
    id: &MeetingId,
    request: &Request<'_>,
    recover_interrupted_moves: bool,
) -> Result<ImportOutcome> {
    let queue = Queue::open(env.lib.root())?;
    // Probe the media before taking the library lock.
    let input = {
        let m = env.lib.load_meeting(id)?;
        import_input(
            env,
            path,
            sha,
            &ImportOptions {
                kind: m.import_kind,
                handling: m.recording.as_ref().map(|r| r.handling),
                language: m.languages.first().map(|l| l.lang.clone()),
                // A file-derived title is derived again, never stored as
                // the user's.
                title: m
                    .title
                    .clone()
                    .filter(|_| m.title_source == Some(TitleSource::User)),
                started_at: Some(m.started_at),
                started_at_guessed: !m.started_at_known,
                participants: m.participants.clone(),
                auto_language: false,
                setup_session: None,
            },
            request.folder(),
        )?
    };
    let lease = match request {
        Request::Resume(job, _) => {
            if job.key != sha {
                return Err(Error::InvalidInput(format!(
                    "{} changed since it was queued; import it again",
                    path.display()
                )));
            }
            let lease = claim_to_resume(env, &queue, &job.id, path)?;
            // The record captured under the claim decides, not the listing.
            let checked = if lease.claimed_job().key == sha
                && validate_resumable(lease.claimed_job()).is_ok()
            {
                lease.set_input(env.lib, input)
            } else {
                Err(Error::InvalidInput(format!(
                    "{} changed since it was queued; import it again",
                    path.display()
                )))
            };
            if let Err(e) = checked {
                let _ = lease.release(env.lib);
                return Err(e);
            }
            lease
        }
        Request::Direct(_, _, check) => claim_direct(
            env,
            &queue,
            path,
            sha,
            &input,
            check,
            recover_interrupted_moves,
        )?,
    };
    let mut result = resume_import(env, &lease, path, id, false);
    match &mut result {
        Ok(outcome) => {
            lease.release(env.lib)?;
            let source = fsutil::stable_path(path);
            let kind = job_kind(outcome.import_kind);
            queue.warm_references_for(kind, env.probe);
            let cleaned = env.lib.write(|tx| {
                queue.remove_finished_preserving_report(tx, kind, env.probe, &[&source])
            })?;
            report_kept_job_folders(env, outcome, cleaned.kept);
        }
        Err(e) => {
            let _ = lease.fail(env.lib, e.to_string());
            let _ = lease.release(env.lib);
        }
    }
    result
}

fn report_kept_job_folders(
    env: &Env<'_>,
    outcome: &mut ImportOutcome,
    kept: Vec<broscribe_core::queue::KeptJobFolder>,
) {
    for item in &kept {
        if let Some(progress) = env.progress {
            progress.kept_audio(&item.path, &item.reason);
        }
    }
    outcome.kept_job_folders.extend(kept);
}

/// Finishes a meeting an earlier import saved but did not finalize: merge
/// (once), resolve, `done`, index and weak samples, under the job's lease.
/// Idempotent; resolves with the current profile's embedding model (a model
/// switch re-embeds centroids without touching `models.speaker_embedding`).
fn resume_import(
    env: &Env<'_>,
    lease: &LeaseHandle,
    path: &Path,
    id: &MeetingId,
    published_move: bool,
) -> Result<ImportOutcome> {
    env.say(format_args!(
        "{}: finishing the earlier import",
        path.display()
    ));
    let (publication, enrichment_allowed, use_configured_search) =
        lease.commit(env.lib, JobState::Done, |tx, _| {
            let model = env.config.profile.speaker_embedding.clone();
            let thresholds = env.thresholds(&model);
            let mut index = Index::open(tx.root())?;
            let current = tx.load_meeting(id)?;
            let finalized = current.processing.status == ProcessingStatus::Done;
            if finalized && published_move {
                // The journal proves this move already finished identity and sample work.
                index.upsert_meeting(tx, &current)?;
            } else {
                finish_meeting(
                    tx,
                    &mut index,
                    id,
                    &model,
                    thresholds.as_ref(),
                    env.config.readers.speaker_activity_mode(),
                )?;
            }
            let publication = crate::vectors::indexed_publication(tx, &index, id)?;
            // A recovery that found an already-final transcript can repair the
            // index. Retention needs the original publication from its journal.
            let publication = if finalized {
                publication.map(TranscriptRevision::search_only)
            } else {
                publication
            };
            // A retry can publish for the first time, regardless of how
            // the audio was stored. Move recovery uses its own local-only
            // follow-up and never takes the retry's Search selection.
            Ok((
                publication,
                !finalized && current.import_kind.is_meeting(),
                !finalized,
            ))
        })?;
    let saved = env.lib.load_meeting(id)?;
    env.say(format_args!("{}: imported as {}", path.display(), saved.id));
    Ok(ImportOutcome {
        already_exists: false,
        publication,
        enrichment_allowed,
        use_configured_search,
        ..ImportOutcome::existing(&saved, path)
    })
}

#[allow(clippy::too_many_arguments)]
fn run_import(
    env: &Env<'_>,
    analysis: ImportAnalysis<'_, '_>,
    lease: &LeaseHandle,
    path: &Path,
    sha: &str,
    bytes: u64,
    handling: Handling,
    opts: &ImportOptions,
    known: &mut KnownMeetings,
    checked: &mut CheckedFiles,
) -> Result<ImportOutcome> {
    let started = Instant::now();
    let ext = audio_ext(path);
    let job_dir = lease.job_dir();
    let stage = || -> Result<_> {
        let journal = if handling == Handling::Move {
            stage_move(env, lease, path, sha, bytes, &ext)?
        } else {
            None
        };
        // Managed audio stays in place even when Move or Reference was requested.
        let effective = match handling {
            Handling::Move if journal.is_none() => Handling::Copy,
            Handling::Reference if env.lib.is_managed_media(path)? => Handling::Copy,
            _ => handling,
        };
        let copied = stage_audio(env.lib, lease, path, effective, &ext)?;
        if let Some(copy) = &copied {
            copy.verify(path, sha, bytes)?;
        }
        Ok((journal, copied, effective))
    };
    // Analyze a new import before taking ownership. For an existing
    // transcript, compute voice embeddings from the audio we will publish.
    let (mut meeting, staged) = match analysis {
        ImportAnalysis::Compute(models) => {
            let meeting = prepared::compute(env, models, path, opts)?;
            (meeting, stage()?)
        }
        ImportAnalysis::Prepared(provider, transcript) => {
            let (journal, copied, effective) = stage()?;
            let audio = copied
                .as_ref()
                .map(|copy| copy.path.as_path())
                .or_else(|| journal.as_ref().map(|j| j.staged.as_path()))
                .unwrap_or(path);
            let meeting = transcript.finish(env, provider, audio, opts)?;
            (meeting, (journal, copied, effective))
        }
    };
    let (mut journal, copied, effective) = staged;
    let copied_from_managed_storage = handling != effective;
    let handling = effective;
    // A copy was compared with `sha`; a file left in place is compared here.
    if handling == Handling::Reference {
        checked.check(path, sha, bytes)?;
    }
    let model = meeting.models.speaker_embedding.clone().unwrap_or_default();
    meeting.processing = Processing {
        status: ProcessingStatus::Analyzed,
        duration_ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        ..Processing::default()
    };
    let mut saved_recording = recording(path, sha, bytes, handling, &ext);
    if copied_from_managed_storage {
        saved_recording.original_path = None;
    }
    meeting.recording = Some(saved_recording);

    let mut prepared_move = journal
        .as_ref()
        .map(|j| {
            let identity = j.staged_identity.expect("verified move identity");
            let mark = j.source_mark.as_ref().expect("verified move mark");
            let file = open_named_audio(&j.staged, identity)?;
            prepare_audio(&job_dir, &j.staged, identity, file, (sha, bytes), mark)
        })
        .transpose()?;
    let mut prepared_copy = copied.as_ref().map(StagedAudio::prepare).transpose()?;
    let thresholds = env.thresholds(&model);
    let id = meeting.id.clone();
    // A move stays unfinished in the queue until the original is gone.
    let state = if journal.is_some() {
        JobState::Running
    } else {
        JobState::Done
    };
    let finished = lease.commit(env.lib, state, |tx, _| {
        // Another process may have imported the same file meanwhile.
        if let Some((data_dir, session)) = &opts.setup_session
            && broscribe_core::config::Config::load(data_dir)?
                .setup
                .voice_session
                .as_ref()
                != Some(session)
        {
            return Err(Error::InvalidInput("setup session superseded".into()));
        }
        if let Some(m) = known.find_by_sha(tx.library(), sha, bytes)? {
            return Ok(Err(m));
        }
        tx.clear_missing_participant_links(&mut meeting.participants)?;
        let dir = tx.create_meeting_dir(&meeting)?;
        let dest = dir.join(format!("audio.{ext}"));
        if let Some(j) = journal.as_mut() {
            j.dest = Some(dest.clone());
            j.write(env.lib.root(), &job_dir)?;
            let prepared = prepared_move.as_mut().expect("prepared move audio");
            if prepared.publish(&dest)?.is_none() {
                return Err(Error::AlreadyExists(dest.display().to_string()));
            }
        }
        if let (Some(copy), Some(prepared)) = (&copied, prepared_copy.as_mut()) {
            copy.place_prepared(prepared, &dir, &ext)?;
        }
        list_import(
            tx.root(),
            &id,
            &job_dir,
            (journal.is_some() || copied.is_some()).then_some(dest),
            copied
                .as_ref()
                .and_then(StagedAudio::mark)
                .or_else(|| journal.as_ref().and_then(|j| j.source_mark.as_ref())),
        )?;
        if let Some(j) = &journal {
            remove_owned_staging(tx.root(), &job_dir, j);
            move_failpoint(MoveStep::Placed)?;
        }
        tx.save_meeting(&meeting)?;
        crate::batch::failpoint(crate::batch::FailPoint::ImportAfterSave)?;
        let mut index = Index::open(tx.root())?;
        finish_meeting(
            tx,
            &mut index,
            &id,
            &model,
            thresholds.as_ref(),
            env.config.readers.speaker_activity_mode(),
        )?;
        let publication = crate::vectors::indexed_publication(tx, &index, &id)?;
        if let Some(j) = journal.as_mut() {
            j.state = MoveState::Committed;
            j.publication = publication.clone();
            j.write(env.lib.root(), &job_dir)?;
        }
        Ok(Ok(publication))
    });
    // Release any unconsumed scratch before rollback or kept-stage reporting.
    drop(prepared_move);
    drop(prepared_copy);
    // On an error this attempt's own copy goes (dropping it removes only its
    // sealed file); a moved file is the user's only copy and is left to the
    // move's settlement.
    let finished = finished?;
    let saved = env.lib.load_meeting(match &finished {
        Ok(_) => &id,
        Err(existing) => &existing.id,
    })?;
    if finished.is_err() {
        // Already in the library: the caller's file is never deleted.
        match &journal {
            Some(j) => {
                let kept = lease.commit(env.lib, JobState::Running, |_, _| {
                    rollback_move(env, j, &job_dir)
                })?;
                if let Some(kept) = kept {
                    return Err(Error::AlreadyExists(duplicate_conflict_message(
                        &j.source, &kept, &saved.id,
                    )));
                }
            }
            // Dropping this attempt's copy removes only its sealed file.
            None => drop(copied),
        }
        report_kept_stages(env, lease, "Finished importing a recording.")?;
        return Ok(ImportOutcome::existing(&saved, path));
    }
    let source_kept = if let Some(j) = journal.as_mut() {
        move_failpoint(MoveStep::Committed)?;
        let verified = verify_finish_inputs(env, j)?;
        // Only this attempt may settle its original.
        lease.commit(env.lib, JobState::Done, |_, _| {
            finish_source(env, j, &job_dir, Some(&verified))
        })?
    } else {
        false
    };
    drop(copied);
    report_kept_stages(env, lease, "Finished importing a recording.")?;
    env.say(format_args!("{}: imported as {}", path.display(), saved.id));
    Ok(ImportOutcome {
        already_exists: false,
        publication: finished.ok().flatten(),
        enrichment_allowed: saved.import_kind.is_meeting(),
        use_configured_search: true,
        copied_from_managed_storage: copied_from_managed_storage || source_kept,
        ..ImportOutcome::existing(&saved, path)
    })
}

/// Model IDs of the active profile (the embedding model as loaded).
pub(crate) fn models_used(env: &Env<'_>, embedding_model: &str, asr: bool) -> ModelsUsed {
    let p = &env.config.profile;
    ModelsUsed {
        vad: asr.then(|| p.vad.clone()),
        asr: asr.then(|| p.asr.clone()),
        diarization: Some(p.diarization.clone()),
        speaker_embedding: Some(embedding_model.to_owned()),
    }
}

pub(crate) fn recording(
    path: &Path,
    sha: &str,
    bytes: u64,
    handling: Handling,
    ext: &str,
) -> Recording {
    Recording {
        state: RecordingState::Available,
        handling,
        path: match handling {
            Handling::Reference => path.to_owned(),
            _ => PathBuf::from(format!("audio.{ext}")),
        },
        original_path: Some(path.to_owned()),
        sha256: sha.to_owned(),
        bytes,
        source_sha256: None,
        sources: Vec::new(),
        retention_override: None,
        delete_after: None,
    }
}

/// Where the lease holder's attempt stages its audio in the job folder:
/// `audio.<lease token>.<ext>`. Each attempt owns its own file, so a holder
/// that lost the job can never overwrite or remove the file of the attempt
/// that took it over (or the other way round).
pub(crate) fn staged_audio_path(lease: &LeaseHandle, ext: &str) -> PathBuf {
    cleanup::JobArtifact::audio_path(&lease.job_dir(), lease.token(), ext)
}

/// Copies into this attempt's staging path without replacing a restored
/// file. The stage is sealed with what its own handle holds and keeps that
/// handle, so verification, publication and removal all act on the file
/// this call created, never on whatever the path names later.
pub(crate) fn stage_audio(
    lib: &Library,
    lease: &LeaseHandle,
    path: &Path,
    handling: Handling,
    ext: &str,
) -> Result<Option<StagedAudio>> {
    if handling != Handling::Copy {
        return Ok(None);
    }
    lease.clear_killed_stages(lib)?;
    let stage = StagedAudio::reserve(lib, lease, ext)?;
    let mut source = File::open(path).map_err(|e| Error::io_at(path, e))?;
    let mut dest = stage.create(lib, lease)?;
    let mut copy = || -> std::io::Result<()> {
        std::io::copy(&mut source, &mut dest)?;
        broscribe_core::fsutil::sync_file(&dest)
    };
    if let Err(error) = copy() {
        // A partial copy this call created goes again, matched by the
        // mark of what its own handle holds; anything else stays.
        stage.discard(lib, lease, dest);
        return Err(Error::io_at(&stage.path, error));
    }
    stage.seal(lib, lease, dest)?;
    Ok(Some(stage))
}

/// One attempt's scratch output. A crash before sealing leaves a reservation
/// (with the created file's identity once it exists) for a later attempt to
/// clear or report. After sealing, removal must match both the identity and
/// the content mark taken through the writer's own handle.
#[derive(Debug)]
pub(crate) struct StagedAudio {
    pub(crate) path: PathBuf,
    sealed: std::sync::OnceLock<Sealed>,
}

#[derive(Debug)]
struct Sealed {
    file: File,
    identity: cleanup::FileIdentity,
    mark: Mark,
    digest: (String, u64),
}

impl StagedAudio {
    pub(crate) fn reserve(lib: &Library, lease: &LeaseHandle, ext: &str) -> Result<Self> {
        let path = staged_audio_path(lease, ext);
        lease.reserve_stage(lib, &path)?;
        Ok(Self {
            path,
            sealed: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn for_encoder(
        lib: &Library,
        lease: &LeaseHandle,
        encoder: &dyn broscribe_platform::AudioEncoder,
    ) -> Result<Self> {
        Self::for_encoder_with(lib, lease, encoder, true)
    }

    pub(crate) fn for_encoder_preserving_private(
        lib: &Library,
        lease: &LeaseHandle,
        encoder: &dyn broscribe_platform::AudioEncoder,
    ) -> Result<Self> {
        Self::for_encoder_with(lib, lease, encoder, false)
    }

    fn for_encoder_with(
        lib: &Library,
        lease: &LeaseHandle,
        encoder: &dyn broscribe_platform::AudioEncoder,
        clear_private: bool,
    ) -> Result<Self> {
        if clear_private {
            lease.clear_killed_stages(lib)?;
        } else {
            lease.clear_killed_non_private_stages(lib)?;
        }
        let extension = encoder.extension();
        let existing_owned = Queue::open(lib.root())
            .and_then(|q| q.get(lease.id()))
            .map(|job| job.owned_files)
            .unwrap_or_default();
        for slot in 1.. {
            let ext = if slot == 1 {
                extension.to_owned()
            } else {
                format!("{slot}.{extension}")
            };
            let candidate = staged_audio_path(lease, &ext);
            let private_name = format!(
                "{}{}",
                cleanup::JobArtifact::PRIVATE_OUTPUT_PREFIX,
                candidate
                    .file_name()
                    .expect("stage file name")
                    .to_string_lossy()
            );
            if existing_owned.contains_key(&private_name)
                || cleanup::present(&candidate.with_file_name(&private_name))?
            {
                continue;
            }
            let reserved = Self::reserve(lib, lease, &ext);
            if !matches!(reserved, Err(Error::AlreadyExists(_))) {
                return reserved;
            }
        }
        unreachable!()
    }

    /// Creates the reserved stage exclusively, owner-only, and records its
    /// identity with the reservation before anything is written into it.
    fn create(&self, lib: &Library, lease: &LeaseHandle) -> Result<File> {
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let file = opts
            .open(&self.path)
            .map_err(|e| Error::io_at(&self.path, e))?;
        let recorded = cleanup::FileIdentity::from_file(&file)
            .map_err(|e| Error::io_at(&self.path, e))
            .and_then(|identity| lease.created_stage(lib, &self.path, identity));
        if let Err(error) = recorded {
            self.discard(lib, lease, file);
            return Err(error);
        }
        Ok(file)
    }

    /// Removes an unsealed file this attempt created, by the mark of what
    /// `file` (its creating handle) holds; then forgets the reservation.
    fn discard(&self, lib: &Library, lease: &LeaseHandle, mut file: File) {
        if let Ok(mark) = ledger::handle_mark(&self.path, &mut file)
            && let Ok(identity) = cleanup::FileIdentity::from_file(&file)
            && let Some(dir) = self.path.parent()
            && let Ok(Some(store)) = cleanup::StoreRoot::open(dir)
            && store.remove_owned_file(&self.path, &mark, identity).is_ok()
        {
            let _ = lease.drop_stage(lib, &self.path);
        }
    }

    /// Binds the stage to `file`, the handle that wrote it: its identity and
    /// the mark of what it holds.
    pub(crate) fn seal(&self, lib: &Library, lease: &LeaseHandle, mut file: File) -> Result<()> {
        let identity =
            cleanup::FileIdentity::from_file(&file).map_err(|e| Error::io_at(&self.path, e))?;
        let mark = ledger::full_handle_mark(&self.path, &mut file)?;
        file.rewind().map_err(|e| Error::io_at(&self.path, e))?;
        let digest = hash_audio(&mut file, &self.path)?;
        let sealed = self.sealed.get_or_init(|| Sealed {
            file,
            identity,
            mark,
            digest,
        });
        fsutil::sync_dir(self.path.parent().expect("stage parent"))?;
        lease.finish_stage(lib, &self.path, sealed.mark.clone())
    }

    /// Lets `encode` write this attempt's output into a fresh private folder
    /// beside the stage (reserved first, created exclusively, owner-only), so
    /// an encoder that refuses an existing file still writes where nothing
    /// else does. The output is then opened once; its identity and mark come
    /// from that handle, and that very file becomes the stage.
    pub(crate) fn encode<R>(
        &self,
        lib: &Library,
        lease: &LeaseHandle,
        encode: impl FnOnce(&Path) -> Result<R>,
    ) -> Result<R> {
        self.encode_with(lib, lease, false, encode)
    }

    /// Like [`Self::encode`], but preserves the proven private output if
    /// staging hits `AlreadyExists` (for recordings whose private output may
    /// still be the only intact encoded copy until full publication succeeds).
    pub(crate) fn encode_preserving_private<R>(
        &self,
        lib: &Library,
        lease: &LeaseHandle,
        encode: impl FnOnce(&Path) -> Result<R>,
    ) -> Result<R> {
        self.encode_with(lib, lease, true, encode)
    }

    fn encode_with<R>(
        &self,
        lib: &Library,
        lease: &LeaseHandle,
        preserve_private_on_collision: bool,
        encode: impl FnOnce(&Path) -> Result<R>,
    ) -> Result<R> {
        let name = self.path.file_name().expect("stage name");
        let private = self.path.with_file_name(format!(
            "{}{}",
            cleanup::JobArtifact::PRIVATE_OUTPUT_PREFIX,
            name.to_string_lossy()
        ));
        lease.reserve_stage(lib, &private)?;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut folder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            folder.mode(0o700);
        }
        folder
            .create(&private)
            .map_err(|e| Error::io_at(&private, e))?;
        let private_expected_id = match cleanup::FileIdentity::from_dir(&private)
            .map_err(|e| Error::io_at(&private, e))
            .and_then(|identity| {
                lease
                    .created_stage(lib, &private, identity)
                    .map(|()| identity)
            }) {
            Ok(identity) => identity,
            Err(error) => {
                let _ = fs::remove_dir(&private);
                let _ = lease.drop_stage(lib, &private);
                return Err(error);
            }
        };
        let out = private.join(name);
        let recorder = lease.stage_recorder();
        let lib_for_obs = lib.clone();
        let private_for_obs = private.clone();
        let expected_out = out.clone();
        let observed: std::sync::Arc<std::sync::Mutex<Option<(cleanup::FileIdentity, Mark)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed_for_obs = std::sync::Arc::clone(&observed);
        let _observe =
            broscribe_core::fsutil::observe_published_output(move |published, identity, mark| {
                if published == expected_out {
                    recorder.record_private_output(
                        &lib_for_obs,
                        &private_for_obs,
                        published,
                        identity,
                        mark.clone(),
                    )?;
                    if let Ok(mut slot) = observed_for_obs.lock() {
                        *slot = Some((identity, mark));
                    }
                }
                Ok(())
            });
        let result = encode(&out).and_then(|value| {
            let proof = observed.lock().ok().and_then(|mut slot| slot.take());
            self.adopt(
                lib,
                lease,
                &out,
                private_expected_id,
                proof,
                preserve_private_on_collision,
            )
            .map(|()| value)
        });
        drop(_observe);
        // The folder goes only once empty and still our original folder:
        // `remove_dir` never takes a child.
        if fs::symlink_metadata(&private)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false)
            && cleanup::FileIdentity::from_dir(&private).ok() == Some(private_expected_id)
            && fs::remove_dir(&private).is_ok()
        {
            let _ = lease.drop_stage(lib, &private);
        }
        result
    }

    /// Makes the encoder's output at `out` this stage, through one handle,
    /// requiring a prior observed publication proof (`FileIdentity` +
    /// `Mark::FullFile`) before staging or unlinking. Any missing proof or
    /// divergence preserves `out` in place and returns an error. On import
    /// (`!preserve_private_on_collision`), if staging fails specifically with
    /// `AlreadyExists` (a pre-existing/restored file occupies `self.path`), the
    /// verified encoder output is still removed by identity and full-file mark
    /// without ever masking `AlreadyExists`; on recording (`preserve_private_on_collision`)
    /// or any other staging error, `out` stays untouched.
    fn adopt(
        &self,
        lib: &Library,
        lease: &LeaseHandle,
        out: &Path,
        private_expected_id: cleanup::FileIdentity,
        observed_proof: Option<(cleanup::FileIdentity, Mark)>,
        preserve_private_on_collision: bool,
    ) -> Result<()> {
        let Some((expected_id, expected_mark)) = observed_proof else {
            return Err(Error::InvalidInput(format!(
                "{} has no encoder publication proof; it stays in place",
                out.display()
            )));
        };
        let private = out.parent().expect("private output folder");
        let private_meta = fs::symlink_metadata(private).map_err(|e| Error::io_at(private, e))?;
        if !private_meta.file_type().is_dir() {
            return Err(Error::InvalidInput(format!(
                "{} is not a folder",
                private.display()
            )));
        }
        let private_id =
            cleanup::FileIdentity::from_dir(private).map_err(|e| Error::io_at(private, e))?;
        if private_id != private_expected_id {
            return Err(Error::InvalidInput(format!(
                "{} changed during encoding; it stays in place",
                private.display()
            )));
        }
        let io = |e| Error::io_at(out, e);
        let meta = fs::symlink_metadata(out).map_err(io)?;
        if !meta.file_type().is_file() {
            return Err(Error::InvalidInput(format!(
                "{} is not a file",
                out.display()
            )));
        }
        let mut opened = File::open(out).map_err(io)?;
        if !opened.metadata().map_err(io)?.is_file() {
            return Err(Error::InvalidInput(format!(
                "{} is not a file",
                out.display()
            )));
        }
        let identity = cleanup::FileIdentity::from_file(&opened).map_err(io)?;
        if !expected_mark.is_full_file() || !identity.matches_persisted(expected_id, private_id) {
            return Err(Error::InvalidInput(format!(
                "{} changed after publication; it stays in place",
                out.display()
            )));
        }
        let actual_mark = ledger::full_handle_mark(out, &mut opened)?;
        if actual_mark != expected_mark {
            return Err(Error::InvalidInput(format!(
                "{} changed after publication; it stays in place",
                out.display()
            )));
        }
        let mark = expected_mark;
        let staged = self.stage_from(lib, lease, out, opened, identity);
        match &staged {
            Ok(()) => {
                if fs::symlink_metadata(private)
                    .map(|m| m.file_type().is_dir())
                    .unwrap_or(false)
                    && cleanup::FileIdentity::from_dir(private).ok() == Some(private_expected_id)
                    && let Some(store) = cleanup::StoreRoot::open(private)?
                {
                    store.remove_owned_file(out, &mark, identity)?;
                }
            }
            Err(Error::AlreadyExists(_)) if !preserve_private_on_collision => {
                if fs::symlink_metadata(private)
                    .map(|m| m.file_type().is_dir())
                    .unwrap_or(false)
                    && cleanup::FileIdentity::from_dir(private).ok() == Some(private_expected_id)
                    && let Ok(Some(store)) = cleanup::StoreRoot::open(private)
                {
                    let _ = store.remove_owned_file(out, &mark, identity);
                }
            }
            Err(_) => {}
        }
        staged
    }

    fn stage_from(
        &self,
        lib: &Library,
        lease: &LeaseHandle,
        out: &Path,
        mut opened: File,
        identity: cleanup::FileIdentity,
    ) -> Result<()> {
        lease.created_stage(lib, &self.path, identity)?;
        match fs::hard_link(out, &self.path) {
            Ok(()) => {
                let linked = File::open(&self.path)
                    .and_then(|f| cleanup::FileIdentity::from_file(&f))
                    .ok();
                if linked != Some(identity) {
                    return Err(Error::InvalidInput(format!(
                        "{} changed before it was staged; it stays in place",
                        out.display()
                    )));
                }
                self.seal(lib, lease, opened)
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                Err(Error::AlreadyExists(self.path.display().to_string()))
            }
            // No hard links here: copy from the output's own handle.
            Err(_) => {
                let mut dest = self.create(lib, lease)?;
                let copied = opened
                    .rewind()
                    .and_then(|()| std::io::copy(&mut opened, &mut dest))
                    .and_then(|_| broscribe_core::fsutil::sync_file(&dest));
                if let Err(error) = copied {
                    self.discard(lib, lease, dest);
                    return Err(Error::io_at(&self.path, error));
                }
                self.seal(lib, lease, dest)
            }
        }
    }

    fn sealed(&self) -> Result<&Sealed> {
        self.sealed
            .get()
            .ok_or_else(|| Error::Internal(format!("{} is not sealed", self.path.display())))
    }

    pub(crate) fn mark(&self) -> Option<&Mark> {
        self.sealed.get().map(|sealed| &sealed.mark)
    }

    /// SHA-256 and length of the bytes sealed through the stage's own handle.
    pub(crate) fn sha256(&self) -> Result<(String, u64)> {
        Ok(self.sealed()?.digest.clone())
    }

    /// Checks that the stage holds `sha`/`bytes` (what was analysed); a
    /// stage that differs is never published (dropping it removes it).
    pub(crate) fn verify(&self, source: &Path, sha: &str, bytes: u64) -> Result<()> {
        if self.sha256().is_ok_and(|(got, n)| got == sha && n == bytes) {
            return Ok(());
        }
        Err(Error::Internal(format!(
            "the copy of {} does not match what was analysed; import it again",
            source.display()
        )))
    }

    /// Copies and verifies the sealed handle into exclusive scratch outside the library lock.
    pub(crate) fn prepare(&self) -> Result<PreparedAudio> {
        let sealed = self.sealed()?;
        let from = sealed
            .file
            .try_clone()
            .map_err(|e| Error::io_at(&self.path, e))?;
        let dir = self.path.parent().expect("stage parent");
        prepare_audio(
            dir,
            &self.path,
            sealed.identity,
            from,
            (&sealed.digest.0, sealed.digest.1),
            &sealed.mark,
        )
    }

    /// Publishes verified bytes from the sealed handle. `false` when `dst` is taken.
    #[cfg(test)]
    pub(crate) fn publish(&self, dst: &Path) -> Result<bool> {
        Ok(self.prepare()?.publish(dst)?.is_some())
    }

    /// Publishes a previously prepared copy as `audio.<ext>` in `dir`, then removes the stage.
    pub(crate) fn place_prepared(
        &self,
        prepared: &mut PreparedAudio,
        dir: &Path,
        ext: &str,
    ) -> Result<()> {
        let dst = dir.join(format!("audio.{ext}"));
        if prepared.publish(&dst)?.is_none() {
            return Err(Error::AlreadyExists(dst.display().to_string()));
        }
        self.remove();
        Ok(())
    }

    /// Publishes the stage as `audio.<ext>` in `dir`, then removes the
    /// stage's own name.
    #[cfg(test)]
    pub(crate) fn place(&self, dir: &Path, ext: &str) -> Result<()> {
        let mut prepared = self.prepare()?;
        self.place_prepared(&mut prepared, dir, ext)
    }

    /// Removes the stage's name only while it still names the sealed file
    /// and holds its mark; anything else stays.
    fn remove(&self) {
        if let Some(sealed) = self.sealed.get()
            && let Some(dir) = self.path.parent()
            && let Ok(Some(store)) = cleanup::StoreRoot::open(dir)
        {
            let _ = store.remove_owned_file(&self.path, &sealed.mark, sealed.identity);
        }
    }
}

impl Drop for StagedAudio {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Lists what an import created for meeting `id` in its ledger: its job
/// folder and the audio it placed in the meeting folder.
pub(crate) fn list_import(
    root: &Path,
    id: &MeetingId,
    job_dir: &Path,
    audio: Option<PathBuf>,
    staged: Option<&Mark>,
) -> Result<()> {
    use broscribe_core::ledger::{Kind, Owner, Store};
    let store = Store::library(root);
    let owner = Owner::Meeting(id.clone());
    // Published from a sealed stage: listed with the mark its handle took.
    match (audio, staged) {
        (Some(audio), Some(mark)) => {
            store.record_mark(&owner, &audio, Kind::Recording, mark.clone())?;
        }
        (Some(audio), None) => store.record(&owner, &audio, Kind::Recording)?,
        (None, _) => {}
    }
    store.record(&owner, job_dir, Kind::Job)
}

fn open_named_audio(path: &Path, identity: cleanup::FileIdentity) -> Result<File> {
    if cleanup::regular_file(path)?
        && let Ok(file) = File::open(path)
        && cleanup::FileIdentity::from_file(&file).ok() == Some(identity)
    {
        return Ok(file);
    }
    Err(Error::InvalidInput(format!(
        "{} changed before it was saved; it stays in place",
        path.display()
    )))
}

/// Verified audio scratch prepared outside the library write lock.
pub(crate) struct PreparedAudio {
    source_path: PathBuf,
    source_identity: cleanup::FileIdentity,
    file: cleanup::PreparedFile,
}

impl PreparedAudio {
    /// Re-checks source identity and scratch identity+mark, then publishes at `dst`,
    /// returning the published file's OS identity when placed (or `None` if `dst` is taken).
    pub(crate) fn publish(&mut self, dst: &Path) -> Result<Option<cleanup::FileIdentity>> {
        open_named_audio(&self.source_path, self.source_identity)?;
        if cleanup::present(dst)? {
            return Ok(None);
        }
        let dir = dst.parent().expect("audio destination directory");
        let store = cleanup::StoreRoot::open(dir)?
            .ok_or_else(|| Error::NotFound(dir.display().to_string()))?;
        self.file.publish(&store, dst)
    }
}

/// Copies and verifies a sealed handle into exclusive scratch outside the library lock.
fn prepare_audio(
    scratch_dir: &Path,
    source_path: &Path,
    source_identity: cleanup::FileIdentity,
    mut from: File,
    (sha, bytes): (&str, u64),
    expected_mark: &Mark,
) -> Result<PreparedAudio> {
    assert_library_lock_free()?;
    open_named_audio(source_path, source_identity)?;
    let store = cleanup::StoreRoot::open(scratch_dir)?
        .ok_or_else(|| Error::NotFound(scratch_dir.display().to_string()))?;
    let io = |e| Error::io_at(source_path, e);
    let file = store.prepare_verified_file(source_path, |file| {
        from.rewind().map_err(io)?;
        std::io::copy(&mut from, file).map_err(io)?;
        file.set_modified(from.metadata().and_then(|m| m.modified()).map_err(io)?)
            .map_err(io)?;
        file.rewind().map_err(io)?;
        let (got, n) = hash_audio(file, source_path)?;
        let mark = if expected_mark.is_full_file() {
            ledger::full_handle_mark(source_path, file)?
        } else {
            ledger::handle_mark(source_path, file)?
        };
        if got != sha || n != bytes || &mark != expected_mark {
            return Err(Error::InvalidInput(format!(
                "the audio for {} changed before it was saved",
                source_path.display()
            )));
        }
        Ok(mark)
    })?;
    Ok(PreparedAudio {
        source_path: source_path.to_owned(),
        source_identity,
        file,
    })
}

/// Move journal files of an import job's folder; defined in core so the
/// queue and meeting deletion recognise a folder holding the only copy.
pub use broscribe_core::queue::{MOVE_CONFLICT, MOVE_JOURNAL};

/// Progress of a move; each state is written before the next step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveState {
    /// Nothing moved yet.
    Planned,
    /// Copied into the job folder (cross-volume), not verified yet.
    Copied,
    /// The job folder holds the verified file (renamed or copied).
    Verified,
    /// The meeting is published and owns the file.
    Committed,
    /// The original is gone (or kept because it changed).
    SourceRemoved,
}

/// Physical file identity of a Move's original when the Move started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceIdentity {
    pub len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<std::time::SystemTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ino: Option<u64>,
}

impl SourceIdentity {
    fn read(path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path).map_err(|e| Error::io_at(path, e))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(Error::Schema("expected a regular file".into()));
        }
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt as _;
            (Some(meta.dev()), Some(meta.ino()))
        };
        #[cfg(not(unix))]
        let (dev, ino) = (None, None);
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            dev,
            ino,
        })
    }
}

/// `move.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MoveJournal {
    /// The original, canonical path.
    pub source: PathBuf,
    /// The file inside the job folder. Stored relative to the job folder
    /// (moving the library keeps it), absolute in memory ([`Self::load`]).
    pub staged: PathBuf,
    /// Its place in the meeting folder; written inside the commit before
    /// the file goes there. Stored relative to the library folder (moving
    /// the library keeps it), absolute in memory ([`Self::load`]); earlier
    /// builds stored it absolute, which is read as is.
    #[serde(default)]
    pub dest: Option<PathBuf>,
    pub sha256: String,
    pub bytes: u64,
    /// Renamed on the same volume (no copy left at the source).
    #[serde(default)]
    pub renamed: bool,
    pub state: MoveState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<TranscriptRevision>,
    /// The original's modification time, restored if the move is undone by
    /// copying (a forward copy does not keep it on every platform).
    #[serde(default)]
    pub modified: Option<std::time::SystemTime>,
    /// Identity of the original when this version started the Move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<SourceIdentity>,
    /// File mark of the original when this version started the Move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mark: Option<broscribe_core::ledger::Mark>,
    /// Identity captured from the handle that supplied the staged bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_identity: Option<cleanup::FileIdentity>,
    /// The attempt that started this Move ([`Job::move_attempt`]); absent
    /// in journals of earlier builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
}

impl MoveJournal {
    /// Reads journal `name` ([`MOVE_JOURNAL`] or [`MOVE_CONFLICT`]) of
    /// `job_dir`, with the staged path resolved in that folder and the
    /// destination in the library folder `root`.
    pub fn load(root: &Path, job_dir: &Path, name: &str) -> Result<Self> {
        let mut j: Self = fsutil::read_json(&job_dir.join(name))?;
        j.staged = queue::in_job_dir(job_dir, std::mem::take(&mut j.staged));
        // Joining keeps an absolute path from an earlier build unchanged.
        j.dest = j.dest.map(|d| root.join(d));
        Ok(j)
    }

    fn write(&self, root: &Path, job_dir: &Path) -> Result<()> {
        let stored = Self {
            staged: queue::relative_to_job_dir(job_dir, &self.staged),
            dest: self.dest.as_ref().map(|d| {
                d.strip_prefix(root)
                    .map_or_else(|_| d.clone(), Path::to_owned)
            }),
            ..self.clone()
        };
        fsutil::write_json_atomic(&job_dir.join(MOVE_JOURNAL), &stored)
    }
}

/// A manifest/direct caller or worker must not attempt ordinary processing
/// over an interrupted move that recovery could not settle.
pub(crate) fn pending_move_recovery(queue: &Queue, id: &JobId) -> Result<Option<Error>> {
    let path = queue.job_dir(id).join(MOVE_JOURNAL);
    if !cleanup::present(&path).map_err(|e| move_inspection_failed(&path, e))? {
        return Ok(None);
    }
    let message = match queue.get(id) {
        Ok(job) => job.error,
        Err(Error::NotFound(_)) => None,
        Err(e) => return Err(move_inspection_failed(&path, e)),
    };
    Ok(Some(Error::Service {
        code: cleanup::CANNOT_INSPECT,
        message: message.unwrap_or_else(|| {
            format!(
                "The move recorded at {} is still pending. Try again after it has settled.",
                path.display()
            )
        }),
    }))
}

/// An interrupted move found by [`recover_moves`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MoveRecovery {
    /// Lets the worker retire the interrupted run even after cleanup
    /// removed its job folder.
    #[serde(skip)]
    pub(crate) job_id: JobId,
    pub source: PathBuf,
    /// The meeting that owns the imported audio after recovery.
    pub meeting_id: Option<MeetingId>,
    #[serde(skip)]
    pub publication: Option<TranscriptRevision>,
    #[serde(skip)]
    pub enrichment_allowed: bool,
    pub outcome: MoveOutcome,
    /// Recovery finished the import and left the original in managed storage.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub source_kept_in_managed_storage: bool,
    /// Where the moved audio was kept ([`MoveOutcome::Conflict`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept: Option<PathBuf>,
    /// The interrupted import was one file of a folder import (a batch),
    /// which never enriches on its own.
    pub folder: bool,
}

impl MoveRecovery {
    fn conflict_note(&self) -> Option<String> {
        self.kept
            .as_ref()
            .map(|kept| conflict_message(&self.source, kept))
    }
}

/// Where the moved audio of an unpublished move went, and what the user does.
fn conflict_message(source: &Path, kept: &Path) -> String {
    format!(
        "the move was interrupted before the meeting was saved and {} now holds another file, \
         so the imported audio was kept at {}; {MOVE_IT_OUT}",
        source.display(),
        kept.display()
    )
}

/// A moved file that turned out to be in the library already (meeting `id`)
/// and could not be put back.
fn duplicate_conflict_message(source: &Path, kept: &Path, id: &MeetingId) -> String {
    format!(
        "{} is already in the library as {id}, and it could not be put back because another \
         file now holds that path, so it was kept at {}; {MOVE_IT_OUT}",
        source.display(),
        kept.display()
    )
}

const MOVE_IT_OUT: &str = "move that file out of the library folder before importing it again";

/// Reads a conflict receipt only when it describes the Move admitted by this job.
fn conflict_receipt(root: &Path, job_dir: &Path, job: &Job) -> Result<Option<MoveJournal>> {
    let path = job_dir.join(MOVE_CONFLICT);
    if !cleanup::present(&path)? {
        return Ok(None);
    }
    if !cleanup::regular_file(&path)? {
        return Err(Error::AlreadyExists(format!(
            "{} could not be verified for this Move",
            path.display()
        )));
    }
    let j = MoveJournal::load(root, job_dir, MOVE_CONFLICT)?;
    check_job_move(job, job_dir, &j, &path)?;
    Ok(Some(j))
}

/// Invariant: recovery settles or retires a Move journal or receipt only when
/// it is this job's own Move: stamped by the attempt the job recorded as
/// moving, for the job's audio, staged in its folder. Anything else (restored
/// from another job or an earlier attempt) stays in place and is reported.
/// Journals of earlier builds carry no stamp; on a job that never recorded a
/// Move they fall back to the job's stored source (its stored handling may
/// be missing in jobs of earlier builds).
fn check_job_move(job: &Job, job_dir: &Path, j: &MoveJournal, path: &Path) -> Result<()> {
    let same_attempt = match (&j.attempt, &job.move_attempt) {
        (Some(journal), Some(job)) => journal == job,
        (None, None) => job.input["path"].as_str().map(Path::new) == Some(j.source.as_path()),
        _ => false,
    };
    let matches = same_attempt
        && j.sha256 == job.key
        && j.staged.strip_prefix(job_dir).is_ok_and(|rel| {
            rel.components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        })
        && job.keeps.as_ref().is_none_or(|kept| kept == &j.staged);
    if matches {
        return Ok(());
    }
    Err(Error::Service {
        code: cleanup::CANNOT_INSPECT,
        message: format!(
            "{} records a different Move than this import's, so it was left in place and \
             nothing was moved; move it out of the library folder to import this file again",
            path.display()
        ),
    })
}

/// Fails `lease` after a move, keeping the conflicted audio on the job when
/// there is one. A conflict that cannot be inspected fails without naming
/// the file: its journal stays in the folder and keeps protecting it.
fn fail_move(
    env: &Env<'_>,
    queue: &Queue,
    lease: &LeaseHandle,
    message: String,
    preserve_attempts: bool,
) -> Result<()> {
    let kept = queue
        .get(lease.id())
        .and_then(|job| conflict_receipt(env.lib.root(), &lease.job_dir(), &job))
        .and_then(|receipt| match receipt {
            Some(j) if cleanup::regular_file(&j.staged)? => Ok(Some(j.staged)),
            _ => Ok(None),
        });
    match kept {
        Ok(Some(kept)) => return lease.fail_keeping(env.lib, message, kept),
        Err(_) => return lease.defer_move_recovery(env.lib, message),
        Ok(None) => {}
    }
    if preserve_attempts {
        if cleanup::present_or_unknown(&lease.job_dir().join(MOVE_JOURNAL)) {
            return lease.defer_move_recovery(env.lib, message);
        }
        // Once the journal is gone, a prepared or exhausted import has no
        // work left. A clean rollback must not schedule another recovery.
        let job = lease.claimed_job();
        if job.is_prepared_import() || job.attempts >= MAX_ATTEMPTS {
            return lease.fail_terminal(env.lib, message);
        }
    }
    lease.fail(env.lib, message)
}

/// Why an import source the library owns is refused ([`refuse_library_source`]):
/// the advice without the source's or the library's path.
pub const LIBRARY_SOURCE_REFUSED: &str = "it is inside the library folder, in a folder the \
     library manages; move it out of the library folder before importing it";

/// Refuses an import source the library owns: anything in its internal
/// folders (`.queue/`, `.index/` and every other dot-folder, `people/`) or in
/// a meeting folder, such as audio a conflicted move kept. Importing it would
/// stage over, move or delete it. Other files under the library folder (an
/// inbox the user keeps there) import normally.
fn refuse_library_source(env: &Env<'_>, path: &Path) -> Result<()> {
    let Ok(source) = fs::canonicalize(path) else {
        return Ok(());
    };
    let root = fs::canonicalize(env.lib.root()).unwrap_or_else(|_| env.lib.root().to_owned());
    let Ok(rel) = source.strip_prefix(&root) else {
        return Ok(());
    };
    let internal = rel.components().next().is_some_and(|c| {
        let name = c.as_os_str().to_string_lossy();
        name.starts_with('.') || name == paths::PEOPLE_DIR
    });
    let in_meeting = source
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != root)
        .any(|dir| dir.join(paths::MEETING_JSON).is_file());
    if internal || in_meeting {
        // Neither path: the caller named the source, and the app shows a
        // refusal's words, which must not name the user's folders.
        return Err(Error::InvalidInput(LIBRARY_SOURCE_REFUSED.into()));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveOutcome {
    /// The meeting was published and recovery settled the original.
    Completed,
    /// The meeting was not published: the file is back at its original
    /// place (or the extra copy is gone) and the job is marked failed.
    RolledBack,
    /// The meeting was not published and another file now holds the
    /// original path: the moved audio stays in the job folder and the job is
    /// marked failed with a message naming it.
    Conflict,
}

/// Steps a simulated crash can stop at (tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MoveStep {
    /// Journal written, nothing moved.
    Planned,
    /// Renamed or copied, journal not updated.
    Transferred,
    /// Copy journaled, not verified.
    Copied,
    /// Verified, before the commit.
    Verified,
    /// Inside the commit: file in the meeting folder, no `meeting.json`.
    Placed,
    /// Meeting published, original still there.
    Committed,
    /// Original deleted, journal not updated.
    SourceDeleted,
}

#[cfg(test)]
thread_local! {
    pub(crate) static MOVE_FAIL_AT: std::cell::Cell<Option<MoveStep>> =
        const { std::cell::Cell::new(None) };
    /// Treat every move as cross-volume (copy, verify, delete).
    pub(crate) static FORCE_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MOVE_LINK_DENIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MOVE_STAGE_PERSIST_UNSUPPORTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static ASSERT_LOCK_FREE_ROOT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    /// Runs once just before a Move's original is unlinked.
    static BEFORE_SOURCE_UNLINK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

fn assert_library_lock_free() -> Result<()> {
    #[cfg(test)]
    if let Some(root) = ASSERT_LOCK_FREE_ROOT.with(|cell| cell.borrow().clone()) {
        broscribe_core::lock::LibraryLock::acquire(&root, std::time::Duration::ZERO).map_err(
            |_| Error::Internal("library lock held during large-file hash or copy".into()),
        )?;
    }
    Ok(())
}

fn move_failpoint(step: MoveStep) -> Result<()> {
    #[cfg(test)]
    if MOVE_FAIL_AT.get() == Some(step) {
        MOVE_FAIL_AT.set(None);
        return Err(Error::Internal(format!("failpoint {step:?}")));
    }
    let _ = step;
    Ok(())
}

fn is_move_failpoint(e: &Error) -> bool {
    matches!(e, Error::Internal(m) if m.starts_with("failpoint"))
}

fn force_copy() -> bool {
    #[cfg(test)]
    {
        FORCE_COPY.get()
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// `<path>.part`, for copies not yet complete.
fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn remove_owned_staging(root: &Path, job_dir: &Path, j: &MoveJournal) -> bool {
    let (Some(mark), Some(identity)) = (&j.source_mark, j.staged_identity) else {
        return false;
    };
    j.staged.parent() == Some(job_dir)
        && cleanup::StoreRoot::open(root)
            .ok()
            .flatten()
            .is_some_and(|root_store| {
                matches!(
                    root_store.recheck(job_dir, fs::Metadata::is_dir),
                    Ok(Some(_))
                ) && cleanup::StoreRoot::open(job_dir)
                    .ok()
                    .flatten()
                    .is_some_and(|job_store| {
                        job_store
                            .remove_owned_file(&j.staged, mark, identity)
                            .unwrap_or(false)
                    })
            })
}

/// Reports what earlier attempts of this job left in its folder that this
/// version cannot prove its own (a copy killed before its identity was
/// recorded, or replaced since), as record jobs and move recovery do.
pub(crate) fn report_kept_stages(env: &Env<'_>, lease: &LeaseHandle, words: &str) -> Result<()> {
    let job = Queue::open(env.lib.root())?.get(lease.id())?;
    let left = queue::unverified_staging(&job, &lease.job_dir())?;
    report_kept_audio(env, &left, words)
}

fn report_kept_audio(env: &Env<'_>, left: &[cleanup::LeftItem], words: &str) -> Result<()> {
    if left.is_empty() {
        return Ok(());
    }
    if let Some(progress) = env.progress {
        for item in left {
            progress.kept_audio(&item.path, &item.reason.words());
        }
    }
    broscribe_core::activity::CleanupReceipt::RecordingRecovery.publish(env.lib, words.into(), left)
}

fn report_move_left(
    env: &Env<'_>,
    j: &MoveJournal,
    mut left: Vec<cleanup::LeftItem>,
) -> Result<()> {
    // Current copies use exclusive scratch. A derived .part name is never
    // evidence that recovery owns the file that happens to be there.
    let path = part_path(&j.staged);
    if cleanup::present_or_unknown(&path) {
        left.push(cleanup::LeftItem {
            path,
            reason: cleanup::Left::Unlisted,
        });
    }
    report_kept_audio(env, &left, "Recovered an interrupted move.")
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// Journals the move, then brings the file into this attempt's staging path
/// ([`staged_audio_path`]): a verified transfer on the same volume, else a
/// synced copy verified against `sha`. The original stays in place in the
/// copy case.
///
/// Every journal write and the rename run under the library lock with the
/// lease checked ([`LeaseHandle::commit`]): a holder that lost the job never
/// journals over, nor moves the original away from, the attempt that took it
/// over. A journal (or conflict) another attempt left is never overwritten:
/// it is settled by recovery first. Full-file hashing and cross-volume copies
/// run outside the lock; under the lock we re-check identity and mark.
fn stage_move(
    env: &Env<'_>,
    lease: &LeaseHandle,
    source: &Path,
    sha: &str,
    bytes: u64,
    ext: &str,
) -> Result<Option<MoveJournal>> {
    let root = env.lib.root();
    let job_dir = lease.job_dir();
    let source_identity = SourceIdentity::read(source)?;
    let mut opened = File::open(source).map_err(|e| Error::io_at(source, e))?;
    let opened_identity = cleanup::FileIdentity::from_file(&opened).ok();
    assert_library_lock_free()?;
    let (got, n) = hash_audio(&mut opened, source)?;
    if got != sha || n != bytes {
        return Err(Error::InvalidInput(format!(
            "{} changed during analysis; it stays in place",
            source.display()
        )));
    }
    let source_mark = ledger::handle_mark(source, &mut opened)?;
    if SourceIdentity::read(source)? != source_identity {
        return Err(Error::InvalidInput(format!(
            "{} changed during analysis; it stays in place",
            source.display()
        )));
    }
    let mut j = MoveJournal {
        source: source.to_owned(),
        staged: staged_audio_path(lease, ext),
        dest: None,
        sha256: sha.to_owned(),
        bytes,
        renamed: false,
        state: MoveState::Planned,
        publication: None,
        modified: source_identity.modified,
        source_identity: Some(source_identity),
        source_mark: Some(source_mark),
        staged_identity: None,
        attempt: Some(lease.token().to_owned()),
    };
    lease.begin_move(env.lib)?;
    let renamed = lease.commit(env.lib, JobState::Running, |_, _| {
        // Check under the lease before writing a journal or placing into staging.
        if env.lib.is_managed_media(source)? {
            return Ok(None);
        }
        if cleanup::present_or_unknown(&j.staged) {
            return Err(Error::AlreadyExists(j.staged.display().to_string()));
        }
        let mut current = File::open(source).map_err(|e| Error::io_at(source, e))?;
        let current_identity = cleanup::FileIdentity::from_file(&current).ok();
        let current_mark = ledger::handle_mark(source, &mut current)?;
        if SourceIdentity::read(source).ok() != j.source_identity
            || current_identity != opened_identity
            || Some(&current_mark) != j.source_mark.as_ref()
        {
            return Err(Error::InvalidInput(format!(
                "{} changed during analysis; it stays in place",
                source.display()
            )));
        }
        j.write(root, &job_dir)?;
        move_failpoint(MoveStep::Planned)?;
        if force_copy() {
            return Ok(Some(false));
        }
        let Some(identity) = current_identity else {
            return Ok(Some(false));
        };
        let link = || {
            #[cfg(test)]
            if MOVE_LINK_DENIED.replace(false) {
                return Err(if cfg!(unix) {
                    std::io::Error::from_raw_os_error(1) // EPERM
                } else {
                    ErrorKind::PermissionDenied.into()
                });
            }
            fs::hard_link(source, &j.staged)
        };
        match link() {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let _ = remove_if_exists(&job_dir.join(MOVE_JOURNAL));
                return Err(Error::AlreadyExists(j.staged.display().to_string()));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::CrossesDevices
                        | ErrorKind::Unsupported
                        | ErrorKind::InvalidInput
                        | ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(Some(false));
            }
            Err(e) => return Err(Error::io_at(source, e)),
        }
        j.staged_identity = Some(identity);
        fsutil::sync_dir(&job_dir)?;
        j.write(root, &job_dir)?;
        let parent = source.parent().expect("move source parent");
        let store = cleanup::StoreRoot::open(parent)?
            .ok_or_else(|| Error::NotFound(parent.display().to_string()))?;
        if open_named_audio(&j.staged, identity).is_err()
            || SourceIdentity::read(source).ok() != j.source_identity
            || !store.remove_owned_file(
                source,
                j.source_mark.as_ref().expect("move source mark"),
                identity,
            )?
        {
            return Err(Error::Internal(format!(
                "{} changed during move staging; left in place",
                source.display()
            )));
        }
        fsutil::sync_dir(parent)?;
        move_failpoint(MoveStep::Transferred)?;
        j.renamed = true;
        j.state = MoveState::Verified;
        j.write(root, &job_dir)?;
        Ok(Some(true))
    })?;
    let Some(renamed) = renamed else {
        return Ok(None);
    };
    if !renamed {
        let staged = j.staged.clone();
        let store = cleanup::StoreRoot::open(&job_dir)?
            .ok_or_else(|| Error::NotFound(job_dir.display().to_string()))?;
        assert_library_lock_free()?;
        let mut prepared = store.prepare_verified_file(&staged, |file| {
            let io = |e| Error::io_at(&staged, e);
            let mut from = File::open(source).map_err(|e| Error::io_at(source, e))?;
            let meta = from.metadata().map_err(|e| Error::io_at(source, e))?;
            file.set_permissions(meta.permissions()).map_err(io)?;
            std::io::copy(&mut from, file).map_err(io)?;
            if let Ok(modified) = meta.modified() {
                file.set_modified(modified).map_err(io)?;
            }
            file.rewind().map_err(io)?;
            let mark = ledger::handle_mark(&staged, file)?;
            j.staged_identity = Some(cleanup::FileIdentity::from_file(file).map_err(io)?);
            lease.commit(env.lib, JobState::Running, |_, _| j.write(root, &job_dir))?;
            Ok(mark)
        })?;
        let published = {
            #[cfg(test)]
            let unsupported = MOVE_STAGE_PERSIST_UNSUPPORTED.replace(false);
            #[cfg(not(test))]
            let unsupported = false;
            if unsupported {
                prepared.publish_with(&store, &staged, |file, _| {
                    Err(tempfile::PersistError {
                        error: ErrorKind::Unsupported.into(),
                        file,
                    })
                })?
            } else {
                // A Move may copy the source's read-only attribute. Keep this
                // one-shot stage writable so it can be removed after commit.
                prepared.publish_with(&store, &staged, |file, path| file.persist_noclobber(path))?
            }
        };
        let Some(identity) = published else {
            return Err(Error::AlreadyExists(staged.display().to_string()));
        };
        if j.staged_identity != Some(identity) {
            j.staged_identity = Some(identity);
            if let Err(error) =
                lease.commit(env.lib, JobState::Running, |_, _| j.write(root, &job_dir))
            {
                remove_owned_staging(root, &job_dir, &j);
                return Err(error);
            }
        }
        move_failpoint(MoveStep::Transferred)?;
        let journaled = lease.commit(env.lib, JobState::Running, |_, _| {
            j.state = MoveState::Copied;
            j.write(root, &job_dir)
        });
        if let Err(error) = journaled {
            // This attempt's own copy; the original is still in place.
            remove_owned_staging(root, &job_dir, &j);
            return Err(error);
        }
        move_failpoint(MoveStep::Copied)?;
        assert_library_lock_free()?;
        let verified = file_sha256(&j.staged).is_ok_and(|(got, n)| got == sha && n == bytes);
        if !verified {
            // Its journal goes too, while this attempt still holds the job
            // and the journal is still the one naming its copy.
            let staged = j.staged.clone();
            let _ = lease.commit(env.lib, JobState::Running, |_, _| {
                match MoveJournal::load(root, &job_dir, MOVE_JOURNAL) {
                    Ok(current)
                        if current.staged == staged && remove_owned_staging(root, &job_dir, &j) =>
                    {
                        remove_if_exists(&job_dir.join(MOVE_JOURNAL))
                    }
                    _ => Ok(()),
                }
            });
            return Err(Error::Internal(format!(
                "the copy of {} does not match the original; it was left in place",
                source.display()
            )));
        }
        lease.commit(env.lib, JobState::Running, |_, _| {
            j.state = MoveState::Verified;
            j.write(root, &job_dir)
        })?;
    }
    move_failpoint(MoveStep::Verified)?;
    Ok(Some(j))
}

/// Whether `path` holds exactly this content (SHA-256 and size). An
/// inspection failure leaves the move journal pending.
fn holds_content(path: &Path, sha: &str, bytes: u64) -> Result<bool> {
    assert_library_lock_free()?;
    if !cleanup::regular_file(path).map_err(|e| move_inspection_failed(path, e))? {
        return Err(move_inspection_failed(
            path,
            Error::Schema("expected a regular file".into()),
        ));
    }
    let (got, n) = file_sha256(path).map_err(|e| move_inspection_failed(path, e))?;
    Ok(got == sha && n == bytes)
}

fn move_inspection_failed(path: &Path, cause: Error) -> Error {
    Error::Service {
        code: cleanup::CANNOT_INSPECT,
        message: format!(
            "{} could not be checked ({cause}); the move is not finished. Fix access to it \
                    and retry at the next import or worker start.",
            path.display()
        ),
    }
}

struct VerifiedFinish {
    dest: PathBuf,
    dest_version: cleanup::FileVersion,
    source_matches: bool,
}

/// The version of the regular file at `path` now.
fn current_version(path: &Path) -> Result<(File, cleanup::FileVersion)> {
    let fail = |e| move_inspection_failed(path, e);
    if !cleanup::regular_file(path).map_err(fail)? {
        return Err(fail(Error::Schema("expected a regular file".into())));
    }
    let f = File::open(path).map_err(|e| fail(Error::io_at(path, e)))?;
    let version = cleanup::FileVersion::from_file(&f).map_err(|e| fail(Error::io_at(path, e)))?;
    Ok((f, version))
}

fn dest_changed(dest: &Path) -> Error {
    move_inspection_failed(
        dest,
        Error::Schema("published move destination does not match the moved audio".into()),
    )
}

/// The version `dest` kept across a full read that matched the moved audio.
fn verified_dest_version(dest: &Path, sha: &str, bytes: u64) -> Result<cleanup::FileVersion> {
    for _ in 0..2 {
        let (mut f, version) = current_version(dest)?;
        let (got, n) = hash_audio(&mut f, dest).map_err(|e| move_inspection_failed(dest, e))?;
        let after = cleanup::FileVersion::from_file(&f)
            .map_err(|e| move_inspection_failed(dest, e.into()))?;
        if got != sha || n != bytes {
            break;
        }
        if after == version {
            return Ok(version);
        }
    }
    Err(dest_changed(dest))
}

fn verify_finish_inputs(env: &Env<'_>, j: &MoveJournal) -> Result<VerifiedFinish> {
    assert_library_lock_free()?;
    let dest = j.dest.as_deref().ok_or_else(|| {
        move_inspection_failed(
            &j.source,
            Error::Schema("published move has no destination".into()),
        )
    })?;
    let dest_version = verified_dest_version(dest, &j.sha256, j.bytes)?;
    let check_src = j.state != MoveState::SourceRemoved
        && !j.renamed
        && cleanup::present(&j.source).map_err(|e| move_inspection_failed(&j.source, e))?
        && !env
            .lib
            .is_managed_media(&j.source)
            .map_err(|e| move_inspection_failed(&j.source, e))?;
    Ok(VerifiedFinish {
        dest: dest.to_owned(),
        dest_version,
        source_matches: check_src && holds_content(&j.source, &j.sha256, j.bytes)?,
    })
}

/// After publishing a move, verifies the destination recording against the
/// saved digest before clearing the journal. For copied moves, keeps managed
/// sources and verifies other originals before removing them. The original
/// goes only while the destination still has the version its full digest
/// matched; any later write leaves the original and the journal for retry.
fn finish_source(
    env: &Env<'_>,
    j: &mut MoveJournal,
    job_dir: &Path,
    verified: Option<&VerifiedFinish>,
) -> Result<bool> {
    let dest = j.dest.as_deref().ok_or_else(|| {
        move_inspection_failed(
            &j.source,
            Error::Schema("published move has no destination".into()),
        )
    })?;
    let mut version = match verified {
        Some(v) if v.dest == dest => v.dest_version,
        _ => verified_dest_version(dest, &j.sha256, j.bytes)?,
    };
    let mut still_placed = || -> Result<()> {
        if current_version(dest)?.1 != version {
            // Sync clients can change the version by touching metadata alone.
            version = verified_dest_version(dest, &j.sha256, j.bytes)?;
            if current_version(dest)?.1 != version {
                return Err(dest_changed(dest));
            }
        }
        Ok(())
    };
    still_placed()?;
    let due = j.state != MoveState::SourceRemoved && !j.renamed;
    let present =
        due && cleanup::present(&j.source).map_err(|e| move_inspection_failed(&j.source, e))?;
    let source_kept = present
        && env
            .lib
            .is_managed_media(&j.source)
            .map_err(|e| move_inspection_failed(&j.source, e))?;
    if source_kept {
        if let Some(progress) = env.progress {
            progress.kept_audio(&j.source, "The original stayed in BroScribe storage.");
        }
    } else if present {
        let original_matches = match verified {
            Some(v) => v.source_matches,
            None => holds_content(&j.source, &j.sha256, j.bytes)?,
        };
        let verified_unlink = (|| -> Result<bool> {
            let (Some(expected_id), Some(expected_mark)) = (&j.source_identity, &j.source_mark)
            else {
                return Ok(false);
            };
            if !original_matches {
                return Ok(false);
            }
            let matches_identity = || -> Result<bool> {
                match SourceIdentity::read(&j.source) {
                    Ok(current) => Ok(&current == expected_id),
                    Err(Error::Schema(_)) => Ok(false),
                    Err(e) => Err(move_inspection_failed(&j.source, e)),
                }
            };
            if !matches_identity()? {
                return Ok(false);
            }
            let Some(parent) = j.source.parent() else {
                return Ok(false);
            };
            let Some(store) = cleanup::StoreRoot::open(parent)? else {
                return Ok(false);
            };
            #[cfg(test)]
            if let Some(hook) = BEFORE_SOURCE_UNLINK.with_borrow_mut(Option::take) {
                hook();
            }
            // Re-verify both files immediately before the bound marked unlink.
            still_placed()?;
            if !matches_identity()? {
                return Ok(false);
            }
            match store.remove_file(&j.source, expected_mark) {
                Ok(true) => {
                    fsutil::sync_dir(parent)?;
                    Ok(true)
                }
                Ok(false) | Err(_) => Ok(false),
            }
        })()?;
        if !verified_unlink {
            let reason =
                "The original changed or lacked a current identity mark, so it was left in place.";
            if let Some(progress) = env.progress {
                progress.kept_audio(&j.source, reason);
            }
            env.say(format_args!(
                "{}: left in place ({reason})",
                j.source.display()
            ));
        }
    }
    move_failpoint(MoveStep::SourceDeleted)?;
    j.state = MoveState::SourceRemoved;
    let mut left = Vec::new();
    // Audio still in the job folder (or a folder that cannot be looked at)
    // keeps its journal.
    if cleanup::present(&j.staged).map_err(|e| move_inspection_failed(&j.staged, e))? {
        left.push(cleanup::LeftItem {
            path: j.staged.clone(),
            reason: cleanup::Left::Unlisted,
        });
        j.write(env.lib.root(), job_dir)?;
    } else {
        remove_if_exists(&job_dir.join(MOVE_JOURNAL))?;
        fsutil::sync_dir(job_dir)?;
    }
    report_move_left(env, j, left)?;
    Ok(source_kept)
}

fn protected_move_audio(path: &Path, reason: ReferenceProtection) -> Error {
    Error::Service {
        code: cleanup::CANNOT_INSPECT,
        message: format!("{} stays in place. {}", path.display(), reason.message()),
    }
}

/// Undoes an unpublished move. Placed audio restores the original by copy
/// and is removed only with this version's matching meeting ledger mark.
/// Removes the journal. If the original path
/// now holds a different file, the staged audio stays, the journal becomes
/// [`MOVE_CONFLICT`] and the staged path is returned.
fn rollback_move(env: &Env<'_>, j: &MoveJournal, job_dir: &Path) -> Result<Option<PathBuf>> {
    let legacy_job = match fsutil::read_json::<broscribe_core::queue::Job>(
        &job_dir.join(broscribe_core::queue::JOB_JSON),
    ) {
        Ok(job) => !job.owned_staging,
        Err(Error::NotFound(_)) => true,
        Err(error) => return Err(move_inspection_failed(job_dir, error)),
    };
    let references = RecordingReferences::read(env.lib.root());
    let keep = |path: &Path| {
        if legacy_job {
            if let Some(progress) = env.progress {
                progress.kept_audio(path, broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE);
            }
            return Ok(true);
        }
        match references.protection(path, false) {
            Some(ReferenceProtection::Shared) => {
                if let Some(progress) = env.progress {
                    progress.kept_audio(path, ReferenceProtection::Shared.message());
                }
                Ok(true)
            }
            Some(reason) => Err(protected_move_audio(path, reason)),
            None => Ok(false),
        }
    };
    let mut left = Vec::new();
    let staged_present =
        cleanup::present(&j.staged).map_err(|e| move_inspection_failed(&j.staged, e))?;
    let source_matches = || -> Result<bool> {
        Ok(
            cleanup::regular_file(&j.source).map_err(|e| move_inspection_failed(&j.source, e))?
                && holds_content(&j.source, &j.sha256, j.bytes)?,
        )
    };
    if !staged_present && !source_matches()? {
        let dest = match &j.dest {
            Some(dest)
                if cleanup::regular_file(dest).map_err(|e| move_inspection_failed(dest, e))? =>
            {
                dest
            }
            _ => {
                return Err(move_inspection_failed(
                    &j.source,
                    Error::NotFound("no verified copy is available to put back".into()),
                ));
            }
        };
        let restore = MoveJournal {
            staged: dest.clone(),
            ..j.clone()
        };
        if !restore_staged(&restore, true)? {
            return Err(Error::AlreadyExists(conflict_message(&j.source, dest)));
        }
    }
    if let Some(dest) = &j.dest
        && cleanup::regular_file(dest).map_err(|e| move_inspection_failed(dest, e))?
        && let Some(meeting_dir) = dest.parent()
        && !cleanup::present(&meeting_dir.join(paths::MEETING_JSON))
            .map_err(|e| move_inspection_failed(meeting_dir, e))?
    {
        use broscribe_core::ledger::{Kind, Owner, Store};
        let mark = (!legacy_job && references.protection(dest, false).is_none())
            .then(|| broscribe_core::lifecycle::meeting_id_of_folder(meeting_dir))
            .flatten()
            .and_then(|id| {
                Store::library(env.lib.root()).current_mark(
                    &Owner::Meeting(id),
                    dest,
                    Kind::Recording,
                )
            });
        if let Some(mark) = &mark
            && (!staged_present || holds_content(&j.staged, &j.sha256, j.bytes).unwrap_or(false))
            && holds_content(dest, &j.sha256, j.bytes)?
            && let Some(root) = cleanup::StoreRoot::open(env.lib.root())?
            && root.remove_file(dest, mark).unwrap_or(false)
        {
            let _ = fs::remove_dir(meeting_dir);
        } else {
            left.push(cleanup::LeftItem {
                path: dest.clone(),
                reason: if legacy_job {
                    cleanup::Left::LegacyAudio
                } else if mark.is_some() {
                    cleanup::Left::Changed
                } else {
                    cleanup::Left::Unlisted
                },
            });
        }
    }
    if staged_present {
        let keep_staged = keep(&j.staged)?;
        // The original (still there after a copy, or already linked back by
        // an interrupted restore) makes the staged file redundant.
        if !source_matches()? && !restore_staged(j, keep_staged)? {
            if keep_staged {
                return Err(protected_move_audio(&j.staged, ReferenceProtection::Shared));
            }
            publish_conflict_receipt(job_dir)?;
            report_move_left(env, j, left)?;
            return Ok(Some(j.staged.clone()));
        }
        if !keep_staged && !remove_owned_staging(env.lib.root(), job_dir, j) {
            left.push(cleanup::LeftItem {
                path: j.staged.clone(),
                reason: if j.staged_identity.is_some() {
                    cleanup::Left::Changed
                } else {
                    cleanup::Left::Unlisted
                },
            });
        }
    }
    report_move_left(env, j, left)?;
    remove_if_exists(&job_dir.join(MOVE_JOURNAL))?;
    Ok(None)
}

/// Turns the active journal into [`MOVE_CONFLICT`] without ever replacing a
/// receipt already there (the journal then stays retryable), unless that
/// receipt is this journal's own copy from an interrupted attempt.
fn publish_conflict_receipt(job_dir: &Path) -> Result<()> {
    let conflict = job_dir.join(MOVE_CONFLICT);
    let journal = job_dir.join(MOVE_JOURNAL);
    let bytes = fs::read(&journal).map_err(|e| Error::io_at(&journal, e))?;
    match fsutil::write_atomic_checked(&conflict, &bytes, || {
        ledger::check_file_write(&conflict, None)
    }) {
        Err(Error::AlreadyExists(_))
            if cleanup::regular_file(&conflict)?
                && fs::read(&conflict).is_ok_and(|c| c == bytes) => {}
        result => result?,
    }
    remove_if_exists(&journal)?;
    fsutil::sync_dir(job_dir)
}

/// Puts the staged file back at the original path without ever replacing
/// a file there; `false` when one is there. On the same volume a hard link
/// (atomic, keeps the file's metadata); otherwise a verified copy with the
/// original modification time, published without replacing a file. A shared stage gets a
/// separate copy so later edits of the restored original cannot change it.
fn restore_staged(j: &MoveJournal, keep_staged: bool) -> Result<bool> {
    if j.renamed
        && !keep_staged
        && j.staged_identity.is_some_and(|expected| {
            j.staged
                .parent()
                .and_then(|dir| cleanup::FileIdentity::from_dir(dir).ok())
                .zip(
                    File::open(&j.staged)
                        .and_then(|file| cleanup::FileIdentity::from_file(&file))
                        .ok(),
                )
                .is_some_and(|(dir_id, current)| current.matches_persisted(expected, dir_id))
        })
    {
        if !holds_content(&j.staged, &j.sha256, j.bytes)? {
            return Err(Error::Schema(format!(
                "{} differs from the original recording. The staged file stays in place.",
                j.staged.display()
            )));
        }
        match fs::hard_link(&j.staged, &j.source) {
            Ok(()) => {
                if let Some(dir) = j.source.parent() {
                    fsutil::sync_dir(dir)?;
                }
                return Ok(true);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
            // No hard links here: fall back to a copy.
            Err(_) => {}
        }
    }
    let Some(dir) = j.source.parent().filter(|_| j.source.file_name().is_some()) else {
        return Err(Error::InvalidInput(format!(
            "cannot restore to {}",
            j.source.display()
        )));
    };
    let part = tempfile::Builder::new()
        .prefix(".broscribe-restore-")
        .rand_bytes(16)
        .tempfile_in(dir)
        // The temporary name changes on every retry. Report the folder the
        // user can restore, keeping the recovery error stable.
        .map_err(|e| Error::io_at(dir, e.kind().into()))?;
    let restored = copy_back(j, part)?;
    if restored {
        fsutil::sync_dir(dir)?;
    }
    Ok(restored)
}

/// Copies and verifies the staged audio through the exclusive scratch handle.
/// Restores it at the original path if the path is still free.
fn copy_back(j: &MoveJournal, mut scratch: tempfile::NamedTempFile) -> Result<bool> {
    let mut from = File::open(&j.staged)
        .map_err(|e| move_inspection_failed(&j.staged, Error::io_at(&j.staged, e)))?;
    let modified = j
        .modified
        .or_else(|| from.metadata().and_then(|m| m.modified()).ok());
    let source = &j.source;
    let to = scratch.as_file_mut();
    std::io::copy(&mut from, to)
        .map_err(|e| move_inspection_failed(source, Error::io_at(source, e)))?;
    if let Some(t) = modified {
        to.set_modified(t).map_err(|e| Error::io_at(source, e))?;
    }
    broscribe_core::fsutil::sync_file(to).map_err(|e| Error::io_at(source, e))?;
    to.rewind().map_err(|e| Error::io_at(source, e))?;
    let (hash, bytes) = hash_audio(to, source).map_err(|e| move_inspection_failed(source, e))?;
    if hash != j.sha256 || bytes != j.bytes {
        return Err(Error::Internal(format!(
            "the restored copy of {} failed verification. The file at {} stays in place.",
            j.source.display(),
            j.staged.display()
        )));
    }
    match scratch.persist_noclobber(&j.source) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(mut e) => {
            // Exclusive publication is unavailable here. Copy from the
            // verified handle into a newly created original.
            let from = e.file.as_file_mut();
            from.rewind().map_err(|e| Error::io_at(source, e))?;
            let mut out = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&j.source)
            {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
                Err(e) => return Err(Error::io_at(&j.source, e)),
            };
            std::io::copy(from, &mut out).map_err(|e| Error::io_at(&j.source, e))?;
            if let Some(t) = modified {
                out.set_modified(t)
                    .map_err(|e| Error::io_at(&j.source, e))?;
            }
            broscribe_core::fsutil::sync_file(&out).map_err(|e| Error::io_at(&j.source, e))?;
            Ok(true)
        }
    }
}

/// Finishes the move journaled in the job folder of `lease`: completes it
/// when its meeting was published, else rolls it back. `None` without a
/// journal. `folder`: the import was one file of a folder import.
///
/// Runs under the library lock with the lease checked, so a holder that lost
/// the job never settles (or races) the move of the attempt that took it
/// over, and no takeover can start while this one settles.
fn settle_move(env: &Env<'_>, lease: &LeaseHandle, folder: bool) -> Result<Option<MoveRecovery>> {
    lease.commit(env.lib, JobState::Running, |tx, job_dir| {
        // As stored now: this attempt may have stamped its own Move since its claim.
        let job = Queue::open(env.lib.root())?.get(lease.id())?;
        settle_held_move(env, tx, &job, job_dir, folder)
    })
}

fn settle_held_move(
    env: &Env<'_>,
    tx: &WriteTx<'_>,
    job: &Job,
    job_dir: &Path,
    folder: bool,
) -> Result<Option<MoveRecovery>> {
    let path = job_dir.join(MOVE_JOURNAL);
    let mut j = match MoveJournal::load(env.lib.root(), job_dir, MOVE_JOURNAL) {
        Ok(j) => j,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(e) => return Err(move_inspection_failed(&path, e)),
    };
    check_job_move(job, job_dir, &j, &path)?;
    let published = KnownMeetings::default()
        .find_by_sha(env.lib, &j.sha256, j.bytes)
        .map_err(|e| move_inspection_failed(env.lib.root(), e))?
        .filter(|m| {
            m.recording.as_ref().is_some_and(|r| {
                r.handling == Handling::Move
                    && r.original_path.as_deref() == Some(j.source.as_path())
            })
        });
    match published {
        Some(m) => {
            // Keep the move journal retryable if finalization would refuse the folder.
            let dir = tx.meeting_dir(&m.id)?;
            let dest = m
                .recording
                .as_ref()
                .filter(|r| {
                    r.state == RecordingState::Available
                        && r.path.components().count() == 1
                        && matches!(
                            r.path.components().next(),
                            Some(std::path::Component::Normal(_))
                        )
                })
                .map(|r| dir.join(&r.path))
                .ok_or_else(|| {
                    move_inspection_failed(
                        &dir,
                        Error::Schema("published move has no destination recording".into()),
                    )
                })?;
            j.dest = Some(dest);
            let publication = j.publication.clone();
            let source_kept_in_managed_storage = finish_source(env, &mut j, job_dir, None)?;
            Ok(Some(MoveRecovery {
                job_id: job.id.clone(),
                source: j.source,
                enrichment_allowed: publication.is_some() && m.import_kind.is_meeting(),
                publication,
                meeting_id: Some(m.id),
                outcome: MoveOutcome::Completed,
                source_kept_in_managed_storage,
                kept: None,
                folder,
            }))
        }
        None => {
            let kept = rollback_move(env, &j, job_dir)?;
            Ok(Some(MoveRecovery {
                job_id: job.id.clone(),
                source: j.source,
                meeting_id: None,
                publication: None,
                enrichment_allowed: false,
                outcome: if kept.is_some() {
                    MoveOutcome::Conflict
                } else {
                    MoveOutcome::RolledBack
                },
                source_kept_in_managed_storage: false,
                kept,
                folder,
            }))
        }
    }
}

/// Finishes every interrupted move of the library (import jobs with a
/// journal and no live holder): completed when its meeting was published,
/// rolled back otherwise. Idempotent; runs at the start of every import.
/// A move that cannot be settled fails its own job (with a message naming
/// where its audio is) and never blocks the others or the import at hand.
/// A conflicted move fails its job for good, keeping its audio
/// ([`broscribe_core::queue::Job::keeps`]), also when a crash (or an older
/// build) left that unrecorded.
pub fn recover_moves(env: &Env<'_>) -> Result<Vec<MoveRecovery>> {
    recover_moves_preserving(env, None, false)
}

pub(crate) fn recover_due_moves(env: &Env<'_>) -> Result<Vec<MoveRecovery>> {
    recover_moves_preserving(env, None, true)
}

fn recover_moves_preserving(
    env: &Env<'_>,
    source: Option<&Path>,
    due_only: bool,
) -> Result<Vec<MoveRecovery>> {
    let queue = Queue::open(env.lib.root())?;
    let mut out = Vec::new();
    for job in import_jobs(&queue)? {
        if !env.lib.can_run_job(&job)
            || (due_only
                && job
                    .not_before
                    .is_some_and(|at| at > broscribe_core::schema::now()))
        {
            continue;
        }
        let dir = queue.job_dir(&job.id);
        let conflict = conflict_receipt(env.lib.root(), &dir, &job).and_then(|receipt| {
            receipt
                .map(|j| cleanup::present(&j.staged).map(|present| (j, present)))
                .transpose()
        });
        // A crash between publishing this Move's receipt and retiring its
        // journal leaves both: an identical journal finishes retiring, a
        // differing one stays (and keeps the job pending).
        if let Ok(Some(_)) = &conflict
            && cleanup::present_or_unknown(&dir.join(MOVE_JOURNAL))
            && let Err(error) = env.lib.write(|_| publish_conflict_receipt(&dir))
        {
            env.say(format_args!(
                "job {}: left the Move journal in place ({error})",
                job.id
            ));
        }
        match conflict {
            Err(error) => {
                tracing::warn!(job = %job.id, code = error.code(), "unverified Move conflict receipt left in place");
                env.say(format_args!(
                    "job {}: left the Move conflict receipt in place ({error})",
                    job.id
                ));
                continue;
            }
            Ok(Some((j, true))) => {
                if job.keeps.is_none() && cleanup::regular_file(&j.staged)? {
                    let message = conflict_message(&j.source, &j.staged);
                    if env.lib.write(|tx| {
                        queue.keep_file(tx, &job.id, j.staged, message.clone(), env.probe)
                    })? {
                        env.say(format_args!("job {}: {message}", job.id));
                    }
                }
                continue;
            }
            Ok(receipt) => {
                // The user's kept audio has gone. Only retire this job's own receipt.
                if receipt.is_some() {
                    remove_if_exists(&dir.join(MOVE_CONFLICT))?;
                }
                if job.keeps.is_some() && !job.keeps_file() {
                    let cleaned = env
                        .lib
                        .write(|tx| queue.remove_released_report(tx, &job.id, env.probe))?;
                    if cleaned.removed_dir {
                        env.say(format_args!(
                            "job {}: its kept audio was moved away; job removed",
                            job.id
                        ));
                    } else if !cleaned.left.is_empty() {
                        let reason = broscribe_core::queue::unlisted_files_reason(&cleaned.left);
                        if let Some(progress) = env.progress {
                            for path in &cleaned.left {
                                progress.kept_audio(path, &reason);
                            }
                        }
                        env.say(format_args!("job {}: stays in place ({reason})", job.id));
                    }
                    continue;
                }
            }
        }
        if !cleanup::present_or_unknown(&dir.join(MOVE_JOURNAL)) {
            continue;
        }
        let claim = if due_only {
            queue.claim_due_move_recovery(env.lib, &job.id, env.probe)
        } else {
            queue.claim_move_recovery(env.lib, &job.id, env.probe)
        };
        let lease = match claim {
            Ok(Some(lease)) => lease,
            Ok(None) | Err(Error::NotFound(_)) => continue,
            Err(e @ (Error::Io { .. } | Error::Schema(_))) => {
                tracing::warn!(job = %job.id, code = e.code(), "move journal could not be inspected");
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut verification_blocked = false;
        let failure = match settle_move(env, &lease, is_folder_import(&lease.claimed_job().input)) {
            Ok(Some(mut r)) => {
                let failure = match r.outcome {
                    MoveOutcome::Completed => {
                        let id = r.meeting_id.as_ref().expect("completed move has a meeting");
                        let published_move = r.publication.is_some();
                        match resume_import(env, &lease, &r.source, id, published_move) {
                            Ok(finished) => {
                                if r.publication.is_none() {
                                    r.publication = finished.publication;
                                    r.enrichment_allowed = finished.enrichment_allowed;
                                }
                                env.say(format_args!("{}: import recovered", r.source.display()));
                                None
                            }
                            Err(e) => Some(format!(
                                "finishing the moved import of {} failed: {e}",
                                r.source.display()
                            )),
                        }
                    }
                    MoveOutcome::RolledBack => {
                        env.say(format_args!(
                            "{}: interrupted move undone",
                            r.source.display()
                        ));
                        Some(
                            "move interrupted before the meeting was saved; the file was put back"
                                .to_owned(),
                        )
                    }
                    MoveOutcome::Conflict => r.conflict_note(),
                };
                if failure.is_none() || r.outcome != MoveOutcome::Completed {
                    out.push(r);
                }
                failure
            }
            Ok(None) => None,
            Err(e) => {
                verification_blocked = e.code() == cleanup::CANNOT_INSPECT;
                Some(format!("recovering an interrupted move failed: {e}"))
            }
        };
        let failed = failure.is_some();
        if let Some(message) = failure {
            // A clean rollback was already reported above.
            if !message.starts_with("move interrupted") {
                env.say(format_args!("job {}: {message}", job.id));
            }
            let preserve_attempts = due_only
                || verification_blocked
                || lease.claimed_job().is_prepared_import()
                || lease.claimed_job().attempts >= MAX_ATTEMPTS;
            let _ = fail_move(env, &queue, &lease, message, preserve_attempts);
        }
        lease.release(env.lib)?;
        if failed && !verification_blocked {
            note_stranded_move(env, &queue, &job.id)?;
        }
    }
    if out.iter().any(|r| r.outcome == MoveOutcome::Completed) {
        let sources: Vec<_> = source
            .into_iter()
            .chain(out.iter().map(|r| r.source.as_path()))
            .collect();
        env.lib.write(|tx| {
            for kind in IMPORT_KINDS {
                queue.remove_finished_preserving(tx, kind, env.probe, &sources)?;
            }
            Ok(())
        })?;
    }
    Ok(out)
}

/// Names the staged copy when move settlement reaches the processing
/// attempt limit. The durable journal stays eligible for recovery.
fn note_stranded_move(env: &Env<'_>, queue: &Queue, id: &JobId) -> Result<()> {
    let dir = queue.job_dir(id);
    let Ok(j) = MoveJournal::load(env.lib.root(), &dir, MOVE_JOURNAL) else {
        return Ok(());
    };
    // A file a published meeting owns is never "where its audio is": the
    // move only failed to remove the original.
    let published = |p: &Path| {
        p.parent()
            .is_some_and(|folder| folder.join(paths::MEETING_JSON).is_file())
    };
    let staged = [Some(&j.staged), j.dest.as_ref()]
        .into_iter()
        .flatten()
        .find(|p| p.is_file() && !published(p));
    let Some(at) = staged else {
        return Ok(());
    };
    let note = format!(
        "the move of {} was left unfinished and its audio is at {}; move it back or out of \
          the library folder",
        j.source.display(),
        at.display()
    );
    let needs_note = |job: &Job| {
        job.state == JobState::Failed
            && job.attempts >= MAX_ATTEMPTS
            && job.lease.is_none()
            && !job.error.as_deref().is_some_and(|e| e.contains(&note))
    };
    // Most recoveries find the note already there: check without the lock.
    match queue.get(id) {
        Ok(job) if needs_note(&job) => {}
        Ok(_) | Err(Error::NotFound(_)) => return Ok(()),
        Err(e) => return Err(e),
    }
    env.lib.write(|tx| match queue.get(id) {
        Ok(job) if needs_note(&job) => {
            let error = match job.error {
                Some(e) => format!("{e}; {note}"),
                None => note.clone(),
            };
            queue.set_state(tx, id, JobState::Failed, Some(error))
        }
        Ok(_) | Err(Error::NotFound(_)) => Ok(()),
        Err(e) => Err(e),
    })
}

/// Imports every media file directly inside `dir` (by extension, sorted by
/// name) as its own meeting. A failing file is reported and the rest continue.
pub fn import_folder<'m>(
    env: &Env<'_>,
    models: impl Into<ImportModels<'m>>,
    dir: &Path,
    opts: &ImportOptions,
) -> Result<FolderReport> {
    import_folder_with_recovery(env, models, dir, opts, true)
}

/// Imports media in a folder without recovering other import jobs or moving originals.
pub fn import_media_folder_without_moves<'m>(
    env: &Env<'_>,
    models: impl Into<ImportModels<'m>>,
    dir: &Path,
    opts: &ImportOptions,
) -> Result<FolderReport> {
    check_handling(opts.handling.unwrap_or(env.config.import_handling))?;
    import_folder_with_recovery(env, models, dir, opts, false)
}

fn import_folder_with_recovery<'m>(
    env: &Env<'_>,
    models: impl Into<ImportModels<'m>>,
    dir: &Path,
    opts: &ImportOptions,
    recover_interrupted_moves: bool,
) -> Result<FolderReport> {
    let mut models = models.into();
    let (files, _) = folder_media(dir).map_err(|e| Error::io_at(dir, e))?;
    let mut report = FolderReport::default();
    // Flags that name one meeting do not apply to every file of a folder.
    let per_file = ImportOptions {
        title: None,
        ..opts.clone()
    };
    let mut known = KnownMeetings::default();
    for f in files
        .into_iter()
        .filter(|path| recover_interrupted_moves || is_media_source(path))
    {
        match import_among(
            env,
            ImportAnalysis::Compute(&mut models),
            &f,
            Request::Direct(&per_file, true, &|| Ok(())),
            &mut report.completed_moves,
            recover_interrupted_moves,
            &mut known,
        ) {
            Ok(o) => report.imported.push(o),
            Err(e) => {
                env.say(format_args!("{}: failed: {e}", f.display()));
                report.failed.push(ImportFailure {
                    path: f,
                    code: e.code(),
                    message: e.to_string(),
                });
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct RecognitionLog {
        terms: Vec<String>,
        calls: Vec<(Option<String>, Vec<String>)>,
    }
    struct CheckingAsr(Arc<Mutex<RecognitionLog>>);
    impl broscribe_models::Asr for CheckingAsr {
        fn transcribe(&self, _: &[f32]) -> Result<broscribe_models::AsrOutput> {
            panic!("language-aware recognition required")
        }
        fn transcribe_with(
            &self,
            _: &[f32],
            lang: Option<&str>,
        ) -> Result<broscribe_models::AsrOutput> {
            let mut log = self.0.lock().unwrap();
            let terms = log.terms.clone();
            log.calls.push((lang.map(str::to_owned), terms));
            Ok(broscribe_models::AsrOutput {
                text: "synthetic".into(),
                tokens: Vec::new(),
            })
        }
        fn accepts_hotwords(&self) -> bool {
            true
        }
        fn set_hotwords(&mut self, terms: &[String]) -> Result<()> {
            self.0.lock().unwrap().terms = terms.to_vec();
            Ok(())
        }
    }

    #[test]
    fn first_recognition_honors_languages_and_refreshes_hotwords_for_every_import() {
        use crate::batch::{BatchOptions, import_manifest};
        let mut fx = Fixture::new();
        fx.config.default_language = Some("pt".into());
        fx.config.hotwords = vec!["TermOne".into()];
        let mut set = models();
        let log = Arc::new(Mutex::new(RecognitionLog::default()));
        set.asr = Box::new(CheckingAsr(log.clone()));
        let file = fx.wav("single.wav", &[(Some(0), 3.0)]);
        import_file(
            &fx.env(),
            &mut set,
            &file,
            &ImportOptions {
                language: Some("fr".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let calls = std::mem::take(&mut log.lock().unwrap().calls);
        assert!(!calls.is_empty());
        assert!(
            calls
                .iter()
                .all(|(lang, terms)| lang.as_deref() == Some("fr") && terms == &["TermOne"])
        );
        fx.config.hotwords = vec!["TermTwo".into()];
        let folder = fx.input.join("folder");
        fs::create_dir(&folder).unwrap();
        crate::testutil::write_wav(
            &folder.join("folder.wav"),
            16000,
            &crate::testutil::conversation(&[(Some(1), 4.0)]),
        );
        import_folder(&fx.env(), &mut set, &folder, &ImportOptions::default()).unwrap();
        let calls = std::mem::take(&mut log.lock().unwrap().calls);
        assert!(!calls.is_empty());
        assert!(
            calls
                .iter()
                .all(|(lang, terms)| lang.as_deref() == Some("pt") && terms == &["TermTwo"])
        );
        for version in [1, 2] {
            let file = fx.wav(
                &format!("manifest-{version}.wav"),
                &[(Some(version as usize), 5.0)],
            );
            let mut entry = serde_json::json!({"audio_path":file,"language":"de","participants":[{"name":format!("Guest{version}")}]});
            if version == 2 {
                entry["sources"] = serde_json::json!([{"path":file,"role":"participant"}]);
            }
            let manifest = crate::manifest::parse(&serde_json::json!({"format":crate::manifest::FORMAT,"version":version,"meetings":[entry]}).to_string()).unwrap();
            let result = import_manifest(
                &fx.env(),
                &mut set,
                &manifest,
                &BatchOptions {
                    handling: Some(Handling::Reference),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(result.failed.is_empty(), "{:?}", result.failed);
            let calls = std::mem::take(&mut log.lock().unwrap().calls);
            assert!(!calls.is_empty());
            assert!(
                calls
                    .iter()
                    .all(|(lang, terms)| lang.as_deref() == Some("de")
                        && terms.contains(&format!("Guest{version}"))
                        && !terms.contains(&format!("Guest{}", 3 - version)))
            );
        }
    }

    #[test]
    fn queued_import_persists_resolved_options_before_analysis() {
        let mut fx = Fixture::new();
        fx.config.default_language = Some("pt".into());
        let file = fx.wav("queued.wav", &[(Some(0), 3.0)]);
        let opts = ImportOptions {
            handling: Some(Handling::Reference),
            title: Some("Chosen".into()),
            participants: vec![Participant {
                name: Some("Guest Example".into()),
                email: None,
                is_self: false,
                evidence: Vec::new(),
                person_id: None,
            }],
            ..Default::default()
        };
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::ImportAfterSave));
        import_file(&fx.env(), &mut models(), &file, &opts).unwrap_err();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue.list(IMPORT_KIND).unwrap().remove(0);
        assert_eq!(job.input["handling"], "reference");
        assert_eq!(job.input["language"], "pt");
        assert_eq!(job.input["title"], "Chosen");
        assert!(job.input["started_at"].as_str().is_some());
        assert_eq!(job.input["participants"][0]["name"], "Guest Example");
        // The enqueue used to finish a saved meeting also snapshots its own
        // options, not the config changed since the original attempt.
        fx.config.import_handling = Handling::Move;
        fx.config.default_language = Some("de".into());
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::FinishBeforeIndex));
        import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap_err();
        let resumed = queue.get(&job.id).unwrap();
        for key in [
            "handling",
            "language",
            "title",
            "started_at",
            "participants",
        ] {
            assert_eq!(resumed.input[key], job.input[key], "{key}");
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn an_import_reads_each_other_meeting_once_to_find_its_duplicate() {
        let reads = |others| {
            let fx = Fixture::new();
            crate::testutil::add_other_meetings(&fx.lib, others);
            let file = fx.wav("a.wav", &[(Some(0), 3.0)]);
            let before = broscribe_core::library::meeting_reads();
            import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
            broscribe_core::library::meeting_reads() - before
        };
        // The finished Copy job folder holds only metadata, so cleanup skips
        // the recording-reference scan.
        assert_eq!(reads(5) - reads(0), 5);
    }

    #[test]
    fn move_rollback_keeps_staged_audio_used_by_other_meetings() {
        use broscribe_core::schema;

        for (copy, unreadable) in [(true, true), (true, false), (false, false)] {
            let fx = Fixture::new();
            let source = fx.wav("rollback.wav", &[(Some(0), 3.0)]);
            FORCE_COPY.set(copy);
            MOVE_FAIL_AT.set(Some(MoveStep::Verified));
            let result = import_file(&fx.env(), &mut models(), &source, &move_opts());
            FORCE_COPY.set(false);
            MOVE_FAIL_AT.set(None);
            assert!(is_move_failpoint(&result.unwrap_err()));
            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = queue.list(IMPORT_KIND).unwrap().remove(0);
            let dir = queue.job_dir(&job.id);
            let mut journal = MoveJournal::load(fx.lib.root(), &dir, MOVE_JOURNAL).unwrap();
            let nested = dir.join("nested");
            fs::create_dir(&nested).unwrap();
            let staged = nested.join("audio.wav");
            fs::rename(&journal.staged, &staged).unwrap();
            journal.staged = staged.clone();
            journal.write(fx.lib.root(), &dir).unwrap();

            let mut other = Meeting::new(
                fx.lib.new_meeting_id().unwrap(),
                Source::Import,
                schema::now(),
            );
            let primary = if copy { &source } else { &staged };
            let mut recording = recording(primary, &"0".repeat(64), 1, Handling::Reference, "wav");
            if copy {
                recording.sources.push(schema::RecordingSource {
                    path: staged.clone(),
                    track_index: 0,
                    offset_s: 0.0,
                    sha256: journal.sha256.clone(),
                });
            }
            other.recording = Some(recording);
            let record = fx
                .lib
                .write(|tx| {
                    let folder = tx.create_meeting_dir(&other)?;
                    tx.save_meeting(&other)?;
                    Ok(folder.join(paths::MEETING_JSON))
                })
                .unwrap();
            let canonical_record = fs::read(&record).unwrap();
            if unreadable {
                fs::write(&record, b"{").unwrap();
            }

            let neighbor = source.with_file_name(".rollback.wav.broscribe-restore");
            fs::write(&neighbor, b"unrelated synthetic file").unwrap();
            let recovered = recover_moves(&fx.env()).unwrap();
            assert_eq!(
                file_sha256(&staged).unwrap(),
                (journal.sha256.clone(), journal.bytes)
            );
            if unreadable {
                assert!(recovered.is_empty());
                assert!(dir.join(MOVE_JOURNAL).exists());
                assert!(
                    queue
                        .get(&job.id)
                        .unwrap()
                        .error
                        .unwrap()
                        .contains("Restore access")
                );
                fs::write(&record, canonical_record).unwrap();
                assert_eq!(
                    recover_moves(&fx.env()).unwrap()[0].outcome,
                    MoveOutcome::RolledBack
                );
                assert!(staged.exists());
            } else {
                assert_eq!(recovered[0].outcome, MoveOutcome::RolledBack);
            }
            assert!(!dir.join(MOVE_JOURNAL).exists());
            assert_eq!(fs::read(&neighbor).unwrap(), b"unrelated synthetic file");
            let expected = (journal.sha256, journal.bytes);
            assert_eq!(file_sha256(&source).unwrap(), expected);
            fs::write(&source, b"edited original").unwrap();
            assert_eq!(file_sha256(&staged).unwrap(), expected);
        }
    }

    #[test]
    fn rollback_conflict_fails_only_its_job_and_keeps_the_audio() {
        for copy in [false, true] {
            let fx = Fixture::new();
            let file = fx.wav("conflict.wav", &[(Some(0), 3.0)]);
            FORCE_COPY.set(copy);
            MOVE_FAIL_AT.set(Some(MoveStep::Verified));
            import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
            MOVE_FAIL_AT.set(None);
            FORCE_COPY.set(false);
            fs::write(&file, b"replacement").unwrap();
            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = queue.list(IMPORT_KIND).unwrap().remove(0);
            let dir = queue.job_dir(&job.id);
            let journal = MoveJournal::load(fx.lib.root(), &dir, MOVE_JOURNAL).unwrap();

            let recovered = recover_moves(&fx.env()).unwrap();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].outcome, MoveOutcome::Conflict);
            assert_eq!(recovered[0].kept.as_ref(), Some(&journal.staged));
            assert_eq!(fs::read(&file).unwrap(), b"replacement");
            assert_eq!(
                file_sha256(&journal.staged).unwrap(),
                (journal.sha256.clone(), journal.bytes)
            );
            assert!(!dir.join(MOVE_JOURNAL).exists());
            assert!(dir.join(MOVE_CONFLICT).exists());
            let failed = queue.get(&job.id).unwrap();
            assert_eq!(failed.state, JobState::Failed);
            assert!(
                failed
                    .error
                    .as_deref()
                    .unwrap()
                    .contains(&journal.staged.display().to_string()),
                "{failed:?}"
            );
            // Settled once: later recoveries and imports go on.
            assert!(recover_moves(&fx.env()).unwrap().is_empty());
            let other = fx.wav("other.wav", &[(Some(0), 4.0)]);
            import_file(&fx.env(), &mut models(), &other, &ImportOptions::default()).unwrap();
            assert!(journal.staged.exists());
        }
    }

    /// A move that ended in a conflict: its job keeps the moved audio,
    /// returned with the job's ID.
    fn conflicted_move(fx: &Fixture) -> (JobId, PathBuf) {
        let file = fx.wav("conflict.wav", &[(Some(0), 3.0)]);
        MOVE_FAIL_AT.set(Some(MoveStep::Verified));
        import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        fs::write(&file, b"replacement").unwrap();
        let recovered = recover_moves(&fx.env()).unwrap();
        assert_eq!(recovered[0].outcome, MoveOutcome::Conflict);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue.list(IMPORT_KIND).unwrap().remove(0);
        assert!(job.keeps_file());
        (job.id, recovered[0].kept.clone().unwrap())
    }

    /// r42 A42-5: rollback never replaces a receipt already at the conflict
    /// name; the active journal stays retryable and finishes once it moves.
    #[test]
    fn r67_rollback_keeps_a_preexisting_conflict_receipt() {
        let fx = Fixture::new();
        let file = fx.wav("conflict.wav", &[(Some(0), 3.0)]);
        MOVE_FAIL_AT.set(Some(MoveStep::Verified));
        import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue.list(IMPORT_KIND).unwrap().remove(0);
        let dir = queue.job_dir(&job.id);
        let lease = queue
            .claim_move_recovery(&fx.lib, &job.id, &fx.probe)
            .unwrap()
            .unwrap();
        // Both arrive after admission, before settlement.
        fs::write(&file, b"replacement").unwrap();
        let receipt = dir.join(MOVE_CONFLICT);
        fs::write(&receipt, b"restored receipt").unwrap();

        assert!(settle_move(&fx.env(), &lease, false).is_err());
        lease.release(&fx.lib).unwrap();
        assert_eq!(fs::read(&receipt).unwrap(), b"restored receipt");
        assert!(dir.join(MOVE_JOURNAL).is_file(), "still retryable");
        assert_eq!(fs::read(&file).unwrap(), b"replacement");

        fs::rename(&receipt, fx._tmp.path().join("receipt")).unwrap();
        // As an attempt interrupted between publishing and unlinking leaves it.
        fs::copy(dir.join(MOVE_JOURNAL), &receipt).unwrap();
        let lease = queue
            .claim_move_recovery(&fx.lib, &job.id, &fx.probe)
            .unwrap()
            .unwrap();
        let settled = settle_move(&fx.env(), &lease, false).unwrap().unwrap();
        assert_eq!(settled.outcome, MoveOutcome::Conflict);
        assert!(receipt.is_file() && !dir.join(MOVE_JOURNAL).exists());
    }

    #[test]
    fn r68_recovery_keeps_restored_foreign_move_receipts() {
        let fx = Fixture::new();
        let (id, kept) = conflicted_move(&fx);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let dir = queue.job_dir(&id);
        let receipt = dir.join(MOVE_CONFLICT);
        let original = fs::read(&receipt).unwrap();
        fs::remove_file(kept).unwrap();
        // r70: a receipt binds to its Move's attempt, not the stored request.
        for (field, value) in [("attempt", "another attempt"), ("sha256", "other digest")] {
            let mut restored: serde_json::Value = serde_json::from_slice(&original).unwrap();
            restored[field] = value.into();
            let bytes = serde_json::to_vec(&restored).unwrap();
            fs::write(&receipt, &bytes).unwrap();
            assert!(recover_moves(&fx.env()).unwrap().is_empty());
            assert_eq!(fs::read(&receipt).unwrap(), bytes, "{field}");
            assert!(queue.get(&id).is_ok());
        }
        fs::write(&receipt, original).unwrap();
        assert!(recover_moves(&fx.env()).unwrap().is_empty());
        assert!(!dir.exists());
    }

    /// r70 A44-3: a crash between publishing a Move's conflict receipt and
    /// retiring its journal. Recovery finishes the retirement, so following
    /// the rescue instructions lets the audio import again.
    #[test]
    fn r70_rescue_after_interrupted_conflict_publication_imports_again() {
        let fx = Fixture::new();
        let (id, kept) = conflicted_move(&fx);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let dir = queue.job_dir(&id);
        fs::copy(dir.join(MOVE_CONFLICT), dir.join(MOVE_JOURNAL)).unwrap();
        assert!(recover_moves(&fx.env()).unwrap().is_empty());
        assert!(!dir.join(MOVE_JOURNAL).exists());
        let rescued = fx._tmp.path().join("rescued.wav");
        fs::rename(&kept, &rescued).unwrap();
        assert!(recover_moves(&fx.env()).unwrap().is_empty());
        assert!(!dir.exists());
        import_file(
            &fx.env(),
            &mut models(),
            &rescued,
            &ImportOptions::default(),
        )
        .unwrap();
    }

    /// r70 A44-4/B44-2/C44-2: a journal restored at rest from an earlier
    /// Move attempt (of the same audio at another path, or at the same
    /// path) is never settled for the current job: it stays, the files
    /// stay, no attempt is charged.
    #[test]
    fn r70_recovery_keeps_a_restored_journal_of_another_attempt() {
        let fx = Fixture::new();
        let first = fx.wav("first.wav", &[(Some(0), 3.0)]);
        let second = first.with_file_name("second.wav");
        fs::copy(&first, &second).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let interrupted = |file: &Path| {
            MOVE_FAIL_AT.set(Some(MoveStep::Planned));
            import_file(&fx.env(), &mut models(), file, &move_opts()).unwrap_err();
            MOVE_FAIL_AT.set(None);
            let id = queue.list(IMPORT_KIND).unwrap().remove(0).id;
            let journal = queue.job_dir(&id).join(MOVE_JOURNAL);
            let bytes = fs::read(&journal).unwrap();
            assert_eq!(
                recover_moves(&fx.env()).unwrap()[0].source,
                file.canonicalize().unwrap()
            );
            (id, journal, bytes)
        };
        let (_, _, of_first) = interrupted(&first);
        let (_, _, of_second) = interrupted(&second);
        let (id, journal, _) = interrupted(&second);
        let attempts = queue.get(&id).unwrap().attempts;

        for restored in [of_first, of_second] {
            fs::write(&journal, &restored).unwrap();
            assert!(recover_moves(&fx.env()).unwrap().is_empty());
            assert_eq!(fs::read(&journal).unwrap(), restored);
            let job = queue.get(&id).unwrap();
            assert_eq!(job.attempts, attempts);
            assert!(job.error.unwrap().contains("different Move"));
            assert!(first.is_file() && second.is_file());
            fs::remove_file(&journal).unwrap();
        }
    }

    /// r70 Fable: a direct Move that takes over a job queued by Copy still
    /// recognises its own conflict receipt and keeps the audio on the job
    /// (the direct import stores its own request when it takes the job).
    #[test]
    fn r70_move_over_a_queued_copy_request_keeps_its_conflict() {
        let fx = Fixture::new();
        let file = fx.wav("conflict.wav", &[(Some(0), 3.0)]);
        let (sha, _) = file_sha256(&file).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let input = serde_json::json!({"handling": "copy", "path": file});
        fx.lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, input))
            .unwrap();
        MOVE_FAIL_AT.set(Some(MoveStep::Verified));
        import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        fs::write(&file, b"replacement").unwrap();
        assert_eq!(
            recover_moves(&fx.env()).unwrap()[0].outcome,
            MoveOutcome::Conflict
        );
        let job = queue.list(IMPORT_KIND).unwrap().remove(0);
        assert!(job.keeps_file());
    }

    #[test]
    fn a_kept_file_moved_away_releases_and_removes_its_job() {
        let fx = Fixture::new();
        let (id, kept) = conflicted_move(&fx);
        let queue = Queue::open(fx.lib.root()).unwrap();
        // While the audio is there, recovery leaves the job alone.
        assert!(recover_moves(&fx.env()).unwrap().is_empty());
        assert!(queue.get(&id).unwrap().keeps_file());
        // The user moves it out of the library: nothing is left to keep.
        let rescued = fx._tmp.path().join("rescued.wav");
        fs::rename(&kept, &rescued).unwrap();
        assert!(recover_moves(&fx.env()).unwrap().is_empty());
        assert!(!queue.job_dir(&id).exists());
        assert!(queue.list(IMPORT_KIND).unwrap().is_empty());
        // And it imports again.
        import_file(
            &fx.env(),
            &mut models(),
            &rescued,
            &ImportOptions::default(),
        )
        .unwrap();
    }

    #[test]
    fn a_kept_file_stays_protected_after_the_library_folder_moves() {
        let mut fx = Fixture::new();
        let (id, kept) = conflicted_move(&fx);
        let old_root = fx.lib.root().to_owned();
        let dir = Queue::open(&old_root).unwrap().job_dir(&id);
        let name = kept.file_name().unwrap().to_str().unwrap().to_owned();
        // Stored relative to the job folder.
        let job_path = dir.join(queue::JOB_JSON);
        let mut job: serde_json::Value = fsutil::read_json(&job_path).unwrap();
        assert_eq!(job["keeps"], name.as_str());
        let conflict_path = dir.join(MOVE_CONFLICT);
        let mut conflict: serde_json::Value = fsutil::read_json(&conflict_path).unwrap();
        assert_eq!(conflict["staged"], name.as_str());
        // Earlier builds stored absolute paths: those survive the move too.
        job["keeps"] = serde_json::json!(kept);
        conflict["staged"] = serde_json::json!(kept);
        fsutil::write_json_atomic(&job_path, &job).unwrap();
        fsutil::write_json_atomic(&conflict_path, &conflict).unwrap();

        let new_root = fx._tmp.path().join("moved-library");
        fs::rename(&old_root, &new_root).unwrap();
        fx.lib = Library::open(&new_root).unwrap();
        let queue = Queue::open(&new_root).unwrap();
        let moved = queue.job_dir(&id).join(&name);
        let content = fs::read(&moved).unwrap();
        assert_eq!(queue.get(&id).unwrap().keeps, Some(moved.clone()));
        assert!(queue.get(&id).unwrap().keeps_file());
        assert!(recover_moves(&fx.env()).unwrap().is_empty());
        assert_eq!(fs::read(&moved).unwrap(), content);
        assert!(queue.get(&id).unwrap().keeps_file());
        assert!(queue.claim(&fx.lib, &id, &fx.probe).unwrap().is_none());
    }

    #[test]
    fn r58_rollback_copies_preupgrade_placed_move_without_relocating_it() {
        let fx = Fixture::new();
        let source = fx.wav("placed.wav", &[(Some(0), 3.0)]);
        let contents = fs::read(&source).unwrap();
        MOVE_FAIL_AT.set(Some(MoveStep::Placed));
        import_file(&fx.env(), &mut models(), &source, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let dir = queue.job_dir(&queue.list(IMPORT_KIND).unwrap().remove(0).id);
        let job_path = dir.join(broscribe_core::queue::JOB_JSON);
        let mut job: serde_json::Value = fsutil::read_json(&job_path).unwrap();
        job.as_object_mut().unwrap().remove("owned_staging");
        fsutil::write_json_atomic(&job_path, &job).unwrap();
        let dest = MoveJournal::load(fx.lib.root(), &dir, MOVE_JOURNAL)
            .unwrap()
            .dest
            .unwrap();
        let recovery = recover_moves(&fx.env()).unwrap();
        assert_eq!(recovery[0].outcome, MoveOutcome::RolledBack);
        assert!(fs::read(&source).unwrap() == contents);
        assert!(fs::read(&dest).unwrap() == contents);
    }

    #[test]
    fn rollback_with_missing_audio_reports_failure_and_can_retry() {
        let fx = Fixture::new();
        let file = fx.wav("placed.wav", &[(Some(0), 3.0)]);
        let original = file_sha256(&file).unwrap();
        MOVE_FAIL_AT.set(Some(MoveStep::Placed));
        let error = import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        assert!(is_move_failpoint(&error));
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue.list(IMPORT_KIND).unwrap().remove(0);
        let dir = queue.job_dir(&job.id);
        let journal = MoveJournal::load(fx.lib.root(), &dir, MOVE_JOURNAL).unwrap();
        let dest = journal.dest.unwrap();
        let backup = fx.input.join("backup.wav");
        fs::rename(&dest, &backup).unwrap();
        assert!(!journal.staged.exists() && !file.exists());

        assert!(recover_moves(&fx.env()).unwrap().is_empty());
        assert!(dir.join(MOVE_JOURNAL).is_file());
        assert!(
            queue
                .get(&job.id)
                .unwrap()
                .error
                .unwrap()
                .contains("no verified copy is available to put back")
        );

        fs::rename(&backup, &dest).unwrap();
        let recovered = recover_moves(&fx.env()).unwrap();
        assert_eq!(recovered[0].outcome, MoveOutcome::RolledBack);
        assert_eq!(file_sha256(&file).unwrap(), original);
        assert!(!dir.join(MOVE_JOURNAL).exists());
    }

    #[test]
    fn a_placed_move_rolls_back_after_the_library_folder_moves() {
        let mut fx = Fixture::new();
        let file = fx.wav("placed.wav", &[(Some(0), 3.0)]);
        let content = fs::read(&file).unwrap();
        // The move stops inside the commit: the audio is in its meeting
        // folder, which has no meeting.json yet.
        MOVE_FAIL_AT.set(Some(MoveStep::Placed));
        import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        assert!(!file.exists());
        let old_root = fx.lib.root().to_owned();
        let queue = Queue::open(&old_root).unwrap();
        let dir = queue.job_dir(&queue.list(IMPORT_KIND).unwrap().remove(0).id);
        let journal_path = dir.join(MOVE_JOURNAL);
        let mut stored: serde_json::Value = fsutil::read_json(&journal_path).unwrap();
        // Stored relative to the library folder.
        let rel = PathBuf::from(stored["dest"].as_str().unwrap());
        assert!(rel.is_relative(), "{rel:?}");
        assert!(old_root.join(&rel).is_file());
        // An absolute path from an earlier build is read as is.
        let relative = stored["dest"].clone();
        stored["dest"] = serde_json::json!(old_root.join(&rel));
        fsutil::write_json_atomic(&journal_path, &stored).unwrap();
        let legacy = MoveJournal::load(&old_root, &dir, MOVE_JOURNAL).unwrap();
        assert_eq!(legacy.dest, Some(old_root.join(&rel)));
        stored["dest"] = relative;
        fsutil::write_json_atomic(&journal_path, &stored).unwrap();

        let new_root = fx._tmp.path().join("moved-library");
        fs::rename(&old_root, &new_root).unwrap();
        fx.lib = Library::open(&new_root).unwrap();
        let recovered = recover_moves(&fx.env()).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].outcome, MoveOutcome::RolledBack);
        // Found in the moved library and put back.
        assert_eq!(fs::read(&file).unwrap(), content);
        assert_eq!(meeting_folders(&new_root), 0);
        assert_eq!(count_audio(&new_root), 0);
    }

    #[test]
    fn the_last_failed_settlement_notes_where_the_audio_is() {
        let fx = Fixture::new();
        let gone = fx.input.join("gone");
        fs::create_dir_all(&gone).unwrap();
        let file = fx.wav("gone/stranded.wav", &[(Some(0), 3.0)]);
        MOVE_FAIL_AT.set(Some(MoveStep::Verified));
        import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        // Its folder is gone: every rollback fails to put the audio back.
        fs::remove_dir(&gone).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = queue.list(IMPORT_KIND).unwrap().remove(0).id;
        crate::testutil::assert_job_artifacts_listed(&queue.job_dir(&id));
        let staged = MoveJournal::load(fx.lib.root(), &queue.job_dir(&id), MOVE_JOURNAL)
            .unwrap()
            .staged;
        // Staged under the lease token of the attempt that moved it.
        assert!(
            staged
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("audio.") && n != "audio.wav"),
            "{staged:?}"
        );
        let note = format!("its audio is at {}", staged.display());
        let attempts = queue.get(&id).unwrap().attempts;
        recover_due_moves(&fx.env()).unwrap();
        let blocked = queue.get(&id).unwrap();
        assert_eq!(blocked.attempts, attempts);
        assert!(
            blocked
                .not_before
                .is_some_and(|at| at > broscribe_core::schema::now())
        );
        // Explicit recovery can override the backoff.
        for attempt in attempts + 1..=MAX_ATTEMPTS {
            recover_moves(&fx.env()).unwrap();
            let job = queue.get(&id).unwrap();
            assert_eq!((job.state, job.attempts), (JobState::Failed, attempt));
            let error = job.error.unwrap();
            assert!(error.starts_with("recovering an interrupted move failed"));
            // Noted by the settlement that used up the last attempt.
            assert_eq!(error.contains(&note), attempt == MAX_ATTEMPTS, "{error}");
        }
        // Noted once.
        let error = queue.get(&id).unwrap().error;
        recover_moves(&fx.env()).unwrap();
        assert_eq!(queue.get(&id).unwrap().error, error);
        assert!(staged.is_file());
    }

    #[test]
    fn rollback_restores_the_original_with_its_modification_time() {
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for copy in [false, true] {
            let fx = Fixture::new();
            let file = fx.wav("restore.wav", &[(Some(0), 3.0)]);
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(old)
                .unwrap();
            let content = fs::read(&file).unwrap();
            FORCE_COPY.set(copy);
            MOVE_FAIL_AT.set(Some(MoveStep::Verified));
            import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
            MOVE_FAIL_AT.set(None);
            FORCE_COPY.set(false);
            if copy {
                // The original went missing meanwhile: only the copy is left.
                fs::remove_file(&file).unwrap();
            } else {
                assert!(!file.exists());
            }
            let neighbor = file.with_file_name(".restore.wav.broscribe-restore");
            fs::write(&neighbor, b"unrelated synthetic file").unwrap();
            let recovered = recover_moves(&fx.env()).unwrap();
            assert_eq!(recovered[0].outcome, MoveOutcome::RolledBack, "copy={copy}");
            assert_eq!(fs::read(&file).unwrap(), content);
            assert_eq!(fs::read(&neighbor).unwrap(), b"unrelated synthetic file");
            assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), old);
            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = queue.list(IMPORT_KIND).unwrap().remove(0);
            assert_eq!(count_audio(&queue.job_dir(&job.id)), 0);
            let dir = file.parent().unwrap();
            assert_eq!(
                fs::read_dir(dir)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .filter(|e| e
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".broscribe-restore-"))
                    .count(),
                0
            );
        }
    }

    #[test]
    fn recover_moves_finishes_an_analyzed_meeting_before_removing_job() {
        let fx = Fixture::new();
        let file = fx.wav("unfinished.wav", &[(Some(0), 3.0)]);
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::ImportAfterSave));
        import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        let recovered = recover_moves(&fx.env()).unwrap();
        let id = recovered[0].meeting_id.as_ref().unwrap();
        assert_eq!(
            fx.lib.load_meeting(id).unwrap().processing.status,
            ProcessingStatus::Done
        );
        assert!(
            Queue::open(fx.lib.root())
                .unwrap()
                .list(IMPORT_KIND)
                .unwrap()
                .is_empty()
        );
    }
    use crate::testutil::{Fixture, models};
    use broscribe_core::index::SearchQuery;

    #[test]
    fn single_import_end_to_end_then_dedupe() {
        let fx = Fixture::new();
        let file = fx.wav(
            "Design review.wav",
            &[(Some(0), 4.0), (Some(1), 4.0), (Some(0), 2.0)],
        );
        let mut m = models();
        let out = import_file(&fx.env(), &mut m, &file, &ImportOptions::default()).unwrap();
        assert!(!out.already_exists);
        assert_eq!(out.speakers, 2);
        assert_eq!(out.title.as_deref(), Some("Design review"));
        let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
        assert_eq!(meeting.processing.status, ProcessingStatus::Done);
        assert_eq!(
            meeting.models.speaker_embedding.as_deref(),
            Some("nemo-titanet-large")
        );
        let dir = fx.lib.meeting_dir(&out.meeting_id).unwrap();
        assert!(dir.join(paths::MEETING_MD).is_file());
        assert!(dir.join("audio.wav").is_file());
        let md = std::fs::read_to_string(dir.join(paths::MEETING_MD)).unwrap();
        // The fake ASR spreads "hello world" over the speech: "hello" falls
        // in the first voice's turn, "world" mostly in the second's.
        assert!(md.contains("Voice 1: hello"), "{md}");
        assert!(md.contains("Voice 2: world"), "{md}");
        let index = Index::open_readonly(fx.lib.root()).unwrap();
        let hits = index
            .search(&SearchQuery {
                text: Some("hello".into()),
                ..SearchQuery::default()
            })
            .unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].meeting_id, out.meeting_id);
        assert!(
            Queue::open(fx.lib.root())
                .unwrap()
                .list(IMPORT_KIND)
                .unwrap()
                .is_empty()
        );

        // Same content again: the existing meeting, no new one.
        let copy = fx.input.join("again.wav");
        std::fs::copy(&file, &copy).unwrap();
        let again = import_file(&fx.env(), &mut m, &copy, &ImportOptions::default()).unwrap();
        assert!(again.already_exists);
        assert_eq!(again.meeting_id, out.meeting_id);
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
    }

    #[test]
    fn a_file_replaced_during_its_import_in_place_is_not_saved() {
        let mut fx = Fixture::new();
        let file = fx.wav("call.wav", &[(Some(0), 4.0)]);
        let other = fx.wav("other.wav", &[(Some(1), 4.0)]);
        fx.chain = broscribe_platform::DecoderChain::new(vec![Box::new(
            crate::testutil::ReplacedOnRead(other),
        )]);
        let options = ImportOptions {
            handling: Some(Handling::Reference),
            ..Default::default()
        };
        let error = import_file(&fx.env(), &mut models(), &file, &options).unwrap_err();
        assert!(broscribe_core::ops::is_recording_changed(&error), "{error}");
        assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
    }

    #[test]
    fn reference_handling_keeps_the_file_in_place() {
        let fx = Fixture::new();
        let file = fx.wav("ref.wav", &[(Some(1), 3.0)]);
        let mut m = models();
        let opts = ImportOptions {
            handling: Some(Handling::Reference),
            title: Some("Kept in place".into()),
            ..ImportOptions::default()
        };
        let out = import_file(&fx.env(), &mut m, &file, &opts).unwrap();
        let meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
        let rec = meeting.recording.as_ref().unwrap();
        assert_eq!(rec.handling, Handling::Reference);
        assert_eq!(rec.state, RecordingState::Available);
        assert_eq!(rec.path, absolute(&file).unwrap());
        assert_eq!(
            rec.original_path.as_deref(),
            Some(absolute(&file).unwrap().as_path())
        );
        assert_eq!(
            fx.lib.meeting_audio_path(&meeting).unwrap(),
            Some(rec.path.clone())
        );
        let dir = fx.lib.meeting_dir(&out.meeting_id).unwrap();
        assert!(!dir.join("audio.wav").exists());
        assert_eq!(meeting.title.as_deref(), Some("Kept in place"));
        assert_eq!(meeting.title_source, Some(TitleSource::User));
    }

    fn move_opts() -> ImportOptions {
        ImportOptions {
            handling: Some(Handling::Move),
            ..ImportOptions::default()
        }
    }

    #[test]
    fn managed_move_copies_instead_of_renaming() {
        let target = Fixture::new();
        let source = Fixture::new();
        let file = source.wav("managed.wav", &[(Some(0), 3.0)]);
        let imported = import_file(
            &source.env(),
            &mut models(),
            &file,
            &ImportOptions::default(),
        )
        .unwrap();
        let dir = source.lib.meeting_dir(&imported.meeting_id).unwrap();
        let audio = dir.join("audio.wav");
        for dir in [paths::PEOPLE_DIR, paths::QUEUE_DIR, paths::INDEX_DIR] {
            fs::remove_dir_all(source.lib.root().join(dir)).unwrap();
        }
        let before = file_sha256(&audio).unwrap();
        let out = import_file(&target.env(), &mut models(), &audio, &move_opts()).unwrap();
        assert_eq!(file_sha256(&audio).unwrap(), before);
        assert!(out.copied_from_managed_storage);
        let meeting = target.lib.load_meeting(&out.meeting_id).unwrap();
        let recording = meeting.recording.unwrap();
        assert_eq!(recording.handling, Handling::Copy);
        assert!(recording.original_path.is_none());
    }

    #[test]
    fn legacy_copied_move_recovery_keeps_managed_source() {
        let fx = Fixture::new();
        let file = fx.wav("legacy.wav", &[(Some(0), 3.0)]);
        let before = file_sha256(&file).unwrap();
        FORCE_COPY.set(true);
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        let result = import_file(&fx.env(), &mut models(), &file, &move_opts());
        FORCE_COPY.set(false);
        MOVE_FAIL_AT.set(None);
        assert!(is_move_failpoint(&result.unwrap_err()));

        // Simulate an older journal that was written without knowing this cache.
        let lib = fx.lib.clone().with_managed_media_roots([fx.input.clone()]);
        let env = Env {
            lib: &lib,
            ..fx.env()
        };
        let recovered = recover_moves(&env).unwrap();
        assert_eq!(recovered[0].outcome, MoveOutcome::Completed);
        assert_eq!(file_sha256(&file).unwrap(), before);
        assert!(recovered[0].source_kept_in_managed_storage);
        assert!(recover_moves(&env).unwrap().is_empty());
    }

    fn count_files(dir: &Path, matches: &impl Fn(&Path) -> bool) -> usize {
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        entries
            .map(|e| e.unwrap().path())
            .map(|p| {
                if p.is_dir() {
                    count_files(&p, matches)
                } else {
                    usize::from(matches(&p))
                }
            })
            .sum()
    }

    /// Files named `name` anywhere below `dir` (hidden folders included).
    fn count_named(dir: &Path, name: &str) -> usize {
        count_files(dir, &|p| p.file_name().is_some_and(|n| n == name))
    }

    /// Audio files (`audio.*` naming a WAV, staged parts included) anywhere
    /// below `dir`.
    fn count_audio(dir: &Path) -> usize {
        count_files(dir, &|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("audio.") && n.contains(".wav"))
        })
    }

    /// An import job of `file` claimed by a holder whose process then died
    /// (lease `stale`), then taken over by this process (lease `current`).
    fn overlapping_leases(fx: &Fixture, file: &Path) -> (LeaseHandle, LeaseHandle) {
        let (sha, _) = file_sha256(file).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, serde_json::json!({})))
            .unwrap();
        let gone = broscribe_platform::fakes::FakeProcessProbe::new(4242);
        let stale = queue.claim(&fx.lib, &id, &gone).unwrap().unwrap();
        let current = queue.claim(&fx.lib, &id, &fx.probe).unwrap().unwrap();
        assert_ne!(stale.token(), current.token());
        (stale, current)
    }

    #[test]
    fn staged_audio_keeps_owner_only_permissions_for_read_only_source() {
        let fx = Fixture::new();
        let file = fx.wav("read-only-source.wav", &[(Some(0), 3.0)]);
        let original = fs::metadata(&file).unwrap().permissions();
        let mut read_only = original.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&file, read_only).unwrap();
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let staged = stage_audio(&fx.lib, &lease, &file, Handling::Copy, "wav");
        fs::set_permissions(&file, original).unwrap();
        let permissions = fs::metadata(&staged.unwrap().unwrap().path)
            .unwrap()
            .permissions();
        assert!(!permissions.readonly());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(permissions.mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn r61_import_staging_has_a_durable_mark_before_meeting_commit() {
        let fx = Fixture::new();
        let file = fx.wav("interrupted-copy.wav", &[(Some(0), 3.0)]);
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let staged = stage_audio(&fx.lib, &lease, &file, Handling::Copy, "wav")
            .unwrap()
            .unwrap();
        let partial = lease.job_dir().join("audio.interrupted.wav");
        lease.reserve_stage(&fx.lib, &partial).unwrap();
        fs::write(&partial, b"synthetic partial copy").unwrap();
        let job = Queue::open(fx.lib.root()).unwrap().get(lease.id()).unwrap();
        let mark = broscribe_core::ledger::full_file_mark(&staged.path).unwrap();
        assert_eq!(
            job.owned_files
                .get(staged.path.file_name().unwrap().to_str().unwrap()),
            Some(&mark)
        );
        let cleaned = broscribe_core::queue::clean_job_dir(&job, &lease.job_dir(), true).unwrap();
        assert_eq!(cleaned.left.as_slice(), std::slice::from_ref(&partial));
        assert!(!staged.path.exists() && partial.is_file());
    }

    /// Fable r39: a Copy import whose copy fails after creating its stage
    /// (here: the source cannot be read) leaves no partial file behind.
    #[test]
    #[cfg(unix)]
    fn r62_failed_copy_leaves_no_partial_stage() {
        let fx = Fixture::new();
        let file = fx.wav("unreadable-copy.wav", &[(Some(0), 3.0)]);
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let unreadable = fx.input.join("a-folder-not-audio");
        fs::create_dir(&unreadable).unwrap();
        stage_audio(&fx.lib, &lease, &unreadable, Handling::Copy, "wav").unwrap_err();
        let staged = staged_audio_path(&lease, "wav");
        assert!(!staged.exists(), "a failed copy left {}", staged.display());
        let job = Queue::open(fx.lib.root()).unwrap().get(lease.id()).unwrap();
        let cleaned = broscribe_core::queue::clean_job_dir(&job, &lease.job_dir(), true).unwrap();
        assert!(cleaned.left.is_empty(), "{:?}", cleaned.left);
    }

    /// Astra A r39-5: a stage replaced after sealing is never published,
    /// and dropping the stage never removes the replacement.
    #[test]
    fn r63_a_stage_replaced_before_commit_is_never_published_or_removed() {
        let fx = Fixture::new();
        let file = fx.wav("replaced-stage.wav", &[(Some(0), 3.0)]);
        let (sha, bytes) = file_sha256(&file).unwrap();
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let staged = stage_audio(&fx.lib, &lease, &file, Handling::Copy, "wav")
            .unwrap()
            .unwrap();
        // Restored over the stage with identical bytes: another file.
        let restored = staged.path.clone();
        fs::remove_file(&restored).unwrap();
        fs::copy(&file, &restored).unwrap();
        // Verification reads the stage's own handle, not the name.
        staged.verify(&file, &sha, bytes).unwrap();
        let dir = fx.lib.root().join("r63-synthetic-meeting");
        fs::create_dir(&dir).unwrap();
        let error = staged.place(&dir, "wav").unwrap_err();
        assert!(
            error.to_string().contains("changed before it was saved"),
            "{error}"
        );
        assert!(!dir.join("audio.wav").exists());
        drop(staged);
        assert_eq!(file_sha256(&restored).unwrap(), (sha, bytes));
        let job = Queue::open(fx.lib.root()).unwrap().get(lease.id()).unwrap();
        let cleaned = broscribe_core::queue::clean_job_dir(&job, &lease.job_dir(), true).unwrap();
        assert!(cleaned.left.contains(&restored), "{:?}", cleaned.left);
        assert!(restored.is_file());
    }

    #[test]
    fn r65_stage_publish_refuses_an_edit_outside_the_sampled_mark() {
        use std::io::{SeekFrom, Write as _};

        let fx = Fixture::new();
        let file = fx.wav("edited-stage.wav", &[(Some(0), 3.0)]);
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let stage = StagedAudio::reserve(&fx.lib, &lease, "m4a").unwrap();
        stage
            .encode(&fx.lib, &lease, |out| {
                fs::write(out, vec![0; 3 << 20]).map_err(|e| Error::io_at(out, e))?;
                let mut f = File::open(out).map_err(|e| Error::io_at(out, e))?;
                broscribe_core::fsutil::note_published_output(out, &mut f)
            })
            .unwrap();
        let mut edited = fs::OpenOptions::new()
            .write(true)
            .open(&stage.path)
            .unwrap();
        edited.seek(SeekFrom::Start(3 << 19)).unwrap();
        edited.write_all(b"edited").unwrap();
        assert_ne!(
            ledger::full_file_mark(&stage.path).ok().as_ref(),
            stage.mark()
        );
        let dest = fx.input.join("final.m4a");
        assert!(stage.publish(&dest).is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn r65_move_keeps_source_saved_during_analysis() {
        struct SaveDuringAnalysis(PathBuf);
        impl crate::ProgressSink for SaveDuringAnalysis {
            fn say(&self, line: std::fmt::Arguments<'_>) {
                if line.to_string().contains(": analyzing ") {
                    fs::write(&self.0, b"synthetic replacement").unwrap();
                }
            }
        }
        let fx = Fixture::new();
        let source = fx.wav("edited-source.wav", &[(Some(0), 3.0)]);
        let progress = SaveDuringAnalysis(source.clone());
        let mut env = fx.env();
        env.progress = Some(&progress);
        assert!(import_file(&env, &mut models(), &source, &move_opts()).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"synthetic replacement");
        assert_eq!(count_audio(fx.lib.root()), 0);
    }

    /// Astra A r39-6: the encoder writes in a fresh private folder; the
    /// stage is that very output (identity recorded, mark from its handle)
    /// and the folder is gone afterwards.
    #[test]
    fn r63_encoder_output_becomes_the_stage_through_its_own_handle() {
        let fx = Fixture::new();
        let file = fx.wav("encoded.wav", &[(Some(0), 3.0)]);
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let stage = StagedAudio::reserve(&fx.lib, &lease, "m4a").unwrap();
        let mut private = None;
        stage
            .encode(&fx.lib, &lease, |out| {
                let folder = out.parent().unwrap().to_owned();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let mode = fs::metadata(&folder).unwrap().permissions().mode();
                    assert_eq!(mode & 0o777, 0o700);
                }
                assert_ne!(folder, lease.job_dir());
                private = Some(folder);
                fs::write(out, b"synthetic encoded audio").unwrap();
                let mut f = File::open(out).unwrap();
                broscribe_core::fsutil::note_published_output(out, &mut f).unwrap();
                Ok(())
            })
            .unwrap();
        let private = private.unwrap();
        assert!(!private.exists(), "the private folder stays");
        assert_eq!(fs::read(&stage.path).unwrap(), b"synthetic encoded audio");
        let job = Queue::open(fx.lib.root()).unwrap().get(lease.id()).unwrap();
        let name = stage.path.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            job.owned_files.get(name),
            Some(&ledger::full_bytes_mark(b"synthetic encoded audio"))
        );
        let opened = File::open(&stage.path).unwrap();
        assert_eq!(
            job.stage_ids.get(name).copied(),
            Some(cleanup::FileIdentity::from_file(&opened).unwrap())
        );
        assert_eq!(job.owned_files.len(), 1, "{:?}", job.owned_files);
    }

    /// Astra A r39-6: a file restored at the stage name while the encoder
    /// runs is never adopted, marked or removed; the encoder's own output
    /// and private folder go.
    #[test]
    fn r63_a_file_restored_at_the_stage_name_during_encoding_is_never_adopted() {
        let fx = Fixture::new();
        let file = fx.wav("encoded-restored.wav", &[(Some(0), 3.0)]);
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let stage = StagedAudio::reserve(&fx.lib, &lease, "m4a").unwrap();
        let restored = stage.path.clone();
        let mut private = None;
        let error = stage
            .encode(&fx.lib, &lease, |out| {
                private = Some(out.parent().unwrap().to_owned());
                fs::write(out, b"synthetic encoded audio").unwrap();
                let mut f = File::open(out).unwrap();
                broscribe_core::fsutil::note_published_output(out, &mut f).unwrap();
                fs::write(&restored, b"synthetic restored file").unwrap();
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, Error::AlreadyExists(_)), "{error}");
        assert!(stage.mark().is_none());
        drop(stage);
        assert_eq!(fs::read(&restored).unwrap(), b"synthetic restored file");
        assert!(!private.unwrap().exists());
        let job = Queue::open(fx.lib.root()).unwrap().get(lease.id()).unwrap();
        let cleaned = broscribe_core::queue::clean_job_dir(&job, &lease.job_dir(), true).unwrap();
        assert_eq!(cleaned.left, vec![restored.clone()]);
        assert!(restored.is_file());
    }

    #[test]
    fn r63_already_exists_cleans_proven_output_but_preserves_modified_or_swapped_private_output() {
        // Case 1: encoder emits publication proof and destination already exists ->
        // verified output and private folder are removed; restored file and error stay.
        let fx = Fixture::new();
        let file = fx.wav("proven-restored.wav", &[(Some(0), 3.0)]);
        let (_stale, lease) = overlapping_leases(&fx, &file);
        let stage = StagedAudio::reserve(&fx.lib, &lease, "m4a").unwrap();
        let restored = stage.path.clone();
        let mut private = None;
        let error = stage
            .encode(&fx.lib, &lease, |out| {
                private = Some(out.parent().unwrap().to_owned());
                fs::write(out, b"synthetic proven audio").unwrap();
                let mut f = File::open(out).unwrap();
                broscribe_core::fsutil::note_published_output(out, &mut f).unwrap();
                fs::write(&restored, b"synthetic restored file").unwrap();
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, Error::AlreadyExists(_)), "{error}");
        assert!(stage.mark().is_none());
        drop(stage);
        assert_eq!(fs::read(&restored).unwrap(), b"synthetic restored file");
        assert!(!private.unwrap().exists());

        // Case 2: encoder output changes after publication proof while destination also
        // exists -> proof divergence refuses adoption and preserves both files untouched.
        let fx2 = Fixture::new();
        let file2 = fx2.wav("diverged-restored.wav", &[(Some(0), 3.0)]);
        let (_stale2, lease2) = overlapping_leases(&fx2, &file2);
        let stage2 = StagedAudio::reserve(&fx2.lib, &lease2, "m4a").unwrap();
        let restored2 = stage2.path.clone();
        let mut private_out = None;
        let error2 = stage2
            .encode(&fx2.lib, &lease2, |out| {
                private_out = Some(out.to_owned());
                fs::write(out, b"synthetic proven audio").unwrap();
                let mut f = File::open(out).unwrap();
                broscribe_core::fsutil::note_published_output(out, &mut f).unwrap();
                fs::write(out, b"synthetic altered replacement").unwrap();
                fs::write(&restored2, b"synthetic restored file 2").unwrap();
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error2, Error::InvalidInput(_)), "{error2}");
        drop(stage2);
        let private_out = private_out.unwrap();
        assert_eq!(
            fs::read(&private_out).unwrap(),
            b"synthetic altered replacement"
        );
        assert_eq!(fs::read(&restored2).unwrap(), b"synthetic restored file 2");

        // Case 3: private folder swapped with a symlink to an outside directory during
        // encode -> refuses adoption and never unlinks target or removes symlink.
        #[cfg(unix)]
        {
            let fx3 = Fixture::new();
            let file3 = fx3.wav("linked-private.wav", &[(Some(0), 3.0)]);
            let (_stale3, lease3) = overlapping_leases(&fx3, &file3);
            let stage3 = StagedAudio::reserve(&fx3.lib, &lease3, "m4a").unwrap();
            let restored3 = stage3.path.clone();
            let outside = fx3.input.join("outside-private");
            fs::create_dir_all(&outside).unwrap();
            let mut outside_file = None;
            let error3 = stage3
                .encode(&fx3.lib, &lease3, |out| {
                    let private_dir = out.parent().unwrap().to_owned();
                    let name = out.file_name().unwrap().to_owned();
                    let target = outside.join(&name);
                    fs::write(&target, b"synthetic outside audio").unwrap();
                    outside_file = Some(target);
                    fs::remove_dir(&private_dir).unwrap();
                    std::os::unix::fs::symlink(&outside, &private_dir).unwrap();
                    fs::write(&restored3, b"synthetic restored file 3").unwrap();
                    Ok(())
                })
                .unwrap_err();
            assert!(matches!(error3, Error::InvalidInput(_)), "{error3}");
            drop(stage3);
            assert_eq!(
                fs::read(outside_file.unwrap()).unwrap(),
                b"synthetic outside audio"
            );
            assert_eq!(fs::read(&restored3).unwrap(), b"synthetic restored file 3");
        }
    }

    /// Fable r39 (b)+(c): a copy killed part-way (agent shutdown) is
    /// removed by the next attempt while its name still holds the file that
    /// attempt created; a leftover it cannot prove its own stays and is
    /// reported in Activity.
    #[test]
    fn r63_retry_clears_a_killed_copy_and_reports_an_unverifiable_one() {
        use std::io::Write as _;
        let fx = Fixture::new();
        let file = fx.wav("killed-copy.wav", &[(Some(0), 3.0)]);
        let (sha, _) = file_sha256(&file).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, serde_json::json!({})))
            .unwrap();
        let gone = broscribe_platform::fakes::FakeProcessProbe::new(4242);
        let killed = queue.claim(&fx.lib, &id, &gone).unwrap().unwrap();
        let killed_copy = |ext: &str| {
            let stage = StagedAudio::reserve(&fx.lib, &killed, ext).unwrap();
            let mut partial = stage.create(&fx.lib, &killed).unwrap();
            partial.write_all(b"synthetic partial copy").unwrap();
            stage.path.clone()
        };
        let cleared = killed_copy("wav");
        let replaced = killed_copy("2.wav");
        // Write to a sibling path before renaming over `replaced` so Linux
        // cannot immediately reuse the freed inode for the replacement file.
        let replacement = replaced.with_extension("replacement");
        fs::write(&replacement, b"synthetic partial copy").unwrap();
        fs::rename(&replacement, &replaced).unwrap();
        drop(killed);

        let kept = std::sync::Mutex::new(Vec::<PathBuf>::new());
        struct Capture<'a>(&'a std::sync::Mutex<Vec<PathBuf>>);
        impl crate::ProgressSink for Capture<'_> {
            fn say(&self, _line: std::fmt::Arguments<'_>) {}
            fn kept_audio(&self, path: &Path, _reason: &str) {
                self.0.lock().unwrap().push(path.to_owned());
            }
        }
        let progress = Capture(&kept);
        let mut env = fx.env();
        env.progress = Some(&progress);
        let opts = ImportOptions {
            handling: Some(Handling::Copy),
            ..ImportOptions::default()
        };
        import_file(&env, &mut models(), &file, &opts).unwrap();
        assert!(!cleared.exists(), "the killed copy stays");
        assert_eq!(fs::read(&replaced).unwrap(), b"synthetic partial copy");
        assert!(kept.lock().unwrap().contains(&replaced));
        let activity =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, broscribe_core::schema::now())
                .unwrap();
        let details = &activity.cleanup_details["recording-recovery"].text;
        assert!(details.contains("audio."), "{details}");
        let job = queue.get(&id).unwrap();
        let name = cleared.file_name().unwrap().to_str().unwrap();
        assert!(!job.owned_files.contains_key(name) && !job.stage_ids.contains_key(name));
    }

    #[test]
    fn overlapping_copy_attempts_stage_and_clean_only_their_own_audio() {
        let fx = Fixture::new();
        let file = fx.wav("overlap.wav", &[(Some(0), 3.0)]);
        let (sha, bytes) = file_sha256(&file).unwrap();
        let (stale, current) = overlapping_leases(&fx, &file);
        let mine = stage_audio(&fx.lib, &current, &file, Handling::Copy, "wav")
            .unwrap()
            .unwrap();
        // A holder that lost its lease before reserving scratch creates no file.
        let error = stage_audio(&fx.lib, &stale, &file, Handling::Copy, "wav").unwrap_err();
        assert!(matches!(error, Error::LeaseLost(_)));
        assert!(!staged_audio_path(&stale, "wav").exists());
        assert_eq!(mine.sha256().unwrap(), (sha.clone(), bytes));
        mine.verify(&file, &sha, bytes).unwrap();
        assert!(mine.path.exists());
        drop(stale);
        current.release(&fx.lib).unwrap();
    }

    #[test]
    fn a_holder_that_lost_a_move_never_journals_moves_or_settles_it() {
        let fx = Fixture::new();
        let file = fx.wav("overlap-move.wav", &[(Some(0), 3.0)]);
        let source = absolute(&file).unwrap();
        let content = fs::read(&source).unwrap();
        let (sha, bytes) = file_sha256(&source).unwrap();
        let (stale, current) = overlapping_leases(&fx, &file);
        let job_dir = current.job_dir();
        // The stale holder can neither journal nor take the original away.
        let lost = stage_move(&fx.env(), &stale, &source, &sha, bytes, "wav").unwrap_err();
        assert!(matches!(lost, Error::LeaseLost(_)), "{lost}");
        assert_eq!(fs::read(&source).unwrap(), content);
        assert!(!job_dir.join(MOVE_JOURNAL).exists());
        let journal = stage_move(&fx.env(), &current, &source, &sha, bytes, "wav")
            .unwrap()
            .unwrap();
        assert_eq!(journal.staged, staged_audio_path(&current, "wav"));
        // A second move never journals over the one in flight.
        stage_move(&fx.env(), &current, &source, &sha, bytes, "wav").unwrap_err();
        // Nor does the stale holder's settlement touch the current move.
        assert!(matches!(
            settle_move(&fx.env(), &stale, false),
            Err(Error::LeaseLost(_))
        ));
        let kept = MoveJournal::load(fx.lib.root(), &job_dir, MOVE_JOURNAL).unwrap();
        assert_eq!(kept.staged, journal.staged);
        assert_eq!(file_sha256(&kept.staged).unwrap(), (sha, bytes));
        // The current holder still settles its own move: the file goes back.
        let settled = settle_move(&fx.env(), &current, false).unwrap().unwrap();
        assert_eq!(settled.outcome, MoveOutcome::RolledBack);
        assert_eq!(fs::read(&source).unwrap(), content);
        drop(stale);
        current.release(&fx.lib).unwrap();
    }

    #[test]
    fn a_damaged_same_size_library_copy_never_deletes_the_original() {
        let fx = Fixture::new();
        let file = fx.wav("damaged.wav", &[(Some(1), 3.0), (Some(2), 3.0)]);
        let source = absolute(&file).unwrap();
        let content = fs::read(&source).unwrap();
        FORCE_COPY.set(true);
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        let err = import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        FORCE_COPY.set(false);
        assert!(is_move_failpoint(&err), "{err}");
        // Published, original still there; the library copy is then damaged
        // without changing its size.
        let meeting = fx.lib.list_meeting_dirs().unwrap().remove(0);
        let placed = meeting.join("audio.wav");
        let mut damaged = fs::read(&placed).unwrap();
        let last = damaged.len() - 1;
        damaged[last] ^= 0xff;
        fs::write(&placed, &damaged).unwrap();
        assert_eq!(fs::metadata(&placed).unwrap().len(), content.len() as u64);
        let recovered = recover_moves(&fx.env()).unwrap();
        assert!(
            recovered.is_empty(),
            "damaged library copy must not settle as Completed: {recovered:?}"
        );
        assert_eq!(count_named(fx.lib.root(), MOVE_JOURNAL), 1);
        assert_eq!(fs::read(&source).unwrap(), content, "original deleted");
    }

    #[test]
    fn an_unreadable_neighbor_never_blocks_imports_but_is_never_duplicated() {
        let fx = Fixture::new();
        let first = fx.wav("first.wav", &[(Some(0), 3.0)]);
        let out = import_file(&fx.env(), &mut models(), &first, &ImportOptions::default()).unwrap();
        let dir = fx.lib.meeting_dir(&out.meeting_id).unwrap();
        fs::write(dir.join(paths::MEETING_JSON), b"{ unreadable").unwrap();
        // Another file imports.
        let other = fx.wav("other.wav", &[(Some(1), 4.0)]);
        import_file(&fx.env(), &mut models(), &other, &ImportOptions::default()).unwrap();
        // The same content may be the unreadable meeting: refused, not doubled.
        let again = fx.input.join("again.wav");
        fs::copy(&first, &again).unwrap();
        let error =
            import_file(&fx.env(), &mut models(), &again, &ImportOptions::default()).unwrap_err();
        assert_eq!(error.code(), "invalid_input", "{error}");
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 2);
    }

    #[test]
    fn an_unreadable_meeting_without_its_audio_is_refused_not_duplicated() {
        let fx = Fixture::new();
        let reference = ImportOptions {
            handling: Some(Handling::Reference),
            ..ImportOptions::default()
        };
        let copy = ImportOptions {
            handling: Some(Handling::Copy),
            ..ImportOptions::default()
        };
        // A reference keeps no audio in its folder; this copy lost its own.
        let referenced = fx.wav("referenced.wav", &[(Some(0), 3.0)]);
        let out = import_file(&fx.env(), &mut models(), &referenced, &reference).unwrap();
        let referenced_dir = fx.lib.meeting_dir(&out.meeting_id).unwrap();
        let copied = fx.wav("copied.wav", &[(Some(1), 4.0)]);
        let out = import_file(&fx.env(), &mut models(), &copied, &copy).unwrap();
        let copied_dir = fx.lib.meeting_dir(&out.meeting_id).unwrap();
        let mut removed = 0;
        for entry in fs::read_dir(&copied_dir).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("audio."))
            {
                fs::remove_file(path).unwrap();
                removed += 1;
            }
        }
        assert_eq!(removed, 1);
        for dir in [&referenced_dir, &copied_dir] {
            fs::write(dir.join(paths::MEETING_JSON), b"{ unreadable").unwrap();
        }
        // Each original again: its unreadable meeting is reported, not doubled.
        for (file, dir) in [(&referenced, &referenced_dir), (&copied, &copied_dir)] {
            let error = import_file(&fx.env(), &mut models(), file, &reference).unwrap_err();
            assert_eq!(error.code(), "invalid_input", "{error}");
            assert!(
                error.to_string().contains(&dir.display().to_string()),
                "{error}"
            );
        }
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 2);
        // Neither blocks other content.
        let other = fx.wav("other.wav", &[(Some(2), 4.0)]);
        import_file(&fx.env(), &mut models(), &other, &reference).unwrap();
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 3);
    }

    #[test]
    fn an_unreadable_meeting_nothing_rules_out_blocks_imports_until_repaired() {
        let fx = Fixture::new();
        let first = fx.wav("first.wav", &[(Some(0), 3.0)]);
        let out = import_file(&fx.env(), &mut models(), &first, &ImportOptions::default()).unwrap();
        let dir = fx.lib.meeting_dir(&out.meeting_id).unwrap();
        fs::write(dir.join(paths::MEETING_JSON), b"{ unreadable").unwrap();
        // Without its meeting.md nothing proves it is another meeting.
        fs::remove_file(dir.join(paths::MEETING_MD)).unwrap();
        let other = fx.wav("other.wav", &[(Some(1), 4.0)]);
        let error =
            import_file(&fx.env(), &mut models(), &other, &ImportOptions::default()).unwrap_err();
        assert_eq!(error.code(), "invalid_input", "{error}");
        let message = error.to_string();
        assert!(message.contains(&dir.display().to_string()), "{message}");
        assert!(message.contains("rule out"), "{message}");
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
        // Removing the damaged meeting.json, as the refusal says, unblocks it.
        fs::remove_file(dir.join(paths::MEETING_JSON)).unwrap();
        import_file(&fx.env(), &mut models(), &other, &ImportOptions::default()).unwrap();
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
        assert_eq!(meeting_folders(fx.lib.root()), 2);
    }

    /// Folders `YYYY/MM/<meeting>` on disk, with or without `meeting.json`.
    fn meeting_folders(root: &Path) -> usize {
        let digits = |p: &Path, n: usize| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.len() == n && s.bytes().all(|b| b.is_ascii_digit()))
        };
        let dirs = |p: &Path| -> Vec<PathBuf> {
            fs::read_dir(p)
                .map(|it| {
                    it.map(|e| e.unwrap().path())
                        .filter(|p| p.is_dir())
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut n = 0;
        for year in dirs(root).into_iter().filter(|p| digits(p, 4)) {
            for month in dirs(&year).into_iter().filter(|p| digits(p, 2)) {
                n += dirs(&month).len();
            }
        }
        n
    }

    /// The file now lives only in its meeting folder, intact, and nothing
    /// of the move is left behind.
    fn assert_moved(fx: &Fixture, id: &MeetingId, source: &Path, sha: &str) {
        assert!(!source.exists(), "original still at {}", source.display());
        let m = fx.lib.load_meeting(id).unwrap();
        let rec = m.recording.as_ref().unwrap();
        assert_eq!(rec.handling, Handling::Move);
        assert_eq!(rec.state, RecordingState::Available);
        assert_eq!(rec.original_path.as_deref(), Some(source));
        let audio = fx.lib.meeting_audio_path(&m).unwrap().unwrap();
        assert_eq!(file_sha256(&audio).unwrap().0, sha);
        assert_eq!(meeting_folders(fx.lib.root()), 1);
        assert_eq!(count_named(fx.lib.root(), MOVE_JOURNAL), 0);
        assert_eq!(count_audio(fx.lib.root()), 1);
    }

    /// r42 A42-1, C42-1: a same-length edit to the middle of the saved copy
    /// after its full digest (past the sampled mark) keeps the original and
    /// the journal, in a copied Move and in an interrupted one's recovery.
    #[cfg(unix)]
    #[test]
    fn r68_move_reverifies_destination_after_permissions_change() {
        use std::os::unix::fs::PermissionsExt as _;
        let fx = Fixture::new();
        let file = fx.wav("metadata.wav", &[(Some(0), 3.0)]);
        let lib = fx.lib.clone();
        FORCE_COPY.set(true);
        BEFORE_SOURCE_UNLINK.set(Some(Box::new(move || {
            let audio = lib.list_meeting_dirs().unwrap()[0].join("audio.wav");
            let mode = fs::metadata(&audio).unwrap().permissions().mode();
            fs::set_permissions(audio, fs::Permissions::from_mode(mode ^ 0o100)).unwrap();
        })));
        let result = import_file(&fx.env(), &mut models(), &file, &move_opts());
        FORCE_COPY.set(false);
        BEFORE_SOURCE_UNLINK.set(None);
        assert!(result.is_ok(), "{result:?}");
        assert!(!file.exists());
        assert_eq!(count_named(fx.lib.root(), MOVE_JOURNAL), 0);
    }

    #[test]
    fn r67_move_keeps_original_when_destination_middle_changes_before_unlink() {
        for interrupted in [false, true] {
            let fx = Fixture::new();
            // Over 2 MiB, so the sampled mark never sees the middle.
            let file = fx.wav("long.wav", &[(Some(1), 40.0), (Some(2), 40.0)]);
            let source = absolute(&file).unwrap();
            let original = fs::read(&source).unwrap();
            let lib = fx.lib.clone();
            let edit_middle = move || {
                use std::io::{Seek as _, Write as _};
                let audio = lib.list_meeting_dirs().unwrap()[0]
                    .read_dir()
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p.extension().is_some_and(|x| x == "wav"))
                    .unwrap();
                let mut f = fs::OpenOptions::new().write(true).open(&audio).unwrap();
                let len = f.metadata().unwrap().len();
                f.seek(std::io::SeekFrom::Start(len / 2)).unwrap();
                f.write_all(b"edited in the middle").unwrap();
            };
            FORCE_COPY.set(true);
            let result = if interrupted {
                MOVE_FAIL_AT.set(Some(MoveStep::Committed));
                let err = import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
                MOVE_FAIL_AT.set(None);
                assert!(is_move_failpoint(&err));
                BEFORE_SOURCE_UNLINK.set(Some(Box::new(edit_middle)));
                recover_moves(&fx.env()).map(|done| done.is_empty())
            } else {
                BEFORE_SOURCE_UNLINK.set(Some(Box::new(edit_middle)));
                import_file(&fx.env(), &mut models(), &file, &move_opts()).map(|_| false)
            };
            FORCE_COPY.set(false);
            BEFORE_SOURCE_UNLINK.set(None);
            assert!(
                result.as_ref().is_err() || result.as_ref().is_ok_and(|none| *none),
                "interrupted={interrupted}: {result:?}"
            );
            assert_eq!(fs::read(&source).unwrap(), original, "the original stays");
            assert_eq!(
                count_named(fx.lib.root(), MOVE_JOURNAL),
                1,
                "still unfinished"
            );
            // A retry sees the changed copy and still keeps the original.
            let _ = recover_moves(&fx.env());
            assert_eq!(fs::read(&source).unwrap(), original);
            assert_eq!(count_named(fx.lib.root(), MOVE_JOURNAL), 1);
        }
    }

    #[test]
    fn r61_move_recovers_without_unlinking_replaced_staging_or_unlisted_parts() {
        for step in [MoveStep::Verified, MoveStep::Committed] {
            let fx = Fixture::new();
            let source = fx.wav("interrupted.wav", &[(Some(0), 2.0)]);
            FORCE_COPY.set(true);
            MOVE_FAIL_AT.set(Some(step));
            let result = import_file(&fx.env(), &mut models(), &source, &move_opts());
            FORCE_COPY.set(false);
            assert!(is_move_failpoint(&result.unwrap_err()));
            let queue = Queue::open(fx.lib.root()).unwrap();
            let dir = queue.job_dir(&queue.list(IMPORT_KIND).unwrap()[0].id);
            let journal = MoveJournal::load(fx.lib.root(), &dir, MOVE_JOURNAL).unwrap();
            if step == MoveStep::Verified {
                let replacement = dir.join("replacement");
                fs::copy(&source, &replacement).unwrap();
                fs::rename(replacement, &journal.staged).unwrap();
            }
            let part = part_path(&journal.staged);
            fs::write(&part, b"restored audio").unwrap();

            let recovered = recover_moves(&fx.env()).unwrap();
            assert_eq!(recovered.len(), 1);
            if step == MoveStep::Verified {
                assert_eq!(
                    fs::read(&journal.staged).unwrap(),
                    fs::read(&source).unwrap()
                );
            }
            assert_eq!(fs::read(&part).unwrap(), b"restored audio");
        }
    }

    #[test]
    fn r61_move_link_permission_denied_falls_back_to_copy() {
        let fx = Fixture::new();
        let file = fx.wav("link-denied.wav", &[(Some(0), 2.0)]);
        let source = absolute(&file).unwrap();
        let (sha, _) = file_sha256(&file).unwrap();
        MOVE_LINK_DENIED.set(true);
        let out = import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap();
        assert_moved(&fx, &out.meeting_id, &source, &sha);
    }

    #[test]
    fn move_on_the_same_volume_and_across_volumes() {
        for copy in [false, true] {
            let fx = Fixture::new();
            let file = fx.wav("moved.wav", &[(Some(1), 3.0), (Some(2), 3.0)]);
            let source = absolute(&file).unwrap();
            let (sha, _) = file_sha256(&file).unwrap();
            FORCE_COPY.set(copy);
            let out = import_file(&fx.env(), &mut models(), &file, &move_opts());
            FORCE_COPY.set(false);
            let out = out.unwrap();
            assert!(!out.already_exists);
            assert_moved(&fx, &out.meeting_id, &source, &sha);
            assert!(
                Queue::open(fx.lib.root())
                    .unwrap()
                    .list(IMPORT_KIND)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn interrupted_moves_recover_from_either_location() {
        use MoveStep::*;
        for copy in [false, true] {
            for step in [
                Planned,
                Transferred,
                Copied,
                Verified,
                Placed,
                Committed,
                SourceDeleted,
            ] {
                if !copy && step == Copied {
                    continue; // a rename has no copied state
                }
                let fx = Fixture::new();
                let file = fx.wav("moved.wav", &[(Some(1), 3.0), (Some(2), 3.0)]);
                let source = absolute(&file).unwrap();
                let (sha, _) = file_sha256(&file).unwrap();
                FORCE_COPY.set(copy);
                MOVE_FAIL_AT.set(Some(step));
                let err = import_file(&fx.env(), &mut models(), &file, &move_opts());
                MOVE_FAIL_AT.set(None);
                let err = err.unwrap_err();
                assert!(is_move_failpoint(&err), "{copy} {step:?}: {err}");
                // Nothing lost: the audio is at its original place, in the
                // job folder or in the meeting folder.
                let copies = usize::from(source.exists()) + count_audio(fx.lib.root());
                assert!(copies >= 1, "{copy} {step:?}: no copy left");

                // The next import recovers, from wherever the file is.
                let out = import_file(&fx.env(), &mut models(), &file, &move_opts());
                FORCE_COPY.set(false);
                let out = out.unwrap();
                let published = matches!(step, Committed | SourceDeleted);
                assert!(!out.already_exists, "{copy} {step:?}");
                assert_eq!(out.recovered, published, "{copy} {step:?}");
                assert_eq!(out.use_configured_search, !published, "{copy} {step:?}");
                assert_moved(&fx, &out.meeting_id, &source, &sha);

                // Recovery is idempotent.
                assert!(recover_moves(&fx.env()).unwrap().is_empty());
            }
        }
    }

    #[cfg(unix)]
    fn interrupted_copied_move() -> (Fixture, PathBuf, String) {
        let fx = Fixture::new();
        let file = fx.wav("moved.wav", &[(Some(1), 3.0), (Some(2), 3.0)]);
        let source = absolute(&file).unwrap();
        let (sha, _) = file_sha256(&file).unwrap();
        FORCE_COPY.set(true);
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        let err = import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        FORCE_COPY.set(false);
        assert!(is_move_failpoint(&err));
        (fx, source, sha)
    }

    #[cfg(unix)]
    fn assert_unfinished_move(fx: &Fixture, source: &Path, queue: &Queue) -> Job {
        assert!(source.is_file(), "the original stays");
        assert_eq!(
            count_named(fx.lib.root(), MOVE_JOURNAL),
            1,
            "still unfinished"
        );
        let job = queue.list(IMPORT_KIND).unwrap().pop().unwrap();
        assert_eq!(job.state, JobState::Failed, "{job:?}");
        assert!(
            job.error
                .as_deref()
                .unwrap()
                .contains("could not be checked"),
            "{job:?}"
        );
        job
    }

    /// Fable (rounds 14–15): a copied move whose original cannot be checked
    /// once the meeting is published keeps its journal as it was and fails
    /// its job, so a later recovery finishes it once access returns (it
    /// used to settle the journal, say "left in place" once, and never
    /// retry: the user's original stayed forever beside the library's copy).
    #[test]
    #[cfg(unix)]
    fn a_move_whose_original_cannot_be_checked_stays_unfinished_until_it_can() {
        use std::os::unix::fs::PermissionsExt as _;
        let (fx, source, sha) = interrupted_copied_move();
        let set_mode = |mode| {
            fs::set_permissions(&fx.input, fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o000);
        let blocked = recover_moves(&fx.env());
        set_mode(0o700);
        assert!(blocked.unwrap().is_empty(), "nothing finished");
        let queue = Queue::open(fx.lib.root()).unwrap();
        assert_unfinished_move(&fx, &source, &queue);

        let done = recover_moves(&fx.env()).unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].outcome, MoveOutcome::Completed);
        assert_moved(&fx, done[0].meeting_id.as_ref().unwrap(), &source, &sha);
    }

    #[test]
    #[cfg(unix)]
    fn r16a7_move_recovery_waits_until_it_can_read_the_original_for_hashing() {
        use std::os::unix::fs::PermissionsExt as _;
        let (fx, source, sha) = interrupted_copied_move();
        let set_mode = |mode| {
            fs::set_permissions(&source, fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o000);
        assert!(fs::metadata(&source).is_ok() && fs::File::open(&source).is_err());
        let queue = Queue::open(fx.lib.root()).unwrap();
        let initial = queue.list(IMPORT_KIND).unwrap().pop().unwrap();
        for _ in 0..=MAX_ATTEMPTS {
            assert!(
                recover_moves(&fx.env()).unwrap().is_empty(),
                "nothing finished"
            );
            assert_eq!(queue.get(&initial.id).unwrap().attempts, initial.attempts);
        }
        set_mode(0o600);
        assert_unfinished_move(&fx, &source, &queue);

        let done = recover_moves(&fx.env()).unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].outcome, MoveOutcome::Completed);
        assert_moved(&fx, done[0].meeting_id.as_ref().unwrap(), &source, &sha);
    }

    #[test]
    #[cfg(unix)]
    fn r17a5_move_recovery_can_verify_the_published_copy_after_repeated_io_failures() {
        use std::os::unix::fs::PermissionsExt as _;
        let (fx, source, sha) = interrupted_copied_move();
        let meeting = KnownMeetings::default()
            .find_by_sha(&fx.lib, &sha, fs::metadata(&source).unwrap().len())
            .unwrap()
            .unwrap();
        let copy = fx
            .lib
            .meeting_dir(&meeting.id)
            .unwrap()
            .join(meeting.recording.unwrap().path);
        let set_mode = |mode| {
            fs::set_permissions(&copy, fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o000);
        assert!(fs::metadata(&copy).is_ok() && fs::File::open(&copy).is_err());
        for _ in 0..=MAX_ATTEMPTS {
            assert!(
                recover_moves(&fx.env()).unwrap().is_empty(),
                "nothing finished"
            );
        }
        set_mode(0o600);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = assert_unfinished_move(&fx, &source, &queue);

        assert!(!job.error.as_deref().unwrap().contains("delete it yourself"));
        // Already-exhausted jobs from before this change also get recovery.
        fx.lib
            .write(|_| {
                let path = queue.job_dir(&job.id).join(broscribe_core::queue::JOB_JSON);
                let mut record = queue.get(&job.id)?;
                record.attempts = MAX_ATTEMPTS;
                fsutil::write_json_atomic(&path, &record)
            })
            .unwrap();

        let done = recover_moves(&fx.env()).unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].outcome, MoveOutcome::Completed);
        assert_moved(&fx, done[0].meeting_id.as_ref().unwrap(), &source, &sha);
    }

    #[test]
    #[cfg(unix)]
    fn r18_probe_rollback_keeps_verification_retryable_for_original_and_staged_files() {
        use std::os::unix::fs::PermissionsExt as _;

        for copy in [false, true] {
            let fx = Fixture::new();
            let file = fx.wav("rollback.wav", &[(Some(0), 3.0)]);
            let source = absolute(&file).unwrap();
            let original_hash = file_sha256(&source).unwrap();
            FORCE_COPY.set(copy);
            MOVE_FAIL_AT.set(Some(MoveStep::Verified));
            let result = import_file(&fx.env(), &mut models(), &file, &move_opts());
            FORCE_COPY.set(false);
            MOVE_FAIL_AT.set(None);
            assert!(is_move_failpoint(&result.unwrap_err()));
            let queue = Queue::open(fx.lib.root()).unwrap();
            let initial = queue.list(IMPORT_KIND).unwrap().pop().unwrap();
            let dir = queue.job_dir(&initial.id);
            let journal = MoveJournal::load(fx.lib.root(), &dir, MOVE_JOURNAL).unwrap();
            let blocked = if copy { &source } else { &journal.staged };
            fs::set_permissions(blocked, fs::Permissions::from_mode(0o000)).unwrap();
            for _ in 0..=MAX_ATTEMPTS {
                assert!(recover_moves(&fx.env()).unwrap().is_empty());
                assert_eq!(queue.get(&initial.id).unwrap().attempts, initial.attempts);
                assert!(dir.join(MOVE_JOURNAL).is_file() && journal.staged.is_file());
            }

            fs::set_permissions(blocked, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                recover_moves(&fx.env()).unwrap()[0].outcome,
                MoveOutcome::RolledBack
            );
            assert_eq!(file_sha256(&source).unwrap(), original_hash);
            assert!(!dir.join(MOVE_JOURNAL).exists() && !journal.staged.exists());
        }
    }

    #[test]
    fn prepared_save_checks_the_recording_before_claiming_a_recovered_move() {
        let fx = Fixture::new();
        let original = fx.wav("transcribed.wav", &[(Some(0), 6.0)]);
        let moved = fx.wav("moved.wav", &[(Some(1), 6.0)]);
        let source = absolute(&moved).unwrap();
        let (sha, bytes) = file_sha256(&moved).unwrap();
        let provider = broscribe_models::fakes::FakeModelProvider::default();
        let prepared =
            transcribe_file_ephemeral(&fx.config, &fx.chain, &provider, &original, &move_opts())
                .unwrap();
        assert_eq!(prepared.bytes, bytes);
        assert_ne!(prepared.sha256, sha);

        FORCE_COPY.set(true);
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        let result = import_file(&fx.env(), &mut models(), &moved, &move_opts());
        MOVE_FAIL_AT.set(None);
        FORCE_COPY.set(false);
        assert!(is_move_failpoint(&result.unwrap_err()));
        assert!(moved.is_file());

        let mut completed = Vec::new();
        let result = save_transcript(
            &fx.env(),
            &provider,
            &moved,
            &move_opts(),
            prepared,
            &mut completed,
        );
        let err = result.unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert!(err.to_string().contains("recording changed"), "{err}");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].outcome, MoveOutcome::Completed);
        assert!(completed[0].publication.is_some());
        assert_moved(
            &fx,
            completed[0].meeting_id.as_ref().unwrap(),
            &source,
            &sha,
        );
        assert!(original.is_file());
    }

    #[test]
    fn recover_moves_reports_what_it_did() {
        let fx = Fixture::new();
        let file = fx.wav("moved.wav", &[(Some(1), 3.0), (Some(2), 3.0)]);
        let source = absolute(&file).unwrap();
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        let err = import_file(&fx.env(), &mut models(), &file, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        assert!(is_move_failpoint(&err));
        let r = recover_moves(&fx.env()).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].outcome, MoveOutcome::Completed);
        assert_eq!(r[0].source, source);
        assert!(r[0].meeting_id.is_some());

        let other = fx.wav("other.wav", &[(Some(0), 3.0)]);
        let other_source = absolute(&other).unwrap();
        MOVE_FAIL_AT.set(Some(MoveStep::Verified));
        import_file(&fx.env(), &mut models(), &other, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        assert!(!other.exists(), "renamed into the job folder");
        let r = recover_moves(&fx.env()).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].outcome, MoveOutcome::RolledBack);
        assert_eq!(r[0].meeting_id, None);
        assert!(other_source.is_file(), "put back");
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
    }

    #[test]
    fn restricted_media_imports_redact_decoder_diagnostics_before_saving_errors() {
        let fx = Fixture::new();
        let input = fx.wav("synthetic.wav", &[(Some(0), 3.0)]);
        let withheld = "synthetic decoder private diagnostic";
        let decoder = broscribe_platform::DecoderChain::new(vec![Box::new(
            broscribe_platform::fakes::FakeDecoder::failing(withheld, 0),
        )]);
        let env = Env {
            decoders: &decoder,
            ..fx.env()
        };
        let error = import_media_without_moves(
            &env,
            &mut models(),
            &input,
            &ImportOptions::default(),
            &|| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.code(), "decode");
        assert!(!error.to_string().contains(withheld));

        let manifest = crate::manifest::parse(
            &serde_json::json!({
                "format":crate::manifest::FORMAT,"version":1,"meetings":[{"audio_path":input}],
            })
            .to_string(),
        )
        .unwrap();
        let result = crate::batch::import_manifest_without_decode_details(
            &env,
            &mut models(),
            &manifest,
            &crate::BatchOptions::default(),
        )
        .unwrap();
        assert_eq!(result.failed[0].code, "decode");
        assert!(!result.failed[0].message.contains(withheld));
        let queue = Queue::open(fx.lib.root()).unwrap();
        let jobs = [IMPORT_KIND, queue::MANIFEST_KIND].map(|kind| queue.list(kind).unwrap());
        for job in jobs.iter().flatten() {
            let error = job.error.as_deref().unwrap();
            assert!(!error.contains(withheld));
        }
    }

    #[test]
    fn restricted_media_import_leaves_interrupted_moves_for_operator_recovery() {
        let fx = Fixture::new();
        let staged = fx.wav("moving.wav", &[(Some(0), 3.0)]);
        let duplicate = fx.input.join("duplicate.wav");
        fs::copy(&staged, &duplicate).unwrap();
        MOVE_FAIL_AT.set(Some(MoveStep::Verified));
        let crash = import_file(&fx.env(), &mut models(), &staged, &move_opts()).unwrap_err();
        MOVE_FAIL_AT.set(None);
        assert!(is_move_failpoint(&crash));
        assert!(!staged.exists());
        let refused = import_media_without_moves(
            &fx.env(),
            &mut models(),
            &duplicate,
            &ImportOptions::default(),
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(refused.to_string().contains("incomplete Move import"));
        assert!(duplicate.is_file());

        let input = fx.wav("copy.wav", &[(Some(1), 3.0)]);
        import_media_without_moves(
            &fx.env(),
            &mut models(),
            &input,
            &ImportOptions::default(),
            &|| Ok(()),
        )
        .unwrap();
        assert!(input.is_file());
        assert!(
            !staged.exists(),
            "a restricted import must leave the move journal alone"
        );
        assert_eq!(
            recover_moves(&fx.env()).unwrap()[0].outcome,
            MoveOutcome::RolledBack
        );
        assert!(staged.is_file());
    }

    #[test]
    fn move_never_deletes_a_file_already_in_the_library() {
        let fx = Fixture::new();
        let file = fx.wav("first.wav", &[(Some(0), 3.0), (Some(1), 3.0)]);
        let first =
            import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        let dup = fx.input.join("dup.wav");
        fs::copy(&file, &dup).unwrap();
        let again = import_file(&fx.env(), &mut models(), &dup, &move_opts()).unwrap();
        assert!(again.already_exists);
        assert_eq!(again.meeting_id, first.meeting_id);
        assert!(dup.is_file());
        assert!(file.is_file());
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
    }

    #[test]
    fn manifest_imports_still_refuse_move() {
        let err = check_handling(Handling::Move).unwrap_err();
        assert_eq!(err.code(), "unsupported");
        assert_eq!(check_handling(Handling::Copy).unwrap(), Handling::Copy);
    }

    #[test]
    fn folder_consumes_a_move_recovered_while_importing_an_earlier_file() {
        let fx = Fixture::new();
        fx.wav("a.wav", &[(Some(0), 3.0)]);
        let moved = fx.wav("b.wav", &[(Some(1), 3.0)]);
        let source = absolute(&moved).unwrap();
        FORCE_COPY.set(true);
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        let result = import_file(&fx.env(), &mut models(), &moved, &move_opts());
        FORCE_COPY.set(false);
        assert!(is_move_failpoint(&result.unwrap_err()));
        assert!(moved.is_file());

        let report = import_folder(
            &fx.env(),
            &mut models(),
            &fx.input,
            &ImportOptions::default(),
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{report:?}");
        assert!(report.completed_moves.is_empty());
        assert_eq!(report.imported.len(), 2);
        assert_eq!(report.imported[1].source_path, source);
        assert!(report.imported[1].recovered);
        assert!(report.imported[1].publication.is_some());
        assert!(!moved.exists());
    }

    #[test]
    fn folder_import_makes_one_meeting_per_media_file() {
        let fx = Fixture::new();
        fx.wav("a.wav", &[(Some(0), 3.0)]);
        fx.wav("b.wav", &[(Some(1), 3.0)]);
        std::fs::write(fx.input.join("notes.txt"), "not media").unwrap();
        let mut m = models();
        let r = import_folder(&fx.env(), &mut m, &fx.input, &ImportOptions::default()).unwrap();
        assert_eq!(r.imported.len(), 2);
        assert!(r.failed.is_empty());
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 2);
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use crate::testutil::{Fixture, models};
    struct RejectDiarizer;
    impl broscribe_models::Diarizer for RejectDiarizer {
        fn diarize(&self, _: &[f32]) -> Result<Vec<broscribe_models::DiarSegment>> {
            Err(Error::Inference("synthetic interruption".into()))
        }
    }

    fn failing_models() -> ModelSet {
        let mut broken = models();
        broken.diarizer = Box::new(RejectDiarizer);
        broken
    }

    fn import_job(fixture: &Fixture, path: &Path) -> Job {
        let (sha, _) = file_sha256(path).unwrap();
        Queue::open(fixture.lib.root())
            .unwrap()
            .get(&broscribe_core::queue::JobId::for_key(IMPORT_KIND, &sha))
            .unwrap()
    }

    #[test]
    fn worker_resume_uses_persisted_handling_and_metadata_not_changed_config() {
        let mut fixture = Fixture::new();
        fixture.config.default_language = Some("pt".into());
        let path = fixture.wav("retry.wav", &[(Some(0), 4.0)]);
        let started_at = DateTime::parse_from_rfc3339("2026-10-01T09:00:00Z").unwrap();
        let opts = ImportOptions {
            handling: Some(Handling::Reference),
            title: Some("Original choice".into()),
            started_at: Some(started_at),
            ..Default::default()
        };
        import_file(&fixture.env(), &mut failing_models(), &path, &opts).unwrap_err();
        fixture.config.import_handling = Handling::Move;
        fixture.config.default_language = Some("de".into());
        let job = import_job(&fixture, &path);
        assert_eq!(job.attempts, 1);
        let result = resume_import_job(
            &fixture.env(),
            &mut models(),
            &job,
            &mut Vec::new(),
            &std::sync::Arc::new(std::sync::mpsc::channel().0),
        )
        .unwrap();
        let meeting = fixture.lib.load_meeting(&result.meeting_id).unwrap();
        assert!(path.exists());
        assert_eq!(meeting.recording.unwrap().handling, Handling::Reference);
        assert_eq!(meeting.title.as_deref(), Some("Original choice"));
        assert_eq!(meeting.title_source, Some(TitleSource::User));
        assert_eq!(meeting.started_at, started_at);
        assert!(meeting.started_at_known);
        assert_eq!(meeting.languages[0].lang, "pt");
    }

    #[test]
    fn direct_rerun_uses_the_callers_new_options() {
        let fixture = Fixture::new();
        let path = fixture.wav("rerun.wav", &[(Some(0), 4.0)]);
        let first = ImportOptions {
            handling: Some(Handling::Move),
            title: Some("First try".into()),
            language: Some("pt".into()),
            ..Default::default()
        };
        import_file(&fixture.env(), &mut failing_models(), &path, &first).unwrap_err();
        assert_eq!(import_job(&fixture, &path).state, JobState::Failed);
        let second = ImportOptions {
            handling: Some(Handling::Reference),
            language: Some("fr".into()),
            ..Default::default()
        };
        let result = import_file(&fixture.env(), &mut models(), &path, &second).unwrap();
        let meeting = fixture.lib.load_meeting(&result.meeting_id).unwrap();
        // A referenced file is never moved.
        assert!(path.exists());
        assert_eq!(meeting.recording.unwrap().handling, Handling::Reference);
        assert_eq!(meeting.title.as_deref(), Some("rerun"));
        assert_eq!(meeting.title_source, Some(TitleSource::File));
        assert_eq!(meeting.languages[0].lang, "fr");
    }

    #[test]
    fn direct_rerun_overwrites_a_job_no_process_holds() {
        let fixture = Fixture::new();
        let path = fixture.wav("queued.wav", &[(Some(0), 4.0)]);
        let (sha, _) = file_sha256(&path).unwrap();
        let queue = Queue::open(fixture.lib.root()).unwrap();
        // Queued earlier with other choices, never started.
        fixture
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    &sha,
                    serde_json::json!({"path": path, "handling": "move", "title": "Old", "title_is_user": true}),
                )
            })
            .unwrap();
        let opts = ImportOptions {
            handling: Some(Handling::Reference),
            title: Some("New".into()),
            ..Default::default()
        };
        let result = import_file(&fixture.env(), &mut models(), &path, &opts).unwrap();
        let meeting = fixture.lib.load_meeting(&result.meeting_id).unwrap();
        assert!(path.exists());
        assert_eq!(meeting.recording.unwrap().handling, Handling::Reference);
        assert_eq!(meeting.title.as_deref(), Some("New"));
    }

    #[test]
    fn legacy_job_without_handling_resumes_with_current_defaults() {
        let mut fixture = Fixture::new();
        fixture.config.import_handling = Handling::Reference;
        let queue = Queue::open(fixture.lib.root()).unwrap();
        // Unresolved, and resolved by a version that did not note who gave
        // the start.
        for (name, seconds, resolved) in [
            ("legacy.wav", 4.0, serde_json::json!({})),
            (
                "resolved.wav",
                5.0,
                serde_json::json!({
                    "handling": "reference", "title_is_user": false,
                    "started_at": "2026-10-01T09:00:00Z",
                }),
            ),
        ] {
            let path = fixture.wav(name, &[(Some(0), seconds)]);
            let (sha, _) = file_sha256(&path).unwrap();
            let mut input = resolved;
            input["path"] = serde_json::json!(path);
            fixture
                .lib
                .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, input))
                .unwrap();
            let job = import_job(&fixture, &path);
            let result = resume_import_job(
                &fixture.env(),
                &mut models(),
                &job,
                &mut Vec::new(),
                &std::sync::Arc::new(std::sync::mpsc::channel().0),
            )
            .unwrap();
            let meeting = fixture.lib.load_meeting(&result.meeting_id).unwrap();
            assert!(path.exists());
            assert_eq!(meeting.known_start(), None, "{name}: nobody gave the date");
            assert_eq!(meeting.recording.unwrap().handling, Handling::Reference);
            assert_eq!(meeting.title_source, Some(TitleSource::File));
        }
    }

    #[test]
    fn superseded_setup_session_cannot_publish_an_import() {
        let fixture = Fixture::new();
        let path = fixture.wav("superseded.wav", &[(Some(0), 3.0)]);
        let (sha, _) = file_sha256(&path).unwrap();
        let data = fixture._tmp.path().join("data");
        let opts = ImportOptions {
            handling: Some(Handling::Copy),
            setup_session: Some((data, "old-session".into())),
            ..Default::default()
        };
        let error = import_file(&fixture.env(), &mut models(), &path, &opts).unwrap_err();
        assert!(
            matches!(error, Error::InvalidInput(message) if message == "setup session superseded")
        );
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
        // The staged copy and the job went with the cancelled session.
        let queue = Queue::open(fixture.lib.root()).unwrap();
        assert!(queue.list(IMPORT_KIND).unwrap().is_empty());
        assert!(!queue.job_dir(&JobId::for_key(IMPORT_KIND, &sha)).exists());
    }

    #[test]
    fn interrupted_setup_import_is_discarded_but_ordinary_recovery_data_stays() {
        let fixture = Fixture::new();
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let data = fixture._tmp.path().join("data");
        let mut jobs = Vec::new();
        for (name, seconds, session) in [
            ("try-it.wav", 3.0, Some("cancelled-session")),
            ("ordinary.wav", 4.0, None),
        ] {
            let path = fixture.wav(name, &[(Some(0), seconds)]);
            let (sha, _) = file_sha256(&path).unwrap();
            let input = serde_json::json!({
                "path": path,
                "sha256": sha,
                "handling": "copy",
                "setup_session": session.map(|s| (data.clone(), s)),
            });
            let id = fixture
                .lib
                .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, input))
                .unwrap();
            // A killed child left its staged copy behind.
            let staged = queue.job_dir(&id).join("audio.wav");
            fs::copy(&path, &staged).unwrap();
            fixture
                .lib
                .write(|tx| queue.record_owned_file(tx, &id, &staged))
                .unwrap();
            jobs.push(id);
        }
        let unrelated = fixture.wav("unrelated.wav", &[(Some(0), 5.0)]);
        import_file(
            &fixture.env(),
            &mut models(),
            &unrelated,
            &ImportOptions::default(),
        )
        .unwrap();
        assert!(matches!(queue.get(&jobs[0]), Err(Error::NotFound(_))));
        assert!(!queue.job_dir(&jobs[0]).exists());
        assert!(queue.job_dir(&jobs[1]).join("audio.wav").is_file());
        assert_eq!(queue.get(&jobs[1]).unwrap().state, JobState::Queued);
    }

    /// A setup Try-it import job of `session` whose child was killed after
    /// staging: it still holds the job's lease (dead PID) and the copy.
    fn killed_setup_import(fixture: &Fixture, name: &str, seconds: f64, session: &str) -> JobId {
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let data = fixture._tmp.path().join("data");
        let path = fixture.wav(name, &[(Some(0), seconds)]);
        let (sha, _) = file_sha256(&path).unwrap();
        let input = serde_json::json!({
            "path": path,
            "sha256": sha,
            "handling": "copy",
            "setup_session": (data, session),
        });
        let id = fixture
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, input))
            .unwrap();
        let child = broscribe_platform::fakes::FakeProcessProbe::new(4242);
        drop(queue.claim(&fixture.lib, &id, &child).unwrap().unwrap());
        let staged = queue.job_dir(&id).join("audio.wav");
        fs::copy(&path, &staged).unwrap();
        fixture
            .lib
            .write(|tx| queue.record_owned_file(tx, &id, &staged))
            .unwrap();
        id
    }

    #[test]
    fn killing_a_try_it_child_after_staging_leaves_no_staged_audio() {
        let fixture = Fixture::new();
        let data = fixture._tmp.path().join("data");
        // The app's session is still current: only its kill ends it.
        let mut config = broscribe_core::config::Config::default();
        config.setup.voice_session = Some("killed".into());
        config.save(&data).unwrap();
        let killed = killed_setup_import(&fixture, "killed.wav", 3.0, "killed");
        let other = killed_setup_import(&fixture, "other.wav", 4.0, "other");
        let queue = Queue::open(fixture.lib.root()).unwrap();

        let discarded = discard_session_imports(&fixture.lib, &fixture.probe, "killed").unwrap();
        assert_eq!(discarded, std::slice::from_ref(&killed));
        assert!(!queue.job_dir(&killed).exists());
        assert!(queue.job_dir(&other).join("audio.wav").is_file());
        // No import followed: nothing else was needed.
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
    }

    #[test]
    fn a_setup_sweep_preserves_a_replacement_import_with_the_same_key() {
        for exhausted in [false, true] {
            let fx = Fixture::new();
            let id = killed_setup_import(&fx, "try.wav", 3.0, "ended");
            let queue = Queue::open(fx.lib.root()).unwrap();
            let swept = discard_setup_imports_where(&fx.lib, &fx.probe, &[], |input| {
                // Another sweep retires the setup job between selection and claim.
                discard_session_imports(&fx.lib, &fx.probe, "ended")?;
                let mut ordinary = input.clone();
                ordinary["setup_session"] = serde_json::Value::Null;
                let replacement = fx.lib.write(|tx| {
                    queue.enqueue(tx, IMPORT_KIND, input["sha256"].as_str().unwrap(), ordinary)
                })?;
                assert_eq!(replacement, id);
                if exhausted {
                    for pid in 4242..=4242 + MAX_ATTEMPTS {
                        let child = broscribe_platform::fakes::FakeProcessProbe::new(pid);
                        drop(queue.claim(&fx.lib, &id, &child)?);
                    }
                }
                Ok(true)
            })
            .unwrap();
            assert!(swept.discarded.is_empty());
            let kept = queue.get(&id).unwrap();
            assert!(!is_setup_import(&kept.input));
            assert!(kept.lease.is_none());
            assert_eq!(kept.claimable_state(), !exhausted);
            assert_ne!(kept.state, JobState::Done);
        }
    }

    #[test]
    fn startup_sweep_discards_an_exhausted_setup_import() {
        let fixture = Fixture::new();
        let id = killed_setup_import(&fixture, "exhausted.wav", 3.0, "ended");
        let queue = Queue::open(fixture.lib.root()).unwrap();
        // Crashed runs until no claim will run it again.
        for pid in 4243..4243 + MAX_ATTEMPTS {
            let child = broscribe_platform::fakes::FakeProcessProbe::new(pid);
            drop(queue.claim(&fixture.lib, &id, &child).unwrap());
        }
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Failed, MAX_ATTEMPTS));
        let discarded = discard_abandoned_setup_imports(&fixture.lib, &fixture.probe).unwrap();
        assert_eq!(discarded.discarded, std::slice::from_ref(&id));
        assert!(discarded.unchecked.is_empty());
        assert!(!queue.job_dir(&id).exists());
    }

    /// Probe (cleanup class): the temporary recording of a setup Try-it
    /// import cannot be looked at (permission denied on its folder) while
    /// its session is still current. "Could not look" is not "gone": the
    /// job and its staged copy stay and the sweep reports them; the worker
    /// does not pass the import's failure off as a discard. Once the
    /// recording is readable and really gone, the job is discarded.
    #[test]
    #[cfg(unix)]
    fn a_setup_recording_that_cannot_be_checked_keeps_its_import() {
        use std::os::unix::fs::PermissionsExt as _;
        let fixture = Fixture::new();
        let data = fixture._tmp.path().join("data");
        let mut config = broscribe_core::config::Config::default();
        config.setup.voice_session = Some("current".into());
        config.save(&data).unwrap();
        let private = fixture.input.join("private");
        fs::create_dir_all(&private).unwrap();
        let recording = private.join("try-it.wav");
        fs::copy(fixture.wav("try-it.wav", &[(Some(0), 3.0)]), &recording).unwrap();
        let (sha, _) = file_sha256(&recording).unwrap();
        let input = serde_json::json!({
            "path": recording,
            "sha256": sha,
            "handling": "copy",
            "setup_session": (data.clone(), "current"),
        });
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let id = fixture
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, input))
            .unwrap();
        let staged = queue.job_dir(&id).join("audio.wav");
        fs::copy(&recording, &staged).unwrap();
        fixture
            .lib
            .write(|tx| queue.record_owned_file(tx, &id, &staged))
            .unwrap();
        let job = queue.get(&id).unwrap();

        fs::set_permissions(&private, fs::Permissions::from_mode(0o000)).unwrap();
        let swept = discard_abandoned_setup_imports(&fixture.lib, &fixture.probe);
        let abandoned = setup_import_abandoned(&job.input);
        let gone_record = {
            let moved = fixture._tmp.path().join("moved-record");
            fs::rename(queue.job_dir(&id), &moved).unwrap();
            let discarded = setup_import_discarded(&queue, &job);
            fs::rename(&moved, queue.job_dir(&id)).unwrap();
            discarded
        };
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        let swept = swept.unwrap();
        assert!(swept.discarded.is_empty(), "{swept:?}");
        assert_eq!(swept.unchecked, [(id.clone(), "io")]);
        assert_eq!(abandoned.unwrap_err().code(), "io");
        assert!(!gone_record, "an unchecked recording is no proven discard");
        assert!(staged.is_file(), "the staged copy stays");
        assert_eq!(queue.get(&id).unwrap().state, JobState::Queued);

        // Readable and present, session current: nothing to do.
        let swept = discard_abandoned_setup_imports(&fixture.lib, &fixture.probe).unwrap();
        assert_eq!(swept, SetupDiscards::default());
        // Proven gone: discarded.
        fs::remove_file(&recording).unwrap();
        let swept = discard_abandoned_setup_imports(&fixture.lib, &fixture.probe).unwrap();
        assert_eq!(swept.discarded, std::slice::from_ref(&id));
        assert!(!queue.job_dir(&id).exists());
    }

    /// A session proven ended discards its import even while the recording
    /// itself cannot be looked at: the session alone decides.
    #[test]
    #[cfg(unix)]
    fn an_ended_setup_session_discards_its_import_whatever_its_recording() {
        use std::os::unix::fs::PermissionsExt as _;
        let fixture = Fixture::new();
        let data = fixture._tmp.path().join("data");
        let mut config = broscribe_core::config::Config::default();
        config.setup.voice_session = Some("newer".into());
        config.save(&data).unwrap();
        let private = fixture.input.join("private");
        fs::create_dir_all(&private).unwrap();
        let recording = private.join("try-it.wav");
        fs::copy(fixture.wav("try-it.wav", &[(Some(0), 3.0)]), &recording).unwrap();
        let input = serde_json::json!({
            "path": recording, "handling": "copy", "setup_session": (data, "older"),
        });
        fs::set_permissions(&private, fs::Permissions::from_mode(0o000)).unwrap();
        let abandoned = setup_import_abandoned(&input);
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(abandoned.unwrap());
    }

    #[test]
    fn resuming_an_unfinished_meeting_keeps_the_attempts_until_the_limit() {
        let fixture = Fixture::new();
        let path = fixture.wav("unfinished.wav", &[(Some(0), 3.0)]);
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::ImportAfterSave));
        import_file(
            &fixture.env(),
            &mut models(),
            &path,
            &ImportOptions::default(),
        )
        .unwrap_err();
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let id = queue.list(IMPORT_KIND).unwrap().remove(0).id;
        assert_eq!(queue.get(&id).unwrap().attempts, 1);
        // Finishing the saved meeting keeps failing.
        for attempt in 2..=MAX_ATTEMPTS {
            crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::FinishBeforeIndex));
            let job = queue.get(&id).unwrap();
            resume_import_job(
                &fixture.env(),
                &mut models(),
                &job,
                &mut Vec::new(),
                &std::sync::Arc::new(std::sync::mpsc::channel().0),
            )
            .unwrap_err();
            let job = queue.get(&id).unwrap();
            assert_eq!((job.state, job.attempts), (JobState::Failed, attempt));
        }
        crate::batch::FAIL_AT.set(None);
        let job = queue.get(&id).unwrap();
        let error = resume_import_job(
            &fixture.env(),
            &mut models(),
            &job,
            &mut Vec::new(),
            &std::sync::Arc::new(std::sync::mpsc::channel().0),
        )
        .unwrap_err();
        assert!(!matches!(error, Error::LibraryBusy(_)), "{error}");
        assert_eq!(queue.get(&id).unwrap().attempts, MAX_ATTEMPTS);
        // The user's explicit re-run restarts it.
        import_file(
            &fixture.env(),
            &mut models(),
            &path,
            &ImportOptions::default(),
        )
        .unwrap();
    }

    #[test]
    fn direct_rerun_restarts_an_unfinished_import_exhausted_by_crashes() {
        let fixture = Fixture::new();
        let path = fixture.wav("crashed.wav", &[(Some(0), 3.0)]);
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::ImportAfterSave));
        import_file(
            &fixture.env(),
            &mut models(),
            &path,
            &ImportOptions::default(),
        )
        .unwrap_err();
        crate::batch::FAIL_AT.set(None);
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let id = queue.list(IMPORT_KIND).unwrap().remove(0).id;
        // Workers crash on it until taking over the last crash uses up its
        // attempts.
        let mut pid = 4243;
        while !queue.is_exhausted(&queue.get(&id).unwrap(), &fixture.probe) {
            let child = broscribe_platform::fakes::FakeProcessProbe::new(pid);
            drop(queue.claim(&fixture.lib, &id, &child).unwrap().unwrap());
            pid += 1;
        }
        // The user's re-run takes it over (failing it) and restarts it, as
        // a new import would.
        let outcome = import_file(
            &fixture.env(),
            &mut models(),
            &path,
            &ImportOptions::default(),
        )
        .unwrap();
        assert_eq!(
            fixture
                .lib
                .load_meeting(&outcome.meeting_id)
                .unwrap()
                .processing
                .status,
            ProcessingStatus::Done
        );
        assert!(queue.list(IMPORT_KIND).unwrap().is_empty());
    }

    #[test]
    fn importing_a_staged_file_in_the_library_converts_move_and_reference() {
        let fixture = Fixture::new();
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let id = fixture
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, "kept", serde_json::json!({})))
            .unwrap();
        let kept = queue.job_dir(&id).join("audio.wav");
        for (i, handling) in [Handling::Copy, Handling::Reference, Handling::Move]
            .into_iter()
            .enumerate()
        {
            if handling == Handling::Move {
                fixture
                    .lib
                    .write(|tx| queue.set_state(tx, &id, JobState::Done, None))
                    .unwrap();
            }
            fs::copy(fixture.wav("kept.wav", &[(Some(0), 3.0 + i as f64)]), &kept).unwrap();
            let before = fs::read(&kept).unwrap();
            let opts = ImportOptions {
                handling: Some(handling),
                ..Default::default()
            };
            let result = import_file(&fixture.env(), &mut models(), &kept, &opts);
            assert_eq!(fs::read(&kept).unwrap(), before);
            if handling != Handling::Copy {
                assert!(result.unwrap().copied_from_managed_storage);
                continue;
            }
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("inside the library folder"),
                "{error}"
            );
            // WRT-04: neither the source's nor the library's path.
            let root = fixture.lib.root().to_string_lossy().into_owned();
            assert!(!error.to_string().contains(&root), "{error}");
            assert!(!error.to_string().contains("audio.wav"), "{error}");
        }
        assert_eq!(fixture.lib.list_meeting_dirs().unwrap().len(), 2);
    }

    #[test]
    fn files_in_owned_library_folders_are_refused_but_other_library_files_import() {
        let fixture = Fixture::new();
        let root = fixture.lib.root().to_owned();
        let inbox = root.join("inbox");
        fs::create_dir_all(&inbox).unwrap();
        // A user folder inside the library imports with every handling.
        let mut meeting_dir = None;
        for (i, handling) in [Handling::Copy, Handling::Move, Handling::Reference]
            .into_iter()
            .enumerate()
        {
            let path = inbox.join(format!("in-{i}.wav"));
            fs::copy(
                fixture.wav(&format!("in-{i}.wav"), &[(Some(0), 2.0 + i as f64)]),
                &path,
            )
            .unwrap();
            let opts = ImportOptions {
                handling: Some(handling),
                ..Default::default()
            };
            let id = import_file(&fixture.env(), &mut models(), &path, &opts)
                .unwrap()
                .meeting_id;
            let meeting = fixture.lib.load_meeting(&id).unwrap();
            let recording = meeting.recording.unwrap();
            assert_eq!(recording.handling, Handling::Copy);
            assert!(path.is_file());
            meeting_dir = Some(fixture.lib.meeting_dir(&id).unwrap());
        }
        // Files in a meeting folder, `people/` or a dot-folder are refused.
        let owned = [
            meeting_dir.unwrap().join("extra.wav"),
            root.join(paths::PEOPLE_DIR).join("voice.wav"),
            root.join(".cache").join("x.wav"),
        ];
        for (i, path) in owned.iter().enumerate() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::copy(
                fixture.wav(&format!("owned-{i}.wav"), &[(Some(1), 3.0 + i as f64)]),
                path,
            )
            .unwrap();
            let error = import_file(
                &fixture.env(),
                &mut models(),
                path,
                &ImportOptions {
                    handling: Some(Handling::Copy),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("inside the library folder"),
                "{error}"
            );
            assert!(path.is_file());
        }
    }
}

#[cfg(test)]
mod model_switch_tests {
    use super::*;
    use crate::testutil::{Fixture, models};
    use broscribe_core::config::Thresholds;
    use broscribe_core::schema::{
        self, Person, Strength, Voiceprint, VoiceprintKind, VoiceprintSource,
    };
    use broscribe_models::fakes::ToneEmbedder;

    /// An import saved before a speaker-model switch is finished with the
    /// current model, which `reembed` gave its centroids.
    #[test]
    fn resume_after_a_model_switch_resolves_with_the_current_model() {
        const SMALL: &str = "wespeaker-resnet34-lm";
        let mut fx = Fixture::new();
        let path = fx.wav("switched.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::ImportAfterSave));
        import_file(&fx.env(), &mut models(), &path, &ImportOptions::default()).unwrap_err();
        assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);

        // The switch: the profile names the new model and the library is re-embedded.
        fx.config.profile.speaker_embedding = SMALL.into();
        fx.config.identity.insert(
            SMALL.into(),
            Thresholds {
                auto_name: Some(0.9),
                suggest: Some(0.5),
                margin: Some(0.05),
                merge: None,
                auto_merge: None,
            },
        );
        let embedder = ToneEmbedder::new(SMALL, 16);
        crate::reembed(&fx.lib, &fx.chain, &embedder).unwrap();
        let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
        let m = fx.lib.load_meeting_at(&dir).unwrap();
        let s1 = &m.speakers[0];
        let centroid = s1.centroid.clone().unwrap();
        assert_eq!(centroid.model, SMALL);

        // Ana's voice, known only under the new model.
        let ana = Person::new(fx.lib.new_person_id(), "Ana Example");
        let vector = centroid.vector().unwrap();
        let print = Voiceprint {
            id: "vp-ana-small".into(),
            model: SMALL.into(),
            dim: vector.len(),
            vector_b64: schema::encode_vector(&vector),
            source: VoiceprintSource {
                sha256: Some("a".repeat(64)),
                ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        fx.lib
            .write(|tx| {
                tx.save_person(&ana)?;
                tx.upsert_voiceprints(&ana.id, vec![print.clone()])
            })
            .unwrap();

        import_file(&fx.env(), &mut models(), &path, &ImportOptions::default()).unwrap();
        let m = fx.lib.load_meeting_at(&dir).unwrap();
        assert_eq!(m.processing.status, ProcessingStatus::Done);
        let named = m.speaker(s1.id).unwrap();
        assert_eq!(named.person_id.as_ref(), Some(&ana.id), "{named:?}");
    }

    #[test]
    fn r47_kept_finished_import_folder_is_reported() {
        let fx = Fixture::new();
        let first = fx.wav("first.wav", &[(Some(0), 2.0), (Some(1), 2.0)]);
        let second = fx.wav("second.wav", &[(Some(0), 2.5), (Some(1), 2.0)]);
        let a = import_file(&fx.env(), &mut models(), &first, &ImportOptions::default())
            .unwrap()
            .meeting_id;
        fs::write(
            fx.lib.meeting_dir(&a).unwrap().join(paths::MEETING_JSON),
            b"{ damaged",
        )
        .unwrap();

        // Seed a finished import folder that actually holds a listed audio file
        // so the unreadable meeting record keeps it and reports `kept_audio`,
        // while metadata-only finished folders skip the reference scan.
        let queue = Queue::open(fx.lib.root()).unwrap();
        let prior = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    &"9".repeat(64),
                    serde_json::json!({ "sha256": "9".repeat(64) }),
                )
            })
            .unwrap();
        let lease = queue.claim(&fx.lib, &prior, &fx.probe).unwrap().unwrap();
        let staged = lease.job_dir().join("staged.wav");
        fs::write(&staged, b"synthetic staged audio").unwrap();
        fx.lib
            .write(|tx| queue.record_owned_file(tx, &prior, &staged))
            .unwrap();
        lease
            .commit(&fx.lib, JobState::Done, |_, _| Ok(()))
            .unwrap();
        lease.release(&fx.lib).unwrap();
        let prior_dir = queue.job_dir(&prior);

        let kept_events = std::sync::Mutex::new(Vec::<(PathBuf, String)>::new());
        struct Capture<'a>(&'a std::sync::Mutex<Vec<(PathBuf, String)>>);
        impl crate::ProgressSink for Capture<'_> {
            fn say(&self, _line: std::fmt::Arguments<'_>) {}

            fn kept_audio(&self, path: &Path, reason: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push((path.to_owned(), reason.into()));
            }
        }
        let progress = Capture(&kept_events);
        let mut env = fx.env();
        env.progress = Some(&progress);
        let outcome = import_file(&env, &mut models(), &second, &ImportOptions::default()).unwrap();
        assert_eq!(outcome.kept_job_folders.len(), 1, "{outcome:?}");
        assert_eq!(outcome.kept_job_folders[0].path, prior_dir);
        assert!(staged.is_file());
        assert!(
            outcome.kept_job_folders[0]
                .reason
                .contains("unreadable meeting records")
        );
        let events = kept_events.lock().unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].0, outcome.kept_job_folders[0].path);
    }

    #[test]
    fn r58_reenqueue_preserves_staging_when_its_job_record_is_missing() {
        let fx = Fixture::new();
        let path = fx.wav("restored.wav", &[(Some(0), 3.0)]);
        let (sha, _) = file_sha256(&path).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let dir = queue.job_dir(&JobId::for_key(IMPORT_KIND, &sha));
        fs::create_dir(&dir).unwrap();
        let old = dir.join("audio.wav");
        fs::write(&old, b"synthetic pre-upgrade stage").unwrap();
        let outcome =
            import_file(&fx.env(), &mut models(), &path, &ImportOptions::default()).unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"synthetic pre-upgrade stage");
        assert!(outcome.kept_job_folders.iter().any(|kept| kept.path == dir));
    }

    #[test]
    fn r57_finished_import_cleanup_preserves_legacy_staged_audio() {
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let legacy_sha = "e".repeat(64);
        let legacy_id = fx
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &legacy_sha, serde_json::json!({})))
            .unwrap();
        let lease = queue
            .claim(&fx.lib, &legacy_id, fx.env().probe)
            .unwrap()
            .unwrap();
        lease
            .commit(&fx.lib, JobState::Done, |_, _| Ok(()))
            .unwrap();
        lease.release(&fx.lib).unwrap();
        let legacy_dir = queue.job_dir(&legacy_id);
        let staged = legacy_dir.join("audio.wav");
        fs::write(
            &staged,
            b"synthetic legacy staged audio borrowed by peer library",
        )
        .unwrap();
        // Mark the job as created by an older version (owned_staging absent).
        let job_json = legacy_dir.join(broscribe_core::queue::JOB_JSON);
        let mut raw: serde_json::Value = fsutil::read_json(&job_json).unwrap();
        raw.as_object_mut().unwrap().remove("owned_staging");
        fsutil::write_json_atomic(&job_json, &raw).unwrap();

        // Finishing an unrelated import in this library must never delete the legacy job folder.
        let unrelated = fx.wav("unrelated.wav", &[(Some(0), 2.0), (Some(1), 2.0)]);
        let outcome = import_file(
            &fx.env(),
            &mut models(),
            &unrelated,
            &ImportOptions::default(),
        )
        .unwrap();
        assert!(
            staged.is_file(),
            "legacy staged audio must survive unrelated import"
        );
        assert!(
            outcome
                .kept_job_folders
                .iter()
                .any(|kept| kept.path == legacy_dir),
            "{outcome:?}"
        );
    }

    #[test]
    fn r59_move_staging_is_exclusive_and_source_unlink_rechecks_identity() {
        let fx = Fixture::new();

        // 1. Same-volume Move staging must never replace an occupied target.
        let file = fx.wav("move-excl.wav", &[(Some(0), 2.0)]);
        let source = file.canonicalize().unwrap();
        let (sha, bytes) = file_sha256(&source).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, &sha, serde_json::json!({})))
            .unwrap();
        let lease = queue.claim(&fx.lib, &id, fx.env().probe).unwrap().unwrap();
        let occupied = staged_audio_path(&lease, "wav");
        fs::write(&occupied, b"restored staged audio").unwrap();
        let err = stage_move(&fx.env(), &lease, &source, &sha, bytes, "wav").unwrap_err();
        assert_eq!(err.code(), "already_exists");
        assert_eq!(fs::read(&occupied).unwrap(), b"restored staged audio");
        assert!(source.is_file());
        lease.release(&fx.lib).unwrap();

        // 2. Completing a cross-volume Move leaves a replaced file (same bytes, new identity)
        // and leaves a pre-upgrade journal without identity/mark.
        for (idx, strip_identity) in [(0, false), (1, true)] {
            let fx = Fixture::new();
            let path = fx.wav(&format!("xvol-{idx}.wav"), &[(Some(0), 2.0)]);
            let orig_bytes = fs::read(&path).unwrap();
            FORCE_COPY.set(true);
            MOVE_FAIL_AT.set(Some(MoveStep::Committed));
            let err = import_file(
                &fx.env(),
                &mut models(),
                &path,
                &ImportOptions {
                    handling: Some(Handling::Move),
                    ..Default::default()
                },
            )
            .unwrap_err();
            FORCE_COPY.set(false);
            MOVE_FAIL_AT.set(None);
            assert!(is_move_failpoint(&err), "{err}");

            if strip_identity {
                let queue = Queue::open(fx.lib.root()).unwrap();
                let job = queue.list(IMPORT_KIND).unwrap().remove(0);
                let jpath = queue.job_dir(&job.id).join(MOVE_JOURNAL);
                let mut raw: serde_json::Value = fsutil::read_json(&jpath).unwrap();
                raw.as_object_mut().unwrap().remove("source_identity");
                raw.as_object_mut().unwrap().remove("source_mark");
                fsutil::write_json_atomic(&jpath, &raw).unwrap();
            } else {
                // Replace the external original with a new file carrying identical bytes.
                let replacement = path.with_extension("replacement.wav");
                fs::write(&replacement, &orig_bytes).unwrap();
                fs::rename(&replacement, &path).unwrap();
            }

            let recovered = recover_moves(&fx.env()).unwrap();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].outcome, MoveOutcome::Completed);
            assert!(
                path.is_file(),
                "original must stay when strip_identity={strip_identity}"
            );
            assert_eq!(fs::read(&path).unwrap(), orig_bytes);
        }
    }

    #[test]
    fn r66_committed_move_recovery_requires_verified_destination() {
        let fx = Fixture::new();
        let file = fx.wav("moved.wav", &[(Some(0), 2.0)]);
        MOVE_FAIL_AT.set(Some(MoveStep::Committed));
        let err = import_file(
            &fx.env(),
            &mut models(),
            &file,
            &ImportOptions {
                handling: Some(Handling::Move),
                ..Default::default()
            },
        )
        .unwrap_err();
        MOVE_FAIL_AT.set(None);
        assert!(is_move_failpoint(&err), "{err}");

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = queue.list(IMPORT_KIND).unwrap().remove(0);
        let jpath = queue.job_dir(&job.id).join(MOVE_JOURNAL);
        let journal =
            MoveJournal::load(fx.lib.root(), &queue.job_dir(&job.id), MOVE_JOURNAL).unwrap();
        let dest = journal
            .dest
            .clone()
            .expect("committed move has destination");
        assert!(!file.exists(), "same-volume move removed source");
        assert!(!journal.staged.exists(), "committed move removed stage");
        assert!(dest.is_file(), "committed move placed destination");

        // Move the saved WAV aside to simulate a missing destination.
        let aside = fx.input.join("aside.wav");
        fs::rename(&dest, &aside).unwrap();

        let recovered = recover_moves(&fx.env()).unwrap();
        assert!(
            recovered.is_empty(),
            "missing destination must not settle as Completed: {recovered:?}"
        );
        assert!(jpath.is_file(), "move journal must stay pending");
        let pending = queue.get(&job.id).unwrap();
        assert!(
            pending
                .error
                .as_deref()
                .is_some_and(|msg| msg.contains("could not be checked")),
            "missing destination must be reported on the job: {pending:?}"
        );

        // A file at the destination with wrong bytes must also stay pending.
        fs::write(&dest, b"wrong audio bytes").unwrap();
        let recovered = recover_moves(&fx.env()).unwrap();
        assert!(
            recovered.is_empty(),
            "changed destination must not settle as Completed: {recovered:?}"
        );
        assert!(
            jpath.is_file(),
            "move journal must stay pending on mismatch"
        );
        let pending = queue.get(&job.id).unwrap();
        assert!(
            pending
                .error
                .as_deref()
                .is_some_and(|msg| msg.contains("does not match")),
            "changed destination must be reported on the job: {pending:?}"
        );

        // Restoring the exact recording lets recovery finish cleanly.
        fs::rename(&aside, &dest).unwrap();
        let recovered = recover_moves(&fx.env()).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].outcome, MoveOutcome::Completed);
        assert!(
            !jpath.exists(),
            "move journal clears once destination matches"
        );
    }

    #[test]
    fn r66_import_does_not_hold_library_lock_while_hashing_or_copying() {
        for (handling, force_copy) in [
            (Handling::Copy, false),
            (Handling::Move, false),
            (Handling::Move, true),
        ] {
            let fx = Fixture::new();
            let file = fx.wav("lock-check.wav", &[(Some(0), 2.0)]);
            let root = fx.lib.root().to_owned();
            FORCE_COPY.set(force_copy);
            ASSERT_LOCK_FREE_ROOT.with(|cell| *cell.borrow_mut() = Some(root));
            let res = import_file(
                &fx.env(),
                &mut models(),
                &file,
                &ImportOptions {
                    handling: Some(handling),
                    ..Default::default()
                },
            );
            ASSERT_LOCK_FREE_ROOT.with(|cell| *cell.borrow_mut() = None);
            FORCE_COPY.set(false);
            res.unwrap_or_else(|e| panic!("{handling:?} (force_copy={force_copy}) failed: {e}"));
        }
    }

    #[test]
    fn r66_move_staging_falls_back_when_exclusive_persist_is_unsupported() {
        let fx = Fixture::new();
        let file = fx.wav("fallback-move.wav", &[(Some(0), 2.0)]);
        let (sha, bytes) = file_sha256(&file).unwrap();
        MOVE_LINK_DENIED.set(true);
        MOVE_STAGE_PERSIST_UNSUPPORTED.set(true);
        let outcome = import_file(
            &fx.env(),
            &mut models(),
            &file,
            &ImportOptions {
                handling: Some(Handling::Move),
                ..Default::default()
            },
        );
        MOVE_LINK_DENIED.set(false);
        MOVE_STAGE_PERSIST_UNSUPPORTED.set(false);
        let outcome = outcome.expect("move staging should fall back to exclusive copy");
        assert!(!file.exists(), "original removed after verified move");
        let meeting = fx.lib.load_meeting(&outcome.meeting_id).unwrap();
        let dest = fx.lib.meeting_audio_path(&meeting).unwrap().unwrap();
        assert_eq!(file_sha256(&dest).unwrap(), (sha, bytes));
    }

    #[cfg(unix)]
    #[test]
    fn move_recovery_accepts_shifted_st_dev_and_rejects_replaced_inode() {
        use std::os::unix::fs::MetadataExt as _;

        let stage_interrupted_move = || {
            let fx = Fixture::new();
            let file = fx.wav("reboot-move.wav", &[(Some(0), 2.0)]);
            let orig_ino = fs::metadata(&file).unwrap().ino();
            MOVE_FAIL_AT.set(Some(MoveStep::Verified));
            let opts = ImportOptions {
                handling: Some(Handling::Move),
                ..Default::default()
            };
            import_file(&fx.env(), &mut models(), &file, &opts).unwrap_err();
            MOVE_FAIL_AT.set(None);
            assert!(!file.exists(), "source was moved into staging");

            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = queue.list(IMPORT_KIND).unwrap().remove(0);
            let dir = queue.job_dir(&job.id);
            let jpath = dir.join(MOVE_JOURNAL);
            let mut raw: serde_json::Value = fsutil::read_json(&jpath).unwrap();
            let dev = raw["staged_identity"][0].as_u64().unwrap() ^ 1;
            raw["staged_identity"][0] = serde_json::json!(dev);
            fsutil::write_json_atomic(&jpath, &raw).unwrap();
            let journal = MoveJournal::load(fx.lib.root(), &dir, MOVE_JOURNAL).unwrap();
            assert!(journal.renamed);
            (fx, file, dir, journal, orig_ino)
        };

        // Positive: shifted st_dev allows hard-link restore and staging removal.
        let (fx, file, dir, journal, orig_ino) = stage_interrupted_move();

        let recovered = recover_moves(&fx.env()).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].outcome, MoveOutcome::RolledBack);
        assert_eq!(
            fs::metadata(&file).unwrap().ino(),
            orig_ino,
            "restore_staged must hard-link the original inode when st_dev shifted"
        );
        assert!(
            !journal.staged.exists(),
            "remove_owned_staging must unlink staged file when st_dev shifted"
        );
        assert!(!dir.join(MOVE_JOURNAL).exists());

        // Negative: replaced staged file with identical bytes (new st_ino) is neither
        // hard-linked back nor unlinked from staging.
        let (fx, file, dir, journal, orig_ino) = stage_interrupted_move();
        let bytes = fs::read(&journal.staged).unwrap();
        let old_hold = File::open(&journal.staged).unwrap();
        let replacement = dir.join(".replacement");
        fs::write(&replacement, &bytes).unwrap();
        fs::rename(&replacement, &journal.staged).unwrap();
        let new_staged_ino = fs::metadata(&journal.staged).unwrap().ino();
        assert_ne!(new_staged_ino, orig_ino);
        drop(old_hold);

        let recovered = recover_moves(&fx.env()).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].outcome, MoveOutcome::RolledBack);
        assert!(file.is_file());
        assert_ne!(
            fs::metadata(&file).unwrap().ino(),
            new_staged_ino,
            "restore_staged must not hard-link a replaced inode"
        );
        assert_eq!(
            fs::read(&journal.staged).unwrap(),
            bytes,
            "remove_owned_staging must keep a replaced staged inode"
        );
    }
}
