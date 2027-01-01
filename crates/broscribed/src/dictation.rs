//! Dictation has its own capture lease and worker. The session mutex fences
//! admission against meeting starts and holds. It may take the short-lived
//! state lock, but never the operation lock used for devices, storage and workers.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use broscribe_core::config::{Config, validate_model_id};
use broscribe_core::dictation::{
    DICTATION_TARGET_BLOCKED, DictationDeliveryRecord, DictationEntry, DictationId, DictationStage,
    DictationStore, MAX_TEXT_BYTES, RewriteReview, validate_dictation_text,
};
use broscribe_core::dictation_config::{
    DictationAudioRetention, DictationPopupMode, DictationUnloadPolicy,
    normalize_translate_language,
};
use broscribe_core::schema::now;
use broscribe_ipc::IpcError;
use broscribe_ipc::dictation::{
    DictationEvent, DictationInput, DictationMetrics, DictationMode, DictationRecentsPage,
    DictationStart, DictationStarted, DictationState, DictationStatus, DictationText,
    DictationWorkerState, MAX_CAPTURE_SECONDS, RECOGNITION_TIMEOUT, TRANSFORMS_TIMEOUT,
    WORKER_TIMEOUT, WorkerFence, WorkerReply, WorkerRequest,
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
const MUTE_RECOVERY_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SAMPLE_RATE: u32 = 192_000;
const REPLY_QUEUE_SIZE: usize = 4;

pub(crate) type Events = async_mpsc::Sender<DictationEvent>;

pub(crate) struct Manager {
    // Blocking operations serialize device ownership and worker reaping. Admission
    // and disconnect flags take only state, even while an operation is in flight.
    operation: Mutex<()>,
    state: Mutex<State>,
    capture: Mutex<Option<Box<dyn CaptureSession>>>,
    data_dir: PathBuf,
    config_cache: broscribe_core::config::ConfigCache,
    history_config_cache: broscribe_core::config::ConfigCache,
    store: DictationStore,
    mic: Arc<dyn MicCapture>,
    muter: Box<dyn SystemAudioMuter>,
    marker: PathBuf,
    worker_command: WorkerCommand,
    library: PathBuf,
    capture_limit: Duration,
    wake: Arc<Notify>,
}

#[derive(Default)]
struct State {
    starting: Option<Starting>,
    stopping_capture: bool,
    unloading: usize,
    active: Option<Active>,
    worker: Option<Worker>,
    sending_worker: Option<DictationWorkerState>,
    pending_unload: bool,
    config: Option<Arc<Config>>,
    models_snapshot: Option<broscribe_core::config::ModelsSnapshot>,
    verified_bytes: Option<Option<Vec<u8>>>,
    checked_config: Option<Instant>,
    last_sweep: Option<Instant>,
    /// Last failed retention-sweep refresh; backs off periodic retries to 60 s
    /// without marking `last_sweep` completed.
    last_sweep_error: Option<Instant>,
    mute_recovery_pending: bool,
    last_mute_recovery: Option<Instant>,
    mute_issue: Option<String>,
    last_issue: Option<String>,
    metrics: DictationMetrics,
}

struct Starting {
    id: DictationId,
    owner: Option<ConnectionId>,
    cancelled: bool,
}

#[derive(Clone)]
struct Replay {
    id: DictationId,
    revision: String,
}

impl Replay {
    fn wav(&self, store: &DictationStore) -> broscribe_core::Result<Vec<u8>> {
        let recording = store.recording(&self.id)?;
        if recording.revision != self.revision {
            return Err(broscribe_core::confirmation::changed());
        }
        Ok(recording.wav)
    }
}

enum SpeechCheck {
    Off,
    Requested,
    Detected,
}

struct Active {
    id: DictationId,
    owner: ConnectionId,
    disconnected: bool,
    meeting_pending: bool,
    events: Events,
    params: DictationStart,
    temporary: bool,
    replay: Option<Replay>,
    created_at: chrono::DateTime<chrono::FixedOffset>,
    deadline: Instant,
    recording: bool,
    muted: bool,
    mic_fallback: bool,
    audio: Arc<Mutex<Audio>>,
    last_level: Instant,
    partial_end: usize,
    partial: String,
    final_sent: bool,
    target_check: Option<(WorkerFence, u64)>,
    recognized: Option<(DictationText, Option<DictationStage>)>,
    rewrite_review: Option<RewriteReview>,
    speech_check: SpeechCheck,
}

#[derive(Default)]
struct Audio {
    channel_fallback: bool,
    source_rate: Option<u32>,
    source_remaining: usize,
    first_signal: Option<Instant>,
    resampler: broscribe_capture::resample::Resample16k,
    invalid_input: bool,
}

impl Audio {
    fn receive(&mut self, chunk: broscribe_platform::MicChunk, arrived: Instant, limit: Duration) {
        use broscribe_platform::PcmSink as _;
        let samples = &chunk.samples_mono_f32;
        if samples.is_empty() || self.invalid_input {
            return;
        }
        let rate = chunk.sample_rate;
        if self.source_rate.is_none() {
            let max_16k = (limit.as_secs_f64()
                * f64::from(broscribe_capture::resample::TARGET_RATE))
            .ceil() as usize;
            self.resampler.set_max_out_samples(max_16k);
            if !(1..=MAX_SAMPLE_RATE).contains(&rate) || self.resampler.format(rate).is_err() {
                self.invalid_input = true;
                return;
            }
            self.source_rate = Some(rate);
            self.source_remaining = (limit.as_secs_f64() * f64::from(rate)).ceil() as usize;
        }
        // A callback can straddle the limit. Keep its discarded tail out of
        // both the signal detector and the resampling filter.
        if self.source_remaining == 0 {
            return;
        }
        let samples = &samples[..samples.len().min(self.source_remaining)];
        self.source_remaining -= samples.len();
        if self.source_rate != Some(rate)
            || samples.iter().any(|s| !s.is_finite())
            || self.resampler.samples(samples).is_err()
        {
            self.invalid_input = true;
        } else if self.first_signal.is_none() && samples.iter().any(|&s| s != 0.) {
            self.first_signal = Some(arrived);
        }
    }

    fn input(&self, time: Instant, mic_fallback: bool) -> DictationInput {
        DictationInput {
            first_signal_age_ms: self
                .first_signal
                .map(|first| time.saturating_duration_since(first).as_millis() as u64),
            mic_fallback,
            channel_fallback: self.channel_fallback,
        }
    }

    fn capture_error(&self) -> Option<&'static str> {
        if self.invalid_input {
            Some("dictation_microphone")
        } else if self.source_rate.is_none() {
            Some("dictation_no_input")
        } else if self.first_signal.is_none() {
            Some("dictation_zero_input")
        } else {
            None
        }
    }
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
        let recovered = muter.recover_from_crash_marker(&marker);
        let mute_recovery_pending = recovered.is_err() || marker.exists();
        let mute_issue = match recovered {
            Ok(_) if marker.exists() => Some(
                "System audio unmute is still pending until the muted output reconnects."
                    .to_string(),
            ),
            Ok(_) => None,
            Err(error) => Some(error.to_string()),
        };
        let store = DictationStore::new(data_dir);
        let last_issue = store
            .sweep_scratch()
            .err()
            .map(|error| format!("Could not clean dictation scratch audio ({})", error.code()));
        Self {
            operation: Mutex::new(()),
            capture: Mutex::new(None),
            state: Mutex::new(State {
                mute_recovery_pending,
                mute_issue,
                last_issue,
                ..State::default()
            }),
            data_dir: data_dir.into(),
            config_cache: broscribe_core::config::ConfigCache::new(),
            history_config_cache: broscribe_core::config::ConfigCache::new(),
            store,
            mic,
            muter,
            marker,
            worker_command,
            library: library.into(),
            capture_limit: CAPTURE_LIMIT,
            wake: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn reserve(&self, owner: Option<ConnectionId>) -> Result<DictationId, IpcError> {
        let mut state = lock(&self.state);
        if state.unloading > 0 {
            return Err(IpcError::new(
                IpcError::BUSY,
                "dictation is unloading for a maintenance hold",
            ));
        }
        if state.starting.is_some() || (owner.is_some() && state.active.is_some()) {
            return Err(IpcError::new(
                IpcError::BUSY,
                "a dictation is already active or starting",
            ));
        }
        let id = DictationId::generate();
        state.starting = Some(Starting {
            id: id.clone(),
            owner,
            cancelled: false,
        });
        Ok(id)
    }

    pub(crate) fn is_active(&self) -> bool {
        let state = lock(&self.state);
        state.stopping_capture
            || state.active.is_some()
            || state
                .starting
                .as_ref()
                .is_some_and(|start| start.owner.is_some())
    }

    pub(crate) fn has_dictation_for(&self, owner: ConnectionId) -> bool {
        let state = lock(&self.state);
        state
            .active
            .as_ref()
            .is_some_and(|active| active.owner == owner)
            || state
                .starting
                .as_ref()
                .is_some_and(|start| start.owner == Some(owner))
    }

    pub(crate) fn begin_unload(&self) -> UnloadGuard<'_> {
        let mut state = lock(&self.state);
        state.unloading += 1;
        if let Some(start) = state.starting.as_mut() {
            start.cancelled = true;
        }
        UnloadGuard {
            manager: self,
            finished: false,
        }
    }

    pub(crate) fn finish_unload(&self, mut guard: UnloadGuard<'_>) {
        let _operation = lock(&self.operation);
        self.end(End::Cancel);
        lock(&self.state).unloading -= 1;
        guard.finished = true;
    }

    pub(crate) fn reserve_meeting(&self) {
        let mut state = lock(&self.state);
        if let Some(start) = state.starting.as_mut() {
            start.cancelled = true;
        }
        if let Some(active) = state.active.as_mut() {
            active.meeting_pending = true;
        }
    }

    fn with_reservation<T>(
        &self,
        id: &DictationId,
        run: impl FnOnce() -> Result<T, IpcError>,
    ) -> Result<T, IpcError> {
        let _operation = lock(&self.operation);
        let result = self.check_start(id).and_then(|()| run());
        lock(&self.state).starting.take();
        result
    }

    fn check_start(&self, id: &DictationId) -> Result<(), IpcError> {
        lock(&self.state).check_start(id)
    }

    pub(crate) fn start(
        &self,
        id: DictationId,
        owner: ConnectionId,
        events: Events,
        params: DictationStart,
        temporary: bool,
        closed: impl Fn() -> bool,
    ) -> Result<DictationStarted, IpcError> {
        self.with_reservation(&id, || {
            self.open_capture(&id, owner, events, params, temporary, closed)
        })
    }

    /// One fresh, connection-owned session per replay. It uses the same
    /// meeting preemption and worker timeouts without opening a microphone.
    pub(crate) fn retranscribe(
        &self,
        id: DictationId,
        owner: ConnectionId,
        events: Events,
        saved: DictationId,
        revision: String,
        closed: impl Fn() -> bool,
    ) -> Result<DictationStarted, IpcError> {
        self.with_reservation(&id, || {
            self.refresh()?;
            let replay = Replay {
                id: saved,
                revision,
            };
            // Even a direct IPC caller must have a current recording before
            // we load a model. Recheck after warmup and before returning text.
            replay.wav(&self.store)?;
            self.check_start(&id)?;
            let check_client = || {
                if closed() || events.is_closed() || events.capacity() < 2 {
                    return Err(IpcError::new(
                        "dictation_connection_closed",
                        "No active client for the preview.",
                    ));
                }
                Ok(())
            };
            check_client()?;
            self.ensure_worker()?;
            let mut state = lock(&self.state);
            if let Err(error) = state.check_start(&id).and_then(|()| check_client()) {
                drop(state);
                self.end(End::Cancel);
                return Err(error);
            }
            let time = Instant::now();
            state.active = Some(Active {
                id: id.clone(),
                owner,
                events,
                disconnected: false,
                meeting_pending: false,
                params: DictationStart {
                    mode: DictationMode::Literal,
                    ..Default::default()
                },
                temporary: true,
                replay: Some(replay),
                created_at: now(),
                deadline: time,
                recording: false,
                muted: false,
                mic_fallback: false,
                audio: Arc::default(),
                last_level: time,
                partial_end: 0,
                partial: String::new(),
                final_sent: false,
                target_check: None,
                recognized: None,
                rewrite_review: None,
                speech_check: SpeechCheck::Off,
            });
            state.metrics.started += 1;
            self.wake.notify_one();
            Ok(DictationStarted {
                dictation_id: id.clone(),
            })
        })
    }

    fn open_capture(
        &self,
        id: &DictationId,
        owner: ConnectionId,
        events: Events,
        mut params: DictationStart,
        temporary: bool,
        closed: impl Fn() -> bool,
    ) -> Result<DictationStarted, IpcError> {
        let config = self.refresh()?;
        let check_client = || {
            if closed() || events.is_closed() || events.capacity() < 2 {
                return Err(IpcError::new(
                    "dictation_connection_closed",
                    "the starting connection is closed or has not drained prior dictation events",
                ));
            }
            Ok(())
        };
        check_client()?;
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
        if params.mode == DictationMode::Literal {
            if params.ai_rewrite || params.translate_to.is_some() {
                return Err(IpcError::new(
                    IpcError::INVALID_REQUEST,
                    "Literal dictation cannot be translated or rewritten.",
                ));
            }
        } else if let Some(tag) = params
            .translate_to
            .as_deref()
            .or_else(|| config.dictation.translation_target())
        {
            params.translate_to = Some(translation_target(tag)?);
        }
        params.ai_rewrite |= params.mode == DictationMode::Ai;
        params.emit_partials &= config.dictation.popup == DictationPopupMode::WithText;
        self.check_start(id)?;

        let audio = Arc::new(Mutex::new(Audio::default()));
        let sink_audio = audio.clone();
        let limit = self.capture_limit;
        let mic = broscribe_capture::session::pinned_input(
            self.mic.as_ref(),
            config.dictation.mic.as_deref(),
        );
        // Device enumeration can block while the owner cancels or a meeting starts.
        self.check_start(id)?;
        check_client()?;
        let capture = self
            .mic
            .start_with_options(
                mic.as_ref().map(|device| device.id.as_str()),
                Box::new(move |chunk| {
                    let arrived = Instant::now();
                    lock(&sink_audio).receive(chunk, arrived, limit);
                }),
                broscribe_platform::MicOptions::configured(&config.audio, None),
            )
            .map_err(|error| {
                self.issue(error.to_string());
                IpcError::new(
                    "dictation_microphone",
                    "Could not start the dictation microphone.",
                )
            })?;
        if !(1..=MAX_SAMPLE_RATE).contains(&capture.sample_rate()) || lock(&audio).invalid_input {
            let _ = capture.stop();
            return Err(IpcError::new(
                "dictation_microphone",
                "The dictation microphone returned invalid audio or changed its sample rate.",
            ));
        }
        lock(&audio).channel_fallback = matches!(
            capture.input_channel(),
            broscribe_platform::InputChannel::Unavailable { .. }
        );
        let start = Instant::now();
        let mut active = Active {
            id: id.clone(),
            owner,
            disconnected: false,
            meeting_pending: false,
            events,
            params,
            temporary,
            replay: None,
            created_at: now(),
            deadline: start + limit,
            recording: true,
            muted: false,
            mic_fallback: config.dictation.mic.is_some() && mic.is_none(),
            audio,
            last_level: start,
            partial_end: 0,
            partial: String::new(),
            final_sent: false,
            target_check: None,
            recognized: None,
            rewrite_review: None,
            speech_check: SpeechCheck::Off,
        };
        let prepare = self.check_start(id).and_then(|()| {
            active.muted = config.dictation.mute_system && self.mute();
            self.check_start(id)?;
            self.ensure_worker()?;
            Ok(())
        });
        let mut state = lock(&self.state);
        let admitted = prepare.and_then(|()| state.check_start(id)).and_then(|()| {
            if closed() || active.events.is_closed() {
                Err(IpcError::new(
                    "dictation_connection_closed",
                    "the starting connection closed",
                ))
            } else {
                Ok(())
            }
        });
        if let Err(error) = admitted {
            drop(state);
            let _ = self.stop_capture(Some(capture), active.muted);
            self.end(End::Cancel);
            return Err(error);
        }
        state.active = Some(active);
        *lock(&self.capture) = Some(capture);
        state.metrics.started += 1;
        self.wake.notify_one();
        Ok(DictationStarted {
            dictation_id: id.clone(),
        })
    }

    fn record_mute_issue(&self, issue: String) {
        lock(&self.state).mute_issue = Some(issue);
    }

    fn retry_mute_recovery(&self, time: Instant) -> bool {
        let result = self.muter.restore(&self.marker);
        let pending = result.is_err() || self.marker.exists();
        let mut state = lock(&self.state);
        state.last_mute_recovery = Some(time);
        state.mute_recovery_pending = pending;
        match result {
            Ok(()) if !pending => {
                state.mute_issue = None;
                true
            }
            Ok(()) => {
                state.mute_issue = Some(
                    "System audio unmute is still pending until the muted output reconnects."
                        .to_string(),
                );
                false
            }
            Err(error) => {
                state.mute_issue = Some(error.to_string());
                false
            }
        }
    }

    fn recover_pending_mute(&self, time: Instant) {
        let due = {
            let state = lock(&self.state);
            state.active.as_ref().is_none_or(|active| !active.recording)
                && !state.stopping_capture
                && state.starting.is_none()
                && state.mute_recovery_pending
                && state
                    .last_mute_recovery
                    .is_none_or(|last| time.duration_since(last) >= MUTE_RECOVERY_INTERVAL)
        };
        if due {
            let _ = self.retry_mute_recovery(time);
        }
    }

    fn mute(&self) -> bool {
        if lock(&self.state).mute_recovery_pending || self.marker.exists() {
            let _ = self.retry_mute_recovery(Instant::now());
        }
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
                self.record_mute_issue("System output muting is unavailable.".into());
                false
            }
            Ok(_) => false,
            Err(error) => {
                if self.marker.exists() {
                    lock(&self.state).mute_recovery_pending = true;
                }
                self.record_mute_issue(error);
                // A failed attempt may have left a recovery marker.
                true
            }
        }
    }

    pub(crate) fn finish(
        &self,
        owner: ConnectionId,
        id: &DictationId,
        check_speech: bool,
    ) -> Result<bool, IpcError> {
        let _operation = lock(&self.operation);
        lock(&self.state).check_owner(owner, id)?;
        let processing = self.finish_capture(check_speech);
        self.wake.notify_one();
        Ok(processing)
    }

    /// Only the capture owner can answer the outstanding worker challenge.
    /// This does not start a new audio request or extend either deadline.
    pub(crate) fn target_decision(
        &self,
        owner: ConnectionId,
        id: &DictationId,
        attempt: u64,
        allowed: bool,
    ) -> Result<(), IpcError> {
        let _operation = lock(&self.operation);
        let mut state = lock(&self.state);
        state.check_owner(owner, id)?;
        let State { active, worker, .. } = &mut *state;
        let active = active.as_mut().expect("checked owner");
        let stale = || IpcError::new("dictation_processing", "No matching target check.");
        let (fence, _) = active
            .target_check
            .as_ref()
            .filter(|(_, pending)| *pending == attempt)
            .ok_or_else(stale)?;
        let worker = worker
            .as_mut()
            .filter(|w| matches!(&w.pending, Some(Pending::Finish(pending)) if pending == fence))
            .ok_or_else(stale)?;
        let decision = WorkerRequest::TargetDecision {
            fence: fence.clone(),
            attempt,
            allowed: allowed
                && active.params.verify_target
                && !active.meeting_pending
                && !active.events.is_closed()
                && Instant::now() < worker.deadline,
        };
        active.target_check = None;
        worker.write(&decision).map_err(|_| stale())
    }

    fn finish_capture(&self, check_speech: bool) -> bool {
        let mut state = lock(&self.state);
        let enabled = check_speech
            && state
                .config
                .as_ref()
                .is_some_and(|c| c.visual_context.dictation);
        if let Some(active) = state.active.as_mut()
            && active.recording
            && !active.meeting_pending
        {
            if enabled
                && !active.temporary
                && active.params.verify_target
                && matches!(
                    active.params.mode,
                    DictationMode::Toggle | DictationMode::Ai
                )
            {
                active.speech_check = SpeechCheck::Requested;
            }
            active.recording = false;
            let muted = std::mem::take(&mut active.muted);
            let audio = active.audio.clone();
            let (id, events) = (active.id.clone(), active.events.clone());
            drop(state);
            let capture = lock(&self.capture).take();
            let error = if self.stop_capture(capture, muted) {
                Some("dictation_microphone")
            } else {
                lock(&audio).capture_error()
            };
            if let Some(code) = error {
                self.end(End::Failed(code));
                return false;
            }
            let _ = events.try_send(DictationEvent::Processing { dictation_id: id });
            return true;
        }
        state
            .active
            .as_ref()
            .is_some_and(|active| !active.meeting_pending)
    }

    /// Retargets translation until the final audio goes to the worker.
    pub(crate) fn set_translate(
        &self,
        owner: ConnectionId,
        id: &DictationId,
        translate_to: Option<String>,
    ) -> Result<(), IpcError> {
        let translate_to = translate_to
            .as_deref()
            .map(translation_target)
            .transpose()?;
        let mut state = lock(&self.state);
        state.check_owner(owner, id)?;
        let active = state.active.as_mut().expect("owned dictation is active");
        // A meeting taking the microphone ends the dictation as written so far.
        if active.final_sent || active.meeting_pending {
            return Err(IpcError::new(
                "dictation_processing",
                "The dictation is already being written.",
            ));
        }
        if active.params.mode == DictationMode::Literal && translate_to.is_some() {
            return Err(IpcError::new(
                IpcError::INVALID_REQUEST,
                "Literal dictation cannot be translated.",
            ));
        }
        active.params.translate_to = translate_to;
        Ok(())
    }

    pub(crate) fn cancel(&self, owner: ConnectionId, id: &DictationId) -> Result<(), IpcError> {
        let _operation = lock(&self.operation);
        lock(&self.state).check_owner(owner, id)?;
        self.end(End::Cancel);
        Ok(())
    }

    pub(crate) fn mark_disconnected(&self, owner: ConnectionId) -> bool {
        let mut state = lock(&self.state);
        if let Some(active) = state.active.as_mut().filter(|active| active.owner == owner) {
            active.disconnected = true;
            return true;
        }
        if let Some(start) = state
            .starting
            .as_mut()
            .filter(|start| start.owner == Some(owner))
        {
            start.cancelled = true;
            return true;
        }
        false
    }

    pub(crate) fn disconnect(&self, owner: ConnectionId) {
        if self.mark_disconnected(owner) {
            let _operation = lock(&self.operation);
            if self.has_dictation_for(owner) {
                self.end(End::Cancel);
            }
        }
    }

    pub(crate) fn unload(&self) {
        let guard = self.begin_unload();
        self.finish_unload(guard);
    }

    /// An explicit unload or a settings change can wait for the current dictation.
    pub(crate) fn invalidate(&self) -> DictationStatus {
        let _operation = lock(&self.operation);
        self.invalidate_worker();
        self.status()
    }

    // The caller owns the operation lock.
    fn invalidate_worker(&self) {
        let mut state = lock(&self.state);
        if state.active.is_some() {
            state.pending_unload = true;
        } else {
            let worker = state.worker.take();
            drop(state);
            drop(worker);
        }
    }

    pub(crate) fn preempt(&self) {
        self.reserve_meeting();
        let _operation = lock(&self.operation);
        self.end(End::Meeting);
    }

    pub(crate) fn warmup(&self, id: DictationId) -> Result<DictationStatus, IpcError> {
        self.with_reservation(&id, || {
            self.refresh()?;
            self.check_start(&id)?;
            if lock(&self.state).active.is_some() {
                return Ok(self.status());
            }
            self.ensure_worker()?;
            if let Err(error) = self.check_start(&id) {
                self.end(End::Cancel);
                return Err(error);
            }
            self.wake.notify_one();
            Ok(self.status())
        })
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
            let charged = size + usize::from(!page.is_empty()); // Comma between entries.
            if bytes + charged > broscribe_ipc::MAX_LINE_BYTES - 1024 {
                next_before = page.last().map(|entry: &DictationEntry| entry.id.clone());
                break;
            }
            bytes += charged;
            page.push(entry);
        }
        Ok(DictationRecentsPage {
            entries: page,
            next_before,
        })
    }

    fn issue(&self, issue: String) {
        lock(&self.state).last_issue = Some(issue);
    }

    fn ensure_worker(&self) -> Result<(), IpcError> {
        if lock(&self.state).worker.is_none() {
            let worker = Worker::spawn(&self.worker_command, &self.library, Arc::clone(&self.wake))
                .map_err(|error| {
                    self.issue(error.to_string());
                    IpcError::new("dictation_worker", "Could not start the dictation worker.")
                })?;
            lock(&self.state).worker = Some(worker);
        }
        Ok(())
    }

    fn read_verified_bytes(&self, asr: &str) -> Option<Option<Vec<u8>>> {
        if validate_model_id(asr).is_ok() {
            Config::read_optional_bytes(&self.data_dir.join("models").join(asr).join(".verified"))
                .ok()
        } else {
            Some(None)
        }
    }

    fn refresh(&self) -> Result<Arc<Config>, IpcError> {
        let now = Instant::now();
        let (config, models_snapshot) = self
            .config_cache
            .load_effective_snapshot(&self.data_dir)
            .inspect_err(|error| {
            lock(&self.state).checked_config = Some(now);
            self.invalidate_worker();
            self.issue(format!(
                "Dictation settings could not be read ({})",
                error.code()
            ));
        })?;
        let asr = config
            .dictation
            .asr_model
            .as_deref()
            .unwrap_or(&config.profile.asr);
        let verified_bytes = self.read_verified_bytes(asr);
        let mut state = lock(&self.state);
        state.checked_config = Some(now);
        // `load_effective_snapshot` returns the exact `models.toml` snapshot
        // parsed alongside `config`, so `Arc::ptr_eq` plus matching snapshots
        // guarantees neither config nor registry nor `.verified` changed.
        if state
            .config
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &config))
            && state.models_snapshot.as_ref() == Some(&models_snapshot)
            && state.verified_bytes.is_some()
            && state.verified_bytes == verified_bytes
        {
            return Ok(config);
        }
        let invalidated = state.config.as_ref().is_some_and(|old| {
            old.dictation
                .asr_model
                .as_deref()
                .unwrap_or(&old.profile.asr)
                != asr
                || old.dictation.language != config.dictation.language
                || old.dictation.remove_hesitations != config.dictation.remove_hesitations
                || old.dictation.ai_prompt != config.dictation.ai_prompt
                || old.dictation.mic != config.dictation.mic
                || old.profile.llm != config.profile.llm
        }) || state.config.is_some()
            && (state.models_snapshot.as_ref() != Some(&models_snapshot)
                || state.verified_bytes != verified_bytes
                || verified_bytes.is_none());
        state.config = Some(Arc::clone(&config));
        state.models_snapshot = Some(models_snapshot);
        state.verified_bytes = verified_bytes;
        drop(state);
        if invalidated {
            self.invalidate_worker();
        }
        Ok(config)
    }

    fn stop_capture(&self, capture: Option<Box<dyn CaptureSession>>, muted: bool) -> bool {
        let failed = capture
            .as_ref()
            .is_some_and(|capture| capture.failure().is_some());
        let stopped = capture.and_then(|capture| capture.stop().err());
        let restored = if muted {
            self.retry_mute_recovery(Instant::now())
        } else {
            true
        };
        if restored && let Some(error) = stopped.as_ref() {
            self.issue(error.to_string());
        }
        failed || stopped.is_some()
    }

    fn end(&self, end: End<'_>) {
        let (end, mut active, mut worker) = {
            let mut state = lock(&self.state);
            let active = state.active.take();
            let end = if active
                .as_ref()
                .is_some_and(|a| a.meeting_pending && !(a.temporary && matches!(end, End::Cancel)))
            {
                End::Meeting
            } else {
                end
            };
            state.stopping_capture = active.as_ref().is_some_and(|active| active.recording);
            match end {
                End::Cancel if active.is_some() => state.metrics.cancelled += 1,
                End::Meeting if active.is_some() => state.metrics.preempted += 1,
                End::Failed(code) => {
                    state.metrics.failed += 1;
                    // Worker codes arrive as strings. Only fixed messages
                    // belong in shared diagnostics for temporary sessions.
                    state.last_issue = Some(if active.as_ref().is_some_and(|a| a.temporary) {
                        failure_message(code).to_owned()
                    } else {
                        format!("{} ({code})", failure_message(code))
                    });
                }
                _ => {}
            }
            // An empty input does not invalidate a warm model or a warmup.
            // Never orphan a request whose reply needs this session's fence.
            let worker = if matches!(
                end,
                End::Failed("dictation_no_input" | "dictation_zero_input")
            ) && matches!(
                state.worker.as_ref().and_then(|w| w.pending.as_ref()),
                None | Some(Pending::Warmup)
            ) {
                state.take_invalidated_worker()
            } else {
                state.pending_unload = false;
                state.worker.take()
            };
            (end, active, worker)
        };
        let mut finished = None;
        if matches!(end, End::Meeting | End::Failed(_))
            && let (Some(worker), Some(active)) = (worker.as_mut(), active.as_mut())
        {
            // Keep replies already queued before the worker stops or reaps.
            for _ in 0..REPLY_QUEUE_SIZE {
                let Ok(reply) = worker.replies.try_recv() else {
                    break;
                };
                if !worker.accepts(&reply, Some(active)) {
                    continue;
                }
                match reply {
                    WorkerReply::Partial { text, .. } => active.add_partial(&text),
                    reply @ (WorkerReply::Recognized { .. }
                    | WorkerReply::TransformInput { .. }) => active.note_progress(reply),
                    reply @ (WorkerReply::Finished { .. } | WorkerReply::ReviewRewrite { .. }) => {
                        finished = active.final_text(reply);
                        break;
                    }
                    _ => {}
                }
            }
        }
        if let Some(worker) = worker.as_mut() {
            worker.request_stop();
        }
        if let Some(active) = active.as_ref() {
            let capture = lock(&self.capture).take();
            let _ = self.stop_capture(capture, active.muted);
            lock(&self.state).stopping_capture = false;
            self.wake.notify_one();
        }
        // Reap before a meeting, update or another dictation can open resources.
        drop(worker);
        let Some(mut active) = active else { return };
        match end {
            End::Cancel => active.send(DictationEvent::Cancelled {
                dictation_id: active.id.clone(),
            }),
            End::Meeting => {
                let reason = "A meeting recording started.";
                match self.recover(&mut active, finished, reason) {
                    Some(event @ DictationEvent::TemporaryResult { .. }) => active.send(event),
                    _ => active.send(DictationEvent::Preempted {
                        dictation_id: active.id.clone(),
                        reason: reason.into(),
                    }),
                }
            }
            End::Failed(code) => {
                let message = failure_message(code);
                let reason = if code == DICTATION_TARGET_BLOCKED {
                    code
                } else {
                    message
                };
                if let Some(event) = self.recover(&mut active, finished, reason) {
                    active.send(event);
                } else {
                    active.send(DictationEvent::Failed {
                        dictation_id: active.id.clone(),
                        code: code.into(),
                        message: message.into(),
                    });
                }
            }
        }
    }

    fn recover(
        &self,
        active: &mut Active,
        finished: Option<DictationText>,
        reason: &str,
    ) -> Option<DictationEvent> {
        // A replay has no live capture to rescue. Even a queued final
        // reply loses to a meeting, cancellation or worker failure.
        if active.replay.is_some() {
            return None;
        }
        let finished =
            finished.filter(|r| r.text.len() <= MAX_TEXT_BYTES && !r.text.trim().is_empty());
        let (result, stage) = if let Some(result) = finished {
            (result, Some(DictationStage::Finished))
        } else if let Some(input) = active.recognized.take().filter(|(result, _)| {
            validate_dictation_text(&result.text, result.original_text.as_deref()).is_ok()
        }) {
            input
        } else {
            (
                DictationText {
                    asr_model: None,
                    text: std::mem::take(&mut active.partial),
                    source_language: None,
                    original_text: None,
                    target_language: None,
                    ai_rewritten: false,
                },
                Some(DictationStage::Preview),
            )
        };
        if result.text.trim().is_empty() {
            return None;
        }
        // Temporary results do not carry the stage. A preview must never
        // look like complete local recognition with a skipped transform.
        let reason = if stage == Some(DictationStage::Preview) && reason == DICTATION_TARGET_BLOCKED
        {
            "Only a partial dictation preview was recovered."
        } else {
            reason
        };
        match self.result_event(active, result, stage, Some(reason), None) {
            Ok(event) => Some(event),
            Err(error) => {
                self.issue(format!(
                    "Could not recover dictation for copying ({})",
                    error.code()
                ));
                None
            }
        }
    }

    fn result_event(
        &self,
        active: &Active,
        mut result: DictationText,
        stage: Option<DictationStage>,
        reason: Option<&str>,
        wav: Option<&Path>,
    ) -> broscribe_core::Result<DictationEvent> {
        // Older workers can attach an oversized original to a usable result.
        result.original_text = result
            .original_text
            .filter(|text| text.len() <= MAX_TEXT_BYTES);
        let review = active.rewrite_review.clone();
        // Decide before reading retention settings, copying audio or touching
        // Recents. This covers recovery as well as successful recognition.
        if active.temporary {
            validate_dictation_text(&result.text, result.original_text.as_deref())?;
            return Ok(DictationEvent::TemporaryResult {
                dictation_id: active.id.clone(),
                result: Box::new(result),
                rewrite_review: review,
                incomplete_reason: reason.map(str::to_owned),
            });
        }
        let (stage, reason) = if review.is_some() {
            (
                Some(DictationStage::AwaitingRewrite),
                reason.or(Some("review_rewrite")),
            )
        } else {
            (stage, reason)
        };
        let entry = DictationEntry {
            schema_version: DictationEntry::SCHEMA_VERSION,
            id: active.id.clone(),
            created_at: active.created_at,
            target_app: active.params.target_app.clone(),
            text: result.text,
            original_text: result.original_text,
            source_language: result.source_language,
            target_language: result.target_language,
            ai_rewritten: result.ai_rewritten,
            stage,
            audio_file: None,
            audio_expires_at: None,
            rewrite_review: review,
            audio_sha256: None,
            outcome: DictationDeliveryRecord::SavedOnly {
                reason: reason.map(str::to_owned),
            },
        };
        // Only whether to read the clip: the store applies the policy itself.
        let keep_audio = match self.history_config_cache.load(&self.data_dir) {
            Ok(config) => config.dictation.keep_audio,
            Err(error) => {
                self.invalidate_worker();
                self.issue(format!(
                    "Dictation settings could not be read ({})",
                    error.code()
                ));
                DictationAudioRetention::Never
            }
        };
        let bytes = match (keep_audio, wav) {
            (DictationAudioRetention::Never, _) | (_, None) => None,
            (_, Some(path)) => match std::fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    self.issue(format!("Could not keep dictation audio ({})", error.kind()));
                    None
                }
            },
        };
        let entry = self.store.append(entry, bytes.as_deref(), now())?;
        Ok(DictationEvent::Completed {
            dictation_id: active.id.clone(),
            speech_detected: reason.is_none()
                && matches!(active.speech_check, SpeechCheck::Detected),
            entry: Box::new(entry),
        })
    }

    fn tick(&self) -> Duration {
        let _operation = lock(&self.operation);
        let time = Instant::now();
        let (refresh, sweep) = {
            let state = lock(&self.state);
            if state
                .active
                .as_ref()
                .is_some_and(|active| active.meeting_pending)
            {
                return Duration::from_millis(50);
            }
            let can_check_config = state
                .checked_config
                .is_none_or(|last| time.saturating_duration_since(last) >= Duration::from_secs(1));
            let sweep_due = state
                .last_sweep
                .is_none_or(|last| time.saturating_duration_since(last) >= Duration::from_secs(60));
            let error_backoff = state.checked_config.is_some()
                && state.last_sweep_error.is_some_and(|last| {
                    time.saturating_duration_since(last) < Duration::from_secs(60)
                });
            let sweep = state.active.is_none()
                && can_check_config
                && sweep_due
                && !error_backoff
                && state
                    .worker
                    .as_ref()
                    .is_none_or(|worker| worker.wav.is_none());
            let refresh = !sweep && state.worker.is_some() && can_check_config;
            (refresh, sweep)
        };
        if sweep {
            match self.refresh() {
                Ok(_) => {
                    let mut state = lock(&self.state);
                    state.last_sweep = Some(time);
                    state.last_sweep_error = None;
                    drop(state);
                    if let Err(error) = self.store.sweep(now()) {
                        self.issue(format!(
                            "Could not apply dictation retention ({})",
                            error.code()
                        ));
                    }
                }
                Err(_) => {
                    let mut state = lock(&self.state);
                    state.last_sweep_error = Some(time);
                    state.checked_config = Some(time);
                }
            }
        } else if refresh {
            let _ = self.refresh();
        }
        self.recover_pending_mute(time);

        let (disconnected, audio, capture_expired) = {
            let state = lock(&self.state);
            state
                .active
                .as_ref()
                .map_or((false, None, false), |active| {
                    (
                        active.disconnected || active.events.is_closed(),
                        Some(active.audio.clone()),
                        active.recording && time >= active.deadline,
                    )
                })
        };
        let capture_failed = audio.is_some_and(|audio| {
            let changed = lock(&audio).invalid_input;
            changed
                || lock(&self.capture)
                    .as_ref()
                    .is_some_and(|capture| capture.failure().is_some())
        });
        if disconnected {
            self.end(End::Cancel);
        } else if capture_failed {
            self.end(End::Failed("dictation_microphone"));
        } else if capture_expired {
            self.finish_capture(false);
        }
        let time = Instant::now();
        self.poll_worker(time);
        if let Err(error) = self.send_audio(time) {
            self.end(End::Failed(error.code()));
        }
        let state = lock(&self.state);
        let sweep_wait = || {
            state
                .last_sweep
                .max(state.last_sweep_error)
                .map_or(Duration::from_secs(1), |last| {
                    Duration::from_secs(60)
                        .saturating_sub(last.elapsed())
                        .max(Duration::from_secs(1))
                })
        };
        if state.active.is_some()
            || state
                .worker
                .as_ref()
                .is_some_and(|worker| worker.pending.is_some())
        {
            Duration::from_millis(50)
        } else if let Some(worker) = state.worker.as_ref() {
            // Worker replies and unexpected exits wake the runner via `self.wake`.
            // Sleep until the earliest of idle unload, retention sweep, mute recovery,
            // or a low-frequency config check instead of waking at 1 Hz.
            const IDLE_CONFIG_CHECK: Duration = Duration::from_secs(15);
            let unload_wait = state
                .config
                .as_ref()
                .and_then(|config| match config.dictation.unload_after {
                    DictationUnloadPolicy::Immediate => Some(Duration::ZERO),
                    DictationUnloadPolicy::Minutes(n) => Some(
                        Duration::from_secs(u64::from(n) * 60)
                            .saturating_sub(time.saturating_duration_since(worker.last_used)),
                    ),
                    DictationUnloadPolicy::Never => None,
                })
                .unwrap_or(IDLE_CONFIG_CHECK);
            let mut wait = unload_wait.min(sweep_wait()).min(IDLE_CONFIG_CHECK);
            if state.mute_recovery_pending {
                wait = wait.min(MUTE_RECOVERY_INTERVAL);
            }
            wait.max(Duration::from_millis(50))
        } else if state.mute_recovery_pending {
            MUTE_RECOVERY_INTERVAL
        } else {
            // Start and warmup wake us immediately. Only retention needs a timer.
            sweep_wait()
        }
    }

    fn poll_worker(&self, time: Instant) {
        let mut state = lock(&self.state);
        let State { worker, active, .. } = &mut *state;
        if active.as_ref().is_some_and(|active| active.meeting_pending) {
            return;
        }
        if active.as_ref().is_some_and(|active| active.disconnected) {
            drop(state);
            self.end(End::Cancel);
            return;
        }
        let Some(worker) = worker.as_mut() else {
            return;
        };
        let reply = match worker.next_reply(active.as_ref()) {
            Ok(reply) => Some(reply),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                drop(state);
                self.end(End::Failed("dictation_worker_exited"));
                return;
            }
        };
        // Only a fenced terminal reply can complete an unpinned
        // capture. No target challenge was sent, so a late decision cannot
        // leak into the next request on this worker.
        let local_only = matches!(&reply, Some(WorkerReply::Failed { code, .. }) if code == DICTATION_TARGET_BLOCKED)
            && matches!(worker.pending, Some(Pending::Finish(_)))
            && time < worker.deadline
            && active.as_ref().is_some_and(Active::can_finish_locally);
        match reply {
            Some(reply @ (WorkerReply::Recognized { .. } | WorkerReply::TransformInput { .. })) => {
                let active = active.as_mut().expect("fenced dictation");
                let first = active.recognized.is_none();
                active.note_progress(reply);
                if first && active.recognized.is_some() {
                    worker.deadline = time + TRANSFORMS_TIMEOUT;
                }
            }
            Some(WorkerReply::CheckTarget { fence, attempt }) => {
                let active = active.as_mut().expect("fenced dictation");
                if !active.params.verify_target
                    || active.target_check.is_some()
                    || active.recognized.is_none()
                    || time >= worker.deadline
                    || active.events.capacity() <= 1
                    || active
                        .events
                        .try_send(DictationEvent::CheckTarget {
                            dictation_id: active.id.clone(),
                            attempt,
                        })
                        .is_err()
                {
                    drop(state);
                    self.end(End::Failed(DICTATION_TARGET_BLOCKED));
                } else {
                    active.target_check = Some((fence, attempt));
                }
            }
            Some(WorkerReply::Failed { code, .. } | WorkerReply::WarmupFailed { code })
                if !local_only =>
            {
                drop(state);
                self.end(End::Failed(&code));
            }
            Some(reply) => {
                worker.pending = None;
                worker.last_used = time;
                let wav = worker.wav.take();
                match reply {
                    WorkerReply::Ready => worker.ready = true,
                    WorkerReply::Partial { text, .. } => {
                        let active = active.as_mut().expect("fenced dictation");
                        active.add_partial(&text);
                        if !text.trim().is_empty() && active.recording {
                            active.send(DictationEvent::Partial {
                                dictation_id: active.id.clone(),
                                text: active.partial.clone(),
                            });
                        }
                    }
                    reply @ (WorkerReply::Finished { .. }
                    | WorkerReply::ReviewRewrite { .. }
                    | WorkerReply::Failed { .. }) => {
                        let session = active.as_mut().expect("fenced dictation");
                        let (result, stage, reason) = if local_only {
                            let (result, stage) =
                                session.recognized.take().expect("checked local input");
                            (result, stage, Some(DICTATION_TARGET_BLOCKED))
                        } else if let Some(result) = session.final_text(reply) {
                            (result, Some(DictationStage::Finished), None)
                        } else {
                            drop(state);
                            self.end(End::Failed("invalid_input"));
                            return;
                        };
                        if let Some(replay) = active.as_ref().and_then(|a| a.replay.clone()) {
                            // Keep the session visible to reserve_meeting and
                            // disconnect while the history lock may block.
                            drop(state);
                            let checked = replay.wav(&self.store).map(drop);
                            state = lock(&self.state);
                            if state.active.as_ref().is_none_or(Active::interrupted) {
                                return;
                            }
                            if let Err(error) = checked {
                                drop(state);
                                drop(wav);
                                self.end(End::Failed(error.code()));
                                return;
                            }
                        }
                        let active = state.active.take().expect("fenced dictation");
                        let worker = state.take_invalidated_worker();
                        drop(state);
                        // Drop temporary audio before publishing the result,
                        // even when an invalidated worker still needs reaping.
                        let wav = wav.filter(|_| !active.temporary);
                        self.complete(
                            active,
                            result,
                            stage,
                            reason,
                            wav.as_ref().map(tempfile::NamedTempFile::path),
                        );
                        drop(worker);
                        return;
                    }
                    _ => unreachable!("progress and errors handled above"),
                }
                drop(state);
                drop(wav);
            }
            None if worker.pending.is_some() && time >= worker.deadline => {
                drop(state);
                self.end(End::Failed("dictation_worker_timeout"));
            }
            None if worker.pending.is_none() && active.is_none() => {
                let last_used = worker.last_used;
                let expired = state.config.as_ref().is_some_and(|config| {
                    match config.dictation.unload_after {
                        DictationUnloadPolicy::Immediate => true,
                        DictationUnloadPolicy::Minutes(n) => {
                            time.duration_since(last_used) >= Duration::from_secs(u64::from(n) * 60)
                        }
                        DictationUnloadPolicy::Never => false,
                    }
                });
                if expired {
                    let worker = state.worker.take();
                    drop(state);
                    drop(worker);
                }
            }
            None => {}
        }
    }

    fn complete(
        &self,
        active: Active,
        result: DictationText,
        stage: Option<DictationStage>,
        reason: Option<&str>,
        wav: Option<&Path>,
    ) {
        if result.text.trim().is_empty() {
            self.report_failure(&active, "dictation_no_speech");
            return;
        }
        match self.result_event(&active, result, stage, reason, wav) {
            Ok(event) => {
                lock(&self.state).metrics.completed += 1;
                active.send(event);
            }
            Err(error) => {
                // A failed Recents write may already have committed. Never
                // append the same dictation again with a different result.
                self.report_failure(&active, error.code());
            }
        }
    }

    fn report_failure(&self, active: &Active, code: &'static str) {
        let message = failure_message(code);
        let mut state = lock(&self.state);
        state.metrics.failed += 1;
        state.last_issue = Some(format!("{message} ({code})"));
        drop(state);
        active.send(DictationEvent::Failed {
            dictation_id: active.id.clone(),
            code: code.into(),
            message: message.into(),
        });
    }

    fn send_audio(&self, time: Instant) -> broscribe_core::Result<()> {
        let (audio, recording, meter_due, mic_fallback, partial_start, send) = {
            let state = lock(&self.state);
            let Some(active) = state.active.as_ref() else {
                return Ok(());
            };
            (
                active.audio.clone(),
                active.recording,
                active.recording && time.duration_since(active.last_level) >= LEVEL_INTERVAL,
                active.mic_fallback,
                active.params.emit_partials.then_some(active.partial_end),
                !active.final_sent
                    && !active.disconnected
                    && !active.meeting_pending
                    && state
                        .worker
                        .as_ref()
                        .is_some_and(|worker| worker.pending.is_none()),
            )
        };
        let (rate, level, samples) = {
            let mut audio = lock(&audio);
            let rate = audio
                .source_rate
                .map_or(0, |_| broscribe_capture::resample::TARGET_RATE);
            let level = meter_due.then(|| {
                let count = (u64::from(rate) * LEVEL_INTERVAL.as_millis() as u64 / 1000) as usize;
                let buf = audio.resampler.output();
                let level =
                    broscribe_platform::capture::levels(&buf[buf.len().saturating_sub(count)..]).1;
                (level, audio.input(time, mic_fallback))
            });
            let samples = if !send {
                None
            } else if !recording {
                // Capture has already stopped (`finish_capture`); flush the
                // resampler tail and move the completed 16 kHz PCM buffer out
                // without cloning.
                audio.resampler.flush();
                Some(audio.resampler.take_samples())
            } else {
                let window = rate as usize * PARTIAL_WINDOW.as_secs() as usize;
                partial_start
                    .filter(|_| window > 0)
                    .and_then(|start| audio.resampler.output().get(start..start + window))
                    .map(<[f32]>::to_vec)
            };
            (rate, level, samples)
        };

        let mut state = lock(&self.state);
        let State { active, worker, .. } = &mut *state;
        let active = active.as_mut().expect("operation owns capture");
        if active.disconnected || active.meeting_pending {
            return Ok(());
        }
        if let Some((level, input)) = level {
            active.last_level = time;
            if level.is_finite() {
                active.send(DictationEvent::Level {
                    dictation_id: active.id.clone(),
                    level: level.clamp(0., 1.),
                    input: Some(input),
                });
            }
        }
        let Some(samples) = samples else {
            return Ok(());
        };
        if samples.is_empty() && active.replay.is_none() {
            let active = state.active.take().expect("dictation active");
            let worker = state.take_invalidated_worker();
            drop(state);
            self.report_failure(&active, "dictation_no_input");
            drop(worker);
            return Ok(());
        }
        if recording {
            active.partial_end += samples.len();
            // Advance over silent windows without writing a scratch WAV.
            if samples.iter().all(|&sample| sample == 0.) {
                return Ok(());
            }
        }
        let mut worker = worker.take().expect("worker ready");
        let fence = WorkerFence {
            dictation_id: active.id.clone(),
            seq: worker.next_seq,
        };
        let replay = active.replay.clone();
        let literal = active.params.mode == DictationMode::Literal;
        let verify_target = active.params.verify_target;
        let check_speech = matches!(active.speech_check, SpeechCheck::Requested);
        let (ai_rewrite, translate_to) =
            (active.params.ai_rewrite, active.params.translate_to.clone());
        active.final_sent = !recording;
        state.sending_worker = Some(worker.status());
        drop(state);

        let sent = (|| {
            let dir = self.marker.parent().expect("dictation directory");
            broscribe_platform_native::ipc::ensure_private_dir(dir)?;
            let id = DictationId::generate();
            let mut wav = tempfile::Builder::new()
                .prefix(&format!(".scratch-{}", &id.as_str()[2..]))
                .suffix(".wav")
                .rand_bytes(0)
                .tempfile_in(dir)?;
            if let Some(replay) = replay {
                let bytes = replay.wav(&self.store)?;
                wav.write_all(&bytes).map_err(|error| {
                    broscribe_core::Error::io("writing dictation preview", error)
                })?;
                if lock(&self.state)
                    .active
                    .as_ref()
                    .is_none_or(Active::interrupted)
                {
                    return Ok(());
                }
            } else {
                crate::audio_check::write_wav(wav.as_file_mut(), &samples, rate)?;
            }
            let request = if recording {
                WorkerRequest::TranscribeChunk {
                    fence,
                    wav: wav.path().into(),
                }
            } else if literal {
                WorkerRequest::FinishLiteral {
                    fence,
                    wav: wav.path().into(),
                }
            } else {
                WorkerRequest::Finish {
                    verify_target,
                    check_speech,
                    fence,
                    wav: wav.path().into(),
                    ai_rewrite,
                    translate_to,
                    report_transform_inputs: true,
                }
            };
            worker.send(&request)?;
            worker.wav = Some(wav);
            Ok(())
        })();
        let mut state = lock(&self.state);
        state.worker = Some(worker);
        state.sending_worker = None;
        sent
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.unload();
    }
}

pub(crate) struct UnloadGuard<'a> {
    manager: &'a Manager,
    finished: bool,
}

impl Drop for UnloadGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            lock(&self.manager.state).unloading -= 1;
        }
    }
}

#[derive(Clone, Copy)]
enum End<'a> {
    Cancel,
    Meeting,
    Failed(&'a str),
}

fn translation_target(tag: &str) -> Result<String, IpcError> {
    let tag = tag.trim();
    if tag.len() > MAX_TEXT_BYTES {
        return Err(IpcError::new(
            IpcError::INVALID_REQUEST,
            "Translation language tag is too long.",
        ));
    }
    normalize_translate_language(tag).ok_or_else(|| {
        IpcError::new(
            IpcError::INVALID_REQUEST,
            "translation needs a BCP 47 language tag",
        )
    })
}

fn failure_message(code: &str) -> &'static str {
    match code {
        "model_missing" => "Install the selected dictation ASR model and try again.",
        "dictation_microphone" => "The dictation microphone stopped unexpectedly.",
        "dictation_no_input" => "The microphone did not send any audio.",
        "dictation_zero_input" => "The microphone sent only silence. Check whether it is muted.",
        "dictation_no_speech" => "Audio was received but dictation produced no text.",
        DICTATION_TARGET_BLOCKED => "BroScribe could not verify the original non-protected field.",
        "consent_required" => "The dictation text provider needs current consent.",
        "dictation_worker_timeout" => "Dictation processing timed out.",
        _ => "Dictation processing failed.",
    }
}

impl Active {
    fn interrupted(&self) -> bool {
        self.meeting_pending || self.disconnected || self.events.is_closed()
    }

    fn can_finish_locally(&self) -> bool {
        !self.params.verify_target
            && self.target_check.is_none()
            && self.replay.is_none()
            && !self.interrupted()
            && self.recognized.as_ref().is_some_and(|(result, stage)| {
                stage.is_some()
                    && validate_dictation_text(&result.text, result.original_text.as_deref())
                        .is_ok()
            })
    }

    fn final_text(&mut self, reply: WorkerReply) -> Option<DictationText> {
        if self.target_check.is_some() {
            return None;
        }
        match reply {
            WorkerReply::Finished {
                result,
                speech_detected,
                ..
            } => {
                if speech_detected && matches!(self.speech_check, SpeechCheck::Requested) {
                    self.speech_check = SpeechCheck::Detected;
                }
                Some(result)
            }
            WorkerReply::ReviewRewrite { review, .. } => {
                // A partial or untranslated input cannot stand in for the
                // fenced input immediately preceding this rewrite.
                let (input, Some(DictationStage::AwaitingRewrite)) = self.recognized.as_ref()?
                else {
                    return None;
                };
                review.validate_for(&input.text).ok()?;
                self.rewrite_review = Some(review);
                Some(self.recognized.take()?.0)
            }
            _ => None,
        }
    }

    // Both live polling and the final drain must advance through the same
    // stages. A duplicate or out-of-order reply cannot undo a translation.
    fn note_progress(&mut self, reply: WorkerReply) {
        let (mut result, stage) = match reply {
            WorkerReply::Recognized {
                text,
                source_language,
                ..
            } if self.recognized.is_none() => (
                DictationText {
                    asr_model: None,
                    text,
                    source_language,
                    original_text: None,
                    target_language: None,
                    ai_rewritten: false,
                },
                None,
            ),
            WorkerReply::TransformInput { result, .. } if !result.ai_rewritten => {
                let target = self.params.translate_to.as_ref();
                let rewrite = self.params.ai_rewrite;
                let stage = match (&self.recognized, &result.target_language, target) {
                    (None, None, Some(tag)) => Some(DictationStage::AwaitingTranslation {
                        target_language: tag.clone(),
                        rewrite_after: rewrite,
                    }),
                    (None, None, None) if rewrite => Some(DictationStage::AwaitingRewrite),
                    (
                        Some((previous, Some(DictationStage::AwaitingTranslation { .. }))),
                        Some(tag),
                        Some(requested),
                    ) if rewrite
                        && tag == requested
                        && previous.source_language == result.source_language =>
                    {
                        Some(DictationStage::AwaitingRewrite)
                    }
                    _ => return,
                };
                (result, stage)
            }
            _ => return,
        };
        // As with final results, an oversized optional original from an
        // older worker must not disqualify a complete pending input.
        result.original_text = result
            .original_text
            .filter(|text| text.len() <= MAX_TEXT_BYTES);
        // Even a recognition too long for Recents starts the transform timer
        // and can produce a short translation. Check its size on recovery.
        // An oversized later reply must never displace a usable input.
        if !result.text.trim().is_empty()
            && (self.recognized.is_none()
                || validate_dictation_text(&result.text, result.original_text.as_deref()).is_ok())
        {
            self.recognized = Some((result, stage));
        }
    }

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
    fn check_start(&self, id: &DictationId) -> Result<(), IpcError> {
        if self
            .starting
            .as_ref()
            .is_some_and(|start| start.id == *id && !start.cancelled)
        {
            Ok(())
        } else {
            Err(IpcError::new(
                IpcError::BUSY,
                "dictation admission ended during startup",
            ))
        }
    }

    fn check_owner(&self, owner: ConnectionId, id: &DictationId) -> Result<(), IpcError> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.owner == owner && active.id == *id && !active.disconnected)
        {
            Ok(())
        } else {
            Err(IpcError::new(
                "dictation_not_owned",
                "No active dictation with that ID on this connection.",
            ))
        }
    }

    fn take_invalidated_worker(&mut self) -> Option<Worker> {
        if std::mem::take(&mut self.pending_unload) {
            self.worker.take()
        } else {
            None
        }
    }

    fn status(&self) -> DictationStatus {
        DictationStatus {
            state: match &self.active {
                Some(active) if active.recording => DictationState::Recording,
                Some(_) => DictationState::Processing,
                None => DictationState::Idle,
            },
            dictation_id: self.active.as_ref().map(|active| active.id.clone()),
            worker: self
                .worker
                .as_ref()
                .map(Worker::status)
                .or(self.sending_worker)
                .unwrap_or(DictationWorkerState::Unloaded),
            last_issue: self.last_issue.clone().or_else(|| self.mute_issue.clone()),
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
    pending: Option<Pending>,
    next_seq: u64,
    deadline: Instant,
    last_used: Instant,
}

enum Pending {
    Warmup,
    Chunk(WorkerFence),
    Finish(WorkerFence),
}

struct WorkerProcess {
    child: Child,
    tree: Box<dyn ProcessTreeHandle>,
    reader: std::thread::JoinHandle<()>,
}

impl Worker {
    fn spawn(
        command: &WorkerCommand,
        library: &Path,
        wake: Arc<Notify>,
    ) -> broscribe_core::Result<Self> {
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
        let (sender, replies) = mpsc::sync_channel(REPLY_QUEUE_SIZE);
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
                wake.notify_one();
            }
            drop(sender);
            wake.notify_one();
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
            pending: None,
            next_seq: 1,
            deadline: start,
            last_used: start,
        };
        worker.send(&WorkerRequest::Warmup)?;
        Ok(worker)
    }

    fn status(&self) -> DictationWorkerState {
        if self.ready {
            DictationWorkerState::Ready
        } else {
            DictationWorkerState::Loading
        }
    }

    fn send(&mut self, request: &WorkerRequest) -> broscribe_core::Result<()> {
        self.write(request)?;
        self.pending = Some(match request {
            WorkerRequest::Warmup => Pending::Warmup,
            WorkerRequest::TranscribeChunk { fence, .. } => Pending::Chunk(fence.clone()),
            WorkerRequest::Finish { fence, .. } | WorkerRequest::FinishLiteral { fence, .. } => {
                Pending::Finish(fence.clone())
            }
            _ => unreachable!("control requests do not wait for replies"),
        });
        self.next_seq += u64::from(request.fence().is_some());
        let timeout = if matches!(self.pending, Some(Pending::Finish(_))) {
            RECOGNITION_TIMEOUT
        } else {
            WORKER_TIMEOUT
        };
        self.deadline = Instant::now() + timeout;
        Ok(())
    }

    fn next_reply(&self, active: Option<&Active>) -> Result<WorkerReply, mpsc::TryRecvError> {
        for _ in 0..REPLY_QUEUE_SIZE {
            let reply = self.replies.try_recv()?;
            if self.accepts(&reply, active) {
                return Ok(reply);
            }
        }
        Err(mpsc::TryRecvError::Empty)
    }

    fn accepts(&self, reply: &WorkerReply, active: Option<&Active>) -> bool {
        let fence = match (&self.pending, reply) {
            (Some(Pending::Warmup), WorkerReply::Ready | WorkerReply::WarmupFailed { .. }) => {
                return true;
            }
            (
                Some(Pending::Chunk(fence)),
                WorkerReply::Partial { .. } | WorkerReply::Failed { .. },
            )
            | (
                Some(Pending::Finish(fence)),
                WorkerReply::Recognized { .. }
                | WorkerReply::TransformInput { .. }
                | WorkerReply::CheckTarget { .. }
                | WorkerReply::ReviewRewrite { .. }
                | WorkerReply::Finished { .. }
                | WorkerReply::Failed { .. },
            ) => fence,
            _ => return false,
        };
        reply.fence() == Some(fence) && active.is_some_and(|a| a.id == fence.dictation_id)
    }

    fn request_stop(&mut self) {
        if self.input.is_some() {
            let _ = self.write(&WorkerRequest::Cancel);
            let _ = self.write(&WorkerRequest::Shutdown);
            drop(self.input.take());
        }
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
        self.request_stop();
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
        data: tempfile::TempDir,
    }

    impl Fixture {
        fn install_worker(
            manager: &Manager,
            requests: &Arc<Mutex<Vec<WorkerRequest>>>,
        ) -> mpsc::Sender<WorkerReply> {
            let (replies, received) = mpsc::channel();
            let start = Instant::now();
            lock(&manager.state).worker = Some(Worker {
                input: Some(Box::new(WorkerInput(requests.clone()))),
                process: None,
                replies: received,
                wav: None,
                ready: true,
                pending: None,
                next_seq: 1,
                deadline: start,
                last_used: start,
            });
            replies
        }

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
            let replies = Self::install_worker(&manager, &requests);
            Self {
                manager,
                mic,
                muter,
                requests,
                replies,
                data,
            }
        }

        fn start(&self) -> (DictationId, async_mpsc::Receiver<DictationEvent>) {
            let (send, receive) = async_mpsc::channel(32);
            let started = self
                .manager
                .start(
                    self.manager.reserve(Some(OWNER)).unwrap(),
                    OWNER,
                    send,
                    DictationStart::default(),
                    false,
                    || false,
                )
                .unwrap();
            (started.dictation_id, receive)
        }

        fn finish(&self, id: &DictationId) -> WorkerFence {
            self.manager.finish(OWNER, id, false).unwrap();
            self.manager.tick();
            self.fence()
        }

        fn fence(&self) -> WorkerFence {
            lock(&self.requests)
                .last()
                .unwrap()
                .fence()
                .unwrap()
                .clone()
        }

        fn attach_worker(&self) -> mpsc::Sender<WorkerReply> {
            Self::install_worker(&self.manager, &self.requests)
        }

        fn seed_history(&self, prefix: &str, count: usize) {
            let now_ts = now();
            for n in 0..count {
                let entry = DictationEntry {
                    created_at: now_ts,
                    text: format!("{prefix} {n}"),
                    ..recent_entry()
                };
                self.manager.store.append(entry, None, now_ts).unwrap();
            }
        }
    }

    #[test]
    fn disconnected_pin_falls_back_and_idle_dictation_waits_for_retention() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        Config::update(fixture.data.path(), |config| {
            config.dictation.mic = Some("synthetic-unplugged".into());
            Ok(())
        })
        .unwrap();
        let (id, mut events) = fixture.start();
        assert_eq!(*lock(&fixture.mic.started), [None]);
        fixture
            .manager
            .send_audio(Instant::now() + LEVEL_INTERVAL)
            .unwrap();
        assert!(matches!(events.try_recv().unwrap(), DictationEvent::Level {
            dictation_id, input: Some(input), ..
        } if dictation_id == id && input.mic_fallback));
        assert_eq!(fixture.manager.tick(), Duration::from_millis(50));
        fixture.manager.disconnect(OWNER);
        lock(&fixture.manager.state).checked_config = None;
        assert!(fixture.manager.tick() > Duration::from_secs(30));
    }

    #[test]
    fn dictation_uses_the_opened_channel_and_reports_an_unavailable_one() {
        for (requested, fallback) in [(2u16, false), (3, true)] {
            let mut fixture = Fixture::new(false, CAPTURE_LIMIT);
            let mut mic = FakeMicCapture::new(16_000);
            mic.channel_gains = vec![1., -1.];
            fixture.manager.mic = Arc::new(mic);
            Config::update(fixture.data.path(), |config| {
                config
                    .audio
                    .mic_channels
                    .insert("fake-mic".into(), requested.try_into().unwrap());
                Ok(())
            })
            .unwrap();
            let (_, mut events) = fixture.start();
            fixture
                .manager
                .send_audio(Instant::now() + LEVEL_INTERVAL)
                .unwrap();
            let DictationEvent::Level {
                input: Some(input), ..
            } = events.try_recv().unwrap()
            else {
                panic!("expected microphone evidence");
            };
            // Only the average of these two channels is silent.
            assert_eq!(input.first_signal_age_ms.is_none(), fallback);
            assert_eq!(input.channel_fallback, fallback);
            assert!(!input.mic_fallback);
            fixture.manager.disconnect(OWNER);
        }
    }

    #[test]
    fn delayed_signal_keeps_the_first_samples_even_if_the_meter_is_quiet_again() {
        use broscribe_platform::MicChunk;
        let mut fixture = Fixture::new(false, CAPTURE_LIMIT);
        let mut mic = FakeMicCapture::new(16_000);
        mic.chunks = 0;
        fixture.manager.mic = Arc::new(mic);
        let (id, mut events) = fixture.start();
        let audio = lock(&fixture.manager.state)
            .active
            .as_ref()
            .unwrap()
            .audio
            .clone();
        let trigger = Instant::now();
        let mut meter = |millis| {
            let elapsed = Duration::from_millis(millis);
            fixture.manager.send_audio(trigger + elapsed).unwrap();
            let DictationEvent::Level {
                level,
                input: Some(input),
                ..
            } = events.try_recv().unwrap()
            else {
                panic!("expected private microphone status")
            };
            assert_eq!(level, 0.);
            input.first_signal_ms(elapsed)
        };
        let push = |samples, millis| {
            lock(&audio).receive(
                MicChunk::new(samples, 16_000),
                trigger + Duration::from_millis(millis),
                CAPTURE_LIMIT,
            )
        };
        push(vec![], 50);
        assert_eq!(meter(100), None);
        push(vec![0.; 16], 120);
        assert_eq!(meter(200), None);
        push(vec![0.25, -0.5], 350);
        push(vec![0.; 1600], 450);
        assert_eq!(meter(750), Some(350));
        fixture.finish(&id);
        let requests = lock(&fixture.requests);
        let [WorkerRequest::Finish { wav, .. }] = requests.as_slice() else {
            panic!("expected the entire capture")
        };
        let wav = std::fs::read(wav).unwrap();
        let marker = 44 + 16 * 4;
        assert_eq!(
            &wav[marker..marker + 8],
            &[0.25_f32.to_le_bytes(), (-0.5_f32).to_le_bytes()].concat()
        );
    }

    #[test]
    fn signal_past_the_capture_limit_cannot_end_silence() {
        let mut audio = Audio::default();
        let mut samples = vec![0.; 4_800];
        samples.push(0.25);
        audio.receive(
            broscribe_platform::MicChunk::new(samples, 48_000),
            Instant::now(),
            Duration::from_millis(100),
        );
        assert_eq!(audio.capture_error(), Some("dictation_zero_input"));
        audio.resampler.flush();
        assert_eq!(audio.resampler.output(), &[0.; 1_600]);
    }

    #[test]
    fn no_blocks_zero_samples_and_empty_recognition_are_not_cancellation() {
        for (chunks, amplitude, expected) in [
            (0, 0., "dictation_no_input"),
            (40, 0., "dictation_zero_input"),
            (1, 0.1, "dictation_no_speech"),
        ] {
            let mut fixture = Fixture::new(true, CAPTURE_LIMIT);
            let mut mic = FakeMicCapture::new(16_000);
            mic.chunks = chunks;
            mic.amplitude = amplitude;
            fixture.manager.mic = Arc::new(mic);
            let before_start = Instant::now();
            let (id, mut events) = fixture.start();
            lock(&fixture.manager.state)
                .active
                .as_mut()
                .unwrap()
                .params
                .emit_partials = true;
            fixture.manager.send_audio(before_start).unwrap();
            assert!(lock(&fixture.requests).is_empty());
            let processing = fixture.manager.finish(OWNER, &id, false).unwrap();
            assert!(!fixture.muter.muted());
            assert_eq!(processing, amplitude > 0.);
            if processing {
                assert!(matches!(
                    events.try_recv(),
                    Ok(DictationEvent::Processing { .. })
                ));
                fixture.manager.tick();
                fixture
                    .replies
                    .send(WorkerReply::Finished {
                        speech_detected: false,
                        fence: fixture.fence(),
                        result: DictationText {
                            asr_model: None,
                            text: " ".into(),
                            original_text: None,
                            source_language: None,
                            target_language: None,
                            ai_rewritten: false,
                        },
                    })
                    .unwrap();
                fixture.manager.tick();
            }
            assert!(
                matches!(events.try_recv(), Ok(DictationEvent::Failed { code, .. }) if code == expected)
            );
            let metrics = fixture.manager.status().metrics;
            assert_eq!((metrics.failed, metrics.cancelled), (1, 0));
            assert!(lock(&fixture.manager.state).worker.is_some());
            assert!(fixture.manager.store.list().unwrap().is_empty());
        }
    }

    #[test]
    fn owner_and_unique_id_fence_capture_and_disconnect_restores_mute() {
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (id, mut rec) = fixture.start();
        assert_eq!(
            fixture.manager.reserve(Some(OTHER)).unwrap_err().code,
            IpcError::BUSY
        );
        assert_eq!(
            fixture.manager.finish(OTHER, &id, false).unwrap_err().code,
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
            matches!(rec.try_recv().unwrap(), DictationEvent::Level { dictation_id, level, input: Some(input) } if dictation_id == id && level > 0.0 && input.first_signal_age_ms.is_some() && !input.mic_fallback)
        );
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
            assert_eq!(wav.parent().unwrap(), fixture.data.path().join("dictation"));
            assert!(
                wav.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(".scratch-")
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            }
        }
        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence: fixture.fence(),
                result: DictationText {
                    asr_model: None,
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
            speech_detected: false,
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

    #[tokio::test]
    async fn temporary_dictation_never_saves_text_or_audio_even_during_recovery() {
        use broscribe_ipc::{Call, Request};
        let text = "Private synthetic phrase.";
        for end in [
            None,
            Some(End::Meeting),
            Some(End::Failed(text)), // Even a bad worker code must stay out of shared status.
            Some(End::Cancel),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut daemon = crate::daemon::tests::fake_recording_daemon(tmp.path());
            // The profile normally retains both text and audio.
            let fixture = Fixture::new(false, CAPTURE_LIMIT);
            fixture.seed_history("Existing", 1);
            let root = fixture.data.path().join("dictation");
            let history = || std::fs::read(root.join("recents.json")).unwrap();
            let before = history();
            Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
            let manager = &daemon.shared.dictation;
            let mut owner = daemon.connect();
            let mut events = owner.take_dictation_events();
            let mut other = daemon.connect();
            let mut unrelated = other.take_dictation_events();
            let start = Request::new(Call::DictationStartTemporary(Default::default()));
            let started: DictationStarted =
                serde_json::from_value(owner.handle(start).await.outcome.unwrap()).unwrap();
            let id = started.dictation_id;
            let call = |call| owner.handle(Request::new(call));
            call(Call::DictationFinish {
                check_speech: false,
                dictation_id: id.clone(),
            })
            .await
            .outcome
            .unwrap();
            manager.tick();
            assert!(matches!(
                events.try_recv(),
                Ok(DictationEvent::Processing { .. })
            ));
            let (fence, scratch) = {
                let requests = lock(&fixture.requests);
                let [WorkerRequest::Finish { fence, wav, .. }] = requests.as_slice() else {
                    panic!("expected temporary working audio")
                };
                (fence.clone(), wav.clone())
            };
            assert!(scratch.exists());
            fixture
                .replies
                .send(WorkerReply::Recognized {
                    fence: fence.clone(),
                    text: text.into(),
                    source_language: None,
                })
                .unwrap();
            manager.tick();
            match end {
                None => {
                    fixture
                        .replies
                        .send(WorkerReply::Finished {
                            speech_detected: false,
                            fence,
                            result: DictationText {
                                asr_model: None,
                                text: text.into(),
                                original_text: None,
                                source_language: None,
                                target_language: None,
                                ai_rewritten: false,
                            },
                        })
                        .unwrap();
                    manager.tick();
                }
                Some(End::Meeting) => manager.preempt(),
                Some(End::Failed(code)) => {
                    fixture
                        .replies
                        .send(WorkerReply::Failed {
                            fence,
                            code: code.into(),
                        })
                        .unwrap();
                    manager.tick();
                }
                Some(End::Cancel) => {
                    manager.reserve_meeting();
                    call(Call::DictationCancel {
                        dictation_id: id.clone(),
                    })
                    .await
                    .outcome
                    .unwrap();
                }
            }
            let event = events.try_recv().unwrap();
            if matches!(end, Some(End::Cancel)) {
                assert_eq!(event, DictationEvent::Cancelled { dictation_id: id });
            } else {
                let DictationEvent::TemporaryResult {
                    dictation_id,
                    result,
                    incomplete_reason,
                    ..
                } = event
                else {
                    panic!("expected a private result")
                };
                assert_eq!(dictation_id, id);
                assert_eq!(result.text, text);
                assert_eq!(incomplete_reason.is_some(), end.is_some());
            }
            assert!(unrelated.try_recv().is_err());
            assert!(
                !serde_json::to_string(&manager.status())
                    .unwrap()
                    .contains(text)
            );
            assert_eq!(history(), before);
            assert!(!scratch.exists());
            assert!(!root.join("audio").exists());
        }
    }

    #[test]
    fn meeting_preemption_keeps_finished_text_and_rewrite_metadata() {
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (id, mut rec) = fixture.start();
        let fence = fixture.finish(&id);
        assert!(matches!(
            rec.try_recv().unwrap(),
            DictationEvent::Processing { .. }
        ));
        fixture
            .replies
            .send(WorkerReply::Recognized {
                fence: fence.clone(),
                text: "Recognized sentence.".into(),
                source_language: Some("en".into()),
            })
            .unwrap();
        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Phrase reformulée.".into(),
                    original_text: Some("Original sentence.".into()),
                    source_language: Some("en".into()),
                    target_language: Some("fr".into()),
                    ai_rewritten: true,
                },
            })
            .unwrap();
        fixture.manager.reserve_meeting();
        fixture.manager.tick();
        assert!(
            rec.try_recv().is_err(),
            "a pending meeting must own the terminal transition"
        );
        fixture.manager.preempt();
        assert!(!fixture.muter.muted());
        assert!(
            matches!(rec.try_recv().unwrap(), DictationEvent::Preempted { dictation_id, .. } if dictation_id == id)
        );
        let entry = fixture.manager.store.get(&id).unwrap().unwrap();
        assert_eq!(entry.text, "Phrase reformulée.");
        assert_eq!(entry.stage, Some(DictationStage::Finished));
        assert_eq!(entry.original_text.as_deref(), Some("Original sentence."));
        assert_eq!(entry.source_language.as_deref(), Some("en"));
        assert_eq!(entry.target_language.as_deref(), Some("fr"));
        assert!(entry.ai_rewritten);
        assert!(matches!(
            entry.outcome,
            DictationDeliveryRecord::SavedOnly { reason: Some(_) }
        ));
        assert!(entry.audio_file.is_none());
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );
        assert!(matches!(
            &lock(&fixture.requests)[1..],
            [WorkerRequest::Cancel, WorkerRequest::Shutdown]
        ));
    }

    #[test]
    fn target_decision_is_private_one_shot_and_fenced_even_for_temporary_capture() {
        for (temporary, verify_target, invalidate, oversized) in [
            (false, true, false, false),
            (true, true, false, false),
            (false, false, false, false),
            (true, false, false, false),
            (false, false, true, false),
            (true, false, false, true),
        ] {
            let fixture = Fixture::new(false, CAPTURE_LIMIT);
            let manager = &fixture.manager;
            let (send, mut events) = async_mpsc::channel(32);
            let id = manager
                .start(
                    manager.reserve(Some(OWNER)).unwrap(),
                    OWNER,
                    send,
                    DictationStart {
                        verify_target,
                        target_app: invalidate
                            .then(|| broscribe_core::dictation::TEST_TARGET.into()),
                        ai_rewrite: true,
                        ..Default::default()
                    },
                    temporary,
                    || false,
                )
                .unwrap()
                .dictation_id;
            let fence = fixture.finish(&id);
            assert!(matches!(
                lock(&fixture.requests).last(),
                Some(WorkerRequest::Finish {
                    verify_target: verify,
                    ..
                }) if *verify == verify_target
            ));
            assert!(matches!(
                events.try_recv(),
                Ok(DictationEvent::Processing { .. })
            ));
            let text = DictationText {
                asr_model: None,
                text: if oversized {
                    lock(&manager.state)
                        .active
                        .as_mut()
                        .unwrap()
                        .add_partial("Partial");
                    "x".repeat(MAX_TEXT_BYTES + 1)
                } else {
                    "Sample".into()
                },
                original_text: Some("Sample".into()),
                source_language: None,
                target_language: None,
                ai_rewritten: false,
            };
            fixture
                .replies
                .send(WorkerReply::TransformInput {
                    fence: fence.clone(),
                    result: text,
                })
                .unwrap();
            manager.tick();
            if invalidate {
                manager.invalidate();
            }
            for attempt in 1..=if verify_target { 2 } else { 0 } {
                fixture
                    .replies
                    .send(WorkerReply::CheckTarget {
                        fence: fence.clone(),
                        attempt,
                    })
                    .unwrap();
                manager.tick();
                assert_eq!(
                    events.try_recv().unwrap(),
                    DictationEvent::CheckTarget {
                        dictation_id: id.clone(),
                        attempt
                    }
                );
                assert!(manager.target_decision(OTHER, &id, attempt, true).is_err());
                assert!(
                    manager
                        .target_decision(OWNER, &id, attempt - 1, true)
                        .is_err()
                );
                assert!(
                    manager
                        .target_decision(OWNER, &DictationId::generate(), attempt, true)
                        .is_err()
                );
                manager
                    .target_decision(OWNER, &id, attempt, attempt == 1)
                    .unwrap();
                assert!(manager.target_decision(OWNER, &id, attempt, true).is_err());
                assert!(matches!(lock(&fixture.requests).last(),
                    Some(WorkerRequest::TargetDecision { fence: f, attempt: n, allowed })
                        if *f == fence && *n == attempt && *allowed == (attempt == 1)));
            }
            fixture
                .replies
                .send(WorkerReply::Failed {
                    fence,
                    code: DICTATION_TARGET_BLOCKED.into(),
                })
                .unwrap();
            manager.tick();
            let status = manager.status();
            if oversized {
                assert_eq!((status.metrics.completed, status.metrics.failed), (0, 1));
                assert!(
                    matches!(events.try_recv(), Ok(DictationEvent::TemporaryResult {
                    result, incomplete_reason: Some(reason), ..
                }) if result.text == "Partial" && reason != DICTATION_TARGET_BLOCKED)
                );
                assert!(manager.store.list().unwrap().is_empty());
                continue;
            }
            if verify_target {
                assert_eq!(status.worker, DictationWorkerState::Unloaded);
            } else {
                assert_eq!(status.worker == DictationWorkerState::Ready, !invalidate);
                assert_eq!((status.metrics.completed, status.metrics.failed), (1, 0));
                assert_eq!(status.last_issue, None);
            }
            if temporary {
                assert!(matches!(
                    events.try_recv(),
                    Ok(DictationEvent::TemporaryResult {
                        incomplete_reason: Some(reason),
                        ..
                    }) if reason == DICTATION_TARGET_BLOCKED
                ));
                assert!(manager.store.list().unwrap().is_empty());
            } else {
                let DictationEvent::Completed { entry, .. } = events.try_recv().unwrap() else {
                    panic!("expected local recognition");
                };
                assert_eq!(entry.text, "Sample");
                assert_eq!(entry.stage, Some(DictationStage::AwaitingRewrite));
                assert_eq!(
                    entry.outcome,
                    DictationDeliveryRecord::SavedOnly {
                        reason: Some(DICTATION_TARGET_BLOCKED.into()),
                    }
                );
                assert_eq!(
                    manager.store.audio_path(&entry).unwrap().is_some(),
                    !verify_target
                );
            }
        }
    }

    #[test]
    fn held_rewrites_preserve_the_translation_and_respect_temporary_capture() {
        for temporary in [false, true] {
            let fixture = Fixture::new(false, CAPTURE_LIMIT);
            let manager = &fixture.manager;
            let (send, mut events) = async_mpsc::channel(32);
            let id = manager
                .start(
                    manager.reserve(Some(OWNER)).unwrap(),
                    OWNER,
                    send,
                    DictationStart {
                        translate_to: Some("fr".into()),
                        ai_rewrite: true,
                        ..Default::default()
                    },
                    temporary,
                    || false,
                )
                .unwrap()
                .dictation_id;
            let fence = fixture.finish(&id);
            assert!(matches!(
                events.try_recv(),
                Ok(DictationEvent::Processing { .. })
            ));
            for (text, target) in [("Only 15.", None), ("Seulement 15.", Some("fr"))] {
                fixture
                    .replies
                    .send(WorkerReply::TransformInput {
                        fence: fence.clone(),
                        result: DictationText {
                            asr_model: None,
                            text: text.into(),
                            original_text: Some("Um, only 15.".into()),
                            source_language: Some("en".into()),
                            target_language: target.map(str::to_owned),
                            ai_rewritten: false,
                        },
                    })
                    .unwrap();
                manager.tick();
            }
            let review = RewriteReview {
                warning: broscribe_core::dictation::RewriteWarning::Numbers,
                suggestion: "Seulement 50.".into(),
            };
            fixture
                .replies
                .send(WorkerReply::ReviewRewrite {
                    fence,
                    review: review.clone(),
                })
                .unwrap();
            manager.tick();
            match events.try_recv().unwrap() {
                DictationEvent::TemporaryResult {
                    result,
                    rewrite_review,
                    incomplete_reason: None,
                    ..
                } if temporary => {
                    assert_eq!(result.text, "Seulement 15.");
                    assert_eq!(rewrite_review, Some(review));
                    assert!(manager.store.get(&id).unwrap().is_none());
                }
                DictationEvent::Completed { entry, .. } if !temporary => {
                    assert_eq!(manager.store.retry_input(&id).unwrap(), *entry);
                    assert_eq!(entry.text, "Seulement 15.");
                    assert_eq!(entry.original_text.as_deref(), Some("Um, only 15."));
                    assert_eq!(entry.rewrite_review, Some(review));
                    assert_eq!(
                        entry.outcome,
                        DictationDeliveryRecord::SavedOnly {
                            reason: Some("review_rewrite".into())
                        }
                    );
                    assert!(manager.store.last_delivered().unwrap().is_none());
                }
                event => panic!("unexpected event {event:?}"),
            }
        }
    }

    #[test]
    fn recovery_keeps_the_last_complete_input_without_pasting_or_restarting_the_timeout() {
        let raw = Some("Um, hello.");
        let long = "a".repeat(MAX_TEXT_BYTES + 1);
        for (translated, meeting, temporary, original) in [
            (false, false, false, raw),
            (true, false, false, raw),
            (true, true, false, raw),
            (true, true, true, raw),
            (false, false, false, Some(long.as_str())),
            (true, false, false, Some(long.as_str())),
            (true, true, true, Some(long.as_str())),
            // A long recognition can still have a short translation.
            (true, false, false, None),
        ] {
            let fixture = Fixture::new(false, CAPTURE_LIMIT);
            let manager = &fixture.manager;
            let (send, mut events) = async_mpsc::channel(32);
            let id = manager
                .start(
                    manager.reserve(Some(OWNER)).unwrap(),
                    OWNER,
                    send,
                    DictationStart {
                        translate_to: Some("fr".into()),
                        ai_rewrite: true,
                        ..Default::default()
                    },
                    temporary,
                    || false,
                )
                .unwrap()
                .dictation_id;
            let fence = fixture.finish(&id);
            assert!(matches!(
                lock(&fixture.requests).last(),
                Some(WorkerRequest::Finish {
                    report_transform_inputs: true,
                    ..
                })
            ));
            assert!(matches!(
                events.try_recv(),
                Ok(DictationEvent::Processing { .. })
            ));
            let text = |translated: bool| DictationText {
                asr_model: None,
                text: if translated {
                    "Bonjour.".into()
                } else if original.is_none() {
                    "a".repeat(MAX_TEXT_BYTES + 1)
                } else {
                    "Hello.".into()
                },
                original_text: original.map(str::to_owned),
                source_language: Some("en".into()),
                target_language: translated.then(|| "fr".into()),
                ai_rewritten: false,
            };
            let input = |translated| WorkerReply::TransformInput {
                fence: fence.clone(),
                result: text(translated),
            };
            fixture.replies.send(input(false)).unwrap();
            if meeting {
                // Both progress replies are still queued at preemption.
                fixture.replies.send(input(true)).unwrap();
                if temporary {
                    // An unusable final message cannot displace the translation.
                    let mut result = text(true);
                    result.text = "a".repeat(MAX_TEXT_BYTES + 1);
                    result.ai_rewritten = true;
                    fixture
                        .replies
                        .send(WorkerReply::Finished {
                            fence,
                            result,
                            speech_detected: false,
                        })
                        .unwrap();
                }
                manager.preempt();
            } else {
                manager.tick();
                if translated {
                    let deadline = || lock(&manager.state).worker.as_ref().unwrap().deadline;
                    let before = deadline();
                    fixture.replies.send(input(true)).unwrap();
                    manager.tick();
                    fixture.replies.send(input(false)).unwrap();
                    manager.tick();
                    assert_eq!(deadline(), before);
                }
                fixture
                    .replies
                    .send(WorkerReply::Failed {
                        fence,
                        code: "inference_error".into(),
                    })
                    .unwrap();
                manager.tick();
            }
            let retained = original.filter(|s| s.len() <= MAX_TEXT_BYTES);
            let saved = manager.store.get(&id).unwrap();
            if temporary {
                assert!(saved.is_none());
                assert!(
                    matches!(events.try_recv(), Ok(DictationEvent::TemporaryResult {
                    result, incomplete_reason: Some(_), ..
                }) if result.text == "Bonjour." && result.original_text.as_deref() == retained)
                );
                continue;
            }
            let entry = saved.unwrap();
            assert_eq!(entry.original_text.as_deref(), retained);
            assert!(matches!(
                entry.outcome,
                DictationDeliveryRecord::SavedOnly { reason: Some(_) }
            ));
            assert!(!entry.ai_rewritten && entry.audio_file.is_none());
            if translated {
                assert_eq!(entry.stage, Some(DictationStage::AwaitingRewrite));
                assert_eq!(entry.text, "Bonjour.");
                assert_eq!(entry.target_language.as_deref(), Some("fr"));
            } else {
                assert_eq!(
                    entry.stage,
                    Some(DictationStage::AwaitingTranslation {
                        target_language: "fr".into(),
                        rewrite_after: true
                    })
                );
                assert_eq!(entry.text, "Hello.");
                assert_eq!(entry.target_language, None);
            }
        }
    }

    #[test]
    fn failed_or_timed_out_transform_keeps_recognized_text_and_gets_fresh_deadline() {
        for timed_out in [false, true] {
            let fixture = Fixture::new(false, CAPTURE_LIMIT);
            let (id, mut rec) = fixture.start();
            let fence = fixture.finish(&id);
            assert!(matches!(
                rec.try_recv().unwrap(),
                DictationEvent::Processing { .. }
            ));
            {
                let mut state = lock(&fixture.manager.state);
                let worker = state.worker.as_mut().unwrap();
                assert!(worker.deadline > Instant::now() + WORKER_TIMEOUT);
                worker.deadline = Instant::now();
            }
            fixture
                .replies
                .send(WorkerReply::Recognized {
                    fence: fence.clone(),
                    text: "Keep my words.".into(),
                    source_language: Some("en".into()),
                })
                .unwrap();
            let before = Instant::now();
            fixture.manager.tick();
            let after = Instant::now();
            {
                let mut state = lock(&fixture.manager.state);
                let worker = state.worker.as_mut().unwrap();
                assert!(
                    (before + TRANSFORMS_TIMEOUT..=after + TRANSFORMS_TIMEOUT)
                        .contains(&worker.deadline)
                );
                if timed_out {
                    worker.deadline = Instant::now();
                } else {
                    fixture
                        .replies
                        .send(WorkerReply::Failed {
                            fence,
                            code: "inference_error".into(),
                        })
                        .unwrap();
                }
            }
            fixture.manager.tick();
            let DictationEvent::Completed {
                speech_detected: false,
                dictation_id,
                entry,
            } = rec.try_recv().unwrap()
            else {
                panic!("the recognized transcript should be available for copying");
            };
            assert_eq!(dictation_id, id);
            let reason = if timed_out {
                "Dictation processing timed out."
            } else {
                "Dictation processing failed."
            };
            assert_eq!(
                entry.outcome,
                DictationDeliveryRecord::SavedOnly {
                    reason: Some(reason.into())
                }
            );
            assert_eq!(entry.text, "Keep my words.");
            assert_eq!(entry.stage, None, "legacy progress has no stage");
            assert_eq!(entry.source_language.as_deref(), Some("en"));
            assert!(entry.audio_file.is_none());
            assert_eq!(fixture.manager.store.get(&id).unwrap(), Some(*entry));
            assert_eq!(fixture.manager.status().metrics.failed, 1);
        }
    }

    #[test]
    fn replies_from_a_different_dictation_or_sequence_cannot_mutate_capture() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        let (id, mut rec) = fixture.start();
        let fence = fixture.finish(&id);
        assert!(matches!(
            rec.try_recv().unwrap(),
            DictationEvent::Processing { .. }
        ));
        for stale in [
            WorkerFence {
                dictation_id: DictationId::generate(),
                seq: fence.seq,
            },
            WorkerFence {
                dictation_id: id.clone(),
                seq: fence.seq + 1,
            },
        ] {
            fixture
                .replies
                .send(WorkerReply::Recognized {
                    fence: stale.clone(),
                    text: "Wrong text.".into(),
                    source_language: None,
                })
                .unwrap();
            fixture
                .replies
                .send(WorkerReply::Failed {
                    fence: stale,
                    code: "model_missing".into(),
                })
                .unwrap();
            fixture.manager.tick();
            fixture.manager.tick();
            let state = lock(&fixture.manager.state);
            assert!(state.active.as_ref().unwrap().recognized.is_none());
            assert!(matches!(
                state.worker.as_ref().unwrap().pending,
                Some(Pending::Finish(_))
            ));
            assert!(rec.try_recv().is_err());
        }
        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Right text.".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                },
            })
            .unwrap();
        fixture.manager.tick();
        assert!(
            matches!(rec.try_recv().unwrap(), DictationEvent::Completed { entry, .. } if entry.text == "Right text.")
        );
    }

    #[tokio::test]
    async fn dictation_blocks_nonmeeting_capture_and_idle_shutdown_during_start_and_capture() {
        use broscribe_ipc::{Call, Request};
        let temp = tempfile::tempdir().unwrap();
        let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let muter = fixture.muter.clone();
        Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
        let owner = daemon.connect();
        let reservation = daemon.shared.dictation.reserve(Some(OWNER)).unwrap();
        let (events, _receive) = async_mpsc::channel(32);
        for starting in [true, false] {
            for call in [
                Call::audio_check(1.0),
                Call::CaptureSample {
                    session: "sample-1".into(),
                    seconds: 1.0,
                    purpose: "enrollment".into(),
                },
                Call::PermissionsRequest {
                    permission: "microphone".into(),
                },
                Call::ShutdownIfIdle,
                Call::ShutdownAcquire,
            ] {
                let method = call.method();
                let error = owner.handle(Request::new(call)).await.outcome.unwrap_err();
                assert_eq!(error.code, IpcError::BUSY, "{method}, starting={starting}");
            }
            if starting {
                daemon
                    .shared
                    .dictation
                    .start(
                        reservation.clone(),
                        OWNER,
                        events.clone(),
                        Default::default(),
                        false,
                        || false,
                    )
                    .unwrap();
            }
        }
        assert!(muter.muted());
        owner.disconnect().await;
        assert!(!muter.muted());
    }

    struct GatedMic {
        mic: Arc<FakeMicCapture>,
        opening: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        resume: Mutex<mpsc::Receiver<()>>,
    }

    impl MicCapture for GatedMic {
        fn devices(&self) -> broscribe_platform::Result<Vec<broscribe_platform::AudioDevice>> {
            self.mic.devices()
        }
        fn start(
            &self,
            device: Option<&str>,
            sink: broscribe_platform::MicSink,
        ) -> broscribe_platform::Result<Box<dyn CaptureSession>> {
            lock(&self.opening).take().unwrap().send(()).unwrap();
            lock(&self.resume)
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            self.mic.start(device, sink)
        }
    }

    #[tokio::test]
    async fn meeting_preempts_an_opening_dictation_without_holding_the_session_mutex() {
        use broscribe_ipc::{Call, Request};
        let temp = tempfile::tempdir().unwrap();
        let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let mut fixture = Fixture::new(true, CAPTURE_LIMIT);
        let mic = fixture.mic.clone();
        let muter = fixture.muter.clone();
        let (opening, entered) = tokio::sync::oneshot::channel();
        let (resume, release) = mpsc::channel();
        fixture.manager.mic = Arc::new(GatedMic {
            mic: mic.clone(),
            opening: Mutex::new(Some(opening)),
            resume: Mutex::new(release),
        });
        Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
        let source = daemon.connect();
        let dictation = tokio::spawn(async move {
            source
                .handle(Request::new(Call::DictationStart(Default::default())))
                .await
        });
        entered.await.unwrap();
        assert!(daemon.shared.session.try_lock().is_ok());
        assert!(daemon.shared.dictation.state.try_lock().is_ok());
        let meeting = tokio::spawn({
            let daemon = daemon.clone();
            async move {
                daemon
                    .handle(Request::new(Call::RecordStart(Default::default())))
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !lock(&daemon.shared.dictation.state)
                .starting
                .as_ref()
                .unwrap()
                .cancelled
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("meeting could not fence dictation admission");
        assert!(daemon.shared.session.try_lock().is_ok());
        resume.send(()).unwrap();
        assert!(dictation.await.unwrap().outcome.is_err());
        meeting.await.unwrap().outcome.unwrap();
        assert_eq!(mic.stopped.load(std::sync::atomic::Ordering::Acquire), 1);
        assert!(!muter.muted());
        assert_eq!(
            daemon.shared.dictation.status().worker,
            DictationWorkerState::Unloaded
        );
        daemon.finish().await;
    }

    #[tokio::test]
    async fn idle_shutdown_reaps_a_warm_worker() {
        use broscribe_ipc::{Call, Request};
        let temp = tempfile::tempdir().unwrap();
        let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
        assert_eq!(
            daemon.shared.dictation.status().worker,
            DictationWorkerState::Ready
        );
        daemon
            .handle(Request::new(Call::ShutdownIfIdle))
            .await
            .outcome
            .unwrap();
        assert_eq!(
            daemon.shared.dictation.status().worker,
            DictationWorkerState::Unloaded
        );
    }

    #[tokio::test]
    async fn subscribe_is_refused_and_peer_eof_unmutes_during_a_slow_rpc() {
        use broscribe_ipc::Call;
        use broscribe_platform_native::ipc::{CallError, Client, Endpoint, Listener};

        let temp = tempfile::tempdir().unwrap();
        let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let muter = fixture.muter.clone();
        let mic = fixture.mic.clone();
        Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
        let endpoint = Endpoint::new(temp.path());
        let mut listener = Listener::bind(temp.path()).unwrap();
        let server_daemon = daemon.clone();
        let server = tokio::spawn(async move {
            crate::server::serve_connection(server_daemon, listener.accept().await.unwrap()).await
        });
        let (started, start_seen) = tokio::sync::oneshot::channel();
        let (send_slow, await_slow) = tokio::sync::oneshot::channel();
        let peer = tokio::task::spawn_blocking(move || {
            let mut client = Client::connect_daemon(&endpoint, Duration::from_secs(1))
                .unwrap()
                .unwrap();
            client
                .call(Call::DictationStart(Default::default()))
                .unwrap();
            assert!(matches!(
                client.call(Call::Subscribe),
                Err(CallError::Remote(error)) if error.code == IpcError::BUSY
            ));
            started.send(()).unwrap();
            await_slow.blocking_recv().unwrap();
            assert!(matches!(
                client.call(Call::DictationRecentsClear),
                Err(CallError::NotSent(error)) if error.kind() == std::io::ErrorKind::TimedOut
            ));
        });
        start_seen.await.unwrap();
        assert!(muter.muted());
        assert_eq!(daemon.shared.bus.subscriber_count(), 0);
        let history_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(fixture.data.path().join("dictation/.lock"))
            .unwrap();
        history_lock.lock().unwrap();
        send_slow.send(()).unwrap();
        peer.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while muter.muted() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("EOF did not release the dictation while Recents was blocked");
        assert!(!server.is_finished(), "the unrelated RPC is still blocked");
        assert_eq!(mic.stopped.load(std::sync::atomic::Ordering::Acquire), 1);
        history_lock.unlock().unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn capture_interval_ends_before_dictation_processing() {
        use broscribe_ipc::{Call, Request};
        let temp = tempfile::tempdir().unwrap();
        let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
        let source = daemon.connect();
        let started = source
            .handle(Request::new(Call::DictationStart(Default::default())))
            .await;
        let DictationStarted { dictation_id, .. } =
            serde_json::from_value(started.outcome.unwrap()).unwrap();
        let interval = async || {
            daemon
                .handle(Request::new(Call::CaptureInterval))
                .await
                .outcome
                .unwrap()
        };
        assert_eq!(
            interval().await,
            serde_json::json!({"dictation": dictation_id})
        );
        source
            .handle(Request::new(Call::DictationFinish {
                dictation_id,
                check_speech: false,
            }))
            .await
            .outcome
            .unwrap();
        assert!(interval().await.is_null());
        drop(source);
        daemon.finish().await;
    }

    #[tokio::test]
    async fn install_and_library_switch_refuse_active_dictation_and_reap_idle_worker() {
        use broscribe_ipc::{Call, Request};
        for call in [Call::InstallAcquire, Call::LibrarySwitchAcquire] {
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
            let started: DictationStarted =
                serde_json::from_value(started.outcome.unwrap()).unwrap();
            let holder = daemon.connect();
            let response = holder.handle(Request::new(call.clone())).await;
            assert_eq!(response.outcome.unwrap_err().code, IpcError::BUSY);
            assert!(muter.muted());
            assert_eq!(
                daemon.shared.dictation.status().dictation_id,
                Some(started.dictation_id.clone())
            );
            assert!(events.try_recv().is_err());

            // The idle admission path still reaps a warm worker.
            let manager = &daemon.shared.dictation;
            source
                .handle(Request::new(Call::DictationFinish {
                    check_speech: false,
                    dictation_id: started.dictation_id,
                }))
                .await
                .outcome
                .unwrap();
            manager.tick();
            let fence = lock(&fixture.requests)
                .last()
                .unwrap()
                .fence()
                .unwrap()
                .clone();
            fixture
                .replies
                .send(WorkerReply::Finished {
                    speech_detected: false,
                    fence,
                    result: DictationText {
                        asr_model: None,
                        text: "Synthetic dictation.".into(),
                        original_text: None,
                        source_language: None,
                        target_language: None,
                        ai_rewritten: false,
                    },
                })
                .unwrap();
            manager.tick();
            assert!(!muter.muted());
            assert_eq!(manager.status().worker, DictationWorkerState::Ready);
            holder.handle(Request::new(call)).await.outcome.unwrap();
            assert_eq!(manager.status().worker, DictationWorkerState::Unloaded);
            let refused = source
                .handle(Request::new(Call::DictationStart(Default::default())))
                .await;
            assert_eq!(refused.outcome.unwrap_err().code, IpcError::INSTALLING);
        }
    }

    #[tokio::test]
    async fn forced_shutdown_ends_capture_before_answering() {
        use broscribe_ipc::{Call, Request};
        let temp = tempfile::tempdir().unwrap();
        let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let muter = fixture.muter.clone();
        Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
        let mut source = daemon.connect();
        let mut events = source.take_dictation_events();
        source
            .handle(Request::new(Call::DictationStart(Default::default())))
            .await
            .outcome
            .unwrap();
        assert!(muter.muted());
        daemon
            .handle(Request::new(Call::Shutdown))
            .await
            .outcome
            .unwrap();
        assert!(!muter.muted());
        assert_eq!(
            daemon.shared.dictation.status().worker,
            DictationWorkerState::Unloaded
        );
        assert!(matches!(
            events.try_recv().unwrap(),
            DictationEvent::Cancelled { .. }
        ));
    }

    fn recent_entry() -> DictationEntry {
        DictationEntry {
            schema_version: DictationEntry::SCHEMA_VERSION,
            id: DictationId::generate(),
            created_at: now(),
            target_app: None,
            text: "Synthetic dictation.".into(),
            original_text: None,
            source_language: None,
            target_language: None,
            ai_rewritten: false,
            stage: None,
            audio_file: None,
            audio_expires_at: None,
            rewrite_review: None,
            audio_sha256: None,
            outcome: DictationDeliveryRecord::SavedOnly { reason: None },
        }
    }

    #[test]
    fn replay_uses_only_literal_recognition_and_never_recovers_a_late_result() {
        for end in ["complete", "meeting", "validating", "delete", "cancel"] {
            let fixture = Fixture::new(true, CAPTURE_LIMIT);
            let manager = &fixture.manager;
            let mut bytes = broscribe_core::audio::float_wav_header(4, 16_000).to_vec();
            bytes.extend_from_slice(&0.25f32.to_le_bytes());
            let saved = manager
                .store
                .append(recent_entry(), Some(&bytes), now())
                .unwrap();
            let revision = manager.store.recording(&saved.id).unwrap().revision;
            let (events, mut receive) = async_mpsc::channel(8);
            let session = manager.reserve(Some(OWNER)).unwrap();
            assert_ne!(session, saved.id);
            manager
                .retranscribe(
                    session.clone(),
                    OWNER,
                    events,
                    saved.id.clone(),
                    revision,
                    || false,
                )
                .unwrap();
            assert!(lock(&manager.capture).is_none());
            assert!(!fixture.muter.muted());
            assert!(manager.cancel(OTHER, &session).is_err());
            manager.tick();
            let path = {
                let requests = lock(&fixture.requests);
                let [WorkerRequest::FinishLiteral { wav, .. }] = requests.as_slice() else {
                    panic!("expected only a literal request");
                };
                assert_eq!(std::fs::read(wav).unwrap(), bytes);
                assert_ne!(*wav, manager.store.audio_path(&saved).unwrap().unwrap());
                wav.clone()
            };
            fixture
                .replies
                .send(WorkerReply::Finished {
                    speech_detected: false,
                    fence: fixture.fence(),
                    result: DictationText {
                        asr_model: None,
                        text: "Fresh recognition.".into(),
                        original_text: None,
                        source_language: None,
                        target_language: None,
                        ai_rewritten: false,
                    },
                })
                .unwrap();
            match end {
                "meeting" => manager.preempt(),
                "validating" => {
                    // Reserve the meeting after taking the worker reply, while
                    // the final recording check is blocked on the history.
                    let history = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(fixture.data.path().join("dictation/.lock"))
                        .unwrap();
                    history.lock().unwrap();
                    std::thread::scope(|scope| {
                        scope.spawn(|| manager.tick());
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while lock(&manager.state)
                            .worker
                            .as_ref()
                            .unwrap()
                            .pending
                            .is_some()
                        {
                            assert!(Instant::now() < deadline);
                            std::thread::yield_now();
                        }
                        manager.reserve_meeting();
                        history.unlock().unwrap();
                    });
                    manager.preempt();
                }
                "delete" => {
                    manager.store.remove(&saved.id).unwrap();
                    manager.tick();
                }
                "cancel" => manager.cancel(OWNER, &session).unwrap(),
                _ => {
                    manager.tick();
                }
            }
            assert!(!path.exists());
            match (end, receive.try_recv().unwrap()) {
                (
                    "complete",
                    DictationEvent::TemporaryResult {
                        result,
                        incomplete_reason: None,
                        ..
                    },
                ) => assert_eq!(result.text, "Fresh recognition."),
                ("meeting" | "validating", DictationEvent::Preempted { .. })
                | ("delete", DictationEvent::Failed { .. })
                | ("cancel", DictationEvent::Cancelled { .. }) => {}
                _ => panic!("unexpected replay outcome for {end}"),
            }
            let expected = if end == "delete" { vec![] } else { vec![saved] };
            assert_eq!(manager.store.list().unwrap(), expected);
        }
    }

    #[test]
    fn recents_exactly_at_the_page_limit_still_has_a_cursor() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        let manager = &fixture.manager;
        let older = manager.store.append(recent_entry(), None, now()).unwrap();
        let mut entry = recent_entry();
        entry.target_app = Some(String::new());
        let remaining =
            broscribe_ipc::MAX_LINE_BYTES - 1024 - serde_json::to_vec(&entry).unwrap().len();
        entry.target_app = Some("x".repeat(remaining));
        let newest = manager.store.append(entry, None, now()).unwrap();
        let first = manager.recents(None).unwrap();
        assert_eq!(first.next_before.as_ref(), Some(&newest.id));
        assert_eq!(first.entries, [newest]);
        let second = manager.recents(first.next_before.as_ref()).unwrap();
        assert_eq!(second.entries, [older]);
        assert_eq!(second.next_before, None);
    }

    #[tokio::test]
    async fn recents_clear_replay_keeps_entries_added_after_the_original_request() {
        use broscribe_ipc::{Call, Request, RequestState};

        let temp = tempfile::tempdir().unwrap();
        let daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let store = daemon.shared.dictation.store();
        let save = || store.append(recent_entry(), None, now()).unwrap();
        save();
        let request = Request::new(Call::DictationRecentsClear);
        let first = daemon
            .connect()
            .handle(request.clone())
            .await
            .outcome
            .unwrap();
        assert_eq!(first["deleted"], 1);
        let recent = save();
        let status = daemon
            .handle(Request::new(Call::RequestStatus {
                request_id: request.id.clone(),
            }))
            .await;
        assert!(
            matches!(serde_json::from_value(status.outcome.unwrap()).unwrap(),
            RequestState::Done { result } if result == first)
        );
        assert_eq!(
            daemon.connect().handle(request).await.outcome.unwrap(),
            first
        );
        assert_eq!(store.list().unwrap(), vec![recent]);
    }

    #[test]
    fn ui_only_settings_and_hotwords_leave_active_dictation_running() {
        use broscribe_core::dictation_config::DictationPopupPosition;
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (id, mut rec) = fixture.start();
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.position = DictationPopupPosition::Top;
            config.dictation.sound_enabled = !config.dictation.sound_enabled;
            config.dictation.history_max = 25;
            config.dictation.keep_audio = DictationAudioRetention::Never;
            config.dictation.last_translate_language = Some("fr".into());
            config.dictation.recent_translate_languages = vec!["fr".into()];
            config.dictation.unload_after = DictationUnloadPolicy::Immediate;
            config.hotwords = vec!["Synthetic".into()];
            Ok(())
        })
        .unwrap();
        lock(&fixture.manager.state).checked_config = None;
        fixture.manager.tick();
        assert_eq!(fixture.manager.status().dictation_id, Some(id));
        assert!(fixture.muter.muted());
        assert!(!matches!(
            rec.try_recv(),
            Ok(DictationEvent::Cancelled { .. })
        ));
    }

    #[test]
    fn warm_worker_expires_when_idle() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        fixture
            .manager
            .warmup(fixture.manager.reserve(None).unwrap())
            .unwrap();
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
    }

    #[test]
    fn active_dictation_finishes_before_the_worker_unloads() {
        for change in ["settings", "unreadable config", "explicit unload"] {
            let fixture = Fixture::new(true, CAPTURE_LIMIT);
            let (id, mut events) = fixture.start();
            match change {
                "settings" => {
                    Config::update(&fixture.manager.data_dir, |config| {
                        config.dictation.asr_model = Some("different-asr".into());
                        Ok(())
                    })
                    .unwrap();
                }
                "unreadable config" => {
                    std::fs::write(Config::path(&fixture.manager.data_dir), "[").unwrap();
                }
                _ => {
                    let status = fixture.manager.invalidate();
                    assert_eq!(status.state, DictationState::Recording);
                }
            }
            lock(&fixture.manager.state).checked_config = None;
            fixture.manager.tick();
            assert_eq!(fixture.manager.status().dictation_id.as_ref(), Some(&id));
            assert!(fixture.muter.muted());
            assert!(lock(&fixture.manager.state).pending_unload);
            let fence = fixture.finish(&id);
            fixture
                .replies
                .send(WorkerReply::Finished {
                    speech_detected: false,
                    fence,
                    result: DictationText {
                        asr_model: None,
                        text: "Finished dictation.".into(),
                        original_text: None,
                        source_language: None,
                        target_language: None,
                        ai_rewritten: false,
                    },
                })
                .unwrap();
            fixture.manager.tick();

            let processing = loop {
                let event = events.try_recv().unwrap();
                if !matches!(event, DictationEvent::Level { .. }) {
                    break event;
                }
            };
            assert!(matches!(processing, DictationEvent::Processing { .. }));
            assert!(
                matches!(events.try_recv().unwrap(), DictationEvent::Completed { entry, .. }
                if entry.text == "Finished dictation.")
            );
            assert_eq!(
                fixture.manager.status().worker,
                DictationWorkerState::Unloaded
            );
            assert!(!fixture.muter.muted());
        }
    }

    #[test]
    fn speech_evidence_requires_a_requested_guarded_capture_and_stays_out_of_history() {
        for (enabled, requested, guarded) in [
            (true, true, true),
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let fixture = Fixture::new(false, Duration::from_secs(60));
            Config::update(fixture.data.path(), |config| {
                config.visual_context.dictation = enabled;
                Ok(())
            })
            .unwrap();
            let manager = &fixture.manager;
            let (send, mut events) = async_mpsc::channel(32);
            let id = manager
                .start(
                    manager.reserve(Some(OWNER)).unwrap(),
                    OWNER,
                    send,
                    DictationStart {
                        verify_target: guarded,
                        ..Default::default()
                    },
                    false,
                    || false,
                )
                .unwrap()
                .dictation_id;
            assert!(manager.finish(OWNER, &id, requested).unwrap());
            manager.tick();
            let expected = enabled && requested && guarded;
            assert!(matches!(lock(&fixture.requests).last(),
                Some(WorkerRequest::Finish { check_speech, .. }) if *check_speech == expected
            ));
            assert!(matches!(
                events.try_recv(),
                Ok(DictationEvent::Processing { .. })
            ));
            // Even a positive reply cannot confer evidence if we never asked.
            fixture
                .replies
                .send(WorkerReply::Finished {
                    fence: fixture.fence(),
                    speech_detected: true,
                    result: DictationText {
                        asr_model: None,
                        text: "Synthetic dictation.".into(),
                        original_text: None,
                        source_language: None,
                        target_language: None,
                        ai_rewritten: false,
                    },
                })
                .unwrap();
            manager.tick();
            let event = events.try_recv().unwrap();
            assert_eq!(
                event.to_line().unwrap().contains("speech_detected"),
                expected
            );
            let DictationEvent::Completed {
                speech_detected,
                entry,
                ..
            } = event
            else {
                panic!("expected a completed dictation");
            };
            assert_eq!(speech_detected, expected);
            assert!(
                !serde_json::to_string(&entry)
                    .unwrap()
                    .contains("speech_detected")
            );
        }
    }

    #[test]
    fn finished_text_survives_an_oversized_original_and_unwritable_audio() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        let (id, mut events) = fixture.start();
        let fence = fixture.finish(&id);
        // A plain file where the audio directory belongs prevents WAV
        // persistence without affecting the scratch WAV or Recents.
        std::fs::write(fixture.data.path().join("dictation/audio"), "occupied").unwrap();
        fixture
            .replies
            .send(WorkerReply::Recognized {
                fence: fence.clone(),
                text: "Recognized text.".into(),
                source_language: Some("en".into()),
            })
            .unwrap();
        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Finished rewrite.".into(),
                    original_text: Some("a".repeat(MAX_TEXT_BYTES + 1)),
                    source_language: Some("en".into()),
                    target_language: Some("fr".into()),
                    ai_rewritten: true,
                },
            })
            .unwrap();
        fixture.manager.tick();
        fixture.manager.tick();

        assert!(matches!(
            events.try_recv().unwrap(),
            DictationEvent::Processing { .. }
        ));
        let DictationEvent::Completed { entry, .. } = events.try_recv().unwrap() else {
            panic!("the finished text should be available");
        };
        assert_eq!(entry.id, id);
        assert_eq!(entry.text, "Finished rewrite.");
        assert!(entry.original_text.is_none());
        assert_eq!(entry.target_language.as_deref(), Some("fr"));
        assert!(entry.ai_rewritten);
        assert!(entry.audio_file.is_none());
        assert!(entry.audio_expires_at.is_none());
        assert_eq!(fixture.manager.store.list().unwrap(), vec![*entry]);
    }

    #[test]
    fn literal_skips_default_translation_and_refuses_explicit_transforms() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        Config::update(fixture.data.path(), |c| {
            c.dictation.translate =
                broscribe_core::dictation_config::DictationTranslateMode::Language("fr".into());
            Ok(())
        })
        .unwrap();
        let manager = &fixture.manager;
        let (send, _events) = async_mpsc::channel(32);
        let start = |ai_rewrite, translate_to| {
            manager.start(
                manager.reserve(Some(OWNER)).unwrap(),
                OWNER,
                send.clone(),
                DictationStart {
                    mode: DictationMode::Literal,
                    ai_rewrite,
                    translate_to,
                    ..Default::default()
                },
                false,
                || false,
            )
        };
        assert_eq!(
            start(true, None).unwrap_err().code,
            IpcError::INVALID_REQUEST
        );
        assert_eq!(
            start(false, Some("de".into())).unwrap_err().code,
            IpcError::INVALID_REQUEST
        );
        let id = start(false, None).unwrap().dictation_id;
        assert_eq!(
            manager
                .set_translate(OWNER, &id, Some("de".into()))
                .unwrap_err()
                .code,
            IpcError::INVALID_REQUEST
        );
        fixture.finish(&id);
        assert!(matches!(
            lock(&fixture.requests).as_slice(),
            [WorkerRequest::FinishLiteral { .. }]
        ));
    }

    #[test]
    fn translation_target_changes_only_for_the_owner_before_final_audio() {
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (id, _rec) = fixture.start();
        let manager = &fixture.manager;
        let target = || {
            lock(&manager.state)
                .active
                .as_ref()
                .unwrap()
                .params
                .translate_to
                .clone()
        };
        manager
            .set_translate(OWNER, &id, Some(" FR ".into()))
            .unwrap();
        assert_eq!(target().as_deref(), Some("fr"));
        for invalid in [
            "off".to_owned(),
            format!("x{}", "-a".repeat(MAX_TEXT_BYTES / 2)),
        ] {
            let error = manager
                .set_translate(OWNER, &id, Some(invalid))
                .unwrap_err();
            assert_eq!(error.code, IpcError::INVALID_REQUEST);
            assert_eq!(target().as_deref(), Some("fr"));
        }
        assert_eq!(
            manager.set_translate(OTHER, &id, None).unwrap_err().code,
            "dictation_not_owned"
        );
        manager.set_translate(OWNER, &id, None).unwrap();
        assert_eq!(target(), None);
        manager.reserve_meeting();
        assert_eq!(
            manager
                .set_translate(OWNER, &id, Some("de".into()))
                .unwrap_err()
                .code,
            "dictation_processing",
            "a pending meeting ends the dictation as it stands"
        );
        assert_eq!(target(), None);
        {
            let mut state = lock(&manager.state);
            let active = state.active.as_mut().unwrap();
            active.meeting_pending = false;
            active.final_sent = true;
        }
        assert_eq!(
            manager.set_translate(OWNER, &id, None).unwrap_err().code,
            "dictation_processing"
        );
    }

    #[test]
    fn start_rejects_incomplete_translation_tags() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        let (send, _receive) = async_mpsc::channel(32);
        let result = fixture.manager.start(
            fixture.manager.reserve(Some(OWNER)).unwrap(),
            OWNER,
            send,
            DictationStart {
                translate_to: Some("en-a".into()),
                ..Default::default()
            },
            false,
            || false,
        );
        assert_eq!(result.unwrap_err().code, IpcError::INVALID_REQUEST);
        assert!(!fixture.manager.is_active());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saturated_pipeline_still_cancels_on_peer_eof_during_slow_rpc() {
        use broscribe_ipc::{Call, Request, ServerMessage};
        use broscribe_platform_native::ipc::{Endpoint, Listener};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let temp = tempfile::tempdir().unwrap();
        let mut daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let muter = fixture.muter.clone();
        let mic = fixture.mic.clone();
        Arc::get_mut(&mut daemon.shared).unwrap().dictation = fixture.manager;
        let endpoint = Endpoint::new(temp.path());
        let mut listener = Listener::bind(temp.path()).unwrap();
        let server_daemon = daemon.clone();
        let server = tokio::spawn(async move {
            crate::server::serve_connection(server_daemon, listener.accept().await.unwrap()).await
        });

        let socket = endpoint.socket_location().unwrap().path.clone();
        let start = Request::new(Call::DictationStart(Default::default()))
            .to_line()
            .unwrap();
        let peer = UnixStream::connect(socket).await.unwrap();
        let (peer_read, mut peer_write) = peer.into_split();
        let mut peer_lines = BufReader::new(peer_read).lines();
        peer_write
            .write_all(format!("{start}\n").as_bytes())
            .await
            .unwrap();
        let start_reply = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let line = peer_lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("start reply line");
                if let Ok(ServerMessage::Response(response)) = ServerMessage::parse(&line) {
                    return response;
                }
            }
        })
        .await
        .expect("dictation should reply ok");
        assert!(start_reply.outcome.is_ok());
        assert!(muter.muted());

        let history_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(fixture.data.path().join("dictation/.lock"))
            .unwrap();
        history_lock.lock().unwrap();

        let mut batch = format!(
            "{}\n",
            Request::new(Call::DictationRecentsClear).to_line().unwrap()
        );
        for _ in 0..24 {
            batch.push_str(&Request::new(Call::Ping).to_line().unwrap());
            batch.push('\n');
        }
        peer_write.write_all(batch.as_bytes()).await.unwrap();
        drop((peer_lines, peer_write));

        tokio::time::timeout(Duration::from_secs(2), async {
            while muter.muted() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("EOF must still release dictation when the queue is saturated");
        assert!(!server.is_finished(), "the blocked RPC is still waiting");
        assert_eq!(mic.stopped.load(std::sync::atomic::Ordering::Acquire), 1);
        history_lock.unlock().unwrap();
        match server.await.unwrap() {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("unexpected server disconnect error: {error}"),
        }
    }

    #[test]
    fn disconnected_output_recovers_on_processing_idle_finish_and_before_next_mute() {
        // Path A: output disconnects before finish -> reconnects while still Processing (reply pending).
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (id, mut rec) = fixture.start();
        assert!(fixture.muter.muted());
        fixture
            .muter
            .output_disconnected
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let fence = fixture.finish(&id);
        assert!(matches!(
            rec.try_recv().unwrap(),
            DictationEvent::Processing { .. }
        ));
        assert_eq!(fixture.manager.status().state, DictationState::Processing);
        assert!(fixture.muter.muted());
        assert!(lock(&fixture.manager.state).mute_recovery_pending);
        assert!(fixture.manager.status().last_issue.is_some());

        fixture
            .muter
            .output_disconnected
            .store(false, std::sync::atomic::Ordering::SeqCst);
        lock(&fixture.manager.state).last_mute_recovery = None;
        fixture.manager.tick();
        assert_eq!(fixture.manager.status().state, DictationState::Processing);
        assert!(!fixture.muter.muted());
        assert!(!lock(&fixture.manager.state).mute_recovery_pending);
        assert!(fixture.manager.status().last_issue.is_none());

        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Recovered while processing.".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                },
            })
            .unwrap();
        fixture.manager.tick();
        assert_eq!(fixture.manager.status().state, DictationState::Idle);

        // Processing retry with an unreadable config: a failed mute retry must not replace
        // the config warning, and a subsequent successful retry must keep it.
        let (id_unreadable, _rec) = fixture.start();
        fixture
            .muter
            .output_disconnected
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let fence = fixture.finish(&id_unreadable);
        assert!(lock(&fixture.manager.state).mute_recovery_pending);
        std::fs::write(Config::path(&fixture.manager.data_dir), "[").unwrap();
        lock(&fixture.manager.state).checked_config = None;
        lock(&fixture.manager.state).last_mute_recovery = None;
        fixture.manager.tick();
        let config_issue = fixture.manager.status().last_issue.clone().unwrap();
        assert!(
            config_issue.contains("Dictation settings could not be read"),
            "{config_issue}"
        );
        fixture
            .muter
            .output_disconnected
            .store(false, std::sync::atomic::Ordering::SeqCst);
        lock(&fixture.manager.state).last_mute_recovery = None;
        fixture.manager.tick();
        assert!(!fixture.muter.muted());
        assert!(lock(&fixture.manager.state).mute_issue.is_none());
        assert_eq!(
            fixture.manager.status().last_issue.as_deref(),
            Some(config_issue.as_str())
        );
        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Done after config warning.".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                },
            })
            .unwrap();
        fixture.manager.tick();
        std::fs::remove_file(Config::path(&fixture.manager.data_dir)).unwrap();
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.mute_system = true;
            config.dictation.keep_audio = DictationAudioRetention::Days3;
            Ok(())
        })
        .unwrap();
        lock(&fixture.manager.state).last_issue = None;
        lock(&fixture.manager.state).checked_config = None;
        let _replies = fixture.attach_worker();

        // Path B: reconnects still muted -> next start recovers prior mute first, then mutes/restores cleanly.
        let (id, _rec) = fixture.start();
        fixture
            .muter
            .output_disconnected
            .store(true, std::sync::atomic::Ordering::SeqCst);
        fixture.manager.cancel(OWNER, &id).unwrap();
        assert!(fixture.muter.muted());
        assert!(lock(&fixture.manager.state).mute_recovery_pending);

        fixture
            .muter
            .output_disconnected
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let _replies = fixture.attach_worker();
        let (id2, _rec2) = fixture.start();
        assert!(fixture.muter.muted());
        assert!(!lock(&fixture.manager.state).mute_recovery_pending);
        fixture.manager.cancel(OWNER, &id2).unwrap();
        assert!(!fixture.muter.muted());

        // Path C: still disconnected at next start on another output -> Finish clears stale mute warning once reconnected,
        // without clearing an unrelated last_issue.
        let _replies = fixture.attach_worker();
        let (id_pending, _rec) = fixture.start();
        fixture
            .muter
            .output_disconnected
            .store(true, std::sync::atomic::Ordering::SeqCst);
        fixture.manager.cancel(OWNER, &id_pending).unwrap();
        assert!(lock(&fixture.manager.state).mute_recovery_pending);
        assert!(fixture.manager.status().last_issue.is_some());
        let replies_c = fixture.attach_worker();
        let (id_finish_clear, _rec) = fixture.start();
        assert!(lock(&fixture.manager.state).mute_issue.is_some());
        fixture
            .muter
            .output_disconnected
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let fence = fixture.finish(&id_finish_clear);
        assert!(!fixture.muter.muted());
        assert!(!lock(&fixture.manager.state).mute_recovery_pending);
        assert!(lock(&fixture.manager.state).mute_issue.is_none());
        assert!(fixture.manager.status().last_issue.is_none());
        replies_c
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Finish cleared mute warning.".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                },
            })
            .unwrap();
        fixture.manager.tick();

        // Unrelated last_issue must survive a clean Finish restore.
        let (id_unrelated, _rec) = fixture.start();
        fixture.manager.issue("Unrelated diagnostic.".into());
        let _fence = fixture.finish(&id_unrelated);
        assert!(!fixture.muter.muted());
        assert_eq!(
            fixture.manager.status().last_issue.as_deref(),
            Some("Unrelated diagnostic.")
        );
        fixture.manager.cancel(OWNER, &id_unrelated).unwrap();

        // User-muted output without a journal entry stays untouched across ticks and dictation.
        fixture.muter.set_muted(true);
        fixture.manager.tick();
        assert!(fixture.muter.muted());
        let _replies = fixture.attach_worker();
        let (id3, _rec3) = fixture.start();
        assert!(fixture.muter.muted());
        fixture.manager.cancel(OWNER, &id3).unwrap();
        assert!(fixture.muter.muted());
    }

    #[test]
    fn unload_guard_fences_dictation_admission_until_teardown_finishes() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        fixture
            .manager
            .warmup(fixture.manager.reserve(None).unwrap())
            .unwrap();
        assert_eq!(fixture.manager.status().worker, DictationWorkerState::Ready);

        let guard = fixture.manager.begin_unload();
        assert_eq!(
            fixture.manager.reserve(Some(OWNER)).unwrap_err().code,
            IpcError::BUSY
        );
        fixture.manager.finish_unload(guard);
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );

        let _replies = fixture.attach_worker();
        let (id, _rec) = fixture.start();
        assert_eq!(fixture.manager.status().dictation_id, Some(id));
    }

    struct FailingStopCapture;

    impl CaptureSession for FailingStopCapture {
        fn sample_rate(&self) -> u32 {
            16_000
        }

        fn failure(&self) -> Option<String> {
            None
        }

        fn stop(self: Box<Self>) -> broscribe_platform::Result<()> {
            Err(broscribe_core::Error::Unsupported(
                "microphone disappeared at stop".into(),
            ))
        }
    }

    #[test]
    fn finish_reports_stop_failure_without_emitting_processing() {
        // Queued partial reply matching the active fence becomes Copy-only Completed
        // with source_language = None even when config specifies a language;
        // stale partial with mismatched sequence is ignored.
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.language = Some("fr".into());
            Ok(())
        })
        .unwrap();
        let (id, mut rec) = fixture.start();
        assert!(fixture.muter.muted());
        let fence = WorkerFence {
            dictation_id: id.clone(),
            seq: 1,
        };
        let stale_fence = WorkerFence {
            dictation_id: id.clone(),
            seq: 99,
        };
        lock(&fixture.manager.state)
            .worker
            .as_mut()
            .unwrap()
            .pending = Some(Pending::Chunk(fence.clone()));
        fixture
            .replies
            .send(WorkerReply::Partial {
                fence: stale_fence,
                text: "stale partial".into(),
            })
            .unwrap();
        fixture
            .replies
            .send(WorkerReply::Partial {
                fence,
                text: "queued partial transcript".into(),
            })
            .unwrap();
        *lock(&fixture.manager.capture) = Some(Box::new(FailingStopCapture));

        assert!(!fixture.manager.finish(OWNER, &id, false).unwrap());
        assert!(!fixture.muter.muted());
        let DictationEvent::Completed { entry, .. } = rec.try_recv().unwrap() else {
            panic!("expected Copy-only completed event from queued partial");
        };
        assert_eq!(entry.text, "queued partial transcript");
        assert_eq!(entry.stage, Some(DictationStage::Preview));
        assert!(entry.source_language.is_none());
        assert!(matches!(
            entry.outcome,
            DictationDeliveryRecord::SavedOnly { reason: Some(_) }
        ));
        assert!(rec.try_recv().is_err());

        // Empty fallback emits Failed without Processing.
        let _replies = fixture.attach_worker();
        let (id, mut rec) = fixture.start();
        assert!(fixture.muter.muted());
        *lock(&fixture.manager.capture) = Some(Box::new(FailingStopCapture));
        assert!(!fixture.manager.finish(OWNER, &id, false).unwrap());
        assert!(!fixture.muter.muted());
        assert!(matches!(
            rec.try_recv().unwrap(),
            DictationEvent::Failed { code, .. } if code == "dictation_microphone"
        ));
        assert!(rec.try_recv().is_err());
    }

    #[test]
    fn save_does_not_trim_recents_with_cached_settings_when_config_read_fails() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.history_max = 5;
            Ok(())
        })
        .unwrap();
        lock(&fixture.manager.state).checked_config = None;
        fixture.manager.tick();
        fixture.seed_history("Saved", 5);
        assert_eq!(fixture.manager.store.list().unwrap().len(), 5);

        let (id, mut rec) = fixture.start();
        std::fs::write(Config::path(&fixture.manager.data_dir), "[").unwrap();
        let fence = fixture.finish(&id);
        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Sixth entry must not trim oldest.".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                },
            })
            .unwrap();
        fixture.manager.tick();

        assert!(matches!(
            rec.try_recv().unwrap(),
            DictationEvent::Processing { .. }
        ));
        let DictationEvent::Completed { entry, .. } = rec.try_recv().unwrap() else {
            panic!("expected completed entry even when config.toml is unreadable");
        };
        assert_eq!(entry.text, "Sixth entry must not trim oldest.");
        assert!(entry.audio_file.is_none());
        assert_eq!(fixture.manager.store.list().unwrap().len(), 6);
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );

        std::fs::remove_file(Config::path(&fixture.manager.data_dir)).unwrap();
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.history_max = 10;
            Ok(())
        })
        .unwrap();
        lock(&fixture.manager.state).checked_config = None;
        fixture.manager.tick();
        assert_eq!(fixture.manager.store.list().unwrap().len(), 6);
    }

    #[test]
    fn idle_sweep_skips_destructive_retention_when_config_read_fails() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.history_max = 5;
            Ok(())
        })
        .unwrap();
        lock(&fixture.manager.state).checked_config = None;
        fixture.manager.tick();
        assert_eq!(
            lock(&fixture.manager.state)
                .config
                .as_ref()
                .unwrap()
                .dictation
                .history_max,
            5
        );

        std::fs::write(Config::path(&fixture.manager.data_dir), "[").unwrap();
        fixture.seed_history("Entry", 6);
        assert_eq!(fixture.manager.store.list().unwrap().len(), 6);

        {
            let mut state = lock(&fixture.manager.state);
            state.checked_config = None;
            state.last_sweep = None;
        }
        let wait_on_error = fixture.manager.tick();
        assert_eq!(fixture.manager.store.list().unwrap().len(), 6);
        assert!(lock(&fixture.manager.state).last_sweep.is_none());
        assert!(
            wait_on_error >= Duration::from_secs(50),
            "broken config must back off retention sweeps instead of spinning at 1 Hz: {wait_on_error:?}"
        );

        std::fs::remove_file(Config::path(&fixture.manager.data_dir)).unwrap();
        Config::update(&fixture.manager.data_dir, |config| {
            config.dictation.history_max = 10;
            Ok(())
        })
        .unwrap();
        lock(&fixture.manager.state).checked_config = None;
        fixture.manager.tick();
        assert!(lock(&fixture.manager.state).last_sweep.is_some());
        assert_eq!(fixture.manager.store.list().unwrap().len(), 6);
    }

    #[test]
    fn high_rate_capture_resamples_incrementally_to_16k_and_respects_cap() {
        use broscribe_platform::PcmSink as _;

        let mut resampler = broscribe_capture::resample::Resample16k::new();
        // 1 second cap at 16 kHz even when fed 3 seconds of 48 kHz audio.
        let cap = broscribe_capture::resample::TARGET_RATE as usize;
        resampler.set_max_out_samples(cap);
        resampler.format(48_000).unwrap();
        resampler.reserve_hint(48_000 * 3);
        let chunk: Vec<f32> = (0..4_800)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();
        for _ in 0..30 {
            resampler.samples(&chunk).unwrap();
        }
        resampler.flush();
        let out = resampler.take_samples();
        assert_eq!(out.len(), cap);
        let energy: f32 = out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32;
        assert!(energy > 0.05, "resampled 440 Hz tone lost signal: {energy}");
    }

    #[test]
    fn malformed_config_during_active_dictation_is_throttled() {
        let fixture = Fixture::new(true, CAPTURE_LIMIT);
        let (_id, _events) = fixture.start();
        std::fs::write(Config::path(&fixture.manager.data_dir), "[").unwrap();
        lock(&fixture.manager.state).checked_config = None;

        // First tick detects malformed config, marks pending_unload, records the
        // issue, and advances checked_config so subsequent 50 ms ticks do not spin.
        let wait = fixture.manager.tick();
        assert_eq!(wait, Duration::from_millis(50));
        {
            let mut state = lock(&fixture.manager.state);
            assert!(state.pending_unload);
            assert!(state.checked_config.is_some());
            assert!(state.last_issue.is_some());
            // Clear sentinel issue: a throttled second tick must not re-run refresh().
            state.last_issue = None;
        }
        fixture.manager.tick();
        assert!(
            lock(&fixture.manager.state).last_issue.is_none(),
            "active dictation with malformed config must throttle config re-reads to 1 Hz"
        );
    }

    #[test]
    fn models_toml_change_invalidates_warm_worker_and_save_does_not_evict_refresh_cache() {
        let fixture = Fixture::new(false, CAPTURE_LIMIT);
        let (id, mut events) = fixture.start();
        let cfg_before_save = Arc::clone(lock(&fixture.manager.state).config.as_ref().unwrap());
        let fence = fixture.finish(&id);
        fixture
            .replies
            .send(WorkerReply::Finished {
                speech_detected: false,
                fence,
                result: DictationText {
                    asr_model: None,
                    text: "Saved dictation.".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                },
            })
            .unwrap();
        fixture.manager.tick();
        assert!(matches!(
            events.try_recv().unwrap(),
            DictationEvent::Processing { .. }
        ));
        assert!(matches!(
            events.try_recv().unwrap(),
            DictationEvent::Completed { .. }
        ));
        assert_eq!(fixture.manager.status().worker, DictationWorkerState::Ready);

        // `save()` uses its own cache so `refresh()` still hits the same `Arc<Config>`.
        lock(&fixture.manager.state).checked_config = None;
        let cfg_after_save = fixture.manager.refresh().unwrap();
        assert!(Arc::ptr_eq(&cfg_before_save, &cfg_after_save));
        assert_eq!(fixture.manager.status().worker, DictationWorkerState::Ready);

        // Modifying `models.toml` alone invalidates the warm worker from the same snapshot.
        let models_path = fixture.manager.data_dir.join("models.toml");
        std::fs::write(&models_path, "# custom registry override\n").unwrap();
        lock(&fixture.manager.state).checked_config = None;
        fixture.manager.tick();
        assert_eq!(
            fixture.manager.status().worker,
            DictationWorkerState::Unloaded
        );
    }
}
