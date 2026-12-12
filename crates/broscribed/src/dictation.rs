//! Dictation has its own capture lease and worker. The session mutex fences
//! admission against meeting starts and holds, before this manager's mutex.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use broscribe_core::config::{Config, valid_language_tag};
use broscribe_core::dictation::{
    DictationDeliveryRecord, DictationEntry, DictationId, DictationStore,
};
use broscribe_core::dictation_config::{
    DictationAudioRetention, DictationPopupMode, DictationUnloadPolicy,
};
use broscribe_core::schema::now;
use broscribe_ipc::IpcError;
use broscribe_ipc::dictation::{
    DictationEvent, DictationMetrics, DictationMode, DictationRecentsPage, DictationStart,
    DictationStarted, DictationState, DictationStatus, DictationText, DictationWorkerState,
    MAX_CAPTURE_SECONDS, WorkerReply, WorkerRequest,
};
use broscribe_platform::dictation::MuteOutcome;
use broscribe_platform::process_tree::{ProcessTreeHandle, wait_tree};
use broscribe_platform::{CaptureSession, MicCapture, SystemAudioMuter};
use broscribe_platform_native::NativePlatform;
use tokio::sync::{Notify, mpsc as async_mpsc};

use crate::admission::ConnectionId;
use crate::daemon::{Shared, lock};
use crate::worker_cmd::WorkerCommand;

const CAPTURE_LIMIT: Duration = Duration::from_secs(MAX_CAPTURE_SECONDS);
const LEVEL_INTERVAL: Duration = Duration::from_millis(100);
const PARTIAL_WINDOW: Duration = Duration::from_secs(4);
const WORKER_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SAMPLE_RATE: u32 = 192_000;

pub(crate) type Events = async_mpsc::Sender<DictationEvent>;

pub(crate) struct Manager {
    state: Mutex<State>,
    data_dir: PathBuf,
    store: DictationStore,
    mic: Arc<dyn MicCapture>,
    muter: Box<dyn SystemAudioMuter>,
    marker: PathBuf,
    worker_command: WorkerCommand,
    library: PathBuf,
    capture_limit: Duration,
    wake: Notify,
}

#[derive(Default)]
struct State {
    active: Option<Active>,
    worker: Option<Worker>,
    config: Option<Config>,
    model_stamp: Option<[Option<FileStamp>; 2]>,
    checked_config: Option<Instant>,
    last_sweep: Option<Instant>,
    last_issue: Option<String>,
    metrics: DictationMetrics,
}

type FileStamp = (std::time::SystemTime, u64);

struct Active {
    id: DictationId,
    owner: ConnectionId,
    events: Events,
    params: DictationStart,
    created_at: chrono::DateTime<chrono::FixedOffset>,
    deadline: Instant,
    capture: Option<Box<dyn CaptureSession>>,
    muted: bool,
    rate: u32,
    audio: Arc<Mutex<Audio>>,
    last_level: Instant,
    partial_end: usize,
    partial: String,
    final_sent: bool,
    recognized: Option<(String, Option<String>)>,
}

#[derive(Default)]
struct Audio {
    samples: Vec<f32>,
    rate_changed: bool,
}

impl Manager {
    pub(crate) fn new(
        data_dir: &Path,
        library: &Path,
        worker_command: WorkerCommand,
        mic: Arc<dyn MicCapture>,
        muter: Box<dyn SystemAudioMuter>,
    ) -> Self {
        let marker = data_dir.join("dictation/mute-recovery.json");
        let last_issue = muter
            .recover_from_crash_marker(&marker)
            .err()
            .map(|error| error.to_string());
        Self {
            state: Mutex::new(State {
                last_issue,
                ..State::default()
            }),
            data_dir: data_dir.into(),
            store: DictationStore::new(data_dir),
            mic,
            muter,
            marker,
            worker_command,
            library: library.into(),
            capture_limit: CAPTURE_LIMIT,
            wake: Notify::new(),
        }
    }

    pub(crate) fn start(
        &self,
        owner: ConnectionId,
        events: Events,
        mut params: DictationStart,
    ) -> Result<DictationStarted, IpcError> {
        let mut state = lock(&self.state);
        let config = self.refresh(&mut state)?;
        if state.active.is_some() {
            return Err(IpcError::new(
                IpcError::BUSY,
                "a dictation is already active",
            ));
        }
        if events.is_closed() || events.capacity() < 2 {
            return Err(IpcError::new(
                "dictation_connection_closed",
                "the starting connection is closed or has not drained prior dictation events",
            ));
        }
        if params
            .target_app
            .as_ref()
            .is_some_and(|app| app.len() > 512)
        {
            return Err(IpcError::new(
                IpcError::INVALID_REQUEST,
                "The target app identifier is too long.",
            ));
        }
        if let Some(tag) = &mut params.translate_to {
            *tag = tag.trim().to_ascii_lowercase();
            if !valid_language_tag(tag) || matches!(tag.as_str(), "off" | "last") {
                return Err(IpcError::new(
                    IpcError::INVALID_REQUEST,
                    "translation needs a BCP 47 language tag",
                ));
            }
        }
        if params.translate_to.is_none() {
            params.translate_to = config.dictation.translation_target().map(str::to_owned);
        }
        params.ai_rewrite |= params.mode == DictationMode::Ai;
        params.emit_partials &= config.dictation.popup == DictationPopupMode::WithText;
        self.ensure_worker(&mut state)?;

        let audio = Arc::new(Mutex::new(Audio::default()));
        let sink_audio = audio.clone();
        let limit = self.capture_limit;
        let mut source_rate = None;
        let capture = self
            .mic
            .start(
                config.dictation.mic.as_deref(),
                Box::new(move |chunk| {
                    let mut audio = lock(&sink_audio);
                    let rate = *source_rate.get_or_insert(chunk.sample_rate);
                    if chunk.sample_rate != rate || !(1..=MAX_SAMPLE_RATE).contains(&rate) {
                        audio.rate_changed = true;
                        return;
                    }
                    let max_samples = (limit.as_secs_f64() * f64::from(rate)).ceil() as usize;
                    let available = max_samples.saturating_sub(audio.samples.len());
                    audio
                        .samples
                        .extend(chunk.samples_mono_f32.into_iter().take(available));
                }),
            )
            .map_err(|error| {
                state.last_issue = Some(error.to_string());
                IpcError::new(
                    "dictation_microphone",
                    "Could not start the dictation microphone.",
                )
            })?;
        let rate = capture.sample_rate();
        if !(1..=MAX_SAMPLE_RATE).contains(&rate) {
            return Err(IpcError::new(
                "dictation_microphone",
                "The dictation microphone rate is unsupported.",
            ));
        }
        let muted = config.dictation.mute_system && self.mute(&mut state);
        let id = DictationId::generate();
        let start = Instant::now();
        state.active = Some(Active {
            id: id.clone(),
            owner,
            events,
            params,
            created_at: now(),
            deadline: start + limit,
            capture: Some(capture),
            muted,
            rate,
            audio,
            last_level: start,
            partial_end: 0,
            partial: String::new(),
            final_sent: false,
            recognized: None,
        });
        state.metrics.started += 1;
        self.wake.notify_one();
        Ok(DictationStarted { dictation_id: id })
    }

    fn mute(&self, state: &mut State) -> bool {
        let result = broscribe_platform_native::ipc::ensure_private_dir(
            self.marker.parent().expect("marker directory"),
        )
        .map_err(|error| error.to_string())
        .and_then(|()| {
            self.muter
                .mute_for_dictation(&self.marker)
                .map_err(|error| error.to_string())
        });
        match result {
            Ok(MuteOutcome::Muted) => true,
            Ok(MuteOutcome::Unsupported) => {
                state.last_issue = Some("System output muting is unavailable.".into());
                false
            }
            Ok(_) => false,
            Err(error) => {
                state.last_issue = Some(error);
                // A failed attempt may have left a recovery marker.
                true
            }
        }
    }

    pub(crate) fn finish(&self, owner: ConnectionId, id: &DictationId) -> Result<(), IpcError> {
        let mut state = lock(&self.state);
        self.check_owner(&state, owner, id)?;
        self.finish_capture(&mut state);
        self.wake.notify_one();
        Ok(())
    }

    fn finish_capture(&self, state: &mut State) {
        if let Some(active) = state.active.as_mut()
            && active.capture.is_some()
        {
            if let Some(issue) = self.stop_capture(active) {
                state.last_issue = Some(issue);
            }
            active.send(DictationEvent::Processing {
                dictation_id: active.id.clone(),
            });
        }
    }

    pub(crate) fn cancel(&self, owner: ConnectionId, id: &DictationId) -> Result<(), IpcError> {
        let mut state = lock(&self.state);
        self.check_owner(&state, owner, id)?;
        self.end(&mut state, End::Cancel);
        Ok(())
    }

    fn check_owner(
        &self,
        state: &State,
        owner: ConnectionId,
        id: &DictationId,
    ) -> Result<(), IpcError> {
        if state
            .active
            .as_ref()
            .is_some_and(|active| active.owner == owner && active.id == *id)
        {
            Ok(())
        } else {
            Err(IpcError::new(
                "dictation_not_owned",
                "No active dictation with that ID on this connection.",
            ))
        }
    }

    pub(crate) fn disconnect(&self, owner: ConnectionId) {
        let mut state = lock(&self.state);
        if state
            .active
            .as_ref()
            .is_some_and(|active| active.owner == owner)
        {
            self.end(&mut state, End::Cancel);
        }
    }

    pub(crate) fn unload(&self) {
        self.end(&mut lock(&self.state), End::Cancel);
    }

    pub(crate) fn preempt(&self) {
        self.end(&mut lock(&self.state), End::Meeting);
    }

    pub(crate) fn warmup(&self) -> Result<DictationStatus, IpcError> {
        let mut state = lock(&self.state);
        self.refresh(&mut state)?;
        self.ensure_worker(&mut state)?;
        self.wake.notify_one();
        Ok(state.status())
    }

    pub(crate) fn status(&self) -> DictationStatus {
        lock(&self.state).status()
    }

    pub(crate) fn store(&self) -> &DictationStore {
        &self.store
    }

    pub(crate) fn recents(
        &self,
        before: Option<&DictationId>,
    ) -> Result<DictationRecentsPage, IpcError> {
        let entries = self.store.list()?;
        let start = match before {
            Some(id) => {
                entries
                    .iter()
                    .position(|entry| &entry.id == id)
                    .ok_or_else(|| {
                        IpcError::new(
                            "dictation_recents_changed",
                            "Dictation Recents changed. List them again.",
                        )
                    })?
                    + 1
            }
            None => 0,
        };
        let mut page = Vec::new();
        let mut bytes = 0;
        let mut next_before = None;
        for entry in entries.into_iter().skip(start) {
            let size = serde_json::to_vec(&entry)
                .map_err(|_| IpcError::new("internal", "Could not encode dictation history."))?
                .len();
            // Leave space for the response envelope and cursor.
            if size > broscribe_ipc::MAX_LINE_BYTES - 1024 {
                return Err(IpcError::new(
                    "dictation_history_entry_too_large",
                    "A dictation history entry exceeds the IPC limit.",
                ));
            }
            if bytes + size + 1 > broscribe_ipc::MAX_LINE_BYTES - 1024 {
                next_before = page.last().map(|entry: &DictationEntry| entry.id.clone());
                break;
            }
            bytes += size + 1;
            page.push(entry);
        }
        Ok(DictationRecentsPage {
            entries: page,
            next_before,
        })
    }

    fn ensure_worker(&self, state: &mut State) -> Result<(), IpcError> {
        if state.worker.is_none() {
            let result = Worker::spawn(&self.worker_command, &self.library);
            state.worker = Some(result.map_err(|error| {
                state.last_issue = Some(error.to_string());
                IpcError::new("dictation_worker", "Could not start the dictation worker.")
            })?);
        }
        Ok(())
    }

    fn refresh(&self, state: &mut State) -> Result<Config, IpcError> {
        state.checked_config = Some(Instant::now());
        let config = Config::load(&self.data_dir).inspect_err(|error| {
            self.end(state, End::Cancel);
            state.last_issue = Some(format!(
                "Dictation settings could not be read ({})",
                error.code()
            ));
        })?;
        let asr = config
            .dictation
            .asr_model
            .as_deref()
            .unwrap_or(&config.profile.asr);
        let stamp = |path: &Path| {
            let metadata = std::fs::metadata(path).ok()?;
            Some((metadata.modified().ok()?, metadata.len()))
        };
        let model_stamp = [
            stamp(&self.data_dir.join("models.toml")),
            if matches!(
                Path::new(asr).components().next(),
                Some(std::path::Component::Normal(part)) if part == asr
            ) {
                stamp(&self.data_dir.join("models").join(asr).join(".verified"))
            } else {
                None
            },
        ];
        if state.config.as_ref().is_some_and(|old| {
            old.dictation != config.dictation
                || old.profile.asr != config.profile.asr
                || old.profile.llm != config.profile.llm
                || old.providers != config.providers
                || old.hotwords != config.hotwords
        }) || state
            .model_stamp
            .is_some_and(|previous| previous != model_stamp)
        {
            self.end(state, End::Cancel);
        }
        state.config = Some(config.clone());
        state.model_stamp = Some(model_stamp);
        Ok(config)
    }

    fn stop_capture(&self, active: &mut Active) -> Option<String> {
        let stopped = active
            .capture
            .take()
            .and_then(|capture| capture.stop().err())
            .map(|error| error.to_string());
        let restore = if std::mem::take(&mut active.muted) {
            self.muter
                .restore(&self.marker)
                .err()
                .map(|error| error.to_string())
        } else {
            None
        };
        restore.or(stopped)
    }

    fn end(&self, state: &mut State, end: End) {
        if let Some(mut active) = state.active.take() {
            if let Some(issue) = self.stop_capture(&mut active) {
                state.last_issue = Some(issue);
            }
            if matches!(end, End::Meeting) {
                // An outstanding reply might already include more text than
                // the last preview. No model load or inference delays capture.
                if let Some(worker) = state.worker.as_mut() {
                    while let Ok(reply) = worker.replies.try_recv() {
                        match reply {
                            WorkerReply::Partial { text } => active.add_partial(&text),
                            WorkerReply::Recognized {
                                text,
                                source_language,
                            } => {
                                active.recognized = Some((text, source_language));
                            }
                            WorkerReply::Finished { result } => {
                                active.recognized = Some((
                                    result.original_text.unwrap_or(result.text),
                                    result.source_language,
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                let reason = "A meeting recording started.";
                let (text, source_language) = active.recognized.take().unwrap_or_else(|| {
                    (
                        std::mem::take(&mut active.partial),
                        state
                            .config
                            .as_ref()
                            .and_then(|c| c.dictation.language.clone()),
                    )
                });
                if !text.trim().is_empty() {
                    let result = DictationText {
                        text,
                        original_text: None,
                        source_language,
                        target_language: None,
                        ai_rewritten: false,
                    };
                    if let Err(error) = self.save(state, &active, result, Some(reason), None) {
                        state.last_issue = Some(format!(
                            "Could not save pre-empted dictation ({})",
                            error.code()
                        ));
                    }
                }
                state.metrics.preempted += 1;
                active.send(DictationEvent::Preempted {
                    dictation_id: active.id.clone(),
                    reason: reason.into(),
                });
            } else {
                state.metrics.cancelled += 1;
                active.send(DictationEvent::Cancelled {
                    dictation_id: active.id.clone(),
                });
            }
        }
        // Drop sends cancellation, closes stdin and reaps before returning.
        drop(state.worker.take());
    }

    fn fail(&self, state: &mut State, code: &str) {
        let message = match code {
            "model_missing" => "Install the selected dictation ASR model and try again.",
            "dictation_microphone" => "The dictation microphone stopped unexpectedly.",
            "consent_required" => "The dictation text provider needs current consent.",
            _ => "Dictation processing failed.",
        };
        state.last_issue = Some(format!("{message} ({code})"));
        state.metrics.failed += 1;
        if let Some(mut active) = state.active.take() {
            if let Some(issue) = self.stop_capture(&mut active) {
                state.last_issue = Some(issue);
            }
            active.send(DictationEvent::Failed {
                dictation_id: active.id.clone(),
                code: code.to_owned(),
                message: message.into(),
            });
        }
        drop(state.worker.take());
    }

    fn save(
        &self,
        state: &State,
        active: &Active,
        result: DictationText,
        reason: Option<&str>,
        wav: Option<&Path>,
    ) -> broscribe_core::Result<DictationEntry> {
        let config = &state
            .config
            .as_ref()
            .expect("configured dictation")
            .dictation;
        let bytes = match (config.keep_audio, wav) {
            (DictationAudioRetention::Never, _) | (_, None) => None,
            (_, Some(path)) => Some(std::fs::read(path)?),
        };
        self.store.append(
            DictationEntry {
                schema_version: DictationEntry::SCHEMA_VERSION,
                id: active.id.clone(),
                created_at: active.created_at,
                target_app: active.params.target_app.clone(),
                text: result.text,
                original_text: result.original_text,
                source_language: result.source_language,
                target_language: result.target_language,
                ai_rewritten: result.ai_rewritten,
                audio_file: None,
                audio_expires_at: None,
                outcome: DictationDeliveryRecord::SavedOnly {
                    reason: reason.map(str::to_owned),
                },
            },
            bytes.as_deref(),
            config.history_max,
            config.keep_audio,
            now(),
        )
    }

    fn tick(&self) -> Duration {
        let mut state = lock(&self.state);
        let time = Instant::now();
        let sweep = state
            .last_sweep
            .is_none_or(|last| time.duration_since(last) >= Duration::from_secs(60));
        if (sweep || state.worker.is_some())
            && state
                .checked_config
                .is_none_or(|last| time.duration_since(last) >= Duration::from_secs(1))
            && let Ok(config) = self.refresh(&mut state)
            && sweep
        {
            state.last_sweep = Some(time);
            if let Err(error) = self.store.sweep(
                now(),
                config.dictation.history_max,
                config.dictation.keep_audio,
            ) {
                state.last_issue = Some(format!(
                    "Could not apply dictation retention ({})",
                    error.code()
                ));
            }
        }
        if let Some(active) = state.active.as_ref() {
            if active.events.is_closed() {
                self.end(&mut state, End::Cancel);
            } else if active
                .capture
                .as_ref()
                .is_some_and(|capture| capture.failure().is_some())
                || lock(&active.audio).rate_changed
            {
                self.fail(&mut state, "dictation_microphone");
            } else if time >= active.deadline {
                self.finish_capture(&mut state);
            }
        }
        self.poll_worker(&mut state, time);
        if let Err(error) = self.send_audio(&mut state, time) {
            self.fail(&mut state, error.code());
        }
        if state.active.is_some() {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(250)
        }
    }

    fn poll_worker(&self, state: &mut State, time: Instant) {
        let Some(worker) = state.worker.as_mut() else {
            return;
        };
        let response = worker.replies.try_recv();
        let reply = match response {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) if worker.pending && time >= worker.deadline => {
                self.fail(state, "dictation_worker_timeout");
                return;
            }
            Err(mpsc::TryRecvError::Empty) => {
                if !worker.pending
                    && state.active.is_none()
                    && let Some(config) = state.config.as_ref()
                {
                    let expired = match config.dictation.unload_after {
                        DictationUnloadPolicy::Immediate => true,
                        DictationUnloadPolicy::Minutes(n) => {
                            time.duration_since(worker.last_used)
                                >= Duration::from_secs(u64::from(n) * 60)
                        }
                        DictationUnloadPolicy::Never => false,
                    };
                    if expired {
                        drop(state.worker.take());
                    }
                }
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.fail(state, "dictation_worker_exited");
                return;
            }
        };
        if let WorkerReply::Recognized {
            text,
            source_language,
        } = reply
        {
            if let Some(active) = state.active.as_mut() {
                active.recognized = Some((text, source_language));
            }
            return;
        }
        worker.pending = false;
        worker.last_used = time;
        let wav = worker.wav.take();
        match reply {
            WorkerReply::Ready => worker.ready = true,
            WorkerReply::Recognized { .. } => unreachable!("handled as progress"),
            WorkerReply::Partial { text } => {
                if let Some(active) = state.active.as_mut() {
                    active.add_partial(&text);
                    if !text.trim().is_empty() && active.capture.is_some() {
                        active.send(DictationEvent::Partial {
                            dictation_id: active.id.clone(),
                            text: active.partial.clone(),
                        });
                    }
                }
            }
            WorkerReply::Finished { result } => {
                let Some(active) = state.active.take() else {
                    return;
                };
                if result.text.trim().is_empty() {
                    state.metrics.cancelled += 1;
                    active.send(DictationEvent::Cancelled {
                        dictation_id: active.id.clone(),
                    });
                    return;
                }
                match self.save(
                    state,
                    &active,
                    result,
                    None,
                    wav.as_ref().map(tempfile::NamedTempFile::path),
                ) {
                    Ok(entry) => {
                        state.metrics.completed += 1;
                        active.send(DictationEvent::Completed {
                            dictation_id: active.id.clone(),
                            entry: Box::new(entry),
                        });
                    }
                    Err(error) => {
                        state.active = Some(active);
                        self.fail(state, error.code());
                    }
                }
            }
            WorkerReply::Failed { code } => self.fail(state, &code),
            WorkerReply::Cancelled => self.end(state, End::Cancel),
        }
    }

    fn send_audio(&self, state: &mut State, time: Instant) -> broscribe_core::Result<()> {
        let (Some(active), Some(worker)) = (&mut state.active, &mut state.worker) else {
            return Ok(());
        };
        if active.capture.is_some() && time.duration_since(active.last_level) >= LEVEL_INTERVAL {
            let audio = lock(&active.audio);
            let count =
                (u64::from(active.rate) * LEVEL_INTERVAL.as_millis() as u64 / 1000) as usize;
            let level = broscribe_platform::capture::levels(
                &audio.samples[audio.samples.len().saturating_sub(count)..],
            )
            .1;
            active.last_level = time;
            if level.is_finite() {
                active.send(DictationEvent::Level {
                    dictation_id: active.id.clone(),
                    level: level.clamp(0., 1.),
                });
            }
        }
        if worker.pending || active.final_sent {
            return Ok(());
        }
        let audio = lock(&active.audio);
        let window = active.rate as usize * PARTIAL_WINDOW.as_secs() as usize;
        let finish = active.capture.is_none();
        let samples = if finish {
            &audio.samples[..]
        } else if active.params.emit_partials && audio.samples.len() >= active.partial_end + window
        {
            let start = active.partial_end;
            active.partial_end += window;
            &audio.samples[start..active.partial_end]
        } else {
            return Ok(());
        };
        if samples.is_empty() {
            drop(audio);
            let active = state.active.take().expect("dictation active");
            state.metrics.cancelled += 1;
            active.send(DictationEvent::Cancelled {
                dictation_id: active.id.clone(),
            });
            return Ok(());
        }
        let mut wav = tempfile::Builder::new().suffix(".wav").tempfile()?;
        crate::audio_check::write_wav(wav.as_file_mut(), samples, active.rate)?;
        let request = if finish {
            active.final_sent = true;
            WorkerRequest::Finish {
                wav: wav.path().into(),
                ai_rewrite: active.params.ai_rewrite,
                translate_to: active.params.translate_to.clone(),
            }
        } else {
            WorkerRequest::TranscribeChunk {
                wav: wav.path().into(),
                emit_partials: true,
            }
        };
        worker.send(&request)?;
        worker.wav = Some(wav);
        Ok(())
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.unload();
    }
}

#[derive(Clone, Copy)]
enum End {
    Cancel,
    Meeting,
}

impl Active {
    fn send(&self, event: DictationEvent) {
        // Leave room for the processing and terminal transitions even if
        // the client is consuming telemetry slowly.
        if matches!(
            event,
            DictationEvent::Level { .. } | DictationEvent::Partial { .. }
        ) && self.events.capacity() <= 4
        {
            return;
        }
        let _ = self.events.try_send(event);
    }

    fn add_partial(&mut self, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            if !self.partial.is_empty() {
                self.partial.push(' ');
            }
            self.partial.push_str(text);
        }
    }
}

impl State {
    fn status(&self) -> DictationStatus {
        DictationStatus {
            state: match &self.active {
                Some(active) if active.capture.is_some() => DictationState::Recording,
                Some(_) => DictationState::Processing,
                None => DictationState::Idle,
            },
            dictation_id: self.active.as_ref().map(|active| active.id.clone()),
            worker: match &self.worker {
                Some(worker) if worker.ready => DictationWorkerState::Ready,
                Some(_) => DictationWorkerState::Loading,
                None => DictationWorkerState::Unloaded,
            },
            last_issue: self.last_issue.clone(),
            metrics: self.metrics.clone(),
        }
    }
}

pub(crate) async fn run(shared: Arc<Shared>) {
    loop {
        let s = shared.clone();
        let Ok(interval) = tokio::task::spawn_blocking(move || s.dictation.tick()).await else {
            break;
        };
        tokio::select! {
            () = shared.shutdown.wait() => break,
            () = shared.dictation.wake.notified() => {}
            () = tokio::time::sleep(interval) => {}
        }
    }
}

struct Worker {
    input: Option<Box<dyn Write + Send>>,
    process: Option<WorkerProcess>,
    replies: mpsc::Receiver<WorkerReply>,
    wav: Option<tempfile::NamedTempFile>,
    ready: bool,
    pending: bool,
    deadline: Instant,
    last_used: Instant,
}

struct WorkerProcess {
    child: Child,
    tree: Box<dyn ProcessTreeHandle>,
    reader: std::thread::JoinHandle<()>,
}

impl Worker {
    fn spawn(command: &WorkerCommand, library: &Path) -> broscribe_core::Result<Self> {
        let mut command = command.std_command(library, &[OsStr::new("dictate")]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let control = NativePlatform::process_tree_control();
        control
            .prepare(&mut command)
            .map_err(|e| broscribe_core::Error::Internal(e.to_string()))?;
        let mut child = command.spawn()?;
        let tree = control.attach(&child).map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            broscribe_core::Error::Internal(e.to_string())
        })?;
        let input = Box::new(child.stdin.take().expect("piped dictation stdin"));
        let output = child.stdout.take().expect("piped dictation stdout");
        let (sender, replies) = mpsc::sync_channel(4);
        let reader = std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                let mut line = Vec::new();
                let mut limited =
                    std::io::Read::take(&mut output, broscribe_ipc::MAX_LINE_BYTES as u64);
                if !matches!(limited.read_until(b'\n', &mut line), Ok(1..))
                    || line.len() >= broscribe_ipc::MAX_LINE_BYTES
                {
                    break;
                }
                let Ok(reply) = serde_json::from_slice::<WorkerReply>(&line) else {
                    break;
                };
                if sender.try_send(reply).is_err() {
                    break;
                }
            }
        });
        let start = Instant::now();
        let mut worker = Self {
            input: Some(input),
            process: Some(WorkerProcess {
                child,
                tree,
                reader,
            }),
            replies,
            wav: None,
            ready: false,
            pending: false,
            deadline: start,
            last_used: start,
        };
        worker.send(&WorkerRequest::Warmup)?;
        Ok(worker)
    }

    fn send(&mut self, request: &WorkerRequest) -> broscribe_core::Result<()> {
        self.write(request)?;
        self.pending = true;
        self.deadline = Instant::now() + WORKER_TIMEOUT;
        Ok(())
    }

    fn write(&mut self, request: &WorkerRequest) -> std::io::Result<()> {
        let pipe = self.input.as_mut().expect("live worker has stdin");
        let mut line = serde_json::to_vec(request).map_err(std::io::Error::other)?;
        line.push(b'\n');
        pipe.write_all(&line)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.write(&WorkerRequest::Cancel);
        let _ = self.write(&WorkerRequest::Shutdown);
        drop(self.input.take());
        if let Some(mut process) = self.process.take() {
            let deadline = Instant::now() + Duration::from_millis(500);
            if wait_tree(
                process.tree.as_mut(),
                &mut process.child,
                Some(deadline),
                None,
            )
            .is_err()
            {
                let _ = process.child.kill();
                let _ = process.child.wait();
            }
            let _ = process.reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use broscribe_platform::fakes::{AudioMuteCall, FakeMicCapture, FakeSystemAudioMuter};

    use super::*;

    const OWNER: ConnectionId = ConnectionId(1);
    const OTHER: ConnectionId = ConnectionId(2);

    struct Muter(Arc<FakeSystemAudioMuter>);

    impl SystemAudioMuter for Muter {
        fn mute_for_dictation(&self, path: &Path) -> broscribe_platform::Result<MuteOutcome> {
            self.0.mute_for_dictation(path)
        }

        fn restore(&self, path: &Path) -> broscribe_platform::Result<()> {
            self.0.restore(path)
        }

        fn recover_from_crash_marker(&self, path: &Path) -> broscribe_platform::Result<bool> {
            self.0.recover_from_crash_marker(path)
        }
    }

    struct WorkerInput(Arc<Mutex<Vec<WorkerRequest>>>);

    impl Write for WorkerInput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).push(serde_json::from_slice(bytes).map_err(std::io::Error::other)?);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Fixture {
        manager: Manager,
        mic: Arc<FakeMicCapture>,
        muter: Arc<FakeSystemAudioMuter>,
        requests: Arc<Mutex<Vec<WorkerRequest>>>,
        replies: mpsc::Sender<WorkerReply>,
        _data: tempfile::TempDir,
    }

    impl Fixture {
        fn new(mute: bool, limit: Duration) -> Self {
            let data = tempfile::tempdir().unwrap();
            Config::update(data.path(), |config| {
                config.dictation.mute_system = mute;
                config.dictation.keep_audio = DictationAudioRetention::Days3;
                Ok(())
            })
            .unwrap();
            let marker = data.path().join("dictation/mute-recovery.json");
            let mic = Arc::new(FakeMicCapture::new(16_000));
            let muter = Arc::new(FakeSystemAudioMuter::default());
            muter.mute_for_dictation(&marker).unwrap();
            let mut manager = Manager::new(
                data.path(),
                data.path(),
                WorkerCommand::new("unused"),
                mic.clone(),
                Box::new(Muter(muter.clone())),
            );
            assert!(!muter.muted());
            assert!(muter.calls().contains(&AudioMuteCall::Recover(marker)));
            manager.capture_limit = limit;
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (replies, received) = mpsc::channel();
            let start = Instant::now();
            lock(&manager.state).worker = Some(Worker {
                input: Some(Box::new(WorkerInput(requests.clone()))),
                process: None,
                replies: received,
                wav: None,
                ready: true,
                pending: false,
                deadline: start,
                last_used: start,
            });
            Self {
                manager,
                mic,
                muter,
                requests,
                replies,
                _data: data,
            }
        }

        fn start(&self) -> (DictationId, async_mpsc::Receiver<DictationEvent>) {
            let (send, receive) = async_mpsc::channel(32);
            let started = self
                .manager
                .start(OWNER, send, DictationStart::default())
                .unwrap();
            (started.dictation_id, receive)
        }
    }

    #[test]
    fn owner_and_unique_id_fence_capture_and_disconnect_restores_mute() {
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (id, mut rec) = fixture.start();
        let (other, mut outside) = async_mpsc::channel(32);
        assert_eq!(
            fixture
                .manager
                .start(OTHER, other.clone(), Default::default())
                .unwrap_err()
                .code,
            IpcError::BUSY
        );
        assert_eq!(
            fixture.manager.finish(OTHER, &id).unwrap_err().code,
            "dictation_not_owned"
        );
        assert_eq!(
            fixture
                .manager
                .cancel(OWNER, &DictationId::generate())
                .unwrap_err()
                .code,
            "dictation_not_owned"
        );
        assert!(fixture.muter.muted());
        lock(&fixture.manager.state)
            .active
            .as_mut()
            .unwrap()
            .last_level = Instant::now() - LEVEL_INTERVAL;
        fixture.manager.tick();
        assert!(
            matches!(rec.try_recv().unwrap(), DictationEvent::Level { dictation_id, level } if dictation_id == id && level > 0.0)
        );
        assert!(outside.try_recv().is_err());
        fixture.manager.disconnect(OTHER);
        assert!(fixture.muter.muted());
        fixture.manager.disconnect(OWNER);
        assert!(!fixture.muter.muted());
        assert_eq!(
            fixture
                .mic
                .stopped
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(
            matches!(rec.try_recv().unwrap(), DictationEvent::Cancelled { dictation_id } if dictation_id == id)
        );
        assert!(matches!(
            lock(&fixture.requests).as_slice(),
            [WorkerRequest::Cancel, WorkerRequest::Shutdown]
        ));
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );
        assert!(fixture.manager.store.list().unwrap().is_empty());
    }

    #[test]
    fn capture_ceiling_stops_mute_and_saves_a_private_bounded_wav() {
        let fixture = Fixture::new(true, Duration::from_millis(100));
        let (id, mut rec) = fixture.start();
        lock(&fixture.manager.state)
            .active
            .as_mut()
            .unwrap()
            .deadline = Instant::now();
        fixture.manager.tick();
        assert!(
            matches!(rec.try_recv().unwrap(), DictationEvent::Processing { dictation_id } if dictation_id == id)
        );
        assert!(!fixture.muter.muted());
        {
            let requests = lock(&fixture.requests);
            let [WorkerRequest::Finish { wav, .. }] = requests.as_slice() else {
                panic!("expected final WAV request")
            };
            let metadata = std::fs::metadata(wav).unwrap();
            assert_eq!(metadata.len(), 44 + 1600 * 4);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            }
        }
        fixture
            .replies
            .send(WorkerReply::Finished {
                result: DictationText {
                    text: "A short synthetic dictation.".into(),
                    original_text: None,
                    source_language: Some("en".into()),
                    target_language: None,
                    ai_rewritten: false,
                },
            })
            .unwrap();
        fixture.manager.tick();
        let DictationEvent::Completed {
            dictation_id,
            entry,
        } = rec.try_recv().unwrap()
        else {
            panic!("expected final entry")
        };
        assert_eq!(dictation_id, id);
        assert_eq!(
            fixture.manager.store.get(&id).unwrap(),
            Some(*entry.clone())
        );
        assert!(
            fixture
                .manager
                .store
                .audio_path(&entry)
                .unwrap()
                .unwrap()
                .is_file()
        );
        assert_eq!(fixture.manager.status().worker, DictationWorkerState::Ready);
    }

    #[test]
    fn meeting_preemption_keeps_recognized_text_for_copy_and_reaps_worker() {
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (id, mut rec) = fixture.start();
        fixture
            .replies
            .send(WorkerReply::Recognized {
                text: "Copy this sentence.".into(),
                source_language: None,
            })
            .unwrap();
        fixture.manager.preempt();
        assert!(!fixture.muter.muted());
        assert!(
            matches!(rec.try_recv().unwrap(), DictationEvent::Preempted { dictation_id, .. } if dictation_id == id)
        );
        let entry = fixture.manager.store.get(&id).unwrap().unwrap();
        assert_eq!(entry.text, "Copy this sentence.");
        assert!(matches!(
            entry.outcome,
            DictationDeliveryRecord::SavedOnly { reason: Some(_) }
        ));
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );
    }

    #[tokio::test]
    async fn admitted_lifecycle_holds_end_capture_before_answering() {
        use broscribe_ipc::{Call, Request};
        for call in [
            Call::InstallAcquire,
            Call::LibrarySwitchAcquire,
            Call::ShutdownAcquire,
            Call::ShutdownIfIdle,
            Call::Shutdown,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
            let fixture = Fixture::new(true, CAPTURE_LIMIT);
            let muter = fixture.muter.clone();
            Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
            let mut source = daemon.connect();
            let mut events = source.take_dictation_events();
            let started = source
                .handle(Request::new(Call::DictationStart(Default::default())))
                .await;
            let id: DictationStarted = serde_json::from_value(started.outcome.unwrap()).unwrap();
            assert!(muter.muted());
            let holder = daemon.connect();
            let response = holder.handle(Request::new(call.clone())).await;
            assert!(
                response.outcome.is_ok(),
                "{}: {:?}",
                call.method(),
                response.outcome
            );
            assert!(!muter.muted());
            assert_eq!(
                daemon.shared.dictation.status().worker,
                DictationWorkerState::Unloaded
            );
            assert!(
                matches!(events.try_recv().unwrap(), DictationEvent::Cancelled { dictation_id } if dictation_id == id.dictation_id)
            );
            if matches!(
                call,
                Call::InstallAcquire | Call::LibrarySwitchAcquire | Call::ShutdownAcquire
            ) {
                let refused = source
                    .handle(Request::new(Call::DictationStart(Default::default())))
                    .await;
                assert_eq!(refused.outcome.unwrap_err().code, IpcError::INSTALLING);
            }
        }
    }

    #[test]
    fn warm_worker_expires_and_reloads_on_settings_changes() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        fixture.manager.warmup().unwrap();
        lock(&fixture.manager.state)
            .worker
            .as_mut()
            .unwrap()
            .last_used = Instant::now() - Duration::from_secs(600);
        fixture.manager.tick();
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );

        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        let (_, mut rec) = fixture.start();
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.asr_model = Some("different-asr".into());
            Ok(())
        })
        .unwrap();
        lock(&fixture.manager.state).checked_config = None;
        fixture.manager.tick();
        assert!(matches!(
            rec.try_recv().unwrap(),
            DictationEvent::Cancelled { .. }
        ));
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );
    }
}
