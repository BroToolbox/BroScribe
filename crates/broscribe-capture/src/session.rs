//! Recorder adapter for the daemon's capture boundary. All journal mutations
//! belong to one thread. Opening devices (a session's first starts, and
//! restarts of a failed device: stopping the old session, enumerating and
//! opening the device again) runs on a second thread, so a slow device never
//! holds up journaling the audio of one already open. Preview delivery runs
//! separately on durable chunks.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use broscribe_core::config::{AudioCheckChoice, AudioConfig};
use broscribe_core::lifecycle::STALE_SESSION;
use broscribe_core::schema::TrackPause;
use broscribe_ipc::{
    CaptureEngine, CaptureEvents, CaptureHealth, CaptureNotice, CaptureOutputs, CaptureWarning,
    ChunkCutoff, DiskHealth, DiskLevel, LiveFrame, OrphanFailure, OrphanRecovery, RecordingStatus,
    SessionConfig, SessionHandle, SessionStatus, StoppedSession, TrackHealth, TrackState,
};
use broscribe_platform::{
    AudioDevice, CaptureSession, MicCapture, MicChunk, MicSink, PriorityClass, ProcessPriority,
    SystemAudioCapture, SystemInfo,
};

use crate::disk::{DiskGuard, journal_bytes_per_second};
use crate::journal::{self, CHUNK_SECONDS, JournalWriter, SessionMeta, Track};
use crate::live::{LiveAudio, LiveFeed, LiveItem};
use crate::resample::Resampler;
use crate::{Error, Result};

const POLL: Duration = Duration::from_millis(20);
const AUDIO_QUEUE: usize = 256;
/// How often free disk space is checked.
const DISK_CHECK: Duration = Duration::from_secs(1);
/// Wait before the second restart attempt of a failed track; each further
/// attempt waits twice as long, up to [`LONGEST_RETRY`]. The first attempt
/// is immediate (a device or route switch).
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LONGEST_RETRY: Duration = Duration::from_secs(30);
/// A capture that runs this long before failing starts its backoff afresh.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// Capture stops on its own once neither track has captured for this long.
const ALL_DOWN_LIMIT: Duration = Duration::from_secs(60);
/// How long a closed chunk's manifest update may wait for the next chunk's
/// opening (one write for both).
const MANIFEST_DELAY: Duration = Duration::from_millis(250);
/// The live preview's rate.
const PREVIEW_RATE: f64 = 16_000.0;
/// Conservative device rate for the disk estimate of a track whose device
/// has not reported its own.
const ESTIMATED_RATE: u32 = 48_000;
/// At most one changed-health notice per interval, unless a track's state
/// or the disk level changed.
const HEALTH_EVERY: Duration = Duration::from_secs(1);
/// Minimum free-space delta before announcing a disk-health update while
/// disk space is [`DiskLevel::Ok`] (64 MiB — roughly once every ~3 minutes
/// of dual-track 48 kHz journaling).
const DISK_OK_NOTIFY_DELTA_BYTES: u64 = 64 * 1024 * 1024;
/// Minimum free-space delta before announcing a disk-health update while
/// disk space is below [`DiskLevel::Ok`] (warning/low).
const DISK_WARN_NOTIFY_DELTA_BYTES: u64 = 1024 * 1024;
/// Minimum headroom delta (seconds) before announcing a disk-health update
/// while disk space is below [`DiskLevel::Ok`].
const DISK_WARN_NOTIFY_DELTA_HEADROOM_S: f64 = 5.0;

/// Timings used by [`Recorder`] sessions. Production callers use
/// [`SessionTimings::default`]; tests may supply shorter intervals.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct SessionTimings {
    pub poll: Duration,
    pub disk_check: Duration,
    pub first_retry: Duration,
    pub manifest_delay: Duration,
    pub health_every: Duration,
}

impl Default for SessionTimings {
    fn default() -> Self {
        Self {
            poll: POLL,
            disk_check: DISK_CHECK,
            first_retry: FIRST_RETRY,
            manifest_delay: MANIFEST_DELAY,
            health_every: HEALTH_EVERY,
        }
    }
}

#[cfg(test)]
type StopDrainHook = Arc<dyn Fn() + Send + Sync>;

/// Platform-independent recorder; native adapters are supplied by the daemon.
pub struct Recorder {
    mic: Arc<dyn MicCapture>,
    system: Arc<dyn SystemAudioCapture>,
    info: Arc<dyn SystemInfo>,
    priority: Arc<dyn ProcessPriority>,
    timings: SessionTimings,
    #[cfg(test)]
    on_explicit_stop_drain: Option<StopDrainHook>,
}

/// Health as the journal thread keeps it, mic first.
struct Health {
    tracks: [TrackHealth; 2],
    retry_at: [Option<Instant>; 2],
    disk: Option<DiskHealth>,
    track_pauses: Vec<TrackPause>,
}

impl Health {
    fn new() -> Self {
        Self {
            tracks: Track::ALL.map(|track| TrackHealth::capturing(ipc_track(track))),
            retry_at: [None, None],
            disk: None,
            track_pauses: Vec::new(),
        }
    }

    fn snapshot(&self) -> CaptureHealth {
        let now = Instant::now();
        let tracks = self
            .tracks
            .iter()
            .zip(self.retry_at)
            .map(|(track, at)| TrackHealth {
                retry_in_s: at.map(|at| at.saturating_duration_since(now).as_secs_f64()),
                ..track.clone()
            })
            .collect();
        CaptureHealth {
            tracks,
            disk: self.disk,
            track_pauses: self.track_pauses.clone(),
        }
    }

    fn set_track_state(&mut self, index: usize, state: TrackState) -> u64 {
        let track = &mut self.tracks[index];
        track.revision += 1;
        track.state = state;
        track.revision
    }
}

/// The pinned microphone when the platform lists it (connected); `None`
/// means the default input. The one rule for every path that opens or
/// probes the mic, so an unplugged pin never blocks capture.
pub fn pinned_input(mic: &dyn MicCapture, pinned: Option<&str>) -> Option<AudioDevice> {
    let pinned = pinned?;
    mic.devices().ok()?.into_iter().find(|d| d.id == pinned)
}

impl Recorder {
    pub fn new(
        mic: Arc<dyn MicCapture>,
        system: Arc<dyn SystemAudioCapture>,
        info: Arc<dyn SystemInfo>,
        priority: Arc<dyn ProcessPriority>,
    ) -> Self {
        Self {
            mic,
            system,
            info,
            priority,
            timings: SessionTimings::default(),
            #[cfg(test)]
            on_explicit_stop_drain: None,
        }
    }

    #[doc(hidden)]
    pub fn with_timings(mut self, timings: SessionTimings) -> Self {
        self.timings = timings;
        self
    }

    #[cfg(test)]
    fn with_explicit_stop_drain_hook(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_explicit_stop_drain = Some(Arc::new(hook));
        self
    }

    /// Starts a session: returns once both devices capture into a new
    /// journal. [`CaptureEngine::start`] is this, boxed.
    pub fn start_session(
        &self,
        cfg: SessionConfig,
        out: CaptureOutputs,
    ) -> Result<RecorderSession> {
        // Use a conservative device-rate estimate until the first callbacks.
        let free = self.info.free_disk_bytes(&cfg.journal_root)?;
        if DiskGuard::default()
            .check(
                free,
                journal_bytes_per_second(&[ESTIMATED_RATE, ESTIMATED_RATE]),
            )
            .is_low()
        {
            return Err(Error::Service {
                code: broscribe_ipc::IpcError::DISK_LOW,
                message: "insufficient disk headroom for recording".into(),
            });
        }
        let mut journal = JournalWriter::create_with_started_at(
            &cfg.journal_root,
            &cfg.session_id,
            SessionMeta {
                library_root: Some(cfg.library_root.clone()),
                app: cfg.app.clone(),
                title: cfg.title.clone(),
                setup: cfg.setup.clone(),
                language: cfg.language.clone(),
                tags: cfg.tags.clone(),
                title_detected: cfg.title_detected,
                echo_handling: None, // Set only once the real input is known.
                in_person_setup: cfg.in_person_setup.clone(),
                meeting_app_seen: false,
                pinned_mic: cfg.audio.pinned_mic.clone(),
            },
            CHUNK_SECONDS,
            std::process::id(),
            cfg.started_at.to_utc(),
        )?;
        journal.defer_close_writes(self.timings.manifest_delay);
        journal.keep_closed_audio();
        let status = Arc::new(Mutex::new(SessionStatus {
            status: RecordingStatus::Recording,
            elapsed_s: 0.0,
            language: cfg.language,
            setup: cfg.setup,
            participants: Vec::new(),
            tags: journal.manifest().meta.tags.clone(),
        }));
        let health = Arc::new(Mutex::new(Health::new()));
        let ended = Arc::new(Mutex::new(None));
        let (commands, command_rx) = mpsc::channel::<Command>();
        let (audio_tx, audio_rx) = mpsc::sync_channel(AUDIO_QUEUE);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let dir = journal.dir().to_owned();
        let journal = PendingJournal(Some(journal));
        broscribe_core::ledger::Store::journal(&cfg.journal_root, &cfg.library_root).record(
            &broscribe_core::ledger::Owner::Session(cfg.session_id.clone()),
            &dir,
            broscribe_core::ledger::Kind::Journal,
        )?;
        let job = Job {
            session_id: cfg.session_id.clone(),
            devices: Devices {
                mic: self.mic.clone(),
                system: self.system.clone(),
                identify_input: cfg.audio_check.is_some(),
                config: cfg.audio,
                audio: audio_tx,
                dropped: Arc::new([AtomicU64::new(0), AtomicU64::new(0)]),
            },
            audio_check: cfg.audio_check,
            audio: audio_rx,
            commands: command_rx,
            out,
            info: self.info.clone(),
            priority: self.priority.clone(),
            status: status.clone(),
            health: health.clone(),
            ended: ended.clone(),
            timings: self.timings,
            #[cfg(test)]
            on_explicit_stop_drain: self.on_explicit_stop_drain.clone(),
        };
        let writer = thread::Builder::new()
            .name("capture-journal".into())
            .spawn(move || job.run(journal.start(), ready_tx))
            .map_err(|e| Error::io("starting journal writer", e))?;
        ready_rx
            .recv()
            .map_err(|_| Error::Internal("capture startup exited".into()))??;
        Ok(RecorderSession {
            id: cfg.session_id,
            commands,
            status,
            health,
            ended,
            writer: Some(writer),
        })
    }
}

struct Audio {
    track: Track,
    generation: u32,
    chunk: MicChunk,
    at: Instant,
}

enum Op {
    Pause,
    Resume,
    Language(String),
    Bookmark(Option<String>),
    Note(String),
    Tags(Vec<String>),
    RemoveTags(Vec<String>),
    MeetingAppSeen,
    Participant(String, String, bool),
    Cutoff,
    Stop,
}

enum Reply {
    Done,
    At(f64),
    Cutoff(ChunkCutoff),
    Stopped(StoppedSession),
}
struct Command {
    op: Op,
    reply: mpsc::SyncSender<Result<Reply>>,
}

/// How the journal thread ended. Recorded with the reason as soon as it
/// decides to stop, before it closes the journal.
struct Ended {
    reason: String,
    /// The closed journal; `None` while the journal thread is closing it,
    /// or when closing it failed (a later recovery sweep closes it).
    stopped: Option<StoppedSession>,
}

/// A running recording. [`CaptureEngine::start`] returns it boxed;
/// [`Recorder::start_session`] also gives access to [`Self::health`].
pub struct RecorderSession {
    id: String,
    commands: mpsc::Sender<Command>,
    status: Arc<Mutex<SessionStatus>>,
    health: Arc<Mutex<Health>>,
    ended: Arc<Mutex<Option<Ended>>>,
    writer: Option<JoinHandle<()>>,
}

impl RecorderSession {
    fn call(&self, op: Op) -> Result<Reply> {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.commands.send(Command { op, reply: tx }).is_err() {
            return Err(self.gone());
        }
        rx.recv().map_err(|_| self.gone())?
    }

    /// Why a request found the journal thread gone.
    fn gone(&self) -> Error {
        match lock(&self.ended).as_ref() {
            Some(ended) => not_applied(&self.id, &ended.reason),
            None => Error::Internal("capture writer exited".into()),
        }
    }
}

/// A request that reached a session after it stopped on its own (disk
/// guard, journal error, devices gone): nothing was applied.
fn not_applied(session_id: &str, reason: &str) -> Error {
    Error::Service {
        code: STALE_SESSION,
        message: format!(
            "recording session {session_id} stopped on its own ({reason}); \
             the request was not applied"
        ),
    }
}

impl SessionHandle for RecorderSession {
    fn session_id(&self) -> &str {
        &self.id
    }
    fn status(&self) -> SessionStatus {
        lock(&self.status).clone()
    }
    /// Per-track capture state, dropped audio and disk headroom, as the
    /// journal thread last measured them.
    fn health(&self) -> CaptureHealth {
        lock(&self.health).snapshot()
    }
    fn pause(&mut self) -> Result<()> {
        self.call(Op::Pause).map(|_| ())
    }
    fn resume(&mut self) -> Result<()> {
        self.call(Op::Resume).map(|_| ())
    }
    fn set_language(&mut self, language: &str) -> Result<f64> {
        match self.call(Op::Language(language.into()))? {
            Reply::At(at) => Ok(at),
            _ => Err(Error::Internal("invalid capture reply".into())),
        }
    }
    fn bookmark(&mut self, label: Option<&str>) -> Result<f64> {
        match self.call(Op::Bookmark(label.map(str::to_owned)))? {
            Reply::At(at) => Ok(at),
            _ => Err(Error::Internal("invalid capture reply".into())),
        }
    }
    fn note(&mut self, text: &str) -> Result<f64> {
        match self.call(Op::Note(text.into()))? {
            Reply::At(at) => Ok(at),
            _ => Err(Error::Internal("invalid capture reply".into())),
        }
    }
    fn add_tags(&mut self, tags: &[String]) -> Result<()> {
        self.call(Op::Tags(tags.into())).map(|_| ())
    }
    fn remove_tags(&mut self, tags: &[String]) -> Result<()> {
        self.call(Op::RemoveTags(tags.into())).map(|_| ())
    }
    fn mark_meeting_app_seen(&mut self) -> Result<()> {
        self.call(Op::MeetingAppSeen).map(|_| ())
    }
    fn participant(&mut self, person_id: &str, name: &str, confirm: bool) -> Result<()> {
        self.call(Op::Participant(person_id.into(), name.into(), confirm))
            .map(|_| ())
    }
    fn snapshot_cutoff(&mut self) -> Result<ChunkCutoff> {
        match self.call(Op::Cutoff)? {
            Reply::Cutoff(c) => Ok(c),
            _ => Err(Error::Internal("invalid capture reply".into())),
        }
    }
    fn stop(mut self: Box<Self>) -> Result<StoppedSession> {
        // `None`: no reply, as the session had stopped on its own (admission
        // closed). Its journal thread may still be closing the journal, so
        // `ended` is read only after the join.
        let (tx, rx) = mpsc::sync_channel(1);
        let reply = self
            .commands
            .send(Command {
                op: Op::Stop,
                reply: tx,
            })
            .ok()
            .and_then(|()| rx.recv().ok());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        match reply {
            Some(Ok(Reply::Stopped(stopped))) => Ok(stopped),
            Some(Ok(_)) => Err(Error::Internal("invalid capture reply".into())),
            Some(Err(error)) => Err(error),
            None => match lock(&self.ended).as_ref() {
                Some(Ended {
                    stopped: Some(stopped),
                    ..
                }) => Ok(stopped.clone()),
                // Stopped on its own, but the journal did not close.
                Some(ended) => Err(Error::Internal(format!(
                    "capture stopped ({}) but its journal could not be closed",
                    ended.reason
                ))),
                None => Err(Error::Internal("capture writer exited".into())),
            },
        }
    }
}

impl Drop for RecorderSession {
    fn drop(&mut self) {
        if self.writer.is_some() {
            let _ = self.call(Op::Stop);
            if let Some(writer) = self.writer.take() {
                let _ = writer.join();
            }
        }
    }
}

impl CaptureEngine for Recorder {
    fn start(&self, cfg: SessionConfig, out: CaptureOutputs) -> Result<Box<dyn SessionHandle>> {
        Ok(Box::new(self.start_session(cfg, out)?))
    }

    /// Recovers every journal it can; one that cannot be recovered is logged
    /// (folder name and code only), reported and left untouched without
    /// hiding the others. Only an unlistable journal root fails.
    fn recover_orphans(&self, root: &Path, library_root: &Path) -> Result<OrphanRecovery> {
        let recovery = journal::recover_orphans(root, library_root)?;
        let failed = recovery
            .failed
            .iter()
            .map(|failure| {
                let session_id = failure
                    .dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let code = failure.error.code();
                let corrupt = failure.corrupt();
                tracing::warn!(
                    dir = %session_id,
                    code,
                    corrupt,
                    "recording journal not recovered"
                );
                OrphanFailure {
                    session_id,
                    journal_dir: failure.dir.clone(),
                    code: code.to_owned(),
                    corrupt,
                }
            })
            .collect();
        let recovered = recovery
            .recovered
            .into_iter()
            .map(|session| StoppedSession {
                session_id: session.manifest.session_id,
                journal_dir: session.dir,
            })
            .collect();
        Ok(OrphanRecovery { recovered, failed })
    }
}

/// The device a capture opened.
struct DeviceInfo {
    /// The device asked for by ID (a connected pinned mic); `None`: default.
    id: Option<String>,
    name: Option<String>,
}

type Opened = (Box<dyn CaptureSession>, DeviceInfo);

/// Opens capture sessions whose audio goes to the journal thread.
struct Devices {
    mic: Arc<dyn MicCapture>,
    system: Arc<dyn SystemAudioCapture>,
    /// Pin and channel preferences at admission. A missing pin falls back
    /// to the default input on each open.
    config: AudioConfig,
    identify_input: bool,
    audio: mpsc::SyncSender<Audio>,
    dropped: Arc<[AtomicU64; 2]>,
}

impl Devices {
    fn start(&self, track: Track, generation: u32) -> Result<Opened> {
        let sink = sink(track, generation, &self.audio, &self.dropped);
        match track {
            Track::Mic => {
                let listed = pinned_input(self.mic.as_ref(), self.config.pinned_mic.as_deref());
                let id = listed.as_ref().map(|d| d.id.clone());
                let mut options = broscribe_platform::MicOptions::configured(&self.config, None);
                options.identify_input = self.identify_input;
                let session = self.mic.start_with_options(id.as_deref(), sink, options)?;
                let name = session.device_name().or(listed.map(|d| d.name));
                Ok((session, DeviceInfo { id, name }))
            }
            Track::System => {
                let session = self.system.start(sink)?;
                let name = session.device_name();
                Ok((session, DeviceInfo { id: None, name }))
            }
        }
    }
}

enum DeviceOp {
    Stop(Box<dyn CaptureSession>),
    Start { track: Track, generation: u32 },
}

struct Started {
    track: Track,
    generation: u32,
    result: Result<Opened>,
}

/// Runs device starts and stops in order, off the journal thread. Once
/// `shutdown` is set, queued starts are skipped and any handle that already
/// finished opening is stopped immediately, forwarding any stop failure so
/// the journal thread can record `capture_incomplete`.
fn spawn_device_thread(
    devices: Devices,
    ops: mpsc::Receiver<DeviceOp>,
    done: mpsc::Sender<Started>,
    late_stop_errors: mpsc::Sender<(Track, Error)>,
    priority: Arc<dyn ProcessPriority>,
    shutdown: Arc<AtomicBool>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("capture-devices".into())
        .spawn(move || {
            let _ = priority.set_current_thread(PriorityClass::Capture);
            for op in ops {
                match op {
                    DeviceOp::Stop(capture) => {
                        let _ = capture.stop();
                    }
                    DeviceOp::Start { track, generation } => {
                        if shutdown.load(Ordering::Acquire) {
                            continue;
                        }
                        let started = Started {
                            track,
                            generation,
                            result: devices.start(track, generation),
                        };
                        if shutdown.load(Ordering::Acquire) {
                            if let Ok((capture, _)) = started.result
                                && let Err(error) = capture.stop()
                            {
                                let _ = late_stop_errors.send((track, error));
                            }
                            continue;
                        }
                        if let Err(mpsc::SendError(started)) = done.send(started)
                            && let Ok((capture, _)) = started.result
                            && let Err(error) = capture.stop()
                        {
                            let _ = late_stop_errors.send((track, error));
                        }
                    }
                }
            }
        })
}

/// One track's capture on the journal thread.
struct TrackRun {
    capture: Option<Box<dyn CaptureSession>>,
    /// The rate of the latest capture opened on the track, kept after it
    /// failed (also before its first audio).
    rate: u32,
    /// The capture session counter; audio carries it.
    generation: u32,
    /// The device of a generation, once its start returned.
    device: Option<(u32, DeviceInfo)>,
    /// When the current capture started, or when the track went down.
    since: Instant,
    failures: u32,
    retry_at: Option<Instant>,
    /// A start of `generation` is on the device thread.
    starting: bool,
}

/// Changed-health notices of the journal thread.
struct HealthNotice {
    /// Health changed since the last notice.
    pending: bool,
    /// A track's state or the disk level changed: sent without waiting.
    urgent: bool,
    sent: Instant,
}

impl HealthNotice {
    fn changed(&mut self, urgent: bool) {
        self.pending = true;
        self.urgent |= urgent;
    }
}

/// Decides whether a new disk measurement merits emitting
/// [`CaptureNotice::HealthChanged`] (returning `Some(urgent)`) relative to the
/// last announced `(DiskHealth, [u32; 2])` snapshot.
///
/// Continuous 384 KB/s journaling changes exact `free_bytes` every second;
/// while disk health is [`DiskLevel::Ok`] and device rates are unchanged, only
/// notify once free space has moved by at least [`DISK_OK_NOTIFY_DELTA_BYTES`]
/// so `broscribed` does not broadcast full `Event::State` snapshots at 1 Hz.
/// Level transitions, device rate changes, and low-disk deltas still notify
/// promptly.
pub(crate) fn should_notify_disk_change(
    announced: Option<(DiskHealth, [u32; 2])>,
    measured: DiskHealth,
    rates: [u32; 2],
) -> Option<bool> {
    let Some((prev, prev_rates)) = announced else {
        return Some(true);
    };
    if prev.level != measured.level {
        return Some(true);
    }
    if prev_rates != rates {
        return Some(false);
    }
    if measured.level != DiskLevel::Ok {
        let bytes_moved =
            measured.free_bytes.abs_diff(prev.free_bytes) >= DISK_WARN_NOTIFY_DELTA_BYTES;
        let headroom_moved = prev.headroom_s.is_finite() != measured.headroom_s.is_finite()
            || (measured.headroom_s - prev.headroom_s).abs() >= DISK_WARN_NOTIFY_DELTA_HEADROOM_S;
        return (bytes_moved || headroom_moved).then_some(false);
    }
    (measured.free_bytes.abs_diff(prev.free_bytes) >= DISK_OK_NOTIFY_DELTA_BYTES).then_some(false)
}

/// Restart delay after `failures` consecutive failures.
fn backoff(failures: u32, first_retry: Duration) -> Duration {
    match failures {
        0 | 1 => Duration::ZERO,
        n => first_retry
            .saturating_mul(1 << (n - 2).min(5))
            .min(LONGEST_RETRY),
    }
}

/// Both tracks' captures, supervised by the journal thread: a failed track
/// is restarted with backoff while the other keeps recording.
struct Tracks {
    audio_check: Option<AudioCheckChoice>,
    runs: [TrackRun; 2],
    ops: mpsc::Sender<DeviceOp>,
    health: Arc<Mutex<Health>>,
    health_notice: HealthNotice,
    events: Arc<dyn CaptureEvents>,
    timings: SessionTimings,
}

impl Tracks {
    fn warn(&self, warning: CaptureWarning) {
        self.events.notice(CaptureNotice::Warning(warning));
    }

    /// Sends a due [`CaptureNotice::HealthChanged`]. Called with no lock
    /// held: the receiver reads the health back.
    fn send_health(&mut self) {
        let notice = &mut self.health_notice;
        if notice.pending && (notice.urgent || notice.sent.elapsed() >= self.timings.health_every) {
            notice.pending = false;
            notice.urgent = false;
            notice.sent = Instant::now();
            self.events.notice(CaptureNotice::HealthChanged);
        }
    }

    /// Asks the device thread for the first capture of `track`.
    fn open(&mut self, track: Track) -> Result<()> {
        self.runs[track.index()].starting = true;
        self.ops
            .send(DeviceOp::Start {
                track,
                generation: 0,
            })
            .map_err(|_| Error::Internal("capture device thread exited".into()))
    }

    /// Audio can reach the journal before the device thread returns. A
    /// calibration starts suspended and is suspended again on mic loss.
    /// Once the meeting spans different routes no single check applies.
    fn opened_mic(
        &mut self,
        journal: &mut JournalWriter,
    ) -> Result<broscribe_platform::InputChannel> {
        let t = Track::Mic.index();
        let capture = self.runs[t].capture.as_ref().expect("opened microphone");
        let channel = capture.input_channel();
        if let Some(check) = &self.audio_check {
            if capture.input_uid() == Some(&check.input_uid)
                && channel
                    == check
                        .input_channel
                        .map(broscribe_platform::InputChannel::Selected)
                        .unwrap_or_default()
            {
                let mut meta = journal.manifest().meta.clone();
                meta.echo_handling = Some(check.echo_handling.clone());
                journal.set_meta(meta)?;
            } else {
                self.audio_check = None;
            }
        }
        Ok(channel)
    }

    /// A first start returned, before the session is admitted: the track
    /// captures, announced to nobody (it resumed nothing, and its health is
    /// already capturing). The microphone opening is what opens the system
    /// track, so a refused microphone never opens it. An error fails the
    /// start: it is never retried.
    fn opened(&mut self, journal: &mut JournalWriter, started: Started) -> Result<()> {
        let run = &mut self.runs[started.track.index()];
        run.starting = false;
        let (capture, device) = started.result?;
        run.rate = capture.sample_rate();
        run.capture = Some(capture);
        run.since = Instant::now();
        let (id, name) = (device.id.clone(), device.name.clone());
        run.device = Some((started.generation, device));
        // Its audio may have begun the segment before the start returned.
        journal.set_device(
            started.track,
            started.generation,
            name.as_deref(),
            id.as_deref(),
        )?;
        if started.track == Track::Mic {
            let channel = self.opened_mic(journal)?;
            lock(&self.health).tracks[started.track.index()].input_channel = Some(channel);
            self.open(Track::System)?;
        }
        Ok(())
    }

    /// A restart finished: the track captures again, or waits for its next
    /// attempt.
    fn started(
        &mut self,
        journal: &mut JournalWriter,
        started: Started,
        anchor: Instant,
    ) -> Result<()> {
        let t = started.track.index();
        let run = &mut self.runs[t];
        if !run.starting || started.generation != run.generation {
            if let Ok((capture, _)) = started.result {
                self.stop(capture);
            }
            return Ok(());
        }
        run.starting = false;
        match started.result {
            Ok((capture, device)) => {
                let gap = run.since.elapsed().as_secs_f64();
                run.rate = capture.sample_rate();
                run.capture = Some(capture);
                run.since = Instant::now();
                let generation = run.generation;
                let (id, device_name) = (device.id.clone(), device.name.clone());
                run.device = Some((generation, device));
                let input_channel = (started.track == Track::Mic)
                    .then(|| self.opened_mic(journal))
                    .transpose()?;
                journal.track_resumed(started.track, ns(anchor))?;
                let revision = {
                    let mut health = lock(&self.health);
                    health.retry_at[t] = None;
                    health.tracks[t].input_channel = input_channel;
                    health.track_pauses = journal.manifest().track_pauses();
                    health.set_track_state(t, TrackState::Capturing)
                };
                self.health_notice.changed(true);
                self.warn(CaptureWarning::TrackResumed {
                    track: ipc_track(started.track),
                    gap_s: gap,
                    revision,
                });
                // Audio of this generation may have begun its segment first.
                journal.set_device(
                    started.track,
                    generation,
                    device_name.as_deref(),
                    id.as_deref(),
                )
            }
            Err(error) => {
                run.failures += 1;
                let wait = backoff(run.failures, self.timings.first_retry);
                let at = Instant::now() + wait;
                run.retry_at = Some(at);
                let revision = {
                    let mut health = lock(&self.health);
                    let track = &mut health.tracks[t];
                    track.failures = run.failures;
                    track.last_error = Some(error.to_string());
                    health.retry_at[t] = Some(at);
                    health.set_track_state(t, TrackState::Waiting)
                };
                self.health_notice.changed(true);
                self.warn(CaptureWarning::TrackDown {
                    track: ipc_track(started.track),
                    error: error.to_string(),
                    retry_in_s: wait.as_secs_f64(),
                    revision,
                });
                Ok(())
            }
        }
    }

    /// Takes failed captures off their tracks and schedules their restarts.
    fn check_failures(&mut self, journal: &mut JournalWriter, anchor: Instant) -> Result<()> {
        for track in Track::ALL {
            let t = track.index();
            let run = &mut self.runs[t];
            let Some(reason) = run.capture.as_ref().and_then(|c| c.failure()) else {
                continue;
            };
            let capture = run.capture.take().expect("capture reported a failure");
            if run.since.elapsed() >= HEALTHY_AFTER {
                run.failures = 0;
            }
            run.failures += 1;
            let wait = backoff(run.failures, self.timings.first_retry);
            run.since = Instant::now();
            run.retry_at = Some(run.since + wait);
            let recorded = journal.track_down(track, ns(anchor));
            let revision = {
                let mut health = lock(&self.health);
                let state = &mut health.tracks[t];
                state.failures = run.failures;
                state.last_error = Some(reason.clone());
                state.input_channel = None;
                health.retry_at[t] = run.retry_at;
                health.track_pauses = journal.manifest().track_pauses();
                health.set_track_state(t, TrackState::Waiting)
            };
            self.health_notice.changed(true);
            self.stop(capture);
            recorded?;
            self.warn(CaptureWarning::TrackDown {
                track: ipc_track(track),
                error: reason,
                retry_in_s: wait.as_secs_f64(),
                revision,
            });
        }
        Ok(())
    }

    /// Starts the restarts whose backoff is over; `false` when the device
    /// thread is gone.
    fn retry_due(&mut self) -> bool {
        let now = Instant::now();
        for track in Track::ALL {
            let t = track.index();
            let run = &mut self.runs[t];
            if run.capture.is_some() || run.starting || run.retry_at.is_none_or(|at| at > now) {
                continue;
            }
            run.generation += 1;
            run.starting = true;
            run.retry_at = None;
            let generation = run.generation;
            {
                let mut health = lock(&self.health);
                health.set_track_state(t, TrackState::Restarting);
                health.retry_at[t] = None;
            }
            self.health_notice.changed(true);
            if self
                .ops
                .send(DeviceOp::Start { track, generation })
                .is_err()
            {
                return false;
            }
        }
        true
    }

    /// Neither track has captured for [`ALL_DOWN_LIMIT`].
    fn all_down_too_long(&self) -> bool {
        self.runs.iter().all(|r| r.capture.is_none())
            && self
                .runs
                .iter()
                .map(|r| r.since)
                .max()
                .is_some_and(|since| since.elapsed() >= ALL_DOWN_LIMIT)
    }

    /// Device rates for the disk estimate: the running capture's, else the
    /// latest one opened on the track, so a track down before or after its
    /// first audio still counts. A device reporting no rate counts at
    /// [`ESTIMATED_RATE`]: the headroom is always finite.
    fn rates(&self) -> [u32; 2] {
        self.runs.each_ref().map(|run| {
            match run.capture.as_ref().map_or(run.rate, |c| c.sample_rate()) {
                0 => ESTIMATED_RATE,
                rate => rate,
            }
        })
    }

    /// Stops `capture` on the device thread (here when it is gone).
    fn stop(&self, capture: Box<dyn CaptureSession>) {
        if let Err(mpsc::SendError(DeviceOp::Stop(capture))) =
            self.ops.send(DeviceOp::Stop(capture))
        {
            let _ = capture.stop();
        }
    }
}

/// A failed ledger write or thread spawn drops the unstarted writer here.
/// Only the running thread can take over cleanup.
struct PendingJournal(Option<JournalWriter>);

impl PendingJournal {
    fn start(mut self) -> JournalWriter {
        self.0.take().expect("new journal")
    }
}

impl Drop for PendingJournal {
    fn drop(&mut self) {
        if let Some(journal) = self.0.take()
            && let Err(error) = journal.remove_unstarted()
        {
            tracing::warn!(
                code = error.code(),
                "removing an unstarted recording journal"
            );
        }
    }
}

/// Everything the journal thread needs alongside its writer.
struct Job {
    session_id: String,
    audio_check: Option<AudioCheckChoice>,
    devices: Devices,
    audio: mpsc::Receiver<Audio>,
    commands: mpsc::Receiver<Command>,
    out: CaptureOutputs,
    info: Arc<dyn SystemInfo>,
    priority: Arc<dyn ProcessPriority>,
    status: Arc<Mutex<SessionStatus>>,
    health: Arc<Mutex<Health>>,
    ended: Arc<Mutex<Option<Ended>>>,
    timings: SessionTimings,
    #[cfg(test)]
    on_explicit_stop_drain: Option<StopDrainHook>,
}

/// Closes and deletes the journal of a start that failed.
fn abandon(journal: JournalWriter, now: u64, captures: Vec<Box<dyn CaptureSession>>) {
    for capture in captures {
        let _ = capture.stop();
    }
    let dir = journal.dir().to_owned();
    let _ = journal.finish(now, "start_failed");
    let _ = journal::remove(&dir);
}

impl Job {
    fn run(self, mut journal: JournalWriter, ready: mpsc::SyncSender<Result<()>>) {
        let Job {
            session_id,
            audio_check,
            devices,
            audio: audio_rx,
            commands: command_rx,
            out,
            info,
            priority,
            status,
            health,
            ended,
            timings,
            #[cfg(test)]
            on_explicit_stop_drain,
        } = self;
        let anchor = Instant::now();
        let _ = priority.set_current_thread(PriorityClass::Capture);
        let dropped = devices.dropped.clone();
        let (ops, ops_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let (late_stop_tx, late_stop_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let device_thread = match spawn_device_thread(
            devices,
            ops_rx,
            started_tx,
            late_stop_tx,
            priority.clone(),
            shutdown.clone(),
        ) {
            Ok(thread) => thread,
            Err(e) => {
                abandon(journal, ns(anchor), Vec::new());
                let _ = ready.send(Err(Error::io("starting capture device thread", e)));
                return;
            }
        };
        let feed = Arc::new(LiveFeed::new(10.0));
        let preview_control = Arc::new(PreviewControl::default());
        let sender = spawn_sender(
            feed.clone(),
            preview_control.clone(),
            out.clone(),
            priority.clone(),
            timings.poll,
        )
        .ok();
        let now = Instant::now();
        let pending = || TrackRun {
            capture: None,
            rate: 0,
            generation: 0,
            device: None,
            since: now,
            failures: 0,
            retry_at: None,
            starting: false,
        };
        let mut tracks = Tracks {
            audio_check,
            runs: [pending(), pending()],
            ops,
            health: health.clone(),
            health_notice: HealthNotice {
                pending: false,
                urgent: false,
                sent: now,
            },
            events: out.events.clone(),
            timings,
        };
        // The devices open on the device thread, the microphone first, while
        // this thread already journals and publishes the audio of those open.
        // Until both are, the session is not admitted: the start waits for
        // them as long as they take, nothing is supervised or announced, and
        // any failure fails the start.
        let mut ready = Some(ready);
        let mut start_error = None;
        let mut stopped_reason: Option<String> = None;
        if let Err(e) = tracks.open(Track::Mic) {
            stopped_reason = Some("start_failed".into());
            start_error = Some(e);
        }
        let mut emitted = [None; 2];
        let mut disk_checked = Instant::now();
        let mut last_announced_disk: Option<(DiskHealth, [u32; 2])> = None;
        let mut disk_warned = false;
        let mut meters_at = Instant::now();
        let mut levels = [0.0f32; 2];
        loop {
            loop {
                let started = match started_rx.try_recv() {
                    Ok(started) => started,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        // Before admission the device thread ends only by
                        // failing in a start; afterwards a restart request
                        // finds it gone.
                        if ready.is_some() && stopped_reason.is_none() {
                            stopped_reason = Some("start_failed".into());
                            start_error =
                                Some(Error::Internal("capture device thread exited".into()));
                        }
                        break;
                    }
                };
                if ready.is_some() {
                    if let Err(e) = tracks.opened(&mut journal, started)
                        && stopped_reason.is_none()
                    {
                        stopped_reason = Some("start_failed".into());
                        start_error = Some(e);
                    }
                } else if let Err(e) = tracks.started(&mut journal, started, anchor)
                    && stopped_reason.is_none()
                {
                    stopped_reason = Some(format!("journal_error: {e}"));
                }
            }
            if ready.is_some()
                && stopped_reason.is_none()
                && tracks.runs.iter().all(|run| run.capture.is_some())
                && let Some(ready) = ready.take()
                && ready.send(Ok(())).is_ok()
            {
                preview_control.admitted.store(true, Ordering::Release);
                if sender.is_none() {
                    out.events
                        .notice(CaptureNotice::Warning(CaptureWarning::PreviewUnavailable));
                }
            }
            let batch = (|| -> Result<()> {
                if stopped_reason.is_some() {
                    return Ok(());
                }
                // Bound each drain so commands cannot starve under continuous input.
                for _ in 0..AUDIO_QUEUE {
                    let Ok(audio) = audio_rx.try_recv() else {
                        break;
                    };
                    levels[audio.track.index()] =
                        levels[audio.track.index()].max(audio.chunk.level_peak);
                    append(&mut journal, anchor, audio, &tracks.runs, None)?;
                }
                if collect_dropped(&mut journal, &dropped, &health) {
                    tracks.health_notice.changed(false);
                }
                journal.flush_due()?;
                publish(&mut journal, &feed, &mut emitted, &*out.events);
                Ok(())
            })();
            if let Err(e) = batch {
                stopped_reason = Some(format!("journal_error: {e}"));
                start_error = ready.is_some().then_some(e);
            }
            // Supervision begins with admission: a first start is neither
            // restarted nor limited in time.
            if stopped_reason.is_none() && ready.is_none() {
                if let Err(e) = tracks.check_failures(&mut journal, anchor) {
                    stopped_reason = Some(format!("journal_error: {e}"));
                } else if !tracks.retry_due() || tracks.all_down_too_long() {
                    stopped_reason = Some("capture_device_unavailable".into());
                }
            }
            if stopped_reason.is_none() && disk_checked.elapsed() >= timings.disk_check {
                disk_checked = Instant::now();
                let rates = tracks.rates();
                match info.free_disk_bytes(journal.dir()) {
                    Ok(free) => {
                        let guard = DiskGuard::default();
                        let disk = guard.check(free, journal_bytes_per_second(&rates));
                        let measured = DiskHealth {
                            free_bytes: disk.free_bytes,
                            headroom_s: disk.headroom_s,
                            level: disk.level,
                        };
                        lock(&health).disk = Some(measured);
                        if let Some(urgent) =
                            should_notify_disk_change(last_announced_disk, measured, rates)
                        {
                            last_announced_disk = Some((measured, rates));
                            tracks.health_notice.changed(urgent);
                        }
                        match disk.level {
                            DiskLevel::Low => stopped_reason = Some("disk_low".into()),
                            // Warned once the session is admitted.
                            DiskLevel::Warning if !disk_warned && ready.is_none() => {
                                disk_warned = true;
                                out.events.notice(CaptureNotice::Warning(
                                    CaptureWarning::DiskLow {
                                        free_bytes: disk.free_bytes,
                                        headroom_s: disk.headroom_s,
                                        stop_below_bytes: guard.min_free_bytes,
                                        stop_below_s: guard.min_headroom_s,
                                    },
                                ));
                            }
                            DiskLevel::Warning => {}
                            DiskLevel::Ok => disk_warned = false,
                        }
                    }
                    Err(_) => stopped_reason = Some("disk_check_failed".into()),
                }
            }
            if stopped_reason.is_none() && ready.is_none() {
                tracks.send_health();
            }
            if meters_at.elapsed() >= Duration::from_millis(100) {
                if ready.is_none() {
                    out.events.notice(CaptureNotice::Meters {
                        me_dbfs: dbfs(levels[0]),
                        others_dbfs: dbfs(levels[1]),
                    });
                }
                levels = [0.0; 2];
                meters_at = Instant::now();
            }
            report(&status, &journal, ns(anchor));
            let command = match command_rx.recv_timeout(timings.poll) {
                Ok(c) => Some(c),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if stopped_reason.is_none() {
                        stopped_reason = Some("owner_gone".into());
                    }
                    None
                }
            };
            let explicit_stop = command.as_ref().is_some_and(|c| matches!(c.op, Op::Stop));
            // Latch the monotonic cutoff and publish shutdown as soon as Stop
            // is accepted so neither drain admits post-stop audio and queued
            // restarts are skipped even while the first drain writes to disk.
            let stop_cutoff = explicit_stop.then(|| ns(anchor));
            if explicit_stop {
                shutdown.store(true, Ordering::Release);
            }
            if command.is_some() && stopped_reason.is_none() {
                #[cfg(test)]
                if explicit_stop && let Some(hook) = on_explicit_stop_drain.as_ref() {
                    hook();
                }
                for _ in 0..AUDIO_QUEUE {
                    let Ok(audio) = audio_rx.try_recv() else {
                        break;
                    };
                    if let Err(error) =
                        append(&mut journal, anchor, audio, &tracks.runs, stop_cutoff)
                    {
                        stopped_reason = Some(format!("journal_error: {error}"));
                        break;
                    }
                }
            }
            if stopped_reason.is_some() || explicit_stop {
                let stop_ns = stop_cutoff.unwrap_or_else(|| ns(anchor));
                shutdown.store(true, Ordering::Release);
                let mut reason = stopped_reason.clone().unwrap_or_else(|| "user".into());
                if let Some(ready) = ready.take() {
                    // The start failed before the session was admitted, so
                    // nothing of it is kept: the captures already open stop
                    // and the journal is gone before the start returns. The
                    // start never waits for a device still opening: once
                    // this thread lets go of the device thread, that start
                    // finds nobody to take its capture and stops it.
                    let error = start_error.take().unwrap_or_else(|| {
                        Error::Internal(format!("capture start failed ({reason})"))
                    });
                    let Tracks { runs, ops, .. } = tracks;
                    abandon(
                        journal,
                        stop_ns,
                        runs.into_iter().filter_map(|run| run.capture).collect(),
                    );
                    preview_control.stop.store(true, Ordering::Release);
                    feed.close();
                    if let Some(sender) = sender {
                        let _ = sender.join();
                    }
                    let _ = ready.send(Err(error));
                    drop(ops);
                    drop(started_rx);
                    let _ = device_thread.join();
                    return;
                }
                // Recorded and answered before any device is stopped or the
                // device thread joined: a restart can be blocked in device
                // initialisation for long, and a request (sent under the
                // daemon's session mutex) must not wait for it. A request
                // arriving later learns why the session is gone.
                *lock(&ended) = Some(Ended {
                    reason: reason.clone(),
                    stopped: None,
                });
                let stop_reply = command.and_then(|c| match c.op {
                    Op::Stop => Some(c.reply),
                    // Raced a stop of its own: never acknowledged.
                    _ => {
                        let _ = c.reply.send(Err(not_applied(&session_id, &reason)));
                        None
                    }
                });
                // Admission closes: queued requests are refused and later
                // sends fail at once. A queued stop gets no reply: it reads
                // the closed journal from `ended` once this thread exits.
                for queued in command_rx.try_iter() {
                    if !matches!(queued.op, Op::Stop) {
                        let _ = queued.reply.send(Err(not_applied(&session_id, &reason)));
                    }
                }
                drop(command_rx);
                let Tracks { mut runs, ops, .. } = tracks;
                let mut incomplete = false;
                let mut finish = |track: Track, capture: Box<dyn CaptureSession>| {
                    if let Err(error) = capture.stop() {
                        tracing::warn!(?track, code = error.code(), "finishing recording track");
                        incomplete = true;
                    }
                };
                for track in Track::ALL {
                    if let Some(capture) = runs[track.index()].capture.take() {
                        finish(track, capture);
                    }
                }
                // No restart outlives the session.
                drop(ops);
                let _ = device_thread.join();
                for started in started_rx.try_iter() {
                    if let Ok((capture, _)) = started.result {
                        finish(started.track, capture);
                    }
                }
                for (track, error) in late_stop_rx.try_iter() {
                    tracing::warn!(?track, code = error.code(), "finishing recording track");
                    incomplete = true;
                }
                incomplete |= collect_dropped(&mut journal, &dropped, &health);
                let result = (|| -> Result<StoppedSession> {
                    // Leave room to close the journal when writing audio failed.
                    if reason != "disk_low" && !reason.starts_with("journal_error:") {
                        while let Ok(audio) = audio_rx.try_recv() {
                            if let Err(error) =
                                append(&mut journal, anchor, audio, &runs, Some(stop_ns))
                            {
                                stopped_reason
                                    .get_or_insert_with(|| format!("journal_error: {error}"));
                                break;
                            }
                        }
                    }
                    if incomplete && stopped_reason.is_none() {
                        stopped_reason = Some("capture_incomplete".into());
                    }
                    if let Some(stop) = &stopped_reason {
                        reason.clone_from(stop);
                    }
                    report(&status, &journal, stop_ns);
                    let dir = journal.dir().to_path_buf();
                    let id = journal.manifest().session_id.clone();
                    journal.finish_with(stop_ns, &reason, |journal| {
                        publish(journal, &feed, &mut emitted, &*out.events);
                    })?;
                    Ok(StoppedSession {
                        session_id: id,
                        journal_dir: dir,
                    })
                })();
                *lock(&ended) = Some(Ended {
                    reason,
                    stopped: result.as_ref().ok().cloned(),
                });
                if let Some(reply) = stop_reply {
                    let _ = reply.send(result.map(Reply::Stopped));
                }
                if let Some(reason) = stopped_reason {
                    out.events.notice(CaptureNotice::Stopped { reason });
                }
                preview_control.stop.store(true, Ordering::Release);
                feed.close();
                if let Some(sender) = sender {
                    let _ = sender.join();
                }
                break;
            }
            if let Some(c) = command {
                let result = (|| -> Result<Reply> {
                    let now = ns(anchor);
                    let at = journal.recording_s(now);
                    match c.op {
                        // Reported before the reply: the daemon reads the status
                        // right after it to start or stop the meeting readers.
                        Op::Pause => {
                            journal.pause(now)?;
                            report(&status, &journal, now);
                        }
                        Op::Resume => {
                            journal.resume(now)?;
                            report(&status, &journal, now);
                        }
                        Op::Language(language) => {
                            journal.set_language(now, &language)?;
                            lock(&status).language = Some(language);
                            publish(&mut journal, &feed, &mut emitted, &*out.events);
                            return Ok(Reply::At(at));
                        }
                        Op::Bookmark(label) => {
                            journal.bookmark(now, label)?;
                            return Ok(Reply::At(at));
                        }
                        Op::Note(text) => {
                            journal.note(now, &text)?;
                            return Ok(Reply::At(at));
                        }
                        Op::Tags(tags) => {
                            let written = tags.iter().try_for_each(|tag| journal.add_tag(tag));
                            // The status shows what the journal holds, also
                            // after a write failed partway.
                            lock(&status).tags.clone_from(&journal.manifest().meta.tags);
                            written?;
                        }
                        Op::RemoveTags(tags) => {
                            let written = tags.iter().try_for_each(|tag| journal.remove_tag(tag));
                            lock(&status).tags.clone_from(&journal.manifest().meta.tags);
                            written?;
                        }
                        Op::MeetingAppSeen => journal.mark_meeting_app_seen()?,
                        Op::Participant(person_ref, name, confirm) => {
                            journal.set_participant(&person_ref, &name, confirm)?;
                            lock(&status).participants = journal
                                .manifest()
                                .participants
                                .iter()
                                .filter(|participant| !participant.removed)
                                .map(|participant| participant.person_ref.clone())
                                .collect();
                        }
                        Op::Cutoff => {
                            let cutoff = journal.rotate()?;
                            publish(&mut journal, &feed, &mut emitted, &*out.events);
                            let mut chunks = std::collections::BTreeMap::new();
                            for track in Track::ALL {
                                if let Some(seq) = cutoff.get(track) {
                                    chunks.insert(ipc_track(track), seq);
                                }
                            }
                            return Ok(Reply::Cutoff(ChunkCutoff {
                                chunks,
                                recording_s: at,
                            }));
                        }
                        Op::Stop => unreachable!("handled above"),
                    }
                    publish(&mut journal, &feed, &mut emitted, &*out.events);
                    Ok(Reply::Done)
                })();
                let _ = c.reply.send(result);
            }
        }
    }
}

use broscribe_core::lock;

/// Publishes the journal's recording state and time to the session status.
fn report(status: &Mutex<SessionStatus>, journal: &JournalWriter, now: u64) {
    let mut s = lock(status);
    s.elapsed_s = journal.recording_s(now);
    s.status = if journal.is_paused() {
        RecordingStatus::Paused
    } else {
        RecordingStatus::Recording
    };
}

fn ns(anchor: Instant) -> u64 {
    anchor.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}
fn ipc_track(track: Track) -> broscribe_ipc::Track {
    match track {
        Track::Mic => broscribe_ipc::Track::Mic,
        Track::System => broscribe_ipc::Track::System,
    }
}
fn dbfs(level: f32) -> f32 {
    if level > 0.0 {
        (20.0 * level.log10()).max(-120.0)
    } else {
        -120.0
    }
}

// Read once more after every producer has stopped. A full delivery queue
// can lose samples during the final drain, after the last health update.
fn collect_dropped(
    journal: &mut JournalWriter,
    dropped: &[AtomicU64; 2],
    health: &Mutex<Health>,
) -> bool {
    let mut changed = false;
    for track in Track::ALL {
        let lost = dropped[track.index()].swap(0, Ordering::Relaxed);
        if lost > 0 {
            journal.add_dropped(track, lost);
            lock(health).tracks[track.index()].dropped_frames =
                journal.manifest().track(track).dropped_frames;
            changed = true;
        }
    }
    changed
}

fn sink(
    track: Track,
    generation: u32,
    tx: &mpsc::SyncSender<Audio>,
    dropped: &Arc<[AtomicU64; 2]>,
) -> MicSink {
    let tx = tx.clone();
    let dropped = dropped.clone();
    Box::new(move |chunk| {
        let n = chunk.samples_mono_f32.len();
        if tx
            .try_send(Audio {
                track,
                generation,
                chunk,
                at: Instant::now(),
            })
            .is_err()
        {
            dropped[track.index()].fetch_add(n as u64, Ordering::Relaxed);
        }
    })
}

fn append(
    writer: &mut JournalWriter,
    anchor: Instant,
    audio: Audio,
    runs: &[TrackRun],
    stop_ns: Option<u64>,
) -> Result<()> {
    let at = audio.chunk.host_time.unwrap_or_else(|| {
        audio
            .at
            .checked_sub(Duration::from_secs_f64(
                audio.chunk.samples_mono_f32.len() as f64
                    / f64::from(audio.chunk.sample_rate.max(1)),
            ))
            .unwrap_or(anchor)
    });
    let host = at
        .saturating_duration_since(anchor)
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64;
    let rate = audio.chunk.sample_rate;
    let frame_at = |ns: u64, len: usize| {
        ((u128::from(ns.saturating_sub(host)) * u128::from(rate)).div_ceil(1_000_000_000))
            .min(len as u128) as usize
    };
    let samples = match stop_ns {
        Some(stop) => {
            if host >= stop {
                return Ok(());
            }
            let end = frame_at(stop, audio.chunk.samples_mono_f32.len());
            if end == 0 {
                return Ok(());
            }
            &audio.chunk.samples_mono_f32[..end]
        }
        None => audio.chunk.samples_mono_f32.as_slice(),
    };
    let changed = writer.segment(audio.track).is_none_or(|s| {
        s.generation != audio.generation || s.sample_rate != audio.chunk.sample_rate
    });
    if changed {
        let device = runs
            .get(audio.track.index())
            .and_then(|run| run.device.as_ref())
            .filter(|(generation, _)| *generation == audio.generation)
            .map(|(_, device)| device);
        writer.begin_segment_with_device(
            audio.track,
            audio.generation,
            device.and_then(|d| d.name.clone()),
            device.and_then(|d| d.id.clone()),
            audio.chunk.sample_rate,
            host,
        )?;
    }
    // A callback can arrive after resume even though its samples were captured
    // during the pause. Use capture time, not worker arrival time, to exclude it.
    let mut offset = 0;
    let start = writer.manifest().pauses_before(host);
    for index in start..writer.manifest().pauses.len() {
        let pause = writer.manifest().pauses[index];
        let before = frame_at(pause.from_ns, samples.len());
        if before >= samples.len() {
            break;
        }
        if before > offset {
            writer.append_unpaused(
                audio.track,
                host + journal::frames_to_ns(offset as u64, rate),
                &samples[offset..before],
            )?;
        }
        offset = pause
            .to_ns
            .map_or(samples.len(), |end| frame_at(end, samples.len()))
            .max(offset);
        if offset == samples.len() {
            break;
        }
    }
    if offset < samples.len() {
        writer.append_unpaused(
            audio.track,
            host + journal::frames_to_ns(offset as u64, rate),
            &samples[offset..],
        )?;
    }
    Ok(())
}

/// Hands newly closed chunks to the preview, from the samples the writer
/// kept when it can, else read back from their files.
fn publish(
    writer: &mut JournalWriter,
    feed: &LiveFeed,
    emitted: &mut [Option<u64>; 2],
    events: &dyn CaptureEvents,
) {
    for track in Track::ALL {
        let t = track.index();
        loop {
            let journal = writer.manifest().track(track);
            let next = journal
                .chunks
                .partition_point(|chunk| emitted[t].is_some_and(|seq| chunk.seq <= seq));
            let Some(chunk) = journal
                .chunks
                .get(next)
                .filter(|chunk| chunk.frames.is_some())
                .cloned()
            else {
                break;
            };
            let rate = journal
                .segments
                .iter()
                .find(|s| s.index == chunk.segment)
                .map(|s| s.sample_rate)
                .ok_or_else(|| Error::Internal("chunk has no segment".into()));
            emitted[t] = Some(chunk.seq);
            match rate.and_then(|sample_rate| {
                let samples = match writer.take_closed_audio(track, chunk.seq) {
                    Some(samples) => samples,
                    None => journal::read_chunk(writer.dir(), track, &chunk)?,
                };
                Ok(LiveAudio {
                    track,
                    start_s: writer.recording_s(chunk.host_start_ns),
                    sample_rate,
                    samples,
                })
            }) {
                Ok(audio) => feed.push(audio),
                Err(error) => {
                    tracing::warn!(code = error.code(), "reading a chunk for live preview");
                    events.notice(CaptureNotice::Warning(CaptureWarning::PreviewUnavailable));
                }
            }
        }
    }
}

/// One shared allocation controls shutdown and the startup notice fence.
#[derive(Default)]
struct PreviewControl {
    stop: AtomicBool,
    admitted: AtomicBool,
}

fn spawn_sender(
    feed: Arc<LiveFeed>,
    control: Arc<PreviewControl>,
    out: CaptureOutputs,
    priority: Arc<dyn ProcessPriority>,
    poll: Duration,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("capture-preview".into())
        .spawn(move || {
            let _ = priority.set_current_thread(PriorityClass::Utility);
            // One resampler per track, rebuilt only when its device rate changes.
            let mut resamplers: [Option<(u32, Resampler)>; 2] = [None, None];
            // Same drop-range coalescing as LiveFeed, at most one per track.
            // Failed starts discard these; successful starts disclose them.
            let mut pending_gaps: [Option<(f64, f64)>; 2] = [None; 2];
            loop {
                if control.admitted.load(Ordering::Acquire) {
                    for track in Track::ALL {
                        if let Some((from_s, to_s)) = pending_gaps[track.index()].take() {
                            out.events.notice(CaptureNotice::PreviewGap {
                                track: ipc_track(track),
                                from_s,
                                to_s,
                            });
                        }
                    }
                }
                match feed.pop_timeout(poll) {
                    Some(LiveItem::Audio(audio)) => {
                        let rate = audio.sample_rate;
                        let (_, resampler) = match &mut resamplers[audio.track.index()] {
                            Some(pair) if pair.0 == rate => pair,
                            slot => {
                                slot.insert((rate, Resampler::new(f64::from(rate), PREVIEW_RATE)))
                            }
                        };
                        // Each chunk resampled whole, as the live clock assumes.
                        let mut samples = Vec::new();
                        resampler.process(&audio.samples, &mut samples);
                        out.live.push(LiveFrame {
                            track: ipc_track(audio.track),
                            start_sample: crate::anchors::live_start_sample(audio.start_s),
                            samples,
                        });
                    }
                    Some(LiveItem::Gap {
                        track,
                        from_s,
                        to_s,
                    }) => {
                        let gap = &mut pending_gaps[track.index()];
                        *gap = Some(match *gap {
                            Some((from, to)) => (from.min(from_s), to.max(to_s)),
                            None => (from_s, to_s),
                        });
                    }
                    None if control.stop.load(Ordering::Acquire) => break,
                    None => {}
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_ipc::{
        DaemonState, Event, IndexState, JobsState, LiveSink, PROTOCOL_VERSION, PreviewState,
        RecordingState, RequestId, Response, ServerMessage,
    };
    use broscribe_platform::AudioDevice;
    use broscribe_platform::fakes::{FakeCapture, FakeMicCapture, FakeSystemInfo};
    use broscribe_platform::priority::FakeProcessPriority;
    use std::sync::Condvar;
    use std::sync::atomic::AtomicUsize;

    fn fast_timings() -> SessionTimings {
        SessionTimings {
            disk_check: Duration::from_millis(15),
            first_retry: Duration::from_millis(20),
            health_every: Duration::from_millis(15),
            manifest_delay: Duration::from_millis(15),
            poll: Duration::from_millis(5),
        }
    }

    /// Disk checks after the start-up one take just over the check interval,
    /// so the writer checks the disk on every loop, before refreshing status.
    #[derive(Default)]
    struct SlowDisk(AtomicUsize);
    impl SystemInfo for SlowDisk {
        fn chip(&self) -> String {
            String::new()
        }
        fn memory_bytes(&self) -> u64 {
            0
        }
        fn free_disk_bytes(&self, path: &Path) -> broscribe_platform::Result<u64> {
            if self.0.fetch_add(1, Ordering::AcqRel) > 0 {
                thread::sleep(Duration::from_millis(25));
            }
            FakeSystemInfo::default().free_disk_bytes(path)
        }
        fn cpu_cores(&self) -> usize {
            1
        }
    }

    #[derive(Default)]
    struct Quiet(Mutex<Vec<CaptureNotice>>);
    impl LiveSink for Quiet {
        fn push(&self, _: LiveFrame) {}
    }
    impl CaptureEvents for Quiet {
        fn notice(&self, notice: CaptureNotice) {
            if !matches!(notice, CaptureNotice::Meters { .. }) {
                lock(&self.0).push(notice);
            }
        }
    }

    fn config(root: &Path, mic_device: Option<&str>) -> SessionConfig {
        SessionConfig {
            session_id: "synthetic-session".into(),
            journal_root: root.into(),
            library_root: root.canonicalize().unwrap(),
            started_at: chrono::Utc::now().fixed_offset(),
            title: None,
            app: None,
            language: None,
            setup: None,
            tags: Vec::new(),
            title_detected: false,
            audio_check: None,
            in_person_setup: None,
            audio: AudioConfig {
                pinned_mic: mic_device.map(str::to_owned),
                ..Default::default()
            },
        }
    }

    fn start(
        root: &Path,
        mic: Arc<FakeMicCapture>,
        info: Arc<dyn SystemInfo>,
        mic_device: Option<&str>,
    ) -> Box<dyn SessionHandle> {
        let quiet = Arc::new(Quiet::default());
        Recorder::new(
            mic,
            Arc::new(FakeCapture::new(16_000, vec![0.0; 160])),
            info,
            Arc::new(FakeProcessPriority::default()),
        )
        .with_timings(fast_timings())
        .start(
            config(root, mic_device),
            CaptureOutputs {
                live: quiet.clone(),
                events: quiet,
            },
        )
        .unwrap()
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn unreadable_preview_chunk_warns_and_later_audio_still_reaches_preview() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = JournalWriter::create(
            root.path(),
            "synthetic-session",
            SessionMeta::default(),
            0.1,
            1,
        )
        .unwrap();
        writer.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        writer.append(Track::Mic, 0, &[0.25; 20]).unwrap();
        std::fs::remove_file(journal::chunk_path(writer.dir(), Track::Mic, 0)).unwrap();

        let feed = LiveFeed::new(1.0);
        let events = Quiet::default();
        let mut emitted = [None; 2];
        publish(&mut writer, &feed, &mut emitted, &events);
        publish(&mut writer, &feed, &mut emitted, &events);
        assert!(matches!(
            lock(&events.0).as_slice(),
            [CaptureNotice::Warning(CaptureWarning::PreviewUnavailable)]
        ));
        assert!(matches!(
            feed.pop_timeout(Duration::ZERO),
            Some(LiveItem::Audio(audio)) if audio.start_s == 0.1
        ));
    }

    #[test]
    fn failed_ledger_write_leaves_no_recoverable_start() {
        let root = tempfile::tempdir().unwrap();
        let obstacle = root.path().join(broscribe_core::ledger::JOURNAL_DIR);
        std::fs::write(&obstacle, b"unrelated").unwrap();
        let quiet = Arc::new(Quiet::default());
        let recorder = Recorder::new(
            Arc::new(FakeMicCapture::new(16_000)),
            Arc::new(FakeCapture::new(16_000, vec![0.0; 160])),
            Arc::new(FakeSystemInfo::default()),
            Arc::new(FakeProcessPriority::default()),
        );
        let cfg = config(root.path(), None);
        let result = recorder.start_session(
            cfg.clone(),
            CaptureOutputs {
                live: quiet.clone(),
                events: quiet,
            },
        );
        assert!(result.is_err());
        assert!(!root.path().join(&cfg.session_id).exists());
        assert!(
            recorder
                .recover_orphans(root.path(), &cfg.library_root)
                .unwrap()
                .recovered
                .is_empty()
        );
        assert_eq!(std::fs::read(obstacle).unwrap(), b"unrelated");
    }

    #[test]
    fn delayed_callbacks_keep_only_samples_captured_outside_the_pause() {
        let root = tempfile::tempdir().unwrap();
        let mut writer =
            JournalWriter::create(root.path(), "s1", SessionMeta::default(), 5.0, 1).unwrap();
        let anchor = Instant::now();
        let deliver = |writer: &mut JournalWriter, start_ms, value| {
            let mut chunk = MicChunk::new(vec![value; 20], 1000);
            chunk.host_time = Some(anchor + Duration::from_millis(start_ms));
            let audio = Audio {
                track: Track::Mic,
                generation: 0,
                chunk,
                at: anchor + Duration::from_millis(2100),
            };
            append(writer, anchor, audio, &[], None).unwrap();
        };
        deliver(&mut writer, 950, 0.05);
        writer.pause(1_000_000_000).unwrap();
        deliver(&mut writer, 970, 0.1);
        deliver(&mut writer, 990, 0.2);
        deliver(&mut writer, 1010, 0.3);
        assert!(writer.is_paused());
        assert!(!writer.append(Track::Mic, 1_030_000_000, &[0.4]).unwrap());
        writer.resume(2_000_000_000).unwrap();
        deliver(&mut writer, 1990, 0.5);
        // A single late callback straddles a pause shorter than device jitter.
        writer.pause(2_020_000_000).unwrap();
        writer.resume(2_021_000_000).unwrap();
        deliver(&mut writer, 2010, 0.6);
        let dir = writer.dir().to_owned();
        let manifest = writer.finish(2_100_000_000, "user").unwrap();
        let chunks = &manifest.mic.chunks;
        assert_eq!(
            chunks
                .iter()
                .map(|c| (c.host_start_ns, c.after_gap))
                .collect::<Vec<_>>(),
            [
                (950_000_000, false),
                (970_000_000, false),
                (2_000_000_000, true),
                (2_010_000_000, false),
                (2_021_000_000, true),
            ]
        );
        assert_eq!(
            journal::read_chunk(&dir, Track::Mic, &chunks[1]).unwrap(),
            [vec![0.1; 20], vec![0.2; 10]].concat()
        );
        assert_eq!(
            journal::read_chunk(&dir, Track::Mic, &chunks[2]).unwrap(),
            [0.5; 10]
        );
        assert_eq!(
            journal::read_chunk(&dir, Track::Mic, &chunks[3]).unwrap(),
            [0.6; 10]
        );
        assert_eq!(
            journal::read_chunk(&dir, Track::Mic, &chunks[4]).unwrap(),
            [0.6; 9]
        );
    }

    #[test]
    fn pause_and_resume_report_status_before_replying() {
        let root = tempfile::tempdir().unwrap();
        let disk = Arc::new(SlowDisk::default());
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let mut session = start(root.path(), mic, disk.clone(), None);
        // Once the writer is in a slow disk check, every reply is followed by
        // another one before the loop would refresh the status.
        wait_until("a disk check", || disk.0.load(Ordering::Acquire) >= 2);
        session.pause().unwrap();
        let paused = session.status();
        assert_eq!(paused.status, RecordingStatus::Paused);
        assert!(paused.elapsed_s >= 0.02, "{}", paused.elapsed_s);
        session.resume().unwrap();
        assert_eq!(session.status().status, RecordingStatus::Recording);
        session.stop().unwrap();
    }

    #[test]
    fn record_tags_are_removed_case_insensitively() {
        let root = tempfile::tempdir().unwrap();
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let info = Arc::new(FakeSystemInfo::default());
        let mut session = start(root.path(), mic, info, None);
        session
            .add_tags(&["Alpha".to_owned(), "beta".to_owned()])
            .unwrap();
        assert_eq!(session.status().tags, ["Alpha", "beta"]);
        session.remove_tags(&[" ALPHA ".to_owned()]).unwrap();
        assert_eq!(
            session.status().tags,
            ["beta"],
            "snapshots carry current tags"
        );
        let stopped = session.stop().unwrap();
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.meta.tags, ["beta"]);
    }

    #[test]
    fn meeting_channel_survives_reopen_but_calibration_requires_one_route() {
        use broscribe_platform::{InputChannel, MicOptions};

        // Same requested default, possibly a different device or format on
        // restart. Every open emits audio before reporting the new route.
        struct Reconnect(AtomicBool, &'static str, usize);
        impl MicCapture for Reconnect {
            fn devices(&self) -> Result<Vec<AudioDevice>> {
                Ok(vec![])
            }
            fn start(&self, _: Option<&str>, _: MicSink) -> Result<Box<dyn CaptureSession>> {
                panic!("recorder did not supply the channel preferences")
            }
            fn start_with_options(
                &self,
                device: Option<&str>,
                sink: MicSink,
                options: MicOptions,
            ) -> Result<Box<dyn CaptureSession>> {
                let mut mic = FakeMicCapture::new(16_000);
                mic.channel_gains = vec![-1.0, 1.0];
                if self.0.swap(false, Ordering::SeqCst) {
                    mic.failure = Some("synthetic reconnect".into());
                } else {
                    mic.devices[0].id = self.1.into();
                    mic.channel_gains.truncate(self.2);
                }
                mic.start_with_options(device, sink, options)
            }
        }

        let second = 2.try_into().unwrap();
        let selected = InputChannel::Selected(second);
        let fallback = InputChannel::Unavailable {
            requested: second,
            available: 1,
        };
        for (next, width, expected, echo) in [
            ("fake-mic", 2, selected, Some("none")),
            ("fake-mic", 1, fallback, None),
            ("other", 2, selected, None),
            ("third", 2, InputChannel::Average, None),
        ] {
            let root = tempfile::tempdir().unwrap();
            let mut cfg = config(root.path(), None);
            cfg.audio.mic_channels = [("fake-mic".into(), second), ("other".into(), second)].into();
            cfg.audio_check = Some(AudioCheckChoice {
                saved_order: 0,
                input_uid: "fake-mic".into(),
                input_channel: Some(second),
                output_uid: "speakers".into(),
                output_data_source: None,
                echo_handling: "none".into(),
            });
            let quiet = Arc::new(Quiet::default());
            let session = Recorder::new(
                Arc::new(Reconnect(AtomicBool::new(true), next, width)),
                Arc::new(FakeCapture::new(16_000, vec![0.25; 160])),
                Arc::new(FakeSystemInfo::default()),
                Arc::new(FakeProcessPriority::default()),
            )
            .with_timings(fast_timings())
            .start(
                cfg,
                CaptureOutputs {
                    live: quiet.clone(),
                    events: quiet,
                },
            )
            .unwrap();
            wait_until("microphone reopened", || {
                let state = &session.health().tracks[0];
                state.revision > 0 && state.state == TrackState::Capturing
            });
            let health = session.health();
            assert_eq!(health.tracks[0].input_channel, Some(expected));
            assert_eq!(health.tracks[1].input_channel, None);
            let dir = session.stop().unwrap().journal_dir;
            let manifest = journal::load_manifest(&dir).unwrap();
            assert_eq!(manifest.meta.echo_handling.as_deref(), echo);
            let mic = journal::read_chunk(&dir, Track::Mic, &manifest.mic.chunks[0]).unwrap();
            assert!(
                mic.iter().any(|&s| s > 0.45),
                "opposite inputs must not cancel"
            );
            let system =
                journal::read_chunk(&dir, Track::System, &manifest.system.chunks[0]).unwrap();
            assert_eq!(system, vec![0.25; 160]);
        }
    }

    /// The journal names the microphone actually opened, and keeps the pin
    /// even when it was not connected.
    #[test]
    fn record_uses_the_pinned_mic_only_while_connected() {
        for (pinned, opened, name) in [
            (Some("fake-mic"), Some("fake-mic"), Some("Fake microphone")),
            (Some("unplugged-mic"), None, None),
            (None, None, None),
        ] {
            let root = tempfile::tempdir().unwrap();
            let mic = Arc::new(FakeMicCapture::new(16_000));
            let info = Arc::new(FakeSystemInfo::default());
            let session = start(root.path(), mic.clone(), info, pinned);
            let stopped = session.stop().unwrap();
            assert_eq!(
                *mic.started.lock().unwrap(),
                [opened.map(str::to_owned)],
                "pinned {pinned:?}"
            );
            let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
            assert_eq!(manifest.meta.pinned_mic.as_deref(), pinned);
            let segment = &manifest.mic.segments[0];
            assert_eq!(segment.device_id.as_deref(), opened, "pinned {pinned:?}");
            assert_eq!(segment.device.as_deref(), name, "pinned {pinned:?}");
        }
    }

    /// v0.6.0 offered cpal's PipeWire stand-ins as microphones. A pin on the
    /// output monitor still opens it, and one on the default input still means
    /// the default, whether or not PipeWire says which device that is.
    #[test]
    fn a_pin_on_a_pipewire_stand_in_keeps_its_source() {
        use broscribe_platform::devices::{default_device_id, lists_device};
        let ids = [
            "pipewire:sink_default",
            "pipewire:input_default",
            "pipewire:usb-mic",
        ]
        .map(String::from);
        for (node, default_pin) in [
            (Some("usb-mic"), None),
            (None, Some("pipewire:input_default")),
        ] {
            let default = default_device_id(&ids, node, Some(ids[1].clone()));
            let mut mic = FakeMicCapture::new(16_000);
            mic.devices = ids
                .iter()
                .map(|id| (id, default.as_ref() == Some(id)))
                .filter(|(id, is_default)| lists_device(id, *is_default))
                .map(|(id, is_default)| AudioDevice {
                    id: id.clone(),
                    name: id.clone(),
                    is_default,
                    input_channels: None,
                    sample_rates: vec![48_000],
                })
                .collect();
            let monitor = pinned_input(&mic, Some("pipewire:sink_default")).unwrap();
            assert!(!monitor.is_default);
            let opened = pinned_input(&mic, Some("pipewire:input_default")).map(|d| d.id);
            assert_eq!(opened.as_deref(), default_pin);
        }
    }

    struct PartlyListedMic {
        inner: Arc<FakeMicCapture>,
        all_bad: bool,
    }
    impl MicCapture for PartlyListedMic {
        fn devices(&self) -> Result<Vec<AudioDevice>> {
            broscribe_platform::devices::collect_devices(
                "microphones",
                std::iter::once(Err(Error::Internal("unreadable synthetic device".into()))).chain(
                    self.inner
                        .devices()?
                        .into_iter()
                        .filter(|_| !self.all_bad)
                        .map(|device| Ok(Some(device))),
                ),
                |result| result,
            )
        }

        fn start(&self, device: Option<&str>, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
            self.inner.start(device, sink)
        }
    }

    #[test]
    fn an_unreadable_neighbor_does_not_make_recording_open_the_default_instead_of_the_pin() {
        for all_bad in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let inner = Arc::new(FakeMicCapture::new(16_000));
            let mic = Arc::new(PartlyListedMic {
                inner: inner.clone(),
                all_bad,
            });
            let opened = (!all_bad).then_some("fake-mic");
            assert_eq!(
                pinned_input(mic.as_ref(), Some("fake-mic"))
                    .as_ref()
                    .map(|device| device.id.as_str()),
                opened
            );
            let quiet = Arc::new(Quiet::default());
            let session = Recorder::new(
                mic,
                Arc::new(FakeCapture::new(16_000, vec![0.0; 160])),
                Arc::new(FakeSystemInfo::default()),
                Arc::new(FakeProcessPriority::default()),
            )
            .start(
                config(root.path(), Some("fake-mic")),
                CaptureOutputs {
                    live: quiet.clone(),
                    events: quiet,
                },
            )
            .unwrap();
            let stopped = session.stop().unwrap();
            assert_eq!(*inner.started.lock().unwrap(), [opened.map(str::to_owned)]);
            let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
            assert_eq!(manifest.meta.pinned_mic.as_deref(), Some("fake-mic"));
            assert_eq!(manifest.mic.segments[0].device_id.as_deref(), opened);
        }
    }

    type FlakyHook = Box<dyn FnMut(&Flaky) + Send>;

    /// A source whose current session can be failed and whose next starts
    /// can be refused, like a device lost mid-meeting.
    #[derive(Default)]
    struct Flaky {
        sink: Mutex<Option<MicSink>>,
        /// Counter of the current session.
        epoch: AtomicUsize,
        failed: AtomicBool,
        refuse: AtomicUsize,
        restart_held: Mutex<bool>,
        in_restart_wait: AtomicBool,
        final_packets: AtomicUsize,
        fail_stop: AtomicBool,
        restart_ready: Condvar,
        on_open_late: Mutex<Option<FlakyHook>>,
        on_stop: Mutex<Option<FlakyHook>>,
    }
    struct FlakySession(Arc<Flaky>, usize, Instant);
    struct RestartHold(Arc<Flaky>);
    impl Drop for RestartHold {
        fn drop(&mut self) {
            *lock(&self.0.restart_held) = false;
            self.0.restart_ready.notify_all();
        }
    }
    impl Flaky {
        fn hold_restarts(self: &Arc<Self>) -> RestartHold {
            self.in_restart_wait.store(false, Ordering::Release);
            *lock(&self.restart_held) = true;
            RestartHold(self.clone())
        }
        fn push_at(&self, at: Instant, samples: Vec<f32>) {
            if let Some(sink) = lock(&self.sink).as_mut() {
                let mut chunk = MicChunk::new(samples, 16_000);
                chunk.host_time = Some(at);
                sink(chunk);
            }
        }
        fn push(&self, samples: Vec<f32>) {
            let dur = Duration::from_secs_f64(samples.len() as f64 / 16_000.0);
            let at = Instant::now().checked_sub(dur).unwrap_or_else(Instant::now);
            self.push_at(at, samples);
        }
        fn fail(&self) {
            self.failed.store(true, Ordering::SeqCst);
            lock(&self.sink).take();
        }
        fn open(self: &Arc<Self>, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
            if self
                .refuse
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(Error::NotFound("synthetic device is gone".into()));
            }
            let held = lock(&self.restart_held);
            if *held {
                self.in_restart_wait.store(true, Ordering::Release);
            }
            let held = self
                .restart_ready
                .wait_while(held, |held| *held)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.in_restart_wait.store(false, Ordering::Release);
            drop(held);
            let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.failed.store(false, Ordering::SeqCst);
            *lock(&self.sink) = Some(sink);
            if epoch > 1
                && let Some(mut hook) = lock(&self.on_open_late).take()
            {
                hook(self);
            }
            Ok(Box::new(FlakySession(self.clone(), epoch, Instant::now())))
        }
    }
    impl CaptureSession for FlakySession {
        fn sample_rate(&self) -> u32 {
            16_000
        }
        fn failure(&self) -> Option<String> {
            (self.0.epoch.load(Ordering::SeqCst) == self.1 && self.0.failed.load(Ordering::SeqCst))
                .then(|| "synthetic late audio".to_owned())
        }
        fn stop(self: Box<Self>) -> Result<()> {
            if self.0.epoch.load(Ordering::SeqCst) == self.1 {
                if let Some(mut hook) = lock(&self.0.on_stop).take() {
                    hook(&self.0);
                }
                for _ in 0..self.0.final_packets.load(Ordering::SeqCst) {
                    self.0.push_at(self.2, vec![0.25; 16]);
                }
                lock(&self.0.sink).take();
                if self.0.fail_stop.load(Ordering::SeqCst) {
                    return Err(Error::Internal("synthetic stop failure".into()));
                }
            }
            Ok(())
        }
    }
    struct FlakySource(Arc<Flaky>);
    impl MicCapture for FlakySource {
        fn devices(&self) -> Result<Vec<AudioDevice>> {
            Ok(Vec::new())
        }
        fn start(&self, _: Option<&str>, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
            self.0.open(sink)
        }
    }
    impl SystemAudioCapture for FlakySource {
        fn set_excluded_pids(&self, _: &[u32]) -> Result<()> {
            Ok(())
        }
        fn start(&self, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
            self.0.open(sink)
        }
    }

    #[test]
    fn final_drain_keeps_audio_and_reports_device_errors_and_queue_loss() {
        for packets in [1, AUDIO_QUEUE + 2] {
            let root = tempfile::tempdir().unwrap();
            let mic = Arc::new(Flaky::default());
            mic.final_packets.store(packets, Ordering::SeqCst);
            mic.fail_stop.store(packets == 1, Ordering::SeqCst);
            let events = Arc::new(Quiet::default());
            let session = Recorder::new(
                Arc::new(FlakySource(mic)),
                Arc::new(FlakySource(Arc::new(Flaky::default()))),
                Arc::new(FakeSystemInfo::default()),
                Arc::new(FakeProcessPriority::default()),
            )
            .with_timings(fast_timings())
            .start_session(
                config(root.path(), None),
                CaptureOutputs {
                    live: events.clone(),
                    events: events.clone(),
                },
            )
            .unwrap();
            thread::sleep(Duration::from_millis(5));
            let stopped = Box::new(session).stop().unwrap();
            let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
            assert_eq!(manifest.stop_reason.as_deref(), Some("capture_incomplete"));
            assert_eq!(
                manifest.mic.dropped_frames,
                (packets.saturating_sub(AUDIO_QUEUE) * 16) as u64
            );
            let kept: u64 = manifest.mic.chunks.iter().filter_map(|c| c.frames).sum();
            assert_eq!(kept + manifest.mic.dropped_frames, (packets * 16) as u64);
            assert!(lock(&events.0).iter().any(
                |n| matches!(n, CaptureNotice::Stopped { reason } if reason == "capture_incomplete")
            ));
        }
    }

    fn start_flaky_session(root: &Path) -> (Arc<Flaky>, Arc<Flaky>, Arc<Quiet>, RecorderSession) {
        let mic = Arc::new(Flaky::default());
        let system = Arc::new(Flaky::default());
        let events = Arc::new(Quiet::default());
        let session = Recorder::new(
            Arc::new(FlakySource(mic.clone())),
            Arc::new(FlakySource(system.clone())),
            Arc::new(FakeSystemInfo::default()),
            Arc::new(FakeProcessPriority::default()),
        )
        .with_timings(fast_timings())
        .start_session(
            config(root, None),
            CaptureOutputs {
                live: events.clone(),
                events: events.clone(),
            },
        )
        .unwrap();
        (mic, system, events, session)
    }

    /// The system track failing and refusing its first restart never stops
    /// the microphone: it keeps journaling while the system track waits and
    /// comes back as a new segment after the gap.
    #[test]
    fn a_failed_track_restarts_while_the_healthy_one_records() {
        let root = tempfile::tempdir().unwrap();
        let (mic, system, events, mut session) = start_flaky_session(root.path());
        let mut mic_frames = 0;
        let mut push_mic = || {
            mic.push(vec![0.25; 160]);
            mic_frames += 160;
        };
        push_mic();
        system.push(vec![0.5; 160]);
        // Keep the successful reconnect pending until its failed attempt
        // and the healthy track have been observed through public health.
        let restart = system.hold_restarts();
        system.refuse.store(1, Ordering::SeqCst);
        system.fail();
        let mut waiting = None;
        wait_until("the refused restart", || {
            {
                let notices = lock(&events.0);
                assert!(
                    notices
                        .iter()
                        .all(|n| !matches!(n, CaptureNotice::Stopped { .. })),
                    "capture stopped before reconnect: {notices:?}"
                );
            }
            let health = session.health();
            let system = &health.tracks[1];
            let refused = matches!(system.state, TrackState::Waiting | TrackState::Restarting)
                && system.failures == 2;
            if refused {
                waiting = Some(health);
            }
            refused
        });
        let health = waiting.unwrap();
        let [open] = health.track_pauses.as_slice() else {
            panic!("expected one open outage, got {:?}", health.track_pauses);
        };
        assert_eq!(open.track, broscribe_core::schema::TrackRole::System);
        assert!(open.from_s > 0.0);
        assert_eq!(open.to_s, None);
        assert_eq!(health.tracks[0].state, TrackState::Capturing);
        assert_eq!(
            health.tracks[1].retry_in_s.is_some(),
            health.tracks[1].state == TrackState::Waiting,
            "a scheduled retry has a deadline; an in-flight restart does not"
        );
        assert_eq!(
            health.tracks[1].last_error.as_deref(),
            Some("not found: synthetic device is gone")
        );
        // Feed a bounded block while the peer is down, and require its
        // durable cutoff before permitting reconnect. Polling must not
        // flood the callback's deliberately bounded audio queue.
        push_mic();
        let cutoff = session.snapshot_cutoff().unwrap();
        let mic_cutoff = cutoff.chunks[&broscribe_ipc::Track::Mic];
        drop(restart);
        wait_until("the system restart", || {
            {
                let notices = lock(&events.0);
                assert!(
                    notices
                        .iter()
                        .all(|n| !matches!(n, CaptureNotice::Stopped { .. })),
                    "capture stopped during reconnect: {notices:?}"
                );
            }
            session.health().tracks[1].state == TrackState::Capturing
        });
        let resumed = session.health();
        assert_eq!(resumed.track_pauses.len(), 1, "retries share one outage");
        let closed = resumed.track_pauses[0];
        assert_eq!(closed.track, open.track);
        assert_eq!(closed.from_s, open.from_s);
        assert!(closed.to_s.unwrap() > closed.from_s);
        system.push(vec![0.75; 160]);
        push_mic();
        let stopped = Box::new(session).stop().unwrap();
        assert!(
            lock(&events.0)
                .iter()
                .all(|n| !matches!(n, CaptureNotice::Stopped { .. })),
            "a single track failure never stops capture"
        );
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("user"));
        assert_eq!(manifest.track_pauses(), [closed]);
        let frames =
            |t: &journal::TrackJournal| t.chunks.iter().filter_map(|c| c.frames).sum::<u64>();
        assert_eq!(frames(&manifest.mic), mic_frames);
        let before_reconnect: u64 = manifest
            .mic
            .chunks
            .iter()
            .filter(|c| c.seq <= mic_cutoff)
            .filter_map(|c| c.frames)
            .sum();
        assert_eq!(
            before_reconnect, 320,
            "healthy audio was durable before reconnect"
        );
        assert_eq!(manifest.mic.dropped_frames, 0);
        assert_eq!(manifest.mic.segments.len(), 1);
        assert_eq!(frames(&manifest.system), 320);
        let generations: Vec<u32> = manifest
            .system
            .segments
            .iter()
            .map(|s| s.generation)
            .collect();
        assert_eq!(generations, [0, 2], "the refused attempt journaled nothing");
    }

    const GIB: u64 = 1 << 30;

    /// Free space the test sets. While held, the journal thread stays in its
    /// disk check, so nothing drains the audio queue.
    struct Disk {
        free: AtomicU64,
        checks: AtomicUsize,
        gate: Mutex<DiskGate>,
        changed: Condvar,
    }
    #[derive(Default)]
    struct DiskGate {
        held: bool,
        waiting: bool,
    }
    struct DiskHold<'a>(&'a Disk);
    impl Drop for DiskHold<'_> {
        fn drop(&mut self) {
            lock(&self.0.gate).held = false;
            self.0.changed.notify_all();
        }
    }
    impl Disk {
        fn new(free: u64) -> Arc<Self> {
            Arc::new(Self {
                free: AtomicU64::new(free),
                checks: AtomicUsize::new(0),
                gate: Mutex::new(DiskGate::default()),
                changed: Condvar::new(),
            })
        }
        fn set(&self, free: u64) {
            self.free.store(free, Ordering::SeqCst);
        }
        fn checks(&self) -> usize {
            self.checks.load(Ordering::SeqCst)
        }
        /// Returns once a check that began after this call has finished
        /// with everything the writer does after it (one check per loop).
        fn checked(&self) {
            let begun = self.checks();
            wait_until("a full disk check", || self.checks() >= begun + 2);
        }
        /// Returns with the journal thread inside a held check.
        fn hold(&self) -> DiskHold<'_> {
            // Create the release guard before waiting, including on timeout.
            let hold = DiskHold(self);
            let mut gate = lock(&self.gate);
            gate.held = true;
            let (gate, _) = self
                .changed
                .wait_timeout_while(gate, Duration::from_secs(15), |gate| !gate.waiting)
                .unwrap_or_else(|e| e.into_inner());
            assert!(
                gate.waiting,
                "timed out waiting for the writer inside a disk check"
            );
            hold
        }
    }
    impl SystemInfo for Disk {
        fn chip(&self) -> String {
            String::new()
        }
        fn memory_bytes(&self) -> u64 {
            0
        }
        fn free_disk_bytes(&self, _: &Path) -> broscribe_platform::Result<u64> {
            self.checks.fetch_add(1, Ordering::SeqCst);
            let mut gate = lock(&self.gate);
            if gate.held {
                gate.waiting = true;
                self.changed.notify_all();
                gate = self
                    .changed
                    .wait_while(gate, |gate| gate.held)
                    .unwrap_or_else(|e| e.into_inner());
                gate.waiting = false;
            }
            drop(gate);
            Ok(self.free.load(Ordering::SeqCst))
        }
        fn cpu_cores(&self) -> usize {
            1
        }
    }

    /// Reads the health back on every `HealthChanged`, as the daemon does
    /// (which would deadlock if the notice came under the health lock).
    #[derive(Default)]
    struct Watched {
        notices: Mutex<Vec<CaptureNotice>>,
        health: Mutex<(Option<Arc<Mutex<Health>>>, bool)>,
        seen: Mutex<Vec<CaptureHealth>>,
    }
    impl Watched {
        fn attach(&self, health: Arc<Mutex<Health>>) {
            let missed = {
                let mut slot = lock(&self.health);
                assert!(slot.0.replace(health.clone()).is_none());
                std::mem::take(&mut slot.1)
            };
            if missed {
                let snapshot = lock(&health).snapshot();
                lock(&self.seen).push(snapshot);
            }
        }
        fn seen(&self) -> Vec<CaptureHealth> {
            lock(&self.seen).clone()
        }
        fn last_seen(&self, check: impl Fn(&CaptureHealth) -> bool) -> bool {
            lock(&self.seen).last().is_some_and(check)
        }
    }
    impl LiveSink for Watched {
        fn push(&self, _: LiveFrame) {}
    }
    impl CaptureEvents for Watched {
        fn notice(&self, notice: CaptureNotice) {
            match notice {
                CaptureNotice::Meters { .. } => {}
                CaptureNotice::HealthChanged => {
                    let health = {
                        let mut slot = lock(&self.health);
                        match slot.0.clone() {
                            Some(health) => Some(health),
                            None => {
                                slot.1 = true;
                                None
                            }
                        }
                    };
                    if let Some(health) = health {
                        let health = lock(&health).snapshot();
                        lock(&self.seen).push(health);
                    }
                }
                notice => lock(&self.notices).push(notice),
            }
        }
    }

    fn watch(
        root: &Path,
        mic: &Arc<Flaky>,
        system: &Arc<Flaky>,
        disk: &Arc<Disk>,
    ) -> (RecorderSession, Arc<Watched>) {
        let watched = Arc::new(Watched::default());
        let session = Recorder::new(
            Arc::new(FlakySource(mic.clone())),
            Arc::new(FlakySource(system.clone())),
            disk.clone(),
            Arc::new(FakeProcessPriority::default()),
        )
        .with_timings(fast_timings())
        .start_session(
            config(root, None),
            CaptureOutputs {
                live: watched.clone(),
                events: watched.clone(),
            },
        )
        .unwrap();
        watched.attach(session.health.clone());
        (session, watched)
    }

    fn disk_is(level: DiskLevel, free: u64) -> impl Fn(&CaptureHealth) -> bool {
        move |health| {
            health
                .disk
                .is_some_and(|disk| disk.level == level && disk.free_bytes == free)
        }
    }

    /// A healthy recording that receives no command still announces new
    /// free space, lost audio and the disk going back to OK, each read back
    /// by the receiver; unchanged health announces nothing.
    #[test]
    fn changed_health_is_announced_without_commands() {
        let root = tempfile::tempdir().unwrap();
        let (mic, system) = (Arc::new(Flaky::default()), Arc::new(Flaky::default()));
        let disk = Disk::new(100 * GIB);
        let (session, watched) = watch(root.path(), &mic, &system, &disk);
        let expected_headroom = DiskGuard::default()
            .check(100 * GIB, journal_bytes_per_second(&[16_000, 16_000]))
            .headroom_s;
        wait_until("the first post-admission disk measurement", || {
            watched.last_seen(|health| {
                health.disk.is_some_and(|disk| {
                    disk.level == DiskLevel::Ok
                        && disk.free_bytes == 100 * GIB
                        && disk.headroom_s == expected_headroom
                })
            })
        });
        // Flush the writer loop iteration that produced the settled measurement
        // before asserting that subsequent unchanged checks announce nothing.
        disk.checked();
        let announced = watched.seen().len();
        disk.checked();
        assert_eq!(watched.seen().len(), announced, "nothing changed");

        // The full queue loses exactly the chunks past its capacity.
        let hold = disk.hold();
        for _ in 0..AUDIO_QUEUE + 10 {
            mic.push(vec![0.25; 160]);
        }
        disk.set(900 << 20);
        drop(hold);
        wait_until("the losses and the low disk read back", || {
            watched.last_seen(|health| {
                health.tracks[0].dropped_frames == 1_600
                    && health.tracks[1].dropped_frames == 0
                    && disk_is(DiskLevel::Warning, 900 << 20)(health)
            })
        });
        disk.set(800 << 20);
        wait_until("new free space at the same level", || {
            watched.last_seen(disk_is(DiskLevel::Warning, 800 << 20))
        });
        disk.set(100 * GIB);
        wait_until("the disk back to OK", || {
            watched.last_seen(disk_is(DiskLevel::Ok, 100 * GIB))
        });
        let announced = watched.seen().len();
        disk.checked();
        assert_eq!(watched.seen().len(), announced, "nothing changed");

        let notices = lock(&watched.notices).clone();
        let low = notices
            .iter()
            .filter(|n| matches!(n, CaptureNotice::Warning(CaptureWarning::DiskLow { .. })))
            .count();
        assert_eq!(low, 1, "one warning per low stretch: {notices:?}");
        assert!(
            watched
                .seen()
                .iter()
                .all(|h| h.tracks.iter().all(|t| t.state == TrackState::Capturing)),
            "both tracks kept capturing"
        );
        let stopped = Box::new(session).stop().unwrap();
        assert!(
            lock(&watched.notices)
                .iter()
                .all(|n| !matches!(n, CaptureNotice::Stopped { .. }))
        );
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.mic.dropped_frames, 1_600);
    }

    /// What JSON carries exactly: its float parsing may differ in the last
    /// bit, so seconds are compared to the microsecond.
    fn to_the_microsecond(mut health: CaptureHealth) -> CaptureHealth {
        let us = |s: f64| (s * 1e6).round();
        for track in &mut health.tracks {
            track.retry_in_s = track.retry_in_s.map(us);
        }
        if let Some(disk) = &mut health.disk {
            disk.headroom_s = us(disk.headroom_s);
        }
        health
    }

    /// Both devices fail before their first audio and refuse every restart.
    /// The disk estimate keeps the rates they opened with, so the health
    /// stays finite through the daemon's status reply and state event, and
    /// each retry after its backoff is announced.
    #[test]
    fn tracks_down_before_audio_keep_health_on_the_wire() {
        let root = tempfile::tempdir().unwrap();
        let (mic, system) = (Arc::new(Flaky::default()), Arc::new(Flaky::default()));
        let disk = Disk::new(100 * GIB);
        let (session, watched) = watch(root.path(), &mic, &system, &disk);
        for flaky in [&mic, &system] {
            flaky.refuse.store(usize::MAX, Ordering::SeqCst);
            flaky.fail();
        }
        wait_until("both tracks refusing restarts", || {
            session
                .health()
                .tracks
                .iter()
                .all(|t| t.state != TrackState::Capturing && t.failures >= 2)
        });
        wait_until("a restart after its backoff", || {
            watched.seen().iter().any(|health| {
                health
                    .tracks
                    .iter()
                    .any(|t| t.state == TrackState::Restarting && t.failures >= 2)
            })
        });
        disk.set(50 * GIB);
        wait_until("a disk check with both tracks down", || {
            session
                .health()
                .disk
                .is_some_and(|disk| disk.free_bytes == 50 * GIB)
        });
        let health = session.health();
        assert!(
            health
                .tracks
                .iter()
                .all(|t| t.state != TrackState::Capturing && t.failures >= 2),
            "{health:?}"
        );
        let disk_health = health.disk.unwrap();
        assert_eq!(
            disk_health.headroom_s,
            (50 * GIB) as f64 / f64::from(2 * 16_000 * 4),
            "the opened devices' rates"
        );

        let state = DaemonState {
            pid: 1,
            version: "synthetic".into(),
            protocol: PROTOCOL_VERSION,
            library: "synthetic".into(),
            detection_enabled: false,
            access: Default::default(),
            recording: Some(RecordingState {
                session_id: "synthetic-session".into(),
                capture_interval: None,
                status: session.status().status,
                started_at: chrono::Utc::now().fixed_offset(),
                elapsed_s: 0.0,
                language: None,
                app: None,
                title: None,
                calendar_title: None,
                setup: None,
                participants: Vec::new(),
                observed_roster: Vec::new(),
                expected_roster: Vec::new(),
                tags: Vec::new(),
                marks: Vec::new(),
                auto_stop: Default::default(),
                health: health.clone(),
                reader: None,
                reader_health: None,
            }),
            jobs: JobsState::default(),
            preview: PreviewState::default(),
            pending_notifications: Vec::new(),
            stopped: Vec::new(),
            saved: Vec::new(),
            discard_left_in_place: Default::default(),
            discard_receipts: Default::default(),
            journal_issues: Vec::new(),
            index: IndexState::default(),
            install: None,
            build: None,
            startup_pending: false,
        };
        let received =
            |state: DaemonState| to_the_microsecond(state.recording.expect("recording").health);
        let expected = to_the_microsecond(health);

        let reply = Response::ok(RequestId::random(), serde_json::to_value(&state).unwrap())
            .to_line()
            .unwrap();
        let ServerMessage::Response(Response {
            outcome: Ok(result),
            ..
        }) = ServerMessage::parse(&reply).unwrap()
        else {
            panic!("not a successful reply: {reply}");
        };
        let status: DaemonState = serde_json::from_value(result).unwrap();
        assert_eq!(received(status), expected);

        let line = Event::State(Box::new(state)).to_line().unwrap();
        let ServerMessage::Event(Event::State(event)) = ServerMessage::parse(&line).unwrap() else {
            panic!("not a state event: {line}");
        };
        assert_eq!(received(*event), expected);

        let stopped = Box::new(session).stop().unwrap();
        assert!(
            lock(&watched.notices)
                .iter()
                .all(|n| !matches!(n, CaptureNotice::Stopped { .. })),
            "both tracks down within the grace never stop capture on its own"
        );
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("user"));
    }

    /// Disk space runs out while the writer checks it; a pause sent during
    /// that check is refused, never acknowledged as applied.
    #[test]
    fn a_command_racing_a_protective_stop_is_refused() {
        #[derive(Default)]
        struct Filling {
            armed: AtomicBool,
            checking: AtomicBool,
        }
        impl SystemInfo for Filling {
            fn chip(&self) -> String {
                String::new()
            }
            fn memory_bytes(&self) -> u64 {
                0
            }
            fn free_disk_bytes(&self, _: &Path) -> broscribe_platform::Result<u64> {
                if !self.armed.load(Ordering::Acquire) {
                    return Ok(100 << 30);
                }
                self.checking.store(true, Ordering::Release);
                thread::sleep(Duration::from_millis(60));
                Ok(1)
            }
            fn cpu_cores(&self) -> usize {
                1
            }
        }
        let root = tempfile::tempdir().unwrap();
        let disk = Arc::new(Filling::default());
        let mic = Arc::new(FakeMicCapture::new(16_000));
        let mut session = start(root.path(), mic, disk.clone(), None);
        disk.armed.store(true, Ordering::Release);
        wait_until("the failing disk check", || {
            disk.checking.load(Ordering::Acquire)
        });
        let error = session.pause().unwrap_err();
        assert_eq!(error.code(), STALE_SESSION);
        assert_eq!(session.bookmark(None).unwrap_err().code(), STALE_SESSION);
        let stopped = session.stop().unwrap();
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("disk_low"));
        assert!(
            manifest.pauses.is_empty(),
            "the refused pause was not applied"
        );
        assert!(manifest.bookmarks.is_empty());
    }

    /// The disk runs out while a track's restart is stuck in device
    /// initialisation. A request made under the owner's session mutex, as
    /// the daemon makes it, is refused before the restart returns; later
    /// requests and the status do not wait for it either. Once the restart
    /// returns, the stop closes the journal with what was recorded and
    /// stops the capture that opened late.
    #[test]
    fn a_protective_stop_refuses_requests_before_a_blocked_restart_returns() {
        let root = tempfile::tempdir().unwrap();
        let (mic, system) = (Arc::new(Flaky::default()), Arc::new(Flaky::default()));
        let disk = Disk::new(100 * GIB);
        let events = Arc::new(Quiet::default());
        let session = Recorder::new(
            Arc::new(FlakySource(mic.clone())),
            Arc::new(FlakySource(system.clone())),
            disk.clone(),
            Arc::new(FakeProcessPriority::default()),
        )
        .with_timings(fast_timings())
        .start(
            config(root.path(), None),
            CaptureOutputs {
                live: events.clone(),
                events: events.clone(),
            },
        )
        .unwrap();
        let session = Arc::new(Mutex::new(session));
        mic.push(vec![0.25; 160]);
        let restart = system.hold_restarts();
        system.fail();
        wait_until("the held system restart", || {
            lock(&session).health().tracks[1].state == TrackState::Restarting
        });
        let hold = disk.hold();
        disk.set(1);
        // A pending block would try opening a new chunk after the gap. A
        // create failure must not stop the existing journal closing.
        let dir = root.path().join("synthetic-session");
        let unowned = journal::chunk_path(&dir, Track::Mic, 1);
        std::fs::write(&unowned, b"unowned").unwrap();
        mic.push(vec![0.5; 160]);
        let (reply_tx, reply) = mpsc::channel();
        let pausing = thread::spawn({
            let session = session.clone();
            move || reply_tx.send(lock(&session).pause()).unwrap()
        });
        drop(hold);
        let mut paused = None;
        wait_until("the refused pause", || {
            paused = reply.try_recv().ok();
            paused.is_some()
        });
        assert_eq!(paused.unwrap().unwrap_err().code(), STALE_SESSION);
        pausing.join().unwrap();
        {
            let mut held = lock(&session);
            assert_eq!(held.bookmark(None).unwrap_err().code(), STALE_SESSION);
            assert_eq!(held.status().status, RecordingStatus::Recording);
        }
        assert!(
            lock(&events.0)
                .iter()
                .all(|n| !matches!(n, CaptureNotice::Stopped { .. })),
            "the journal closes only after the restart returns"
        );
        drop(restart);
        let session = Arc::into_inner(session)
            .unwrap()
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stopped = session.stop().unwrap();
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("disk_low"));
        assert_eq!(std::fs::read(unowned).unwrap(), b"unowned");
        assert!(manifest.pauses.is_empty(), "the refused pause");
        assert!(manifest.bookmarks.is_empty(), "the refused bookmark");
        let frames: u64 = manifest.mic.chunks.iter().filter_map(|c| c.frames).sum();
        assert_eq!(frames, 160, "recorded audio is in the closed journal");
        assert!(
            lock(&events.0)
                .iter()
                .any(|n| matches!(n, CaptureNotice::Stopped { reason } if reason == "disk_low"))
        );
        assert!(
            lock(&system.sink).is_none() && lock(&mic.sink).is_none(),
            "no capture outlives the session, including the restart that opened late"
        );
    }

    #[test]
    fn disk_health_notice_throttles_ok_deltas_while_preserving_transitions_and_low_disk() {
        let guard = DiskGuard::default();
        let rates = [48_000, 48_000];
        let bps = journal_bytes_per_second(&rates);
        assert_eq!(bps, 384_000);
        let measure = |free: u64, rates: [u32; 2]| {
            let status = guard.check(free, journal_bytes_per_second(&rates));
            DiskHealth {
                free_bytes: status.free_bytes,
                headroom_s: status.headroom_s,
                level: status.level,
            }
        };

        // 1 hour of continuous 384 KB/s recording while disk stays Ok:
        // fires once on initial measurement + once every >= 64 MiB (~21x/hr, not 3600x/hr).
        let mut announced = None;
        let mut notices = 0usize;
        let start_free = 100 * GIB;
        for sec in 0..3_600u64 {
            let measured = measure(start_free - sec * bps, rates);
            if let Some(urgent) = should_notify_disk_change(announced, measured, rates) {
                if sec == 0 {
                    assert!(urgent, "initial disk measurement is urgent");
                } else {
                    assert!(!urgent, "steady Ok delta is non-urgent");
                }
                announced = Some((measured, rates));
                notices += 1;
            }
        }
        assert!(
            (18..=25).contains(&notices),
            "expected ~21 Ok disk notices over 1 hour of 384 KB/s capture, got {notices}"
        );

        // Device rate change notifies even if free_bytes barely moved.
        let new_rates = [16_000, 16_000];
        let rate_changed = measure(announced.unwrap().0.free_bytes, new_rates);
        assert_eq!(
            should_notify_disk_change(announced, rate_changed, new_rates),
            Some(false)
        );
        announced = Some((rate_changed, new_rates));

        // Level transition Ok -> Warning fires urgently.
        let warn_1 = measure(900 << 20, rates);
        assert_eq!(warn_1.level, DiskLevel::Warning);
        assert_eq!(
            should_notify_disk_change(announced, warn_1, rates),
            Some(true)
        );
        announced = Some((warn_1, rates));

        // Sub-1 MiB / sub-5 s drop while Warning does not spam.
        let warn_tiny = measure((900 << 20) - 384_000, rates);
        assert_eq!(should_notify_disk_change(announced, warn_tiny, rates), None);

        // >= 1 MiB drop while Warning notifies promptly.
        let warn_2 = measure((900 << 20) - 2 * (1 << 20), rates);
        assert_eq!(
            should_notify_disk_change(announced, warn_2, rates),
            Some(false)
        );
        announced = Some((warn_2, rates));

        // Level transition Warning -> Low and Warning -> Ok both fire urgently.
        let low = measure(400 << 20, rates);
        assert_eq!(low.level, DiskLevel::Low);
        assert_eq!(should_notify_disk_change(announced, low, rates), Some(true));
        let back_ok = measure(100 * GIB, rates);
        assert_eq!(back_ok.level, DiskLevel::Ok);
        assert_eq!(
            should_notify_disk_change(announced, back_ok, rates),
            Some(true)
        );
    }

    #[test]
    fn stop_suppresses_queued_restarts_and_drops_late_audio_from_blocked_restart() {
        let root = tempfile::tempdir().unwrap();
        let started_at = Instant::now();
        let (mic, system, _events, mut session) = start_flaky_session(root.path());
        thread::sleep(Duration::from_millis(20));
        mic.push(vec![0.25; 160]);
        session.add_tags(&[]).unwrap();

        // Hold mic's restart so DeviceOp::Start blocks on the device thread,
        // then also fail system so its DeviceOp::Start queues behind mic.
        let restart = mic.hold_restarts();
        *lock(&mic.on_open_late) = Some(Box::new(|flaky| {
            flaky.push_at(Instant::now(), vec![0.9; 1600]);
        }));
        mic.fail();
        wait_until("mic restart blocked inside open", || {
            mic.in_restart_wait.load(Ordering::Acquire)
        });
        system.fail();
        wait_until("system restart queued behind mic", || {
            session.health().tracks[1].state == TrackState::Restarting
        });

        let ended = session.ended.clone();
        let stopping = thread::spawn(move || Box::new(session).stop());
        // Synchronize on Stop acceptance (`ended` is recorded right after
        // `stop_ns` is latched and `shutdown` is set, before `device_thread.join`).
        wait_until("stop accepted", || lock(&ended).is_some());
        let accepted_at = Instant::now();
        // Hold past acceptance to prove `stopped_ns` does not grow while waiting
        // for the blocked reopen to finish.
        thread::sleep(Duration::from_millis(80));
        let release_at = Instant::now();
        drop(restart);

        let stopped = stopping.join().unwrap().unwrap();
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("user"));
        let mic_frames: u64 = manifest.mic.chunks.iter().filter_map(|c| c.frames).sum();
        assert_eq!(mic_frames, 160, "late audio after Stop must be discarded");
        assert_eq!(
            manifest.mic.segments.len(),
            1,
            "late restarted generation must not open a segment"
        );
        assert_eq!(
            system.epoch.load(Ordering::SeqCst),
            1,
            "queued system restart must be skipped after shutdown begins"
        );
        assert!(
            lock(&mic.sink).is_none() && lock(&system.sink).is_none(),
            "late opened handle must be closed before Stop returns"
        );
        let accepted_bound_ns = accepted_at.saturating_duration_since(started_at).as_nanos() as u64;
        let release_bound_ns = release_at.saturating_duration_since(started_at).as_nanos() as u64;
        let stopped_ns = manifest.stopped_ns.unwrap();
        assert!(
            stopped_ns <= accepted_bound_ns && stopped_ns < release_bound_ns,
            "stopped_ns {stopped_ns} should be latched before acceptance ({accepted_bound_ns}) and well before release ({release_bound_ns})"
        );
    }

    #[test]
    fn stop_publishes_shutdown_before_first_drain_so_queued_restart_never_opens() {
        let root = tempfile::tempdir().unwrap();
        let mic = Arc::new(Flaky::default());
        let system = Arc::new(Flaky::default());
        let events = Arc::new(Quiet::default());
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (proceed_tx, proceed_rx) = mpsc::sync_channel::<()>(1);
        let proceed_rx = Mutex::new(proceed_rx);

        let session = Recorder::new(
            Arc::new(FlakySource(mic.clone())),
            Arc::new(FlakySource(system.clone())),
            Arc::new(FakeSystemInfo::default()),
            Arc::new(FakeProcessPriority::default()),
        )
        .with_timings(fast_timings())
        .with_explicit_stop_drain_hook(move || {
            let _ = entered_tx.send(());
            let _ = lock(&proceed_rx).recv_timeout(Duration::from_secs(5));
        })
        .start_session(
            config(root.path(), None),
            CaptureOutputs {
                live: events.clone(),
                events,
            },
        )
        .unwrap();

        let restart = mic.hold_restarts();
        mic.fail();
        wait_until("mic restart blocked inside open", || {
            mic.in_restart_wait.load(Ordering::Acquire)
        });
        system.fail();
        wait_until("system restart queued behind mic", || {
            session.health().tracks[1].state == TrackState::Restarting
        });

        let stopping = thread::spawn(move || Box::new(session).stop());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("journal thread reached first stop drain");

        // Release the blocked mic open while the journal thread is still held
        // inside the first drain; the device thread must close mic immediately
        // and skip the queued system Start because shutdown is already set.
        drop(restart);
        wait_until(
            "late mic open returned and closed during first drain",
            || mic.epoch.load(Ordering::SeqCst) == 2 && lock(&mic.sink).is_none(),
        );
        thread::sleep(Duration::from_millis(20));
        assert_eq!(
            system.epoch.load(Ordering::SeqCst),
            1,
            "queued system restart must never open during the first stop drain"
        );
        let _ = proceed_tx.send(());

        let stopped = stopping.join().unwrap().unwrap();
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("user"));
        assert_eq!(system.epoch.load(Ordering::SeqCst), 1);
        assert!(lock(&mic.sink).is_none() && lock(&system.sink).is_none());
    }

    #[test]
    fn stop_propagates_late_handle_stop_error_to_capture_incomplete() {
        let root = tempfile::tempdir().unwrap();
        let (mic, _system, events, mut session) = start_flaky_session(root.path());
        thread::sleep(Duration::from_millis(40));
        mic.push(vec![0.25; 160]);
        session.add_tags(&[]).unwrap();

        let pre_cutoff_late = Instant::now() - Duration::from_millis(15);
        let restart = mic.hold_restarts();
        *lock(&mic.on_open_late) = Some(Box::new(move |flaky| {
            // Deliver pre-cutoff buffered samples plus post-cutoff audio, then
            // fail when the late-opened handle is stopped on shutdown.
            flaky.push_at(pre_cutoff_late, vec![0.5; 160]);
            flaky.push_at(Instant::now() + Duration::from_millis(10), vec![0.9; 320]);
            flaky.fail_stop.store(true, Ordering::SeqCst);
        }));
        mic.fail();
        wait_until("mic restart blocked inside open", || {
            mic.in_restart_wait.load(Ordering::Acquire)
        });

        let ended = session.ended.clone();
        let stopping = thread::spawn(move || Box::new(session).stop());
        wait_until("stop accepted", || lock(&ended).is_some());
        drop(restart);

        let stopped = stopping.join().unwrap().unwrap();
        assert!(
            lock(&mic.sink).is_none(),
            "late handle must still be closed even when stop() errors"
        );
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("capture_incomplete"));
        assert!(
            lock(&events.0).iter().any(|n| matches!(
                n,
                CaptureNotice::Stopped { reason } if reason == "capture_incomplete"
            )),
            "terminal capture_incomplete notice must be emitted"
        );
        let samples: Vec<f32> = manifest
            .mic
            .chunks
            .iter()
            .flat_map(|c| journal::read_chunk(&stopped.journal_dir, Track::Mic, c).unwrap())
            .collect();
        assert_eq!(
            samples.iter().filter(|&&s| (s - 0.25).abs() < 1e-6).count(),
            160,
            "initial pre-stop samples must be preserved"
        );
        assert_eq!(
            samples.iter().filter(|&&s| (s - 0.5).abs() < 1e-6).count(),
            160,
            "pre-cutoff buffered samples from late reopen must be preserved"
        );
        assert_eq!(
            samples.iter().filter(|&&s| (s - 0.9).abs() < 1e-6).count(),
            0,
            "post-cutoff samples from late reopen must be discarded"
        );
    }

    #[test]
    fn stop_trims_crossing_block_and_preserves_buffered_pre_stop_samples() {
        let root = tempfile::tempdir().unwrap();
        let (mic, _system, _events, session) = start_flaky_session(root.path());
        // Give the session enough elapsed host time so both fixed capture
        // instants lie strictly after `anchor` and before `stop_ns`.
        thread::sleep(Duration::from_millis(60));
        let pre_start = Instant::now() - Duration::from_millis(40);
        let crossing_offset = Duration::from_millis(20);
        let crossing_start = pre_start + crossing_offset;
        *lock(&mic.on_stop) = Some(Box::new(move |flaky| {
            // 1. Fully pre-stop buffered block (10 ms at -40..-30 ms): kept in full.
            flaky.push_at(pre_start, vec![0.25; 160]);
            // 2. Wide crossing block (1 s starting 20 ms after `pre_start`, well
            //    before Stop and extending ~980 ms past Stop): trimmed exactly at stop_ns.
            flaky.push_at(crossing_start, vec![0.5; 16_000]);
            // 3. Strictly post-stop block: dropped completely.
            flaky.push_at(Instant::now() + Duration::from_millis(10), vec![0.9; 320]);
        }));

        let stopped = Box::new(session).stop().unwrap();
        let manifest = journal::load_manifest(&stopped.journal_dir).unwrap();
        assert_eq!(manifest.stop_reason.as_deref(), Some("user"));
        let samples: Vec<f32> = manifest
            .mic
            .chunks
            .iter()
            .flat_map(|c| journal::read_chunk(&stopped.journal_dir, Track::Mic, c).unwrap())
            .collect();
        let pre_count = samples.iter().filter(|&&s| (s - 0.25).abs() < 1e-6).count();
        let crossing_count = samples.iter().filter(|&&s| (s - 0.5).abs() < 1e-6).count();
        let post_count = samples.iter().filter(|&&s| (s - 0.9).abs() < 1e-6).count();
        assert_eq!(
            pre_count, 160,
            "buffered pre-stop block must be kept intact"
        );
        let pre_host_ns = manifest.mic.chunks[0].host_start_ns;
        let crossing_host_ns = pre_host_ns + crossing_offset.as_nanos() as u64;
        let stop_ns = manifest.stopped_ns.unwrap();
        let expected_crossing = ((u128::from(stop_ns.saturating_sub(crossing_host_ns)) * 16_000)
            .div_ceil(1_000_000_000))
        .min(16_000) as usize;
        assert!(
            expected_crossing > 0 && expected_crossing < 16_000,
            "crossing block must straddle stop_ns (expected={expected_crossing})"
        );
        assert_eq!(
            crossing_count, expected_crossing,
            "crossing block must be trimmed to the exact pre-stop prefix"
        );
        assert_eq!(post_count, 0, "post-stop block must be discarded");
    }
}
