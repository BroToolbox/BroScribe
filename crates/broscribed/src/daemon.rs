//! The daemon: shared state, request dispatch, recording sessions,
//! retention schedule and startup recovery. The accept loop is in
//! [`crate::server`], job scheduling in [`crate::scheduler`].
//!
//! Locking rules: the library lock is taken only inside short
//! [`Library::write`]s on blocking threads, never while waiting on a child
//! process; the session mutex is never held across a library write it did
//! not find already held. Complete lock order is strictly:
//! `s.journal_ops → s.state_publish → LibraryLock → s.session → s.pending → s.stopped → s.saved / s.rebuilt_stopped`.
//! `s.state_publish` wraps `Shared::state()` and `bus.publish(...)` and is never
//! acquired while holding any lock taken by `Shared::state()` (`s.session`,
//! `s.detector`, `s.pending`, `s.stopped`, etc.). Never acquire `s.pending` while
//! holding `s.stopped` (matching `Shared::notify` and `Shared::notify_failed_batch`),
//! and never acquire `LibraryLock` under `s.session` or `s.stopped`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use broscribe_capture::disk::{DiskGuard, journal_bytes_per_second};
use broscribe_capture::journal;
use broscribe_capture::resample::MAX_RESAMPLE_RATE;
use broscribe_core::activity::{FINAL_SAVE_FAILED, final_save_recovery};
use broscribe_core::config::Config;
use broscribe_core::library::{MeetingCandidateCache, TolerantMeetingLookup};
use broscribe_core::lifecycle::{
    self, DeleteOptions, DiscardStatusBatch, PublicationCheck, SessionTitleOutcome,
};
use broscribe_core::process::ProcessProbe;
use broscribe_core::queue::{
    Job, JobId, JobState, MAX_ATTEMPTS, Queue, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND, REVOKED,
};
use broscribe_core::schema;
use broscribe_core::{Error, Library, MeetingId};
use broscribe_ipc::protocol::{CaptureInterval, DiscardReceipt, RecordingMark, RecordingMarkKind};
use broscribe_ipc::recording_words::{
    DETECTION_SUFFIX, RECORDING_SAVE_FAILED, UNTITLED_MEETING, interrupted_stop,
    recording_save_conflict, stop_notice, transcription_cause, visible_meeting_title,
};
use broscribe_ipc::{
    AgentBuild, AgentPing, AutoStopApp, Call, CaptureAccess, CaptureEngine, CaptureEvents,
    CaptureNotice, CaptureOutputs, CaptureWarning, DaemonState, Event, IndexState, IpcError,
    JobsState, JournalIssue, JournalResolution, NoticeKind, NotificationButton,
    NotificationRequest, OrphanRecovery, PROTOCOL_VERSION, PartialRescueInput, ParticipantAction,
    PreviewState, RecordAutoStopParams, RecordJobInput, RecordStartParams, RecordingState,
    RecordingStatus, Request, RequestState, Response, SAVED_RECORDINGS_MAX, SavedRecording,
    SessionConfig, SessionHandle, StoppedRecording, StoppedRecordingState, StoppedSession,
    SystemCalendarAction,
};
use broscribe_platform::CalendarProvider;
use chrono::{DateTime, FixedOffset};
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedMutexGuard};

use crate::admission::{Admission, ConnectionId};
use crate::bus::{self, EventBus, Subscriber};
use crate::calendar::{read_calendars, set_policy};
use crate::integrations::CalendarRead;
use crate::live::{self, LiveQueue, LiveRun, LiveSettings};
use crate::requests::{Begin, RequestLog};
use crate::scheduler;
use crate::shutdown::Shutdown;
use crate::worker_cmd::WorkerCommand;

/// Folder of capture journals inside the data folder.
pub use broscribe_core::lifecycle::JOURNAL_DIR;

fn accessory_args(at_login: bool) -> Vec<&'static OsStr> {
    let mut args = vec![OsStr::new("--accessory")];
    if at_login {
        args.push(OsStr::new("--at-login"));
    }
    args
}

#[test]
fn only_login_accessories_carry_the_login_flag() {
    assert_eq!(accessory_args(false), ["--accessory"]);
    assert_eq!(accessory_args(true), ["--accessory", "--at-login"]);
}

/// Daemon settings; [`DaemonConfig::new`] gives the production values.
#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub library: PathBuf,
    pub data_dir: PathBuf,
    /// Whether the selected profile overrides native defaults (including cache placement).
    pub data_dir_overridden: bool,
    pub cache_dir: PathBuf,
    pub worker: WorkerCommand,
    /// Override the accessory executable (synthetic child processes in tests).
    pub accessory: Option<WorkerCommand>,
    /// A job is given up after this many worker crashes or claims.
    pub max_attempts: u32,
    /// First retry delay after a failure or crash; doubles per attempt.
    pub retry_backoff: Duration,
    /// Queue re-scan interval (jobs enqueued by other processes).
    pub poll_every: Duration,
    /// Retention runs at startup and then at this interval (design §7.2).
    pub retention_every: Duration,
    /// Idle vector-cache compaction interval (design §8.2; 1 hour).
    pub compact_every: Duration,
    /// First retry of queueing a stopped recording's final job after it
    /// failed; doubles per attempt, at most hourly.
    pub journal_retry: Duration,
    /// Poll account expiry; the service enforces its daily/early refresh policy.
    pub integrations_every: Duration,
    /// Notification scheduler pass ([`crate::reminders`]).
    pub reminders_every: Duration,
    pub live: LiveSettings,
    pub subscriber_capacity: usize,
    /// Meter events at most this often (10 Hz).
    pub meter_interval: Duration,
    /// Minimum time between automatic accessory UI launch attempts.
    pub accessory_cooldown: Duration,
    /// Meeting reader and capture-access poll interval.
    pub reader_poll: Duration,
    /// The running agent's build identity ([`agent_build`]), read once at
    /// start by the native entry point; `None` when unknown.
    pub build: Option<AgentBuild>,
}

impl DaemonConfig {
    pub fn new(
        library: PathBuf,
        data_dir: PathBuf,
        cache_dir: PathBuf,
        worker: WorkerCommand,
    ) -> Self {
        Self {
            library,
            data_dir,
            data_dir_overridden: false,
            cache_dir,
            worker,
            accessory: None,
            max_attempts: 3,
            retry_backoff: Duration::from_secs(10),
            poll_every: Duration::from_secs(30),
            retention_every: broscribe_core::retention::SWEEP_INTERVAL,
            compact_every: Duration::from_secs(3600),
            journal_retry: Duration::from_secs(30),
            integrations_every: Duration::from_secs(60),
            reminders_every: Duration::from_secs(30),
            live: LiveSettings::default(),
            subscriber_capacity: bus::DEFAULT_CAPACITY,
            meter_interval: Duration::from_millis(100),
            accessory_cooldown: Duration::from_secs(5),
            reader_poll: Duration::from_secs(1),
            build: None,
        }
    }

    pub fn journal_root(&self) -> PathBuf {
        lifecycle::journal_root(&self.data_dir)
    }
}

/// The build identity an agent of version `app_version` reports, from the
/// build information its installation carried when it started: only a
/// present record naming this very version counts. Missing or invalid
/// information, or a record of another version (a replaced installation),
/// is unknown (`None`), never a guess from the version.
pub fn agent_build(
    app_version: &str,
    build: &broscribe_platform::about::BuildInfoState,
) -> Option<AgentBuild> {
    match build {
        broscribe_platform::about::BuildInfoState::Present(info) if info.version == app_version => {
            Some(AgentBuild {
                build: info.build,
                target: info.target.clone(),
            })
        }
        _ => None,
    }
}

/// `config.toml`, or the defaults when it does not load: capture (daemon
/// start-up, recording) must never depend on a readable config. Reads the raw
/// bytes on every check via [`broscribe_core::config::ConfigCache`] so privacy
/// settings never stay stale across permission changes or mtime-preserving
/// edits, while skipping TOML parsing and `Config::clone` when unchanged.
pub(crate) fn config_or_default_shared(data_dir: &std::path::Path) -> Arc<Config> {
    static CACHE: broscribe_core::config::ConfigCache = broscribe_core::config::ConfigCache::new();
    match CACHE.load_effective(data_dir) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "config.toml does not load; using the defaults");
            Arc::new(Config::default())
        }
    }
}

/// Owned clone wrapper around [`config_or_default_shared`].
pub fn config_or_default(data_dir: &std::path::Path) -> Config {
    (*config_or_default_shared(data_dir)).clone()
}

pub(crate) use broscribe_core::lock;

/// The running session and what the daemon keeps beside it.
pub(crate) struct Active {
    pub handle: Box<dyn SessionHandle>,
    capture_interval: std::num::NonZeroU64,
    pub(crate) started_at: DateTime<FixedOffset>,
    title: Option<String>,
    /// `title` is the user's own, not the call window's.
    title_typed: bool,
    /// The matching calendar event's title: shown while recording, never stored.
    pub calendar_title: Option<String>,
    marks: VecDeque<RecordingMark>,
    pub app: Option<String>,
    pub reader: Option<(String, u32)>,
    pub observed_roster: Vec<broscribe_readers::RosterMember>,
    /// The matching calendar event's invitees (`RecordingState.expected_roster`).
    pub expected_roster: Vec<broscribe_readers::RosterMember>,
    /// Last full-content marks written by this recording session for its live sidecars.
    pub roster_mark: Option<broscribe_core::ledger::Mark>,
    pub captions_mark: Option<broscribe_core::ledger::Mark>,
    pub calendar_mark: Option<broscribe_core::ledger::Mark>,
    /// Calendar reads started for this recording, and the newest one applied.
    pub calendar_reads: u64,
    pub calendar_applied: u64,
    live_queue: Arc<LiveQueue>,
    live_stop: Arc<Shutdown>,
    /// Live speaker preview of this session (plan D).
    pub(crate) live_preview: Arc<crate::live_identity::LivePreview>,
    /// The session offers an in-person setup and has no meeting-app
    /// evidence recorded yet.
    awaiting_remote_evidence: bool,
    /// Recording that evidence failed and was logged; later failures in this
    /// session stay quiet (the detector polls every second).
    evidence_warned: bool,
    /// Automatic stop of this session (plan H); owns its reader generation.
    pub(crate) auto_stop: crate::autostop::AutoStop,
    /// The current reader incarnation's last batch: when it arrived and
    /// whether its call state was usable (`RecordingState.reader`).
    pub(crate) reader_seen: Option<(Instant, bool)>,
    /// When the current reader incarnation was issued: one that sends no
    /// batch for long after (its start failed) shows as silent.
    pub(crate) reader_issued: Instant,
    /// When the current incarnation was issued or last offered again for
    /// bounded recovery after a failed snapshot or an abandoned host.
    pub(crate) reader_announced: Instant,
    /// Diagnostics of the current incarnation's latest accepted batch
    /// (`RecordingState.reader_health`); never call evidence.
    pub(crate) reader_health: Option<broscribe_readers::ReaderHealth>,
    /// Why the reader host could not start the current incarnation, as it
    /// reported (`reader.refused`), kept only once validated against the
    /// session, its reader and the current incarnation; cleared by every
    /// new incarnation. Diagnostics only, never call evidence.
    pub(crate) reader_refusal: Option<broscribe_readers::ReaderStartRefusal>,
    /// The reader status last published, so a reader going silent shows
    /// without waiting for another state change.
    pub(crate) reader_shown: Option<broscribe_ipc::ReaderStatus>,
    /// Latest quantized `(at, me_dbfs, others_dbfs)` emitted by capture for
    /// this session, seeded to new/resynced subscribers so panels don't sit at
    /// `-120 dBFS` until the next whole-dB crossing.
    last_meters: Arc<Mutex<Option<(Instant, f32, f32)>>>,
    discard_requested: Arc<AtomicBool>,
}

impl Active {
    fn remember_mark(&mut self, at_s: f64, kind: RecordingMarkKind, text: &str) {
        // Keep room for the rest of the state in the IPC line, even with
        // JSON escaping. A long mark stays whole in the capture journal.
        const MAX_TEXT_BYTES: usize = 32 * 1024;
        const MAX_MARKS: usize = 200;

        let mut text = text.to_owned();
        if text.len() > MAX_TEXT_BYTES {
            text.truncate(text.floor_char_boundary(MAX_TEXT_BYTES - '…'.len_utf8()));
            text.push('…');
        }
        let number = self.marks.back().map_or(1, |mark| mark.number + 1);
        let mut bytes = self.marks.iter().map(|mark| mark.text.len()).sum::<usize>() + text.len();
        while self.marks.len() >= MAX_MARKS || bytes > MAX_TEXT_BYTES {
            bytes -= self
                .marks
                .pop_front()
                .expect("older mark exceeds the budget")
                .text
                .len();
        }
        self.marks.push_back(RecordingMark {
            number,
            at_s,
            kind,
            text,
        });
    }
}

/// A start admitted under the session mutex whose devices are opening
/// outside it ([`start_recording`]). It holds the capture slot
/// (`checking_audio`) meanwhile; a shutdown, an end of its detected meeting
/// or capture stopping on its own cancels it, and its commit then stops the
/// opened session instead of activating it.
pub(crate) struct Starting {
    session_id: String,
    cancelled: Option<String>,
}

/// The ASR preview state `DaemonState.preview` shows and the recording
/// whose live supervisor may change it (`None`: no recording, `off`).
#[derive(Default)]
struct PreviewSlot {
    owner: Option<String>,
    state: PreviewState,
}

/// A notification waiting for the user's answer.
enum Pending {
    /// Detection asked whether to record (policy `ask`).
    AskRecord {
        params: RecordStartParams,
        notification: NotificationRequest,
        /// The same ask without the event title, when it has one.
        untitled: Option<NotificationRequest>,
        created: Instant,
        /// The detector's `Asking` generation when this prompt was admitted
        /// (`None` only when no detector or app is bound, as in unit tests).
        ask_generation: Option<u64>,
    },
    /// The notice, its age, and the notice without the meeting title
    /// when it has one.
    OpenMeeting(NotificationRequest, Instant, Option<NotificationRequest>),
    OpenIntegration(NotificationRequest, String),
    /// The notice, its age, its session, and the notice without the meeting
    /// title when it has one.
    FailedRecording(
        NotificationRequest,
        Instant,
        String,
        Option<NotificationRequest>,
    ),
    /// A calendar meeting is about to start ([`crate::reminders`]). Never a
    /// detection ask: it offers Record and Dismiss, its Record is checked
    /// again against the reminder's binding before anything starts, and a
    /// detection ask withdraws it.
    CalendarReminder {
        notification: NotificationRequest,
        /// The same reminder without the event title, when it has one.
        untitled: Option<NotificationRequest>,
        reminder: crate::reminders::CalendarReminder,
    },
}

struct DiscardResult {
    receipt: DiscardReceipt,
    items: Vec<broscribe_core::cleanup::LeftItem>,
}

pub(crate) struct Shared {
    pub cfg: DaemonConfig,
    pub lib: Library,
    pub admission: Arc<broscribe_core::maintenance::ModeLease>,
    pub bus: EventBus,
    pub probe: Arc<dyn ProcessProbe>,
    engine: Arc<dyn CaptureEngine>,
    requests: Mutex<RequestLog>,
    pub jobs: Mutex<JobsState>,
    pub session: Mutex<Option<Active>>,
    /// Lock-free mirror of `self.session.is_some()`, updated exclusively while
    /// holding `self.session`, so async tasks on the `current_thread` reactor
    /// can check `is_recording()` without blocking behind capture/journal work.
    recording: AtomicBool,
    pub(crate) dictation: crate::dictation::Manager,
    /// `DaemonState.preview` and the recording that owns it: set at a
    /// start's commit and released at its stop, both under the session
    /// mutex, so a stopped recording's late supervisor never overwrites the
    /// next one's preview.
    preview: Mutex<PreviewSlot>,
    pending: Mutex<HashMap<String, Pending>>,
    /// The notification scheduler's watermarks ([`crate::reminders`]). A
    /// leaf: never held while another lock is taken (a capture thread may
    /// take it while a stop holds the session mutex).
    pub(crate) reminders: Mutex<crate::reminders::Reminders>,
    /// Re-scan the queue now.
    pub detector: Mutex<Option<broscribe_detect::Detector>>,
    pub kick: Notify,
    /// Wake an in-flight worker run to refresh queued stopped-recording ranks.
    pub rank_wake: Notify,
    /// Wake the background journal-recovery retry loop immediately.
    journal_retry_wake: Notify,
    /// Monotonic generation for read-only queued stopped-recording rank updates.
    pub(crate) rerank_gen: AtomicU64,
    /// Monotonic generation bumped on manual retry to fence stale scheduler
    /// scans from overwriting fresher state.
    pub(crate) retry_gen: AtomicU64,
    pub integrations: Mutex<Option<Arc<dyn crate::integrations::IntegrationMaintenance>>>,
    pub integration_kick: Notify,
    /// Wake the reader-poll loop when a recording session starts so it stays
    /// parked with zero idle wakeups while not recording.
    pub reader_wake: Notify,
    pub audio_check: Mutex<Arc<dyn crate::audio_check::AudioCheck>>,
    /// Capture admission held by something other than a running session: an
    /// audio check, a setup capture or permission prompt, or a recording
    /// whose platform capture is still stopping.
    pub checking_audio: AtomicBool,
    pub devices: Mutex<Arc<dyn broscribe_platform::DeviceInfo>>,
    capture_access: Mutex<CaptureAccess>,
    pub sample_mic: Mutex<Arc<dyn broscribe_platform::MicCapture>>,
    pub reader_monitor: Mutex<Arc<dyn broscribe_platform::MicUsageMonitor>>,
    pub sample: Mutex<Option<Arc<crate::sample::Control>>>,
    pub sample_cancelled: Mutex<std::collections::VecDeque<String>>,
    pub permission_results: Mutex<HashMap<String, String>>,
    accessory_running: Arc<AtomicBool>,
    accessory_attempt: Mutex<Option<Instant>>,
    accessory_launches: AtomicUsize,
    stopping: AtomicBool,
    pub shutdown: Shutdown,
    /// Held until the retention child exits. Its start is checked under the session mutex.
    retention: Arc<tokio::sync::Mutex<()>>,
    /// Stopped recordings not saved yet (`DaemonState.stopped`), oldest first,
    /// with per-session generation fences.
    stopped: Mutex<StoppedStore>,
    /// Recordings saved during this run, newest first (`DaemonState.saved`).
    saved: Mutex<VecDeque<SavedRecording>>,
    discard_results: Mutex<BTreeMap<String, DiscardResult>>,
    /// Sessions taken out of `session` whose capture is still stopping (the
    /// journal writer may still write): never cleaned up meanwhile.
    stopping_sessions: Mutex<HashSet<String>>,
    /// Cancelled starts whose discard and manifest writes both failed.
    /// Retry the latter on recovery, only for this exact capture.
    unfenced_starts: Mutex<HashMap<String, DateTime<chrono::Utc>>>,
    /// Last issued reader generation: unique per reader incarnation.
    reader_generations: AtomicU64,
    /// Meeting apps on the mic at the last successful detector poll,
    /// linkable by `record.auto_stop`; cleared by a failed poll.
    pub(crate) auto_stop_candidates: Mutex<Vec<AutoStopApp>>,
    /// Serializes `record.tag` across its journal and provisional-meeting
    /// updates ([`record_tag`]); taken before the session mutex, never
    /// inside it or the library lock.
    tag_mutations: Mutex<()>,
    /// Startup maintenance, recovery and index repair have not finished:
    /// no capture is admitted until they have ([`Daemon::finish_startup`]).
    startup_pending: AtomicBool,
    /// Runs the startup work exactly once; a second caller waits for it.
    startup: std::sync::Once,
    /// A start whose devices are opening outside the session mutex.
    starting: Mutex<Option<Starting>>,
    /// Install admission (signed updater); mutated under the session mutex.
    install: Mutex<Admission>,
    /// Journals the last recovery sweep could not recover.
    journal_issues: Mutex<Vec<JournalIssue>>,
    // Serializes recovery scans and legacy journal resolution/cleanup.
    journal_ops: Mutex<()>,
    /// Rebuilt rows whose first job observation establishes the baseline
    /// without sending a failure notification again after restart.
    rebuilt_stopped: Mutex<HashSet<String>>,
    index: Mutex<IndexState>,
    system_info: Mutex<Option<Arc<dyn broscribe_platform::SystemInfo>>>,
    vector_migration_cursor: Mutex<Option<(String, String)>>,
    /// Last issued client connection ID.
    connections: AtomicU64,
    /// The queue scheduler task; [`Daemon::finish`] awaits it, so a worker
    /// killed by a planned shutdown is handed back without an attempt.
    scheduler_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Jobs a worker left unfinished on purpose, with when to offer them again
    /// (manifest entry not yet reached or analyzed batch entry waiting); they
    /// spend no attempt.
    pub(crate) waiting: Mutex<HashMap<JobId, Instant>>,
    /// When the next journal recovery sweep is due, while one is planned
    /// (`retry_in_s` of a stopped recording whose journal awaits recovery).
    journal_sweep_at: Mutex<Option<Instant>>,
    /// `None` when idle, otherwise whether another sweep was requested.
    journal_retry_running: Mutex<Option<bool>>,
    /// Serializes `publish_state` across sampling [`Self::state`] and enqueuing on `bus`
    /// so an older snapshot stalled on queue I/O cannot overwrite a newer recording status.
    state_publish: Mutex<()>,
    /// Holds `state()` in tests after sampling `recording` and before queue I/O.
    #[cfg(test)]
    state_gate: Gate,
    /// Holds a stop between its capture closing and its handover to the
    /// pending-save row.
    #[cfg(test)]
    stop_handover: Gate,
    /// Holds `sweep_orphans_locked` in tests before inspecting orphans.
    #[cfg(test)]
    sweep_gate: Gate,
    /// The ID the next recording start uses instead of a generated one, so
    /// a test names consecutive recordings deterministically.
    #[cfg(test)]
    next_session_id: Mutex<Option<String>>,
}

/// Stopped recordings not saved yet (`DaemonState.stopped`), oldest first,
/// together with per-session retry/discard generation fences.
/// Pruning per-session generation maps on entry removal relies on
/// `refresh_stopped_locked` Arm 3 only removing proven-finished sessions so a
/// later re-insertion reading generation 0 cannot collide.
#[derive(Default)]
pub(crate) struct StoppedStore {
    pub(crate) entries: Vec<StoppedRecording>,
    applied_rerank_gen: u64,
    saved_gen: u64,
    discard_gen: u64,
    session_discard_gen: HashMap<String, u64>,
    pub(crate) session_retry_gen: HashMap<String, u64>,
}

/// A session's counter in one of [`StoppedStore`]'s maps.
fn generation(counters: &HashMap<String, u64>, session_id: &str) -> u64 {
    counters.get(session_id).copied().unwrap_or(0)
}

impl StoppedStore {
    fn prune_session_maps(&mut self, session_id: &str) {
        self.session_discard_gen.remove(session_id);
        self.session_retry_gen.remove(session_id);
    }

    fn remove_session(&mut self, session_id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|r| r.session_id != session_id);
        if self.entries.len() != before {
            self.prune_session_maps(session_id);
            true
        } else {
            false
        }
    }
}

/// Whether a final recording job has reached a terminal state that no longer
/// represents active/pending work (`Done` or `REVOKED`), matching `core/activity.rs`.
pub(crate) fn final_job_is_finished(job: &Job) -> bool {
    job.state == JobState::Done || job.error.as_deref() == Some(REVOKED)
}

/// Single queue-wake notifier across the daemon: wakes both the main scheduler
/// loop (`s.kick`) and any in-flight worker rank loop (`s.rank_wake`).
pub(crate) fn kick_queue(s: &Shared) {
    s.kick.notify_one();
    s.rank_wake.notify_one();
}

/// Whether `state` is the pre-queue recovery placeholder (`Retrying { attempts: 0, error: None }`).
fn is_recovery_placeholder(state: &StoppedRecordingState) -> bool {
    matches!(
        state,
        StoppedRecordingState::Retrying {
            attempts: 0,
            error: None,
            ..
        }
    )
}

/// Applies read-only queued stopped-recording ranks if `rerank_gen` is newer than
/// the last applied rerank and each session's retry generation has not advanced past
/// `scan_retry_gen`. Returns `(changed, applied)`.
pub(crate) fn update_queued_stopped_ranks(
    s: &Shared,
    rerank_gen: u64,
    scan_retry_gen: u64,
    ranks: &HashMap<String, usize>,
) -> (bool, bool) {
    let mut store_guard = lock(&s.stopped);
    let store = &mut *store_guard;
    if rerank_gen < store.applied_rerank_gen {
        return (false, false);
    }
    store.applied_rerank_gen = rerank_gen;
    let mut changed = false;
    for entry in &mut store.entries {
        let StoppedRecordingState::Queued { ahead } = &mut entry.state else {
            continue;
        };
        if generation(&store.session_retry_gen, &entry.session_id) > scan_retry_gen {
            continue;
        }
        if let Some(&new_ahead) = ranks.get(&entry.session_id)
            && *ahead != new_ahead
        {
            *ahead = new_ahead;
            changed = true;
        }
    }
    (changed, true)
}

/// A test barrier: the next [`Gate::pass`] signals `reached`, then waits
/// for `release`.
#[cfg(test)]
#[derive(Default)]
struct Gate(Mutex<Option<GateEnds>>);

/// The `reached` signal and the `release` wait of a [`Gate`].
#[cfg(test)]
type GateEnds = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

#[cfg(test)]
impl Gate {
    fn pass(&self) {
        let gate = lock(&self.0).take();
        if let Some((reached, release)) = gate {
            let _ = reached.send(());
            let _ = release.recv();
        }
    }
}

impl Shared {
    #[cfg(test)]
    pub(crate) fn test_stopped(&self) -> &Mutex<StoppedStore> {
        &self.stopped
    }

    #[cfg(test)]
    pub(crate) fn test_recording(&self) -> &AtomicBool {
        &self.recording
    }

    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::Acquire)
    }

    /// Re-read grants without prompting or holding the capture session lock.
    pub(crate) fn refresh_capture_access(&self) -> (CaptureAccess, bool) {
        let mut previous = lock(&self.capture_access);
        let current = crate::sample::capture_access(self);
        let changed = *previous != current;
        *previous = current;
        (current, changed)
    }

    /// A new reader generation (start, pause, resume, relink).
    pub(crate) fn next_reader_generation(&self) -> u64 {
        self.reader_generations.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn state(&self) -> DaemonState {
        let recording = lock(&self.session).as_ref().map(|a| {
            let st = a.handle.status();
            RecordingState {
                session_id: a.handle.session_id().to_owned(),
                capture_interval: (st.status == RecordingStatus::Recording)
                    .then_some(a.capture_interval),
                status: st.status,
                started_at: a.started_at,
                elapsed_s: st.elapsed_s,
                language: st.language,
                app: a.app.clone(),
                title: a.title.clone(),
                calendar_title: a.calendar_title.clone().filter(|_| !a.title_typed),
                setup: st.setup,
                participants: st.participants,
                observed_roster: a.observed_roster.clone(),
                expected_roster: a.expected_roster.clone(),
                tags: st.tags,
                marks: a.marks.iter().cloned().collect(),
                auto_stop: a.auto_stop.status(&lock(&self.auto_stop_candidates)),
                health: a.handle.health(),
                reader: crate::readers::status(a, st.status),
                reader_health: a.reader_health.clone(),
            }
        });
        let (discard_left_in_place, discard_receipts) = lock(&self.discard_results)
            .iter()
            .map(|(id, result)| {
                (
                    (id.clone(), result.items.clone()),
                    (id.clone(), result.receipt.clone()),
                )
            })
            .unzip();
        #[cfg(test)]
        self.state_gate.pass();
        // Load startup_pending before reading stopped / journal_issues so a
        // concurrent finish_startup() cannot produce an empty inventory paired
        // with startup_pending: false.
        let startup_pending = self.startup_pending.load(Ordering::Acquire);
        let mut jobs = lock(&self.jobs).clone();
        if let Some(running) = &mut jobs.running {
            running.fraction = JobId::parse(&running.job_id)
                .ok()
                .and_then(|id| self.stored_percent(&id));
        }
        let mut stopped = self.stopped_shown();
        for entry in &mut stopped {
            if let StoppedRecordingState::Running { fraction } = &mut entry.state {
                let id = JobId::for_key(RECORD_FINAL_KIND, &entry.session_id);
                let own = jobs.running.as_ref().filter(|r| r.job_id == id.as_str());
                *fraction = own.map_or_else(|| self.stored_percent(&id), |r| r.fraction);
            }
        }
        DaemonState {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol: PROTOCOL_VERSION,
            library: self.lib.root().display().to_string(),
            recording,
            access: *lock(&self.capture_access),
            detection_enabled: lock(&self.detector).is_some(),
            jobs,
            preview: lock(&self.preview).state.clone(),
            pending_notifications: {
                let replay: Vec<_> = {
                    let pending = lock(&self.pending);
                    let mut ordered: Vec<_> = pending.iter().collect();
                    ordered.sort_by_key(|(id, prompt)| {
                        let received = match prompt {
                            Pending::AskRecord { created, .. } => Some(*created),
                            _ => None,
                        };
                        (received, id.as_str())
                    });
                    ordered
                        .into_iter()
                        .map(|(_, prompt)| match prompt {
                            Pending::AskRecord {
                                notification: n,
                                untitled,
                                ..
                            }
                            | Pending::FailedRecording(n, _, _, untitled)
                            | Pending::OpenMeeting(n, _, untitled)
                            | Pending::CalendarReminder {
                                notification: n,
                                untitled,
                                ..
                            } => (n.clone(), untitled.clone()),
                            Pending::OpenIntegration(n, _) => (n.clone(), None),
                        })
                        .collect()
                };
                // Titles hidden since a notice was posted: a reconnecting
                // client replays it without the title.
                let hide = replay.iter().any(|(_, untitled)| untitled.is_some())
                    && !config_or_default_shared(&self.cfg.data_dir)
                        .notifications
                        .show_meeting_title;
                replay
                    .into_iter()
                    .map(|(shown, untitled)| match untitled {
                        Some(untitled) if hide => untitled,
                        _ => shown,
                    })
                    .collect()
            },
            stopped,
            saved: lock(&self.saved).iter().cloned().collect(),
            discard_left_in_place,
            discard_receipts,
            journal_issues: lock(&self.journal_issues).clone(),
            index: lock(&self.index).clone(),
            install: lock(&self.install).hold(),
            build: self.cfg.build.clone(),
            startup_pending,
        }
    }

    /// The percent stored by the lease that holds job `id` now. The agent
    /// keeps none: the worker it started may have been replaced.
    fn stored_percent(&self, id: &JobId) -> Option<f64> {
        let queue = Queue::open_existing(self.lib.root()).ok()??;
        let job = queue.get(id).ok()?;
        job.progress
            .filter(|_| queue.is_held(&job, self.probe.as_ref()))
    }

    /// `DaemonState.stopped`. A stopped journal whose recovery failed, or
    /// whose final job could not be queued (the library unwritable or busy),
    /// has no final job behind its row yet: it shows that retry, never a
    /// queue place nothing would ever advance. One that may pass (I/O, a
    /// busy library) is retried at the next sweep; a corrupt one is failed
    /// for good. Once a sweep queues its final job the row shows that job.
    fn stopped_shown(&self) -> Vec<StoppedRecording> {
        let mut stopped = lock(&self.stopped).entries.clone();
        let issues = lock(&self.journal_issues);
        if issues.is_empty() {
            return stopped;
        }
        let mut issue_by_session: HashMap<&str, &JournalIssue> =
            HashMap::with_capacity(issues.len());
        for issue in issues.iter() {
            issue_by_session
                .entry(issue.session_id.as_str())
                .or_insert(issue);
        }
        let retry_in_s = lock(&self.journal_sweep_at).map_or(0, |due| {
            let left = due.saturating_duration_since(Instant::now());
            left.as_secs() + u64::from(left.subsec_nanos() > 0)
        });
        for entry in stopped.iter_mut().filter(|r| r.state.is_pending_save()) {
            if let Some(issue) = issue_by_session.get(entry.session_id.as_str()).copied() {
                let error = Some(issue.code.clone());
                entry.state = if issue.corrupt {
                    StoppedRecordingState::Failed { error }
                } else {
                    StoppedRecordingState::Retrying {
                        attempts: 0,
                        retry_in_s,
                        error,
                    }
                };
            }
        }
        stopped
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.stopping.load(Ordering::Acquire) || self.shutdown.is_triggered()
    }

    /// Admits one capture (a recording, setup sample, audio check or
    /// permission prompt) under the session mutex `session` guards: refused
    /// while the daemon stops, while an install admission is held, until
    /// startup recovery finished, while a recording runs and while another
    /// capture holds the slot. The slot (`checking_audio`) is held until the
    /// returned guard drops.
    pub(crate) fn admit_capture(
        &self,
        session: &Option<Active>,
        what: &str,
    ) -> Result<Reserved<'_>, IpcError> {
        self.admit_capture_slot(session, what, false)
    }

    fn admit_capture_slot(
        &self,
        session: &Option<Active>,
        what: &str,
        meeting: bool,
    ) -> Result<Reserved<'_>, IpcError> {
        if self.is_shutting_down() {
            return Err(IpcError::new(
                IpcError::SHUTTING_DOWN,
                "the daemon is stopping",
            ));
        }
        lock(&self.install).refuse_capture()?;
        self.lib.require_confirmed_profile_location()?;
        if self.startup_pending.load(Ordering::Acquire) {
            return Err(IpcError::new(
                IpcError::BUSY,
                "BroScribe Agent is still recovering earlier recordings",
            ));
        }
        if session.is_some()
            || (!meeting && self.dictation.is_active())
            || self.checking_audio.swap(true, Ordering::AcqRel)
        {
            return Err(IpcError::new(
                IpcError::BUSY,
                format!("{what} is unavailable while capturing"),
            ));
        }
        Ok(Reserved(&self.checking_audio))
    }

    /// Reserving a job and obtaining a library-switch admission are
    /// serialized on the jobs mutex. A switch can never cut off a worker.
    pub(crate) fn reserve_job(&self, progress: broscribe_ipc::JobProgress) -> bool {
        let mut jobs = lock(&self.jobs);
        if self.is_shutting_down() || lock(&self.install).fences_jobs() {
            return false;
        }
        jobs.running = Some(progress);
        true
    }

    pub fn publish_state(&self) {
        if self.bus.subscriber_count() == 0 {
            return;
        }
        let _publish = lock(&self.state_publish);
        if self.bus.subscriber_count() == 0 {
            return;
        }
        self.bus.publish(Event::State(Box::new(self.state())));
    }

    /// A preview state of recording `session_id`'s live supervisor: kept
    /// and published only while that recording owns the preview. The event
    /// is published under the slot lock, so it is ordered with the owner's
    /// start and release.
    fn set_preview(&self, session_id: &str, p: PreviewState) {
        let mut slot = lock(&self.preview);
        if slot.owner.as_deref() != Some(session_id) || slot.state == p {
            return;
        }
        slot.state = p.clone();
        self.bus.publish(Event::Preview {
            session_id: session_id.to_owned(),
            preview: p,
        });
    }

    /// Hands the preview to `owner` (a start's commit) or releases it (a
    /// stop), `off` until the owner's supervisor reports. Called under the
    /// session mutex that activates or takes the recording.
    fn own_preview(&self, owner: Option<&str>) {
        *lock(&self.preview) = PreviewSlot {
            owner: owner.map(str::to_owned),
            state: PreviewState::Off,
        };
    }

    pub(crate) fn launch_accessory(&self) {
        self.launch_accessory_with_reason(false);
    }

    fn launch_accessory_with_reason(&self, at_login: bool) {
        if self.bus.app_open() {
            return;
        }
        let mut attempted = lock(&self.accessory_attempt);
        if attempted.is_some_and(|at| at.elapsed() < self.cfg.accessory_cooldown)
            || self.accessory_running.swap(true, Ordering::AcqRel)
        {
            return;
        }
        *attempted = Some(Instant::now());
        drop(attempted);
        self.accessory_launches.fetch_add(1, Ordering::AcqRel);
        let command = self.cfg.accessory.clone().map(Ok).unwrap_or_else(|| {
            WorkerCommand::bundled_executable("broscribe-app").map(WorkerCommand::new)
        });
        let prepared = command.map(|mut command| {
            command.data_dir_override = self.cfg.worker.data_dir_override.clone();
            let mut cmd = command.std_command(&self.cfg.library, &accessory_args(at_login));
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd
        });
        match prepared {
            Ok(mut cmd) => {
                let running = self.accessory_running.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let mut async_cmd = tokio::process::Command::from(cmd);
                    match async_cmd.spawn() {
                        Ok(mut child) => {
                            // If invoked from a blocking thread as the runtime
                            // is shutting down, this task is dropped harmlessly
                            // as the daemon process itself is exiting.
                            handle.spawn(async move {
                                let _ = child.wait().await;
                                running.store(false, Ordering::Release);
                            });
                        }
                        Err(error) => {
                            self.accessory_running.store(false, Ordering::Release);
                            tracing::warn!(%error, "could not open accessory UI");
                        }
                    }
                } else {
                    match cmd.spawn() {
                        Ok(mut child) => {
                            std::thread::spawn(move || {
                                let _ = child.wait();
                                running.store(false, Ordering::Release);
                            });
                        }
                        Err(error) => {
                            self.accessory_running.store(false, Ordering::Release);
                            tracing::warn!(%error, "could not open accessory UI");
                        }
                    }
                }
            }
            Err(error) => {
                self.accessory_running.store(false, Ordering::Release);
                tracing::warn!(%error, "could not open accessory UI");
            }
        }
    }

    pub(crate) fn reconcile_integration_prompts(&self) {
        // Usually none waits: then the accounts are not read either.
        if !lock(&self.pending)
            .values()
            .any(|p| matches!(p, Pending::OpenIntegration(..)))
        {
            return;
        }
        // Clone into a local statement so the `self.integrations` mutex guard drops
        // BEFORE invoking `list_accounts()`, which may block behind SecretStore calls.
        let service = lock(&self.integrations).clone();
        let accounts = service.and_then(|service| service.list_accounts().ok());
        let mut pending = lock(&self.pending);
        pending.retain(|id, p| {
            let Pending::OpenIntegration(_, integration) = p else {
                return true;
            };
            if let Some((provider, account_id)) = integration.split_once('/') {
                let Some(accounts) = &accounts else {
                    return true;
                };
                let keep = accounts
                    .iter()
                    .find(|account| {
                        account.account.integration.as_str() == provider
                            && account.account.account_id.as_str() == account_id
                    })
                    .is_some_and(|account| {
                        account.status == broscribe_integrations::AccountStatus::ReauthRequired
                            || account.access_error.is_some()
                    });
                if !keep {
                    self.bus
                        .publish(Event::NotificationDismissed { id: id.clone() });
                }
                return keep;
            }
            let Ok(integration) = broscribe_integrations::IntegrationId::parse(integration) else {
                return true;
            };
            let path = broscribe_integrations::account_dir(&self.cfg.data_dir, integration)
                .join("state.json");
            let Ok(state) =
                broscribe_core::fsutil::read_json::<broscribe_integrations::AccountState>(&path)
            else {
                return true;
            };
            let keep = state.status == broscribe_integrations::AccountStatus::ReauthRequired;
            if !keep {
                self.bus
                    .publish(Event::NotificationDismissed { id: id.clone() });
            }
            keep
        });
    }

    fn reconcile_meeting_notices(&self) {
        let meetings: Vec<_> = {
            let pending = lock(&self.pending);
            pending
                .values()
                .filter_map(|notice| match notice {
                    Pending::OpenMeeting(n, at, _) => Some((n.clone(), *at)),
                    _ => None,
                })
                .collect()
        };
        if meetings.is_empty() {
            return;
        }
        let Ok(lookup) = self.lib.meeting_lookup() else {
            return;
        };
        for (n, at) in meetings {
            if let Some(id) = n
                .meeting_id
                .as_deref()
                .and_then(|id| MeetingId::parse(id).ok())
                && matches!(lookup.find_without_segments(&id), Err(Error::NotFound(_)))
            {
                let mut pending = lock(&self.pending);
                if matches!(pending.get(&n.id), Some(Pending::OpenMeeting(_, created, _)) if *created == at)
                {
                    pending.remove(&n.id);
                    self.bus.publish(Event::NotificationDismissed { id: n.id });
                }
            }
        }
    }

    /// Startup recovery has not finished yet.
    pub(crate) fn startup_pending(&self) -> bool {
        self.startup_pending.load(Ordering::Acquire)
    }

    /// A recording runs or a start is opening its devices.
    pub(crate) fn capturing(&self) -> bool {
        lock(&self.session).is_some() || lock(&self.starting).is_some()
    }

    /// Read directly from the capture owners. Building the entire daemon
    /// state here would also fetch the library, roster and job progress.
    fn capture_interval(&self) -> Option<CaptureInterval> {
        if self.is_shutting_down()
            || self.startup_pending.load(Ordering::Acquire)
            || lock(&self.install).hold().is_some()
        {
            return None;
        }
        if let Some(active) = lock(&self.session).as_ref() {
            return (active.handle.status().status == RecordingStatus::Recording)
                .then_some(CaptureInterval::Meeting(active.capture_interval));
        }
        let status = self.dictation.status();
        if status.state != broscribe_ipc::dictation::DictationState::Recording {
            return None;
        }
        status.dictation_id.map(CaptureInterval::Dictation)
    }

    /// The active recording's session and status (running or paused, time
    /// so far with pauses excluded).
    pub(crate) fn recording_status(&self) -> Option<(String, broscribe_ipc::SessionStatus)> {
        lock(&self.session).as_ref().map(|active| {
            (
                active.handle.session_id().to_owned(),
                active.handle.status(),
            )
        })
    }

    /// The active recording's session and last disk measurement.
    pub(crate) fn recording_disk(&self) -> Option<(String, broscribe_ipc::DiskHealth)> {
        lock(&self.session).as_ref().and_then(|active| {
            let disk = active.handle.health().disk?;
            Some((active.handle.session_id().to_owned(), disk))
        })
    }

    /// A detected meeting waits for Record or Ignore.
    pub(crate) fn has_detection_ask(&self) -> bool {
        lock(&self.pending)
            .values()
            .any(|p| matches!(p, Pending::AskRecord { .. }))
    }

    /// Posts a calendar reminder unless a detection ask or the same
    /// reminder is already waiting (checked under the pending mutex the
    /// asks are added under).
    pub(crate) fn remind_calendar(
        &self,
        notification: NotificationRequest,
        untitled: Option<NotificationRequest>,
        reminder: crate::reminders::CalendarReminder,
    ) {
        let mut pending = lock(&self.pending);
        if pending.contains_key(&notification.id)
            || pending
                .values()
                .any(|p| matches!(p, Pending::AskRecord { .. }))
        {
            return;
        }
        pending.insert(
            notification.id.clone(),
            Pending::CalendarReminder {
                notification: notification.clone(),
                untitled,
                reminder,
            },
        );
        self.bus.publish(Event::Notification(notification));
        drop(pending);
        self.launch_accessory();
    }

    /// Keeps the calendar reminders `keep` accepts and returns the IDs of
    /// those removed, for the caller to withdraw.
    pub(crate) fn retain_calendar_reminders(
        &self,
        mut keep: impl FnMut(&crate::reminders::CalendarReminder) -> bool,
    ) -> Vec<String> {
        let mut removed = Vec::new();
        lock(&self.pending).retain(|id, p| match p {
            Pending::CalendarReminder { reminder, .. } if !keep(reminder) => {
                removed.push(id.clone());
                false
            }
            _ => true,
        });
        removed
    }

    /// Publishes a notice. Meeting and integration prompts stay pending,
    /// as do failed recordings even without actions or a meeting ID.
    /// Other actionless notices live only in the app. Detection prompts
    /// are kept by `insert_ask_prompt`.
    pub fn notify(&self, n: NotificationRequest) {
        self.notify_titled(n, None);
    }

    /// [`Self::notify`] for a notice that shows a meeting title, with the
    /// same notice without it (replayed once titles are hidden).
    pub(crate) fn notify_titled(
        &self,
        n: NotificationRequest,
        untitled: Option<NotificationRequest>,
    ) {
        if let Some(session) = n.id.strip_prefix("failed-") {
            self.notify_failed_batch(vec![(session.to_owned(), n, untitled)]);
            return;
        }
        if n.meeting_id.is_some() {
            let mut pending = lock(&self.pending);
            pending.insert(
                n.id.clone(),
                Pending::OpenMeeting(n.clone(), Instant::now(), untitled),
            );
            let mut meetings = pending
                .iter()
                .filter_map(|(id, notice)| match notice {
                    Pending::OpenMeeting(_, at, _) => Some((*at, id)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if meetings.len() > SAVED_RECORDINGS_MAX {
                meetings.sort_unstable();
                let id = meetings[0].1.clone();
                pending.remove(&id);
                self.bus.publish(Event::NotificationDismissed { id });
            }
        }
        if let Some(id) = n.id.strip_prefix("integration-reauth-") {
            let target = broscribe_integrations::IntegrationId::parse(id)
                .ok()
                .filter(|id| {
                    id.is_native_calendar() || *id == broscribe_integrations::IntegrationId::Google
                })
                .map(|id| id.as_str().to_owned())
                .or_else(|| {
                    let (provider, account_id) = id.rsplit_once('-')?;
                    let integration =
                        broscribe_integrations::IntegrationId::parse(provider).ok()?;
                    if !matches!(
                        integration,
                        broscribe_integrations::IntegrationId::MicrosoftGraph
                    ) {
                        return None;
                    }
                    let account_id = broscribe_core::calendar::AccountId::parse(account_id).ok()?;
                    Some(format!("{provider}/{account_id}"))
                });
            if let Some(target) = target {
                lock(&self.pending)
                    .insert(n.id.clone(), Pending::OpenIntegration(n.clone(), target));
            }
        }
        if !n.actions.is_empty() || n.meeting_id.is_some() {
            self.launch_accessory();
        }
        self.bus.publish(Event::Notification(n));
    }

    /// Batched failed-recording notification commit preserving `s.pending → s.stopped`
    /// lock order with one linear scan of `s.stopped` and at most one accessory launch.
    pub(crate) fn notify_failed_batch(
        &self,
        notices: Vec<(String, NotificationRequest, Option<NotificationRequest>)>,
    ) {
        const FAILED_RECORDINGS_MAX: usize = 32;
        if notices.is_empty() {
            return;
        }
        let mut published_any = false;
        {
            let mut pending = lock(&self.pending);
            let still_failed: HashSet<String> = {
                let store = lock(&self.stopped);
                store
                    .entries
                    .iter()
                    .filter(|entry| matches!(entry.state, StoppedRecordingState::Failed { .. }))
                    .map(|entry| entry.session_id.clone())
                    .collect()
            };
            for (session, n, untitled) in notices {
                if !still_failed.contains(&session) || pending.contains_key(&n.id) {
                    continue;
                }
                pending.insert(
                    n.id.clone(),
                    Pending::FailedRecording(n.clone(), Instant::now(), session, untitled),
                );
                self.bus.publish(Event::Notification(n));
                published_any = true;
            }
            let mut failed: Vec<(Instant, String)> = pending
                .iter()
                .filter_map(|(id, notice)| match notice {
                    Pending::FailedRecording(_, at, _, _) => Some((*at, id.clone())),
                    _ => None,
                })
                .collect();
            if failed.len() > FAILED_RECORDINGS_MAX {
                failed.sort_unstable();
                let excess = failed.len() - FAILED_RECORDINGS_MAX;
                for (_, id) in failed.into_iter().take(excess) {
                    pending.remove(&id);
                    self.bus.publish(Event::NotificationDismissed { id });
                }
            }
        }
        if published_any {
            self.launch_accessory();
        }
    }
}

/// Handle to a running daemon (cheap to clone).
#[derive(Clone)]
pub struct Daemon {
    pub(crate) shared: Arc<Shared>,
}

impl Daemon {
    /// Opens the library; nothing runs until [`Daemon::serve`].
    pub fn new(
        mut cfg: DaemonConfig,
        engine: Arc<dyn CaptureEngine>,
        probe: Arc<dyn ProcessProbe>,
        admission: Arc<broscribe_core::maintenance::ModeLease>,
    ) -> broscribe_core::Result<Self> {
        cfg.library = std::path::absolute(&cfg.library)?;
        cfg.data_dir = std::path::absolute(&cfg.data_dir)?;
        cfg.worker.data_dir_override = cfg.data_dir_overridden.then(|| cfg.data_dir.clone());
        admission.require_normal()?;
        if admission.data_dir() != cfg.data_dir.as_path() {
            return Err(Error::InvalidInput(
                "daemon admission names another data directory".into(),
            ));
        }
        cfg.cache_dir = broscribe_core::maintenance::profile_storage(&cfg.data_dir, &cfg.cache_dir);
        Library::open(&cfg.library)?;
        let root = cfg
            .library
            .canonicalize()
            .map_err(|e| Error::io_at(&cfg.library, e))?;
        let lib = Library::open_existing(root)?
            .with_mode_lease(Arc::clone(&admission))?
            .with_playback_cache(&broscribe_platform::stable_path(&cfg.cache_dir));
        // A confirmed install admission outlives the restart its replacement
        // caused: no capture opens until the updater releases it.
        let install_state = Admission::load(&cfg.data_dir);
        let bus = EventBus::new(cfg.subscriber_capacity);
        let reminders = crate::reminders::Reminders::load(&cfg.data_dir);
        let dictation = crate::dictation::Manager::new(
            &cfg.data_dir,
            lib.root(),
            cfg.worker.clone(),
            Arc::from(broscribe_platform_native::NativePlatform::mic_capture()),
            broscribe_platform_native::NativePlatform::system_audio_muter(),
        );
        let daemon = Self {
            shared: Arc::new(Shared {
                cfg,
                lib,
                admission,
                bus,
                probe,
                engine,
                requests: Mutex::new(RequestLog::default()),
                session: Mutex::new(None),
                recording: AtomicBool::new(false),
                dictation,
                jobs: Mutex::new(JobsState::default()),
                preview: Mutex::new(PreviewSlot::default()),
                pending: Mutex::new(HashMap::new()),
                reminders: Mutex::new(reminders),
                detector: Mutex::new(None),
                kick: Notify::new(),
                rank_wake: Notify::new(),
                journal_retry_wake: Notify::new(),
                rerank_gen: AtomicU64::new(0),
                retry_gen: AtomicU64::new(0),
                integrations: Mutex::new(None),
                integration_kick: Notify::new(),
                reader_wake: Notify::new(),
                audio_check: Mutex::new(Arc::new(crate::audio_check::DeviceAudioCheck {
                    mic: Arc::from(broscribe_platform_native::NativePlatform::mic_capture()),
                    devices: Arc::from(broscribe_platform_native::NativePlatform::device_info()),
                    player: Arc::new(broscribe_platform_native::NativePlatform::audio_player),
                })),
                checking_audio: AtomicBool::new(false),
                devices: Mutex::new(Arc::from(
                    broscribe_platform_native::NativePlatform::device_info(),
                )),
                capture_access: Mutex::new(CaptureAccess::default()),
                sample_mic: Mutex::new(Arc::from(
                    broscribe_platform_native::NativePlatform::mic_capture(),
                )),
                reader_monitor: Mutex::new(Arc::from(
                    broscribe_platform_native::NativePlatform::mic_usage_monitor(),
                )),
                sample: Mutex::new(None),
                sample_cancelled: Mutex::new(std::collections::VecDeque::new()),
                permission_results: Mutex::new(HashMap::new()),
                accessory_running: Arc::new(AtomicBool::new(false)),
                accessory_attempt: Mutex::new(None),
                accessory_launches: AtomicUsize::new(0),
                stopping: AtomicBool::new(false),
                shutdown: Shutdown::new(),
                retention: Arc::default(),
                stopped: Mutex::new(StoppedStore::default()),
                saved: Mutex::new(VecDeque::new()),
                discard_results: Mutex::default(),
                stopping_sessions: Mutex::new(HashSet::new()),
                unfenced_starts: Mutex::default(),
                reader_generations: AtomicU64::new(0),
                auto_stop_candidates: Mutex::new(Vec::new()),
                tag_mutations: Mutex::new(()),
                startup_pending: AtomicBool::new(true),
                startup: std::sync::Once::new(),
                starting: Mutex::new(None),
                install: Mutex::new(install_state),
                journal_issues: Mutex::new(Vec::new()),
                journal_ops: Mutex::new(()),
                rebuilt_stopped: Mutex::new(HashSet::new()),
                index: Mutex::new(IndexState::Checking),
                system_info: Mutex::new(None),
                vector_migration_cursor: Mutex::new(None),
                connections: AtomicU64::new(0),
                scheduler_task: Mutex::new(None),
                waiting: Mutex::new(HashMap::new()),
                journal_sweep_at: Mutex::new(None),
                journal_retry_running: Mutex::new(None),
                state_publish: Mutex::new(()),
                #[cfg(test)]
                state_gate: Gate::default(),
                #[cfg(test)]
                stop_handover: Gate::default(),
                #[cfg(test)]
                sweep_gate: Gate::default(),
                #[cfg(test)]
                next_session_id: Mutex::new(None),
            }),
        };
        daemon.shared.refresh_capture_access();
        Ok(daemon)
    }

    /// Startup maintenance, off the accept loop: lists interrupted
    /// deletions and discards for manual retry, recovers crashed journals
    /// and queues their final jobs, rebuilds the stopped list, reclaims
    /// setup samples and repairs the index's pending marks under the library
    /// lock. Capture waits for this pass so recovery never mistakes a
    /// just-started recording for an orphan. [`Self::start_background`] runs it on a
    /// blocking thread. It runs once (startup assumes no capture is live);
    /// later calls wait for that run.
    pub fn finish_startup(&self) {
        let s = &self.shared;
        s.startup.call_once(|| {
            if s.lib.profile_location_confirmed() {
                broscribe_integrations::sweep_profile_caches(
                    &s.lib,
                    &s.cfg.data_dir,
                    &s.cfg.cache_dir,
                );
                maintain_lifecycle(s);
                // Device rates are unknown until capture starts. Allow for both
                // tracks at the resampler limit so a high-rate session won't hit
                // the time-based disk stop while waiting for housekeeping.
                let info = lock(&s.system_info).clone();
                let free = |path: &std::path::Path| {
                    info.as_ref()
                        .and_then(|info| info.immediate_free_disk_bytes(path).ok())
                        .unwrap_or(0)
                };
                let rate = journal_bytes_per_second(&[MAX_RESAMPLE_RATE; 2]);
                let guard = DiskGuard::default();
                // Recovery and recording stop write final jobs to the library,
                // which can be on a different volume from the audio journal.
                if guard.check(free(&s.cfg.journal_root()), rate).level
                    != broscribe_ipc::DiskLevel::Ok
                    || free(s.lib.root()) < guard.warn_free_bytes
                {
                    sweep_orphan_temps(s);
                }
                recover_sessions(s);
                rebuild_stopped(s);
                scheduler::restore_stopped(s);
                crate::sample::reclaim_after_restart(s);
            }
            s.startup_pending.store(false, Ordering::Release);
            repair_index(s);
            s.publish_state();
            kick_queue(s);
        });
    }

    /// Supplies disk space for startup cleanup and idle vector-cache compaction.
    pub fn set_system_info(&self, info: Arc<dyn broscribe_platform::SystemInfo>) {
        *lock(&self.shared.system_info) = Some(info);
    }

    /// One periodic index pass ([`maintain_index`]), as the retention loop
    /// runs it. Blocking.
    pub fn maintain_index(&self) {
        maintain_index(&self.shared);
    }

    /// One idle vector-cache compaction pass ([`compact_vectors`]), as the
    /// hourly retention loop runs it. Blocking.
    pub fn compact_vectors(&self) {
        compact_vectors(&self.shared);
    }

    pub fn state(&self) -> DaemonState {
        self.shared.state()
    }

    /// Test seam for setup capture and permission/device facts.
    pub fn set_setup_devices(
        &self,
        devices: Arc<dyn broscribe_platform::DeviceInfo>,
        mic: Arc<dyn broscribe_platform::MicCapture>,
    ) {
        *lock(&self.shared.devices) = devices;
        *lock(&self.shared.sample_mic) = mic;
        self.shared.refresh_capture_access();
    }

    pub fn set_reader_monitor(&self, monitor: Arc<dyn broscribe_platform::MicUsageMonitor>) {
        *lock(&self.shared.reader_monitor) = monitor;
    }
    pub fn subscribe(&self) -> Subscriber {
        self.shared.bus.subscribe()
    }

    pub fn watch(&self) -> Subscriber {
        self.shared.bus.watch()
    }

    pub fn trigger_shutdown(&self) {
        self.shared.shutdown.trigger();
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shared.is_shutting_down()
    }

    /// At agent start: opens the status app when
    /// `[app] open_at_login` is on. Like every accessory launch it does
    /// nothing while an app is subscribed; the app's instance lock stops a
    /// duplicate that raced it.
    pub fn launch_at_login(&self, config: &Config) {
        if config.open_at_login() {
            self.shared.launch_accessory_with_reason(true);
        }
    }

    /// Number of accessory-UI launch attempts made by this daemon.
    pub fn accessory_launch_count(&self) -> usize {
        self.shared.accessory_launches.load(Ordering::Acquire)
    }

    /// Starts startup recovery (on a blocking thread, so the accept loop
    /// answers at once), the queue scheduler, retention schedule and
    /// detection poller.
    pub fn start_background(&self) {
        let startup = self.clone();
        let startup = tokio::task::spawn_blocking(move || startup.finish_startup());
        tokio::spawn(crate::detection::run(self.clone()));
        tokio::spawn(crate::dictation::run(Arc::clone(&self.shared)));
        let s = Arc::clone(&self.shared);
        *lock(&self.shared.scheduler_task) = Some(tokio::spawn(scheduler::run(s)));
        let s = Arc::clone(&self.shared);
        tokio::spawn(retention_loop(s, startup));
        tokio::spawn(crate::integrations::run(Arc::clone(&self.shared)));
        tokio::spawn(crate::reminders::run(
            Arc::clone(&self.shared),
            self.shared.cfg.reminders_every,
        ));
        let reader_shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            loop {
                if !reader_shared.is_recording() {
                    tokio::select! {
                        () = reader_shared.shutdown.wait() => break,
                        () = reader_shared.reader_wake.notified() => continue,
                    }
                }
                tokio::select! {
                    () = reader_shared.shutdown.wait() => break,
                    () = tokio::time::sleep(reader_shared.cfg.reader_poll) => {
                        let shared = Arc::clone(&reader_shared);
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::readers::tick(&shared);
                            if shared.is_recording() && shared.refresh_capture_access().1 {
                                shared.publish_state();
                            }
                        })
                        .await;
                    }
                }
            }
        });
    }

    /// Ends the active recording (queued for processing), cancels a start
    /// still opening its devices, waits for the scheduler to hand back an
    /// interrupted job without spending an attempt, and closes event
    /// streams; called once the accept loop stopped.
    pub async fn finish(&self) {
        self.shared.shutdown.trigger();
        let shared = Arc::clone(&self.shared);
        let _ = blocking(move || {
            let unload = {
                let _session = lock(&shared.session);
                shared.dictation.begin_unload()
            };
            shared.dictation.finish_unload(unload);
            Ok(())
        })
        .await;
        cancel_start(&self.shared, "BroScribe Agent is stopping");
        if self.shared.is_recording()
            && let Err(e) = stop_recording(Arc::clone(&self.shared), None).await
        {
            tracing::warn!("stopping the recording at shutdown: {e}");
        }
        let scheduler = lock(&self.shared.scheduler_task).take();
        if let Some(scheduler) = scheduler {
            let _ = scheduler.await;
        }
        // Let the retention worker finish its file changes and exit.
        let _retention = self.shared.retention.lock().await;
        self.shared.bus.close();
    }

    #[cfg(test)]
    pub(crate) fn expire_prompt(&self, app: &str) {
        let mut pending = lock(&self.shared.pending);
        pending.retain(|id, p| {
            let retain = match p {
                Pending::AskRecord { params, .. } => params.app.as_deref() != Some(app),
                Pending::OpenMeeting(..)
                | Pending::OpenIntegration(..)
                | Pending::FailedRecording(..)
                | Pending::CalendarReminder { .. } => true,
            };
            if !retain {
                self.shared
                    .bus
                    .publish(Event::NotificationDismissed { id: id.clone() });
            }
            retain
        });
    }

    /// Withdraws pending ask prompts for `app` that do not match the
    /// detector's current `Asking` generation, serialized under
    /// `s.detector → s.pending` so a delayed `AskExpired` from an earlier
    /// call or `ask → auto → ask` reload removes stale prompts without
    /// dropping a newer valid prompt.
    pub(crate) fn expire_prompt_if_not_asking(&self, app: &str) {
        let detector = lock(&self.shared.detector);
        let current_generation = detector.as_ref().and_then(|det| det.asking_generation(app));
        let mut pending = lock(&self.shared.pending);
        pending.retain(|id, p| {
            let retain = match p {
                Pending::AskRecord {
                    params,
                    ask_generation,
                    ..
                } if params.app.as_deref() == Some(app) => {
                    current_generation.is_some() && *ask_generation == current_generation
                }
                _ => true,
            };
            if !retain {
                self.shared
                    .bus
                    .publish(Event::NotificationDismissed { id: id.clone() });
            }
            retain
        });
    }

    /// What a new subscriber receives first: the state, pending prompts,
    /// the current reader incarnation (`start_reader`), which never resets a
    /// reader already running it, and the latest cached meter pair (if any).
    pub fn subscription_snapshot(&self) -> Vec<Event> {
        self.shared.reconcile_integration_prompts();
        self.shared.reconcile_meeting_notices();
        let state = self.state();
        let notifications = state.pending_notifications.clone();
        let mut events = vec![Event::State(Box::new(state))];
        events.extend(notifications.into_iter().map(Event::Notification));
        if let Some(active) = lock(&self.shared.session).as_ref() {
            if let Some(event) = crate::readers::event(active) {
                events.push(event);
            }
            if let Some((_, me_dbfs, others_dbfs)) = *lock(&active.last_meters) {
                events.push(Event::Meters {
                    me_dbfs,
                    others_dbfs,
                });
            }
        }
        events
    }

    /// What follows `event` on a subscription: after `lagged`, a fresh
    /// [`Self::subscription_snapshot`], so a subscriber that missed events
    /// (a reader stop, a new incarnation, a state change) resynchronizes at
    /// once; nothing after any other event.
    pub fn resync_after(&self, event: &Event) -> Vec<Event> {
        if matches!(event, Event::Lagged { .. }) {
            self.subscription_snapshot()
        } else {
            Vec::new()
        }
    }

    /// Asks the user whether to record (detection policy `ask`); the answer
    /// arrives as `notification.action` (`record` / `ignore`).
    ///
    /// Revalidates that `params.app` is still in `DetectState::Asking` (and no
    /// recording started) under `s.detector → s.pending` before inserting the
    /// prompt. Serializes delayed `spawn_blocking` prompt publication with
    /// concurrent `reload` / `poll` / `ignore` transitions so an `AskExpired`
    /// can never be overtaken by a stale prompt.
    pub fn ask_to_record_if_asking(&self, params: RecordStartParams) -> Option<String> {
        self.ask_to_record_if_asking_generation(params, None)
    }

    /// Rebuilds the ask parameters from the detector's current open `Asking`
    /// entry for `app_id` under the detector lock, so a delayed `auto_record`
    /// fallback can never attach an earlier call's stale title to a newer
    /// call's generation.
    pub fn ask_current_asking_detection(&self, app_id: Option<&str>) -> Option<String> {
        let app_id = app_id?;
        let current = {
            let detector = lock(&self.shared.detector);
            detector
                .as_ref()?
                .open_detections()
                .into_iter()
                .find(|open| {
                    open.app_id == app_id && open.state == broscribe_detect::DetectState::Asking
                })?
        };
        let params = crate::detection::detected_start(current.app_id, current.title);
        self.ask_to_record_if_asking_generation(params, current.generation)
    }

    /// Like [`Self::ask_to_record_if_asking`], additionally requiring that the
    /// detector's current `Asking` generation still matches `expected_generation`
    /// so a delayed `AskUser` event from an earlier call cannot attach its stale
    /// title to a newer call's generation.
    pub fn ask_to_record_if_asking_generation(
        &self,
        params: RecordStartParams,
        expected_generation: Option<u64>,
    ) -> Option<String> {
        let (candidate_id, notification, untitled) = self.build_ask_prompt(&params);
        let (id, inserted) = {
            let detector = lock(&self.shared.detector);
            if self.shared.is_recording() {
                return None;
            }
            let ask_generation = match (detector.as_ref(), params.app.as_deref()) {
                (Some(det), Some(app)) => {
                    let generation = det.asking_generation(app)?;
                    if expected_generation.is_some_and(|want| want != generation) {
                        return None;
                    }
                    Some(generation)
                }
                _ => None,
            };
            self.insert_ask_prompt(candidate_id, params, notification, untitled, ask_generation)
        };
        if inserted {
            self.shared.launch_accessory();
        }
        Some(id)
    }

    fn build_ask_prompt(
        &self,
        params: &RecordStartParams,
    ) -> (String, NotificationRequest, Option<NotificationRequest>) {
        let nonce: u64 = rand::random();
        let id = format!(
            "ask-{}-{nonce:016x}",
            params.app.as_deref().unwrap_or("unknown")
        );
        let app_name = meeting_app_name(&self.shared, params);
        let show_title = config_or_default_shared(&self.shared.cfg.data_dir)
            .notifications
            .show_meeting_title;
        let notification = ask_notification(&id, params, app_name.as_deref(), show_title);
        let untitled = Some(ask_notification(&id, params, app_name.as_deref(), false))
            .filter(|untitled| *untitled != notification);
        (id, notification, untitled)
    }

    fn insert_ask_prompt(
        &self,
        id: String,
        params: RecordStartParams,
        notification: NotificationRequest,
        untitled: Option<NotificationRequest>,
        ask_generation: Option<u64>,
    ) -> (String, bool) {
        let mut pending = lock(&self.shared.pending);
        if let Some(existing_id) = pending
            .iter()
            .find_map(|(existing_id, prompt)| match prompt {
                Pending::AskRecord {
                    params: asked,
                    ask_generation: existing_gen,
                    ..
                } if asked.app == params.app && *existing_gen == ask_generation => {
                    Some(existing_id.clone())
                }
                _ => None,
            })
        {
            return (existing_id, false);
        }
        // The detected call answers any waiting calendar reminder, and a new
        // generation for the same app supersedes any stale earlier prompt.
        pending.retain(|existing_id, p| {
            let dismiss = matches!(p, Pending::CalendarReminder { .. })
                || matches!(
                    p,
                    Pending::AskRecord { params: asked, .. } if asked.app == params.app
                );
            if dismiss {
                self.shared.bus.publish(Event::NotificationDismissed {
                    id: existing_id.clone(),
                });
            }
            !dismiss
        });
        pending.insert(
            id.clone(),
            Pending::AskRecord {
                params,
                notification: notification.clone(),
                untitled,
                created: Instant::now(),
                ask_generation,
            },
        );
        self.shared.bus.publish(Event::Notification(notification));
        (id, true)
    }

    /// A client connection: install admissions it acquires are bound to it
    /// and end, unless confirmed, when it is dropped ([`ClientConnection`]).
    pub fn connect(&self) -> ClientConnection {
        let (events, dictation_events) = tokio::sync::mpsc::channel(32);
        ClientConnection {
            events,
            dictation_events: Some(dictation_events),
            daemon: self.clone(),
            lifetime: ConnectionLifetime {
                closed: Arc::new(AtomicBool::new(false)),
                id: ConnectionId(self.shared.connections.fetch_add(1, Ordering::AcqRel) + 1),
            },
        }
    }

    /// Answers one request outside any connection (in-process callers):
    /// `install.acquire` needs a connection to bind to and is refused.
    pub async fn handle(&self, req: Request) -> Response {
        self.handle_on(None, req).await
    }

    /// Answers one request. Mutating requests are remembered by ID: a
    /// repeat returns the first outcome without running it again.
    async fn handle_on(&self, connection: Option<&ClientConnection>, req: Request) -> Response {
        let Request { id, call } = req;
        if call
            .reconciliation_id()
            .is_some_and(|request_id| request_id != &id)
        {
            return Response {
                id,
                outcome: Err(IpcError::new(
                    IpcError::INVALID_REQUEST,
                    "reconciliation request ids do not match",
                )),
            };
        }
        if matches!(call, Call::Subscribe | Call::Watch)
            && connection
                .is_some_and(|client| self.shared.dictation.has_dictation_for(client.lifetime.id))
        {
            return Response {
                id,
                outcome: Err(IpcError::new(
                    IpcError::BUSY,
                    "Finish or cancel dictation before subscribing.",
                )),
            };
        }
        if call.is_connection_dictation() {
            let s = Arc::clone(&self.shared);
            let owner = connection.map(|client| (client.lifetime.clone(), client.events.clone()));
            let outcome = blocking(move || dictation_call(&s, owner, call)).await;
            return Response { id, outcome };
        }
        let connection = connection.map(|client| client.lifetime.clone());
        // Install admission is fenced by its fence and holder connection.
        if call.is_install_admission() {
            let s = Arc::clone(&self.shared);
            let outcome =
                blocking(move || crate::daemon::install(&s, connection.as_ref(), &call)).await;
            return Response { id, outcome };
        }
        // Reader batches arrive every two seconds per reader and are fenced
        // by session, reader generation and sequence instead, so they never
        // crowd user actions out of the reconciliation log. `reader.attach`
        // (once per reader start) is logged: a host that lost its answer
        // asks `request.status` for the generation it was issued.
        if !call.is_mutating() || matches!(call, Call::ReaderEvents { .. }) {
            return Response {
                id,
                outcome: self.execute(call).await,
            };
        }
        match lock(&self.shared.requests).begin(&id) {
            Begin::Fresh => {}
            Begin::Seen(state) => {
                let outcome = match state {
                    RequestState::Done { result } => Ok(result),
                    RequestState::Failed { error } => Err(error),
                    RequestState::Running => Err(IpcError::new(
                        IpcError::IN_PROGRESS,
                        format!("request {id} is still running"),
                    )),
                    RequestState::Unknown => {
                        Err(IpcError::new("internal", "request log lost the request"))
                    }
                };
                return Response { id, outcome };
            }
        }
        let outcome = if self.is_shutting_down() {
            Err(IpcError::new(
                IpcError::SHUTTING_DOWN,
                "the daemon is stopping",
            ))
        } else {
            self.execute(call).await
        };
        lock(&self.shared.requests).finish(&id, &outcome);
        Response { id, outcome }
    }

    async fn execute(&self, call: Call) -> Result<Value, IpcError> {
        let s = Arc::clone(&self.shared);
        match call {
            Call::DictationStart(_)
            | Call::DictationStartTemporary(_)
            | Call::DictationStartGuarded { .. }
            | Call::DictationTargetDecision { .. }
            | Call::DictationRetranscribe { .. }
            | Call::DictationFinish { .. }
            | Call::DictationCancel { .. }
            | Call::DictationSetTranslate { .. }
            | Call::DictationStatus
            | Call::DictationRecentsList { .. }
            | Call::DictationWarmup => {
                unreachable!("connection-scoped dictation calls are handled on the connection")
            }
            Call::DictationRecentsDelete { id } => {
                blocking(move || Ok(json!({"deleted": s.dictation.store().remove(&id)?}))).await
            }
            Call::DictationRecentsClear => {
                blocking(move || Ok(json!({"deleted": s.dictation.store().clear()?}))).await
            }
            Call::DictationUnload => blocking(move || to_value(&s.dictation.invalidate())).await,
            Call::Ping => to_value(&AgentPing::normal(
                s.cfg.build.as_ref(),
                s.startup_pending.load(Ordering::Acquire),
            )),
            Call::Status => blocking(move || to_value(&s.state().without_calendar_title())).await,
            Call::CaptureInterval => blocking(move || to_value(&s.capture_interval())).await,
            Call::RequestStatus { request_id } => to_value(&lock(&s.requests).state(&request_id)),
            Call::Subscribe | Call::Watch => Ok(json!({ "subscribed": true })),
            Call::AppShow => Ok(json!({
                "subscribers": s.bus.publish(Event::ShowMainWindow),
            })),
            Call::Shutdown | Call::ShutdownIfIdle => {
                if matches!(call, Call::ShutdownIfIdle) {
                    let shared = Arc::clone(&s);
                    blocking(move || admit_idle_shutdown(&shared)).await?;
                } else {
                    let shared = Arc::clone(&s);
                    blocking(move || {
                        let unload = {
                            let _session = lock(&shared.session);
                            shared.stopping.store(true, Ordering::Release);
                            shared.dictation.begin_unload()
                        };
                        shared.dictation.finish_unload(unload);
                        Ok(())
                    })
                    .await?;
                    cancel_start(&s, "BroScribe Agent is stopping");
                }
                // Capture is stopped and durable before the CLI may unload
                // the login item. Offline processing remains queued.
                let stopped = if s.is_recording() {
                    stop_recording(s.clone(), None).await
                } else {
                    Ok(Value::Null)
                };
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    s.shutdown.trigger();
                });
                stopped?;
                Ok(json!({ "stopping": true }))
            }
            Call::RecordStart(params) => {
                let rt = tokio::runtime::Handle::current();
                blocking(move || start_recording(&s, params, rt, Admit::Always)).await
            }
            Call::RecordStop { session_id } => stop_recording(s, Some(session_id)).await,
            Call::RecordStatus => {
                blocking(move || {
                    let state = s.state().without_calendar_title();
                    let mut reply = json!({ "recording": state.recording });
                    if !state.discard_left_in_place.is_empty() {
                        reply["discard_left_in_place"] = json!(state.discard_left_in_place);
                        reply["discard_receipts"] = json!(state.discard_receipts);
                    }
                    Ok(reply)
                })
                .await
            }
            Call::RecordPause { session_id } => {
                blocking(move || {
                    with_session_id(&s, &session_id, |h| {
                        h.pause()
                            .map(|()| json!({"session_id": h.session_id(), "paused": true}))
                    })
                })
                .await
            }
            Call::RecordResume { session_id } => {
                blocking(move || {
                    with_session_id(&s, &session_id, |h| {
                        h.resume()
                            .map(|()| json!({"session_id": h.session_id(), "paused": false}))
                    })
                })
                .await
            }
            Call::RecordLanguage {
                session_id,
                language,
            } => {
                let language = session_language(&language)?;
                blocking(move || {
                    with_active_session(&s, &session_id, |active| {
                        let at_s = active.handle.set_language(&language)?;
                        active
                            .live_queue
                            .set_language(live::sample_at(at_s), &language);
                        Ok(json!({ "session_id": active.handle.session_id(), "language": language, "at_s": at_s }))
                    })
                })
                .await
            }
            Call::RecordBookmark { session_id, label } => {
                blocking(move || {
                    with_active_session(&s, &session_id, |active| {
                        let at_s = active.handle.bookmark(label.as_deref())?;
                        active.remember_mark(
                            at_s,
                            RecordingMarkKind::Bookmark,
                            label.as_deref().unwrap_or_default(),
                        );
                        Ok(json!({ "session_id": session_id, "at_s": at_s, "label": label }))
                    })
                })
                .await
            }
            Call::RecordNote { session_id, text } => {
                if text.trim().is_empty() {
                    return Err(IpcError::from_core(&Error::InvalidInput(
                        "empty note".into(),
                    )));
                }
                blocking(move || {
                    with_active_session(&s, &session_id, |active| {
                        let at_s = active.handle.note(&text)?;
                        active.remember_mark(at_s, RecordingMarkKind::Note, &text);
                        Ok(json!({ "session_id": session_id, "at_s": at_s }))
                    })
                })
                .await
            }
            Call::RecordTag { tags, session_id } => {
                blocking(move || record_tag(&s, &session_id, &tags)).await
            }
            Call::RecordTitle {
                session_id, title, ..
            } => blocking(move || record_title(&s, &session_id, &title)).await,
            Call::RecordTitleRefresh { session_id } => {
                blocking(move || refresh_session_title(&s, &session_id)).await
            }
            Call::RecordDiscard { session_id, .. } => {
                let out = blocking({
                    let s = Arc::clone(&s);
                    move || discard_recording(&s, &session_id)
                })
                .await;
                kick_queue(&s);
                out
            }
            Call::RecordProcessNow { session_id } => {
                blocking(move || process_now(&s, &session_id)).await
            }
            Call::RecordRetry { session_id, .. } => {
                let out = blocking({
                    let s = Arc::clone(&s);
                    move || retry_recording(&s, &session_id)
                })
                .await;
                kick_queue(&s);
                out
            }
            Call::RecordResolveJournalPreview {
                session_id,
                resolution,
                library_root,
            } => {
                blocking(move || {
                    preview_journal_resolution(&s, &session_id, resolution, &library_root)
                })
                .await
            }
            Call::RecordResolveJournal {
                session_id,
                resolution: JournalResolution::Discard,
                library_root,
                confirmed,
                expect_preview,
                ..
            } => {
                blocking(move || {
                    discard_legacy_journal(
                        &s,
                        &session_id,
                        &library_root,
                        confirmed,
                        expect_preview.as_deref(),
                    )
                })
                .await
            }
            Call::RecordResolveJournal {
                session_id,
                resolution: JournalResolution::SavePartial,
                library_root,
                confirmed,
                expect_preview,
                ..
            } => {
                let out = blocking({
                    let s = Arc::clone(&s);
                    move || {
                        save_partial_journal(
                            &s,
                            &session_id,
                            &library_root,
                            confirmed,
                            expect_preview.as_deref(),
                        )
                    }
                })
                .await;
                if out
                    .as_ref()
                    .is_ok_and(|value| value["status"].as_str() == Some("queued"))
                {
                    kick_queue(&s);
                }
                out
            }
            call @ (Call::InstallAcquire
            | Call::ShutdownAcquire
            | Call::LibrarySwitchAcquire
            | Call::InstallConfirm { .. }
            | Call::InstallRelease { .. }) => blocking(move || install(&s, None, &call)).await,
            Call::ReaderAttach {
                session_id,
                reader_generation,
            } => blocking(move || crate::readers::attach(&s, &session_id, reader_generation)).await,
            Call::ReaderRefused {
                session_id,
                app_id,
                pid,
                reader_generation,
                refusal,
            } => {
                blocking(move || {
                    crate::readers::refused(
                        &s,
                        &session_id,
                        (app_id.as_str(), pid),
                        reader_generation,
                        refusal,
                    )
                })
                .await
            }
            Call::ReaderEvents { session_id, batch } => {
                blocking(move || crate::readers::append(&s, &session_id, batch)).await
            }
            Call::RecordParticipant {
                session_id,
                person_ref,
                action,
                ..
            } => blocking(move || record_participant(&s, &session_id, &person_ref, action)).await,
            Call::RecordLive { session_id } => {
                blocking(move || {
                    let active = lock(&s.session)
                        .as_ref()
                        .map(|a| (Arc::clone(&a.live_preview), a.handle.health().track_pauses));
                    let mut snapshot = crate::live_identity::snapshot_for(
                        active.as_ref().map(|(preview, _)| preview.as_ref()),
                        &session_id,
                    )?;
                    if let Some((_, pauses)) = active {
                        snapshot.track_pauses = pauses;
                    }
                    serde_json::to_value(snapshot).map_err(|e| {
                        IpcError::new("internal", format!("serializing live preview: {e}"))
                    })
                })
                .await
            }
            Call::RecordLiveAttribute(params) => {
                blocking(move || record_live_attribute(&s, params)).await
            }
            Call::RecordAutoStop(params) => blocking(move || record_auto_stop(&s, params)).await,
            Call::KickQueue => {
                blocking(move || {
                    // Wake scheduler loops immediately so an unrelated orphan
                    // sweep holding `journal_ops` never delays an explicit kick.
                    kick_queue(&s);
                    let outcome = refresh_stopped_inner(&s);
                    let ranked = scheduler::rerank_and_pending(&s);
                    if outcome.changed || matches!(ranked, Ok((true, _))) {
                        s.publish_state();
                    }
                    if outcome.retry {
                        retry_journal_recovery(&s);
                    }
                    let (_, ids) = ranked.map_err(IpcError::from)?;
                    kick_queue(&s);
                    Ok(json!({ "job_ids": ids }))
                })
                .await
            }
            Call::DetectStatus => blocking(move || crate::detection::status(&s)).await,
            Call::DetectReload => self.reclassify(crate::detection::reload).await,
            Call::CalendarUpcoming {
                limit,
                include_active,
                library,
                include_today,
            } => {
                blocking(move || {
                    crate::calendar::upcoming(
                        &s,
                        limit,
                        library.as_deref(),
                        include_today,
                        include_active,
                    )
                })
                .await
            }
            Call::CalendarPolicy { event_id, policy } => {
                self.reclassify(move |s| set_policy(s, &event_id, Some(policy), false, false))
                    .await
            }
            Call::CalendarPolicyOverride { event_id, policy } => {
                self.reclassify(move |s| set_policy(s, &event_id, Some(policy), true, false))
                    .await
            }
            Call::CalendarPolicySeries { event_id, policy } => {
                self.reclassify(move |s| set_policy(s, &event_id, policy, false, true))
                    .await
            }
            Call::CalendarPolicyClear { event_id } => {
                self.reclassify(move |s| set_policy(s, &event_id, None, false, false))
                    .await
            }
            Call::AudioCheck {
                seconds,
                channel_aware,
            } => blocking(move || crate::audio_check::run(&s, seconds, channel_aware)).await,
            Call::CaptureSample {
                session,
                seconds,
                purpose,
            } => blocking(move || crate::sample::capture(&s, &session, seconds, &purpose)).await,
            Call::CaptureSampleStop { session, discard } => {
                blocking(move || crate::sample::stop(&s, &session, discard)).await
            }
            Call::PermissionsStatus => blocking(move || crate::sample::permissions(&s, None)).await,
            Call::PermissionsRequest { permission } => {
                blocking(move || crate::sample::permissions(&s, Some(&permission))).await
            }
            Call::IntegrationsSync { integration } => {
                blocking(move || {
                    let service = integration_service(&s)?;
                    let results = service.sync(integration.as_deref(), true)?;
                    s.reconcile_integration_prompts();
                    Ok(json!({"synced": results}))
                })
                .await
            }
            Call::IntegrationsReload => {
                blocking(move || {
                    let service = integration_service(&s)?;
                    service.reload()?;
                    s.reconcile_integration_prompts();
                    s.integration_kick.notify_one();
                    Ok(json!({"reloaded":true}))
                })
                .await
            }
            // The macOS prompt can wait up to two minutes: on a blocking thread, holding no
            // capture, session or library lock and never the capture admission slot, so
            // recording starts and continues meanwhile. The service single-flights prompts.
            Call::SystemCalendar { action } => {
                native_calendar(s, CalendarProvider::EventKit, action).await
            }
            // Only the live generation (never calendar labels or events) for snapshot consumers.
            Call::SystemCalendarAuthority => native_authority(s, CalendarProvider::EventKit).await,
            // The Google account and calendar-selection generations together,
            // read-only: priors stamped with another (or no) pair fail closed.
            Call::GoogleCalendarAuthority => {
                blocking(move || {
                    let authority = integration_service(&s)?.google_authority()?;
                    Ok(json!({ "authority": authority }))
                })
                .await
            }
            Call::MicrosoftCalendarAuthority { account } => {
                blocking(move || {
                    let authority = integration_service(&s)?.remote_authority(&account)?;
                    Ok(json!({ "authority": authority }))
                })
                .await
            }
            Call::NotificationAction {
                notification_id,
                action,
            } => {
                enum PendingWork {
                    AskRecord(RecordStartParams),
                    OpenMeeting(NotificationRequest, String),
                    DismissOnly(Value, String),
                    CalendarRecord(crate::reminders::CalendarReminder, String),
                }
                enum ActionOutcome {
                    Done(Value),
                    WaitAutoRecord(RecordStartParams),
                }
                let rt = tokio::runtime::Handle::current();
                match blocking(move || {
                    // Acquire `s.detector → s.pending` in the same lock order
                    // as `ask_to_record_if_asking` and `expire_prompt_if_not_asking`
                    // so consuming an `AskRecord` prompt, validating `Asking`,
                    // and recording the user's detector answer happen atomically
                    // with zero republication or post-expiry start gap.
                    let work = {
                        let mut detector = lock(&s.detector);
                        let mut pending_map = lock(&s.pending);
                        match (pending_map.remove(&notification_id), action.as_str()) {
                            (None, _) => {
                                return Err(IpcError::from_core(&Error::NotFound(format!(
                                    "notification {notification_id}"
                                ))));
                            }
                            (
                                Some(Pending::AskRecord {
                                    params,
                                    ask_generation,
                                    ..
                                }),
                                "record",
                            ) => {
                                if let (Some(d), Some(app)) =
                                    (detector.as_mut(), params.app.as_deref())
                                {
                                    if ask_generation.is_none()
                                        || d.asking_generation(app) != ask_generation
                                    {
                                        s.bus.publish(Event::NotificationDismissed {
                                            id: notification_id,
                                        });
                                        return Err(IpcError::new(
                                            MEETING_ENDED,
                                            "this detection prompt has expired",
                                        ));
                                    }
                                    d.answer(app, broscribe_detect::Answer::Record);
                                }
                                s.bus.publish(Event::NotificationDismissed {
                                    id: notification_id,
                                });
                                PendingWork::AskRecord(params)
                            }
                            (
                                Some(Pending::AskRecord {
                                    params,
                                    ask_generation,
                                    ..
                                }),
                                "ignore",
                            ) => {
                                if let (Some(d), Some(app)) =
                                    (detector.as_mut(), params.app.as_deref())
                                {
                                    if ask_generation.is_none()
                                        || d.asking_generation(app) != ask_generation
                                    {
                                        s.bus.publish(Event::NotificationDismissed {
                                            id: notification_id,
                                        });
                                        return Err(IpcError::new(
                                            MEETING_ENDED,
                                            "this detection prompt has expired",
                                        ));
                                    }
                                    d.answer(app, broscribe_detect::Answer::Ignore);
                                }
                                s.bus.publish(Event::NotificationDismissed {
                                    id: notification_id,
                                });
                                return Ok(ActionOutcome::Done(json!({ "ignored": true })));
                            }
                            (Some(Pending::OpenMeeting(notification, _, _)), "open") => {
                                PendingWork::OpenMeeting(notification, notification_id)
                            }
                            (Some(Pending::OpenMeeting(..)), "dismiss") => {
                                PendingWork::DismissOnly(
                                    json!({ "dismissed": true }),
                                    notification_id,
                                )
                            }
                            (Some(Pending::OpenIntegration(_, integration)), "open") => {
                                PendingWork::DismissOnly(
                                    json!({ "integration": integration }),
                                    notification_id,
                                )
                            }
                            (Some(Pending::FailedRecording(_, _, session, _)), "open") => {
                                PendingWork::DismissOnly(
                                    json!({ "recording_session": session }),
                                    notification_id,
                                )
                            }
                            (Some(Pending::CalendarReminder { reminder, .. }), "record") => {
                                PendingWork::CalendarRecord(reminder, notification_id)
                            }
                            (Some(Pending::CalendarReminder { .. }), "dismiss" | "ignore") => {
                                PendingWork::DismissOnly(
                                    json!({ "dismissed": true }),
                                    notification_id,
                                )
                            }
                            (Some(p), other) => {
                                pending_map.insert(notification_id, p);
                                return Err(IpcError::from_core(&Error::InvalidInput(format!(
                                    "unknown notification action {other:?}"
                                ))));
                            }
                        }
                    };
                    match work {
                        PendingWork::AskRecord(params) => {
                            match start_recording(&s, params.clone(), rt, Admit::Answered) {
                                // A setup capture or permission prompt holds the
                                // start: wait it out as a detected start does.
                                Err(error) if error.code == "busy" => {
                                    Ok(ActionOutcome::WaitAutoRecord(params))
                                }
                                outcome => outcome.map(ActionOutcome::Done),
                            }
                        }
                        PendingWork::OpenMeeting(notification, id_to_dismiss) => {
                            let id = notification.meeting_id.ok_or_else(|| {
                                IpcError::new("invalid_input", "notification has no meeting")
                            })?;
                            let meeting = s
                                .lib
                                .load_meeting(
                                    &broscribe_core::MeetingId::parse(&id)
                                        .map_err(IpcError::from)?,
                                )
                                .map_err(IpcError::from)?;
                            s.bus
                                .publish(Event::NotificationDismissed { id: id_to_dismiss });
                            Ok(ActionOutcome::Done(json!({ "meeting_id": meeting.id })))
                        }
                        PendingWork::DismissOnly(response, id_to_dismiss) => {
                            s.bus
                                .publish(Event::NotificationDismissed { id: id_to_dismiss });
                            Ok(ActionOutcome::Done(response))
                        }
                        PendingWork::CalendarRecord(reminder, id_to_dismiss) => {
                            s.bus
                                .publish(Event::NotificationDismissed { id: id_to_dismiss });
                            let params = crate::reminders::admit_reminder_start(
                                &s,
                                &reminder,
                                chrono::Utc::now(),
                            )?;
                            start_recording(&s, params, rt, Admit::Always).map(ActionOutcome::Done)
                        }
                    }
                })
                .await
                {
                    Ok(ActionOutcome::Done(val)) => Ok(val),
                    Ok(ActionOutcome::WaitAutoRecord(params)) => {
                        let d = self.clone();
                        tokio::spawn(
                            async move { d.auto_record(params, AutoStart::Answered).await },
                        );
                        Ok(json!({ "waiting": true }))
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Result<Value, IpcError> {
    serde_json::to_value(v).map_err(|e| IpcError::new("internal", format!("serialising: {e}")))
}

/// The installed maintenance service; cloned so its lock is never held during the call.
fn integration_service(
    s: &Shared,
) -> Result<Arc<dyn crate::integrations::IntegrationMaintenance>, IpcError> {
    lock(&s.integrations).clone().ok_or_else(|| {
        IpcError::new(
            "not_configured",
            "integration maintenance is not configured",
        )
    })
}

/// Runs `f` on a blocking thread.
pub(crate) async fn blocking<F, T>(f: F) -> Result<T, IpcError>
where
    F: FnOnce() -> Result<T, IpcError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(IpcError::new("internal", format!("task failed: {e}"))))
}

/// Runs `f` on the session handle only while `session_id` is the active
/// recording, checked under the session mutex that `f` then runs under:
/// another session, or none running, is `stale_session` and nothing runs.
fn with_session_id(
    s: &Shared,
    session_id: &str,
    f: impl FnOnce(&mut dyn SessionHandle) -> broscribe_core::Result<Value>,
) -> Result<Value, IpcError> {
    with_active_session(s, session_id, |active| f(active.handle.as_mut()))
}

/// [`with_session_id`] with the whole [`Active`] (language reaches the
/// live queue too). A status change (pause, resume) starts a new reader
/// incarnation and clears automatic-stop evidence.
fn with_active_session(
    s: &Shared,
    session_id: &str,
    f: impl FnOnce(&mut Active) -> broscribe_core::Result<Value>,
) -> Result<Value, IpcError> {
    let out = {
        let mut session = lock(&s.session);
        let active = session
            .as_mut()
            .filter(|a| a.handle.session_id() == session_id)
            .ok_or_else(|| IpcError::from(lifecycle::stale_session(session_id)))?;
        let before = active.handle.status().status;
        let out = f(active).map_err(IpcError::from);
        if before != active.handle.status().status {
            // The UI can miss the paused snapshot entirely. Never let a
            // resumed interval reuse an earlier document selection.
            active.capture_interval = rand::random();
            // Pause and resume: a new reader incarnation, and no evidence
            // carries across (paused preview absence never counts as an end).
            crate::readers::new_incarnation(s, active);
            active.auto_stop.reset_evidence();
            crate::readers::lifecycle(s, active);
        }
        out
    };
    s.publish_state();
    out
}

/// Tag changes as `tag` takes them: `+a` or `a` adds, `-b` removes. Tags
/// are trimmed; an empty one is refused.
fn tag_changes(changes: &[String]) -> broscribe_core::Result<(Vec<String>, Vec<String>)> {
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for change in changes {
        let (list, tag) = match change.trim() {
            c if c.starts_with('-') => (&mut remove, &c[1..]),
            c => (&mut add, c.strip_prefix('+').unwrap_or(c)),
        };
        let tag = tag.trim();
        if tag.is_empty() {
            return Err(Error::InvalidInput(format!("empty tag in {change:?}")));
        }
        list.push(tag.to_owned());
    }
    Ok((add, remove))
}

/// `record.tag` of `session_id`: its journal, then its "Process now"
/// meeting, as one serialized mutation, so concurrent changes reach both in
/// the order the journal accepted them (a removal is never overtaken by an
/// earlier add). Lock order: tag mutations → session mutex (released before
/// the next) → library lock. Nothing holding the session or library lock
/// waits for the tag lock, and capture never takes it.
fn record_tag(s: &Arc<Shared>, session_id: &str, tags: &[String]) -> Result<Value, IpcError> {
    let (add, remove) = tag_changes(tags).map_err(IpcError::from)?;
    let _serial = lock(&s.tag_mutations);
    let out = with_session_id(s, session_id, |h| {
        h.add_tags(&add)?;
        h.remove_tags(&remove)?;
        Ok(json!({
            "session_id": h.session_id(),
            "tags": h.status().tags,
            "added": add,
            "removed": remove,
        }))
    })?;
    // The final pass keeps the provisional meeting's tags and removals, so
    // a removed tag is never resurrected.
    lifecycle::apply_session_tags(&s.lib, &s.cfg.journal_root(), session_id, &add, &remove)
        .map_err(|e| {
            IpcError::new(
                e.code(),
                format!(
                    "the recording's tags changed, but its provisional meeting could not be \
                     updated; try again: {e}"
                ),
            )
        })?;
    Ok(out)
}

async fn native_calendar(
    s: Arc<Shared>,
    provider: CalendarProvider,
    action: SystemCalendarAction,
) -> Result<Value, IpcError> {
    let changes = action != SystemCalendarAction::Status;
    let out = blocking({
        let s = Arc::clone(&s);
        move || to_value(&integration_service(&s)?.native_calendar(provider, action)?)
    })
    .await;
    if changes && out.is_ok() {
        // Sync a new selection now, and re-snapshot a recording without
        // disconnected calendars.
        s.integration_kick.notify_one();
    }
    out
}

async fn native_authority(s: Arc<Shared>, provider: CalendarProvider) -> Result<Value, IpcError> {
    blocking(move || {
        let generation = integration_service(&s)?.native_generation(provider)?;
        Ok(json!({ "generation": generation }))
    })
    .await
}

// ---- participants, titles, discard ----

/// `record_participant`: confirms or removes attendance of a person in the
/// active session. Confirming a typed name nobody has creates a name-only
/// person (never a voiceprint). The library lock is taken first, then the
/// session mutex: the session is checked before anything is created (a
/// stale session creates nothing) and cannot be stopped until the short
/// person-file and journal writes are done. A person created when the
/// journal write then fails is kept and reported as `partial`.
fn record_participant(
    s: &Arc<Shared>,
    session_id: &str,
    person_ref: &str,
    action: ParticipantAction,
) -> Result<Value, IpcError> {
    let confirm = action == ParticipantAction::Confirm;
    let out = broscribe_core::ops::with_index(&s.lib, |tx, index| {
        let mut session = lock(&s.session);
        let Some(active) = session
            .as_mut()
            .filter(|a| a.handle.session_id() == session_id)
        else {
            return Err(lifecycle::stale_session(session_id));
        };
        let (person, created) = if confirm {
            broscribe_core::ops::resolve_or_new_person(tx.library(), person_ref)?
        } else {
            let person = broscribe_core::ops::find_person(tx.library(), person_ref)?
                .ok_or_else(|| Error::NotFound("person".into()))?;
            (person, false)
        };
        let partial = |error: &Error| {
            json!({
                "status": "partial",
                "person_id": person.id,
                "created": true,
                "attendance": false,
                "message": format!(
                    "the person was created, but attendance was not recorded ({})",
                    error.code()
                ),
            })
        };
        if created {
            // Persisted before the journal can name it: never a dangling participant.
            tx.save_person(&person)?;
            if let Err(error) = index.upsert_person(tx, &person) {
                return Ok(partial(&error));
            }
        }
        match active
            .handle
            .participant(person.id.as_str(), &person.name, confirm)
        {
            Ok(()) => Ok(json!({
                "status": if confirm { "confirmed" } else { "removed" },
                "person_id": person.id,
                "created": created,
            })),
            Err(error) if created => Ok(partial(&error)),
            Err(error) => Err(error),
        }
    });
    s.publish_state();
    out.map_err(IpcError::from)
}

/// `record.live_attribute`: a decision on one live turn of the active
/// session. As [`record_participant`]: the library lock first, then the
/// session mutex, held until the decision is saved (Stop waits; a stale
/// session creates nothing).
fn record_live_attribute(
    s: &Arc<Shared>,
    params: broscribe_ipc::live::LiveAttributeParams,
) -> Result<Value, IpcError> {
    let session_id = params.session_id.clone();
    let preview = lock(&s.session)
        .as_ref()
        .filter(|a| a.handle.session_id() == session_id)
        .map(|a| Arc::clone(&a.live_preview))
        .ok_or_else(|| IpcError::from(lifecycle::stale_session(&session_id)))?;
    crate::live_identity::attribute(&s.lib, &s.cfg.journal_root(), &preview, params, || {
        let session = lock(&s.session);
        if session.as_ref().is_some_and(|a| {
            a.handle.session_id() == session_id && Arc::ptr_eq(&a.live_preview, &preview)
        }) {
            Ok(session)
        } else {
            Err(lifecycle::stale_session(&session_id))
        }
    })
}

/// `record.auto_stop`: enables, disables or links automatic stop, fenced by
/// session and binding generation under the session mutex; a link takes
/// only a call detected at the last poll and resolves its reader anew.
fn record_auto_stop(s: &Arc<Shared>, params: RecordAutoStopParams) -> Result<Value, IpcError> {
    let candidates = lock(&s.auto_stop_candidates).clone();
    let status = {
        let mut session = lock(&s.session);
        let Some(active) = session
            .as_mut()
            .filter(|a| a.handle.session_id() == params.session_id)
        else {
            return Err(IpcError::from(lifecycle::stale_session(&params.session_id)));
        };
        if active.auto_stop.generation() != params.expected_generation {
            return Err(IpcError::new(
                crate::autostop::STALE_BINDING,
                "automatic stop changed meanwhile; read it again",
            ));
        }
        let link = match &params.app_id {
            None => None,
            Some(app_id) => Some(
                candidates
                    .iter()
                    .find(|c| &c.app_id == app_id)
                    .cloned()
                    .ok_or_else(|| {
                        IpcError::new(
                            "invalid_input",
                            format!("{app_id} is not a meeting detected on the microphone now"),
                        )
                    })?,
            ),
        };
        let relinked = active
            .auto_stop
            .configure(params.enabled, link)
            .map_err(|message| IpcError::new("invalid_input", message))?;
        if relinked {
            // The linked call's reader replaces any earlier one; without one
            // the status reports the microphone fallback only.
            let app = active.auto_stop.app().map(|a| a.app_id.clone());
            active.reader = crate::readers::resolve_for(s, app.as_deref(), false);
            crate::readers::new_incarnation(s, active);
            if active.reader.is_none() {
                s.bus.publish(Event::StopReader {
                    session_id: params.session_id.clone(),
                });
            }
            crate::readers::lifecycle(s, active);
        }
        active.auto_stop.status(&candidates)
    };
    s.publish_state();
    to_value(&status)
}

/// Feeds the last detector poll to the running recording's evaluator and
/// returns an end decision whose grace has run out. Session mutex first,
/// then the detector (the order admission and reloads use).
pub(crate) fn evaluate_auto_stop(s: &Shared) -> Option<crate::autostop::StopDecision> {
    let (decision, changed) = {
        let mut session = lock(&s.session);
        let active = session.as_mut()?;
        let app = active.auto_stop.watched_app().map(str::to_owned);
        let paused = active.handle.status().status == RecordingStatus::Paused;
        let (at, sighting, timing) = {
            let detector = lock(&s.detector);
            let detector = detector.as_ref()?;
            let at = detector.last_observation()?.at;
            let sighting = app.as_deref().and_then(|app| detector.sighting(app));
            (at, sighting, detector.rules().timing())
        };
        let before = active.auto_stop.status(&[]);
        let decided = active.auto_stop.poll(at, sighting.as_ref(), timing, paused);
        let changed = before != active.auto_stop.status(&[]);
        let decision = decided.map(
            |(reason, evidence, mic_held)| crate::autostop::StopDecision {
                session_id: active.handle.session_id().to_owned(),
                generation: active.auto_stop.generation(),
                evidence,
                reason,
                mic_held,
                app_name: active
                    .auto_stop
                    .app()
                    .map(|a| a.app_name.clone())
                    .unwrap_or_default(),
            },
        );
        (decision, changed)
    };
    if changed {
        s.publish_state();
    }
    decision
}

/// A failed detector poll: the running recording's evidence, timers and
/// grace are cleared, and no call is linkable until a poll succeeds.
pub(crate) fn auto_stop_poll_failed(s: &Shared) {
    let had_candidates = !std::mem::take(&mut *lock(&s.auto_stop_candidates)).is_empty();
    let changed = lock(&s.session).as_mut().is_some_and(|active| {
        let before = active.auto_stop.status(&[]);
        active.auto_stop.poll_failed();
        had_candidates || before != active.auto_stop.status(&[])
    });
    if changed {
        s.publish_state();
    }
}

impl Daemon {
    /// Carries out an automatic end decision through the normal Stop and
    /// save, only while it is still current under the session mutex that
    /// takes the recording. A superseded decision does nothing; a failed
    /// stop is reported, never shown as saved.
    pub(crate) async fn auto_stop(&self, decision: crate::autostop::StopDecision) {
        let s = Arc::clone(&self.shared);
        let fenced = decision.clone();
        let outcome = blocking(
            move || match stop_selected(&s, Select::Decision(&fenced), false) {
                None => {
                    // Its countdown may have been cancelled just now.
                    s.publish_state();
                    Ok(Value::Null)
                }
                Some(outcome) => {
                    resume_detections(&s);
                    outcome
                }
            },
        )
        .await;
        match outcome {
            Ok(result) if result.get("job_id").is_some() => {
                self.shared.notify(crate::autostop::saved_notice(&decision))
            }
            Ok(_) => {} // Superseded or discarded before enqueue.
            Err(error) => {
                tracing::warn!(code = %error.code, "automatic stop did not finish");
                self.shared
                    .notify(automatic_stop_failed_notice(&decision.session_id));
            }
        }
    }
}

/// `record.title`: the active session or a stopped one not saved yet.
fn record_title(s: &Arc<Shared>, session_id: &str, title: &str) -> Result<Value, IpcError> {
    let outcome =
        lifecycle::set_session_title(&s.lib, &s.cfg.journal_root(), session_id, title, || {
            // Under the library lock (library → session → stopped list).
            let session = lock(&s.session);
            let active = session
                .as_ref()
                .is_some_and(|a| a.handle.session_id() == session_id);
            let stopped = lock(&s.stopped)
                .entries
                .iter()
                .any(|r| r.session_id == session_id && r.state.is_pending_save());
            if active || stopped {
                Ok(())
            } else {
                Err(lifecycle::stale_session(session_id))
            }
        })
        .map_err(IpcError::from)?;
    if matches!(outcome, SessionTitleOutcome::Saved { .. }) {
        // The title is saved; a session that ended meanwhile just has no
        // panel to update.
        let _ = refresh_session_title(s, session_id);
    }
    to_value(&outcome)
}

/// Read under the title writer's library lock, then update the live state.
fn refresh_session_title(s: &Shared, session_id: &str) -> Result<Value, IpcError> {
    let dir = lifecycle::session_dir(&s.cfg.journal_root(), session_id).map_err(IpcError::from)?;
    let refresh = || {
        let mut session = lock(&s.session);
        let latest = lifecycle::display_recording_title(&s.lib, &dir, session_id);
        let mut known = false;
        if let Some(active) = session
            .as_mut()
            .filter(|a| a.handle.session_id() == session_id)
        {
            active.title.clone_from(&latest);
            // Only an edit of the title is ever followed by a refresh.
            active.title_typed = true;
            known = true;
        }
        if let Some(stopped) = lock(&s.stopped)
            .entries
            .iter_mut()
            .find(|r| r.session_id == session_id)
        {
            stopped.title.clone_from(&latest);
            known = true;
        }
        if !known {
            return Err(lifecycle::stale_session(session_id));
        }
        Ok(latest)
    };
    let title = s.lib.admit(refresh).map_err(IpcError::from)?;
    s.publish_state();
    Ok(json!({ "session_id": session_id, "title": title }))
}

/// `record.discard`: the intent is durable before anything else. An active
/// session then stops at once without a final job; a stopped one is checked
/// against its final commit under the library lock. The journal, jobs and
/// any provisional meeting go in the background ([`spawn_discard_cleanup`]),
/// never turning into a save.
fn discard_recording(s: &Arc<Shared>, session_id: &str) -> Result<Value, IpcError> {
    let root = s.cfg.journal_root();
    let journal = lifecycle::session_dir(&root, session_id).map_err(IpcError::from)?;
    let discarded =
        || json!({ "status": "discarded", "session_id": session_id, "cleanup": "pending" });
    // Active: the intent under the session mutex, so a concurrent Stop either
    // finds it (and queues nothing) or this finds no active session.
    let was_active = {
        let session = lock(&s.session);
        let active = session
            .as_ref()
            .filter(|a| a.handle.session_id() == session_id);
        if let Some(active) = active {
            lifecycle::write_active_discard_intent(&s.lib, &root, session_id)
                .map_err(IpcError::from)?;
            active.discard_requested.store(true, Ordering::Release);
        }
        active.is_some()
    };
    if was_active {
        if let Some(Err(error)) = stop_session(s, Some(session_id), true) {
            tracing::warn!(code = %error.code, "stopping a discarded recording");
        }
        resume_detections(s);
        spawn_discard_cleanup(s, session_id.to_owned());
        return Ok(discarded());
    }
    // Stopped: fenced against the final job's commit by the library lock.
    let saved = s
        .lib
        .write(|tx| {
            if let Some(saved) = lifecycle::session_meetings(tx.library(), &root, session_id)?
                .into_iter()
                .find(|m| m.processing.status == schema::ProcessingStatus::Done)
            {
                return Ok(Some(saved.id));
            }
            // Admission, not a fence: an intent that cannot be looked at is
            // an error here, never "already discarding" (that would answer
            // discarded without writing one).
            if lifecycle::discard_requested(tx.root(), &root, session_id)? {
                return Ok(None);
            }
            let known = lock(&s.stopped)
                .entries
                .iter()
                .any(|r| r.session_id == session_id);
            if !known || lifecycle::publication_blocked(tx.root(), &journal, session_id) {
                return Err(lifecycle::stale_session(session_id));
            }
            lifecycle::replace_discard_intent(tx, &root, session_id, false)?;
            Ok(None)
        })
        .map_err(IpcError::from)?;
    if let Some(meeting_id) = saved {
        return Ok(json!({ "status": "already_saved", "meeting_id": meeting_id }));
    }
    let legacy_journal =
        lifecycle::journal_is_frozen_legacy(&s.lib, &root, session_id).unwrap_or(false);
    mark_discarding(s, session_id, None);
    spawn_discard_cleanup(s, session_id.to_owned());
    if legacy_journal {
        return Ok(json!({
            "status": "left_in_place",
            "session_id": session_id,
            "cleanup": "left_in_place",
            "folder": journal,
            "left_in_place": [{ "path": journal, "reason": "legacy_audio" }],
            "message": broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE,
        }));
    }
    Ok(discarded())
}

/// Finds an already-saved recording meeting (`Done`) for `session_id`, either
/// via the final job's recorded meeting ID or by scanning folders matching the
/// session's start minute.
fn find_saved_session_meeting(
    lib: &Library,
    journal_dir: &std::path::Path,
    session_id: &str,
    started_at: chrono::DateTime<chrono::Utc>,
) -> broscribe_core::Result<Option<schema::Meeting>> {
    if let Some(meeting) = lifecycle::published_session_meeting(lib, journal_dir, session_id)? {
        return Ok(Some(meeting));
    }
    let source_id = format!("recording:{session_id}");
    let prefix = started_at.format("%Y-%m-%d-%H%M").to_string();
    let mut skipped = Vec::new();
    for dir in lib.scan_meeting_folders(&mut skipped)? {
        let matches_prefix = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with(&prefix));
        if !matches_prefix {
            continue;
        }
        if let Ok(meeting) = lib.load_meeting_at(&dir)
            && meeting.source == schema::Source::Recording
            && meeting.source_id.as_deref() == Some(source_id.as_str())
            && meeting.started_at == started_at
            && meeting.processing.status == schema::ProcessingStatus::Done
        {
            return Ok(Some(meeting));
        }
    }
    Ok(None)
}

/// Strictly read-only preview for resolving an unrecovered recording journal
/// (`SavePartial` for `journal_open_chunk_missing`, or `Discard` for
/// `journal_library_unknown` / `journal_open_chunk_missing`). Mutates nothing.
fn preview_journal_resolution(
    s: &Arc<Shared>,
    session_id: &str,
    resolution: JournalResolution,
    library_root: &std::path::Path,
) -> Result<Value, IpcError> {
    s.lib
        .require_confirmed_profile_location()
        .map_err(IpcError::from)?;
    if library_root != s.lib.root() {
        return Err(IpcError::new(
            "library_changed",
            "BroScribe Agent is using a different library.",
        ));
    }
    let root = s.cfg.journal_root();
    let dir = lifecycle::session_dir(&root, session_id).map_err(IpcError::from)?;
    let _journal_ops = lock(&s.journal_ops);
    let _reserved = {
        let session = lock(&s.session);
        s.admit_capture(&session, "Recording recovery")?
    };
    if lock(&s.stopping_sessions).contains(session_id)
        || lifecycle::discard_fenced(s.lib.root(), &root, session_id)
    {
        return Err(lifecycle::stale_session(session_id).into());
    }
    let manifest_path = dir.join(journal::MANIFEST_FILE);
    match std::fs::symlink_metadata(&manifest_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(lifecycle::stale_session(session_id).into());
        }
        Err(e) => return Err(Error::io_at(&manifest_path, e).into()),
    }
    let manifest = journal::load_manifest(&dir).map_err(IpcError::from)?;
    if manifest.session_id != session_id {
        return Err(lifecycle::stale_session(session_id).into());
    }
    if manifest.state == journal::SessionState::Recording
        && manifest.owner_pid != s.probe.current_pid()
        && s.probe.is_alive(manifest.owner_pid)
    {
        return Err(Error::LibraryBusy(
            "Another process may still be writing this recording.".into(),
        )
        .into());
    }
    match resolution {
        JournalResolution::SavePartial => {
            journal::check_library(&manifest, s.lib.root()).map_err(IpcError::from)?;
            let preview =
                journal::inspect_partial_rescue(&dir, s.lib.root()).map_err(IpcError::from)?;
            let already_saved =
                find_saved_session_meeting(&s.lib, &dir, session_id, manifest.started_at)
                    .map_err(IpcError::from)?;
            Ok(json!({
                "session_id": preview.session_id,
                "resolution": JournalResolution::SavePartial,
                "library": s.lib.root(),
                "journal_dir": dir,
                "preview_token": preview.preview_token,
                "missing_chunks": preview.missing_chunks,
                "recoverable_duration_s": preview.recoverable_duration_s,
                "tracks_present": preview.tracks_present,
                "already_saved_meeting_id": already_saved.map(|m| m.id),
                "originals_preserved": true,
            }))
        }
        JournalResolution::Discard => {
            let already_saved =
                find_saved_session_meeting(&s.lib, &dir, session_id, manifest.started_at)
                    .map_err(IpcError::from)?;
            let preview_token = match journal::check_library(&manifest, s.lib.root()) {
                Err(error) if error.code() == journal::LIBRARY_UNKNOWN => None,
                Err(error) => return Err(error.into()),
                Ok(()) => {
                    require_discard_journal_eligible(
                        &s.lib,
                        s.probe.as_ref(),
                        &dir,
                        session_id,
                        already_saved.as_ref(),
                    )
                    .map_err(IpcError::from)?;
                    let (_, token) = journal::capture_discard_proof(&dir, session_id, s.lib.root())
                        .map_err(IpcError::from)?;
                    Some(discard_preview_token(
                        &s.lib,
                        token,
                        already_saved.as_ref(),
                    )?)
                }
            };
            let legacy =
                lifecycle::journal_is_frozen_legacy(&s.lib, &root, session_id).unwrap_or(false);
            let mut out = json!({
                "session_id": session_id,
                "resolution": JournalResolution::Discard,
                "library": s.lib.root(),
                "journal_dir": dir,
                "legacy_audio": legacy,
                "already_saved_meeting_id": already_saved.map(|m| m.id),
                "originals_preserved": legacy,
            });
            if let Some(token) = preview_token {
                out["preview_token"] = json!(token);
            }
            Ok(out)
        }
    }
}

/// Confirms and enqueues a partial rescue final job for a recording journal
/// missing one or more created open chunks. Revalidates the exact
/// `expect_preview` token (covering manifest, WAL, checkpoints, directory
/// identity, missing chunks, and every remaining chunk's identity and full
/// content hash) under daemon and library write locks without modifying any
/// journal file on disk.
fn save_partial_journal(
    s: &Arc<Shared>,
    session_id: &str,
    library_root: &std::path::Path,
    confirmed: bool,
    expect_preview: Option<&str>,
) -> Result<Value, IpcError> {
    if !confirmed {
        return Err(IpcError::new(
            "confirmation_required",
            "Confirm saving the remaining audio first.",
        ));
    }
    let Some(expected_token) = expect_preview.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(IpcError::new(
            "confirmation_required",
            "Preview saving the remaining audio and pass expect_preview first.",
        ));
    };
    s.lib
        .require_confirmed_profile_location()
        .map_err(IpcError::from)?;
    if library_root != s.lib.root() {
        return Err(IpcError::new(
            "library_changed",
            "BroScribe Agent is using a different library.",
        ));
    }
    let root = s.cfg.journal_root();
    let dir = lifecycle::session_dir(&root, session_id).map_err(IpcError::from)?;
    let _journal_ops = lock(&s.journal_ops);
    let _reserved = {
        let session = lock(&s.session);
        s.admit_capture(&session, "Recording recovery")?
    };
    let (mutated, value) = s
        .lib
        .write(|tx| {
            if library_root != tx.root() {
                return Err(Error::Service {
                    code: "library_changed",
                    message: "BroScribe Agent is using a different library.".into(),
                });
            }
            if lock(&s.stopping_sessions).contains(session_id)
                || lifecycle::discard_fenced(tx.root(), &root, session_id)
            {
                return Err(lifecycle::stale_session(session_id));
            }
            let manifest_path = dir.join(journal::MANIFEST_FILE);
            match std::fs::symlink_metadata(&manifest_path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(lifecycle::stale_session(session_id));
                }
                Err(_) => return Err(broscribe_core::confirmation::changed()),
            }
            let manifest = match journal::load_manifest(&dir) {
                Ok(m) => m,
                Err(Error::Io { .. } | Error::Schema(_)) => {
                    return Err(broscribe_core::confirmation::changed());
                }
                Err(e) => return Err(e),
            };
            if manifest.session_id != session_id {
                return Err(lifecycle::stale_session(session_id));
            }
            journal::check_library(&manifest, tx.root())?;
            if manifest.state == journal::SessionState::Recording
                && manifest.owner_pid != s.probe.current_pid()
                && s.probe.is_alive(manifest.owner_pid)
            {
                return Err(Error::LibraryBusy(
                    "Another process may still be writing this recording.".into(),
                ));
            }
            let recovered = journal::recover_partial_in_memory(&dir, tx.root(), expected_token)?;
            let queue = Queue::open(tx.root())?;
            let id = JobId::for_key(RECORD_FINAL_KIND, session_id);
            if let Some(meeting) = find_saved_session_meeting(
                tx.library(),
                &dir,
                session_id,
                recovered.manifest.started_at,
            )? {
                if meeting.processing.missing_audio_gaps.is_empty() {
                    verify_saved_partial_publication(
                        tx,
                        session_id,
                        recovered.manifest.started_at,
                        &meeting.id,
                    )?;
                    return Ok((
                        false,
                        json!({
                            "status": "already_saved",
                            "session_id": session_id,
                            "meeting_id": meeting.id,
                            "originals_preserved": true,
                        }),
                    ));
                }
                if meeting.processing.partial_rescue_token.as_deref() == Some(expected_token)
                    && meeting.processing.missing_audio_gaps == recovered.preview.missing_chunks
                {
                    verify_saved_partial_publication(
                        tx,
                        session_id,
                        recovered.manifest.started_at,
                        &meeting.id,
                    )?;
                    return Ok((
                        false,
                        json!({
                            "status": "already_saved",
                            "session_id": session_id,
                            "meeting_id": meeting.id,
                            "preview_token": expected_token,
                            "missing_chunks": recovered.preview.missing_chunks,
                            "originals_preserved": true,
                        }),
                    ));
                }
                if !schema::partial_rescue_is_strict_improvement(
                    &meeting.processing.missing_audio_gaps,
                    &recovered.preview.missing_chunks,
                    meeting.duration_s,
                    recovered.preview.recoverable_duration_s,
                ) || !schema::partial_rescue_chunks_preserved(
                    &meeting.processing.partial_rescue_chunks,
                    &recovered.chunks,
                ) {
                    return Err(Error::Service {
                        code: broscribe_ipc::recording_words::PARTIAL_RESCUE_REGRESSION,
                        message: broscribe_core::activity::PARTIAL_RESCUE_REGRESSION_CAUSE.into(),
                    });
                }
            }
            let input = RecordJobInput {
                session_id: session_id.to_owned(),
                journal_dir: dir.clone(),
                cutoff: None,
                partial_rescue: Some(PartialRescueInput {
                    preview_token: expected_token.to_owned(),
                    missing_chunks: recovered.preview.missing_chunks.clone(),
                }),
            };
            let input_val = serde_json::to_value(&input)
                .map_err(|e| Error::Internal(format!("serializing partial rescue job: {e}")))?;
            let queued_new = match queue.get(&id) {
                Ok(job) => {
                    if !tx
                        .library()
                        .matches_recording_job_journal(&job, session_id, &dir)
                    {
                        return Err(recording_job_conflict());
                    }
                    if !tx.library().can_run_job(&job) {
                        return Err(Error::LibraryBusy(format!(
                            "{} belongs to another or unknown profile",
                            job.id
                        )));
                    }
                    if !final_job_is_finished(&job) && job.state != JobState::Failed {
                        let same_token = job
                            .input
                            .get("partial_rescue")
                            .and_then(|v| v.get("preview_token"))
                            .and_then(Value::as_str)
                            == Some(expected_token);
                        if same_token {
                            false
                        } else {
                            return Err(Error::LibraryBusy(
                                "A recording job for this session is already active.".into(),
                            ));
                        }
                    } else {
                        queue.restart_finished(tx, RECORD_FINAL_KIND, session_id, input_val)?;
                        true
                    }
                }
                Err(Error::NotFound(_)) => {
                    queue.enqueue(tx, RECORD_FINAL_KIND, session_id, input_val)?;
                    true
                }
                Err(e) => return Err(e),
            };
            Ok((
                queued_new,
                json!({
                    "status": "queued",
                    "session_id": session_id,
                    "job_id": id.as_str(),
                    "preview_token": expected_token,
                    "missing_chunks": recovered.preview.missing_chunks,
                    "originals_preserved": true,
                }),
            ))
        })
        .map_err(IpcError::from)?;
    if mutated {
        s.publish_state();
    }
    Ok(value)
}

/// Verifies that an already-saved recording (`meeting.json`, `meeting.md`,
/// search index, and published AAC file digest/ledger mark) is genuinely
/// intact on disk before `save_partial_journal` may report `"already_saved"`.
/// Never touches the original journal; returns `recording_save_unverified` on
/// any missing or corrupted publication artifact.
fn verify_saved_partial_publication(
    tx: &mut broscribe_core::WriteTx<'_>,
    session_id: &str,
    started_at: chrono::DateTime<chrono::Utc>,
    id: &broscribe_core::MeetingId,
) -> broscribe_core::Result<()> {
    use broscribe_core::{
        activity::{FINAL_SAVE_AUDIO_MISSING, FINAL_SAVE_KEPT_CAPTURE},
        cleanup,
        index::Index,
        ledger::{Owner, Store},
        ops,
        paths::{MEETING_JSON, MEETING_MD},
        render::{MeetingMdIdentity, is_pending_meeting_md, read_meeting_md_identity},
        schema::{Handling, ProcessingStatus, RecordingState, Source},
    };
    let blocked = |reason: &str| Error::Service {
        code: "recording_save_unverified",
        message: format!("{FINAL_SAVE_KEPT_CAPTURE} {reason}"),
    };
    let meeting_problem =
        || blocked("The saved meeting could not be verified. Restore it and try again.");
    let dir = tx.meeting_dir(id).map_err(|_| meeting_problem())?;
    let meeting = tx
        .library()
        .load_meeting_at(&dir)
        .map_err(|_| meeting_problem())?;
    if !cleanup::regular_file(&dir.join(MEETING_JSON)).map_err(|_| meeting_problem())?
        || meeting.id != *id
        || meeting.source != Source::Recording
        || meeting.source_id.as_deref() != Some(&format!("recording:{session_id}"))
        || meeting.started_at != started_at
        || meeting.processing.status != ProcessingStatus::Done
    {
        return Err(meeting_problem());
    }
    let md = dir.join(MEETING_MD);
    let md_problem = || {
        blocked(
            "The saved meeting.md could not be verified. Check the meeting folder and try again.",
        )
    };
    let missing_md = !cleanup::present(&md).map_err(|_| md_problem())?;
    let own_pending_md = !missing_md
        && cleanup::regular_file(&md).map_err(|_| md_problem())?
        && is_pending_meeting_md(&md, id, meeting.started_at).map_err(|_| md_problem())?;
    if missing_md || own_pending_md {
        tx.save_meeting(&meeting).map_err(|_| md_problem())?;
    }
    if !cleanup::regular_file(&md).map_err(|_| md_problem())?
        || !read_meeting_md_identity(&md)
            .is_ok_and(|found| found == Some(MeetingMdIdentity::of(&meeting)))
    {
        return Err(md_problem());
    }
    let index_problem = || {
        blocked(
            "The search index still needs repair. Choose Repair index in Library and try again.",
        )
    };
    Index::repair_meeting(tx, &meeting, &dir).map_err(|_| index_problem())?;
    let audio_problem = || blocked(FINAL_SAVE_AUDIO_MISSING);
    if let Some(recording) = &meeting.recording {
        if recording.state == RecordingState::Deleted {
            return Ok(());
        }
        if recording.handling != Handling::Reference
            && recording.path.components().count() == 1
            && recording.path.file_name().is_some()
        {
            let store = Store::library(tx.root());
            let owner = Owner::Meeting(id.clone());
            if !store.awaiting_repair(&store.file(&owner)) {
                let _ = store.relocate_meeting(id, &dir);
            }
            if lifecycle::verified_saved_recording(tx.root(), &dir, &meeting).is_some() {
                if recording.state == RecordingState::Missing {
                    let mut index = Index::open(tx.root()).map_err(|_| index_problem())?;
                    if !ops::restore_recording_available(tx, &mut index, id, recording)
                        .map_err(|_| index_problem())?
                    {
                        return Err(audio_problem());
                    }
                }
                return Ok(());
            }
        }
    }
    Err(audio_problem())
}

/// Bind consent to the saved partial as well as the journal. If the meeting
/// disappears, its old token cannot authorize discarding an unsaved recording.
fn discard_preview_token(
    lib: &Library,
    journal_token: String,
    saved_meeting: Option<&schema::Meeting>,
) -> broscribe_core::Result<String> {
    let Some(meeting) = saved_meeting else {
        return Ok(journal_token);
    };
    let unverified = || Error::Service {
        code: broscribe_ipc::recording_words::SAVED_AUDIO_UNVERIFIED,
        message: "BroScribe couldn’t verify the audio saved with the meeting. The original files \
            were kept. Restore the saved audio before trying to discard the originals again."
            .into(),
    };
    let dir = lib.meeting_dir(&meeting.id).map_err(|_| unverified())?;
    let recording =
        lifecycle::verified_saved_recording(lib.root(), &dir, meeting).ok_or_else(unverified)?;
    broscribe_core::confirmation::digest(&(
        journal_token,
        &meeting.id,
        &recording.path,
        &recording.sha256,
    ))
}

fn require_discard_journal_eligible(
    lib: &Library,
    probe: &dyn ProcessProbe,
    dir: &std::path::Path,
    session_id: &str,
    saved_meeting: Option<&schema::Meeting>,
) -> broscribe_core::Result<()> {
    let missing_open = journal::has_missing_created_open_chunk(dir, lib.root())?;
    let partial_saved = saved_meeting.is_some_and(|m| !m.processing.missing_audio_gaps.is_empty());
    if !missing_open && !partial_saved {
        return Err(lifecycle::stale_session(session_id));
    }
    if lifecycle::journal_finalization_busy(lib, probe, dir, session_id)? {
        return Err(Error::LibraryBusy(
            "Wait for the queued or running recording job to finish, then preview the discard again.".into(),
        ));
    }
    Ok(())
}

/// Discard a journal that predates library identity (`journal_library_unknown`),
/// an unrecovered journal missing a created open chunk, or the journal of a
/// saved partial meeting. The open library, manifest, proof token and capture
/// ownership are rechecked before writing anything.
fn discard_legacy_journal(
    s: &Arc<Shared>,
    session_id: &str,
    library_root: &std::path::Path,
    confirmed: bool,
    expect_preview: Option<&str>,
) -> Result<Value, IpcError> {
    if !confirmed {
        return Err(IpcError::new(
            "confirmation_required",
            "Confirm the journal resolution first.",
        ));
    }
    if library_root != s.lib.root() {
        return Err(IpcError::new(
            "library_changed",
            "BroScribe Agent is using a different library.",
        ));
    }
    let root = s.cfg.journal_root();
    let dir = lifecycle::session_dir(&root, session_id).map_err(IpcError::from)?;
    let journal_ops = lock(&s.journal_ops);
    let reserved = {
        let session = lock(&s.session);
        s.admit_capture(&session, "Recording recovery")?
    };
    let mut discard_write_attempted = false;
    let discarded = s.lib.write(|tx| {
        let manifest = journal::load_manifest(&dir)?;
        if manifest.session_id != session_id
            || lock(&s.stopping_sessions).contains(session_id)
            || lifecycle::discard_fenced(tx.root(), &root, session_id)
        {
            return Err(lifecycle::stale_session(session_id));
        }
        if manifest.state == journal::SessionState::Recording
            && manifest.owner_pid != s.probe.current_pid()
            && s.probe.is_alive(manifest.owner_pid)
        {
            return Err(Error::LibraryBusy(
                "Another process may still be writing this recording.".into(),
            ));
        }
        let (journal_only, proof) = match journal::check_library(&manifest, tx.root()) {
            Err(error) if error.code() == journal::LIBRARY_UNKNOWN => (true, None),
            Err(error) => return Err(error),
            Ok(()) => {
                let saved_meeting = find_saved_session_meeting(
                    tx.library(),
                    &dir,
                    session_id,
                    manifest.started_at,
                )?;
                require_discard_journal_eligible(
                    tx.library(),
                    s.probe.as_ref(),
                    &dir,
                    session_id,
                    saved_meeting.as_ref(),
                )?;
                let Some(expected_token) = expect_preview.map(str::trim).filter(|t| !t.is_empty())
                else {
                    return Err(Error::Service {
                        code: "confirmation_required",
                        message: "Preview discarding this recording journal and pass expect_preview first.".into(),
                    });
                };
                let (captured_proof, live_token) =
                    match journal::capture_discard_proof(&dir, session_id, tx.root()) {
                        Ok(pair) => pair,
                        Err(Error::Io { .. } | Error::Schema(_)) => {
                            return Err(broscribe_core::confirmation::changed());
                        }
                        Err(e) => return Err(e),
                    };
                let live_token = discard_preview_token(tx.library(), live_token, saved_meeting.as_ref())?;
                if live_token != expected_token {
                    return Err(broscribe_core::confirmation::changed());
                }
                (saved_meeting.is_some(), Some(captured_proof))
            }
        };
        discard_write_attempted = true;
        lifecycle::replace_discard_intent_with_proof(tx, &root, session_id, journal_only, proof)
    });
    if let Err(error) = discarded {
        // A failed sync or write may have already published the discard intent.
        if discard_write_attempted && lifecycle::discard_fenced(s.lib.root(), &root, session_id) {
            {
                let _session = lock(&s.session);
                set_discarding(s, session_id, None);
                drop(reserved);
            }
            withdraw_failed_recording(s, session_id);
            s.publish_state();
            sweep_due_within(s, Duration::ZERO);
            drop(journal_ops);
            retry_journal_recovery(s);
        } else {
            drop(reserved);
            sweep_due_within(s, Duration::ZERO);
            drop(journal_ops);
        }
        return Err(error.into());
    }
    lock(&s.journal_issues).retain(|issue| issue.session_id != session_id);
    let legacy_journal =
        lifecycle::journal_is_frozen_legacy(&s.lib, &root, session_id).unwrap_or(true);
    {
        let _session = lock(&s.session);
        set_discarding(s, session_id, None);
        drop(reserved);
    }
    withdraw_failed_recording(s, session_id);
    s.publish_state();
    drop(journal_ops);
    spawn_discard_cleanup(s, session_id.to_owned());
    if legacy_journal {
        Ok(json!({
            "status": "left_in_place",
            "session_id": session_id,
            "cleanup": "left_in_place",
            "folder": dir,
            "left_in_place": [{ "path": dir, "reason": "legacy_audio" }],
            "message": broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE,
        }))
    } else {
        Ok(json!({ "status": "discarded", "session_id": session_id, "cleanup": "pending" }))
    }
}

/// Shows `session_id` as discarding in the stopped list (adding it when the
/// stop raced the discard).
fn mark_discarding(s: &Shared, session_id: &str, entry: Option<StoppedRecording>) {
    set_discarding(s, session_id, entry);
    withdraw_failed_recording(s, session_id);
    s.publish_state();
}

/// [`mark_discarding`] without publishing: for callers holding the session
/// mutex, which publish once they released it. Unconditionally advances
/// `discard_gen` and `session_discard_gen[session_id]` across all arms so
/// stale refresh checks never clobber a newer discard request.
fn set_discarding(s: &Shared, session_id: &str, entry: Option<StoppedRecording>) {
    let mut store = lock(&s.stopped);
    store.discard_gen += 1;
    let discard_gen = store.discard_gen;
    store
        .session_discard_gen
        .insert(session_id.to_owned(), discard_gen);
    match store
        .entries
        .iter_mut()
        .find(|r| r.session_id == session_id)
    {
        Some(r) if r.state.is_pending_save() => {
            r.state = StoppedRecordingState::Discarding {
                inspection_error: None,
            };
        }
        Some(_) => {}
        None => store
            .entries
            .push(entry.unwrap_or_else(|| new_discarding(session_id, None))),
    }
}

fn new_discarding(session_id: &str, inspection_error: Option<String>) -> StoppedRecording {
    StoppedRecording {
        session_id: session_id.to_owned(),
        title: None,
        tags: Vec::new(),
        stopped_at: chrono::Utc::now(),
        stop_reason: None,
        frozen_journal_folder: None,
        state: StoppedRecordingState::Discarding { inspection_error },
    }
}

/// Updates the discard inspection error in-place without publishing state;
/// returns whether `s.stopped` changed.
fn update_discard_inspection(s: &Shared, session_id: &str, problem: Option<String>) -> bool {
    let mut store = lock(&s.stopped);
    match store
        .entries
        .iter_mut()
        .find(|r| r.session_id == session_id)
    {
        Some(r)
            if !r.state.is_pending_save()
                && r.state.discard_inspection_error() != problem.as_deref() =>
        {
            r.state = StoppedRecordingState::Discarding {
                inspection_error: problem,
            };
            true
        }
        // Startup can discover a blocked discard before rebuilding the list.
        None if problem.is_some() => {
            store.discard_gen += 1;
            let discard_gen = store.discard_gen;
            store
                .session_discard_gen
                .insert(session_id.to_owned(), discard_gen);
            store.entries.push(new_discarding(session_id, problem));
            true
        }
        _ => false,
    }
}

fn delete_options(s: &Shared) -> DeleteOptions {
    DeleteOptions {
        journal_root: s.cfg.journal_root(),
        cache_dir: Some(s.cfg.cache_dir.clone()),
    }
}

/// Run one explicit discard cleanup attempt.
fn discard_cleanup(s: &Arc<Shared>, session_id: &str) -> broscribe_core::Result<bool> {
    let _journal_ops = lock(&s.journal_ops);
    let root = s.cfg.journal_root();
    let dir = lifecycle::session_dir(&root, session_id)?;
    if !lifecycle::discard_requested(s.lib.root(), &root, session_id)? {
        return Ok(false);
    }
    let legacy = lifecycle::is_legacy_discard(&root, session_id)?;
    let bound_library = lifecycle::discard_library(&root, session_id)?;
    let manifest = if !legacy
        && bound_library.is_none()
        && broscribe_core::cleanup::present(&dir.join(journal::MANIFEST_FILE))?
    {
        let manifest = journal::load_manifest(&dir)?;
        journal::check_library(&manifest, s.lib.root())?;
        Some(manifest)
    } else {
        if bound_library
            .as_deref()
            .is_some_and(|library| library != s.lib.root())
        {
            return Err(Error::Service {
                code: journal::LIBRARY_MISMATCH,
                message: "the discard request belongs to another library".into(),
            });
        }
        journal::load_manifest(&dir).ok()
    };
    let active = lock(&s.session)
        .as_ref()
        .is_some_and(|a| a.handle.session_id() == session_id);
    let stopping = lock(&s.stopping_sessions).contains(session_id);
    let title = lifecycle::display_recording_title(&s.lib, &dir, session_id);
    let report = lifecycle::discard_session(
        &s.lib,
        s.probe.as_ref(),
        &delete_options(s),
        session_id,
        lifecycle::CaptureOwnership::Agent {
            live: active || stopping,
        },
    );
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            // Exit path 1: discard_session failed.
            let inspection_changed = update_discard_inspection(s, session_id, None);
            drop(_journal_ops);
            let (reranked, _) = scheduler::rerank_queued_stopped(s);
            if inspection_changed || reranked {
                s.publish_state();
            }
            kick_queue(s);
            return Err(error);
        }
    };
    if report.complete {
        let recording_remains = report.saved_meeting.is_none() && !journal_gone(&dir);
        let mut receipt_recorded = false;
        if !report.left_in_place.is_empty() {
            let mut retained = lock(&s.discard_results);
            retained.insert(
                session_id.to_owned(),
                DiscardResult {
                    receipt: DiscardReceipt {
                        title,
                        started_at: manifest.map(|manifest| manifest.started_at),
                        completed_at: schema::now(),
                        recording_remains,
                    },
                    items: report.left_in_place,
                },
            );
            if retained.len() > SAVED_RECORDINGS_MAX {
                let oldest = retained
                    .iter()
                    .min_by_key(|(_, result)| result.receipt.completed_at)
                    .map(|(id, _)| id.clone())
                    .unwrap();
                retained.remove(&oldest);
            }
            receipt_recorded = true;
        }
        if recording_remains {
            // Exit path 2: Keep recording / partial discard left the recording in place.
            let outcome = refresh_stopped_locked(s, &_journal_ops);
            drop(_journal_ops);
            let (reranked, _) = scheduler::rerank_queued_stopped(s);
            if receipt_recorded || outcome.changed || reranked {
                s.publish_state();
            }
            if outcome.retry {
                retry_journal_recovery(s);
            }
            kick_queue(s);
            return Ok(false);
        }
        // Exit path 3: discard completed (or meeting had already been saved).
        let saved_meeting = report.saved_meeting;
        {
            let mut store = lock(&s.stopped);
            if store.remove_session(session_id) || saved_meeting.is_some() {
                store.saved_gen += 1;
            }
            if let Some(meeting) = saved_meeting.as_ref() {
                let mut saved = lock(&s.saved);
                push_saved_entry(&mut saved, session_id, meeting.to_string(), None);
            }
        }
        lock(&s.journal_issues).retain(|issue| issue.session_id != session_id);
        if saved_meeting.is_some() {
            withdraw_failed_recording(s, session_id);
        }
        drop(_journal_ops);
        let _ = scheduler::rerank_queued_stopped(s);
        s.publish_state();
        kick_queue(s);
    } else {
        // Exit path 4: partial / pending discard left for manual retry.
        // What keeps it pending, in plain words with the one instruction;
        // Activity lists it too, with Try again.
        let problem = report
            .pending
            .as_ref()
            .filter(|entry| entry.wait_message().is_none())
            .map(|entry| entry.message());
        if problem.is_some() {
            tracing::warn!(
                failures = report.failures.len(),
                "discarded recording cleanup needs attention"
            );
        }
        let inspection_changed = update_discard_inspection(s, session_id, problem);
        drop(_journal_ops);
        let (reranked, _) = scheduler::rerank_queued_stopped(s);
        if inspection_changed || reranked {
            s.publish_state();
        }
        kick_queue(s);
    }
    Ok(report.complete)
}

/// Run the first discard attempt off the capture path.
fn spawn_discard_cleanup(s: &Arc<Shared>, session_id: String) {
    let s = Arc::clone(s);
    let attempt = move || {
        if let Err(error) = discard_cleanup(&s, &session_id) {
            tracing::warn!(code = error.code(), "cleaning up a discarded recording");
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn_blocking(attempt);
        }
        Err(_) => attempt(),
    }
}

fn maintain_lifecycle(s: &Arc<Shared>) {
    if !s.lib.profile_location_confirmed() {
        return;
    }
    if let Err(error) =
        lifecycle::register_legacy_removals(&s.lib, s.probe.as_ref(), &delete_options(s))
    {
        tracing::warn!(code = error.code(), "listing earlier removals");
    }
    retire_absent_discards(s);
    register_interrupted_discards(s);
    let mut swept_provisional = false;
    if let Ok(Some(queue)) = broscribe_core::queue::Queue::open_existing(s.lib.root()) {
        match s
            .lib
            .write(|tx| queue.sweep_superseded_provisional(tx, s.probe.as_ref()))
        {
            Ok(removed) => swept_provisional = removed > 0,
            Err(error) => tracing::debug!(
                code = error.code(),
                "could not sweep superseded provisional recording jobs"
            ),
        }
    }
    let outcome = refresh_stopped_inner(s);
    let (reranked, _) = scheduler::rerank_queued_stopped(s);
    if outcome.changed || reranked {
        s.publish_state();
    }
    if outcome.retry {
        retry_journal_recovery(s);
    }
    if outcome.kick || outcome.requeued || swept_provisional {
        kick_queue(s);
    }
}

/// Registers interrupted discard intents as pending removals in one batched
/// write transaction (1 `discard_intents`, 1 pre-filter `DiscardStatusBatch`,
/// 1 writer-lock-fresh `DiscardStatusBatch` + `pending_entries` index +
/// `cleanup::put_pending_batch`).
fn register_interrupted_discards(s: &Shared) {
    use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

    let root = s.cfg.journal_root();
    let sessions = match lifecycle::discard_intents(&root) {
        Ok(sessions) if sessions.is_empty() => return,
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::warn!(code = error.code(), "listing discarded recordings");
            return;
        }
    };
    let _journal_ops = lock(&s.journal_ops);
    let pre_discards = DiscardStatusBatch::load(s.lib.root(), &root);
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    for session_id in sessions {
        let dir = match lifecycle::session_dir(&root, &session_id) {
            Ok(dir) => dir,
            Err(error) => {
                tracing::warn!(code = error.code(), "listing an interrupted discard");
                continue;
            }
        };
        match pre_discards.discard_requested(&session_id) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(code = error.code(), "listing an interrupted discard");
                continue;
            }
        }
        let legacy = match lifecycle::is_legacy_discard(&root, &session_id) {
            Ok(v) => v,
            Err(error) => {
                tracing::warn!(code = error.code(), "listing an interrupted discard");
                continue;
            }
        };
        let bound_library = match lifecycle::discard_library(&root, &session_id) {
            Ok(v) => v,
            Err(error) => {
                tracing::warn!(code = error.code(), "listing an interrupted discard");
                continue;
            }
        };
        if !legacy && bound_library.is_none() {
            match cleanup::present(&dir.join(journal::MANIFEST_FILE)) {
                Ok(true) => {
                    let check = journal::load_manifest(&dir)
                        .and_then(|manifest| journal::check_library(&manifest, s.lib.root()));
                    if let Err(error) = check {
                        tracing::warn!(code = error.code(), "listing an interrupted discard");
                        continue;
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(code = error.code(), "listing an interrupted discard");
                    continue;
                }
            }
        } else if bound_library
            .as_deref()
            .is_some_and(|library| library != s.lib.root())
        {
            tracing::warn!(
                code = journal::LIBRARY_MISMATCH,
                "listing an interrupted discard"
            );
            continue;
        }
        candidates.push((session_id, dir));
    }
    if candidates.is_empty() {
        return;
    }
    let write_res = s.lib.write(|tx| {
        let fresh_discards = DiscardStatusBatch::load(tx.root(), &root);
        let existing_pending = cleanup::pending_entries(tx.root())?;
        let mut existing_sessions: HashSet<String> = HashSet::new();
        let mut owned_intents: HashSet<PathBuf> = HashSet::new();
        for entry in &existing_pending {
            match &entry.target {
                Target::Session(id) => {
                    existing_sessions.insert(id.clone());
                }
                Target::Meeting(_) => {
                    for item in &entry.items {
                        owned_intents.insert(item.path.clone());
                    }
                }
                _ => {}
            }
        }
        let mut to_put: Vec<PendingEntry> = Vec::new();
        for (session_id, dir) in candidates {
            let intent = match lifecycle::discard_intent_path(&root, &session_id) {
                Ok(path) => path,
                Err(error) => {
                    tracing::warn!(code = error.code(), "listing an interrupted discard");
                    continue;
                }
            };
            match fresh_discards.discard_requested(&session_id) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(code = error.code(), "listing an interrupted discard");
                    continue;
                }
            }
            if existing_sessions.contains(&session_id) || owned_intents.contains(&intent) {
                continue;
            }
            let dir_present = match cleanup::present(&dir) {
                Ok(present) => present,
                Err(error) => {
                    tracing::warn!(code = error.code(), "listing an interrupted discard");
                    continue;
                }
            };
            let frozen_legacy = if dir_present {
                match lifecycle::journal_is_frozen_legacy(tx.library(), &root, &session_id) {
                    Ok(v) => v,
                    Err(error) => {
                        tracing::warn!(code = error.code(), "listing an interrupted discard");
                        continue;
                    }
                }
            } else {
                false
            };
            let review = !frozen_legacy
                && dir_present
                && lifecycle::unbound_legacy_discard(&root, &session_id).unwrap_or(false);
            to_put.push(PendingEntry {
                target: Target::Session(session_id.clone()),
                title: lifecycle::display_recording_title(tx.library(), &dir, &session_id),
                items: vec![PendingItem {
                    path: dir,
                    reason: if frozen_legacy {
                        Doubt::LegacyCapture
                    } else if review {
                        Doubt::ConfirmDiscard
                    } else {
                        Doubt::Waiting
                    },
                }],
                advice: if frozen_legacy {
                    "Delete it yourself if you no longer need it, or choose Keep recording to save it as a meeting."
                } else if review {
                    cleanup::DISCARD_CONFIRM_ADVICE
                } else {
                    "Choose Try again to finish discarding this recording."
                }
                .into(),
                at: schema::now(),
                profile: None,
                origin_profile: None,
                dismissed_at: None,
                identity: Default::default(),
                capture_files: None,
                delete_now: false,
                untouched: false,
                preview_only: false,
            });
        }
        if !to_put.is_empty() {
            cleanup::put_pending_batch(tx, &to_put)?;
        }
        Ok(())
    });
    if let Err(error) = write_res {
        tracing::warn!(code = error.code(), "listing an interrupted discard");
    }
}

/// The stopped list after a restart: every stopped journal not saved yet,
/// discarding ones included. A journal kept after its recording was saved
/// (its completion marker names its capture) stays out of the list even
/// with a discard intent. An unreadable intent for an unfinished recording
/// stays listed (discarding; [`intent_issues_in`] reports it as needing attention)
/// rather than being dropped, and a folder that cannot be listed is logged.
fn rebuild_stopped(s: &Shared) {
    let root = s.cfg.journal_root();
    let sessions = journal::list_sessions(&root).unwrap_or_else(|error| {
        tracing::warn!(code = error.code(), "listing stopped recordings");
        Vec::new()
    });
    let discards = DiscardStatusBatch::load(s.lib.root(), &root);
    let queue_res = Queue::open_existing(s.lib.root());
    let blocked: HashSet<_> = sessions
        .iter()
        .filter(|session| journal::check_library(&session.manifest, s.lib.root()).is_err())
        .map(|session| session.manifest.session_id.clone())
        .collect();
    let mut stopped = Vec::new();
    let mut stopped_ids: HashSet<String> = HashSet::new();
    for journal in sessions {
        if journal.manifest.stop_reason.as_deref() == Some("start_failed")
            || blocked.contains(&journal.manifest.session_id)
            || final_save_finished_in(s, &queue_res, &journal.manifest.session_id, &journal.dir)
        {
            continue;
        }
        let discarding = discards.discard_fenced(&journal.manifest.session_id);
        stopped_ids.insert(journal.manifest.session_id.clone());
        stopped.push(stopped_journal(
            s,
            &journal.dir,
            &journal.manifest,
            discarding,
        ));
    }
    let intents = lifecycle::discard_intents(&root).unwrap_or_else(|error| {
        tracing::warn!(code = error.code(), "listing discarded recordings");
        Vec::new()
    });
    for id in intents {
        // An intent that cannot be read may be a legacy discard: listed.
        if discards.discard_requested(&id).unwrap_or(true)
            && (!blocked.contains(&id) || lifecycle::is_legacy_discard(&root, &id).unwrap_or(true))
            && !stopped_ids.contains(&id)
            && !retained_saved(&root.join(&id))
        {
            stopped_ids.insert(id.clone());
            stopped.push(new_discarding(&id, None));
        }
    }
    {
        let mut store = lock(&s.stopped);
        let prev_errors: HashMap<String, String> = store
            .entries
            .iter()
            .filter_map(|previous| {
                previous
                    .state
                    .discard_inspection_error()
                    .map(|err| (previous.session_id.clone(), err.to_owned()))
            })
            .collect();
        for entry in &mut stopped {
            if let StoppedRecordingState::Discarding { inspection_error } = &mut entry.state {
                *inspection_error = prev_errors.get(&entry.session_id).cloned();
            }
        }
        *lock(&s.rebuilt_stopped) = stopped
            .iter()
            .map(|entry| entry.session_id.clone())
            .collect();
        store.entries = stopped;
    }
    s.publish_state();
}

fn stopped_journal(
    s: &Shared,
    dir: &std::path::Path,
    manifest: &journal::SessionManifest,
    discarding: bool,
) -> StoppedRecording {
    let title = lifecycle::recording_title(&s.lib, dir, &manifest.session_id)
        .0
        .map(|title| title.title)
        .or_else(|| manifest.meta.title.clone());
    let frozen = !discarding
        && lifecycle::journal_is_frozen_legacy(&s.lib, &s.cfg.journal_root(), &manifest.session_id)
            .unwrap_or(false);
    StoppedRecording {
        frozen_journal_folder: frozen.then(|| dir.to_owned()),
        state: if discarding {
            StoppedRecordingState::Discarding {
                inspection_error: None,
            }
        } else {
            StoppedRecordingState::Queued { ahead: 0 }
        },
        session_id: manifest.session_id.clone(),
        title,
        tags: manifest.meta.tags.clone(),
        stopped_at: manifest.stopped_at.unwrap_or_else(chrono::Utc::now),
        stop_reason: interrupted_stop(manifest.stop_reason.as_deref()).map(str::to_owned),
    }
}

/// Whether the journal in `dir` was kept after its recording was saved; one
/// whose marker cannot be read is not.
fn retained_saved(dir: &std::path::Path) -> bool {
    matches!(lifecycle::retained_journal_is_finished(dir), Ok(true))
}

/// Whether the journal in `dir` is proven gone (its manifest is not
/// there); one that cannot be looked at is not.
fn journal_gone(dir: &std::path::Path) -> bool {
    matches!(lifecycle::journal_manifest_present(dir), Ok(false))
}

/// Whether capture `session` (journal `dir`) is proven finished using a
/// pre-opened queue result.
fn final_save_finished_in(
    s: &Shared,
    queue: &broscribe_core::Result<Option<Queue>>,
    session: &str,
    dir: &std::path::Path,
) -> bool {
    (journal_gone(dir) || retained_saved(dir)) && !unfinished_final_job_in(s, queue, session, dir)
}

/// Whether capture `session` (journal `dir`) is proven finished: its journal
/// is gone or kept with its proven completion, and this journal's final job,
/// if any, is done. The one check before a session shows as Saved.
fn final_save_finished(s: &Shared, session: &str, dir: &std::path::Path) -> bool {
    (journal_gone(dir) || retained_saved(dir)) && !unfinished_final_job(s, session, dir)
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct RefreshStoppedOutcome {
    changed: bool,
    requeued: bool,
    kick: bool,
    retry: bool,
}

/// Moves stopped entries whose final save has finished to `saved` or drops
/// them; discarding ones leave once cleaned up.
/// A journal that cannot be looked at keeps its row.
fn refresh_stopped(s: &Arc<Shared>) {
    let outcome = refresh_stopped_inner(s);
    if outcome.changed {
        s.publish_state();
    }
    if outcome.retry {
        retry_journal_recovery(s);
    }
    if outcome.kick || outcome.requeued {
        kick_queue(s);
    }
}

fn refresh_stopped_inner(s: &Shared) -> RefreshStoppedOutcome {
    let journal_ops = lock(&s.journal_ops);
    refresh_stopped_locked(s, &journal_ops)
}

#[cfg(test)]
thread_local! {
    static REFRESH_STOPPED_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SET_STOPPED_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn refresh_stopped_locked(s: &Shared, journal_ops: &MutexGuard<'_, ()>) -> RefreshStoppedOutcome {
    let root = s.cfg.journal_root();
    let mut outcome = RefreshStoppedOutcome::default();
    let snapshot: Vec<(String, bool, bool, u64, u64)> = {
        let store = lock(&s.stopped);
        store
            .entries
            .iter()
            .map(|r| {
                #[cfg(test)]
                REFRESH_STOPPED_VISITS.set(REFRESH_STOPPED_VISITS.get() + 1);
                let retry_gen = generation(&store.session_retry_gen, &r.session_id);
                let discard_gen = generation(&store.session_discard_gen, &r.session_id);
                (
                    r.session_id.clone(),
                    r.state.is_pending_save(),
                    is_recovery_placeholder(&r.state),
                    retry_gen,
                    discard_gen,
                )
            })
            .collect()
    };
    if snapshot.is_empty() {
        return outcome;
    }
    let discards_before = DiscardStatusBatch::load(s.lib.root(), &root);
    let queue_before = Queue::open_existing(s.lib.root());
    let mut gone: Vec<(String, bool, bool, u64, u64)> = Vec::new();
    for (id, is_pending, is_placeholder, retry_gen, discard_gen) in snapshot {
        let recovering = is_placeholder && lifecycle::has_discard_intent(&root, &id);
        let discarding = !is_pending || recovering;
        let resolved = if discarding {
            matches!(discards_before.discard_requested(&id), Ok(false))
        } else {
            final_save_finished_in(s, &queue_before, &id, &root.join(&id))
        };
        if resolved {
            gone.push((id, discarding, is_placeholder, retry_gen, discard_gen));
        }
    }
    if gone.is_empty() {
        return outcome;
    }
    let needs_sweep = gone
        .iter()
        .any(|(id, discarded, _, _, _)| *discarded && !journal_gone(&root.join(id)));
    if needs_sweep {
        match sweep_orphans_locked(s, journal_ops) {
            Ok(Some(swept)) => {
                outcome.changed |= swept.issues_changed || swept.stopped_changed;
                outcome.requeued |= swept.requeued;
                outcome.kick |= true;
                outcome.retry |= swept.retry;
            }
            Ok(None) => {
                outcome.retry = true;
            }
            Err(error) => {
                outcome.retry = true;
                tracing::warn!(
                    code = error.code(),
                    "recovering a recording after dismissal"
                );
            }
        }
    }
    let discards_after = DiscardStatusBatch::load(s.lib.root(), &root);
    let queue_after = Queue::open_existing(s.lib.root());
    let gone_ids: Vec<String> = gone.iter().map(|(id, _, _, _, _)| id.clone()).collect();
    let mut saved = saved_meetings(s, &gone_ids);

    let mut replacements: HashMap<String, (StoppedRecording, bool, u64, u64)> = HashMap::new();
    let mut retire_obsolete_discard: HashMap<String, (bool, u64, u64)> = HashMap::new();
    let mut ensure_library_issues: HashMap<String, String> = HashMap::new();
    let mut to_remove: HashMap<String, (u64, u64)> = HashMap::new();
    let mut to_save: Vec<(String, String, Option<String>)> = Vec::new();
    let mut clear_issues: HashSet<String> = HashSet::new();

    for (id, discarding, is_placeholder, snap_retry_gen, snap_discard_gen) in gone {
        let meeting = saved.remove(&id);
        if discarding {
            let dir = root.join(&id);
            if meeting.is_none() && !journal_gone(&dir) && !retained_saved(&dir) {
                // Required by `cleanup::unchecked_inspections` audit.
                #[allow(clippy::single_match)]
                match journal::load_manifest(&dir) {
                    Ok(manifest) => match journal::check_library(&manifest, s.lib.root()) {
                        Ok(()) => {
                            if matches!(discards_after.discard_requested(&id), Ok(false)) {
                                let mut row = stopped_journal(s, &dir, &manifest, false);
                                let job_id = JobId::for_key(RECORD_FINAL_KIND, &id);
                                // Required by `cleanup::unchecked_inspections` audit.
                                #[allow(clippy::redundant_pattern_matching)]
                                let has_job = match &queue_after {
                                    Ok(Some(queue)) => match queue.get(&job_id) {
                                        Ok(_) => true,
                                        Err(_) => false,
                                    },
                                    Ok(None) | Err(_) => false,
                                };
                                if !has_job {
                                    row.state = StoppedRecordingState::Retrying {
                                        attempts: 0,
                                        retry_in_s: s.cfg.poll_every.as_secs(),
                                        error: None,
                                    };
                                }
                                replacements.insert(
                                    id,
                                    (row, is_placeholder, snap_retry_gen, snap_discard_gen),
                                );
                            }
                        }
                        Err(error) if journal::library_blocked(error.code()) => {
                            if matches!(discards_after.discard_requested(&id), Ok(false)) {
                                ensure_library_issues.insert(id.clone(), error.code().to_owned());
                                retire_obsolete_discard
                                    .insert(id, (is_placeholder, snap_retry_gen, snap_discard_gen));
                            }
                        }
                        Err(_) => {}
                    },
                    Err(_) => {}
                }
                continue;
            }
            clear_issues.insert(id.clone());
        }
        match meeting {
            Some((meeting_id, title)) => {
                to_remove.insert(id.clone(), (snap_retry_gen, snap_discard_gen));
                to_save.push((id, meeting_id, title));
            }
            None => {
                if final_save_finished_in(s, &queue_after, &id, &root.join(&id)) {
                    to_remove.insert(id, (snap_retry_gen, snap_discard_gen));
                }
            }
        }
    }

    if replacements.is_empty() && retire_obsolete_discard.is_empty() && to_remove.is_empty() {
        return outcome;
    }

    let mut actually_removed: HashSet<String> = HashSet::new();
    let mut actually_retired_obsolete: HashSet<String> = HashSet::new();
    let mut actually_saved_ids: HashSet<String> = HashSet::new();
    let mut stopped_mutated = false;

    {
        let mut store_guard = lock(&s.stopped);
        let store = &mut *store_guard;
        let session_retry_gen = &store.session_retry_gen;
        let session_discard_gen = &store.session_discard_gen;
        store.entries.retain_mut(|entry| {
            #[cfg(test)]
            REFRESH_STOPPED_VISITS.set(REFRESH_STOPPED_VISITS.get() + 1);
            let cur_retry_gen = generation(session_retry_gen, &entry.session_id);
            let cur_discard_gen = generation(session_discard_gen, &entry.session_id);
            if let Some((row, snap_placeholder, snap_retry, snap_discard)) =
                replacements.get(&entry.session_id)
            {
                let state_ok = if *snap_placeholder {
                    is_recovery_placeholder(&entry.state)
                } else {
                    !entry.state.is_pending_save()
                };
                if state_ok && cur_discard_gen == *snap_discard && cur_retry_gen == *snap_retry {
                    *entry = row.clone();
                    stopped_mutated = true;
                }
                return true;
            }
            if let Some(&(snap_placeholder, snap_retry, snap_discard)) =
                retire_obsolete_discard.get(&entry.session_id)
            {
                let state_ok = if snap_placeholder {
                    is_recovery_placeholder(&entry.state)
                } else {
                    !entry.state.is_pending_save()
                };
                if state_ok && cur_discard_gen == snap_discard && cur_retry_gen == snap_retry {
                    actually_retired_obsolete.insert(entry.session_id.clone());
                    stopped_mutated = true;
                    return false;
                }
                return true;
            }
            if let Some(&(snap_retry, snap_discard)) = to_remove.get(&entry.session_id)
                && cur_retry_gen == snap_retry
                && cur_discard_gen == snap_discard
            {
                actually_removed.insert(entry.session_id.clone());
                stopped_mutated = true;
                return false;
            }
            true
        });
        for id in actually_removed
            .iter()
            .chain(actually_retired_obsolete.iter())
        {
            store.prune_session_maps(id);
        }
        if !to_save.is_empty() {
            let mut saved_queue = lock(&s.saved);
            for (id, meeting_id, title) in to_save {
                if actually_removed.contains(&id) {
                    push_saved_entry(&mut saved_queue, &id, meeting_id, title);
                    actually_saved_ids.insert(id);
                }
            }
        }
        if !actually_removed.is_empty() || !actually_retired_obsolete.is_empty() {
            store.saved_gen += 1;
        }
    }

    if !clear_issues.is_empty() || !actually_retired_obsolete.is_empty() {
        let mut issues = lock(&s.journal_issues);
        let before_len = issues.len();
        issues.retain(|issue| {
            !(clear_issues.contains(&issue.session_id)
                && actually_removed.contains(&issue.session_id))
        });
        let mut issues_mutated = issues.len() != before_len;
        if !actually_retired_obsolete.is_empty() {
            let idx_by_session: HashMap<String, usize> = issues
                .iter()
                .enumerate()
                .map(|(i, issue)| (issue.session_id.clone(), i))
                .collect();
            for id in &actually_retired_obsolete {
                if let Some(code) = ensure_library_issues.get(id) {
                    let desired = JournalIssue {
                        session_id: id.clone(),
                        code: code.clone(),
                        corrupt: false,
                    };
                    match idx_by_session.get(id).copied() {
                        Some(idx) => {
                            if issues[idx] != desired {
                                issues[idx] = desired;
                                issues_mutated = true;
                            }
                        }
                        None => {
                            issues.push(desired);
                            issues_mutated = true;
                        }
                    }
                }
            }
            if issues_mutated {
                issues.sort_by(|a, b| a.session_id.cmp(&b.session_id));
            }
        }
        outcome.changed |= issues_mutated;
    }

    if !actually_saved_ids.is_empty() {
        withdraw_failed_recordings(s, &actually_saved_ids);
    }

    outcome.changed |= stopped_mutated;
    outcome
}

fn resolved_partial_upgrade_refusal(
    queue: &Queue,
    probe: &dyn broscribe_core::process::ProcessProbe,
    job: &Job,
    meeting: &schema::Meeting,
) -> bool {
    job.kind == RECORD_FINAL_KIND
        && job.state == JobState::Failed
        && !queue.is_held(job, probe)
        && broscribe_core::activity::is_partial_upgrade_refusal(job.error.as_deref())
        && meeting.processing.status == schema::ProcessingStatus::Done
        && !meeting.processing.missing_audio_gaps.is_empty()
        && meeting.processing.partial_rescue_token.is_none()
        && broscribe_core::cleanup::recording_session(meeting) == Some(job.key.as_str())
}

fn unfinished_final_job_in(
    s: &Shared,
    queue: &broscribe_core::Result<Option<Queue>>,
    session: &str,
    dir: &std::path::Path,
) -> bool {
    match queue {
        Ok(Some(queue)) => match queue.get(&JobId::for_key(RECORD_FINAL_KIND, session)) {
            Ok(job) => {
                !final_job_is_finished(&job)
                    && s.lib.matches_recording_job_journal(&job, session, dir)
                    && !(journal_gone(dir)
                        && matches!(
                            lifecycle::published_session_meeting(&s.lib, dir, session),
                            Ok(Some(meeting))
                                if resolved_partial_upgrade_refusal(
                                    queue,
                                    s.probe.as_ref(),
                                    &job,
                                    &meeting,
                                )
                        ))
            }
            Err(Error::NotFound(_)) => false,
            Err(_) => true,
        },
        Ok(None) => false,
        Err(_) => true,
    }
}

fn unfinished_final_job(s: &Shared, session: &str, dir: &std::path::Path) -> bool {
    let queue = Queue::open_existing(s.lib.root());
    unfinished_final_job_in(s, &queue, session, dir)
}

/// The saved meeting of each of this profile’s captures.
fn saved_meetings(s: &Shared, sessions: &[String]) -> HashMap<String, (String, Option<String>)> {
    let root = s.cfg.journal_root();
    lifecycle::session_meetings_batch(&s.lib, &root, sessions)
        .into_iter()
        .filter_map(|(session, meetings)| {
            meetings
                .ok()?
                .into_iter()
                .find(|meeting| meeting.processing.status == schema::ProcessingStatus::Done)
                .map(|meeting| (session, (meeting.id.to_string(), meeting.title)))
        })
        .collect()
}

/// After a final job or a cleanup: the session leaves the stopped list and,
/// when its meeting was saved (`saved`: meeting ID and title), joins
/// `saved`. Without a saved meeting it leaves once its journal is gone
/// or its retained capture has finished. Publishes nothing; the caller does.
pub(crate) fn recording_saved_as(
    s: &Shared,
    session_id: &str,
    saved: Option<(String, Option<String>)>,
) {
    match saved {
        Some((meeting_id, title)) => {
            {
                let mut store = lock(&s.stopped);
                store.remove_session(session_id);
                store.saved_gen += 1;
                let mut saved_queue = lock(&s.saved);
                push_saved_entry(&mut saved_queue, session_id, meeting_id, title);
            }
            withdraw_failed_recording(s, session_id);
        }
        None => {
            // Gone only when proven gone: a manifest that cannot be looked
            // at keeps its row.
            let journal = s.cfg.journal_root().join(session_id);
            if final_save_finished(s, session_id, &journal) {
                let mut store = lock(&s.stopped);
                if store.remove_session(session_id) {
                    store.saved_gen += 1;
                }
            }
        }
    }
}

/// Proof for retrying final verification when the journal's manifest is gone
/// (the folder too, or a folder an interrupted cleanup or a restore left).
/// Call under the library write lock. The worker verifies the published files.
fn verification_meeting(
    lib: &Library,
    queue: &Queue,
    probe: &dyn broscribe_core::process::ProcessProbe,
    job: &Job,
    dir: &std::path::Path,
) -> broscribe_core::Result<Option<schema::Meeting>> {
    let session = &job.key;
    let root = dir.parent().expect("journal has a parent");
    if final_job_is_finished(job)
        || !lib.can_run_job(job)
        || !lib.matches_recording_job_journal(job, session, dir)
        || lifecycle::journal_manifest_present(dir)?
        || lifecycle::discard_requested(lib.root(), root, session)?
    {
        return Ok(None);
    }
    Ok(lifecycle::published_session_meeting(lib, dir, session)?
        .filter(|meeting| !resolved_partial_upgrade_refusal(queue, probe, job, meeting)))
}

/// Batched equivalent of [`verification_meeting`] reusing pre-opened queue,
/// discard status batch, and tolerant meeting lookup.
fn verification_meeting_in(
    lib: &Library,
    queue: &Queue,
    probe: &dyn broscribe_core::process::ProcessProbe,
    discards: &DiscardStatusBatch,
    meetings: &TolerantMeetingLookup<'_>,
    job: &Job,
    dir: &std::path::Path,
) -> broscribe_core::Result<Option<schema::Meeting>> {
    let session = &job.key;
    if final_job_is_finished(job)
        || !lib.can_run_job(job)
        || !lib.matches_recording_job_journal(job, session, dir)
        || lifecycle::journal_manifest_present(dir)?
        || discards.discard_requested(session)?
    {
        return Ok(None);
    }
    Ok(
        lifecycle::published_session_meeting_in(lib, queue, meetings, dir, session)?
            .filter(|meeting| !resolved_partial_upgrade_refusal(queue, probe, job, meeting)),
    )
}

fn verification_stopped(
    job: &Job,
    meeting: schema::Meeting,
    state: StoppedRecordingState,
) -> StoppedRecording {
    StoppedRecording {
        session_id: job.key.clone(),
        title: meeting.title,
        tags: meeting.tags,
        stopped_at: job.created_at.to_utc(),
        state,
        stop_reason: None,
        frozen_journal_folder: None,
    }
}

/// Rebuilds journal-less rows from the scheduler's states, with the same
/// recording proof as Retry. Rebuilt failures are quiet, like journal rows.
pub(crate) fn restore_final_verifications(
    s: &Shared,
    states: &HashMap<String, StoppedRecordingState>,
    scan_retry_gen: u64,
) -> bool {
    let root = s.cfg.journal_root();
    let missing: Vec<_> = {
        let store = lock(&s.stopped);
        let existing: HashSet<&str> = store
            .entries
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect();
        states
            .iter()
            .filter_map(|(id, state)| {
                if existing.contains(id.as_str())
                    || generation(&store.session_retry_gen, id) > scan_retry_gen
                {
                    return None;
                }
                let dir = lifecycle::session_dir(&root, id).ok()?;
                journal_gone(&dir).then_some((id, dir, state))
            })
            .collect()
    };
    if missing.is_empty() {
        return false;
    }
    s.lib
        .admit(|| {
            let Some(queue) = Queue::open_existing(s.lib.root())? else {
                return Ok(false);
            };
            let discards = DiscardStatusBatch::load(s.lib.root(), &root);
            let meetings = s.lib.meeting_lookup_tolerant()?;
            let mut to_insert = Vec::new();
            for (id, dir, state) in missing {
                let Ok(job) = queue.get(&JobId::for_key(RECORD_FINAL_KIND, id)) else {
                    continue;
                };
                let Ok(Some(meeting)) = verification_meeting_in(
                    &s.lib,
                    &queue,
                    s.probe.as_ref(),
                    &discards,
                    &meetings,
                    &job,
                    &dir,
                ) else {
                    continue;
                };
                to_insert.push(verification_stopped(&job, meeting, state.clone()));
            }
            if to_insert.is_empty() {
                return Ok(false);
            }
            let mut store = lock(&s.stopped);
            let mut existing: HashSet<String> = store
                .entries
                .iter()
                .map(|entry| entry.session_id.clone())
                .collect();
            let mut inserted_ids: HashSet<String> = HashSet::new();
            for row in to_insert {
                if existing.contains(&row.session_id)
                    || generation(&store.session_retry_gen, &row.session_id) > scan_retry_gen
                {
                    continue;
                }
                existing.insert(row.session_id.clone());
                inserted_ids.insert(row.session_id.clone());
                store.entries.push(row);
            }
            if inserted_ids.is_empty() {
                return Ok(false);
            }
            lock(&s.saved).retain(|entry| !inserted_ids.contains(&entry.session_id));
            Ok(true)
        })
        .unwrap_or_else(|error| {
            tracing::warn!(code = error.code(), "restoring final verification state");
            false
        })
}

/// The scheduler's view of each stopped recording's final job (by
/// session); entries being discarded, freshly retried entries
/// (`session_retry_gen > scan_retry_gen`) and sessions absent
/// from `states` keep theirs. Returns whether anything shown changed;
/// publishes nothing.
pub(crate) fn set_stopped_states(
    s: &Shared,
    states: &HashMap<String, StoppedRecordingState>,
    scan_retry_gen: u64,
) -> bool {
    let mut changed = false;
    let mut failures = Vec::new();
    {
        let mut store_guard = lock(&s.stopped);
        let store = &mut *store_guard;
        let mut rebuilt = lock(&s.rebuilt_stopped);
        let session_retry_gen = &store.session_retry_gen;
        for entry in store
            .entries
            .iter_mut()
            .filter(|e| e.state.is_pending_save())
        {
            #[cfg(test)]
            SET_STOPPED_VISITS.set(SET_STOPPED_VISITS.get() + 1);
            if generation(session_retry_gen, &entry.session_id) > scan_retry_gen {
                continue;
            }
            let Some(state) = states.get(&entry.session_id) else {
                continue;
            };
            let first_observation = rebuilt.remove(&entry.session_id);
            if *state != entry.state {
                if !first_observation
                    && let StoppedRecordingState::Failed { error } = state
                    && !matches!(entry.state, StoppedRecordingState::Failed { .. })
                {
                    failures.push((entry.session_id.clone(), entry.title.clone(), error.clone()));
                }
                entry.state = state.clone();
                changed = true;
            }
        }
    }
    if !failures.is_empty() {
        let root = s.cfg.journal_root();
        let published_titles: HashMap<String, Option<String>> = s
            .lib
            .admit(|| {
                let mut out = HashMap::new();
                let Some(queue) = Queue::open_existing(s.lib.root())? else {
                    return Ok(out);
                };
                let mut lookup: Option<TolerantMeetingLookup<'_>> = None;
                let mut cache = MeetingCandidateCache::new();
                for (session, _, _) in &failures {
                    let journal = root.join(session);
                    let final_job = JobId::for_key(RECORD_FINAL_KIND, session);
                    let matches_journal = match queue.get(&final_job) {
                        Ok(job) => s.lib.matches_recording_job_journal(&job, session, &journal),
                        Err(_) => false,
                    };
                    if !matches_journal {
                        continue;
                    }
                    let Ok(Some(_)) = queue.recorded_meeting_id(&final_job) else {
                        continue;
                    };
                    let meetings = match lookup.as_ref() {
                        Some(m) => m,
                        None => match s.lib.meeting_lookup_tolerant() {
                            Ok(m) => lookup.insert(m),
                            Err(_) => break,
                        },
                    };
                    if let Ok(Some(meeting)) = lifecycle::published_session_meeting_cached(
                        &s.lib, &queue, meetings, &journal, session, &mut cache,
                    ) {
                        out.insert(session.clone(), meeting.title);
                    }
                }
                Ok(out)
            })
            .unwrap_or_default();
        let show_title = config_or_default_shared(&s.cfg.data_dir)
            .notifications
            .show_meeting_title;
        let mut notices = Vec::with_capacity(failures.len());
        for (session, capture_title, error) in failures {
            let error = error.as_deref();
            let title = published_titles
                .get(&session)
                .map_or(capture_title.as_deref(), |t| t.as_deref());
            let shown = visible_meeting_title(title, show_title);
            let notice = |title: Option<&str>| {
                let name = title.unwrap_or(UNTITLED_MEETING);
                let title = title.map(str::to_owned);
                let (heading, body, notice) = if let Some((prefix, instruction)) =
                    final_save_recovery(error)
                {
                    (
                        FINAL_SAVE_FAILED,
                        format!("“{name}” · {prefix} {instruction}"),
                        NoticeKind::FinalSaveFailed {
                            title,
                            prefix: prefix.into(),
                            recovery: instruction.into(),
                        },
                    )
                } else if let Some(cause) = recording_save_conflict(error) {
                    (
                        RECORDING_SAVE_FAILED,
                        format!("BroScribe couldn't save “{name}”. {cause} The recording is kept."),
                        NoticeKind::SaveConflict {
                            title,
                            cause: cause.into(),
                        },
                    )
                } else {
                    let heading = if broscribe_platform_native::NativePlatform::host_platform()
                        == broscribe_platform::HostPlatform::MacOs
                    {
                        "Couldn't Transcribe"
                    } else {
                        "Couldn't transcribe"
                    };
                    let cause = transcription_cause(error);
                    let detail = cause.map_or(String::new(), |cause| format!(" {cause}"));
                    (
                        heading,
                        format!(
                            "BroScribe couldn't transcribe “{name}”.{detail} The recording is kept."
                        ),
                        NoticeKind::TranscriptionFailed {
                            title,
                            cause: cause.map(str::to_owned),
                        },
                    )
                };
                NotificationRequest {
                    id: format!("failed-{session}"),
                    notice: Some(notice),
                    title: heading.into(),
                    body,
                    actions: Vec::new(),
                    meeting_id: None,
                }
            };
            let n = notice(shown);
            let untitled = Some(notice(None)).filter(|untitled| *untitled != n);
            notices.push((session, n, untitled));
        }
        s.notify_failed_batch(notices);
    }
    changed
}

/// `record.retry`: runs the final job of a stopped recording whose
/// processing failed for good again, with fresh attempts, under the library
/// lock that the discard and final-commit fences use. Only an explicit user
/// request does this; nothing retries a failed job automatically.
fn retry_recording(s: &Shared, session_id: &str) -> Result<Value, IpcError> {
    let journal_dir =
        lifecycle::session_dir(&s.cfg.journal_root(), session_id).map_err(IpcError::from)?;
    // A journal missing a created open chunk can be retried explicitly after
    // restoring the missing file: trigger a full recovery sweep immediately.
    // Other unresolved journal issues keep their existing refusal behavior.
    let existing_issue = lock(&s.journal_issues)
        .iter()
        .find(|i| i.session_id == session_id)
        .cloned();
    if let Some(issue) = existing_issue {
        if issue.code == journal::OPEN_CHUNK_MISSING {
            let swept = sweep_orphans(s).map_err(IpcError::from)?;
            if swept.is_none() {
                return Err(IpcError::new(
                    IpcError::BUSY,
                    "BroScribe Agent is busy; try again once capture stops.",
                ));
            }
            if let Some(still) = lock(&s.journal_issues)
                .iter()
                .find(|i| i.session_id == session_id)
                .cloned()
            {
                if still.code == journal::OPEN_CHUNK_MISSING {
                    return Err(IpcError::new(
                        journal::OPEN_CHUNK_MISSING,
                        broscribe_ipc::recording_words::journal_open_chunk_missing_guidance(),
                    ));
                }
                return Err(IpcError::new(
                    still.code,
                    "this recording's journal could not be recovered; original files were left untouched",
                ));
            }
            let id = JobId::for_key(RECORD_FINAL_KIND, session_id);
            let queue = Queue::open(s.lib.root()).map_err(IpcError::from)?;
            match queue.get(&id) {
                Ok(job) if !final_job_is_finished(&job) => {
                    return Ok(json!({
                        "session_id": session_id,
                        "job_id": id.as_str(),
                        "recovered": true,
                    }));
                }
                Ok(_) | Err(Error::NotFound(_)) => {
                    return Err(lifecycle::stale_session(session_id).into());
                }
                Err(e) => return Err(e.into()),
            }
        }
        return Err(IpcError::new(
            IpcError::NOT_RETRYABLE,
            if issue.corrupt {
                "this recording's journal is damaged; it is kept for repair"
            } else if journal::library_blocked(&issue.code) {
                "this recording's journal could not be assigned to the open library; it is kept in place"
            } else {
                "this recording's journal is recovered again automatically"
            },
        ));
    }
    let not_retryable = || Error::Service {
        code: IpcError::NOT_RETRYABLE,
        message: "this recording's processing has not failed".into(),
    };
    let mut input = serde_json::to_value(RecordJobInput {
        session_id: session_id.to_owned(),
        journal_dir: journal_dir.clone(),
        cutoff: None,
        partial_rescue: None,
    })
    .map_err(|e| IpcError::new("internal", e.to_string()))?;
    let job = s
        .lib
        .write(|tx| {
            let missing = !lifecycle::journal_manifest_present(&journal_dir)?;
            if !missing {
                match lock(&s.stopped)
                    .entries
                    .iter()
                    .find(|r| r.session_id == session_id)
                {
                    None => return Err(lifecycle::stale_session(session_id)),
                    Some(r) if !matches!(r.state, StoppedRecordingState::Failed { .. }) => {
                        return Err(not_retryable());
                    }
                    Some(_) => {}
                }
                if lifecycle::publication_blocked(tx.root(), &journal_dir, session_id) {
                    return Err(lifecycle::stale_session(session_id));
                }
                journal::check_library(&journal::load_manifest(&journal_dir)?, tx.root())?;
            }
            let queue = Queue::open(tx.root())?;
            let id = JobId::for_key(RECORD_FINAL_KIND, session_id);
            let mut verify = None;
            // Fenced on the record as stored now: only a job failed for good
            // restarts (a retrying or running one is left alone).
            match queue.get(&id) {
                Ok(job) => {
                    if missing {
                        let meeting = verification_meeting(
                            tx.library(),
                            &queue,
                            s.probe.as_ref(),
                            &job,
                            &journal_dir,
                        )?
                        .ok_or_else(|| lifecycle::stale_session(session_id))?;
                        verify = Some(verification_stopped(
                            &job,
                            meeting,
                            StoppedRecordingState::Queued { ahead: 0 },
                        ));
                    }
                    if !tx
                        .library()
                        .matches_recording_job_journal(&job, session_id, &journal_dir)
                        || job.state != JobState::Failed
                        || (job.attempts < s.cfg.max_attempts.min(MAX_ATTEMPTS)
                            && !job.is_interactive())
                    {
                        return Err(not_retryable());
                    }
                    input["journal_dir"] = job.input["journal_dir"].clone();
                }
                Err(Error::NotFound(_)) if missing => {
                    return Err(lifecycle::stale_session(session_id));
                }
                Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            let job = queue.enqueue(tx, RECORD_FINAL_KIND, session_id, input)?;
            let mut store = lock(&s.stopped);
            if verify.is_some() {
                lock(&s.saved).retain(|saved| saved.session_id != session_id);
            }
            if let Some(entry) = store
                .entries
                .iter_mut()
                .find(|r| r.session_id == session_id)
            {
                if let Some(verified) = verify {
                    *entry = verified;
                } else {
                    entry.state = StoppedRecordingState::Queued { ahead: 0 };
                }
            } else if let Some(entry) = verify {
                store.entries.push(entry);
            }
            let retry_gen = s.retry_gen.fetch_add(1, Ordering::AcqRel) + 1;
            store
                .session_retry_gen
                .insert(session_id.to_owned(), retry_gen);
            Ok(job)
        })
        .map_err(IpcError::from)?;
    withdraw_failed_recording(s, session_id);
    let _ = scheduler::rerank_queued_stopped(s);
    s.publish_state();
    Ok(json!({ "session_id": session_id, "job_id": job }))
}

fn push_saved_entry(
    saved: &mut VecDeque<SavedRecording>,
    session_id: &str,
    meeting_id: String,
    title: Option<String>,
) {
    saved.retain(|r| r.session_id != session_id);
    saved.push_front(SavedRecording {
        session_id: session_id.to_owned(),
        meeting_id,
        title,
        saved_at: chrono::Utc::now(),
    });
    saved.truncate(SAVED_RECORDINGS_MAX);
}

fn withdraw_failed_recording(s: &Shared, session_id: &str) {
    let id = format!("failed-{session_id}");
    if lock(&s.pending).remove(&id).is_some() {
        s.bus.publish(Event::NotificationDismissed { id });
    }
}

fn withdraw_failed_recordings(s: &Shared, ids: &HashSet<String>) {
    let mut pending = lock(&s.pending);
    for session_id in ids {
        let id = format!("failed-{session_id}");
        if pending.remove(&id).is_some() {
            s.bus.publish(Event::NotificationDismissed { id });
        }
    }
}

/// Queues a record job unless its session is discarded or its journal is
/// gone, checked under the library lock that queues it (the discard and
/// final-commit fences check under the same lock). `None`: fenced.
fn enqueue_record(
    s: &Shared,
    kind: &str,
    key: &str,
    input: &RecordJobInput,
) -> broscribe_core::Result<Option<JobId>> {
    let mut value = serde_json::to_value(input).map_err(|e| Error::Internal(e.to_string()))?;
    s.lib.write(|tx| {
        if lifecycle::publication_blocked(tx.root(), &input.journal_dir, &input.session_id) {
            return Ok(None);
        }
        let manifest = journal::load_manifest(&input.journal_dir)?;
        journal::check_library(&manifest, tx.root())?;
        let queue = Queue::open(tx.root())?;
        match queue.get(&JobId::for_key(kind, key)) {
            Ok(job)
                if tx.library().matches_recording_job_journal(
                    &job,
                    &input.session_id,
                    &input.journal_dir,
                ) =>
            {
                value["journal_dir"] = job.input["journal_dir"].clone();
            }
            Ok(_) => return Err(recording_job_conflict()),
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        queue.enqueue(tx, kind, key, value).map(Some)
    })
}

// ---- recording ----

fn new_session_id(at: &DateTime<FixedOffset>) -> String {
    format!(
        "s-{}-{:016x}",
        at.format("%Y%m%d-%H%M%S"),
        rand::random::<u64>()
    )
}

fn recording_job_conflict() -> Error {
    Error::Service {
        code: IpcError::NOT_RETRYABLE,
        message: "the queued recording belongs to a different capture".into(),
    }
}

/// Quantizes a meter level to whole dBFS (`[-120, 0]`, non-finite -> `-120`,
/// `-0.0` normalized to `0.0`) before deduplication, matching the UI meter's
/// whole-dB display resolution (`PanelModel::meters`).
pub(crate) fn quantize_meter_dbfs(v: f32) -> f32 {
    if v.is_finite() {
        let rounded = v.clamp(-120.0, 0.0).round();
        if rounded == 0.0 { 0.0 } else { rounded }
    } else {
        -120.0
    }
}

/// Capture notices → events. Never blocks: meters are throttled and only
/// sent when they change; health changes are coalesced into one state
/// publication at a time; a self-stop is handed to an async task.
struct DaemonEvents {
    shared: Weak<Shared>,
    rt: tokio::runtime::Handle,
    session_id: String,
    last_meter: Arc<Mutex<Option<(Instant, f32, f32)>>>,
    /// A state publication for changed capture health is scheduled and
    /// has not read the state yet: later changes join it.
    health_dirty: Arc<AtomicBool>,
    // Outlives the discard marker on disk when notification work is delayed.
    discard_requested: Arc<AtomicBool>,
}

impl DaemonEvents {
    /// `RecordingState.health` changed: publishes the current state once,
    /// off this capture thread and outside every capture and session lock
    /// (the state reads the session mutex, which a command may hold while
    /// it waits for this very thread). Changes arriving before that
    /// publication reads the state join it; later ones schedule another.
    fn health_changed(&self, s: Arc<Shared>) {
        if self.health_dirty.swap(true, Ordering::AcqRel) {
            return;
        }
        let dirty = Arc::clone(&self.health_dirty);
        self.rt.spawn(async move {
            dirty.store(false, Ordering::Release);
            let _ = tokio::task::spawn_blocking(move || {
                s.refresh_capture_access();
                s.publish_state();
            })
            .await;
        });
    }
}

impl CaptureEvents for DaemonEvents {
    fn notice(&self, notice: CaptureNotice) {
        let Some(s) = self.shared.upgrade() else {
            return;
        };
        match notice {
            CaptureNotice::Meters {
                me_dbfs,
                others_dbfs,
            } => {
                let (me, others) = (
                    quantize_meter_dbfs(me_dbfs),
                    quantize_meter_dbfs(others_dbfs),
                );
                {
                    let mut last = lock(&self.last_meter);
                    if let Some((at, m, o)) = *last
                        && (at.elapsed() < s.cfg.meter_interval || (m == me && o == others))
                    {
                        return;
                    }
                    *last = Some((Instant::now(), me, others));
                }
                s.bus.publish(Event::Meters {
                    me_dbfs: me,
                    others_dbfs: others,
                });
            }
            CaptureNotice::Warning(warning) => {
                tracing::warn!(kind = warning_kind(&warning), "capture warning");
                if let CaptureWarning::DiskLow {
                    free_bytes,
                    headroom_s,
                    ..
                } = &warning
                {
                    crate::reminders::disk_low(&s, &self.session_id, *free_bytes, *headroom_s);
                }
                s.bus.publish(Event::CaptureWarning {
                    session_id: self.session_id.clone(),
                    warning,
                });
                // `RecordingState.health` changed with it.
                self.health_changed(s);
            }
            CaptureNotice::HealthChanged => self.health_changed(s),
            CaptureNotice::PreviewGap {
                track,
                from_s,
                to_s,
            } => {
                s.bus.publish(Event::PreviewGap {
                    session_id: self.session_id.clone(),
                    track,
                    from_s,
                    to_s,
                });
            }
            CaptureNotice::Stopped { reason } => {
                tracing::warn!("capture stopped: {reason}");
                // Still opening: its commit stops it instead of activating it
                // (no session mutex here: capture never waits on it).
                {
                    let mut starting = lock(&s.starting);
                    if let Some(start) = starting
                        .as_mut()
                        .filter(|st| st.session_id == self.session_id)
                    {
                        start.cancelled = Some(reason);
                        return;
                    }
                }
                let session = self.session_id.clone();
                let notice_id = format!("stopped-{session}");
                let discard_requested = Arc::clone(&self.discard_requested);
                self.rt.spawn(async move {
                    let stopped = blocking({
                        let s = s.clone();
                        let reason = reason.clone();
                        move || {
                            let stopped =
                                stop_selected(&s, Select::Interrupted(&session, &reason), false);
                            resume_detections(&s);
                            stopped.unwrap_or(Ok(Value::Null))
                        }
                    })
                    .await;
                    if let Err(e) = stopped {
                        tracing::warn!("closing the stopped recording: {e}");
                    }
                    if discard_requested.load(Ordering::Acquire) {
                        return;
                    }
                    // The code stays in the log above; the notice says it in
                    // words. No action and no meeting: a state snapshot never
                    // withdraws it (design §4, Automation).
                    let (code, body) = stop_notice(&reason);
                    s.notify(NotificationRequest {
                        id: notice_id,
                        notice: Some(NoticeKind::RecordingStopped { code: code.into() }),
                        title: broscribe_platform_native::NativePlatform::notification_title(
                            "Recording Stopped",
                            "Recording stopped",
                        ),
                        body: body.into(),
                        actions: Vec::new(),
                        meeting_id: None,
                    });
                });
            }
        }
    }
}

/// Which starts `start_recording` admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admit {
    /// A user's start.
    Always,
    /// A detected start or a queued Record answer. The meeting must still
    /// be detected under the session lock at admission and at commit.
    WhileDetected,
    /// The user answered Record to a detection prompt: admitted like a
    /// user's start, bound to the detected app like a detected one.
    Answered,
}

impl Admit {
    /// The start comes from a detection, so the recording binds to its app.
    fn detected(self) -> bool {
        self != Admit::Always
    }
}

/// Detection ended before a start could commit. Automatic starts handle
/// this internally. A stale Record action returns it to the client.
const MEETING_ENDED: &str = "meeting_ended";

/// Starts a recording. Admission is decided under the session mutex and
/// held as a reservation (the capture slot plus [`Starting`]); the slow part
/// (config, device classification, opening both devices) runs without the
/// mutex, so status, IPC and other commands never wait on a device. The
/// start is acknowledged only after the devices opened and the commit,
/// under the session mutex again, found the reservation still current: a
/// shutdown, the end of its detected meeting or capture stopping on its own
/// meanwhile stops the opened session instead, and nothing is activated.
fn start_recording(
    s: &Arc<Shared>,
    params: RecordStartParams,
    rt: tokio::runtime::Handle,
    admit: Admit,
) -> Result<Value, IpcError> {
    let remote_confirmed = remote_confirmed(s, &params);
    let mut params = params;
    if let Some(language) = &params.language {
        params.language = Some(session_language(language)?);
    }
    let started_at = schema::now();
    let session_id = new_session_id(&started_at);
    #[cfg(test)]
    let session_id = lock(&s.next_session_id).take().unwrap_or(session_id);
    let slot = {
        let session = lock(&s.session);
        if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() {
            return Err(IpcError::new(
                IpcError::SHUTTING_DOWN,
                "the daemon is stopping",
            ));
        }
        if let Some(a) = session.as_ref() {
            return Err(IpcError::from_core(&Error::AlreadyExists(format!(
                "recording {} is running",
                a.handle.session_id()
            ))));
        }
        // Before `busy`: a start held off by a setup capture stops retrying
        // once its meeting ends.
        if admit == Admit::WhileDetected && !detected_meeting_on(s, &params) {
            return Err(IpcError::new(
                MEETING_ENDED,
                "the detected meeting is no longer on",
            ));
        }
        let slot = s.admit_capture_slot(&session, "recording", true)?;
        s.dictation.reserve_meeting();
        *lock(&s.starting) = Some(Starting {
            session_id: session_id.clone(),
            cancelled: None,
        });
        slot
    };
    s.dictation.preempt();
    s.refresh_capture_access();
    let opened = open_session(
        s,
        &params,
        &rt,
        admit,
        &session_id,
        started_at,
        remote_confirmed,
    );
    let (handle, prepared) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            lock(&s.starting).take();
            return Err(error);
        }
    };
    let detected = admit == Admit::WhileDetected;
    let read = detected.then(|| read_calendars(s)).flatten();
    // Commit: the reservation must still be this start's and uncancelled.
    let mut session = lock(&s.session);
    let cancelled = {
        let mut starting = lock(&s.starting);
        let ours = starting
            .as_ref()
            .is_some_and(|st| st.session_id == session_id);
        let reason = match starting.as_ref() {
            _ if !ours => Some("the start was superseded".to_owned()),
            Some(Starting {
                cancelled: Some(reason),
                ..
            }) => Some(reason.clone()),
            _ if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() => {
                Some("BroScribe Agent is stopping".to_owned())
            }
            _ if detected && !still_wanted(s, &params, read.as_ref()) => {
                Some(MEETING_ENDED.to_owned())
            }
            _ => None,
        };
        if ours {
            starting.take();
        }
        reason
    };
    if let Some(reason) = cancelled {
        prepared.discard_requested.store(true, Ordering::Release);
        lock(&s.stopping_sessions).insert(session_id.clone());
        drop(session);
        // Never activated or acknowledged. Removal can leave a manifest
        // beside an unverified file, and a crash can interrupt stop itself.
        // Fence this capture before either step, while we still own the slot.
        let root = s.cfg.journal_root();
        // The journal-only form cannot authorize removing jobs or meetings.
        let fenced = lifecycle::write_legacy_discard_intent(&root, &session_id);
        let stopped = handle.stop();
        if let Err(error) = &fenced {
            tracing::warn!(code = error.code(), "fencing a cancelled recording start");
            // The discard folder may be unwritable while the journal is fine.
            // The writer has joined, so we can mark the manifest itself.
            lock(&s.unfenced_starts).insert(session_id.clone(), started_at.to_utc());
            mark_failed_start(s, &session_id, &root.join(&session_id));
        }
        match stopped {
            Ok(stopped) => {
                if let Err(error) = journal::remove(&stopped.journal_dir) {
                    tracing::warn!(code = error.code(), "removing a cancelled start's journal");
                }
            }
            Err(error) => tracing::warn!(code = error.code(), "stopping a cancelled start"),
        }
        lock(&s.stopping_sessions).remove(&session_id);
        drop(slot);
        if fenced.is_ok() {
            // Retire the fence through normal cleanup, which keeps it if
            // this capture remains. Never wait for the library to stop.
            spawn_discard_cleanup(s, session_id);
        } else if journal_gone(&root.join(&session_id)) {
            lock(&s.unfenced_starts).remove(&session_id);
        }
        return Err(if reason == MEETING_ENDED {
            IpcError::new(MEETING_ENDED, "the detected meeting is no longer on")
        } else if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() {
            IpcError::new(IpcError::SHUTTING_DOWN, "the daemon is stopping")
        } else {
            IpcError::new(
                "capture_failed",
                format!("recording did not start: {reason}"),
            )
        });
    }
    let Prepared {
        live_queue,
        last_meters,
        discard_requested,
        resolved_in_person,
        binding,
    } = prepared;
    // The preview belongs to this recording from now on: a stopped one's
    // supervisor still finishing never overwrites it.
    s.own_preview(Some(&session_id));
    let live_stop = Arc::new(Shutdown::new());
    let live_preview = crate::live_identity::LivePreview::new(
        session_id.clone(),
        s.cfg.journal_root().join(&session_id),
        s.cfg.live.identity.clone(),
        s.bus.clone(),
    );
    let weak = Arc::downgrade(s);
    rt.spawn(live::supervise(LiveRun {
        worker: s.cfg.worker.clone(),
        library: s.lib.root().to_owned(),
        admission: Arc::clone(&s.admission),
        session_id: session_id.clone(),
        settings: s.cfg.live.clone(),
        queue: Arc::clone(&live_queue),
        bus: s.bus.clone(),
        stop: Arc::clone(&live_stop),
        on_preview: Arc::new(move |session_id: &str, p| {
            if let Some(s) = weak.upgrade() {
                s.set_preview(session_id, p);
            }
        }),
        preview: Some(Arc::clone(&live_preview)),
    }));
    rt.spawn(Arc::clone(&live_preview).supervise_with(
        s.cfg.worker.clone(),
        s.lib.root().to_owned(),
        s.cfg.data_dir.clone(),
        Arc::clone(&live_stop),
        Arc::clone(&s.admission),
        s.cfg.live.clone(),
    ));
    *session = Some(Active {
        handle,
        capture_interval: rand::random(),
        started_at,
        title_typed: params.title.is_some() && !params.title_detected,
        title: params.title,
        calendar_title: None,
        marks: VecDeque::new(),
        reader: crate::readers::resolve_for(s, params.app.as_deref(), false),
        app: params.app,
        observed_roster: Vec::new(),
        expected_roster: Vec::new(),
        roster_mark: None,
        captions_mark: None,
        calendar_mark: None,
        calendar_reads: 0,
        calendar_applied: 0,
        live_queue,
        live_stop,
        live_preview,
        awaiting_remote_evidence: resolved_in_person,
        evidence_warned: false,
        auto_stop: crate::autostop::AutoStop::new(binding, s.next_reader_generation()),
        reader_seen: None,
        reader_issued: Instant::now(),
        reader_announced: Instant::now(),
        reader_health: None,
        reader_refusal: None,
        reader_shown: None,
        last_meters,
        discard_requested,
    });
    s.recording.store(true, Ordering::Release);
    // A batch of voice jobs ends after the one that runs.
    s.rank_wake.notify_one();
    // The session owns admission now: every admission refuses while it
    // exists, so the slot is released under the same mutex.
    drop(slot);
    drop(session);
    // The recording answers every waiting calendar reminder.
    crate::reminders::withdraw_all(s);
    if let Err(error) = crate::integrations::snapshot_calendar(s) {
        tracing::warn!(code = error.code, "caching recording calendar prior");
    }
    s.publish_state();
    crate::readers::restart(s);
    s.reader_wake.notify_one();
    s.integration_kick.notify_one();
    Ok(json!({ "session_id": session_id }))
}

/// A last-resort cancellation record when the journal-only discard could
/// not be persisted. Never rewrite a replacement capture or follow a link.
fn mark_failed_start(s: &Shared, id: &str, dir: &std::path::Path) {
    let Some(started_at) = lock(&s.unfenced_starts).get(id).copied() else {
        return;
    };
    let mark = || -> broscribe_core::Result<()> {
        let path = dir.join(journal::MANIFEST_FILE);
        let store = broscribe_core::cleanup::StoreRoot::open(&s.cfg.journal_root())?
            .ok_or_else(|| lifecycle::stale_session(id))?;
        let version = store
            .file_version(&path)
            .ok_or_else(|| lifecycle::stale_session(id))?;
        let mut manifest = journal::load_manifest(dir)?;
        journal::check_library(&manifest, s.lib.root())?;
        if manifest.session_id != id || manifest.started_at != started_at {
            return Err(lifecycle::stale_session(id));
        }
        manifest.stop_reason = Some("start_failed".into());
        let bytes =
            serde_json::to_vec(&manifest).map_err(|error| Error::Internal(error.to_string()))?;
        broscribe_core::fsutil::write_atomic_checked(&path, &bytes, || {
            if store.file_version(&path) != Some(version) {
                return Err(lifecycle::stale_session(id));
            }
            Ok(true)
        })
    };
    match mark() {
        Ok(()) => {
            lock(&s.unfenced_starts).remove(id);
        }
        Err(error) => tracing::error!(
            code = error.code(),
            "could not persist recording start cancellation"
        ),
    }
}

/// What an opened session needs at its commit.
struct Prepared {
    live_queue: Arc<LiveQueue>,
    last_meters: Arc<Mutex<Option<(Instant, f32, f32)>>>,
    discard_requested: Arc<AtomicBool>,
    resolved_in_person: bool,
    binding: Option<AutoStopApp>,
}

/// The slow part of a start, outside the session mutex: the configuration,
/// device classification on the microphone capture will use, and opening
/// both devices into a new journal.
fn open_session(
    s: &Arc<Shared>,
    params: &RecordStartParams,
    rt: &tokio::runtime::Handle,
    admit: Admit,
    session_id: &str,
    started_at: DateTime<FixedOffset>,
    remote_confirmed: bool,
) -> Result<(Box<dyn SessionHandle>, Prepared), IpcError> {
    let config = config_or_default(&s.cfg.data_dir);
    let language = match &params.language {
        Some(language) => Some(language.clone()),
        None => config.usable_default_language(),
    };
    let devices = lock(&s.devices).clone();
    let mic = lock(&s.sample_mic).clone();
    let resolved = crate::setup::resolve(
        devices.as_ref(),
        &s.cfg.data_dir,
        &config,
        params.setup.as_deref(),
        remote_confirmed,
        crate::setup::capture_mic(mic.as_ref(), &config).as_deref(),
    )?;
    // A detected start binds automatic stop to its detection app (a rule
    // ID); a manual start stays manual until the user links a call.
    let binding = params
        .app
        .as_deref()
        .filter(|_| admit.detected())
        .and_then(|id| {
            lock(&s.detector).as_ref().and_then(|d| {
                d.rules().app(id).map(|rule| AutoStopApp {
                    app_id: rule.id.clone(),
                    app_name: rule.name.clone(),
                })
            })
        });
    let live_queue = Arc::new(LiveQueue::with_seconds(s.cfg.live.queue_seconds));
    if let Some(language) = &language {
        live_queue.set_language(0, language);
    }
    let last_meters = Arc::new(Mutex::new(None));
    let discard_requested = Arc::new(AtomicBool::new(false));
    let events = Arc::new(DaemonEvents {
        discard_requested: Arc::clone(&discard_requested),
        shared: Arc::downgrade(s),
        rt: rt.clone(),
        session_id: session_id.to_owned(),
        last_meter: Arc::clone(&last_meters),
        health_dirty: Arc::new(AtomicBool::new(false)),
    });
    let handle = s
        .engine
        .start(
            SessionConfig {
                session_id: session_id.to_owned(),
                journal_root: s.cfg.journal_root(),
                library_root: s.lib.root().to_path_buf(),
                started_at,
                title: params.title.clone(),
                app: params.app.clone(),
                language,
                setup: Some(resolved.setup),
                tags: params.tags.clone(),
                title_detected: params.title_detected,
                audio_check: resolved.audio_check,
                in_person_setup: resolved.in_person_setup.clone(),
                audio: config.audio,
            },
            CaptureOutputs {
                live: live_queue.clone(),
                events,
            },
        )
        .map_err(IpcError::from)?;
    Ok((
        handle,
        Prepared {
            live_queue,
            last_meters,
            discard_requested,
            resolved_in_person: resolved.in_person_setup.is_some(),
            binding,
        },
    ))
}

/// Cancels a start still opening its devices: its commit stops what it
/// opened instead of activating it.
fn cancel_start(s: &Shared, reason: &str) {
    if let Some(start) = lock(&s.starting).as_mut()
        && start.cancelled.is_none()
    {
        start.cancelled = Some(reason.to_owned());
    }
}

/// A capture warning's kind, for logs (never its device text).
fn warning_kind(warning: &CaptureWarning) -> &'static str {
    match warning {
        CaptureWarning::TrackDown { .. } => "track_down",
        CaptureWarning::TrackResumed { .. } => "track_resumed",
        CaptureWarning::DiskLow { .. } => "disk_low",
        CaptureWarning::PreviewUnavailable => "preview_unavailable",
    }
}

/// The tag that asks recognition to detect the language. As a start or
/// session language it overrides the configured default: the journal keeps
/// it, so processing does not fall back to `default_language` either.
const AUTO_LANGUAGE: &str = "auto";

/// Accept a trimmed [recording language tag](broscribe_core::config::valid_recording_language_tag)
/// or [`AUTO_LANGUAGE`] in any case.
fn session_language(tag: &str) -> Result<String, IpcError> {
    let tag = tag.trim();
    if tag.eq_ignore_ascii_case(AUTO_LANGUAGE) {
        Ok(AUTO_LANGUAGE.to_owned())
    } else if broscribe_core::config::valid_recording_language_tag(tag) {
        Ok(tag.to_owned())
    } else {
        Err(invalid_language())
    }
}

fn invalid_language() -> IpcError {
    IpcError::from_core(&Error::InvalidInput(format!(
        "the language must be auto or a BCP 47 tag such as en or pt-BR, at most {} bytes",
        broscribe_ipc::live::MAX_LANGUAGE_BYTES
    )))
}

/// Whether a start is known to be for a remote meeting (design §5): a
/// detected meeting app started it, or a meeting app holds the mic right now
/// (any rule-matched app, whatever its policy). Without a detector nothing
/// can be observed later, so the start stays remote. Otherwise the start is
/// still classified as remote; the final job may settle on in person.
fn remote_confirmed(s: &Shared, params: &RecordStartParams) -> bool {
    params.app.is_some()
        || lock(&s.detector)
            .as_ref()
            .is_none_or(broscribe_detect::Detector::meeting_app_on_mic)
}

/// Records remote-meeting evidence for the final job's setup: a meeting app
/// held the mic during the recording.
pub(crate) fn meeting_app_on_mic(s: &Shared) {
    let mut session = lock(&s.session);
    let Some(active) = session.as_mut().filter(|a| a.awaiting_remote_evidence) else {
        return;
    };
    match active.handle.mark_meeting_app_seen() {
        Ok(()) => active.awaiting_remote_evidence = false,
        // Retried on every poll; warned about once per session.
        Err(error) if !active.evidence_warned => {
            active.evidence_warned = true;
            tracing::warn!(%error, "recording meeting-app evidence");
        }
        Err(_) => {}
    }
}

/// How often a detected start held off by a setup capture is retried.
const AUTO_RECORD_RETRY: Duration = Duration::from_millis(250);

/// What asked [`Daemon::auto_record`] to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoStart {
    /// Detection (policy `auto`).
    Detected,
    /// The user answered Record on an ask prompt while a setup capture or
    /// permission prompt held the start.
    Answered,
}

impl Daemon {
    /// Starts recording a detected meeting while it is still detected. A
    /// start refused as `busy` because a helper sample capture or permission
    /// prompt holds `checking_audio` is retried until admitted or the
    /// meeting ends. Any other failure is shown to the user, never dropped,
    /// and so is the end of a meeting the user asked to record.
    pub(crate) async fn auto_record(&self, params: RecordStartParams, origin: AutoStart) {
        loop {
            let s = Arc::clone(&self.shared);
            let rt = tokio::runtime::Handle::current();
            let attempt = params.clone();
            let error = match blocking(move || {
                start_recording(&s, attempt, rt, Admit::WhileDetected)
            })
            .await
            {
                Ok(_) => return,
                Err(error) => error,
            };
            match error.code.as_str() {
                "busy" => {
                    tokio::select! {
                        () = self.shared.shutdown.wait() => return,
                        () = tokio::time::sleep(AUTO_RECORD_RETRY) => continue,
                    }
                }
                MEETING_ENDED => {
                    let d = self.clone();
                    let _ = tokio::task::spawn_blocking(move || match origin {
                        AutoStart::Answered => d.shared.notify(answered_start_ended(
                            meeting_app_name(&d.shared, &params).as_deref(),
                        )),
                        // Not ended if its rule of now is to ask: rebuild from
                        // the current Asking detection and fence by generation.
                        AutoStart::Detected => {
                            drop(d.ask_current_asking_detection(params.app.as_deref()))
                        }
                    })
                    .await;
                    return;
                }
                // Another start won the race, or the daemon is going away.
                "already_exists" | IpcError::SHUTTING_DOWN => return,
                _ => {}
            }
            tracing::warn!(code = %error.code, "auto-record start failed: {}", error.message);
            let s = Arc::clone(&self.shared);
            let _ = tokio::task::spawn_blocking(move || {
                s.notify(auto_record_failed(
                    meeting_app_name(&s, &params).as_deref(),
                    &error,
                ));
            })
            .await;
            return;
        }
    }
}

/// The one decision to record a detected call, under the session lock: its rule of now still
/// says so. A choice saved later finds a running recording. `read`: the calendar just before.
fn still_wanted(s: &Shared, params: &RecordStartParams, read: Option<&CalendarRead>) -> bool {
    if let (Some(detector), Some(app)) = (lock(&s.detector).as_mut(), params.app.as_deref()) {
        // A call that is to be asked about now is asked about by the refused start.
        crate::detection::rejudge(s, detector, read, |judged| judged == app, |_, _| false);
    }
    detected_meeting_on(s, params)
}

/// The detected meeting is still on: its app is `Active` (detected, or the
/// user answered Record while it was asking). Without a detector or an app
/// nothing can end it.
fn detected_meeting_on(s: &Shared, params: &RecordStartParams) -> bool {
    match (lock(&s.detector).as_ref(), params.app.as_deref()) {
        (Some(detector), Some(app)) => detector.state(app) == broscribe_detect::DetectState::Active,
        _ => true,
    }
}

pub(crate) fn meeting_app_name(s: &Shared, params: &RecordStartParams) -> Option<String> {
    let app = params.app.as_deref()?;
    if let Some(name) = lock(&s.detector)
        .as_ref()
        .and_then(|detector| detector.rules().app(app).map(|rule| rule.name.clone()))
    {
        return Some(name);
    }
    Some(match app {
        "zoom" => "Zoom".into(),
        "teams" => "Microsoft Teams".into(),
        "meet" => "Google Meet".into(),
        "slack" => "Slack huddle".into(),
        "discord" => "Discord".into(),
        "webex" => "Webex".into(),
        other => {
            let mut letters = other.chars();
            let first = letters.next()?;
            format!("{}{}", first.to_uppercase(), letters.as_str())
        }
    })
}

fn automatic_stop_failed_notice(session: &str) -> NotificationRequest {
    NotificationRequest {
        id: format!("auto-stop-failed-{session}"),
        notice: Some(NoticeKind::AutoStopFailed),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Recording Needs Attention",
            "Recording needs attention",
        ),
        body: "Recording stopped, but saving couldn't start. BroScribe will try to recover it."
            .into(),
        actions: Vec::new(),
        meeting_id: None,
    }
}

fn answered_start_ended(app: Option<&str>) -> NotificationRequest {
    NotificationRequest {
        id: format!("autorecord-ended-{:08x}", rand::random::<u32>()),
        notice: Some(NoticeKind::CallEnded {
            app: app.map(str::to_owned),
        }),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Recording Didn't Start",
            "Recording didn't start",
        ),
        body: match app {
            Some(app) => format!("The {app} call ended before recording started."),
            None => "The call ended before recording started.".into(),
        },
        actions: Vec::new(),
        meeting_id: None,
    }
}

fn auto_record_failed(app: Option<&str>, error: &IpcError) -> NotificationRequest {
    let (code, cause) = broscribe_ipc::recording_words::start_refusal(error, false).map_or_else(
        || (String::new(), "Try starting the recording again.".into()),
        |(cause, _)| (error.code.clone(), cause),
    );
    let call = match app {
        Some(app) => format!("A {app} call"),
        None => "A call".into(),
    };
    NotificationRequest {
        id: format!("autorecord-failed-{:08x}", rand::random::<u32>()),
        notice: Some(NoticeKind::AutoRecordFailed {
            app: app.map(str::to_owned),
            code,
        }),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Couldn't Start Recording",
            "Couldn't start recording",
        ),
        body: format!("{call} was found, but BroScribe Agent couldn't record it. {cause}"),
        actions: Vec::new(),
        meeting_id: None,
    }
}

/// Holds capture admission (`checking_audio`) until dropped.
pub(crate) struct Reserved<'a>(&'a AtomicBool);
impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Stops the running session (only `expect`, when given) and queues its
/// final job; then starts or asks about meetings detected meanwhile. A
/// named session that is not the active one is `stale_session`: a stop meant
/// for an earlier recording never stops a newer one.
async fn stop_recording(s: Arc<Shared>, expect: Option<String>) -> Result<Value, IpcError> {
    blocking(move || {
        let stopped = stop_session(&s, expect.as_deref(), false).ok_or_else(|| match &expect {
            Some(id) => IpcError::from(lifecycle::stale_session(id)),
            None => IpcError::from_core(&Error::NotFound("no recording is running".into())),
        })?;
        resume_detections(&s);
        stopped
    })
    .await
}

/// Which session a stop may take.
#[derive(Clone, Copy)]
enum Select<'a> {
    Any,
    Session(&'a str),
    Interrupted(&'a str, &'a str),
    /// An automatic stop: only the decided session while that decision is
    /// still current ([`crate::autostop::AutoStop::confirms`]).
    Decision(&'a crate::autostop::StopDecision),
}

/// `None` when there is no session (or not `expect`) to stop. Capture stops
/// without waiting for inference or the library. `discard` (or a discard
/// intent written meanwhile) queues no final job; otherwise the final job
/// is queued through the discard fence ([`enqueue_record`]).
fn stop_session(
    s: &Arc<Shared>,
    expect: Option<&str>,
    discard: bool,
) -> Option<Result<Value, IpcError>> {
    stop_selected(s, expect.map_or(Select::Any, Select::Session), discard)
}

/// [`stop_session`] for `select`, checked under the session mutex that
/// takes the recording.
fn stop_selected(
    s: &Arc<Shared>,
    select: Select<'_>,
    discard: bool,
) -> Option<Result<Value, IpcError>> {
    let active = {
        let mut session = lock(&s.session);
        // Time passed and rules may have changed since the decision.
        if let (Some(active), Select::Decision(_)) = (session.as_mut(), select)
            && let Some(detector) = lock(&s.detector).as_ref()
        {
            // The next poll waits for this stop: an old microphone reading
            // may hide a call that took the microphone back.
            let now = detector.reading();
            let sighting = detector
                .recent_observation()
                .filter(|last| !crate::autostop::discontinuous(last.at, now))
                .and_then(|_| detector.sighting(active.auto_stop.watched_app()?));
            active.auto_stop.recheck(now.mono, sighting.as_ref());
        }
        match (session.as_ref(), select) {
            (None, _) => None,
            (Some(a), Select::Session(want) | Select::Interrupted(want, _))
                if a.handle.session_id() != want =>
            {
                None
            }
            (Some(a), Select::Decision(decision))
                if a.handle.session_id() != decision.session_id
                    || !a.auto_stop.confirms(decision) =>
            {
                None
            }
            (Some(a), _) => {
                // `checking_audio` is clear while a session runs: every
                // admission refuses under the session lock while one exists.
                s.checking_audio.store(true, Ordering::Release);
                // Marked stopping before the session mutex is released, so a
                // discard cleanup always sees it active or stopping until
                // its journal is closed (session → stopping set order).
                lock(&s.stopping_sessions).insert(a.handle.session_id().to_owned());
                // Its supervisors finish on their own; what they still
                // report is no longer this daemon's preview.
                s.own_preview(None);
                s.recording.store(false, Ordering::Release);
                session.take()
            }
        }
    }?;
    // No capture starts until this one has stopped.
    let reserved = Reserved(&s.checking_audio);
    let session_id = active.handle.session_id().to_owned();
    let mut entry = StoppedRecording {
        session_id: session_id.clone(),
        title: active.title.clone(),
        tags: active.handle.status().tags,
        stopped_at: chrono::Utc::now(),
        stop_reason: match select {
            Select::Interrupted(_, reason) => interrupted_stop(Some(reason)).map(str::to_owned),
            _ => None,
        },
        frozen_journal_folder: None,
        state: StoppedRecordingState::Queued { ahead: 0 },
    };
    active.live_stop.trigger();
    s.bus.publish(Event::StopReader {
        session_id: session_id.clone(),
    });
    let dismissed = if let Some(d) = lock(&s.detector).as_mut() {
        dismiss_covered(
            d,
            active.app.as_deref(),
            active.auto_stop.app().map(|a| a.app_id.as_str()),
        )
    } else {
        Vec::new()
    };
    active.live_queue.close();
    let stopped = active.handle.stop();
    if !dismissed.is_empty() {
        let daemon = Daemon {
            shared: Arc::clone(s),
        };
        for app in dismissed {
            daemon.expire_prompt_if_not_asking(&app);
        }
    }
    if entry.stop_reason.is_none()
        && let Ok(stopped) = &stopped
        && let Ok(manifest) = broscribe_capture::journal::load_manifest(&stopped.journal_dir)
    {
        entry.stop_reason = interrupted_stop(manifest.stop_reason.as_deref()).map(str::to_owned);
    }
    #[cfg(test)]
    s.stop_handover.pass();
    let discarding = discard || lifecycle::has_discard_intent(&s.cfg.journal_root(), &session_id);
    {
        // The handover: the pending-save (or discarding) row appears, and
        // only then the stop's marker and capture reservation end, under
        // the session mutex install admission is decided under, so an
        // admission sees this recording in one form or the other.
        let _session = lock(&s.session);
        if discarding {
            set_discarding(
                s,
                &session_id,
                Some(StoppedRecording {
                    state: StoppedRecordingState::Discarding {
                        inspection_error: None,
                    },
                    ..entry
                }),
            );
        } else {
            let mut store = lock(&s.stopped);
            store.remove_session(&session_id);
            store.entries.push(entry);
        }
        lock(&s.stopping_sessions).remove(&session_id);
        drop(reserved);
    }
    s.publish_state();
    if discarding {
        if let Err(error) = &stopped {
            tracing::warn!(
                code = error.code(),
                "stopping discarded recording {session_id}"
            );
        }
        return Some(Ok(json!({ "session_id": session_id, "discarded": true })));
    }
    let queued = stopped.and_then(|stopped| {
        let input = RecordJobInput {
            session_id: stopped.session_id.clone(),
            journal_dir: stopped.journal_dir,
            cutoff: None,
            partial_rescue: None,
        };
        enqueue_record(s, RECORD_FINAL_KIND, &stopped.session_id, &input)
    });
    let outcome = match queued {
        Ok(Some(job)) => {
            let _ = scheduler::rerank_queued_stopped(s);
            s.publish_state();
            Ok(json!({ "session_id": session_id, "job_id": job }))
        }
        // Discarded meanwhile: the discard's cleanup owns the journal.
        Ok(None) => {
            mark_discarding(s, &session_id, None);
            Ok(json!({ "session_id": session_id, "discarded": true }))
        }
        Err(error) => {
            // The journal outlives the failure: recover it now if no capture
            // started meanwhile, else retry shortly. Until a sweep queues
            // its final job the row shows that retry and its code, never a
            // queue place nothing would advance.
            tracing::warn!(%error, "closing recording {session_id}; recovering its journal");
            note_unqueued(s, &session_id, error.code());
            retry_journal_recovery(s);
            Err(IpcError::from(error))
        }
    };
    kick_queue(s);
    Some(outcome)
}

/// What a stopped recording covered stays quiet until its app releases the
/// mic, whatever stopped it: the app that started it and, when the user
/// linked another call by hand (relink), that bound app too, so neither is
/// started again automatically for the call just saved. A recording with
/// neither (started by hand, never linked) covers every app detected
/// meanwhile, which that recording was taking. (After an automatic end its
/// own app is already cooling down.)
fn dismiss_covered(
    detector: &mut broscribe_detect::Detector,
    started_by: Option<&str>,
    bound: Option<&str>,
) -> Vec<String> {
    if started_by.is_none() && bound.is_none() {
        for open in detector.open_detections() {
            if open.state == broscribe_detect::DetectState::Active {
                detector.dismiss(&open.app_id);
            }
        }
        return Vec::new();
    }
    let mut dismissed = Vec::new();
    for app in started_by
        .into_iter()
        .chain(bound.filter(|b| Some(*b) != started_by))
    {
        detector.dismiss(app);
        dismissed.push(app.to_owned());
    }
    dismissed
}

/// After a stop: starts every other meeting app detected while recording
/// (still `Active`) and asks about every one still `Asking` without a
/// prompt, so a meeting that began during another's recording is not lost.
/// They are judged by the calendar of now first: a known Don't record neither
/// asks nor opens a device.
fn resume_detections(s: &Arc<Shared>) {
    if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() {
        return;
    }
    let none = |detector: &broscribe_detect::Detector| detector.open_detections().is_empty();
    if lock(&s.detector).as_ref().is_none_or(none) {
        return;
    }
    let read = read_calendars(s);
    let (events, open) = {
        let session = lock(&s.session);
        let recording = session.as_ref().and_then(|active| active.app.as_deref());
        let judged = |app: &str| Some(app) != recording;
        let mut detector = lock(&s.detector);
        let Some(detector) = detector.as_mut() else {
            return;
        };
        let events = crate::detection::rejudge(s, detector, read.as_ref(), judged, |_, _| false);
        (events, detector.open_detections())
    };
    let daemon = Daemon {
        shared: Arc::clone(s),
    };
    for event in events {
        if let broscribe_detect::DetectEvent::AskExpired { app_id } = event {
            daemon.expire_prompt_if_not_asking(&app_id);
        }
    }
    for open in open {
        let params = crate::detection::detected_start(open.app_id, open.title);
        match open.state {
            broscribe_detect::DetectState::Active => {
                let daemon = daemon.clone();
                tokio::spawn(async move { daemon.auto_record(params, AutoStart::Detected).await });
            }
            broscribe_detect::DetectState::Asking => {
                daemon.ask_to_record_if_asking_generation(params, open.generation);
            }
            _ => {}
        }
    }
}

/// What one recovery sweep left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Swept {
    /// A journal could not be recovered for a reason that may pass (I/O),
    /// or its final job could not be queued: sweep again later. Corrupt
    /// journals never ask for this.
    retry: bool,
    mutated_queue: bool,
    issues_changed: bool,
    stopped_changed: bool,
    requeued: bool,
}

#[derive(Debug)]
struct RecoveredSession {
    session_id: String,
    journal_dir: PathBuf,
    mutated_queue: bool,
    retained_verification: bool,
}

#[derive(Debug, Default)]
struct QueuedRecovery {
    issues: Vec<JournalIssue>,
    ready: Vec<RecoveredSession>,
    mutated_queue: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ReconcileOutcome {
    stopped_changed: bool,
    requeued: bool,
    retry: bool,
}

/// Queues final jobs for journals no session owns; `None` when a capture
/// runs or is being admitted, so nothing was swept. Publishes state at most
/// once and kicks the scheduler when queue or stopped rows changed.
fn sweep_orphans(s: &Shared) -> broscribe_core::Result<Option<Swept>> {
    let Some(swept) = sweep_orphans_inner(s)? else {
        return Ok(None);
    };
    let mut reranked = false;
    if swept.mutated_queue || swept.requeued {
        reranked = scheduler::rerank_queued_stopped(s).0;
    }
    if swept.issues_changed || swept.stopped_changed || reranked {
        s.publish_state();
    }
    if swept.mutated_queue || swept.requeued {
        kick_queue(s);
    }
    Ok(Some(swept))
}

fn sweep_orphans_inner(s: &Shared) -> broscribe_core::Result<Option<Swept>> {
    if !s.lib.profile_location_confirmed() {
        return Ok(None);
    }
    let journal_ops = lock(&s.journal_ops);
    sweep_orphans_locked(s, &journal_ops)
}

fn sweep_orphans_locked(
    s: &Shared,
    _journal_ops: &MutexGuard<'_, ()>,
) -> broscribe_core::Result<Option<Swept>> {
    if !s.lib.profile_location_confirmed() {
        return Ok(None);
    }
    #[cfg(test)]
    s.sweep_gate.pass();
    {
        let session = lock(&s.session);
        if s.stopping.load(Ordering::Acquire)
            || session.is_some()
            || s.checking_audio.swap(true, Ordering::AcqRel)
        {
            return Ok(None);
        }
    }
    let OrphanRecovery { recovered, failed } = {
        let _reserved = Reserved(&s.checking_audio);
        s.engine
            .recover_orphans(&s.cfg.journal_root(), s.lib.root())?
    };
    let root = s.cfg.journal_root();
    let discards = DiscardStatusBatch::load(s.lib.root(), &root);
    let mut issues: Vec<JournalIssue> = Vec::new();
    let mut seen_sessions: HashSet<String> = HashSet::new();
    for failure in &failed {
        let suppress_discarded = discards.discard_fenced(&failure.session_id)
            && (failure.code == journal::OPEN_CHUNK_MISSING
                || lifecycle::is_legacy_discard(&root, &failure.session_id).unwrap_or(false));
        if !suppress_discarded {
            seen_sessions.insert(failure.session_id.clone());
            issues.push(JournalIssue {
                session_id: failure.session_id.clone(),
                code: failure.code.clone(),
                corrupt: failure.corrupt,
            });
        }
    }
    let queued = queue_recovered(s, recovered);
    for issue in queued.issues {
        if seen_sessions.insert(issue.session_id.clone()) {
            issues.push(issue);
        }
    }
    for issue in intent_issues_in(&discards, &root) {
        if seen_sessions.insert(issue.session_id.clone()) {
            issues.push(issue);
        }
    }
    let reconcile = reconcile_recovered_stopped(s, &queued.ready);

    let issues_need_retry = issues
        .iter()
        .any(|i| !i.corrupt && !journal::needs_user_resolution(&i.code));
    let issues_changed = record_journal_issues(s, issues);
    Ok(Some(Swept {
        retry: issues_need_retry || reconcile.retry,
        mutated_queue: queued.mutated_queue,
        issues_changed,
        stopped_changed: reconcile.stopped_changed,
        requeued: reconcile.requeued,
    }))
}

/// What the user is told of a journal that failed with `error`.
fn journal_issue(session_id: String, error: &Error) -> JournalIssue {
    JournalIssue {
        session_id,
        code: error.code().to_owned(),
        corrupt: matches!(error, Error::Schema(_)),
    }
}

/// Discard intents that cannot be read (IDs and codes only): their
/// recordings stay listed as discarding, and their cleanup cannot go on
/// until they read again, so each needs attention. A damaged one
/// (`schema`) is corrupt; one that cannot be reached is retried.
fn intent_issues_in(discards: &DiscardStatusBatch, root: &std::path::Path) -> Vec<JournalIssue> {
    let intents = match lifecycle::discard_intents(root) {
        Ok(intents) => intents,
        Err(error) => {
            tracing::warn!(code = error.code(), "listing discarded recordings");
            return Vec::new();
        }
    };
    intents
        .into_iter()
        .filter(|id| discards.discard_requested(id).unwrap_or(true))
        .filter_map(
            |session_id| match lifecycle::is_legacy_discard(root, &session_id) {
                Ok(_) | Err(Error::NotFound(_)) => None,
                Err(error) => Some(journal_issue(session_id, &error)),
            },
        )
        .collect()
}

/// Keeps the sweep's failures for diagnosis (IDs and codes only), in place
/// of the earlier sweep's; a newly corrupt journal is logged once, not at
/// every sweep. Returns whether `s.journal_issues` changed without publishing.
fn record_journal_issues(s: &Shared, mut issues: Vec<JournalIssue>) -> bool {
    issues.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    let mut current = lock(&s.journal_issues);
    let existing: HashSet<(&str, &str, bool)> = current
        .iter()
        .map(|i| (i.session_id.as_str(), i.code.as_str(), i.corrupt))
        .collect();
    for issue in issues
        .iter()
        .filter(|i| !existing.contains(&(i.session_id.as_str(), i.code.as_str(), i.corrupt)))
    {
        tracing::warn!(
            session = %issue.session_id,
            code = %issue.code,
            corrupt = issue.corrupt,
            "recording journal not recovered; kept in place"
        );
    }
    let changed = *current != issues;
    *current = issues;
    changed
}

/// A stopped recording whose final job could not be queued (`code`): kept
/// as a journal issue that may pass, so its row shows the retry, until a
/// sweep queues the job (or finds another issue).
fn note_unqueued(s: &Shared, session_id: &str, code: &str) {
    {
        let mut issues = lock(&s.journal_issues);
        issues.retain(|i| i.session_id != session_id);
        issues.push(JournalIssue {
            session_id: session_id.to_owned(),
            code: code.to_owned(),
            corrupt: false,
        });
        issues.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    }
    s.publish_state();
}

/// Sweeps journals now, then again after `journal_retry`, doubling up to
/// hourly, until a sweep runs through with nothing left to retry (a
/// journal whose final job could not be queued at stop, or one whose
/// recovery failed for a reason that may pass), instead of leaving it to
/// the periodic sweep.
fn retry_journal_recovery(s: &Arc<Shared>) {
    const LONGEST: Duration = Duration::from_secs(60 * 60);
    if s.shutdown.is_triggered() {
        return;
    }
    let s = Arc::clone(s);
    let mut delay = s.cfg.journal_retry;
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        if let Err(error) = sweep_orphans(&s) {
            tracing::warn!(code = error.code(), "recovering recording journals");
        }
        return;
    };
    {
        let mut running = lock(&s.journal_retry_running);
        if let Some(requested) = running.as_mut() {
            *requested = true;
            drop(running);
            s.journal_retry_wake.notify_one();
            return;
        }
        *running = Some(false);
    }
    rt.spawn(async move {
        while !s.shutdown.is_triggered() {
            *lock(&s.journal_retry_running) = Some(false);
            let swept = Arc::clone(&s);
            match tokio::task::spawn_blocking(move || sweep_orphans(&swept)).await {
                Ok(Ok(Some(Swept { retry: false, .. }))) | Err(_) => {
                    let mut running = lock(&s.journal_retry_running);
                    if *running == Some(true) {
                        delay = s.cfg.journal_retry;
                        continue;
                    }
                    *running = None;
                    return;
                }
                // A capture runs or is being admitted, or something is left
                // to retry: try again later.
                Ok(Ok(Some(_) | None)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(code = error.code(), "recovering recording journals")
                }
            }
            sweep_due_within(&s, delay);
            tokio::select! {
                () = s.shutdown.wait() => break,
                () = s.journal_retry_wake.notified() => {
                    delay = s.cfg.journal_retry;
                    continue;
                }
                () = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(LONGEST);
        }
        *lock(&s.journal_retry_running) = None;
    });
}

/// The next journal recovery sweep runs within `after`; an earlier one
/// already planned stays the one shown.
fn sweep_due_within(s: &Shared, after: Duration) {
    let now = Instant::now();
    let at = now + after;
    let mut next = lock(&s.journal_sweep_at);
    if next.is_none_or(|due| due <= now || due > at) {
        *next = Some(at);
    }
}

/// "Process now" (plan §14.2): a provisional job over the durable chunks so
/// far of `session_id`, only while it is the active recording (else
/// `stale_session`); capture continues. The cutoff is taken under the
/// session mutex that checked the session.
fn process_now(s: &Shared, session_id: &str) -> Result<Value, IpcError> {
    let (session_id, cutoff, journal_dir) = {
        let mut session = lock(&s.session);
        let active = session
            .as_mut()
            .filter(|a| a.handle.session_id() == session_id)
            .ok_or_else(|| IpcError::from(lifecycle::stale_session(session_id)))?;
        let cutoff = active.handle.snapshot_cutoff().map_err(IpcError::from)?;
        let id = active.handle.session_id().to_owned();
        let dir = s.cfg.journal_root().join(&id);
        (id, cutoff, dir)
    };
    let key = RecordJobInput::provisional_key(&session_id, &cutoff);
    let input = RecordJobInput {
        session_id: session_id.clone(),
        journal_dir,
        cutoff: Some(cutoff),
        partial_rescue: None,
    };
    let job = enqueue_record(s, RECORD_PROVISIONAL_KIND, &key, &input)
        .map_err(IpcError::from)?
        .ok_or_else(|| {
            IpcError::new(
                lifecycle::RECORDING_DISCARDED,
                "the recording was discarded",
            )
        })?;
    kick_queue(s);
    Ok(json!({ "session_id": session_id, "job_id": job }))
}

/// Startup recovery: queues final jobs for journals left by a crash. A
/// journal whose final job already exists keeps that job as it is:
/// re-enqueueing would restart failed or exhausted work with fresh
/// attempts, bypassing its backoff. Failures that may pass are retried in
/// the background; an unlistable journal root is retried the same way.
fn recover_sessions(s: &Arc<Shared>) {
    match sweep_orphans(s) {
        Ok(Some(Swept { retry: false, .. })) => {}
        Ok(_) => retry_journal_recovery(s),
        Err(error) => {
            tracing::warn!(code = error.code(), "recovering recording journals");
            retry_journal_recovery(s);
        }
    }
}

/// Queues a final job for each of `orphans` that has none (in one batched
/// library write transaction with a single pre-filter and writer-lock
/// `DiscardStatusBatch`); returns issues, ready sessions for stopped-row
/// reconciliation, and whether the queue mutated.
fn queue_recovered(s: &Shared, orphans: Vec<StoppedSession>) -> QueuedRecovery {
    let mut out = QueuedRecovery::default();
    if orphans.is_empty() {
        return out;
    }
    let root = s.cfg.journal_root();
    let pre_discards = DiscardStatusBatch::load(s.lib.root(), &root);
    let mut candidates: Vec<(StoppedSession, Value, JobId)> = Vec::new();
    for o in orphans {
        match pre_discards.classify_publication(&o.journal_dir, &o.session_id) {
            PublicationCheck::Blocked => continue,
            PublicationCheck::Uncertain(error) => {
                tracing::warn!(
                    session = %o.session_id,
                    code = error.code(),
                    "could not check publication fence for recovered recording"
                );
                out.issues.push(journal_issue(o.session_id, &error));
                continue;
            }
            PublicationCheck::Allowed => {}
        }
        let input = RecordJobInput {
            session_id: o.session_id.clone(),
            journal_dir: o.journal_dir.clone(),
            cutoff: None,
            partial_rescue: None,
        };
        let value = match serde_json::to_value(input) {
            Ok(v) => v,
            Err(e) => {
                out.issues.push(JournalIssue {
                    session_id: o.session_id,
                    code: Error::Internal(e.to_string()).code().to_owned(),
                    corrupt: false,
                });
                continue;
            }
        };
        let id = JobId::for_key(RECORD_FINAL_KIND, &o.session_id);
        candidates.push((o, value, id));
    }
    if candidates.is_empty() {
        return out;
    }

    let candidate_ids: Vec<String> = candidates
        .iter()
        .map(|(o, _, _)| o.session_id.clone())
        .collect();
    let write_res = s.lib.write(|tx| {
        let queue = Queue::open(tx.root())?;
        let fresh_discards = DiscardStatusBatch::load(tx.root(), &root);
        let mut batch_issues = Vec::new();
        let mut batch_ready = Vec::new();
        let mut batch_mutated = false;

        for (o, input, id) in candidates {
            match fresh_discards.classify_publication(&o.journal_dir, &o.session_id) {
                PublicationCheck::Blocked => continue,
                PublicationCheck::Uncertain(error) => {
                    tracing::warn!(
                        session = %o.session_id,
                        code = error.code(),
                        "could not check publication fence for recovered recording"
                    );
                    batch_issues.push(journal_issue(o.session_id, &error));
                    continue;
                }
                PublicationCheck::Allowed => {}
            }
            let manifest = match journal::load_manifest(&o.journal_dir) {
                Ok(m) => m,
                Err(error) => {
                    batch_issues.push(journal_issue(o.session_id, &error));
                    continue;
                }
            };
            if let Err(error) = journal::check_library(&manifest, tx.root()) {
                batch_issues.push(journal_issue(o.session_id, &error));
                continue;
            }
            if manifest.stop_reason.as_deref() == Some("start_failed") {
                continue;
            }
            let cancelled =
                lock(&s.unfenced_starts).get(&o.session_id) == Some(&manifest.started_at);
            if cancelled {
                mark_failed_start(s, &o.session_id, &o.journal_dir);
                continue;
            }
            let retained_finished = match lifecycle::retained_journal_is_finished(&o.journal_dir) {
                Ok(v) => v,
                Err(error) => {
                    batch_issues.push(journal_issue(o.session_id, &error));
                    continue;
                }
            };
            if retained_finished {
                match queue.get(&id) {
                    Ok(job)
                        if tx.library().matches_recording_job_journal(
                            &job,
                            &o.session_id,
                            &o.journal_dir,
                        ) && !final_job_is_finished(&job) =>
                    {
                        batch_ready.push(RecoveredSession {
                            session_id: o.session_id,
                            journal_dir: o.journal_dir,
                            mutated_queue: false,
                            retained_verification: true,
                        });
                    }
                    Ok(_) | Err(Error::NotFound(_)) => {}
                    Err(error) => {
                        batch_issues.push(journal_issue(o.session_id, &error));
                    }
                }
                continue;
            }
            let outcome = match queue.get(&id) {
                Ok(job)
                    if tx.library().matches_recording_job_journal(
                        &job,
                        &o.session_id,
                        &o.journal_dir,
                    ) =>
                {
                    let failed_partial =
                        job.state == JobState::Failed && job.input.get("partial_rescue").is_some();
                    if !final_job_is_finished(&job) && !failed_partial {
                        Ok(false)
                    } else {
                        queue
                            .restart_finished(tx, RECORD_FINAL_KIND, &o.session_id, input)
                            .map(|_| true)
                    }
                }
                Ok(_) => Err(recording_job_conflict()),
                Err(Error::NotFound(_)) => queue
                    .enqueue(tx, RECORD_FINAL_KIND, &o.session_id, input)
                    .map(|_| true),
                Err(e) => Err(e),
            };
            match outcome {
                Ok(mutated) => {
                    batch_mutated |= mutated;
                    batch_ready.push(RecoveredSession {
                        session_id: o.session_id,
                        journal_dir: o.journal_dir,
                        mutated_queue: mutated,
                        retained_verification: false,
                    });
                }
                Err(error) => {
                    tracing::warn!(
                        session = %o.session_id,
                        code = error.code(),
                        "could not queue a recovered recording"
                    );
                    batch_issues.push(journal_issue(o.session_id, &error));
                }
            }
        }
        Ok((batch_issues, batch_ready, batch_mutated))
    });

    match write_res {
        Ok((issues, ready, mutated)) => {
            out.issues.extend(issues);
            out.ready = ready;
            out.mutated_queue = mutated;
        }
        Err(error) => {
            for session_id in candidate_ids {
                tracing::warn!(
                    session = %session_id,
                    code = error.code(),
                    "could not queue a recovered recording"
                );
                out.issues.push(journal_issue(session_id, &error));
            }
        }
    }
    out
}

/// 3-step fenced reconciliation of `ready` recovered sessions into `s.stopped`
/// (called under `_journal_ops` in `sweep_orphans_locked`), strictly audited by
/// `cleanup::unchecked_inspections`.
fn reconcile_recovered_stopped(s: &Shared, ready: &[RecoveredSession]) -> ReconcileOutcome {
    if ready.is_empty() {
        return ReconcileOutcome::default();
    }
    let root = s.cfg.journal_root();
    let mut outcome = ReconcileOutcome::default();

    for attempt in 0..4 {
        // Step 1: O(N) fast-path under brief `s.stopped` lock.
        let (saved_gen_before, needed): (u64, Vec<&RecoveredSession>) = {
            let store = lock(&s.stopped);
            let stopped_idx: HashMap<&str, usize> = store
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| (e.session_id.as_str(), i))
                .collect();
            let needed = ready
                .iter()
                .filter(|r| match stopped_idx.get(r.session_id.as_str()).copied() {
                    None => true,
                    Some(idx) => is_recovery_placeholder(&store.entries[idx].state),
                })
                .collect();
            (store.saved_gen, needed)
        };
        if needed.is_empty() {
            return outcome;
        }

        // Steps 2 + 3: read queue/manifests off `s.stopped` under `s.lib.admit`,
        // then commit under brief `s.stopped` fenced on `saved_gen_before`.
        let admit_res = s.lib.admit(|| {
            let queue = match Queue::open_existing(s.lib.root())? {
                Some(queue) => queue,
                None => return Ok((Vec::new(), false)),
            };
            let discards = DiscardStatusBatch::load(s.lib.root(), &root);
            let snap = scheduler::own_jobs(s, &queue)?;
            let classifier = scheduler::StoppedJobClassifier::new_readonly(s, &queue, &snap);

            let mut prepared: Vec<(StoppedRecording, bool, bool)> = Vec::new();
            let mut had_read_error = false;
            for r in &needed {
                match discards.classify_publication(&r.journal_dir, &r.session_id) {
                    PublicationCheck::Blocked => continue,
                    PublicationCheck::Uncertain(_) => {
                        had_read_error = true;
                        continue;
                    }
                    PublicationCheck::Allowed => {}
                }
                match lifecycle::retained_journal_is_finished(&r.journal_dir) {
                    Err(_) => {
                        had_read_error = true;
                        continue;
                    }
                    Ok(true) if !r.retained_verification => continue,
                    Ok(_) => {}
                }
                let job = match queue.get(&JobId::for_key(RECORD_FINAL_KIND, &r.session_id)) {
                    Ok(job) => job,
                    Err(Error::NotFound(_)) => continue,
                    Err(_) => {
                        had_read_error = true;
                        continue;
                    }
                };
                if !s
                    .lib
                    .matches_recording_job_journal(&job, &r.session_id, &r.journal_dir)
                    || final_job_is_finished(&job)
                {
                    continue;
                }
                let Some(state) = classifier.classify(&job) else {
                    continue;
                };
                let manifest = match journal::load_manifest(&r.journal_dir) {
                    Ok(manifest) => manifest,
                    Err(_) => {
                        had_read_error = true;
                        continue;
                    }
                };
                if journal::check_library(&manifest, s.lib.root()).is_err() {
                    continue;
                }
                let mut row = stopped_journal(s, &r.journal_dir, &manifest, false);
                let is_failed = matches!(state, StoppedRecordingState::Failed { .. });
                let is_queued = matches!(state, StoppedRecordingState::Queued { .. });
                row.state = state;
                prepared.push((row, !r.mutated_queue && is_failed, is_queued));
            }
            Ok((prepared, had_read_error))
        });

        let (prepared, had_read_error) = match admit_res {
            Ok(pair) => pair,
            Err(_) => {
                outcome.retry = true;
                return outcome;
            }
        };
        if had_read_error {
            outcome.retry = true;
        }
        if prepared.is_empty() {
            return outcome;
        }

        let mut store = lock(&s.stopped);
        if store.saved_gen != saved_gen_before {
            drop(store);
            if attempt == 3 {
                outcome.retry = true;
                return outcome;
            }
            continue;
        }
        let mut stopped_idx: HashMap<String, usize> = store
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.session_id.clone(), i))
            .collect();
        let mut mark_rebuilt: Vec<String> = Vec::new();
        for (row, quiet_failed, is_queued) in prepared {
            let id = row.session_id.clone();
            match stopped_idx.get(&id).copied() {
                None => {
                    let idx = store.entries.len();
                    store.entries.push(row);
                    stopped_idx.insert(id.clone(), idx);
                    if quiet_failed {
                        mark_rebuilt.push(id);
                    }
                    outcome.stopped_changed = true;
                    outcome.requeued |= is_queued;
                }
                Some(idx) if is_recovery_placeholder(&store.entries[idx].state) => {
                    store.entries[idx] = row;
                    if quiet_failed {
                        mark_rebuilt.push(id);
                    }
                    outcome.stopped_changed = true;
                    outcome.requeued |= is_queued;
                }
                Some(_) => {}
            }
        }
        if !mark_rebuilt.is_empty() {
            let mut rebuilt = lock(&s.rebuilt_stopped);
            for id in mark_rebuilt {
                rebuilt.insert(id);
            }
        }
        return outcome;
    }

    outcome
}

/// Repairs what the index's pending marks list (or rebuilds it when they ask
/// for that) under the library lock, and only then reports it current; files
/// it could not read stay listed and are reported, never as current.
fn repair_index(s: &Shared) {
    let state = repaired_index(&s.lib);
    *lock(&s.index) = state;
}

fn repaired_index(lib: &Library) -> IndexState {
    use broscribe_core::index::Index;
    let repair = || {
        // After an update every meeting is indexed again, in small steps.
        Index::backfill_in_turns(lib, 25)?;
        lib.write_batch_turn(Index::repair_pending)
    };
    match repair() {
        Ok(report) => {
            let skipped =
                report.skipped.len() + report.rebuilt.as_ref().map_or(0, |r| r.skipped.len());
            if skipped == 0 {
                IndexState::Current
            } else {
                tracing::warn!(skipped, "index repair skipped unreadable files");
                IndexState::Pending { skipped }
            }
        }
        // Every search is current, only steps of an update wait: the next
        // check goes on with them.
        Err(Error::LibraryBusy(_))
            if Index::health(lib.root()).is_ok_and(|health| health.is_current()) =>
        {
            IndexState::Current
        }
        Err(error) => {
            tracing::warn!(code = error.code(), "repairing the index");
            IndexState::Failed {
                code: error.code().to_owned(),
            }
        }
    }
}

fn retire_absent_discards(s: &Arc<Shared>) {
    match lifecycle::retire_absent_legacy_discards(&s.lib) {
        Ok(true) => refresh_stopped(s),
        Ok(false) => {}
        Err(error) => tracing::warn!(code = error.code(), "retiring a removed recording folder"),
    }
}

/// Cap per `maintain_index` tick (~8,192 rows) so multi-GB libraries convert
/// steadily in O(N) total time without stalling housekeeping.
const DAEMON_VECTOR_BATCHES_PER_TICK: usize = 16;

fn capture_busy(s: &Shared) -> bool {
    s.is_recording() || s.checking_audio.load(Ordering::Acquire)
}

/// The periodic index pass: repairs the index unless the on-disk verdict
/// (marks, database presence and completeness, read without a lock and
/// never creating anything) says it is current and this agent already
/// shows it current. Marks a busy library, unreadable files or another
/// process (a CLI write that crashed or found the library busy) left, and
/// a missing or incomplete database of a nonempty library, are read from
/// disk, never only from what this agent last saw. Publishes a changed
/// state. Runs bounded legacy `f32`→`f16` vector conversion afterwards when
/// idle (never while recording, and never running `VACUUM` compaction here).
fn maintain_index(s: &Arc<Shared>) {
    retire_absent_discards(s);
    let current = broscribe_core::index::Index::health_for(&s.lib)
        .is_ok_and(|health| !health.needs_maintenance());
    let before = lock(&s.index).clone();
    if !(current && before == IndexState::Current) {
        repair_index(s);
        if *lock(&s.index) != before {
            s.publish_state();
        }
    }
    if capture_busy(s) || s.shutdown.is_triggered() {
        return;
    }
    let mut cursor = lock(&s.vector_migration_cursor).take();
    let res = broscribe_core::index::VectorCache::convert_f32_in_turns(
        &s.lib,
        Some(DAEMON_VECTOR_BATCHES_PER_TICK),
        &mut cursor,
        || s.shutdown.is_triggered() || capture_busy(s),
    );
    match res {
        Ok(_) => *lock(&s.vector_migration_cursor) = cursor,
        Err(error) => {
            *lock(&s.vector_migration_cursor) = None;
            if !matches!(
                error,
                Error::Service {
                    code: "interrupted",
                    ..
                }
            ) {
                tracing::warn!(code = error.code(), "converting legacy f32 vectors to f16");
            }
        }
    }
}

/// Hourly idle vector-cache compaction pass: reclaims space after `f32`→`f16`
/// conversion when not recording and when both `.index/` and the capture
/// journal volume have sufficient headroom.
fn compact_vectors(s: &Arc<Shared>) {
    if capture_busy(s) || s.shutdown.is_triggered() {
        return;
    }
    let Some(info) = lock(&s.system_info).clone() else {
        return;
    };
    let journal_root = s.cfg.journal_root();
    if let Err(error) = broscribe_core::index::VectorCache::compact_migrated_cache(
        &s.lib,
        |path| info.free_disk_bytes(path),
        &[journal_root.as_path()],
        || capture_busy(s),
        || s.shutdown.is_triggered(),
    ) && !matches!(
        error,
        Error::Service {
            code: "interrupted",
            ..
        }
    ) {
        tracing::warn!(code = error.code(), "compacting migrated vector cache");
    }
}

// ---- install admission ----

/// One client connection of the agent ([`Daemon::connect`]). Dropping it
/// (the connection closed) ends an install admission it acquired and did
/// not confirm.
pub struct ClientConnection {
    daemon: Daemon,
    lifetime: ConnectionLifetime,
    events: crate::dictation::Events,
    dictation_events: Option<tokio::sync::mpsc::Receiver<broscribe_ipc::dictation::DictationEvent>>,
}

#[derive(Clone)]
struct ConnectionLifetime {
    id: ConnectionId,
    closed: Arc<AtomicBool>,
}

impl ConnectionLifetime {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl ClientConnection {
    pub(crate) fn take_dictation_events(
        &mut self,
    ) -> tokio::sync::mpsc::Receiver<broscribe_ipc::dictation::DictationEvent> {
        self.dictation_events
            .take()
            .expect("one private event stream per connection")
    }

    /// Answers one request on this connection.
    pub async fn handle(&self, req: Request) -> Response {
        self.daemon.handle_on(Some(self), req).await
    }
    pub(crate) fn is_closed(&self) -> bool {
        self.lifetime.is_closed()
    }

    pub(crate) async fn disconnect(&self) {
        if self.mark_closed() {
            let shared = self.daemon.shared.clone();
            let id = self.lifetime.id;
            let _ = tokio::task::spawn_blocking(move || disconnect_client(&shared, id)).await;
        }
    }

    fn mark_closed(&self) -> bool {
        if self.lifetime.closed.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.daemon
            .shared
            .dictation
            .mark_disconnected(self.lifetime.id);
        true
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        if !self.mark_closed() {
            return;
        }
        let shared = self.daemon.shared.clone();
        let id = self.lifetime.id;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || disconnect_client(&shared, id));
        } else {
            disconnect_client(&shared, id);
        }
    }
}

fn disconnect_client(s: &Shared, id: ConnectionId) {
    s.dictation.disconnect(id);
    let ended = {
        let _session = lock(&s.session);
        lock(&s.install).connection_closed(id)
    };
    if ended {
        s.kick.notify_one();
        s.publish_state();
    }
}

fn dictation_call(
    s: &Shared,
    owner: Option<(ConnectionLifetime, crate::dictation::Events)>,
    call: Call,
) -> Result<Value, IpcError> {
    let owner = || {
        owner.clone().ok_or_else(|| {
            IpcError::new(
                IpcError::INVALID_REQUEST,
                "dictation capture requires a client connection",
            )
        })
    };
    let temporary = matches!(
        call,
        Call::DictationStartTemporary(_)
            | Call::DictationStartGuarded {
                temporary: true,
                ..
            }
    );
    match call {
        Call::DictationTargetDecision {
            dictation_id,
            attempt,
            allowed,
        } => {
            let (owner, _) = owner()?;
            s.dictation.target_decision(
                owner.id,
                &dictation_id,
                attempt,
                allowed
                    && !owner.is_closed()
                    && !s.stopping.load(Ordering::Acquire)
                    && !s.shutdown.is_triggered(),
            )?;
            Ok(json!({}))
        }
        Call::DictationStart(params)
        | Call::DictationStartTemporary(params)
        | Call::DictationStartGuarded { params, .. } => {
            let (owner, events) = owner()?;
            let id = admit_dictation(s, Some(&owner))?;
            to_value(
                &s.dictation
                    .start(id, owner.id, events, params, temporary, || {
                        s.stopping.load(Ordering::Acquire)
                            || s.shutdown.is_triggered()
                            || owner.is_closed()
                    })?,
            )
        }
        Call::DictationRetranscribe { id, revision } => {
            let (owner, events) = owner()?;
            let session = admit_dictation(s, Some(&owner))?;
            to_value(
                &s.dictation
                    .retranscribe(session, owner.id, events, id, revision, || {
                        s.stopping.load(Ordering::Acquire)
                            || s.shutdown.is_triggered()
                            || owner.is_closed()
                    })?,
            )
        }
        Call::DictationWarmup => {
            let id = admit_dictation(s, None)?;
            to_value(&s.dictation.warmup(id)?)
        }
        Call::DictationFinish {
            dictation_id,
            check_speech,
        } => {
            let processing = s
                .dictation
                .finish(owner()?.0.id, &dictation_id, check_speech)?;
            Ok(json!({"processing": processing}))
        }
        Call::DictationCancel { dictation_id } => {
            s.dictation.cancel(owner()?.0.id, &dictation_id)?;
            Ok(json!({"cancelled": true}))
        }
        Call::DictationSetTranslate {
            dictation_id,
            translate_to,
        } => {
            s.dictation
                .set_translate(owner()?.0.id, &dictation_id, translate_to)?;
            Ok(json!({"translate_to_set": true}))
        }
        Call::DictationStatus => to_value(&s.dictation.status()),
        Call::DictationRecentsList { before } => to_value(&s.dictation.recents(before.as_ref())?),
        _ => unreachable!("only connection-scoped dictation calls are routed here"),
    }
}

fn admit_dictation(
    s: &Shared,
    owner: Option<&ConnectionLifetime>,
) -> Result<broscribe_core::dictation::DictationId, IpcError> {
    let session = lock(&s.session);
    if owner.is_some_and(ConnectionLifetime::is_closed) {
        return Err(IpcError::new(
            "dictation_connection_closed",
            "the starting connection closed",
        ));
    }
    if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() {
        return Err(IpcError::new(
            IpcError::SHUTTING_DOWN,
            "the daemon is stopping",
        ));
    }
    lock(&s.install).refuse_capture()?;
    if session.is_some() || lock(&s.starting).is_some() || !lock(&s.stopping_sessions).is_empty() {
        return Err(IpcError::new(
            IpcError::RECORDING_ACTIVE,
            "a meeting recording is active",
        ));
    }
    if s.startup_pending.load(Ordering::Acquire) || s.checking_audio.load(Ordering::Acquire) {
        return Err(IpcError::new(
            IpcError::BUSY,
            "BroScribe Agent is recovering or another capture is active",
        ));
    }
    s.dictation.reserve(owner.map(|lifetime| lifetime.id))
}

/// Reserves shutdown under the same locks as capture and job admission.
/// Queued work stays durable for the next launch.
fn admit_idle_shutdown(s: &Shared) -> Result<(), IpcError> {
    let unload = {
        let session = lock(&s.session);
        let jobs = lock(&s.jobs);
        check_idle_shutdown(s, &session, &jobs)?;
        s.stopping.store(true, Ordering::Release);
        s.dictation.begin_unload()
    };
    s.dictation.finish_unload(unload);
    Ok(())
}

fn check_idle_shutdown(
    s: &Shared,
    session: &Option<Active>,
    jobs: &JobsState,
) -> Result<(), IpcError> {
    if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() {
        return Err(IpcError::new(
            IpcError::SHUTTING_DOWN,
            "the daemon is stopping",
        ));
    }
    if let Some(recording) = session.as_ref() {
        return Err(IpcError::new(
            IpcError::RECORDING_ACTIVE,
            format!(
                "recording {} is active; stop it before stopping BroScribe Agent",
                recording.handle.session_id()
            ),
        ));
    }
    lock(&s.install).refuse_capture()?;
    if s.dictation.is_active()
        || s.startup_pending.load(Ordering::Acquire)
        || s.checking_audio.load(Ordering::Acquire)
        || jobs.running.is_some()
        || s.retention.try_lock().is_err()
    {
        return Err(IpcError::new(
            IpcError::BUSY,
            "BroScribe Agent has work in progress",
        ));
    }
    let queue = Queue::open_existing(s.lib.root()).map_err(IpcError::from)?;
    if let Some(queue) = queue
        && queue
            .snapshot()
            .map_err(IpcError::from)?
            .jobs
            .iter()
            .any(|job| queue.is_held(job, s.probe.as_ref()))
    {
        return Err(IpcError::new(
            IpcError::BUSY,
            "the library has a running job",
        ));
    }
    Ok(())
}

/// Serializes a switch or restarted-agent hold's queue inspection with writers. Keep lock order library → session → jobs → install.
fn install(
    s: &Shared,
    connection: Option<&ConnectionLifetime>,
    call: &Call,
) -> Result<Value, IpcError> {
    let (outcome, unload) = if matches!(call, Call::LibrarySwitchAcquire | Call::ShutdownAcquire) {
        // Keep the IPC result intact: the outer transaction can fail while
        // taking the library lock, independently of the admission refusal.
        s.lib
            .write(|_| Ok(install_locked(s, connection, call)))
            .map_err(|error| match error {
                Error::LibraryBusy(message) => IpcError::new(IpcError::BUSY, message),
                other => IpcError::from(other),
            })?
    } else {
        install_locked(s, connection, call)
    }?;
    if let Some(guard) = unload {
        // The installed fence now blocks new starts. Wait for any earlier
        // open, teardown and reap with neither session nor library locked.
        s.dictation.finish_unload(guard);
    }
    if matches!(call, Call::InstallRelease { .. }) {
        s.kick.notify_one();
    }
    s.publish_state();
    Ok(outcome)
}

fn is_acquire(call: &Call) -> bool {
    matches!(
        call,
        Call::InstallAcquire | Call::LibrarySwitchAcquire | Call::ShutdownAcquire
    )
}

fn install_locked<'a>(
    s: &'a Shared,
    connection: Option<&ConnectionLifetime>,
    call: &Call,
) -> Result<(Value, Option<crate::dictation::UnloadGuard<'a>>), IpcError> {
    let session = lock(&s.session);
    if connection.is_some_and(ConnectionLifetime::is_closed) {
        return Err(IpcError::new(
            IpcError::ADMISSION_LOST,
            "the admission connection closed",
        ));
    }
    let connection = connection.map(|lifetime| lifetime.id);
    // Capturing, paused or in its stop grace (all an active session),
    // stopping (its pending-save row appears, under this mutex, only as
    // the stop's marker goes) or stopped and not saved yet; the stopped
    // list is known once startup recovery rebuilt it.
    let recording = session.is_some()
        || s.startup_pending.load(Ordering::Acquire)
        || !lock(&s.stopping_sessions).is_empty()
        || lock(&s.stopped)
            .entries
            .iter()
            .any(|r| r.state.is_pending_save());
    let outcome = match call {
        Call::ShutdownAcquire => {
            let connection = connection.ok_or_else(|| {
                IpcError::new(
                    IpcError::INVALID_REQUEST,
                    "daemon.stop_acquire needs a client connection to bind the hold to",
                )
            })?;
            let jobs = lock(&s.jobs);
            check_idle_shutdown(s, &session, &jobs)?;
            lock(&s.install)
                .acquire_job_fence(connection)
                .map(|fence| json!({ "fence": fence }))
        }
        Call::InstallAcquire | Call::LibrarySwitchAcquire => {
            let connection = connection.ok_or_else(|| {
                IpcError::new(
                    IpcError::INVALID_REQUEST,
                    "install.acquire needs a client connection to bind the admission to",
                )
            })?;
            if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() {
                return Err(IpcError::new(
                    IpcError::SHUTTING_DOWN,
                    "the daemon is stopping",
                ));
            }
            if recording {
                return Err(IpcError::new(
                    IpcError::RECORDING_ACTIVE,
                    "a recording is active or not saved yet; updates install after it is saved",
                ));
            }
            // A setup capture, audio check, permission prompt, a start
            // opening its devices, a capture still stopping, or a dictation.
            if s.checking_audio.load(Ordering::Acquire)
                || lock(&s.starting).is_some()
                || s.dictation.is_active()
            {
                return Err(IpcError::new(
                    IpcError::BUSY,
                    "another audio capture is in progress",
                ));
            }
            if s.retention.try_lock().is_err() {
                return Err(IpcError::new(IpcError::BUSY, "retention is in progress"));
            }
            if matches!(call, Call::LibrarySwitchAcquire) {
                let jobs = lock(&s.jobs);
                let queue = Queue::open(s.lib.root()).map_err(IpcError::from)?;
                let snapshot = queue.snapshot().map_err(IpcError::from)?;
                let pending = snapshot.pending_work(s.probe.as_ref(), &|_| Duration::ZERO);
                let moves = queue.pending_move_recoveries(&snapshot, s.probe.as_ref());
                if jobs.running.is_some()
                    || !pending.runnable.is_empty()
                    || pending.wake_at.is_some()
                    || !moves.runnable.is_empty()
                    || moves.wake_at.is_some()
                    || snapshot
                        .jobs
                        .iter()
                        .any(|job| queue.is_held(job, s.probe.as_ref()))
                {
                    return Err(IpcError::new(
                        IpcError::BUSY,
                        "the library has work in progress",
                    ));
                }
                lock(&s.install).acquire_job_fence(connection)
            } else {
                lock(&s.install).acquire(connection)
            }
            .map(|fence| json!({ "fence": fence }))
        }
        Call::InstallConfirm { fence } => {
            if recording {
                return Err(IpcError::new(
                    IpcError::ADMISSION_LOST,
                    "a recording is active or not saved yet",
                ));
            }
            lock(&s.install)
                .confirm(*fence)
                .map(|()| json!({ "fence": fence, "durable": true }))
        }
        Call::InstallRelease { fence } => lock(&s.install)
            .release(*fence)
            .map(|()| json!({ "released": fence })),
        other => Err(IpcError::new(
            "internal",
            format!("{} is not an install admission call", other.method()),
        )),
    };
    let unload = (outcome.is_ok() && is_acquire(call)).then(|| s.dictation.begin_unload());
    outcome.map(|value| (value, unload))
}

// ---- retention ----

fn sweep_orphan_temps(s: &Shared) {
    if s.is_shutting_down() || !s.lib.profile_location_confirmed() {
        return;
    }
    if let Err(error) = lifecycle::sweep_orphan_temps(&s.lib, &s.cfg.data_dir, s.probe.as_ref()) {
        tracing::warn!(code = error.code(), "removing abandoned temporary files");
    }
}

/// Retention and housekeeping at startup, then every `retention_every`.
/// Between those passes an index shown current is checked at the queue's
/// re-scan cadence (`poll_every`, 30 s by default), so one another process
/// lost, damaged or left marked stops showing current within about one
/// poll, not hours later. That bound is the timer's: the check waits for a
/// blocking thread and its repair for the library lock, so a loaded host or
/// a long library write delays it. It is a read-only check that takes no lock, a repair
/// under the library lock only when the index is not current, and a state
/// published only when it changed; never per status or meter, and never a
/// session or capture lock. An index already shown pending or failed is
/// left to the next pass rather than repaired at every poll.
async fn retention_loop(s: Arc<Shared>, startup: tokio::task::JoinHandle<()>) {
    let mut startup = Some(startup);
    loop {
        run_retention(Arc::clone(&s)).await;
        // The worker can finish (or fail to launch) before recovery. Let it
        // run concurrently, but never let the full-library temp sweep take
        // the writer ahead of startup.
        if let Some(startup) = startup.take() {
            let _ = startup.await;
        }
        if s.shutdown.is_triggered() {
            return;
        }
        let swept = s.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::sample::reclaim_abandoned(&swept);
            // Journals whose final job could not be queued when they stopped.
            match sweep_orphans(&swept) {
                Ok(Some(res)) if res.retry => retry_journal_recovery(&swept),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(code = error.code(), "recovering recording journals");
                    retry_journal_recovery(&swept);
                }
            }
            maintain_lifecycle(&swept);
            sweep_orphan_temps(&swept);
            maintain_index(&swept);
            compact_vectors(&swept);
        })
        .await;
        let mut compact_due = tokio::time::Instant::now() + s.cfg.compact_every;
        sweep_due_within(&s, s.cfg.retention_every);
        let due = tokio::time::Instant::now() + s.cfg.retention_every;
        loop {
            let now = tokio::time::Instant::now();
            let left = due.saturating_duration_since(now);
            if left.is_zero() {
                break;
            }
            let wait = left
                .min(s.cfg.poll_every)
                .min(compact_due.saturating_duration_since(now));
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = s.shutdown.wait() => return,
            }
            let now = tokio::time::Instant::now();
            if now >= due {
                break;
            }
            let do_compact = now >= compact_due;
            // Only an index shown current is checked here: one already
            // pending or failed (unreadable files, a busy library) is
            // repaired again at the next pass, never every poll.
            let checked = s.clone();
            let _ = tokio::task::spawn_blocking(move || {
                // A repaired pending list can be read again before the
                // next retention pass. Only restore requests here.
                register_interrupted_discards(&checked);
                refresh_stopped(&checked);
                if *lock(&checked.index) == IndexState::Current {
                    maintain_index(&checked);
                }
                if do_compact {
                    compact_vectors(&checked);
                }
            })
            .await;
            if do_compact {
                compact_due = tokio::time::Instant::now() + s.cfg.compact_every;
            }
        }
    }
}

/// One worker over the current library; it waits for its turn.
async fn run_retention(s: Arc<Shared>) {
    let reservation = tokio::select! {
        () = s.shutdown.wait() => return,
        reservation = Arc::clone(&s.retention).lock_owned() => reservation,
    };
    let s2 = Arc::clone(&s);
    match tokio::task::spawn_blocking(move || start_retention(&s2, reservation)).await {
        Ok(Ok(task)) => {
            let _ = task.await;
        }
        Ok(Err(error)) => tracing::debug!(code = error.code, "retention did not start"),
        Err(_) => tracing::debug!("retention start task failed"),
    }
}

fn start_retention(
    s: &Shared,
    reservation: OwnedMutexGuard<()>,
) -> Result<tokio::task::JoinHandle<()>, IpcError> {
    let _session = lock(&s.session);
    if s.stopping.load(Ordering::Acquire) || s.shutdown.is_triggered() {
        return Err(IpcError::new(
            IpcError::SHUTTING_DOWN,
            "the daemon is stopping",
        ));
    }
    lock(&s.install).refuse_capture()?;
    let mut cmd = s
        .cfg
        .worker
        .tokio_command(s.lib.root(), &[OsStr::new("retention")]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|error| {
        tracing::warn!(%error, "retention worker did not start");
        IpcError::new("internal", "could not start the retention worker")
    })?;
    Ok(tokio::spawn(async move {
        let _reservation = reservation;
        let mut child = child;
        match child.wait().await {
            Ok(st) if st.success() => {}
            Ok(st) => tracing::warn!("retention run ended with {st}"),
            Err(e) => tracing::warn!("waiting for the retention worker: {e}"),
        }
    }))
}

/// The "Meeting detected" ask; `show_title` false leaves the event title out.
fn ask_notification(
    id: &str,
    params: &RecordStartParams,
    app_name: Option<&str>,
    show_title: bool,
) -> NotificationRequest {
    let title = visible_meeting_title(params.title.as_deref(), show_title);
    let what = match (title, app_name) {
        (Some(title), Some(app)) => format!("“{title}” in {app}"),
        (Some(title), None) => format!("“{title}”"),
        (None, app) => app.unwrap_or("A meeting").to_owned(),
    };
    NotificationRequest {
        id: id.to_owned(),
        notice: Some(NoticeKind::MeetingDetected {
            title: title.map(str::to_owned),
            app: app_name.map(str::to_owned),
        }),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Meeting Detected",
            "Meeting detected",
        ),
        body: format!("{what}{DETECTION_SUFFIX}"),
        actions: vec![
            NotificationButton {
                id: "record".into(),
                label: "Record".into(),
            },
            NotificationButton {
                id: "ignore".into(),
                label: "Ignore".into(),
            },
        ],
        meeting_id: None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use broscribe_core::queue::JobState;
    use broscribe_ipc::recording_words::stop_notice;
    use broscribe_ipc::{ChunkCutoff, RecordingStatus, SessionStatus, StoppedSession};
    use broscribe_platform::{DeviceDetails, DeviceInfo};

    #[tokio::test]
    async fn afipc_meeting_notification_replay_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _subscriber = d.subscribe();
        let mut folders = Vec::new();
        for i in 0..=SAVED_RECORDINGS_MAX {
            let lib = &d.shared.lib;
            let meeting = schema::Meeting::new(
                lib.new_meeting_id().unwrap(),
                schema::Source::Import,
                schema::now(),
            );
            folders.push(
                lib.write(|tx| {
                    let path = tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)?;
                    Ok(path)
                })
                .unwrap(),
            );
            d.shared.notify(NotificationRequest {
                id: format!("synthetic-saved-{i}"),
                notice: None,
                title: "Recording saved".into(),
                body: "Synthetic meeting".into(),
                actions: Vec::new(),
                meeting_id: Some(meeting.id.to_string()),
            });
        }
        let replay = || {
            d.subscription_snapshot()
                .into_iter()
                .filter_map(|event| match event {
                    Event::Notification(n) => Some(n.id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let replayed = replay();
        assert_eq!(replayed.len(), SAVED_RECORDINGS_MAX);
        assert!(!replayed.iter().any(|id| id == "synthetic-saved-0"));
        std::fs::remove_dir_all(&folders[1]).unwrap();
        let replayed = replay();
        assert_eq!(replayed.len(), SAVED_RECORDINGS_MAX - 1);
        assert!(!replayed.iter().any(|id| id == "synthetic-saved-1"));
        // Remaining notices for existing meetings stay available until answered or evicted.
        assert_eq!(replay().len(), SAVED_RECORDINGS_MAX - 1);
    }

    #[tokio::test]
    async fn afipc_retention_shares_idle_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("retention-started");
        let release = tmp.path().join("retention-release");
        let worker = crate::live::test_support::TimingWorker::new().command(&[
            "wait-file",
            marker.to_str().unwrap(),
            release.to_str().unwrap(),
        ]);
        let d = daemon_with_worker(tmp.path(), Arc::new(Engine::default()), worker);
        let client = d.connect();
        tokio::spawn(run_retention(Arc::clone(&d.shared)));
        until("retention worker", || marker.is_file()).await;
        let switched = client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome;
        assert_eq!(switched.unwrap_err().code, IpcError::BUSY);
        for request in [
            call(Call::ShutdownIfIdle),
            call(Call::ShutdownAcquire),
            call(Call::InstallAcquire),
        ] {
            assert_eq!(
                client.handle(request).await.outcome.unwrap_err().code,
                IpcError::BUSY
            );
        }
        let finish = d.finish();
        tokio::pin!(finish);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut finish)
                .await
                .is_err()
        );
        std::fs::write(&release, "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), finish)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn afipc_retention_respects_a_switch_hold() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let client = d.connect();
        client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap();
        let reservation = Arc::clone(&d.shared.retention).lock_owned().await;
        let refused = start_retention(&d.shared, reservation).unwrap_err();
        assert_eq!(refused.code, IpcError::INSTALLING);
    }

    #[test]
    fn recording_notices_keep_event_titles_and_plain_bodies() {
        let ask = ask_notification("ask-synthetic", &detected(), Some("Zoom"), true);
        let hidden = ask_notification("ask-synthetic", &detected(), Some("Zoom"), false);
        assert_eq!(hidden.body, "Zoom is using the microphone.");
        assert_eq!(
            hidden.notice,
            Some(NoticeKind::MeetingDetected {
                title: None,
                app: Some("Zoom".into())
            })
        );
        let native = broscribe_platform_native::NativePlatform::notification_title;
        assert_eq!(ask.title, native("Meeting Detected", "Meeting detected"));
        assert_eq!(
            ask.body,
            "“Synthetic standup” in Zoom is using the microphone."
        );
        let untitled = ask_notification(
            "ask-synthetic",
            &RecordStartParams::default(),
            Some("Zoom"),
            true,
        );
        assert_eq!(untitled.body, "Zoom is using the microphone.");

        let disk = crate::reminders::disk_low_notice("synthetic", 1, 1_200_000_000, 2400.);
        assert_eq!(
            disk.notice,
            Some(NoticeKind::DiskLow {
                free_bytes: 1_200_000_000,
                headroom_s: 2400
            })
        );
        assert_eq!(disk.title, native("Disk Space Is Low", "Disk space is low"));
        assert_eq!(
            disk.body,
            "1.2 GB free, about 40 min of recording. Recording stops and is saved before the disk fills."
        );
        assert!(
            crate::reminders::disk_low_notice("synthetic", 1, 180_000_000, 30.)
                .body
                .contains("under 1 min of recording")
        );

        let stop_failed = automatic_stop_failed_notice("synthetic");
        assert_eq!(
            stop_failed.title,
            native("Recording Needs Attention", "Recording needs attention")
        );
        assert_eq!(
            stop_failed.body,
            "Recording stopped, but saving couldn't start. BroScribe will try to recover it."
        );
    }

    #[tokio::test]
    async fn pending_asks_replay_oldest_first_with_their_caption() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path(), Arc::new(Engine::default()));
        let first = daemon.ask_to_record_if_asking(RecordStartParams {
            app: Some("zoom".into()),
            title: Some("Synthetic orbit review".into()),
            ..Default::default()
        });
        let duplicate = daemon.ask_to_record_if_asking(RecordStartParams {
            app: Some("zoom".into()),
            title: Some("Synthetic duplicate".into()),
            ..Default::default()
        });
        let second = daemon.ask_to_record_if_asking(RecordStartParams {
            app: Some("teams".into()),
            title: Some("Synthetic sprint review".into()),
            ..Default::default()
        });
        let first = first.expect("first ask prompt");
        let second = second.expect("second ask prompt");
        assert!(first.starts_with("ask-zoom-"), "{first}");
        assert_eq!(duplicate.as_deref(), Some(first.as_str()));
        assert!(second.starts_with("ask-teams-"), "{second}");
        let events = daemon.subscription_snapshot();
        let Event::State(state) = &events[0] else {
            panic!("snapshot begins with state")
        };
        let asks: Vec<_> = state
            .pending_notifications
            .iter()
            .filter(|notice| notice.is_recording_prompt())
            .collect();
        assert_eq!(
            asks.iter()
                .map(|notice| notice.id.as_str())
                .collect::<Vec<_>>(),
            [first.as_str(), second.as_str()]
        );
        assert_eq!(
            asks[0].body,
            "“Synthetic orbit review” in Zoom is using the microphone."
        );
        let replayed: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Notification(notice) if notice.is_recording_prompt() => Some(notice),
                _ => None,
            })
            .collect();
        assert_eq!(replayed, asks);
    }

    /// The session the daemon shows as recording now (empty when none):
    /// what a client names in a fenced recording command.
    fn current(d: &Daemon) -> String {
        d.state()
            .recording
            .map(|r| r.session_id)
            .unwrap_or_default()
    }

    /// "Stop and save" of the recording shown now.
    fn stop_active(d: &Daemon) -> Request {
        Request::new(Call::RecordStop {
            session_id: current(d),
        })
    }

    #[derive(Default)]
    struct Engine {
        fail: bool,
        /// Recording meeting-app evidence fails (the recorder thread is gone).
        fail_mark: bool,
        started: Mutex<Vec<SessionConfig>>,
        /// Sessions marked (or, with `fail_mark`, tried to mark) as having
        /// seen a meeting app on the mic.
        app_seen: Arc<Mutex<Vec<String>>>,
        /// Journals `recover_orphans` reports.
        orphans: Mutex<Vec<StoppedSession>>,
        /// Journals `recover_orphans` reports it could not recover.
        orphan_failures: Mutex<Vec<broscribe_ipc::OrphanFailure>>,
        /// The next start signals the first channel once its devices are
        /// "opening" and waits on the second before they open.
        start_gate: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
        /// The next session's `stop` waits for a message on this channel.
        stop_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        /// Attendance decisions the sessions journaled: (session, person, confirm).
        participants: Arc<Mutex<Vec<(String, String, bool)>>>,
        /// Journaling an attendance decision fails (metadata write fault).
        fail_participant: bool,
        /// The next session's attendance write signals the first channel and
        /// waits on the second.
        participant_gate:
            Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
        /// The latest session's notice sink, as the recorder holds it.
        events: Mutex<Option<Arc<dyn CaptureEvents>>>,
        /// What the sessions report as their health (`None`: starting).
        health: Arc<Mutex<Option<broscribe_ipc::CaptureHealth>>>,
        /// The next start's capture stops on its own with this code once
        /// open, before the start returns (and so before it is committed).
        stop_while_starting: Mutex<Option<&'static str>>,
    }
    struct Session {
        id: String,
        app_seen: Arc<Mutex<Vec<String>>>,
        fail_mark: bool,
        stop_gate: Option<std::sync::mpsc::Receiver<()>>,
        /// A synthetic journal folder with a manifest, as the recorder keeps.
        dir: PathBuf,
        participants: Arc<Mutex<Vec<(String, String, bool)>>>,
        fail_participant: bool,
        participant_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
        tags: Vec<String>,
        paused: bool,
        health: Arc<Mutex<Option<broscribe_ipc::CaptureHealth>>>,
    }
    impl CaptureEngine for Engine {
        fn start(
            &self,
            cfg: SessionConfig,
            outputs: CaptureOutputs,
        ) -> broscribe_core::Result<Box<dyn SessionHandle>> {
            if let Some((opening, open)) = lock(&self.start_gate).take() {
                let _ = opening.send(());
                let _ = open.recv();
            }
            if self.fail {
                return Err(Error::Internal("synthetic capture failure".into()));
            }
            let id = cfg.session_id.clone();
            let dir = cfg.journal_root.join(&id);
            let mut writer = create_journal(&cfg.journal_root, &id, cfg.library_root.clone())?;
            writer.set_started_at(cfg.started_at.to_utc())?;
            broscribe_core::ledger::Store::journal(&cfg.journal_root, &cfg.library_root).record(
                &broscribe_core::ledger::Owner::Session(id.clone()),
                writer.dir(),
                broscribe_core::ledger::Kind::Journal,
            )?;
            let tags = cfg.tags.clone();
            lock(&self.started).push(cfg);
            if let Some(reason) = lock(&self.stop_while_starting).take() {
                outputs.events.notice(CaptureNotice::Stopped {
                    reason: reason.into(),
                });
            }
            *lock(&self.events) = Some(outputs.events);
            Ok(Box::new(Session {
                id,
                app_seen: self.app_seen.clone(),
                fail_mark: self.fail_mark,
                stop_gate: lock(&self.stop_gate).take(),
                dir,
                participants: self.participants.clone(),
                fail_participant: self.fail_participant,
                participant_gate: lock(&self.participant_gate).take(),
                tags,
                paused: false,
                health: Arc::clone(&self.health),
            }))
        }
        fn recover_orphans(
            &self,
            _: &std::path::Path,
            _: &std::path::Path,
        ) -> broscribe_core::Result<broscribe_ipc::OrphanRecovery> {
            Ok(broscribe_ipc::OrphanRecovery {
                recovered: lock(&self.orphans).clone(),
                failed: lock(&self.orphan_failures).clone(),
            })
        }
    }
    impl SessionHandle for Session {
        fn session_id(&self) -> &str {
            &self.id
        }
        fn health(&self) -> broscribe_ipc::CaptureHealth {
            lock(&self.health)
                .clone()
                .unwrap_or_else(broscribe_ipc::CaptureHealth::starting)
        }
        fn status(&self) -> SessionStatus {
            SessionStatus {
                status: if self.paused {
                    RecordingStatus::Paused
                } else {
                    RecordingStatus::Recording
                },
                elapsed_s: 0.0,
                language: None,
                setup: None,
                participants: lock(&self.participants)
                    .iter()
                    .filter(|(s, _, confirm)| *s == self.id && *confirm)
                    .map(|(_, p, _)| p.clone())
                    .collect(),
                tags: self.tags.clone(),
            }
        }
        fn pause(&mut self) -> broscribe_core::Result<()> {
            self.paused = true;
            Ok(())
        }
        fn resume(&mut self) -> broscribe_core::Result<()> {
            self.paused = false;
            Ok(())
        }
        fn set_language(&mut self, _: &str) -> broscribe_core::Result<f64> {
            Ok(0.0)
        }
        fn bookmark(&mut self, _: Option<&str>) -> broscribe_core::Result<f64> {
            Ok(0.0)
        }
        fn note(&mut self, _: &str) -> broscribe_core::Result<f64> {
            Ok(0.0)
        }
        fn add_tags(&mut self, tags: &[String]) -> broscribe_core::Result<()> {
            for tag in tags {
                if !self.tags.contains(tag) {
                    self.tags.push(tag.clone());
                }
            }
            Ok(())
        }
        fn remove_tags(&mut self, tags: &[String]) -> broscribe_core::Result<()> {
            let fold = |t: &str| t.trim().to_lowercase();
            self.tags
                .retain(|t| !tags.iter().any(|r| fold(r) == fold(t)));
            Ok(())
        }
        fn mark_meeting_app_seen(&mut self) -> broscribe_core::Result<()> {
            lock(&self.app_seen).push(self.id.clone());
            if self.fail_mark {
                return Err(Error::Internal("synthetic recorder gone".into()));
            }
            Ok(())
        }
        fn participant(
            &mut self,
            person: &str,
            _: &str,
            confirm: bool,
        ) -> broscribe_core::Result<()> {
            if let Some((entered, release)) = self.participant_gate.take() {
                let _ = entered.send(());
                let _ = release.recv();
            }
            if self.fail_participant {
                return Err(Error::io(
                    "synthetic journal",
                    std::io::Error::other("synthetic metadata write fault"),
                ));
            }
            let mut journaled = lock(&self.participants);
            journaled.retain(|(s, p, _)| !(*s == self.id && p == person));
            journaled.push((self.id.clone(), person.to_owned(), confirm));
            Ok(())
        }
        fn snapshot_cutoff(&mut self) -> broscribe_core::Result<ChunkCutoff> {
            Ok(ChunkCutoff {
                chunks: Default::default(),
                recording_s: 0.0,
            })
        }
        fn stop(self: Box<Self>) -> broscribe_core::Result<StoppedSession> {
            if let Some(gate) = &self.stop_gate {
                let _ = gate.recv();
            }
            let mut manifest = journal::load_manifest(&self.dir)?;
            manifest.state = journal::SessionState::Stopped;
            journal::write_manifest(&self.dir, &manifest)?;
            Ok(StoppedSession {
                session_id: self.id,
                journal_dir: self.dir,
            })
        }
    }

    fn create_journal(
        root: &std::path::Path,
        session: &str,
        library_root: PathBuf,
    ) -> broscribe_core::Result<journal::JournalWriter> {
        let writer = journal::JournalWriter::create(
            root,
            session,
            journal::SessionMeta {
                library_root: Some(library_root.clone()),
                ..Default::default()
            },
            5.0,
            std::process::id(),
        )?;
        broscribe_core::ledger::Store::journal(root, &library_root).record(
            &broscribe_core::ledger::Owner::Session(session.to_owned()),
            writer.dir(),
            broscribe_core::ledger::Kind::Journal,
        )?;
        Ok(writer)
    }

    /// A permission prompt the "user" answers when the test says so.
    struct SlowPrompt(Mutex<std::sync::mpsc::Receiver<()>>);
    impl DeviceInfo for SlowPrompt {
        fn devices(&self) -> broscribe_platform::Result<Vec<DeviceDetails>> {
            Ok(Vec::new())
        }
        fn request_permission(&self, _: &str) -> broscribe_platform::Result<String> {
            let _ = lock(&self.0).recv();
            Ok("granted".into())
        }
    }

    fn stall_permission_prompt(
        d: &Daemon,
    ) -> (
        std::sync::mpsc::Sender<()>,
        tokio::task::JoinHandle<Response>,
    ) {
        let (answer, prompt) = std::sync::mpsc::channel();
        d.set_setup_devices(
            Arc::new(SlowPrompt(Mutex::new(prompt))),
            Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000)),
        );
        let request = tokio::spawn({
            let d = d.clone();
            async move {
                d.handle(Request::new(Call::PermissionsRequest {
                    permission: "microphone".into(),
                }))
                .await
            }
        });
        (answer, request)
    }

    fn daemon(tmp: &std::path::Path, engine: Arc<Engine>) -> Daemon {
        daemon_with_worker(tmp, engine, WorkerCommand::new("/bin/false"))
    }

    pub(crate) fn fake_recording_daemon(tmp: &std::path::Path) -> Daemon {
        daemon(tmp, Arc::new(Engine::default()))
    }

    #[test]
    fn r35_caches_startup_sweeps_only_listed_copies_whose_owner_is_gone() {
        use broscribe_core::ops::playback_cache_path;
        use broscribe_core::schema::{Handling, Meeting, Person, Recording, RecordingState};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib = Library::open(root.join("library")).unwrap();
        let person = Person::new(lib.new_person_id(), "Fixture Person");
        let kept_sha = schema::sha256_hex(b"kept");
        let deleted_sha = schema::sha256_hex(b"deleted");
        lib.write(|tx| {
            tx.save_person(&person)?;
            for (state, sha) in [
                (RecordingState::Available, &kept_sha),
                (RecordingState::Deleted, &deleted_sha),
            ] {
                let mut meeting =
                    Meeting::new(lib.new_meeting_id()?, schema::Source::Import, schema::now());
                meeting.recording = Some(Recording {
                    state,
                    handling: Handling::Copy,
                    path: "audio.m4a".into(),
                    original_path: None,
                    sha256: sha.clone(),
                    source_sha256: None,
                    sources: vec![],
                    bytes: 10,
                    retention_override: None,
                    delete_after: None,
                });
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
            }
            Ok(())
        })
        .unwrap();
        let cache = root.join("cache");
        let kept_audio = playback_cache_path(&cache, &kept_sha);
        let deleted_audio = playback_cache_path(&cache, &deleted_sha);
        let missing_audio = playback_cache_path(&cache, &schema::sha256_hex(b"missing"));
        let photos = root.join("data/integrations/google/photos/2");
        let kept_photo = photos.join(format!("{}.img", person.id));
        let photo_name = format!("{}.img", lib.new_person_id());
        // The sweep removes readable-named playback copies whose ledger owner
        // is gone, and leaves legacy 64-hex WAVs and unlisted files in place.
        let gone_sha = schema::sha256_hex(b"gone");
        let gone_audio =
            broscribe_core::ops::playback_cache_candidate(&cache, schema::now(), &gone_sha, 1)
                .unwrap();
        let gone_legacy = playback_cache_path(&cache, &gone_sha);
        let paths = [
            (kept_audio.clone(), true),
            (deleted_audio, true),
            (missing_audio, true),
            (gone_audio.clone(), false),
            (gone_legacy.clone(), true),
            (kept_photo, true),
            (photos.join(&photo_name), false),
            (photos.with_file_name("notes").join(&photo_name), true),
        ];
        for (path, _) in &paths {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"synthetic cache").unwrap();
        }
        let ledgers = broscribe_core::ledger::Store::cache(&cache, lib.root());
        let kept_meeting = lib.list_meeting_ids().unwrap()[0].clone();
        for (owner, file) in [
            (kept_meeting, &kept_audio),
            (
                broscribe_core::MeetingId::parse("m-00dead").unwrap(),
                &gone_audio,
            ),
            (
                broscribe_core::MeetingId::parse("m-00dead").unwrap(),
                &gone_legacy,
            ),
        ] {
            ledgers
                .record(
                    &broscribe_core::ledger::Owner::Meeting(owner),
                    file,
                    broscribe_core::ledger::Kind::PlaybackCache,
                )
                .unwrap();
        }

        let gone_owner = broscribe_core::ledger::Owner::Meeting(
            broscribe_core::MeetingId::parse("m-00dead").unwrap(),
        );
        // First startup sees the missing folder and starts the 24-hour grace
        // clock without deleting the playback copy yet.
        let _d = daemon(root, Arc::new(Engine::default()));
        assert!(gone_audio.is_file());
        let first_ledger = ledgers.read(&gone_owner).unwrap().unwrap();
        assert!(first_ledger.orphan_since.is_some());
        assert!(gone_legacy.is_file());
        assert!(!photos.join(&photo_name).exists());

        // Once the grace period has elapsed and the folder is still gone, the
        // next startup removes the readable-named copy while keeping legacy
        // 64-hex WAVs and unlisted files in place.
        let mut aged = first_ledger;
        aged.orphan_since = Some(schema::now() - chrono::Duration::hours(25));
        std::fs::write(
            ledgers.file(&gone_owner),
            serde_json::to_vec(&aged).unwrap(),
        )
        .unwrap();
        let _d2 = daemon(root, Arc::new(Engine::default()));
        for (path, kept) in &paths {
            assert_eq!(path.is_file(), *kept, "{}", path.display());
        }
    }

    fn daemon_with_worker(
        tmp: &std::path::Path,
        engine: Arc<Engine>,
        worker: WorkerCommand,
    ) -> Daemon {
        let mut cfg = DaemonConfig::new(
            tmp.join("library"),
            tmp.join("data"),
            tmp.join("cache"),
            worker,
        );
        cfg.data_dir_overridden = true;
        cfg.journal_retry = Duration::from_millis(20);
        let daemon = Daemon::new(
            cfg,
            engine,
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        daemon.set_setup_devices(
            Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
            Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000)),
        );
        daemon.set_system_info(Arc::new(
            broscribe_platform::fakes::FakeSystemInfo::default(),
        ));
        daemon.finish_startup();
        daemon
    }

    async fn until(what: &str, mut check: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[test]
    fn record_tag_changes_take_plus_minus_and_refuse_empty_tags() {
        let changes =
            |c: &[&str]| tag_changes(&c.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let (add, remove) = changes(&["+a", "b ", "-c", " - d"]).unwrap();
        assert_eq!(
            (add, remove),
            (vec!["a".into(), "b".into()], vec!["c".into(), "d".into()])
        );
        for bad in ["", "  ", "+", "-", "- "] {
            assert_eq!(
                changes(&[bad]).unwrap_err().code(),
                "invalid_input",
                "{bad:?}"
            );
        }
    }

    fn enqueue(
        lib: &Library,
        kind: &str,
        key: &str,
        input: Value,
    ) -> broscribe_core::Result<JobId> {
        lib.write(|tx| Queue::open(tx.root())?.enqueue(tx, kind, key, input))
    }

    fn detected() -> RecordStartParams {
        RecordStartParams {
            app: Some("zoom".into()),
            title: Some("Synthetic standup".into()),
            ..Default::default()
        }
    }

    /// A detector that saw a Zoom meeting start (policy `auto`).
    fn zoom_in_meeting() -> broscribe_detect::Detector {
        let mut detector = broscribe_detect::Detector::new(
            broscribe_detect::DetectRules::builtin().unwrap(),
            Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
                broscribe_platform::MicUser {
                    pid: 8,
                    bundle_id: Some("us.zoom.CptHost".into()),
                    responsible_pid: Some(7),
                    responsible_bundle_id: Some("us.zoom.xos".into()),
                },
            ])),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::default()),
        );
        detector.poll().unwrap();
        assert_eq!(
            detector.state("zoom"),
            broscribe_detect::DetectState::Active
        );
        detector
    }

    /// Runs `auto_record` while `hold` keeps `checking_audio` set; the start
    /// must wait and then be admitted once `release` runs.
    async fn assert_auto_record_waits(d: &Daemon, release: impl FnOnce()) {
        until("setup capture admission", || {
            d.shared.checking_audio.load(Ordering::Acquire)
        })
        .await;
        let auto = tokio::spawn({
            let d = d.clone();
            async move { d.auto_record(detected(), AutoStart::Detected).await }
        });
        tokio::time::sleep(AUTO_RECORD_RETRY * 3).await;
        assert!(
            !d.shared.is_recording(),
            "start admitted during setup capture"
        );
        assert!(!auto.is_finished(), "detected start was dropped as busy");
        release();
        tokio::time::timeout(Duration::from_secs(10), auto)
            .await
            .unwrap()
            .unwrap();
        assert!(d.shared.is_recording());
        assert!(d.state().pending_notifications.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_auto_start_waits_out_helper_sample_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let sample = tokio::spawn({
            let d = d.clone();
            async move {
                d.handle(Request::new(Call::CaptureSample {
                    session: broscribe_ipc::RequestId::random().to_string(),
                    seconds: 1.0,
                    purpose: "enrollment".into(),
                }))
                .await
            }
        });
        assert_auto_record_waits(&d, || {}).await;
        let _ = sample.await.unwrap();
        assert_eq!(lock(&engine.started).len(), 1);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_auto_start_waits_out_permission_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let (answer, request) = stall_permission_prompt(&d);
        assert_auto_record_waits(&d, move || answer.send(()).unwrap()).await;
        assert!(request.await.unwrap().outcome.is_ok());
        assert_eq!(lock(&engine.started).len(), 1);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_auto_start_dropped_when_meeting_ends_during_retry_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        d.set_detector(zoom_in_meeting());
        let (answer, request) = stall_permission_prompt(&d);
        until("permission prompt admission", || {
            d.shared.checking_audio.load(Ordering::Acquire)
        })
        .await;
        let auto = tokio::spawn({
            let d = d.clone();
            async move { d.auto_record(detected(), AutoStart::Detected).await }
        });
        // The first attempt is refused as busy; the start now waits a retry.
        tokio::time::sleep(AUTO_RECORD_RETRY / 4).await;
        assert!(!auto.is_finished(), "detected start was dropped as busy");
        // The meeting ends and the prompt is answered within the wait.
        lock(&d.shared.detector).as_mut().unwrap().dismiss("zoom");
        answer.send(()).unwrap();
        assert!(request.await.unwrap().outcome.is_ok());
        assert!(!d.shared.checking_audio.load(Ordering::Acquire));
        tokio::time::timeout(Duration::from_secs(10), auto)
            .await
            .unwrap()
            .unwrap();
        assert!(!d.shared.is_recording(), "ended meeting was recorded");
        assert!(lock(&engine.started).is_empty());
        d.finish().await;
    }

    /// `MeetingEnded` handled after the start's checks but before it holds
    /// the session lock finds nothing to stop; the start itself must then
    /// see that the meeting ended.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_auto_start_refused_when_meeting_ends_before_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        d.set_detector(zoom_in_meeting());
        let held = lock(&d.shared.session);
        let auto = tokio::spawn({
            let d = d.clone();
            async move { d.auto_record(detected(), AutoStart::Detected).await }
        });
        // The start is now waiting for the session lock.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!auto.is_finished());
        // The meeting ends in that gap; nothing is recording to stop.
        lock(&d.shared.detector).as_mut().unwrap().dismiss("zoom");
        drop(held);
        tokio::time::timeout(Duration::from_secs(10), auto)
            .await
            .unwrap()
            .unwrap();
        assert!(!d.shared.is_recording(), "ended meeting was recorded");
        assert!(lock(&engine.started).is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_waiting_answer_notifies_when_meeting_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        write_config(tmp.path(), "[detect.policies]\nzoom = \"ask\"\n");
        d.start_detection(
            Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
                broscribe_platform::MicUser {
                    pid: 8,
                    bundle_id: Some("us.zoom.CptHost".into()),
                    responsible_pid: Some(7),
                    responsible_bundle_id: Some("us.zoom.xos".into()),
                },
            ])),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::default()),
        )
        .unwrap();
        let _ = crate::detection::poll(&d.shared).unwrap();
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Asking
        );
        let (answer, request) = stall_permission_prompt(&d);
        until("permission prompt admission", || {
            d.shared.checking_audio.load(Ordering::Acquire)
        })
        .await;
        let mut events = d.subscribe();
        let ask = d.ask_to_record_if_asking(detected()).unwrap();
        let outcome = d
            .handle(Request::new(Call::NotificationAction {
                notification_id: ask,
                action: "record".into(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(outcome["waiting"], true);
        // The meeting ends while the answered start waits.
        lock(&d.shared.detector).as_mut().unwrap().dismiss("zoom");
        let notice = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(Event::Notification(n)) = events.next().await
                    && n.id.starts_with("autorecord-ended-")
                {
                    break n;
                }
            }
        })
        .await
        .expect("the user who clicked Record was told nothing");
        assert_eq!(
            notice.title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Recording Didn't Start",
                "Recording didn't start"
            )
        );
        assert_eq!(notice.body, "The Zoom call ended before recording started.");
        assert!(notice.actions.is_empty() && notice.meeting_id.is_none());
        assert!(!d.shared.is_recording());
        answer.send(()).unwrap();
        assert!(request.await.unwrap().outcome.is_ok());
        assert!(lock(&engine.started).is_empty());
        d.finish().await;
    }

    /// The calendar cache a test's reminders and recordings read, what happens
    /// while the next read is under way, and whether an account can't be read.
    struct CachedCalendar(
        Mutex<Vec<broscribe_integrations::CalendarEvent>>,
        Mutex<Option<Box<dyn FnOnce() + Send>>>,
        bool,
    );

    impl crate::integrations::IntegrationMaintenance for CachedCalendar {
        fn reload(&self) -> Result<(), IpcError> {
            Ok(())
        }
        fn keep_alive(&self) -> Result<Vec<NotificationRequest>, IpcError> {
            Ok(Vec::new())
        }
        fn sync(
            &self,
            _: Option<&str>,
            _: bool,
        ) -> Result<Vec<broscribe_integrations::SyncRow>, IpcError> {
            Ok(Vec::new())
        }
        fn native_calendar(
            &self,
            _: broscribe_platform::CalendarProvider,
            _: broscribe_ipc::SystemCalendarAction,
        ) -> Result<broscribe_integrations::IntegrationStatus, IpcError> {
            Err(IpcError::new("not_configured", "synthetic maintenance"))
        }
        fn native_generation(
            &self,
            _: broscribe_platform::CalendarProvider,
        ) -> Result<Option<u64>, IpcError> {
            Ok(None)
        }
        fn calendar_generation(
            &self,
            _: broscribe_integrations::IntegrationId,
        ) -> Result<Option<u64>, IpcError> {
            Ok(Some(1))
        }
        fn google_authority(
            &self,
        ) -> Result<Option<broscribe_core::calendar::GoogleCalendarStamp>, IpcError> {
            Ok(Some(broscribe_core::calendar::GoogleCalendarStamp {
                generation: 1,
                selection_generation: 1,
            }))
        }
        fn remote_authority(
            &self,
            _: &broscribe_core::calendar::AccountRef,
        ) -> Result<Option<broscribe_core::calendar::AccountAuthority>, IpcError> {
            Ok(None)
        }
        fn remote_calendar_events(&self) -> Result<crate::integrations::CalendarRead, IpcError> {
            let events = lock(&self.0).clone();
            let meanwhile = lock(&self.1).take();
            if let Some(meanwhile) = meanwhile {
                meanwhile();
            }
            Ok(crate::integrations::CalendarRead {
                cache: broscribe_integrations::CalendarCache { events },
                incomplete: self.2,
                ..Default::default()
            })
        }
        fn list_accounts(&self) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
            Ok(Vec::new())
        }
        fn calendar_accounts(
            &self,
        ) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
            Ok(Vec::new())
        }
    }

    /// A Mac calendar event has no iCalendar UID, yet it reminds and takes a choice.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_system_calendar_event_reminds_and_takes_a_recording_choice() {
        use crate::integrations::IntegrationMaintenance as _;
        use broscribe_ipc::SystemCalendarAction;
        use broscribe_platform::{
            CalendarAuthorization, CalendarProvider, FakeSystemCalendar, SystemCalendarEvent,
            SystemCalendarInfo,
        };
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let start_s = chrono::Utc::now().timestamp() + 45;
        let calendar = Arc::new(FakeSystemCalendar::default());
        *lock(&calendar.request_result) = CalendarAuthorization::Granted;
        *lock(&calendar.calendars) = vec![SystemCalendarInfo {
            id: "synthetic-work".into(),
            title: "Synthetic work".into(),
            source: "Synthetic".into(),
        }];
        *lock(&calendar.events) = vec![SystemCalendarEvent {
            id: format!("synthetic@{start_s}"),
            calendar_id: "synthetic-work".into(),
            ical_uid: None,
            original_start_s: start_s,
            title: Some("Synthetic sync".into()),
            start_s,
            end_s: start_s + 1800,
            links: vec!["https://zoom.us/j/123".into()],
            attendees: Vec::new(),
        }];
        let accounts = crate::integrations::AccountMaintenance::new(
            d.shared.cfg.data_dir.clone(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        )
        .with_system_calendar(calendar);
        accounts.reload().unwrap();
        for action in [
            SystemCalendarAction::Connect,
            SystemCalendarAction::Configure {
                calendar_ids: vec!["synthetic-work".into()],
            },
        ] {
            accounts
                .native_calendar(CalendarProvider::EventKit, action)
                .unwrap();
        }
        accounts.sync(Some("system-calendar"), true).unwrap();
        *lock(&d.shared.integrations) = Some(Arc::new(accounts));

        let agenda = || async {
            let read = d.handle(call(Call::CalendarUpcoming {
                limit: 10,
                include_active: false,
                include_today: false,
                library: None,
            }));
            read.await.outcome.unwrap()["events"][0].clone()
        };
        let event_id = agenda().await["event_id"].as_str().unwrap().to_owned();
        crate::reminders::tick(&d.shared);
        let posted = d.state().pending_notifications;
        assert_eq!(posted.len(), 1);
        assert_eq!(
            posted[0].id,
            format!("calendar-reminder-{event_id}|{start_s}")
        );
        d.handle(call(Call::CalendarPolicyOverride {
            event_id,
            policy: broscribe_core::calendar::EventRecordingPolicy::Never,
        }))
        .await
        .outcome
        .unwrap();
        assert_eq!(agenda().await["policy"], "never");
    }

    fn two_source_event(
        start: chrono::DateTime<chrono::Utc>,
        integration: &str,
        id: &str,
        uid: Option<&str>,
        link: Option<&str>,
    ) -> broscribe_integrations::CalendarEvent {
        serde_json::from_value(json!({
            "id": id,
            "integration": integration,
            "title": "Synthetic standup",
            "start": start,
            "end": start + chrono::TimeDelta::minutes(30),
            "join_links": Vec::from_iter(link),
            "app": link.map(|_| "zoom"),
            "ical_uid": uid,
            "occurrence_id": start.to_rfc3339(),
            "account_generation": 1,
            "google": { "generation": 1, "selection_generation": 1 },
        }))
        .unwrap()
    }

    /// Each source's own cache file, as its last sync left it.
    fn store(d: &Daemon, events: &[&broscribe_integrations::CalendarEvent]) {
        use broscribe_integrations::{AccountState, AccountStatus, IntegrationId};
        for id in [IntegrationId::SystemCalendar, IntegrationId::Google] {
            let dir = broscribe_integrations::account_dir(&d.shared.cfg.data_dir, id);
            std::fs::create_dir_all(&dir).unwrap();
            let state = AccountState {
                status: AccountStatus::Active,
                generation: 1,
                selection_generation: 1,
                ..Default::default()
            };
            let events = events.iter().filter(|event| event.integration == id);
            let cache = broscribe_integrations::CalendarCache {
                events: events.copied().cloned().collect(),
            };
            broscribe_core::fsutil::write_json_atomic(&dir.join("state.json"), &state).unwrap();
            cache.save_private(&dir.join("calendar.json")).unwrap();
        }
    }

    /// An agent reading `events` from their caches, with Zoom at `rule`.
    fn two_source_daemon(
        tmp: &std::path::Path,
        rule: broscribe_detect::Policy,
        on_mic: Vec<broscribe_platform::MicUser>,
        events: &[&broscribe_integrations::CalendarEvent],
    ) -> Daemon {
        two_source_daemon_on(Arc::default(), tmp, rule, on_mic, events)
    }

    fn two_source_daemon_on(
        engine: Arc<Engine>,
        tmp: &std::path::Path,
        rule: broscribe_detect::Policy,
        on_mic: Vec<broscribe_platform::MicUser>,
        events: &[&broscribe_integrations::CalendarEvent],
    ) -> Daemon {
        let d = daemon(tmp, engine);
        let mut detector = broscribe_detect::Detector::new(
            broscribe_detect::DetectRules::builtin().unwrap(),
            Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(on_mic)),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::default()),
        );
        let _ = detector.set_policies([("zoom".to_owned(), rule)].into(), None, false);
        *lock(&d.shared.detector) = Some(detector);
        *lock(&d.shared.integrations) = Some(Arc::new(CachedCalendar(
            Mutex::default(),
            Mutex::default(),
            false,
        )));
        store(&d, events);
        d
    }

    async fn agenda(d: &Daemon) -> Vec<broscribe_integrations::upcoming::UpcomingEvent> {
        let read = d.handle(call(Call::CalendarUpcoming {
            limit: 10,
            include_active: false,
            include_today: false,
            library: None,
        }));
        let agenda = read.await.outcome.unwrap();
        serde_json::from_value(agenda["events"].clone()).unwrap()
    }

    async fn choose(
        d: &Daemon,
        event_id: &str,
        policy: broscribe_core::calendar::EventRecordingPolicy,
    ) -> Value {
        let event_id = event_id.to_owned();
        let save = d.handle(call(Call::CalendarPolicyOverride { event_id, policy }));
        save.await.outcome.unwrap()
    }

    async fn choose_series(
        d: &Daemon,
        event_id: &str,
        policy: Option<broscribe_core::calendar::EventRecordingPolicy>,
    ) -> Result<Value, IpcError> {
        let event_id = event_id.to_owned();
        let save = d.handle(call(Call::CalendarPolicySeries { event_id, policy }));
        save.await.outcome
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_series_choice_covers_every_week_and_only_lowers_the_app_rule() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{Policy, PolicyChoice};
        use broscribe_integrations::{CalendarEvent, upcoming};
        use upcoming::{PolicySource as By, SavedChoice as Series};
        let start = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let next_week = start + chrono::TimeDelta::days(7);
        let event = |start, source: &str, id: &str| {
            let uid = (source == "google").then_some(id);
            two_source_event(start, source, id, uid, Some("https://zoom.us/j/1"))
        };
        let (mac, mac_next) = (
            event(start, "system-calendar", "work"),
            event(next_week, "system-calendar", "work"),
        );
        let (web, web_next) = (
            event(start, "google", "weekly"),
            event(next_week, "google", "weekly"),
        );
        let once = event(start + chrono::TimeDelta::days(1), "google", "once");
        let all = [&mac, &mac_next, &web, &web_next, &once];
        let id = |event: &CalendarEvent| event.recording_policy_id().unwrap();
        let detected = |d: &Daemon, at| {
            crate::calendar::detection_policy(&d.shared, &Default::default(), "zoom", at).0
        };
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Auto, Vec::new(), &all);
        let shown = |events: Vec<broscribe_integrations::upcoming::UpcomingEvent>| {
            let row = |event: &broscribe_integrations::upcoming::UpcomingEvent| {
                (event.series, event.policy, event.decided_by)
            };
            events.iter().map(row).collect::<Vec<_>>()
        };
        let auto = Some(Choice::Auto);
        let plain = || (Some(Series::Default), auto, Some(By::App));
        let single = || (None, auto, Some(By::App));
        assert_eq!(shown(agenda(&d).await), [plain(), single(), plain()]);

        // Saved through next week's event, it covers this week's and nothing else.
        let never = Some(Choice::Never);
        let reply = choose_series(&d, &id(&mac_next), never).await.unwrap();
        assert_eq!(reply["decided_by"], "series");
        let excluded = Some(Series::Policy(Choice::Never));
        let series = || (excluded, never, Some(By::Series));
        assert_eq!(shown(agenda(&d).await), [series(), single(), series()]);
        for readable in [&all[..], &[&mac, &mac_next], &[&web, &web_next], &[&web]] {
            store(&d, readable);
            assert_eq!(detected(&d, start), PolicyChoice::Cap(Policy::Off));
        }
        store(&d, &all);

        // One event's own choice wins, and removing it returns to the series.
        let reply = choose(&d, &id(&mac), Choice::Auto).await;
        assert_eq!(reply["decided_by"], "event");
        // A series choice says so when the event's own one still decides.
        let reply = choose_series(&d, &id(&mac), never).await.unwrap();
        assert_eq!(reply["decided_by"], "event");
        assert!(agenda(&d).await[0].policy_overridden);
        assert_eq!(detected(&d, start), PolicyChoice::Override(Policy::Auto));
        assert_eq!(detected(&d, next_week), PolicyChoice::Cap(Policy::Off));
        let event_id = id(&mac);
        let clear = d.handle(call(Call::CalendarPolicyClear { event_id }));
        let reply = clear.await.outcome.unwrap();
        assert_eq!(reply["effective_policy"], "never");
        assert_eq!(reply["decided_by"], "series");
        assert_eq!(detected(&d, start), PolicyChoice::Cap(Policy::Off));

        // It never records automatically, and an event that does not repeat has no series.
        let refused = choose_series(&d, &id(&mac), auto).await.unwrap_err();
        assert_eq!(refused.code, "invalid_input");
        let refused = choose_series(&d, &id(&once), never).await.unwrap_err();
        assert_eq!(refused.code, "not_repeating");
        choose_series(&d, &id(&mac), Some(Choice::Ask))
            .await
            .unwrap();
        assert_eq!(detected(&d, start), PolicyChoice::Cap(Policy::Ask));

        // A file that cannot be read stops the call, as one for a single event does.
        let files = || {
            let dir = d.shared.cfg.data_dir.join("calendar-policies");
            let files = std::fs::read_dir(dir).unwrap();
            files.map(|file| file.unwrap().path()).collect::<Vec<_>>()
        };
        assert_eq!(files().len(), 2, "one per source");
        files()
            .iter()
            .for_each(|file| std::fs::write(file, "not json").unwrap());
        assert_eq!(detected(&d, start), PolicyChoice::Cap(Policy::Off));
        assert_eq!(agenda(&d).await[0].effective_policy, None);
        // It is shown as that, and can be removed or replaced also on the last date.
        store(&d, &[&mac]);
        let row = agenda(&d).await.remove(0);
        assert_eq!(row.series, Some(Series::Unreadable));
        assert_eq!((row.effective_policy, row.decided_by), (None, None));
        choose_series(&d, &id(&mac), Some(Choice::Ask))
            .await
            .unwrap();
        choose_series(&d, &id(&mac), never).await.unwrap();
        assert_eq!(detected(&d, start), PolicyChoice::Cap(Policy::Off));
        choose_series(&d, &id(&mac), None).await.unwrap();
        assert_eq!(
            agenda(&d).await[0].series,
            None,
            "one date and nothing saved"
        );
        store(&d, &all);
        choose_series(&d, &id(&mac), None).await.unwrap();
        assert!(files().is_empty());
        assert_eq!(shown(agenda(&d).await)[0], plain());
    }

    /// A choice for one occurrence comes first, from whichever calendar has it. Only then
    /// does the series count, also for a copy that can hold no choice itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_series_counts_after_any_copys_choice_and_for_copies_without_an_id() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{Policy, PolicyChoice};
        let start = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let week = chrono::TimeDelta::days(7);
        let link = Some("https://zoom.us/j/1");
        let web = |start| two_source_event(start, "google", "weekly", Some("weekly"), link);
        let mac = |start| two_source_event(start, "system-calendar", "work", None, link);
        let detected = |d: &Daemon| {
            crate::calendar::detection_policy(&d.shared, &Default::default(), "zoom", start).0
        };
        let tmp = tempfile::tempdir().unwrap();
        let (this, next) = (web(start), web(start + week));
        let d = two_source_daemon(tmp.path(), Policy::Auto, Vec::new(), &[&this, &next]);
        choose(&d, &this.recording_policy_id().unwrap(), Choice::Ask).await;
        // The Mac's copy appears, and then the series is excluded through next week.
        store(&d, &[&this, &next, &mac(start), &mac(start + week)]);
        let id = next.recording_policy_id().unwrap();
        choose_series(&d, &id, Some(Choice::Never)).await.unwrap();
        assert_eq!(detected(&d), PolicyChoice::Override(Policy::Ask));

        let mut bare = this;
        bare.occurrence_id = None;
        assert_eq!(bare.recording_policy_id(), None);
        store(&d, &[&bare]);
        assert_eq!(detected(&d), PolicyChoice::Cap(Policy::Off));
        let dir = d.shared.cfg.data_dir.join("calendar-policies");
        for file in std::fs::read_dir(dir).unwrap() {
            std::fs::write(file.unwrap().path(), "not json").unwrap();
        }
        assert_eq!(detected(&d), PolicyChoice::Cap(Policy::Off));

        // Saved while only the provider was read. The Mac's copy, listed instead of the one
        // without an ID, still has that choice, and changes and removes it there too.
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Auto, Vec::new(), &[&bare, &next]);
        choose_series(&d, &id, Some(Choice::Never)).await.unwrap();
        let mac = mac(start);
        store(&d, &[&mac, &bare, &next]);
        let mac_id = mac.recording_policy_id().unwrap();
        let remind = |d: &Daemon| {
            let reminder = crate::reminders::CalendarReminder {
                data_dir: d.shared.cfg.data_dir.clone(),
                library: d.shared.lib.root().to_owned(),
                event_id: mac_id.clone(),
                title: None,
                app: Some("zoom".into()),
                start,
                expires_at: start + chrono::TimeDelta::minutes(10),
            };
            crate::reminders::admit_reminder_start(&d.shared, &reminder, start).is_ok()
        };
        let row = agenda(&d).await.remove(0);
        assert_eq!(row.event_id.as_ref(), Some(&mac_id));
        assert_eq!(row.effective_policy, Some(Choice::Never));
        assert_eq!(detected(&d), PolicyChoice::Cap(Policy::Off));
        assert!(!remind(&d));
        choose_series(&d, &mac_id, None).await.unwrap();
        assert!(remind(&d));
        for readable in [&[&mac, &bare, &next][..], &[&bare, &next]] {
            store(&d, readable);
            assert_eq!(detected(&d), PolicyChoice::Cap(Policy::Auto));
        }
    }

    /// Whose rule it is follows from what will happen, never from what is saved.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_agenda_names_only_a_rule_that_explains_the_outcome() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::Policy;
        use broscribe_integrations::upcoming::PolicySource as By;
        let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let event = |days, link| {
            let start = soon + chrono::TimeDelta::days(days);
            two_source_event(start, "google", "weekly", Some("weekly"), link)
        };
        let link = Some("https://zoom.us/j/1");
        let (this, next, bare) = (event(0, link), event(7, link), event(14, None));
        let named = |d: &Daemon| {
            let d = d.clone();
            async move {
                let rows = agenda(&d).await.into_iter();
                Vec::from_iter(rows.map(|row| (row.effective_policy, row.decided_by)))
            }
        };
        let (ask, never) = (Some(Choice::Ask), Some(Choice::Never));
        let nobody = (None, None);
        let tmp = tempfile::tempdir().unwrap();
        // The app is never recorded, whatever the series says. Without an app nothing is.
        let all = [&this, &next, &bare];
        let d = two_source_daemon(tmp.path(), Policy::Off, zoom_on_mic(), &all);
        let id = next.recording_policy_id().unwrap();
        choose_series(&d, &id, ask).await.unwrap();
        let app = (never, Some(By::App));
        assert_eq!(named(&d).await, [app, app, nobody]);
        choose_series(&d, &id, never).await.unwrap();
        let series = (never, Some(By::Series));
        assert_eq!(named(&d).await, [series, series, nobody]);

        // This week's call waits for its prompt. It gets the same answer as next week's.
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Auto, zoom_on_mic(), &all);
        crate::detection::poll(&d.shared).unwrap();
        let reply = choose_series(&d, &id, ask).await.unwrap();
        assert_eq!(reply["decided_by"], "series");
        let series = (ask, Some(By::Series));
        assert_eq!(named(&d).await, [series, series, nobody]);
        // The user stops it: no rule did that.
        let stop = |d: &Daemon| lock(&d.shared.detector).as_mut().unwrap().dismiss("zoom");
        stop(&d);
        assert_eq!(named(&d).await, [(never, None), series, nobody]);
        // Nor the app's, when this meeting was to be recorded against it.
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Off, zoom_on_mic(), &all);
        choose(&d, &this.recording_policy_id().unwrap(), Choice::Auto).await;
        crate::detection::poll(&d.shared).unwrap();
        assert_eq!(named(&d).await[0], (Some(Choice::Auto), Some(By::Event)));
        stop(&d);
        assert_eq!(named(&d).await, [(never, None), app, nobody]);
        // Nor is the stand-in for an unreadable config.toml the app's rule.
        let stand_in = |policy| {
            let policies = [("zoom".to_owned(), policy)].into();
            let mut detector = lock(&d.shared.detector);
            let _ = detector
                .as_mut()
                .unwrap()
                .set_policies(policies, None, true);
        };
        stand_in(Policy::Ask);
        assert_eq!(named(&d).await[1], (ask, None));
    }

    fn zoom_on_mic() -> Vec<broscribe_platform::MicUser> {
        vec![broscribe_platform::MicUser {
            pid: 7,
            bundle_id: Some("us.zoom.xos".into()),
            ..Default::default()
        }]
    }

    fn zoom_state(d: &Daemon) -> broscribe_detect::DetectState {
        lock(&d.shared.detector).as_ref().unwrap().state("zoom")
    }

    // A recording with no named app would cover every call detected while it runs.
    async fn start_teams_recording(d: &Daemon) -> String {
        d.handle(call(Call::RecordStart(RecordStartParams {
            app: Some("teams".into()),
            ..Default::default()
        })))
        .await
        .outcome
        .unwrap();
        d.state().recording.unwrap().session_id
    }

    /// While a detected call's devices open, the user makes a choice, or a sync brings the
    /// event of a series excluded before. The rule at the commit decides.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_follows_the_choice_in_force_when_it_is_committed() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        for (how, choice, state) in [
            ("event", Choice::Never, DetectState::Ignored),
            ("event", Choice::Ask, DetectState::Asking),
            ("event", Choice::Auto, DetectState::Active),
            ("series", Choice::Never, DetectState::Ignored),
            ("sync", Choice::Never, DetectState::Ignored),
            ("sync", Choice::Ask, DetectState::Asking),
        ] {
            let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
            let event = |days| {
                let start = soon + chrono::TimeDelta::days(days);
                let link = Some("https://zoom.us/j/1");
                two_source_event(start, "google", "weekly", Some("weekly"), link)
            };
            let (this, next) = (event(0), event(7));
            let id = |event: &broscribe_integrations::CalendarEvent| {
                event.recording_policy_id().unwrap()
            };
            let (opening_tx, opening_rx) = std::sync::mpsc::channel();
            let (open_tx, open_rx) = std::sync::mpsc::channel();
            let engine = Arc::new(Engine {
                start_gate: Mutex::new(Some((opening_tx, open_rx))),
                ..Default::default()
            });
            let tmp = tempfile::tempdir().unwrap();
            let both = [&this, &next];
            let d = two_source_daemon_on(engine, tmp.path(), Policy::Auto, zoom_on_mic(), &both);
            if how == "sync" {
                choose_series(&d, &id(&next), Some(choice)).await.unwrap();
                store(&d, &[&next]);
            }
            crate::detection::tick(&d).await;
            let opening = tokio::task::spawn_blocking(move || opening_rx.recv());
            opening.await.unwrap().unwrap();
            assert_eq!(zoom_state(&d), DetectState::Active);
            match how {
                "event" => drop(choose(&d, &id(&this), choice).await),
                "series" => drop(choose_series(&d, &id(&next), Some(choice)).await.unwrap()),
                _ => {
                    store(&d, &both);
                    // The agenda already says what the start will do.
                    let row = agenda(&d).await.remove(0);
                    assert_eq!(row.effective_policy, Some(choice));
                    let series = broscribe_integrations::upcoming::PolicySource::Series;
                    assert_eq!(row.decided_by, Some(series));
                    assert_eq!(zoom_state(&d), DetectState::Active, "only shown");
                }
            }
            open_tx.send(()).unwrap();
            until("the start ends", || lock(&d.shared.starting).is_none()).await;
            let what = format!("{how} {choice:?}");
            let recorded = d.state().recording.is_some();
            assert_eq!(recorded, state == DetectState::Active, "{what}");
            assert_eq!(zoom_state(&d), state, "{what}");
            if state == DetectState::Asking {
                until("the user is asked", || d.shared.has_detection_ask()).await;
            }
            d.finish().await;
        }
    }

    /// The question is on screen while the user makes a choice for this event or its series.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_prompt_on_screen_follows_the_choice_made_meanwhile() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        for (series, choice, state) in [
            (false, Choice::Never, DetectState::Ignored),
            (true, Choice::Never, DetectState::Ignored),
            (true, Choice::Ask, DetectState::Asking),
            (false, Choice::Auto, DetectState::Active),
        ] {
            let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
            let event = |days| {
                let start = soon + chrono::TimeDelta::days(days);
                let link = Some("https://zoom.us/j/1");
                two_source_event(start, "google", "weekly", Some("weekly"), link)
            };
            let (this, next) = (event(0), event(7));
            let tmp = tempfile::tempdir().unwrap();
            let on_mic = zoom_on_mic();
            let d = two_source_daemon(tmp.path(), Policy::Ask, on_mic, &[&this, &next]);
            crate::detection::tick(&d).await;
            until("the user is asked", || d.shared.has_detection_ask()).await;
            if series {
                let id = next.recording_policy_id().unwrap();
                choose_series(&d, &id, Some(choice)).await.unwrap();
            } else {
                choose(&d, &this.recording_policy_id().unwrap(), choice).await;
            }
            let what = format!("{choice:?} for the series: {series}");
            assert_eq!(zoom_state(&d), state, "{what}");
            assert_eq!(
                d.shared.has_detection_ask(),
                state == DetectState::Asking,
                "{what}"
            );
            if state == DetectState::Active {
                until("the call is recorded", || d.state().recording.is_some()).await;
                // From here on the choice is not about this call any more.
                let event_id = this.recording_policy_id().unwrap();
                let policy = Choice::Never;
                let late = d.handle(call(Call::CalendarPolicyOverride { event_id, policy }));
                assert_eq!(late.await.outcome.unwrap_err().code, "already_detected");
            }
            d.finish().await;
        }
    }

    /// The call of this week waits behind another recording while its series is excluded
    /// through next week's event. What counts is the rule when the recording would start,
    /// and a call that is not to be recorded opens no device.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_call_starts_by_the_rule_of_that_moment() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        // Joined in the matching window, or too early for the event to count then. Or a sync
        // moves the event out of that window, or brings it with a series excluded before.
        for how in ["in time", "early", "moved", "synced"] {
            for (rule, policy, state) in [
                (Policy::Auto, None, DetectState::Active),
                (Policy::Auto, Some(Choice::Ask), DetectState::Asking),
                (Policy::Auto, Some(Choice::Never), DetectState::Ignored),
                (Policy::Ask, None, DetectState::Asking),
                (Policy::Ask, Some(Choice::Never), DetectState::Ignored),
            ] {
                let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
                let week = chrono::TimeDelta::days(7);
                let link = Some("https://zoom.us/j/1");
                let event = |at| two_source_event(at, "google", "weekly", Some("weekly"), link);
                let (this, next) = (event(soon), event(soon + week));
                let mut later = this.clone();
                later.start += chrono::TimeDelta::minutes(20);
                later.end += chrono::TimeDelta::minutes(20);
                let tmp = tempfile::tempdir().unwrap();
                let (then, now) = match how {
                    "early" => (&later, &this),
                    "moved" => (&this, &later),
                    _ => (&this, &this),
                };
                let engine = Arc::new(Engine::default());
                let both = [then, &next];
                let on_mic = zoom_on_mic();
                let d = two_source_daemon_on(engine.clone(), tmp.path(), rule, on_mic, &both);
                let id = next.recording_policy_id().unwrap();
                if how == "synced" {
                    choose_series(&d, &id, policy).await.unwrap();
                    store(&d, &[&next]);
                }
                let other = start_teams_recording(&d).await;
                crate::detection::tick(&d).await;
                let waits = match rule {
                    Policy::Auto => DetectState::Active,
                    _ => DetectState::Asking,
                };
                assert_eq!(zoom_state(&d), waits);
                store(&d, &[now, &next]);
                if how != "synced" {
                    choose_series(&d, &id, policy).await.unwrap();
                }
                let session_id = other.clone();
                d.handle(call(Call::RecordStop { session_id }))
                    .await
                    .outcome
                    .unwrap();
                let recorded = || {
                    d.state()
                        .recording
                        .is_some_and(|now| now.session_id != other)
                };
                match state {
                    DetectState::Active => until("the call is recorded", recorded).await,
                    _ => until("the rule is read again", || zoom_state(&d) == state).await,
                }
                let what = format!("{rule:?}, {policy:?}, {how}");
                assert_eq!(zoom_state(&d), state, "{what}");
                assert_eq!(recorded(), state == DetectState::Active, "{what}");
                if state == DetectState::Asking {
                    until("the user is asked", || d.shared.has_detection_ask()).await;
                }
                let asked = d.shared.has_detection_ask();
                assert_eq!(asked, state == DetectState::Asking, "{what}");
                let opened = 1 + usize::from(state == DetectState::Active);
                assert_eq!(lock(&engine.started).len(), opened, "{what}");
            }
        }
    }

    /// The question is on screen when a sync moves its meeting, cancels it, or its calendar
    /// is signed out or can't be read. Then the user saves a choice. Only Record
    /// automatically for this meeting starts it, and Don't record always ends the question.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_calendar_change_never_answers_a_question_on_screen() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        let (auto, ask, never) = (Some(Choice::Auto), Some(Choice::Ask), Some(Choice::Never));
        for (change, saved_for, choice, state) in [
            ("nothing", "this", never, DetectState::Ignored),
            ("nothing", "series", None, DetectState::Asking),
            ("moved", "this", never, DetectState::Ignored),
            ("moved", "series", never, DetectState::Ignored),
            ("moved", "series", None, DetectState::Asking),
            ("moved", "other", ask, DetectState::Asking),
            ("moved", "this", auto, DetectState::Active),
            ("cancelled", "other", ask, DetectState::Asking),
            ("signed out", "other", never, DetectState::Asking),
            ("unreadable", "other", auto, DetectState::Asking),
            // A calendar that can't be read could hold a restriction.
            ("another unreadable", "this", auto, DetectState::Asking),
            // Asked against the app's rule, which does not take over a meeting that is gone.
            ("cancelled, app off", "other", ask, DetectState::Asking),
        ] {
            let link = Some("https://zoom.us/j/1");
            let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
            let event = |days| {
                let start = soon + chrono::TimeDelta::days(days);
                two_source_event(start, "google", "weekly", Some("weekly"), link)
            };
            let (mut this, mut next) = (event(0), event(7));
            let tomorrow = soon + chrono::TimeDelta::days(1);
            let other = two_source_event(tomorrow, "system-calendar", "other", None, link);
            let tmp = tempfile::tempdir().unwrap();
            let all = [&this, &next, &other];
            let (rule, own) = match change {
                "cancelled, app off" => (Policy::Off, true),
                _ => (Policy::Auto, false),
            };
            let d = two_source_daemon(tmp.path(), rule, zoom_on_mic(), &all);
            let id = next.recording_policy_id().unwrap();
            choose_series(&d, &id, ask).await.unwrap();
            if own {
                choose(&d, &this.recording_policy_id().unwrap(), Choice::Ask).await;
            }
            crate::detection::tick(&d).await;
            until("the user is asked", || d.shared.has_detection_ask()).await;

            match change {
                "moved" => {
                    this.start += chrono::TimeDelta::minutes(20);
                    this.end += chrono::TimeDelta::minutes(20);
                    store(&d, &[&this, &next, &other]);
                }
                "cancelled" | "cancelled, app off" => store(&d, &[&next, &other]),
                "signed out" => {
                    for event in [&mut this, &mut next] {
                        event.google.as_mut().unwrap().generation = 2;
                    }
                    store(&d, &[&this, &next, &other]);
                }
                "unreadable" | "another unreadable" => {
                    use broscribe_integrations::{IntegrationId, account_dir};
                    let calendar = match change {
                        "unreadable" => IntegrationId::Google,
                        _ => IntegrationId::SystemCalendar,
                    };
                    let dir = account_dir(&d.shared.cfg.data_dir, calendar);
                    std::fs::write(dir.join("calendar.json"), "not json").unwrap();
                }
                _ => {}
            }
            let choose = |event: &broscribe_integrations::CalendarEvent| {
                let event_id = event.recording_policy_id().unwrap();
                let policy = choice.unwrap();
                d.handle(call(Call::CalendarPolicyOverride { event_id, policy }))
            };
            match saved_for {
                "this" => drop(choose(&this).await.outcome.unwrap()),
                "other" => drop(choose(&other).await.outcome.unwrap()),
                _ => drop(choose_series(&d, &id, choice).await.unwrap()),
            }
            let what = format!("{change}, then {choice:?} for {saved_for}");
            assert_eq!(zoom_state(&d), state, "{what}");
            let asked = d.shared.has_detection_ask();
            assert_eq!(asked, state == DetectState::Asking, "{what}");
            if state == DetectState::Active {
                until("the call is recorded", || d.state().recording.is_some()).await;
            }
            assert_eq!(
                d.state().recording.is_some(),
                state == DetectState::Active,
                "{what}"
            );
            d.finish().await;
        }
    }

    /// Zoom's call was detected with a meeting that is in two calendars. Then only one of them
    /// has synced a move, and the user saves something for one of the two rows. Each row still
    /// speaks for the call, and the most careful one wins.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_follows_every_copy_of_its_meeting_when_they_separate() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        let (auto, ask, never) = (Choice::Auto, Choice::Ask, Choice::Never);
        let id =
            |event: &broscribe_integrations::CalendarEvent| event.recording_policy_id().unwrap();
        for rule in [Policy::Auto, Policy::Ask] {
            for (moved, saved, choice, state) in [
                ("mac", "web", never, DetectState::Ignored),
                ("mac", "mac", never, DetectState::Ignored),
                ("web", "mac", never, DetectState::Ignored),
                ("web", "web", never, DetectState::Ignored),
                // The other row still says to ask, or nothing.
                ("mac, asked about", "mac", auto, DetectState::Asking),
                ("mac", "mac", auto, DetectState::Active),
                ("mac", "web", ask, DetectState::Asking),
            ] {
                let link = Some("https://zoom.us/j/1");
                let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
                let mut mac = two_source_event(soon, "system-calendar", "local", None, link);
                let mut web = two_source_event(soon, "google", "remote", Some("uid"), link);
                let engine = Arc::new(Engine::default());
                let tmp = tempfile::tempdir().unwrap();
                let both = [&mac, &web];
                let on_mic = zoom_on_mic();
                let d = two_source_daemon_on(engine.clone(), tmp.path(), rule, on_mic, &both);
                if moved == "mac, asked about" {
                    choose(&d, &id(&web), ask).await;
                }
                // It waits behind another recording: started, or to be asked about.
                let session_id = start_teams_recording(&d).await;
                crate::detection::tick(&d).await;
                let copy = if moved == "web" { &mut web } else { &mut mac };
                copy.start += chrono::TimeDelta::minutes(20);
                copy.end += chrono::TimeDelta::minutes(20);
                let tomorrow = soon + chrono::TimeDelta::days(1);
                let other = two_source_event(tomorrow, "google", "other", Some("other"), link);
                store(&d, &[&mac, &web, &other]);
                assert_eq!(agenda(&d).await.len(), 3, "two rows now");
                // The call is judged once before, and still knows both.
                choose(&d, &id(&other), ask).await;
                let row = if saved == "web" { &web } else { &mac };
                choose(&d, &id(row), choice).await;
                d.handle(call(Call::RecordStop { session_id }))
                    .await
                    .outcome
                    .unwrap();
                let what = format!("{rule:?}: {moved} moved, {choice:?} for {saved}");
                assert_eq!(zoom_state(&d), state, "{what}");
                if state == DetectState::Active {
                    until("the call is recorded", || d.state().recording.is_some()).await;
                }
                let asked = d.shared.has_detection_ask();
                assert_eq!(asked, state == DetectState::Asking, "{what}");
                let opened = 1 + usize::from(state == DetectState::Active);
                assert_eq!(lock(&engine.started).len(), opened, "{what}");
                d.finish().await;
            }
        }
    }

    /// Zoom's question is on screen for a meeting whose Mac copy has no link. The Mac copy
    /// moves onto a Teams meeting of the same title and joins that one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_is_not_answered_by_another_apps_meeting() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let later = soon + chrono::TimeDelta::hours(2);
        let link = Some("https://zoom.us/j/1");
        let mut block = two_source_event(soon, "system-calendar", "block", None, None);
        let zoom = two_source_event(soon, "google", "zoom", Some("zoom"), link);
        let link = Some("https://teams.microsoft.com/meet/123");
        let mut teams = two_source_event(later, "google", "teams", Some("teams"), link);
        teams.app = Some("teams".into());
        let tmp = tempfile::tempdir().unwrap();
        let all = [&block, &zoom, &teams];
        let d = two_source_daemon(tmp.path(), Policy::Ask, zoom_on_mic(), &all);
        crate::detection::tick(&d).await;
        until("the user is asked", || d.shared.has_detection_ask()).await;
        (block.start, block.end) = (teams.start, teams.end);
        store(&d, &[&block, &zoom, &teams]);
        let rows = agenda(&d).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].event_id, block.recording_policy_id(), "joined");

        choose(&d, &teams.recording_policy_id().unwrap(), Choice::Auto).await;
        assert_eq!(zoom_state(&d), DetectState::Asking);
        // The Teams row speaks of its own call, not of Zoom's question.
        let row = agenda(&d).await.remove(1);
        let shown = (row.effective_policy, row.meeting_app_detected);
        assert_eq!(shown, (Some(Choice::Auto), false));
        // Nor does saving it again once the call's own row says so too.
        let own = zoom.recording_policy_id().unwrap();
        let data = &d.shared.cfg.data_dir;
        let policy = Choice::Auto;
        broscribe_integrations::upcoming::set_event_policy(data, &own, policy, true).unwrap();
        choose(&d, &teams.recording_policy_id().unwrap(), Choice::Auto).await;
        assert_eq!(zoom_state(&d), DetectState::Asking);
        assert!(d.shared.has_detection_ask());
        // The copy leaves that meeting again. What is saved for Teams is not Zoom's any more.
        block.start += chrono::TimeDelta::hours(1);
        block.end += chrono::TimeDelta::hours(1);
        store(&d, &[&block, &zoom, &teams]);
        choose(&d, &teams.recording_policy_id().unwrap(), Choice::Never).await;
        assert_eq!(zoom_state(&d), DetectState::Asking);
        // Saved for the call's own row, it is the answer.
        choose(&d, &own, Choice::Auto).await;
        until("the call is recorded", || d.state().recording.is_some()).await;

        // A quiet hold is asked about, not started, when its app is raised to that.
        let tmp = tempfile::tempdir().unwrap();
        (block.start, block.end) = (zoom.start, zoom.end);
        let all = [&block, &zoom, &teams];
        let d = two_source_daemon(tmp.path(), Policy::Off, zoom_on_mic(), &all);
        crate::detection::poll(&d.shared).unwrap();
        (block.start, block.end) = (teams.start, teams.end);
        store(&d, &[&block, &zoom, &teams]);
        choose(&d, &teams.recording_policy_id().unwrap(), Choice::Auto).await;
        let ask = [("zoom".to_owned(), Policy::Ask)].into();
        let _ = lock(&d.shared.detector)
            .as_mut()
            .unwrap()
            .set_policies(ask, None, false);
        crate::detection::poll(&d.shared).unwrap();
        assert_eq!(zoom_state(&d), DetectState::Asking);
    }

    /// One calendar could not be read when the call began. "Don't record" for the row that can
    /// be seen ends the question, and a call that comes after it is never asked about.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_visible_exclusion_counts_while_another_calendar_cannot_be_read() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        use broscribe_integrations::{IntegrationId, account_dir};
        for saved_before in [false, true] {
            let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
            let link = Some("https://zoom.us/j/1");
            let web = two_source_event(soon, "google", "remote", Some("uid"), link);
            let tmp = tempfile::tempdir().unwrap();
            let d = two_source_daemon(tmp.path(), Policy::Auto, zoom_on_mic(), &[&web]);
            let mac = account_dir(&d.shared.cfg.data_dir, IntegrationId::SystemCalendar);
            std::fs::write(mac.join("calendar.json"), "not json").unwrap();
            let id = web.recording_policy_id().unwrap();
            if saved_before {
                choose(&d, &id, Choice::Never).await;
                crate::detection::tick(&d).await;
            } else {
                crate::detection::tick(&d).await;
                until("the user is asked", || d.shared.has_detection_ask()).await;
                // Anything less than that is still a doubt.
                choose(&d, &id, Choice::Auto).await;
                assert_eq!(zoom_state(&d), DetectState::Asking);
                choose(&d, &id, Choice::Never).await;
            }
            assert_eq!(
                zoom_state(&d),
                DetectState::Ignored,
                "before: {saved_before}"
            );
            assert!(!d.shared.has_detection_ask());
        }
    }

    /// Zoom's call waits with a meeting of Google's only. The Mac's copy joins it, Google can't
    /// be read any more, and the user says "Don't record" on the row that is left. In between
    /// the call saw the copy: by a save, by one that a third calendar in doubt held back, or
    /// only because the agenda was read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_call_learns_a_copy_that_joins_its_meeting() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        use broscribe_integrations::{IntegrationId, account_dir};
        for how in ["saved", "saved in doubt", "agenda"] {
            let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
            let link = Some("https://zoom.us/j/1");
            let web = two_source_event(soon, "google", "remote", Some("uid"), link);
            let mac = two_source_event(soon, "system-calendar", "local", None, link);
            let engine = Arc::new(Engine::default());
            let tmp = tempfile::tempdir().unwrap();
            let on_mic = zoom_on_mic();
            let d = two_source_daemon_on(engine.clone(), tmp.path(), Policy::Auto, on_mic, &[&web]);
            let session_id = start_teams_recording(&d).await;
            crate::detection::tick(&d).await;
            store(&d, &[&mac, &web]);
            let id = mac.recording_policy_id().unwrap();
            if how == "saved in doubt" {
                let doubt = CachedCalendar(Mutex::default(), Mutex::default(), true);
                *lock(&d.shared.integrations) = Some(Arc::new(doubt));
            }
            if how == "agenda" {
                // It shows a choice the call was not judged by yet, and leaves the call's own.
                let (data, web) = (&d.shared.cfg.data_dir, web.recording_policy_id().unwrap());
                let ask = Choice::Ask;
                broscribe_integrations::upcoming::set_event_policy(data, &web, ask, true).unwrap();
                assert_eq!(agenda(&d).await[0].effective_policy, Some(ask));
                let open = lock(&d.shared.detector).as_ref().unwrap().open_detections();
                let own = open[0].sample.as_ref().unwrap().choice;
                assert_eq!(own, broscribe_detect::PolicyChoice::Cap(Policy::Auto));
            } else {
                choose(&d, &id, Choice::Auto).await;
            }
            assert_eq!(zoom_state(&d), DetectState::Active, "{how}");
            let google = account_dir(&d.shared.cfg.data_dir, IntegrationId::Google);
            std::fs::write(google.join("calendar.json"), "not json").unwrap();
            choose(&d, &id, Choice::Never).await;
            let stop = d.handle(call(Call::RecordStop { session_id }));
            stop.await.outcome.unwrap();
            assert_eq!(zoom_state(&d), DetectState::Ignored, "{how}");
            assert_eq!(lock(&engine.started).len(), 1, "only Teams' devices: {how}");
            assert!(!d.shared.has_detection_ask());
            d.finish().await;
        }
    }

    /// Zoom is joined six minutes early, when its meeting does not count yet, and the Mac's
    /// calendar can't be read. Two minutes later "Don't record" for it ends the question.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_visible_exclusion_ends_the_question_of_a_call_joined_early() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, FakeClock, Policy};
        use broscribe_integrations::{IntegrationId, account_dir};
        let start = chrono::Utc::now() + chrono::TimeDelta::minutes(6);
        let link = Some("https://zoom.us/j/1");
        let web = two_source_event(start, "google", "remote", Some("uid"), link);
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Auto, Vec::new(), &[&web]);
        let clock = Arc::new(FakeClock::new());
        let mic = broscribe_platform::fakes::FakeMicUsageMonitor::new(zoom_on_mic());
        *lock(&d.shared.detector) = Some(broscribe_detect::Detector::new(
            broscribe_detect::DetectRules::builtin().unwrap(),
            Box::new(mic),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(SharedClock(clock.clone())),
        ));
        let mac = account_dir(&d.shared.cfg.data_dir, IntegrationId::SystemCalendar);
        std::fs::write(mac.join("calendar.json"), "not json").unwrap();
        crate::detection::tick(&d).await;
        until("the user is asked", || d.shared.has_detection_ask()).await;
        let id = web.recording_policy_id().unwrap();
        // Still too early for the meeting to count.
        choose(&d, &id, Choice::Never).await;
        assert_eq!(zoom_state(&d), DetectState::Asking);
        clock.advance(Duration::from_secs(120));
        choose(&d, &id, Choice::Never).await;
        assert_eq!(zoom_state(&d), DetectState::Ignored);
        assert!(!d.shared.has_detection_ask(), "nothing left to answer");
        d.finish().await;
    }

    /// "Record automatically" was saved for this event, but the user joined too early for
    /// it to count. Saving a series choice then must not start the call.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_series_choice_never_starts_a_call_that_is_held_back() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::Policy;
        let soon = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let event = |days, uid| {
            let start = soon + chrono::TimeDelta::days(days);
            two_source_event(start, "google", uid, Some(uid), Some("https://zoom.us/j/1"))
        };
        let (this, next) = (event(0, "weekly"), event(7, "weekly"));
        let mut early = this.clone();
        early.start += chrono::TimeDelta::minutes(20);
        early.end += chrono::TimeDelta::minutes(20);
        let id = this.recording_policy_id().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Off, zoom_on_mic(), &[&early, &next]);
        choose(&d, &id, Choice::Auto).await;
        crate::detection::poll(&d.shared).unwrap();
        let held = || {
            let detector = lock(&d.shared.detector);
            let detector = detector.as_ref().unwrap();
            let rearm = detector.pending_rearm("zoom").is_some();
            (detector.is_off_held("zoom"), rearm)
        };
        assert_eq!(held(), (true, false));
        store(&d, &[&this, &next]);
        for policy in [Some(Choice::Ask), None, Some(Choice::Never)] {
            choose_series(&d, &id, policy).await.unwrap();
            assert_eq!(held(), (true, false), "{policy:?}");
        }
        // Without its own choice the event follows the series, which silences the call.
        let event_id = id.clone();
        let clear = d.handle(call(Call::CalendarPolicyClear { event_id }));
        clear.await.outcome.unwrap();
        assert_eq!(held(), (false, false));

        // A hold that began under Ask takes the stricter choice when its app rule is raised.
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Off, zoom_on_mic(), &[&this, &next]);
        choose_series(&d, &id, Some(Choice::Ask)).await.unwrap();
        crate::detection::poll(&d.shared).unwrap();
        choose_series(&d, &id, Some(Choice::Never)).await.unwrap();
        let auto = [("zoom".to_owned(), Policy::Auto)].into();
        let raised = lock(&d.shared.detector)
            .as_mut()
            .unwrap()
            .set_policies(auto, None, false);
        assert!(raised.is_empty());
        crate::detection::poll(&d.shared).unwrap();
        assert_ne!(zoom_state(&d), broscribe_detect::DetectState::Asking);
        assert_ne!(zoom_state(&d), broscribe_detect::DetectState::Active);
    }

    /// When several meetings fit a call, a choice saved on any of them still counts.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_that_fits_several_meetings_takes_the_most_careful_choice() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{Policy, PolicyChoice};
        use broscribe_integrations::{CalendarEvent, upcoming::set_event_policy};
        let start = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let id = |event: &CalendarEvent| event.recording_policy_id().unwrap();
        let minutes = chrono::TimeDelta::minutes;
        let detected = |d: &Daemon, at| {
            crate::calendar::detection_policy(&d.shared, &Default::default(), "zoom", at).0
        };
        // Two meetings back to back, the second one joined three minutes early.
        let event =
            |start, uid, link| two_source_event(start, "google", uid, Some(uid), Some(link));
        let first = event(start, "first", "https://zoom.us/j/1");
        let second = event(start + minutes(30), "second", "https://zoom.us/j/2");
        let early = start + minutes(27);
        for (choices, cap) in [
            ([None, None], Policy::Auto),
            ([None, Some(Choice::Auto)], Policy::Auto),
            ([None, Some(Choice::Ask)], Policy::Ask),
            ([None, Some(Choice::Never)], Policy::Ask),
            ([Some(Choice::Never), Some(Choice::Never)], Policy::Off),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let d = two_source_daemon(tmp.path(), Policy::Auto, Vec::new(), &[&first, &second]);
            let data = &d.shared.cfg.data_dir;
            for (event, choice) in [&first, &second].into_iter().zip(choices) {
                if let Some(choice) = choice {
                    set_event_policy(data, &id(event), choice, true).unwrap();
                }
            }
            assert_eq!(detected(&d, early), PolicyChoice::Cap(cap), "{choices:?}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut unnamed = first.clone();
        unnamed.ical_uid = None;
        let d = two_source_daemon(tmp.path(), Policy::Auto, Vec::new(), &[&unnamed, &second]);
        // An event that can hold no choice is still one the call may be.
        let data = &d.shared.cfg.data_dir;
        set_event_policy(data, &id(&second), Choice::Never, true).unwrap();
        assert_eq!(detected(&d, early), PolicyChoice::Cap(Policy::Ask));
        // A choice that cannot be read may be a restriction.
        store(&d, &[&first, &second]);
        let file = format!("calendar-policies/{}.json", id(&second));
        std::fs::write(data.join(file), "not json").unwrap();
        assert_eq!(detected(&d, early), PolicyChoice::Cap(Policy::Ask));

        // One meeting in two of the Mac's calendars and in Google, whichever of them
        // names the call: Don't record saved on any one of them counts.
        let link = Some("https://zoom.us/j/1");
        let work = two_source_event(start, "system-calendar", "work", None, link);
        let home = two_source_event(start, "system-calendar", "home", None, link);
        let plain = |event: &CalendarEvent| CalendarEvent {
            app: None,
            join_links: Vec::new(),
            ..event.clone()
        };
        for events in [
            [&work, &home, &first],
            [&plain(&work), &plain(&home), &first],
            [&work, &plain(&home), &plain(&first)],
            [&plain(&home), &work, &plain(&first)],
        ] {
            for excluded in events {
                let tmp = tempfile::tempdir().unwrap();
                let d = two_source_daemon(tmp.path(), Policy::Auto, Vec::new(), &events);
                assert_eq!(detected(&d, start), PolicyChoice::Cap(Policy::Auto));
                let data = &d.shared.cfg.data_dir;
                set_event_policy(data, &id(excluded), Choice::Never, true).unwrap();
                assert_eq!(detected(&d, start), PolicyChoice::Override(Policy::Off));
                assert_eq!(agenda(&d).await.len(), 1);
            }
        }

        // "Record automatically" saved for one meeting never starts another one with
        // the same title and time. First a room that is only in the Mac's notes.
        let mut other = work.clone();
        other.join_links = ["https://zoom.us/j/111", "https://zoom.us/j/1"]
            .map(Into::into)
            .into();
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Off, Vec::new(), &[&other, &first]);
        set_event_policy(&d.shared.cfg.data_dir, &id(&first), Choice::Auto, true).unwrap();
        assert_eq!(detected(&d, start), PolicyChoice::Cap(Policy::Auto));
        // Then a Teams call, once the Zoom one it was saved for is listed twice.
        let block = two_source_event(start, "system-calendar", "block", None, None);
        let mut teams = event(start, "teams", "https://teams.microsoft.com/meet/123");
        teams.app = Some("teams".into());
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Off, Vec::new(), &[&block, &first]);
        choose(&d, &id(&block), Choice::Auto).await;
        assert_eq!(detected(&d, start), PolicyChoice::Override(Policy::Auto));
        for events in [
            [&block, &work, &first, &teams],
            [&work, &block, &teams, &first],
        ] {
            store(&d, &events);
            let call =
                crate::calendar::detection_policy(&d.shared, &Default::default(), "teams", start);
            assert_eq!(call.0, PolicyChoice::Cap(Policy::Auto));
        }
    }

    /// A source that appears or goes away during a call changes the ID its meeting is
    /// listed under. The call keeps its meeting, and so its choices.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_on_the_mic_keeps_its_meeting_when_a_source_comes_or_goes() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{DetectState, Policy};
        use broscribe_integrations::{CalendarEvent, upcoming::set_event_policy};
        let start = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let id = |event: &CalendarEvent| event.recording_policy_id().unwrap();
        let link = Some("https://zoom.us/j/1");
        let mac = two_source_event(start, "system-calendar", "local", None, link);
        let google = two_source_event(start, "google", "remote", Some("uid"), link);
        let poll = |d: &Daemon| {
            crate::detection::poll(&d.shared).unwrap();
            lock(&d.shared.detector).as_ref().unwrap().state("zoom")
        };
        let raise = |d: &Daemon| {
            let auto = [("zoom".to_owned(), Policy::Auto)].into();
            let mut detector = lock(&d.shared.detector);
            let _ = detector.as_mut().unwrap().set_policies(auto, None, false);
        };
        for (saved_here, choice, state) in [
            (true, Choice::Never, DetectState::Ignored),
            (true, Choice::Ask, DetectState::Asking),
            // Only the app rule changes: the choice is read again, for the same call.
            (false, Choice::Never, DetectState::Ignored),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let d = two_source_daemon(tmp.path(), Policy::Off, zoom_on_mic(), &[&google]);
            poll(&d);
            store(&d, &[&mac, &google]);
            if saved_here {
                choose(&d, &id(&mac), choice).await;
            } else {
                set_event_policy(&d.shared.cfg.data_dir, &id(&google), choice, true).unwrap();
            }
            // Ask must reach the held call by itself, while Zoom is still off.
            if choice == Choice::Never {
                raise(&d);
            }
            assert_eq!(poll(&d), state, "{choice:?} saved here: {saved_here}");
        }

        // Detected under both IDs, then only Google can be read.
        let tmp = tempfile::tempdir().unwrap();
        let d = two_source_daemon(tmp.path(), Policy::Auto, zoom_on_mic(), &[&mac, &google]);
        assert_eq!(poll(&d), DetectState::Active);
        store(&d, &[&google]);
        assert!(agenda(&d).await[0].meeting_app_detected);
        let reply = choose(&d, &id(&google), Choice::Never).await;
        assert_eq!(reply["effective_policy"], "never");
        assert_eq!(poll(&d), DetectState::Ignored);
    }

    /// The agenda, its label, a saved choice, detection, the reminder and its Record
    /// agree on one meeting read from the Mac's calendars and from a provider.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_meeting_in_two_sources_is_one_meeting_for_every_consumer() {
        use broscribe_core::calendar::EventRecordingPolicy as Choice;
        use broscribe_detect::{Policy, PolicyChoice};
        use broscribe_integrations::{CalendarEvent, upcoming::set_event_policy};
        let start = chrono::Utc::now() + chrono::TimeDelta::seconds(50);
        let event =
            |integration, uid, link| two_source_event(start, integration, "local", uid, link);
        let id = |event: &CalendarEvent| event.recording_policy_id().unwrap();
        let link = Some("https://zoom.us/j/1");
        let mac = event("system-calendar", None, link);
        let google = event("google", Some("uid"), link);
        let setup = |tmp: &std::path::Path, rule, events: &[&CalendarEvent]| {
            two_source_daemon(tmp, rule, Vec::new(), events)
        };
        let detected = |d: &Daemon| {
            crate::calendar::detection_policy(&d.shared, &Default::default(), "zoom", start).0
        };
        let reminders = |d: &Daemon| {
            crate::reminders::tick(&d.shared);
            d.state().pending_notifications
        };

        // Ask saved while only the Mac lists the meeting still asks once a provider does:
        // with a link of its own, without one, and without an ID.
        for rule in [Policy::Auto, Policy::Off] {
            for provider in [
                &google,
                &event("google", Some("uid"), None),
                &event("google", None, link),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let d = setup(tmp.path(), rule, &[&mac]);
                choose(&d, &id(&mac), Choice::Ask).await;
                store(&d, &[&mac, provider]);
                let rows = agenda(&d).await;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].app.as_deref(), Some("zoom"));
                assert_eq!(rows[0].effective_policy, Some(Choice::Ask));
                assert_eq!(detected(&d), PolicyChoice::Override(Policy::Ask));
                assert_eq!(reminders(&d).len(), 1, "{rule:?} {provider:?}");
            }
        }

        // The more careful of two explicit choices counts, whichever ID it is under.
        for (careful, call, posted) in [
            (Choice::Never, Policy::Off, 0),
            (Choice::Ask, Policy::Ask, 1),
        ] {
            for (limited, other) in [(&mac, &google), (&google, &mac)] {
                let tmp = tempfile::tempdir().unwrap();
                let d = setup(tmp.path(), Policy::Auto, &[&mac, &google]);
                let data = &d.shared.cfg.data_dir;
                set_event_policy(data, &id(other), Choice::Auto, true).unwrap();
                set_event_policy(data, &id(limited), careful, true).unwrap();
                let rows = agenda(&d).await;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].event_id, Some(id(&mac)));
                assert_eq!(rows[0].other_event_ids, [id(&google)]);
                assert_eq!(rows[0].effective_policy, Some(careful));
                assert_eq!(detected(&d), PolicyChoice::Override(call));
                assert_eq!(reminders(&d).len(), posted);
            }
        }

        // "Record automatically" saved before the other source appeared leaves the app
        // rule in force, and Today says so, until it is saved for the whole meeting.
        for (rule, now) in [(Policy::Off, Choice::Never), (Policy::Ask, Choice::Ask)] {
            for saved in [&mac, &google] {
                let tmp = tempfile::tempdir().unwrap();
                let d = setup(tmp.path(), rule, &[&mac, &google]);
                let data = &d.shared.cfg.data_dir;
                set_event_policy(data, &id(saved), Choice::Auto, true).unwrap();
                assert_eq!(detected(&d), PolicyChoice::Cap(Policy::Auto));
                let label = agenda(&d).await[0].effective_policy;
                assert_eq!(label, Some(now));
                choose(&d, &id(saved), Choice::Auto).await;
                assert_eq!(detected(&d), PolicyChoice::Override(Policy::Auto));
                let label = agenda(&d).await[0].effective_policy;
                assert_eq!(label, Some(Choice::Auto));
            }
        }

        // A Zoom event cached before its link was recognised is not the Teams meeting
        // beside it: a choice for that one leaves its own alone.
        let mut stale = event("google", Some("uid"), Some("https://US02WEB.ZOOM.US/j/111"));
        stale.app = None;
        let mut teams = event(
            "system-calendar",
            None,
            Some("https://teams.microsoft.com/meet/1"),
        );
        teams.app = Some("teams".into());
        let tmp = tempfile::tempdir().unwrap();
        let d = setup(tmp.path(), Policy::Auto, &[&teams, &stale]);
        let data = &d.shared.cfg.data_dir;
        set_event_policy(data, &id(&stale), Choice::Never, true).unwrap();
        assert_eq!(agenda(&d).await.len(), 2);
        choose(&d, &id(&teams), Choice::Auto).await;
        assert_eq!(detected(&d), PolicyChoice::Override(Policy::Off));

        // A choice saved under either ID holds for the reminder already posted and
        // when one source goes away.
        for saved in [&mac, &google] {
            let tmp = tempfile::tempdir().unwrap();
            let d = setup(tmp.path(), Policy::Auto, &[&mac, &google]);
            let posted = reminders(&d);
            assert_eq!(posted.len(), 1);
            let answer = choose(&d, &id(saved), Choice::Never).await;
            assert_eq!(answer["effective_policy"], "never");
            let record = d.handle(call_record(&posted[0].id)).await.outcome;
            assert_eq!(record.unwrap_err().code, "event_not_recorded");
            for left in [&mac, &google] {
                store(&d, &[left]);
                assert_eq!(agenda(&d).await[0].effective_policy, Some(Choice::Never));
                assert_eq!(detected(&d), PolicyChoice::Override(Policy::Off));
            }
        }

        // Another room is another meeting: two rows and two reminders.
        let tmp = tempfile::tempdir().unwrap();
        let other = event("google", Some("uid"), Some("https://zoom.us/j/2"));
        let d = setup(tmp.path(), Policy::Auto, &[&mac, &other]);
        choose(&d, &id(&other), Choice::Ask).await;
        let rows = agenda(&d).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().filter(|row| row.policy_overridden).count(), 1);
        assert_eq!(reminders(&d).len(), 2);
    }

    fn call_record(notification_id: &str) -> Request {
        call(Call::NotificationAction {
            notification_id: notification_id.into(),
            action: "record".into(),
        })
    }

    /// A slow read ends after a newer one, of the next recording or its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_calendar_read_never_replaces_a_newer_one() {
        for next_recording in [true, false] {
            late_calendar_read(next_recording).await;
        }
    }

    /// "Synthetic sync", under way, with one invitee.
    fn current_event(invitee: &str) -> broscribe_integrations::CalendarEvent {
        let now = chrono::Utc::now();
        serde_json::from_value(json!({
            "id": invitee,
            "integration": "google",
            "title": "Synthetic sync",
            "start": now - chrono::TimeDelta::minutes(5),
            "end": now + chrono::TimeDelta::hours(1),
            "app": null,
            "attendees": [{ "name": invitee, "email": null, "is_self": false }],
            "google": { "generation": 1, "selection_generation": 1 },
        }))
        .unwrap()
    }

    /// The matching event's title is shown while it records, also with
    /// invitee suggestions off, in place of the call window's but never of
    /// the user's own, and only while the calendar still has it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_shows_its_calendar_title_until_the_user_names_it() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        std::fs::write(
            d.shared.cfg.data_dir.join("config.toml"),
            "[calendar]\nuse_invitees_for_suggestions = false\n",
        )
        .unwrap();
        let calendar = Arc::new(CachedCalendar(
            Mutex::new(vec![current_event("Ana Example")]),
            Mutex::default(),
            false,
        ));
        *lock(&d.shared.integrations) = Some(calendar.clone());
        let params = RecordStartParams {
            title: Some("Synthetic call window".into()),
            title_detected: true,
            ..Default::default()
        };
        d.handle(Request::new(Call::RecordStart(params)))
            .await
            .outcome
            .unwrap();
        let shown = || {
            crate::integrations::snapshot_calendar(&d.shared).unwrap();
            let recording = d.state().recording.unwrap();
            recording.shown_title().unwrap().to_owned()
        };
        assert_eq!(shown(), "Synthetic sync");
        let recording = d.state().recording.unwrap();
        assert!(recording.expected_roster.is_empty());
        assert_eq!(recording.title.as_deref(), Some("Synthetic call window"));

        let events = std::mem::take(&mut *lock(&calendar.0));
        assert_eq!(shown(), "Synthetic call window");
        *lock(&calendar.0) = events;
        assert_eq!(shown(), "Synthetic sync");

        d.handle(title(&recording.session_id, "Synthetic own name"))
            .await
            .outcome
            .unwrap();
        assert_eq!(shown(), "Synthetic own name");
        d.finish().await;
    }

    async fn late_calendar_read(next_recording: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let calendar = Arc::new(CachedCalendar(
            Mutex::new(vec![current_event("Ana Example")]),
            Mutex::default(),
            false,
        ));
        *lock(&d.shared.integrations) = Some(calendar.clone());
        let first = start(&d).await;
        // While the read is under way the calendar changes and is read again.
        let (daemon, changed, next) = (d.clone(), calendar.clone(), current_event("Bruno Example"));
        let runtime = tokio::runtime::Handle::current();
        *lock(&calendar.1) = Some(Box::new(move || {
            runtime.block_on(async {
                if next_recording {
                    let stopped = daemon.handle(stop_active(&daemon)).await;
                    stopped.outcome.unwrap();
                }
                *lock(&changed.0) = vec![next];
                if next_recording {
                    start(&daemon).await;
                } else {
                    crate::integrations::snapshot_calendar(&daemon.shared).unwrap();
                }
            });
        }));
        let s = Arc::clone(&d.shared);
        tokio::task::spawn_blocking(move || crate::integrations::snapshot_calendar(&s))
            .await
            .unwrap()
            .unwrap();
        let current = d.state().recording.unwrap();
        assert_eq!(current.session_id != first, next_recording);
        let invitees: Vec<_> = current.expected_roster.iter().map(|m| &m.name).collect();
        assert_eq!(invitees, ["Bruno Example"]);
        let journal = d.shared.cfg.journal_root().join(&current.session_id);
        let saved = std::fs::read_to_string(journal.join("calendar.json")).unwrap();
        assert!(saved.contains("Bruno") && !saved.contains("Ana"), "{saved}");
        d.finish().await;
    }

    /// A calendar reminder is never a detection ask: its Record starts a
    /// recording only while the reminder is current, for its own profile and
    /// library, with nothing capturing and its occurrence unchanged in the
    /// calendar, and a detection ask replaces it. A recording withdraws the
    /// others at once, and hidden titles are never replayed.
    #[tokio::test(flavor = "multi_thread")]
    async fn calendar_reminders_are_fenced_and_never_detection_asks() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let now = chrono::Utc::now();
        let event: broscribe_integrations::CalendarEvent = serde_json::from_value(json!({
            "id": "synthetic",
            "integration": "google",
            "title": "Synthetic sync",
            "start": now,
            "end": now + chrono::TimeDelta::hours(1),
            "app": null,
            "ical_uid": "synthetic-uid",
            "occurrence_id": now.to_rfc3339(),
        }))
        .unwrap();
        let event_id = event.recording_policy_id().unwrap();
        let calendar = Arc::new(CachedCalendar(
            Mutex::new(vec![event]),
            Mutex::default(),
            false,
        ));
        *lock(&d.shared.integrations) = Some(calendar.clone());
        let reminder = |valid: chrono::TimeDelta| crate::reminders::CalendarReminder {
            data_dir: d.shared.cfg.data_dir.clone(),
            library: d.shared.lib.root().to_owned(),
            event_id: event_id.clone(),
            title: Some("Synthetic sync".into()),
            app: None,
            start: now,
            expires_at: now + valid,
        };
        let notice = |id: &str| NotificationRequest {
            notice: None,
            id: id.into(),
            title: "Meeting starting".into(),
            body: "A calendar meeting is starting.".into(),
            actions: ["record", "dismiss"]
                .map(|id| NotificationButton {
                    id: id.into(),
                    label: id.into(),
                })
                .into(),
            meeting_id: None,
        };
        let answer = |id: &str, action: &str| {
            d.handle(call(Call::NotificationAction {
                notification_id: id.into(),
                action: action.into(),
            }))
        };
        let pending = || {
            d.state()
                .pending_notifications
                .into_iter()
                .map(|n| n.id)
                .collect::<Vec<_>>()
        };
        let valid = chrono::TimeDelta::minutes(10);

        d.shared.remind_calendar(
            notice("calendar-reminder-a"),
            None,
            reminder(-chrono::TimeDelta::seconds(1)),
        );
        let snapshot = d.state().pending_notifications;
        assert_eq!(snapshot.len(), 1);
        assert!(!snapshot[0].is_recording_prompt());
        let expired = answer("calendar-reminder-a", "record").await.outcome;
        assert_eq!(expired.unwrap_err().code, "reminder_expired");
        assert!(pending().is_empty() && !d.shared.is_recording());

        let mut elsewhere = reminder(valid);
        elsewhere.library = tmp.path().join("another-library");
        d.shared
            .remind_calendar(notice("calendar-reminder-b"), None, elsewhere);
        let moved = answer("calendar-reminder-b", "record").await.outcome;
        assert_eq!(moved.unwrap_err().code, "library_changed");
        assert!(!d.shared.is_recording());

        d.shared
            .remind_calendar(notice("calendar-reminder-c"), None, reminder(valid));
        let ask = d.ask_to_record_if_asking(detected()).unwrap();
        assert_eq!(pending(), std::slice::from_ref(&ask));
        d.shared
            .remind_calendar(notice("calendar-reminder-d"), None, reminder(valid));
        assert_eq!(pending(), std::slice::from_ref(&ask));
        answer(&ask, "ignore").await.outcome.unwrap();

        d.shared
            .remind_calendar(notice("calendar-reminder-e"), None, reminder(valid));
        answer("calendar-reminder-e", "dismiss")
            .await
            .outcome
            .unwrap();
        assert!(pending().is_empty() && !d.shared.is_recording());

        // Titles hidden after the reminder was posted: never replayed.
        let mut titled = notice("calendar-reminder-t");
        titled.body = "“Synthetic sync” is starting.".into();
        d.shared.remind_calendar(
            titled.clone(),
            Some(notice("calendar-reminder-t")),
            reminder(valid),
        );
        assert_eq!(d.state().pending_notifications[0].body, titled.body);
        Config::update(&d.shared.cfg.data_dir, |config| {
            config.notifications.show_meeting_title = false;
            Ok(())
        })
        .unwrap();
        let replayed = d.state().pending_notifications;
        assert_eq!(replayed[0].body, "A calendar meeting is starting.");
        assert!(!format!("{replayed:?}").contains("Synthetic sync"));
        answer("calendar-reminder-t", "dismiss")
            .await
            .outcome
            .unwrap();

        // Final-transcript notices posted while titles are shown also replay
        // without the title once titles are hidden.
        Config::update(&d.shared.cfg.data_dir, |config| {
            config.notifications.show_meeting_title = true;
            Ok(())
        })
        .unwrap();
        let mut final_shown = notice("final-synthetic-t");
        final_shown.meeting_id = Some("m-000001".into());
        final_shown.body = "1 speaker in “Synthetic sync” needs a name.".into();
        let mut final_hidden = notice("final-synthetic-t");
        final_hidden.meeting_id = Some("m-000001".into());
        final_hidden.body = "1 speaker in “Untitled meeting” needs a name.".into();
        d.shared
            .notify_titled(final_shown.clone(), Some(final_hidden.clone()));
        assert_eq!(d.state().pending_notifications[0].body, final_shown.body);
        Config::update(&d.shared.cfg.data_dir, |config| {
            config.notifications.show_meeting_title = false;
            Ok(())
        })
        .unwrap();
        let final_replayed = d.state().pending_notifications;
        assert_eq!(final_replayed[0].body, final_hidden.body);
        assert!(!format!("{final_replayed:?}").contains("Synthetic sync"));
        answer("final-synthetic-t", "dismiss")
            .await
            .outcome
            .unwrap();

        let data = d.shared.cfg.data_dir.clone();
        broscribe_integrations::upcoming::set_event_policy(
            &data,
            &event_id,
            broscribe_core::calendar::EventRecordingPolicy::Never,
            true,
        )
        .unwrap();
        d.shared
            .remind_calendar(notice("calendar-reminder-n"), None, reminder(valid));
        let never = answer("calendar-reminder-n", "record").await.outcome;
        assert_eq!(never.unwrap_err().code, "event_not_recorded");
        assert!(!d.shared.is_recording());
        broscribe_integrations::upcoming::set_event_policy(
            &data,
            &event_id,
            broscribe_core::calendar::EventRecordingPolicy::Ask,
            true,
        )
        .unwrap();

        // Cancelled (gone from the cache) or moved: nothing starts.
        let current = std::mem::take(&mut *lock(&calendar.0));
        d.shared
            .remind_calendar(notice("calendar-reminder-x"), None, reminder(valid));
        let cancelled = answer("calendar-reminder-x", "record").await.outcome;
        assert_eq!(cancelled.unwrap_err().code, "event_changed");
        let mut moved = current[0].clone();
        moved.start += chrono::TimeDelta::minutes(30);
        *lock(&calendar.0) = vec![moved];
        d.shared
            .remind_calendar(notice("calendar-reminder-y"), None, reminder(valid));
        let rescheduled = answer("calendar-reminder-y", "record").await.outcome;
        assert_eq!(rescheduled.unwrap_err().code, "event_changed");
        assert!(!d.shared.is_recording());
        *lock(&calendar.0) = current;

        d.shared
            .remind_calendar(notice("calendar-reminder-h"), None, reminder(valid));
        let mut stale_reminder = reminder(valid);
        stale_reminder.title = Some("Stale sync".into());
        d.shared
            .remind_calendar(notice("calendar-reminder-f"), None, stale_reminder);
        answer("calendar-reminder-f", "record")
            .await
            .outcome
            .unwrap();
        let recording = d.state().recording.expect("Record started the recording");
        assert_eq!(recording.title.as_deref(), Some("Synthetic sync"));
        // The recording withdrew the other reminder at once.
        assert!(pending().is_empty(), "{:?}", pending());
        d.shared
            .remind_calendar(notice("calendar-reminder-g"), None, reminder(valid));
        let busy = answer("calendar-reminder-g", "record").await.outcome;
        assert_eq!(busy.unwrap_err().code, IpcError::RECORDING_ACTIVE);
        assert_eq!(
            d.state().recording.map(|r| r.session_id),
            Some(recording.session_id)
        );
        d.finish().await;
    }

    #[tokio::test]
    async fn record_auto_start_failure_is_notified_not_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(
            tmp.path(),
            Arc::new(Engine {
                fail: true,
                ..Default::default()
            }),
        );
        let mut events = d.subscribe();
        d.auto_record(detected(), AutoStart::Detected).await;
        let notice = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(Event::Notification(n)) = events.next().await {
                    break n;
                }
            }
        })
        .await
        .unwrap();
        assert!(notice.id.starts_with("autorecord-failed-"));
        assert!(
            notice
                .body
                .starts_with("A Zoom call was found, but BroScribe Agent couldn't record it.")
        );
        assert!(notice.actions.is_empty() && notice.meeting_id.is_none());
        assert!(!d.shared.is_recording());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_ask_answer_waits_out_permission_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let (answer, request) = stall_permission_prompt(&d);
        until("permission prompt admission", || {
            d.shared.checking_audio.load(Ordering::Acquire)
        })
        .await;
        let ask = d.ask_to_record_if_asking(detected()).unwrap();
        let outcome = d
            .handle(Request::new(Call::NotificationAction {
                notification_id: ask,
                action: "record".into(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(outcome["waiting"], true);
        tokio::time::sleep(AUTO_RECORD_RETRY * 2).await;
        assert!(!d.shared.is_recording(), "start admitted during prompt");
        answer.send(()).unwrap();
        assert!(request.await.unwrap().outcome.is_ok());
        until("answered start admission", || d.shared.is_recording()).await;
        assert_eq!(lock(&engine.started).len(), 1);
        assert!(d.state().pending_notifications.is_empty());
        d.finish().await;
    }

    #[tokio::test]
    async fn record_manual_start_is_remote_until_the_final_job_settles_it() {
        use broscribe_platform::{DeviceTransport, MicUser, devices::FakeDeviceInfo};
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let on_mic = |bundle: &str| MicUser {
            pid: 8,
            bundle_id: Some(bundle.into()),
            responsible_pid: Some(7),
            responsible_bundle_id: Some(bundle.into()),
        };
        let detector = |users: Vec<MicUser>| {
            broscribe_detect::Detector::new(
                broscribe_detect::DetectRules::builtin().unwrap(),
                Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(users)),
                Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
                Box::new(broscribe_detect::FakeClock::default()),
            )
        };
        // The admitted setup and the in-person alternative offered.
        let start = |params: RecordStartParams| {
            let d = d.clone();
            let engine = engine.clone();
            async move {
                d.handle(Request::new(Call::RecordStart(params)))
                    .await
                    .outcome
                    .unwrap();
                let started = lock(&engine.started);
                let cfg = started.last().unwrap();
                (cfg.setup.clone().unwrap(), cfg.in_person_setup.clone())
            }
        };
        let stop = || {
            let d = d.clone();
            async move {
                d.handle(stop_active(&d)).await.outcome.unwrap();
            }
        };
        let remote = |setup: &str| (setup.to_owned(), None);
        let unsettled = |setup: &str| (setup.to_owned(), Some("in_person".to_owned()));
        // Manual start, no meeting app on the mic: classified as remote; the
        // final job may settle on in person.
        d.set_detector(detector(Vec::new()));
        assert_eq!(start(Default::default()).await, unsettled("speakers_mic"));
        // Started before joining: the app takes the mic later, and that is
        // recorded as evidence once.
        d.set_detector(detector(vec![on_mic("us.zoom.xos")]));
        crate::detection::poll(&d.shared).unwrap();
        crate::detection::poll(&d.shared).unwrap();
        let session = d.state().recording.unwrap().session_id;
        assert_eq!(*lock(&engine.app_seen), [session]);
        stop().await;
        // Teams with detection policy off still holds the mic: remote.
        let mut teams = detector(vec![on_mic("com.microsoft.teams2")]);
        let events = teams.set_policies(
            [("teams".to_owned(), broscribe_detect::Policy::Off)].into(),
            None,
            false,
        );
        assert!(events.is_empty());
        teams.poll().unwrap();
        assert_eq!(teams.state("teams"), broscribe_detect::DetectState::Idle);
        d.set_detector(teams);
        assert_eq!(start(Default::default()).await, remote("speakers_mic"));
        stop().await;
        // A detected app start is remote.
        d.set_detector(detector(Vec::new()));
        assert_eq!(start(detected()).await, remote("speakers_mic"));
        stop().await;
        // A headphones pair: remote headphones, in person still possible.
        let mut headphones = FakeDeviceInfo::device("out", DeviceTransport::BuiltIn, false, true);
        headphones.output_data_source = Some("Headphones".into());
        d.set_setup_devices(
            Arc::new(FakeDeviceInfo::new(vec![
                FakeDeviceInfo::device("mic", DeviceTransport::BuiltIn, true, false),
                headphones,
            ])),
            Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000)),
        );
        assert_eq!(start(Default::default()).await, unsettled("headphones"));
        stop().await;
        // An explicit setup always wins.
        let explicit = RecordStartParams {
            setup: Some("in_person".into()),
            ..Default::default()
        };
        assert_eq!(start(explicit).await, remote("in_person"));
        stop().await;
        // Without a detector nothing is observable later: remote.
        *lock(&d.shared.detector) = None;
        assert_eq!(start(Default::default()).await, remote("headphones"));
        stop().await;
        // Only the one unsettled session was ever marked.
        assert_eq!(lock(&engine.app_seen).len(), 1);
        d.finish().await;
    }

    #[tokio::test]
    async fn record_meeting_app_evidence_failure_is_warned_once_per_session() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine {
            fail_mark: true,
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine.clone());
        let idle = || {
            broscribe_detect::Detector::new(
                broscribe_detect::DetectRules::builtin().unwrap(),
                Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(
                    Vec::new(),
                )),
                Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
                Box::new(broscribe_detect::FakeClock::default()),
            )
        };
        let evidence = || {
            lock(&d.shared.session)
                .as_ref()
                .map(|a| (a.awaiting_remote_evidence, a.evidence_warned))
        };
        for _ in 0..2 {
            // A manual start with no meeting app on the mic awaits evidence.
            d.set_detector(idle());
            d.handle(Request::new(Call::RecordStart(Default::default())))
                .await
                .outcome
                .unwrap();
            assert_eq!(evidence(), Some((true, false)));
            // The app joins; every poll retries, the first failure warns.
            d.set_detector(zoom_in_meeting());
            for _ in 0..3 {
                crate::detection::poll(&d.shared).unwrap();
                assert_eq!(evidence(), Some((true, true)));
            }
            d.handle(stop_active(&d)).await.outcome.unwrap();
        }
        // Each session retried on every poll, and the next one warned anew.
        assert_eq!(lock(&engine.app_seen).len(), 6);
        d.finish().await;
    }

    #[test]
    fn recovery_keeps_an_existing_failed_final_job() {
        let tmp = tempfile::tempdir().unwrap();
        let library = tmp.path().join("library");
        let lib = Library::open(&library).unwrap();
        let probe = broscribe_platform::fakes::FakeProcessProbe::new(std::process::id());
        let session = "s-20260101-000000-abcd";
        let id = enqueue(&lib, RECORD_FINAL_KIND, session, json!({})).unwrap();
        let queue = Queue::open(&library).unwrap();
        let lease = queue.claim(&lib, &id, &probe).unwrap().unwrap();
        lease.fail(&lib, "synthetic failure").unwrap();
        lease.release(&lib).unwrap();
        let before = queue.get(&id).unwrap();
        assert_eq!((before.state, before.attempts), (JobState::Failed, 1));
        let engine = Arc::new(Engine {
            orphans: Mutex::new(vec![
                StoppedSession {
                    session_id: session.into(),
                    journal_dir: journal(tmp.path(), session),
                },
                StoppedSession {
                    session_id: "s-20260101-000001-abcd".into(),
                    journal_dir: journal(tmp.path(), "s-20260101-000001-abcd"),
                },
            ]),
            ..Default::default()
        });
        let _d = daemon(tmp.path(), engine);
        let after = queue.get(&id).unwrap();
        assert_eq!(after, before, "recovery reset the failed job");
        let missing = queue
            .get(&JobId::for_key(RECORD_FINAL_KIND, "s-20260101-000001-abcd"))
            .unwrap();
        assert_eq!(missing.state, JobState::Queued);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crash_recovery_only_touches_the_originating_library() {
        use broscribe_platform::fakes::{
            FakeCapture, FakeMicCapture, FakeProcessProbe, FakeSystemInfo,
        };
        use broscribe_platform::priority::FakeProcessPriority;

        let tmp = tempfile::tempdir().unwrap();
        let original = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&original).await;
        let root = original.shared.cfg.journal_root();
        let path = root.join(&session).join(journal::MANIFEST_FILE);
        let before = std::fs::read(&path).unwrap();
        let legacy = "s-20260101-000001-abcd";
        let legacy = journal::JournalWriter::create(
            &root,
            legacy,
            journal::SessionMeta::default(),
            5.0,
            std::process::id(),
        )
        .unwrap()
        .dir()
        .to_owned();
        let legacy_path = legacy.join(journal::MANIFEST_FILE);
        let legacy_before = std::fs::read(&legacy_path).unwrap();
        let mut config = original.shared.cfg.clone();
        drop(original); // No graceful stop or final job.
        let library_a = config.library.clone();
        config.library = tmp.path().join("other-library");
        let restart = |cfg: DaemonConfig| {
            let lease = broscribe_core::maintenance::ModeLease::acquire(
                &cfg.data_dir,
                broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
            )
            .unwrap();
            let d = Daemon::new(
                cfg,
                Arc::new(broscribe_capture::Recorder::new(
                    Arc::new(FakeMicCapture::new(16_000)),
                    Arc::new(FakeCapture::new(16_000, Vec::new())),
                    Arc::new(FakeSystemInfo::default()),
                    Arc::new(FakeProcessPriority::default()),
                )),
                Arc::new(FakeProcessProbe::new(std::process::id())),
                Arc::new(lease),
            )
            .unwrap();
            d.finish_startup();
            d
        };
        let other = restart(config.clone());
        assert!(
            Queue::open(other.shared.lib.root())
                .unwrap()
                .jobs()
                .unwrap()
                .is_empty()
        );
        assert!(other.state().stopped.is_empty());
        let issues = other.state().journal_issues;
        assert!(
            issues.iter().any(|i| i.session_id == session
                && i.code == journal::LIBRARY_MISMATCH
                && !i.corrupt)
        );
        assert!(
            issues
                .iter()
                .any(|i| i.code == journal::LIBRARY_UNKNOWN && !i.corrupt)
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_before);
        other.finish().await;
        drop(other);

        config.library = library_a;
        let original = restart(config);
        let jobs = Queue::open(original.shared.lib.root())
            .unwrap()
            .jobs()
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].key, session);
        assert_eq!(
            journal::load_manifest(path.parent().unwrap())
                .unwrap()
                .state,
            journal::SessionState::Stopped
        );
        assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_before);
        original.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_stop_holds_capture_admission_until_capture_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let (release, gate) = std::sync::mpsc::channel();
        let engine = Arc::new(Engine {
            stop_gate: Mutex::new(Some(gate)),
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine.clone());
        d.handle(Request::new(
            Call::RecordStart(RecordStartParams::default()),
        ))
        .await
        .outcome
        .unwrap();
        let stop = tokio::spawn({
            let d = d.clone();
            async move { d.handle(stop_active(&d)).await }
        });
        until("the stop to take the session", || !d.shared.is_recording()).await;
        // Platform capture is still stopping: every capture is refused.
        for call in [
            Call::audio_check(0.1),
            Call::CaptureSample {
                session: broscribe_ipc::RequestId::random().to_string(),
                seconds: 0.1,
                purpose: "enrollment".into(),
            },
            Call::RecordStart(RecordStartParams::default()),
        ] {
            let outcome = d.handle(Request::new(call)).await.outcome;
            assert_eq!(outcome.unwrap_err().code, "busy");
        }
        release.send(()).unwrap();
        assert!(stop.await.unwrap().outcome.is_ok());
        assert!(!d.shared.checking_audio.load(Ordering::Acquire));
        d.handle(Request::new(
            Call::RecordStart(RecordStartParams::default()),
        ))
        .await
        .outcome
        .unwrap();
        assert_eq!(lock(&engine.started).len(), 2);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_language_reaches_the_live_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        d.handle(Request::new(Call::RecordStart(RecordStartParams {
            language: Some("en".into()),
            ..Default::default()
        })))
        .await
        .outcome
        .unwrap();
        d.handle(Request::new(Call::RecordLanguage {
            session_id: current(&d),
            language: "pt".into(),
        }))
        .await
        .outcome
        .unwrap();
        let queue = Arc::clone(&lock(&d.shared.session).as_ref().unwrap().live_queue);
        assert_eq!(
            queue.languages_after(0),
            [(0, "en".to_owned()), (0, "pt".to_owned())]
        );
        d.finish().await;
    }

    /// Returns once an event `sub` delivered is `want` (one already in
    /// `seen` included); every event read meanwhile goes to `seen`.
    async fn wait_for(
        sub: &mut Subscriber,
        seen: &mut Vec<Event>,
        what: &str,
        want: impl Fn(&Event) -> bool,
    ) {
        if seen.iter().any(&want) {
            return;
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = sub.next().await.expect("the event stream is open");
                let found = want(&event);
                seen.push(event);
                if found {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}: {seen:?}"));
    }

    /// A stopped recording's live supervisors are never joined before the
    /// next recording starts, so they may still publish while it runs: its
    /// ASR worker's buffered output and its identity companion's final
    /// `idle`. Those events name the stopped recording (never the running
    /// one), its late preview state never replaces the running one's, and
    /// the running recording's own transcript, identity and `idle` still
    /// arrive. Each old worker forks a helper holding its output before it
    /// reports `ready`; the helper writes the late lines only once the test
    /// creates its gate file (with an abort gate on drop), so the late output
    /// deterministically arrives after the next recording runs, and any
    /// earlier failure writes the abort gates and lets the helpers exit.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_late_live_output_of_a_stopped_recording_names_it_never_the_next() {
        use broscribe_ipc::live::{LiveIdentityStatus, SpeakersEvent};
        use broscribe_ipc::{LiveEvent, LiveSegment, LiveSpeaker, Track};
        struct AbortGates(PathBuf);
        impl Drop for AbortGates {
            fn drop(&mut self) {
                for mode in ["live", "live-speakers"] {
                    let _ = std::fs::write(self.0.join(format!("{mode}.abort")), b"");
                }
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let gates = tmp.path().join("gates");
        std::fs::create_dir_all(&gates).unwrap();
        let _abort_on_drop = AbortGates(gates.clone());
        let ready = |model: &str| {
            LiveEvent::Ready {
                model: model.into(),
            }
            .to_line()
            .unwrap()
        };
        let segment = |text: &str| {
            LiveEvent::Segment(LiveSegment {
                track: Track::Mic,
                start_s: 0.0,
                end_s: 1.0,
                text: text.into(),
                speaker: LiveSpeaker::Me,
                words: Vec::new(),
            })
            .to_line()
            .unwrap()
        };
        let speakers_ready = SpeakersEvent::Ready {
            epoch: 1,
            diarizer: "synthetic".into(),
            embedder: "synthetic".into(),
        }
        .to_line()
        .unwrap();
        let live_ready = ready("synthetic");
        let live_late_ready = ready("stale");
        let live_late_segment = segment("late from the stopped recording");
        let live_own_segment = segment("from the running recording");
        let worker = crate::live::test_support::TimingWorker::new().command(&[
            "late-gate",
            gates.to_str().unwrap(),
            &live_ready,
            &live_late_ready,
            &live_late_segment,
            &live_own_segment,
            &speakers_ready,
        ]);
        let d = daemon_with_worker(tmp.path(), Arc::new(Engine::default()), worker);
        let mut sub = d.subscribe();
        let mut seen = Vec::new();
        // Named through the start seam: the two recordings always differ.
        let start = |id: &str| {
            *lock(&d.shared.next_session_id) = Some(id.to_owned());
            Request::new(Call::RecordStart(RecordStartParams::default()))
        };
        d.handle(start("s-20261117-100000-000a"))
            .await
            .outcome
            .unwrap();
        let a = current(&d);
        assert_eq!(a, "s-20261117-100000-000a");
        let ready_model = |model: &'static str| PreviewState::Ready {
            model: model.into(),
        };
        wait_for(&mut sub, &mut seen, "the old preview ready", |e| {
            matches!(e, Event::Preview { session_id, preview }
                if *session_id == a && *preview == ready_model("synthetic"))
        })
        .await;
        wait_for(&mut sub, &mut seen, "the old identity ready", |e| {
            matches!(e, Event::LiveIdentity { session_id, identity }
                if *session_id == a && identity.status == LiveIdentityStatus::Ready)
        })
        .await;

        // Stop the old recording and start the next while the old
        // supervisors still wait on their workers' output.
        d.handle(stop_active(&d)).await.outcome.unwrap();
        assert_eq!(d.state().preview, PreviewState::Off);
        d.handle(start("s-20261117-100000-000b"))
            .await
            .outcome
            .unwrap();
        let b = current(&d);
        assert_eq!(b, "s-20261117-100000-000b");
        wait_for(&mut sub, &mut seen, "the running preview ready", |e| {
            matches!(e, Event::Preview { session_id, preview }
                if *session_id == b && *preview == ready_model("synthetic"))
        })
        .await;
        wait_for(&mut sub, &mut seen, "the running transcript", |e| {
            matches!(e, Event::LiveTranscript { session_id, segment }
                if *session_id == b && segment.text == "from the running recording")
        })
        .await;
        wait_for(&mut sub, &mut seen, "the running identity ready", |e| {
            matches!(e, Event::LiveIdentity { session_id, identity }
                if *session_id == b && identity.status == LiveIdentityStatus::Ready)
        })
        .await;

        // Release the old workers' late output.
        for mode in ["live", "live-speakers"] {
            std::fs::write(gates.join(format!("{mode}.go")), b"go\n").unwrap();
        }
        // The old reader handles its late `ready` before this segment.
        wait_for(&mut sub, &mut seen, "the late transcript", |e| {
            matches!(e, Event::LiveTranscript { segment, .. }
                if segment.text == "late from the stopped recording")
        })
        .await;
        wait_for(&mut sub, &mut seen, "the old identity's final idle", |e| {
            matches!(e, Event::LiveIdentity { session_id, identity }
                if *session_id == a && identity.status == LiveIdentityStatus::Idle)
        })
        .await;
        for event in &seen {
            match event {
                Event::LiveTranscript {
                    session_id,
                    segment,
                } => assert_eq!(
                    *session_id == a,
                    segment.text == "late from the stopped recording",
                    "{event:?}"
                ),
                Event::LiveTurn(turn) => assert_eq!(
                    turn.session_id == a,
                    turn.text == "late from the stopped recording",
                    "{event:?}"
                ),
                Event::LiveIdentity {
                    session_id,
                    identity,
                } if *session_id == b => {
                    assert_ne!(identity.status, LiveIdentityStatus::Idle, "{event:?}");
                }
                Event::Preview { preview, .. } => {
                    assert_ne!(*preview, ready_model("stale"), "{event:?}");
                }
                _ => {}
            }
        }
        // The old worker's late `ready` never became the running preview.
        let state = d.state();
        assert_eq!(state.recording.map(|r| r.session_id), Some(b.clone()));
        assert_eq!(state.preview, ready_model("synthetic"));

        // The running recording's own final `idle` is still delivered.
        d.handle(stop_active(&d)).await.outcome.unwrap();
        wait_for(
            &mut sub,
            &mut seen,
            "the running identity's final idle",
            |e| {
                matches!(e, Event::LiveIdentity { session_id, identity }
                if *session_id == b && identity.status == LiveIdentityStatus::Idle)
            },
        )
        .await;
        d.finish().await;
    }

    /// Zoom (recording), Teams (auto) and Discord (ask) all hold the mic.
    fn three_meeting_apps() -> broscribe_detect::Detector {
        let users = ["us.zoom.xos", "com.microsoft.teams2", "com.hnc.Discord"]
            .into_iter()
            .enumerate()
            .map(|(n, bundle)| broscribe_platform::MicUser {
                pid: 10 + n as u32,
                bundle_id: Some(bundle.into()),
                responsible_pid: Some(10 + n as u32),
                responsible_bundle_id: Some(bundle.into()),
            })
            .collect();
        let mut detector = broscribe_detect::Detector::new(
            broscribe_detect::DetectRules::builtin().unwrap(),
            Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(users)),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::default()),
        );
        // Discord defaults to `auto`; ask about it explicitly in this fixture.
        let events = detector.set_policies(
            [("discord".to_owned(), broscribe_detect::Policy::Ask)]
                .into_iter()
                .collect(),
            None,
            false,
        );
        assert!(events.is_empty(), "{events:?}");
        detector.poll().unwrap();
        assert_eq!(
            detector.state("teams"),
            broscribe_detect::DetectState::Active
        );
        assert_eq!(
            detector.state("discord"),
            broscribe_detect::DetectState::Asking
        );
        detector
    }

    /// Meetings detected while another is recorded: once it ends, the auto
    /// one records and the ask one is asked about.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_back_to_back_meeting_records_after_the_first_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        d.set_detector(three_meeting_apps());
        d.auto_record(detected(), AutoStart::Detected).await;
        let app = || d.state().recording.and_then(|r| r.app);
        assert_eq!(app().as_deref(), Some("zoom"));
        assert!(d.state().pending_notifications.is_empty());
        d.handle(stop_active(&d)).await.outcome.unwrap();
        until("the next meeting's recording", || {
            app().as_deref() == Some("teams")
        })
        .await;
        let asks: Vec<_> = d
            .state()
            .pending_notifications
            .into_iter()
            .filter(|n| n.id.starts_with("ask-"))
            .collect();
        assert_eq!(asks.len(), 1, "{asks:?}");
        assert_eq!(asks[0].body, "Discord is using the microphone.");
        assert_eq!(lock(&engine.started).len(), 2);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_bad_settings_fall_back_and_capture_still_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            broscribe_detect::DetectRules::user_path(&data),
            "[[apps]]\nnot_a_field = 1\n",
        )
        .unwrap();
        std::fs::write(Config::path(&data), "library = [unterminated").unwrap();
        assert!(config_or_default(&data).library.is_none());
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        d.start_detection(
            Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(
                Vec::new(),
            )),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::default()),
        )
        .unwrap();
        let status = d
            .handle(Request::new(Call::DetectStatus))
            .await
            .outcome
            .unwrap();
        assert_eq!(status["enabled"], true);
        assert!(status["problem"].is_string(), "{status}");
        assert!(
            status["apps"]
                .as_array()
                .is_some_and(|apps| !apps.is_empty())
        );
        d.handle(Request::new(
            Call::RecordStart(RecordStartParams::default()),
        ))
        .await
        .outcome
        .unwrap();
        d.finish().await;
    }

    fn write_config(tmp: &std::path::Path, text: &str) {
        let data = tmp.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(Config::path(&data), text).unwrap();
    }

    fn ask_bodies(d: &Daemon) -> Vec<String> {
        d.state()
            .pending_notifications
            .into_iter()
            .filter(|n| n.id.starts_with("ask-"))
            .map(|n| n.body)
            .collect()
    }

    /// Teams (`auto`) is detected while Zoom records; the user sets Teams'
    /// policy to `teams` and reloads before Zoom's recording stops. Returns
    /// how many recordings started and the ask prompts shown.
    async fn back_to_back_after_policy_change(teams: &str) -> (usize, Vec<String>) {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        d.set_detector(three_meeting_apps());
        d.auto_record(detected(), AutoStart::Detected).await;
        write_config(
            tmp.path(),
            &format!("[detect.policies]\ndiscord = \"ask\"\nteams = \"{teams}\"\n"),
        );
        d.handle(Request::new(Call::DetectReload))
            .await
            .outcome
            .unwrap();
        assert!(ask_bodies(&d).is_empty(), "prompted while recording");
        d.handle(stop_active(&d)).await.outcome.unwrap();
        if teams == "auto" {
            until("the next meeting's recording", || {
                lock(&engine.started).len() == 2
            })
            .await;
        } else {
            // Any start resume_detections spawned has landed by then.
            tokio::time::sleep(AUTO_RECORD_RETRY * 2).await;
        }
        let outcome = (lock(&engine.started).len(), ask_bodies(&d));
        d.finish().await;
        outcome
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_deferred_meeting_follows_a_policy_changed_to_off() {
        let (started, asks) = back_to_back_after_policy_change("off").await;
        assert_eq!(started, 1, "Teams recorded after its policy became off");
        assert!(
            asks.iter().all(|a| !a.contains("Microsoft Teams")),
            "{asks:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_deferred_meeting_follows_a_policy_changed_to_ask() {
        let (started, asks) = back_to_back_after_policy_change("ask").await;
        assert_eq!(started, 1, "Teams recorded after its policy became ask");
        let teams: Vec<_> = asks
            .iter()
            .filter(|a| a.contains("Microsoft Teams"))
            .collect();
        assert_eq!(teams.len(), 1, "{asks:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_deferred_meeting_with_unchanged_auto_policy_still_records() {
        let (started, asks) = back_to_back_after_policy_change("auto").await;
        assert_eq!(started, 2);
        assert!(
            asks.iter().all(|a| !a.contains("Microsoft Teams")),
            "{asks:?}"
        );
    }

    /// Settings that do not load never weaken the user's policies: broken
    /// rules keep the valid overrides, an invalid override is skipped alone,
    /// an unreadable config caps every app at `ask`.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_broken_detection_settings_never_weaken_user_policies() {
        let zoom_on_mic = || {
            Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
                broscribe_platform::MicUser {
                    pid: 7,
                    bundle_id: Some("us.zoom.xos".into()),
                    responsible_pid: Some(7),
                    responsible_bundle_id: Some("us.zoom.xos".into()),
                },
            ]))
        };
        for (detect_toml, config, want_ask, problems) in [
            (
                Some("[[apps]]\nnot_a_field = 1\n"),
                "[detect.policies]\nzoom = \"off\"\n",
                false,
                &["detect.toml"][..],
            ),
            (
                None,
                "[detect.policies]\nzoom = \"off\"\nteams = \"sometimes\"\n",
                false,
                &["\"teams\""][..],
            ),
            (
                None,
                "library = [unterminated",
                true,
                &["capped at ask"][..],
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::default());
            let d = daemon(tmp.path(), engine.clone());
            write_config(tmp.path(), config);
            if let Some(rules) = detect_toml {
                std::fs::write(
                    broscribe_detect::DetectRules::user_path(&tmp.path().join("data")),
                    rules,
                )
                .unwrap();
            }
            d.start_detection(
                zoom_on_mic(),
                Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
                Box::new(broscribe_detect::FakeClock::default()),
            )
            .unwrap();
            let events = crate::detection::poll(&d.shared).unwrap().unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, broscribe_detect::DetectEvent::MeetingDetected { .. })),
                "{config}: {events:?}"
            );
            let asked = events
                .iter()
                .any(|e| matches!(e, broscribe_detect::DetectEvent::AskUser { app_id, .. } if app_id == "zoom"));
            assert_eq!(asked, want_ask, "{config}: {events:?}");
            let status = d
                .handle(Request::new(Call::DetectStatus))
                .await
                .outcome
                .unwrap();
            let problem = status["problem"].as_str().unwrap_or_default();
            for want in problems {
                assert!(problem.contains(want), "{problem}");
            }
            assert!(lock(&engine.started).is_empty());
        }
    }

    /// A recording stopped by the user or by a capture failure covered the
    /// meeting detected meanwhile: nothing restarts it.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_stop_never_restarts_the_meeting_it_covered() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let zoom = || {
            lock(&d.shared.detector)
                .as_ref()
                .map(|det| det.state("zoom"))
        };
        // Started by hand while Zoom was detected, then stopped by the user.
        d.set_detector(zoom_in_meeting());
        d.handle(Request::new(
            Call::RecordStart(RecordStartParams::default()),
        ))
        .await
        .outcome
        .unwrap();
        d.handle(stop_active(&d)).await.outcome.unwrap();
        tokio::time::sleep(AUTO_RECORD_RETRY * 2).await;
        assert!(!d.shared.is_recording());
        assert_eq!(lock(&engine.started).len(), 1);
        assert_eq!(zoom(), Some(broscribe_detect::DetectState::Ignored));
        // Zoom's own recording stopped by the capture itself.
        d.set_detector(zoom_in_meeting());
        d.auto_record(detected(), AutoStart::Detected).await;
        let session = d.state().recording.unwrap().session_id;
        stop_recording(Arc::clone(&d.shared), Some(session))
            .await
            .unwrap();
        tokio::time::sleep(AUTO_RECORD_RETRY * 2).await;
        assert!(!d.shared.is_recording());
        assert_eq!(lock(&engine.started).len(), 2);
        assert_eq!(zoom(), Some(broscribe_detect::DetectState::Ignored));
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_language_tags_fit_a_live_language_frame() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let too_long = format!("en{}", "-abcdefgh".repeat(7));
        assert_eq!(too_long.len(), broscribe_ipc::live::MAX_LANGUAGE_BYTES + 1);
        for bad in ["", "e", "english", "en_US", "en-", too_long.as_str()] {
            let start = d
                .handle(Request::new(Call::RecordStart(RecordStartParams {
                    language: Some(bad.into()),
                    ..Default::default()
                })))
                .await
                .outcome;
            assert_eq!(start.unwrap_err().code, "invalid_input", "{bad:?}");
        }
        // An invalid default is ignored; the recording starts without it.
        write_config(tmp.path(), &format!("default_language = \"{too_long}\"\n"));
        d.handle(Request::new(
            Call::RecordStart(RecordStartParams::default()),
        ))
        .await
        .outcome
        .unwrap();
        let queue = Arc::clone(&lock(&d.shared.session).as_ref().unwrap().live_queue);
        assert!(queue.languages_after(0).is_empty());
        for bad in ["english", too_long.as_str()] {
            let set = d
                .handle(Request::new(Call::RecordLanguage {
                    session_id: current(&d),
                    language: bad.into(),
                }))
                .await
                .outcome;
            assert_eq!(set.unwrap_err().code, "invalid_input", "{bad:?}");
        }
        d.handle(Request::new(Call::RecordLanguage {
            session_id: current(&d),
            language: "zh-Hant-TW".into(),
        }))
        .await
        .outcome
        .unwrap();
        assert_eq!(queue.languages_after(0), [(0, "zh-Hant-TW".to_owned())]);
        d.finish().await;
    }

    /// `auto` at start overrides a configured default language, and as a
    /// session language switches the running recording back to detection.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_auto_language_overrides_the_default_at_start_and_mid_session() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        write_config(tmp.path(), "default_language = \"pt-BR\"\n");
        let started = d
            .handle(Request::new(Call::RecordStart(RecordStartParams {
                language: Some("Auto".into()),
                ..Default::default()
            })))
            .await
            .outcome;
        assert!(started.is_ok(), "{started:?}");
        assert_eq!(
            lock(&engine.started)[0].language.as_deref(),
            Some(AUTO_LANGUAGE)
        );
        let queue = Arc::clone(&lock(&d.shared.session).as_ref().unwrap().live_queue);
        assert_eq!(queue.languages_after(0), [(0, AUTO_LANGUAGE.to_owned())]);
        d.handle(Request::new(Call::RecordLanguage {
            session_id: current(&d),
            language: "fr".into(),
        }))
        .await
        .outcome
        .unwrap();
        let reply = d
            .handle(Request::new(Call::RecordLanguage {
                session_id: current(&d),
                language: " AUTO ".into(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(reply["language"], AUTO_LANGUAGE);
        assert_eq!(
            queue.languages_after(1),
            [(0, "fr".to_owned()), (0, AUTO_LANGUAGE.to_owned())]
        );
        d.finish().await;

        // Without an override the configured default still applies.
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        write_config(tmp.path(), "default_language = \"pt-BR\"\n");
        d.handle(Request::new(
            Call::RecordStart(RecordStartParams::default()),
        ))
        .await
        .outcome
        .unwrap();
        assert_eq!(lock(&engine.started)[0].language.as_deref(), Some("pt-BR"));
        d.finish().await;
    }

    /// A synthetic journal a crash left `recording`, owned by this (live)
    /// process: at a restart its PID says nothing, as PIDs are reused.
    fn journal(tmp: &std::path::Path, session: &str) -> PathBuf {
        let lib = Library::open(tmp.join("library")).unwrap();
        create_journal(
            &tmp.join("data/journal"),
            session,
            lib.root().canonicalize().unwrap(),
        )
        .unwrap()
        .dir()
        .to_owned()
    }

    async fn start(d: &Daemon) -> String {
        d.handle(Request::new(
            Call::RecordStart(RecordStartParams::default()),
        ))
        .await
        .outcome
        .unwrap();
        d.state().recording.unwrap().session_id
    }

    fn participant(session: &str, person: &str, action: ParticipantAction) -> Request {
        Request::new(Call::RecordParticipant {
            session_id: session.into(),
            request_id: broscribe_ipc::RequestId::random(),
            person_ref: person.into(),
            action,
        })
    }

    fn final_jobs(tmp: &std::path::Path) -> usize {
        Queue::open(tmp.join("library"))
            .unwrap()
            .list(RECORD_FINAL_KIND)
            .unwrap()
            .len()
    }

    #[tokio::test]
    async fn damaged_cleanup_list_does_not_discard_stop_and_save() {
        use broscribe_core::activity::{UNREADABLE_CLEANUP_LIST_ROW, snapshot};
        use broscribe_core::cleanup::PENDING_FILE;

        let tmp = tempfile::tempdir().unwrap();
        let d = fake_recording_daemon(tmp.path());
        let session = start(&d).await;
        let list = d.shared.lib.root().join(PENDING_FILE);
        std::fs::write(&list, b"{").unwrap();

        let out = d.handle(stop_active(&d)).await.outcome.unwrap();
        let job = JobId::for_key(RECORD_FINAL_KIND, &session);
        assert_eq!(out, json!({ "session_id": session, "job_id": job }));
        assert_eq!(final_jobs(tmp.path()), 1);
        let activity = || snapshot(&d.shared.lib, d.shared.probe.as_ref(), schema::now()).unwrap();
        let items = activity().items;
        assert!(items.iter().any(|item| item.id == job.as_str()));
        assert!(
            items
                .iter()
                .any(|item| item.id == UNREADABLE_CLEANUP_LIST_ROW)
        );

        std::fs::write(&list, b"[]").unwrap();
        maintain_lifecycle(&d.shared);
        assert!(
            activity()
                .items
                .iter()
                .all(|item| item.id != UNREADABLE_CLEANUP_LIST_ROW)
        );
        assert_eq!(final_jobs(tmp.path()), 1);
        let stopped = d.state().stopped;
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].session_id, session);
        assert!(stopped[0].state.is_pending_save());
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_participant_creates_a_name_only_person_and_shows_it_confirmed() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let session = start(&d).await;
        let req = participant(&session, "  Quinn Example ", ParticipantAction::Confirm);
        let first = d.handle(req.clone()).await;
        let out = first.outcome.clone().unwrap();
        assert_eq!(out["status"], "confirmed");
        assert_eq!(out["created"], true);
        // A duplicate request (same id) returns the first outcome, creating nothing more.
        assert_eq!(d.handle(req).await, first);
        let people = d.shared.lib.list_people().unwrap();
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].name, "Quinn Example");
        assert_eq!(out["person_id"], json!(people[0].id));
        assert!(
            d.shared
                .lib
                .load_voiceprints(&people[0].id)
                .unwrap()
                .embeddings
                .is_empty(),
            "attendance never enrolls a voice"
        );
        let recording = d.state().recording.unwrap();
        assert_eq!(recording.participants, [people[0].id.to_string()]);
        // Confirming the same name again finds that person.
        let again = d
            .handle(participant(
                &session,
                "quinn example",
                ParticipantAction::Confirm,
            ))
            .await
            .outcome
            .unwrap();
        assert_eq!(again["created"], false);
        // Removing never creates; an unknown e-mail or ID is not a name.
        for (reference, action) in [
            ("Nobody Example", ParticipantAction::Remove),
            ("nobody@example.invalid", ParticipantAction::Confirm),
            ("p-0000ff", ParticipantAction::Confirm),
        ] {
            let err = d
                .handle(participant(&session, reference, action))
                .await
                .outcome
                .unwrap_err();
            assert_eq!(err.code, "not_found", "{reference}");
        }
        assert_eq!(d.shared.lib.list_people().unwrap().len(), 1);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_participant_refuses_stale_and_ambiguous_without_creating() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let session = start(&d).await;
        let err = d
            .handle(participant(
                "s-20200101-000000-dead",
                "Riley Example",
                ParticipantAction::Confirm,
            ))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, lifecycle::STALE_SESSION);
        assert!(d.shared.lib.list_people().unwrap().is_empty());
        for name in ["Sam One", "Sam Two"] {
            let mut p = broscribe_core::schema::Person::new(d.shared.lib.new_person_id(), name);
            p.aliases = vec!["Sam".into()];
            d.shared.lib.write(|tx| tx.save_person(&p)).unwrap();
        }
        let err = d
            .handle(participant(&session, "Sam", ParticipantAction::Confirm))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, "invalid_input");
        assert_eq!(d.shared.lib.list_people().unwrap().len(), 2);
        assert!(lock(&engine.participants).is_empty());
        // After stop, the ended session creates nothing either.
        d.handle(stop_active(&d)).await.outcome.unwrap();
        let err = d
            .handle(participant(
                &session,
                "Late Example",
                ParticipantAction::Confirm,
            ))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, lifecycle::STALE_SESSION);
        assert_eq!(d.shared.lib.list_people().unwrap().len(), 2);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_participant_journal_fault_reports_the_partial_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine {
            fail_participant: true,
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine.clone());
        let session = start(&d).await;
        let out = d
            .handle(participant(
                &session,
                "Avery Example",
                ParticipantAction::Confirm,
            ))
            .await
            .outcome
            .unwrap();
        assert_eq!(out["status"], "partial");
        assert_eq!(out["attendance"], false);
        let people = d.shared.lib.list_people().unwrap();
        assert_eq!(people.len(), 1, "the created person is kept");
        assert_eq!(out["person_id"], json!(people[0].id));
        assert!(d.state().recording.unwrap().participants.is_empty());
        // An existing person whose journal write fails is a plain error.
        let err = d
            .handle(participant(
                &session,
                "Avery Example",
                ParticipantAction::Confirm,
            ))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, "io");
        d.finish().await;
    }

    /// Stop waits for an attendance write in flight (library → session
    /// order), so the journal holds it before the session ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_stop_waits_for_an_attendance_write_in_flight() {
        let tmp = tempfile::tempdir().unwrap();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let engine = Arc::new(Engine {
            participant_gate: Mutex::new(Some((entered_tx, release_rx))),
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine.clone());
        let session = start(&d).await;
        let confirm = tokio::spawn({
            let d = d.clone();
            let req = participant(&session, "Morgan Example", ParticipantAction::Confirm);
            async move { d.handle(req).await }
        });
        tokio::task::spawn_blocking(move || entered.recv().unwrap())
            .await
            .unwrap();
        let stop = tokio::spawn({
            let d = d.clone();
            async move { d.handle(stop_active(&d)).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!stop.is_finished(), "stop ended the session mid-write");
        release.send(()).unwrap();
        assert_eq!(
            confirm.await.unwrap().outcome.unwrap()["status"],
            "confirmed"
        );
        stop.await.unwrap().outcome.unwrap();
        assert_eq!(lock(&engine.participants).len(), 1);
        assert_eq!(final_jobs(tmp.path()), 1);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_tags_reach_the_snapshot_and_refuse_another_session() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        let out = d
            .handle(Request::new(Call::RecordTag {
                tags: vec!["+alpha".into(), "+-literal".into()],
                session_id: session.clone(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(out["tags"], json!(["alpha", "-literal"]));
        assert_eq!(d.state().recording.unwrap().tags, ["alpha", "-literal"]);
        let err = d
            .handle(Request::new(Call::RecordTag {
                tags: vec!["beta".into()],
                session_id: "s-20200101-000000-dead".into(),
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, lifecycle::STALE_SESSION);
        assert_eq!(d.state().recording.unwrap().tags, ["alpha", "-literal"]);
        d.finish().await;
    }

    /// UI01: a command meant for an earlier recording A (a panel or menu
    /// still showing it, a CLI that resolved it before A ended) never acts on
    /// the newer recording B: each is `stale_session` and B is untouched.
    #[tokio::test]
    async fn recording_marks_are_published_after_the_journal_accepts_them() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session_id = start(&d).await;
        let sub = d.subscribe();
        let note = Request::new(Call::RecordNote {
            session_id: session_id.clone(),
            text: "Synthetic journal note".into(),
        });
        d.handle(note.clone()).await.outcome.unwrap();
        d.handle(note).await.outcome.unwrap();
        d.handle(Request::new(Call::RecordBookmark {
            session_id: session_id.clone(),
            label: Some("Synthetic bookmark".into()),
        }))
        .await
        .outcome
        .unwrap();
        let status = d
            .handle(Request::new(Call::RecordStatus))
            .await
            .outcome
            .unwrap();
        let recording: RecordingState =
            serde_json::from_value(status["recording"].clone()).unwrap();
        assert_eq!(recording.session_id, session_id);
        assert!(matches!(recording.marks.as_slice(), [note, mark]
            if note.number == 1 && note.kind == RecordingMarkKind::Note
                && note.text == "Synthetic journal note"
                && mark.number == 2 && mark.kind == RecordingMarkKind::Bookmark
                && mark.text == "Synthetic bookmark" && mark.at_s == note.at_s));
        assert!(
            std::iter::from_fn(|| sub.try_next()).any(|event| matches!(event,
                Event::State(state) if state.recording.as_ref().is_some_and(|r|
                    r.session_id == session_id && r.marks == recording.marks)
            ))
        );
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_stale_session_commands_never_touch_the_next_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        *lock(&d.shared.next_session_id) = Some("s-20261117-100000-000a".into());
        let a = start(&d).await;
        d.handle(stop_active(&d)).await.outcome.unwrap();
        *lock(&d.shared.next_session_id) = Some("s-20261117-100000-000b".into());
        let b = start(&d).await;
        assert_eq!(
            (a.as_str(), b.as_str()),
            ("s-20261117-100000-000a", "s-20261117-100000-000b")
        );
        d.handle(Request::new(Call::RecordTag {
            tags: vec!["+kept".into()],
            session_id: b.clone(),
        }))
        .await
        .outcome
        .unwrap();
        let stale = [
            Call::RecordPause {
                session_id: a.clone(),
            },
            Call::RecordResume {
                session_id: a.clone(),
            },
            Call::RecordLanguage {
                session_id: a.clone(),
                language: "pt".into(),
            },
            Call::RecordBookmark {
                session_id: a.clone(),
                label: None,
            },
            Call::RecordNote {
                session_id: a.clone(),
                text: "synthetic".into(),
            },
            Call::RecordTag {
                tags: vec!["-kept".into()],
                session_id: a.clone(),
            },
            Call::RecordProcessNow {
                session_id: a.clone(),
            },
            Call::RecordStop {
                session_id: a.clone(),
            },
        ];
        for call in stale {
            let method = call.method();
            let err = d.handle(Request::new(call)).await.outcome.unwrap_err();
            assert_eq!(err.code, lifecycle::STALE_SESSION, "{method}");
            let recording = d.state().recording.unwrap();
            assert_eq!(recording.session_id, b, "{method}");
            assert_eq!(recording.status, RecordingStatus::Recording, "{method}");
            assert_eq!(recording.tags, ["kept"], "{method}");
        }
        assert_eq!(final_jobs(tmp.path()), 1, "only A's own stop saved");
        // B's own commands still work.
        d.handle(Request::new(Call::RecordPause {
            session_id: b.clone(),
        }))
        .await
        .outcome
        .unwrap();
        assert_eq!(d.state().recording.unwrap().status, RecordingStatus::Paused);
        d.handle(stop_active(&d)).await.outcome.unwrap();
        assert_eq!(final_jobs(tmp.path()), 2);
        d.finish().await;
    }

    /// RT02: concurrent tag changes reach the journal and the "Process now"
    /// meeting in one order: the meeting ends with exactly the journal's tags.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_concurrent_tag_changes_keep_journal_and_meeting_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        let id = provisional_meeting(&d, &session, &[]);
        let mut tasks = Vec::new();
        for i in 0..24 {
            let d = d.clone();
            let session = session.clone();
            let change = if i % 2 == 0 { "+flip" } else { "-flip" };
            tasks.push(tokio::spawn(async move {
                d.handle(Request::new(Call::RecordTag {
                    tags: vec![change.into()],
                    session_id: session,
                }))
                .await
                .outcome
                .unwrap()
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let journal = d.state().recording.unwrap().tags;
        let meeting = d.shared.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.tags, journal);
        d.finish().await;
    }

    fn title(session: &str, title: &str) -> Request {
        Request::new(Call::RecordTitle {
            session_id: session.into(),
            request_id: broscribe_ipc::RequestId::random(),
            title: title.into(),
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_title_follows_the_session_until_it_is_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        let out = d
            .handle(title(&session, "Live rename"))
            .await
            .outcome
            .unwrap();
        assert_eq!(out["status"], "saved");
        assert_eq!(
            d.state().recording.unwrap().title.as_deref(),
            Some("Live rename")
        );
        let journal = d.shared.cfg.journal_root().join(&session);
        assert_eq!(
            lifecycle::read_session_title(&journal)
                .unwrap()
                .unwrap()
                .title,
            "Live rename"
        );
        d.handle(stop_active(&d)).await.outcome.unwrap();
        let stopped = d.state().stopped;
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].title.as_deref(), Some("Live rename"));
        assert_eq!(stopped[0].state, StoppedRecordingState::Queued { ahead: 0 });
        // Stopped but not saved: still renamable.
        d.handle(title(&session, "After stop"))
            .await
            .outcome
            .unwrap();
        assert_eq!(d.state().stopped[0].title.as_deref(), Some("After stop"));
        let err = d
            .handle(title("s-20200101-000000-dead", "Stale"))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, lifecycle::STALE_SESSION);
        // Saved: routed to the meeting.
        let meeting = saved_meeting(&d, &session);
        let out = d.handle(title(&session, "Too late")).await.outcome.unwrap();
        assert_eq!(out["status"], "already_published");
        assert_eq!(out["meeting_id"], json!(meeting));
        d.finish().await;
    }

    /// Publishes a final meeting for `session`, as its final job would.
    fn saved_meeting(d: &Daemon, session: &str) -> broscribe_core::MeetingId {
        let lib = &d.shared.lib;
        let mut meeting = broscribe_core::schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Recording,
            journal_started_at(d, session),
        );
        meeting.source_id = Some(format!("recording:{session}"));
        meeting.processing.status = schema::ProcessingStatus::Done;
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            let queue = Queue::open(tx.root())?;
            let reservation = queue
                .job_dir(&JobId::for_key(RECORD_FINAL_KIND, session))
                .join(lifecycle::RECORD_MEETING_ID_FILE);
            broscribe_core::fsutil::write_atomic(&reservation, meeting.id.as_str().as_bytes())?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        meeting.id
    }

    fn journal_started_at(d: &Daemon, session: &str) -> DateTime<FixedOffset> {
        journal::load_manifest(&d.shared.cfg.journal_root().join(session))
            .unwrap()
            .started_at
            .fixed_offset()
    }

    fn discard(session: &str) -> Request {
        Request::new(Call::RecordDiscard {
            session_id: session.into(),
            request_id: broscribe_ipc::RequestId::random(),
        })
    }

    /// Discard after "process now": no final job, the provisional job and
    /// the journal go, and the intent is removed last.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_discard_of_the_active_session_after_process_now_saves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        let provisional = d
            .handle(Request::new(Call::RecordProcessNow {
                session_id: current(&d),
            }))
            .await
            .outcome
            .unwrap();
        let out = d.handle(discard(&session)).await.outcome.unwrap();
        assert_eq!(out["status"], "discarded");
        assert!(d.state().recording.is_none(), "capture stopped at once");
        assert_eq!(final_jobs(tmp.path()), 0);
        let root = d.shared.cfg.journal_root();
        until("the discard cleanup and state publication", || {
            !lifecycle::has_discard_intent(&root, &session) && d.state().stopped.is_empty()
        })
        .await;
        assert!(!root.join(&session).exists());
        let queue = Queue::open(tmp.path().join("library")).unwrap();
        let job = JobId::parse(provisional["job_id"].as_str().unwrap()).unwrap();
        assert!(queue.get(&job).is_err());
        assert!(d.state().stopped.is_empty());
        // The session is gone: a late discard is stale.
        let err = d.handle(discard(&session)).await.outcome.unwrap_err();
        assert_eq!(err.code, lifecycle::STALE_SESSION);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn r14_record_discard_reports_the_unreadable_queue_record_until_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        d.handle(stop_active(&d)).await.outcome.unwrap();

        let queue = Queue::open(d.shared.lib.root()).unwrap();
        let id = JobId::for_key(RECORD_FINAL_KIND, &session);
        let path = queue.job_dir(&id).join("job.json");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{").unwrap();

        let root = d.shared.cfg.journal_root();
        lifecycle::write_discard_intent(&root, &session).unwrap();
        mark_discarding(&d.shared, &session, None);
        // Pending on its own unreadable record: not complete, the intent
        // kept, and the stopped entry says why in plain words with the one
        // instruction (the items are in `cleanup list` and Activity).
        assert!(!discard_cleanup(&d.shared, &session).unwrap());
        let state = d.state().stopped.remove(0).state;
        let words = serde_json::to_value(state).unwrap()["inspection_error"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(words.contains("couldn't be read"), "{words}");
        assert!(words.contains(broscribe_core::cleanup::ADVICE), "{words}");
        assert!(!words.contains(".queue"), "{words}");
        assert!(lifecycle::has_discard_intent(&root, &session));

        rebuild_stopped(&d.shared);
        let rebuilt = serde_json::to_value(&d.state().stopped[0].state).unwrap();
        assert_eq!(rebuilt["inspection_error"], words);

        std::fs::write(&path, original).unwrap();
        assert!(discard_cleanup(&d.shared, &session).unwrap());
        assert!(d.state().stopped.is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_discard_of_a_stopped_session_revokes_its_final_job() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        d.handle(stop_active(&d)).await.outcome.unwrap();
        assert_eq!(
            final_jobs(tmp.path()),
            1,
            "an ordinary stop queues exactly once"
        );
        let out = d.handle(discard(&session)).await.outcome.unwrap();
        assert_eq!(out["status"], "discarded");
        let root = d.shared.cfg.journal_root();
        until("the discard cleanup and state publication", || {
            !lifecycle::has_discard_intent(&root, &session) && d.state().stopped.is_empty()
        })
        .await;
        assert_eq!(final_jobs(tmp.path()), 0);
        assert!(!root.join(&session).exists());
        assert!(d.state().stopped.is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn record_discard_after_saving_points_to_the_meeting() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        d.handle(stop_active(&d)).await.outcome.unwrap();
        let meeting = saved_meeting(&d, &session);
        let out = d.handle(discard(&session)).await.outcome.unwrap();
        assert_eq!(out["status"], "already_saved");
        assert_eq!(out["meeting_id"], json!(meeting));
        assert!(!lifecycle::has_discard_intent(
            &d.shared.cfg.journal_root(),
            &session
        ));
        assert!(d.shared.lib.meeting_exists(&meeting).unwrap());
        d.finish().await;
    }

    /// A crash after the intent but before capture closed the journal (still
    /// `recording`, naming a live PID): startup keeps the journal and
    /// exposes the manual retry while the intent still fences publication.
    #[test]
    fn r33_discard_interrupted_by_a_crash_keeps_its_title_for_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000000-abcd";
        let dir = journal(tmp.path(), session);
        let root = tmp.path().join("data/journal");
        let manifest = dir.join(lifecycle::SESSION_MANIFEST);
        let mut recording = journal::load_manifest(&dir).unwrap();
        recording.meta.title = Some("Lunar planning".into());
        std::fs::write(manifest, serde_json::to_vec(&recording).unwrap()).unwrap();
        lifecycle::write_discard_intent(&root, session).unwrap();
        let engine = Arc::new(Engine {
            orphans: Mutex::new(vec![StoppedSession {
                session_id: session.into(),
                journal_dir: dir.clone(),
            }]),
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine);
        assert!(dir.is_dir());
        assert!(lifecycle::has_discard_intent(&root, session));
        let target = broscribe_core::cleanup::Target::Session(session.into());
        let pending = broscribe_core::cleanup::pending_entry(d.shared.lib.root(), &target)
            .unwrap()
            .unwrap();
        assert_eq!(pending.title.as_deref(), Some("Lunar planning"));
        assert_eq!(final_jobs(tmp.path()), 0);
        assert!(discard_cleanup(&d.shared, session).unwrap());
        assert!(!dir.exists());
        assert!(!lifecycle::has_discard_intent(&root, session));
        assert_eq!(final_jobs(tmp.path()), 0);
        assert!(d.state().stopped.is_empty());
    }

    #[test]
    fn r41_retained_discard_stays_fenced_during_recovery() {
        use broscribe_core::cleanup;
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000000-abcd";
        let dir = journal(tmp.path(), session);
        let root = dir.parent().unwrap();
        lifecycle::write_discard_intent(root, session).unwrap();
        let engine = Arc::new(Engine {
            orphans: Mutex::new(vec![StoppedSession {
                session_id: session.into(),
                journal_dir: dir.clone(),
            }]),
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine);
        let lib = &d.shared.lib;
        let store = broscribe_core::ledger::Store::journal(root, lib.root());
        lib.write(|tx| Ok(lifecycle::stores(tx.library(), None, Some(root))))
            .unwrap();
        let ledger = store.file(&broscribe_core::ledger::Owner::Session(session.into()));
        std::fs::rename(ledger, tmp.path().join("set-aside-ledger")).unwrap();
        assert_eq!(final_jobs(tmp.path()), 0);

        assert!(!discard_cleanup(&d.shared, session).unwrap());
        maintain_lifecycle(&d.shared);
        assert!(dir.is_dir());
        assert_eq!(final_jobs(tmp.path()), 0);
        assert!(lifecycle::publication_blocked(lib.root(), &dir, session));
        let target = cleanup::Target::Session(session.into());
        let request = cleanup::pending_entry(lib.root(), &target)
            .unwrap()
            .unwrap();
        assert!(request.can_keep_discard());
        lib.write(|tx| cleanup::dismiss(tx, &request)).unwrap();
        maintain_lifecycle(&d.shared);
        assert_eq!(final_jobs(tmp.path()), 1);
    }

    #[test]
    fn r33_dismissed_discard_recovers_a_stopped_recording_on_maintenance() {
        use broscribe_core::cleanup;
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000000-abcd";
        let dir = journal(tmp.path(), session);
        lifecycle::write_discard_intent(dir.parent().unwrap(), session).unwrap();
        let d = daemon(
            tmp.path(),
            Arc::new(Engine {
                orphans: Mutex::new(vec![StoppedSession {
                    session_id: session.into(),
                    journal_dir: dir,
                }]),
                ..Default::default()
            }),
        );
        let lib = d
            .shared
            .lib
            .clone()
            .with_cleanup_profile(&tmp.path().join("other"));
        let target = cleanup::Target::Session(session.into());
        lib.write(|tx| {
            let entry = cleanup::pending_entry(tx.root(), &target)?.unwrap();
            cleanup::dismiss_foreign(tx, &entry)
        })
        .unwrap();
        maintain_lifecycle(&d.shared);
        assert_eq!(final_jobs(tmp.path()), 1, "{:?}", d.state().stopped);
    }

    #[tokio::test]
    async fn r27_discard_manual_retry_updates_running_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000000-abcd";
        let dir = journal(tmp.path(), session);
        let root = tmp.path().join("data/journal");
        lifecycle::write_discard_intent(&root, session).unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        assert_eq!(d.state().stopped[0].session_id, session);

        // The CLI commits the manual retry under the library lock.
        let report = lifecycle::discard_session(
            &d.shared.lib,
            d.shared.probe.as_ref(),
            &delete_options(&d.shared),
            session,
            lifecycle::CaptureOwnership::Agent { live: false },
        )
        .unwrap();
        assert!(report.complete && !dir.exists());
        assert!(!lifecycle::has_discard_intent(&root, session));
        let events = d.subscribe();
        d.handle(Request::new(Call::KickQueue))
            .await
            .outcome
            .unwrap();
        assert!(d.state().stopped.is_empty(), "{:?}", d.state().stopped);
        assert!(matches!(events.try_next(), Some(Event::State(state)) if state.stopped.is_empty()));
    }

    #[test]
    fn r27_discard_restored_pending_list_recovers_missing_request() {
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000000-abcd";
        let dir = journal(tmp.path(), session);
        let root = tmp.path().join("data/journal");
        lifecycle::write_discard_intent(&root, session).unwrap();
        let list = tmp
            .path()
            .join("library")
            .join(broscribe_core::cleanup::PENDING_FILE);
        std::fs::write(&list, b"{").unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        assert_eq!(d.state().stopped[0].session_id, session);

        std::fs::write(&list, b"[]").unwrap();
        maintain_lifecycle(&d.shared);
        let target = broscribe_core::cleanup::Target::Session(session.into());
        let entry = broscribe_core::cleanup::pending_entry(d.shared.lib.root(), &target)
            .unwrap()
            .expect("the intent has a request the user can retry");
        assert!(entry.check_profile(&d.shared.lib).is_ok());
        assert!(dir.is_dir() && lifecycle::has_discard_intent(&root, session));
    }

    /// A live capture is never erased under it: cleanup waits while the
    /// session is active, and finishes once it stopped.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_discard_cleanup_never_erases_a_live_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        let root = d.shared.cfg.journal_root();
        lifecycle::write_discard_intent(&root, &session).unwrap();
        assert!(!discard_cleanup(&d.shared, &session).unwrap());
        assert!(
            root.join(&session)
                .join(lifecycle::SESSION_MANIFEST)
                .exists()
        );
        // A stop in progress protects it too, with no active session.
        let out = d.handle(stop_active(&d)).await.outcome.unwrap();
        assert_eq!(
            out["discarded"], true,
            "a stop finding the intent queues nothing"
        );
        assert!(lock(&d.shared.stopping_sessions).is_empty());
        lock(&d.shared.stopping_sessions).insert(session.clone());
        assert!(!discard_cleanup(&d.shared, &session).unwrap());
        assert!(root.join(&session).exists());
        lock(&d.shared.stopping_sessions).remove(&session);
        assert!(discard_cleanup(&d.shared, &session).unwrap());
        assert!(!root.join(&session).exists());
        assert_eq!(final_jobs(tmp.path()), 0);
        d.finish().await;
    }

    /// A retained journal whose recording was saved (its completion marker
    /// names its capture) is never listed again after a restart, and never
    /// blocks an update or a library switch.
    #[tokio::test(flavor = "multi_thread")]
    async fn r61_a_saved_retained_journal_stays_saved_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data/journal");
        let library = Library::open(tmp.path().join("library")).unwrap();
        let session = "s-20261206-100000-abcd";
        let mut writer = broscribe_capture::journal::JournalWriter::create(
            &root,
            session,
            broscribe_capture::journal::SessionMeta {
                library_root: Some(library.root().canonicalize().unwrap()),
                ..Default::default()
            },
            5.0,
            std::process::id(),
        )
        .unwrap();
        writer.set_started_at(chrono::Utc::now()).unwrap();
        let dir = writer.dir().to_owned();
        writer.finish(0, "user").unwrap();
        // As a save that had to keep the journal under the freeze records it.
        let mark = broscribe_core::ledger::capture_mark(&dir).unwrap();
        broscribe_core::cleanup::write_journal_metadata(&dir.join(".broscribe-saved.json"), &mark)
            .unwrap();
        assert!(lifecycle::retained_journal_is_finished(&dir).unwrap());

        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        assert!(d.state().stopped.is_empty(), "{:?}", d.state().stopped);
        // A row a running agent still shows leaves at its next refresh.
        lock(&d.shared.stopped).entries.push(StoppedRecording {
            state: StoppedRecordingState::Queued { ahead: 0 },
            ..new_discarding(session, None)
        });
        refresh_stopped(&d.shared);
        assert!(d.state().stopped.is_empty(), "{:?}", d.state().stopped);
        for admission in [Call::InstallAcquire, Call::LibrarySwitchAcquire] {
            let out = d.connect().handle(call(admission)).await;
            assert!(out.outcome.is_ok(), "{:?}", out.outcome);
        }
        assert!(dir.join(lifecycle::SESSION_MANIFEST).is_file(), "kept");
        d.finish().await;
    }

    /// After a restart, a stopped recording not saved yet is listed again.
    #[test]
    fn record_stopped_sessions_are_listed_again_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data/journal");
        let mut writer = broscribe_capture::journal::JournalWriter::create(
            &root,
            "s-20260101-000000-abcd",
            broscribe_capture::journal::SessionMeta {
                library_root: Some(
                    Library::open(tmp.path().join("library"))
                        .unwrap()
                        .root()
                        .canonicalize()
                        .unwrap(),
                ),
                title: Some("Synthetic sync".into()),
                tags: vec!["alpha".into()],
                ..Default::default()
            },
            5.0,
            std::process::id(),
        )
        .unwrap();
        writer.set_started_at(chrono::Utc::now()).unwrap();
        writer.finish(0, "user").unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let stopped = d.state().stopped;
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].title.as_deref(), Some("Synthetic sync"));
        assert_eq!(stopped[0].tags, ["alpha"]);
        assert_eq!(stopped[0].state, StoppedRecordingState::Queued { ahead: 0 });
    }

    /// Cleanup class (stopped list): a discard intent that cannot be read
    /// is not dropped from the list after a restart. Its recording (here a
    /// journal of another library, listed only for a legacy discard) stays
    /// listed as discarding, and the state reports the intent as an issue
    /// with its code until it reads again.
    #[test]
    #[cfg(unix)]
    fn an_unreadable_discard_intent_stays_listed_and_needs_attention() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000003-abcd";
        let root = tmp.path().join("data/journal");
        let elsewhere = tmp.path().join("other-library");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let mut writer = create_journal(&root, session, elsewhere.canonicalize().unwrap()).unwrap();
        writer.set_started_at(chrono::Utc::now()).unwrap();
        writer.finish(0, "user").unwrap();
        lifecycle::write_legacy_discard_intent(&root, session).unwrap();
        let intent = lifecycle::discard_intent_path(&root, session).unwrap();
        std::fs::set_permissions(&intent, std::fs::Permissions::from_mode(0o000)).unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let state = d.state();
        std::fs::set_permissions(&intent, std::fs::Permissions::from_mode(0o600)).unwrap();
        let row = state.stopped.iter().find(|r| r.session_id == session);
        assert_eq!(
            row.map(|r| &r.state),
            Some(&StoppedRecordingState::Discarding {
                inspection_error: None
            }),
            "{:?}",
            state.stopped
        );
        assert!(
            state.journal_issues.contains(&JournalIssue {
                session_id: session.into(),
                code: "io".into(),
                corrupt: false,
            }),
            "{:?}",
            state.journal_issues
        );
    }

    /// The source check of `broscribe_core::cleanup` on the stopped list:
    /// what it drops or reports never rests on a question that answers "no"
    /// when it could not look.
    #[test]
    fn the_stopped_list_asks_only_through_the_cleanup_helpers() {
        let found = broscribe_core::cleanup::unchecked_inspections(
            "daemon.rs",
            include_str!("daemon.rs"),
            &[
                "fn rebuild_stopped(",
                "fn journal_gone(",
                "fn refresh_stopped(",
                "fn refresh_stopped_inner(",
                "fn refresh_stopped_locked(",
                "fn reconcile_recovered_stopped(",
                "fn is_recovery_placeholder(",
                "fn unfinished_final_job_in(",
                "fn verification_meeting_in(",
                "fn intent_issues_in(",
                "pub(crate) fn recording_saved_as(",
            ],
        );
        assert!(found.is_empty(), "{found:#?}");
    }

    #[test]
    fn rebuilt_failed_recording_stays_quiet_but_a_new_failure_notifies() {
        let tmp = tempfile::tempdir().unwrap();
        let id = "s-20260101-000000-abcd";
        let dir = journal(tmp.path(), id);
        journal::recover(&dir).unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let failed =
            HashMap::from([(id.to_owned(), StoppedRecordingState::Failed { error: None })]);
        assert!(set_stopped_states(&d.shared, &failed, u64::MAX));
        assert_eq!(d.state().stopped[0].state, failed[id]);
        assert!(d.state().pending_notifications.is_empty());

        let queued = HashMap::from([(id.to_owned(), StoppedRecordingState::Queued { ahead: 0 })]);
        assert!(set_stopped_states(&d.shared, &queued, u64::MAX));
        assert!(set_stopped_states(&d.shared, &failed, u64::MAX));
        assert_eq!(
            d.state().pending_notifications[0].id,
            format!("failed-{id}")
        );
    }

    // ---- automatic stop (plan H) ----

    struct SharedMicUsers(Arc<broscribe_platform::fakes::FakeMicUsageMonitor>);
    impl broscribe_platform::MicUsageMonitor for SharedMicUsers {
        fn mic_users(&self) -> broscribe_platform::Result<Vec<broscribe_platform::MicUser>> {
            self.0.mic_users()
        }
    }
    struct SharedWindows(Arc<Mutex<Vec<broscribe_platform::WindowInfo>>>);
    impl broscribe_platform::WindowInspector for SharedWindows {
        fn windows(&self) -> broscribe_platform::Result<Vec<broscribe_platform::WindowInfo>> {
            Ok(lock(&self.0).clone())
        }
    }
    struct SharedClock(Arc<broscribe_detect::FakeClock>);
    impl broscribe_detect::Clock for SharedClock {
        fn now(&self) -> Instant {
            self.0.now()
        }
        fn wall(&self) -> std::time::SystemTime {
            self.0.wall()
        }
    }

    /// Synthetic meeting apps on the mic and on screen, a controlled clock,
    /// and the daemon's real detector, evaluator and fenced stop.
    struct Calls {
        mic: Arc<broscribe_platform::fakes::FakeMicUsageMonitor>,
        windows: Arc<Mutex<Vec<broscribe_platform::WindowInfo>>>,
        clock: Arc<broscribe_detect::FakeClock>,
    }

    fn app_identity(app: &str) -> (u32, &'static str, &'static str) {
        match app {
            "zoom" => (7, "us.zoom.xos", "Zoom"),
            "standup" => (11, "test.standup", "Stand-up"),
            "chrome" => (13, "com.google.Chrome", "Google Chrome"),
            _ => (9, "com.microsoft.teams2", "Microsoft Teams"),
        }
    }

    impl Calls {
        fn install(d: &Daemon) -> Self {
            let calls = Self {
                mic: Arc::new(broscribe_platform::fakes::FakeMicUsageMonitor::default()),
                windows: Arc::new(Mutex::new(Vec::new())),
                clock: Arc::new(broscribe_detect::FakeClock::new()),
            };
            d.set_detector(broscribe_detect::Detector::new(
                broscribe_detect::DetectRules::builtin().unwrap(),
                Box::new(SharedMicUsers(calls.mic.clone())),
                Box::new(SharedWindows(calls.windows.clone())),
                Box::new(SharedClock(calls.clock.clone())),
            ));
            d.set_reader_monitor(Arc::new(SharedMicUsers(calls.mic.clone())));
            calls
        }
        /// `apps` hold the mic now (others released it).
        fn on_mic(&self, apps: &[&str]) {
            self.mic.set(
                apps.iter()
                    .map(|app| {
                        let (pid, bundle, _) = app_identity(app);
                        broscribe_platform::MicUser {
                            pid,
                            bundle_id: Some(bundle.into()),
                            ..Default::default()
                        }
                    })
                    .collect(),
            );
        }
        /// `apps` show a window now.
        fn on_screen(&self, apps: &[&str]) {
            *lock(&self.windows) = apps
                .iter()
                .map(|app| {
                    let (pid, bundle, name) = app_identity(app);
                    broscribe_platform::WindowInfo {
                        pid,
                        app: name.into(),
                        bundle_id: Some(bundle.into()),
                        title: None,
                    }
                })
                .collect();
        }
        /// One second passes and the detector polls.
        async fn tick(&self, d: &Daemon) {
            self.clock.advance(Detector::POLL_INTERVAL);
            crate::detection::tick(d).await;
        }
        /// Drives the evaluator without its own stop, `each` before every
        /// poll, to hold a due decision.
        fn due_decision(
            &self,
            d: &Daemon,
            mut each: impl FnMut(),
        ) -> crate::autostop::StopDecision {
            (0..40)
                .find_map(|_| {
                    self.clock.advance(Detector::POLL_INTERVAL);
                    each();
                    crate::detection::poll(&d.shared).unwrap();
                    evaluate_auto_stop(&d.shared)
                })
                .unwrap()
        }
        /// Ticks until the recording stops (`Some(tick)`) or `n` passed.
        async fn ticks_until_stopped(&self, d: &Daemon, n: u32) -> Option<u32> {
            for i in 1..=n {
                self.tick(d).await;
                if !d.shared.is_recording() {
                    return Some(i);
                }
            }
            None
        }
    }

    use broscribe_detect::{Clock as _, Detector};

    fn auto_status(d: &Daemon) -> broscribe_ipc::AutoStopStatus {
        d.state().recording.unwrap().auto_stop
    }

    /// A detected Zoom call recording, bound and enabled.
    async fn detected_zoom(d: &Daemon, calls: &Calls) -> String {
        calls.on_mic(&["zoom"]);
        calls.on_screen(&["zoom"]);
        calls.tick(d).await;
        until("the detected recording", || d.shared.is_recording()).await;
        let status = auto_status(d);
        assert!(status.enabled);
        assert_eq!(status.app.as_ref().unwrap().app_id, "zoom");
        d.state().recording.unwrap().session_id
    }

    /// WRT-71: the automatic stop notice when Zoom showed the call ended and
    /// still has the microphone.
    const ZOOM_ENDED_HOLDING_MIC: &str = "Zoom showed the call ended. BroScribe is transcribing \
         it. Zoom still has the microphone, so its next call won't start recording by itself. \
         Start it yourself if you need it.";

    fn notices(sub: &crate::bus::Subscriber) -> Vec<NotificationRequest> {
        let mut out = Vec::new();
        while let Some(event) = sub.try_next() {
            if let Event::Notification(n) = event {
                out.push(n);
            }
        }
        out
    }

    fn auto_stop(session: &str, generation: u64, enabled: bool, app: Option<&str>) -> Request {
        Request::new(Call::RecordAutoStop(RecordAutoStopParams {
            session_id: session.into(),
            request_id: broscribe_ipc::RequestId::random(),
            expected_generation: generation,
            enabled,
            app_id: app.map(str::to_owned),
        }))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_saves_exactly_once_after_the_detected_call_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let sub = d.subscribe();
        let calls = Calls::install(&d);
        detected_zoom(&d, &calls).await;
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        // 20 s debounce, then the visible 10 s grace.
        for _ in 0..21 {
            calls.tick(&d).await;
        }
        let pending = auto_status(&d).pending.unwrap();
        assert_eq!(
            pending.reason,
            broscribe_ipc::AutoStopReason::MicReleasedRuleChanged
        );
        assert!(pending.remaining_s <= 10 && pending.remaining_s > 0);
        let stopped = calls.ticks_until_stopped(&d, 20).await.unwrap();
        assert!(stopped <= 10, "the grace is 10 s: {stopped}");
        assert_eq!(final_jobs(tmp.path()), 1, "saved through Stop and save");
        assert_eq!(d.state().stopped.len(), 1);
        let saved = notices(&sub);
        assert!(
            saved.iter().any(|n| n.title
                == broscribe_platform_native::NativePlatform::notification_title(
                    "Recording Stopped Automatically",
                    "Recording stopped automatically"
                )
                && n.body == "Zoom released the microphone. BroScribe is transcribing it."),
            "{saved:?}"
        );
        // Nothing more happens: exactly one stop, one final job.
        for _ in 0..40 {
            calls.tick(&d).await;
        }
        assert_eq!(final_jobs(tmp.path()), 1);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_during_discard_does_not_announce_transcription() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let sub = d.subscribe();
        let calls = Calls::install(&d);
        detected_zoom(&d, &calls).await;
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        let decision = calls.due_decision(&d, || ());
        lifecycle::write_active_discard_intent(
            &d.shared.lib,
            &d.shared.cfg.journal_root(),
            &decision.session_id,
        )
        .unwrap();
        d.auto_stop(decision).await;
        assert!(!d.shared.is_recording());
        assert_eq!(final_jobs(tmp.path()), 0);
        assert!(!notices(&sub).iter().any(|n| matches!(
            n.notice,
            Some(broscribe_ipc::NoticeKind::AutoStopped { .. })
        )));
        d.finish().await;
    }

    /// The agent tells the user about a call in a browser: a notice without
    /// buttons, which detection, prompts and automatic stop know nothing about.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_in_a_browser_is_a_notice_unless_switched_off_or_recorded() {
        for (switch, by_hand, broken, told) in [
            (None, false, false, true),
            (Some(true), false, false, true),
            (Some(false), false, false, false),
            // Started by hand, the recording is of this call, also after Stop.
            (None, true, false, false),
            // The switch cannot be read.
            (None, false, true, false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let d = daemon(tmp.path(), Arc::new(Engine::default()));
            Config::update(&d.shared.cfg.data_dir, |config| {
                config.detect.browser_calls = switch;
                Ok(())
            })
            .unwrap();
            if by_hand {
                start(&d).await;
            }
            if broken {
                std::fs::write(Config::path(&d.shared.cfg.data_dir), "[detect").unwrap();
            }
            let sub = d.subscribe();
            let calls = Calls::install(&d);
            calls.on_mic(&["chrome"]);
            calls.on_screen(&["chrome"]);
            lock(&calls.windows)[0].title = Some("Sync | Microsoft Teams".into());
            calls.tick(&d).await;
            if by_hand {
                d.handle(stop_active(&d)).await.outcome.unwrap();
            }
            calls.tick(&d).await;
            let shown = notices(&sub);
            let shown: Vec<_> = (shown.iter())
                .filter(|n| n.id.starts_with("browser-call-"))
                .collect();
            assert_eq!(
                shown.len(),
                usize::from(told),
                "{switch:?} {by_hand}: {shown:?}"
            );
            if let [notice] = shown[..] {
                assert!(notice.title.eq_ignore_ascii_case("possible browser call"));
                assert_eq!(
                    notice.body,
                    "Microsoft Teams seems to be open in Google Chrome. Start the recording \
                     yourself if you want it."
                );
                assert!(notice.actions.is_empty());
            }
            assert!(d.state().pending_notifications.is_empty());
            assert!(!d.shared.is_recording());
            d.finish().await;
        }
    }

    /// While a recorder is still stopping, the notice waits: it reads nothing
    /// that Stop would wait for, and the call is told about afterwards.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_in_a_browser_waits_for_a_stopping_recorder() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let sub = d.subscribe();
        let calls = Calls::install(&d);
        calls.on_mic(&["chrome"]);
        calls.on_screen(&["chrome"]);
        lock(&calls.windows)[0].title = Some("Sync | Microsoft Teams".into());
        for (stopping, told) in [(true, 0), (false, 1)] {
            let marker = &d.shared.checking_audio;
            marker.store(stopping, Ordering::Release);
            calls.tick(&d).await;
            assert_eq!(notices(&sub).len(), told, "{stopping}");
        }
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_ignores_other_apps_brief_releases_and_poll_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        detected_zoom(&d, &calls).await;
        // Another app's call starts and ends: not this recording's.
        calls.on_mic(&["zoom", "teams"]);
        calls.on_screen(&["zoom", "teams"]);
        for _ in 0..5 {
            calls.tick(&d).await;
        }
        calls.on_mic(&["zoom"]);
        calls.on_screen(&["zoom"]);
        assert!(calls.ticks_until_stopped(&d, 90).await.is_none());
        // Brief releases and reconnections never add up.
        for _ in 0..4 {
            calls.on_mic(&[]);
            assert!(calls.ticks_until_stopped(&d, 15).await.is_none());
            calls.on_mic(&["zoom"]);
            assert!(calls.ticks_until_stopped(&d, 2).await.is_none());
        }
        // A detector stall (sleep) restarts the count instead of finishing it.
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        assert!(calls.ticks_until_stopped(&d, 25).await.is_none());
        assert!(auto_status(&d).pending.is_some());
        calls.clock.advance(Duration::from_secs(30));
        assert!(calls.ticks_until_stopped(&d, 25).await.is_none());
        assert!(d.shared.is_recording());
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_keep_recording_cancels_and_a_fresh_enable_counts_anew() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        for _ in 0..22 {
            calls.tick(&d).await;
        }
        let status = auto_status(&d);
        assert!(status.pending.is_some());
        // Keep recording.
        let kept = d
            .handle(auto_stop(&session, status.generation, false, None))
            .await
            .outcome
            .unwrap();
        let kept: broscribe_ipc::AutoStopStatus = serde_json::from_value(kept).unwrap();
        assert!(!kept.enabled && kept.pending.is_none());
        assert_eq!(kept.generation, status.generation + 1);
        assert!(calls.ticks_until_stopped(&d, 90).await.is_none());
        // The old generation is stale and changes nothing.
        let err = d
            .handle(auto_stop(&session, status.generation, true, None))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, crate::autostop::STALE_BINDING);
        assert!(!auto_status(&d).enabled);
        // Re-enabled: counting starts from fresh evidence.
        d.handle(auto_stop(&session, kept.generation, true, None))
            .await
            .outcome
            .unwrap();
        let stopped = calls.ticks_until_stopped(&d, 60).await.unwrap();
        assert!(stopped >= 30, "debounce + grace from the enable: {stopped}");
        assert_eq!(final_jobs(tmp.path()), 1);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_manual_recordings_stay_manual_until_explicitly_linked() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = start(&d).await;
        let status = auto_status(&d);
        assert!(!status.enabled && status.app.is_none());
        // Zoom on the mic is a candidate, never a guessed binding.
        calls.on_mic(&["zoom"]);
        calls.on_screen(&["zoom"]);
        calls.tick(&d).await;
        let status = auto_status(&d);
        assert_eq!(status.candidates.len(), 1);
        assert!(!status.enabled);
        // Enabling without a link, linking an app not on the mic, a stale
        // session or generation: refused, nothing changes.
        for (request, code) in [
            (
                auto_stop(&session, status.generation, true, None),
                "invalid_input",
            ),
            (
                auto_stop(&session, status.generation, true, Some("teams")),
                "invalid_input",
            ),
            (
                auto_stop(&session, status.generation, false, Some("zoom")),
                "invalid_input",
            ),
            (
                auto_stop(
                    "s-20200101-000000-dead",
                    status.generation,
                    true,
                    Some("zoom"),
                ),
                lifecycle::STALE_SESSION,
            ),
            (
                auto_stop(&session, status.generation + 7, true, Some("zoom")),
                crate::autostop::STALE_BINDING,
            ),
        ] {
            let err = d.handle(request).await.outcome.unwrap_err();
            assert_eq!(err.code, code);
            assert_eq!(auto_status(&d).generation, status.generation);
            assert!(!auto_status(&d).enabled);
        }
        let linked = d
            .handle(auto_stop(&session, status.generation, true, Some("zoom")))
            .await
            .outcome
            .unwrap();
        assert_eq!(linked["app"]["app_id"], "zoom");
        assert_eq!(linked["enabled"], true);
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        assert!(calls.ticks_until_stopped(&d, 40).await.is_some());
        assert_eq!(final_jobs(tmp.path()), 1);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_with_no_detection_at_all_never_stops_a_manual_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let calls = Calls::install(&d);
        start(&d).await;
        calls.on_mic(&["zoom"]);
        calls.on_screen(&["zoom"]);
        calls.tick(&d).await;
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        assert!(calls.ticks_until_stopped(&d, 100).await.is_none());
        d.finish().await;
    }

    /// Connected panels build their link buttons from the published state.
    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_publishes_every_change_of_the_linkable_apps() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let sub = d.subscribe();
        let calls = Calls::install(&d);
        start(&d).await;
        calls.tick(&d).await;
        // The linkable apps of each state published since the last call.
        let published = || {
            let mut out = Vec::new();
            while let Some(event) = sub.try_next() {
                if let Event::State(state) = event {
                    let status = state.recording.unwrap().auto_stop;
                    out.push(status.candidates.into_iter().map(|c| c.app_id).collect());
                }
            }
            out
        };
        let _: Vec<Vec<String>> = published();
        calls.on_mic(&["zoom"]);
        calls.on_screen(&["zoom"]);
        calls.tick(&d).await;
        assert_eq!(published(), [["zoom"]]);
        calls.tick(&d).await;
        assert!(published().is_empty(), "nothing changed");
        calls.on_mic(&[]);
        calls.tick(&d).await;
        assert_eq!(published(), [Vec::<String>::new()]);
        calls.on_mic(&["zoom"]);
        calls.tick(&d).await;
        assert_eq!(published(), [["zoom"]]);
        auto_stop_poll_failed(&d.shared);
        assert_eq!(published(), [Vec::<String>::new()]);
        d.finish().await;
    }

    /// A decision made for one session never stops a replacement, even of
    /// the same app, nor the same session once anything changed.
    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_stale_decisions_cannot_stop_anything() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        detected_zoom(&d, &calls).await;
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        let old = calls.due_decision(&d, || ());
        // The user stops it and a new Zoom call is recorded and linked.
        d.handle(stop_active(&d)).await.outcome.unwrap();
        let replacement = start(&d).await;
        calls.on_mic(&["zoom"]);
        calls.on_screen(&["zoom"]);
        calls.tick(&d).await;
        let generation = auto_status(&d).generation;
        d.handle(auto_stop(&replacement, generation, true, Some("zoom")))
            .await
            .outcome
            .unwrap();
        d.auto_stop(old.clone()).await;
        assert_eq!(d.state().recording.unwrap().session_id, replacement);
        // Same session, same app, but the decision's evidence changed.
        let forged = crate::autostop::StopDecision {
            session_id: replacement.clone(),
            ..old
        };
        d.auto_stop(forged).await;
        assert!(d.shared.is_recording());
        assert_eq!(final_jobs(tmp.path()), 1, "only the user's stop saved");
        d.finish().await;
    }

    /// A due decision waits for the stop worker and the session. What made it
    /// must still hold then: its rule, a recent microphone reading, and a call
    /// end not older than 5 s.
    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_checks_its_evidence_again_when_it_stops() {
        use broscribe_readers::{CallObservation, CallState};
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let sub = d.subscribe();
        let calls = Calls::install(&d);
        write_config(tmp.path(), "");
        let rules = broscribe_detect::DetectRules::user_path(&tmp.path().join("data"));
        let rule = "[[apps]]\nid = \"standup\"\nname = \"Stand-up\"\n\
                    bundle_ids = [\"test.standup\"]\npolicy = \"off\"\n";
        std::fs::write(&rules, rule).unwrap();
        crate::detection::reload(&d.shared).unwrap();
        let session = start(&d).await;
        calls.on_mic(&["standup"]);
        calls.tick(&d).await;
        let generation = auto_status(&d).generation;
        d.handle(auto_stop(&session, generation, true, Some("standup")))
            .await
            .outcome
            .unwrap();
        let cancelled = |what: &str| {
            assert!(d.shared.is_recording(), "{what}");
            let mut shown = None;
            while let Some(event) = sub.try_next() {
                if let Event::State(state) = event {
                    shown = Some(state.recording.unwrap().auto_stop);
                }
            }
            assert!(shown.unwrap().pending.is_none(), "{what}: published");
            assert_eq!(final_jobs(tmp.path()), 0, "{what}: nothing saved");
        };

        // The call takes the microphone back while the stop waits, too long
        // or across a clock jump for the last poll to tell.
        for jump in [false, true] {
            calls.on_mic(&[]);
            let released = calls.due_decision(&d, || ());
            calls.on_mic(&["standup"]);
            if jump {
                calls.clock.shift_wall(Duration::from_secs(60), true);
            } else {
                calls.clock.advance(Duration::from_secs(4));
            }
            d.auto_stop(released).await;
            cancelled("the microphone reading was old");
        }

        calls.on_mic(&[]);
        let released = calls.due_decision(&d, || ());
        std::fs::remove_file(&rules).unwrap();
        crate::detection::reload(&d.shared).unwrap();
        d.auto_stop(released).await;
        cancelled("the rule was removed");

        // The reader's evidence needs no rule, only to be recent.
        let mut sequence = 0;
        let mut observe = |state| {
            sequence += 1;
            let at = lock(&d.shared.detector).as_ref().unwrap().reading();
            let wall = at.wall.duration_since(std::time::UNIX_EPOCH).unwrap();
            let observation = CallObservation {
                sequence,
                snapshot_started_at_ms: wall.as_millis() as u64,
                state,
                complete: true,
            };
            let mut session = lock(&d.shared.session);
            session.as_mut().unwrap().auto_stop.accept(observation, at);
        };
        observe(CallState::Active);
        let ended = calls.due_decision(&d, || observe(CallState::Ended));
        calls.clock.advance(Duration::from_millis(5_100));
        d.auto_stop(ended).await;
        cancelled("the call end ran out");

        // The poll after that gap starts from fresh evidence.
        calls.tick(&d).await;
        observe(CallState::Active);
        let ended = calls.due_decision(&d, || observe(CallState::Ended));
        // Too long for the microphone reading, not for the call end.
        calls.clock.advance(Duration::from_secs(4));
        d.auto_stop(ended).await;
        assert!(!d.shared.is_recording(), "valid evidence still stops it");
        d.finish().await;
    }

    /// The reader's explicit post-call screen stops a recording whose app
    /// keeps the mic; the app then stays ignored until it releases the mic,
    /// so a held-mic back-to-back call is not recorded automatically.
    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_on_an_explicit_call_end_while_the_mic_stays_held() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, generation) = current_reader(&d);
        let mut sequence = 0;
        let mut observe = |state: broscribe_readers::CallState| {
            sequence += 1;
            reader_batch(&calls, &session, &reader, generation, sequence, state)
        };
        d.handle(observe(broscribe_readers::CallState::Active))
            .await
            .outcome
            .unwrap();
        assert!(auto_status(&d).reader_available);
        // The post-call screen, re-read every 2 s; the mic stays held.
        let mut stopped = None;
        for i in 1..=60u32 {
            if i % 2 == 0 {
                d.handle(observe(broscribe_readers::CallState::Ended))
                    .await
                    .outcome
                    .unwrap();
            }
            calls.tick(&d).await;
            if !d.shared.is_recording() {
                stopped = Some(i);
                break;
            }
        }
        let stopped = stopped.unwrap();
        assert!(
            (30..=32).contains(&stopped),
            "20 s debounce + 10 s grace: {stopped}"
        );
        assert_eq!(final_jobs(tmp.path()), 1);
        let saved = notices(&sub);
        assert!(
            saved.iter().any(|n| n.title
                == broscribe_platform_native::NativePlatform::notification_title(
                    "Recording Stopped Automatically",
                    "Recording stopped automatically"
                )
                && n.body == ZOOM_ENDED_HOLDING_MIC),
            "{saved:?}"
        );
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Ignored
        );
        // Still on the mic: never re-armed by the post-call screen.
        for _ in 0..40 {
            calls.tick(&d).await;
        }
        assert!(!d.shared.is_recording());
        assert_eq!(lock(&engine.started).len(), 1);
        d.finish().await;
    }

    /// Pause clears pending evidence and starts a new reader incarnation:
    /// batches from before it are refused, and nothing ends while paused.
    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_pause_resets_evidence_and_rejects_earlier_reader_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, before) = current_reader(&d);
        calls.on_mic(&[]);
        calls.on_screen(&[]);
        for _ in 0..22 {
            calls.tick(&d).await;
        }
        assert!(auto_status(&d).pending.is_some());
        d.handle(Request::new(Call::RecordPause {
            session_id: current(&d),
        }))
        .await
        .outcome
        .unwrap();
        assert!(auto_status(&d).pending.is_none());
        d.handle(Request::new(Call::RecordResume {
            session_id: current(&d),
        }))
        .await
        .outcome
        .unwrap();
        let after = lock(&d.shared.session)
            .as_ref()
            .unwrap()
            .auto_stop
            .reader_generation();
        assert!(after > before);
        let err = d
            .handle(Request::new(Call::ReaderEvents {
                session_id: session.clone(),
                batch: broscribe_readers::ReaderBatch {
                    session_id: session.clone(),
                    app: reader.0,
                    pid: reader.1,
                    reader_generation: before,
                    call_observation: broscribe_readers::CallObservation {
                        sequence: 1,
                        snapshot_started_at_ms: 0,
                        state: broscribe_readers::CallState::Active,
                        complete: true,
                    },
                    events: Vec::new(),
                    health: Default::default(),
                },
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, IpcError::STALE_READER);
        // Counting restarts after resume: no stop within the old remainder.
        assert!(calls.ticks_until_stopped(&d, 15).await.is_none());
        d.finish().await;
    }

    /// A reader batch of `generation` at `sequence`, stamped by the
    /// detector's wall clock.
    fn reader_batch(
        calls: &Calls,
        session: &str,
        reader: &(String, u32),
        generation: u64,
        sequence: u64,
        state: broscribe_readers::CallState,
    ) -> Request {
        let wall_ms = calls
            .clock
            .wall()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        Request::new(Call::ReaderEvents {
            session_id: session.into(),
            batch: broscribe_readers::ReaderBatch {
                session_id: session.into(),
                app: reader.0.clone(),
                pid: reader.1,
                reader_generation: generation,
                call_observation: broscribe_readers::CallObservation {
                    sequence,
                    snapshot_started_at_ms: wall_ms,
                    state,
                    complete: true,
                },
                events: Vec::new(),
                health: Default::default(),
            },
        })
    }

    fn current_reader(d: &Daemon) -> ((String, u32), u64) {
        let guard = lock(&d.shared.session);
        let active = guard.as_ref().unwrap();
        (
            active.reader.clone().unwrap(),
            active.auto_stop.reader_generation(),
        )
    }

    /// RT01 + USR01: a reader host that restarts (its own crash, a
    /// reconnect, a lagged stream) restarts its sequences at 1. Without a
    /// fresh incarnation every later observation was "old" and the call's
    /// end was never usable. `reader.attach` issues one: the old
    /// incarnation's batches are `stale_reader`, the new sequence 1 is
    /// evidence, and the real end goes through grace to Stop and save and
    /// one queued final job.
    #[tokio::test(flavor = "multi_thread")]
    async fn auto_stop_restarted_reader_takes_a_fresh_incarnation_and_the_call_end_saves() {
        use broscribe_readers::CallState;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, first) = current_reader(&d);
        for sequence in 1..=40 {
            let out = d
                .handle(reader_batch(
                    &calls,
                    &session,
                    &reader,
                    first,
                    sequence,
                    CallState::Active,
                ))
                .await
                .outcome
                .unwrap();
            assert_eq!(out["call_state_usable"], true);
        }
        // The host restarted without a new incarnation: its sequence 1 is
        // not usable evidence (the bug a restart left behind).
        let replayed = d
            .handle(reader_batch(
                &calls,
                &session,
                &reader,
                first,
                1,
                CallState::Active,
            ))
            .await
            .outcome
            .unwrap();
        assert_eq!(replayed["call_state_usable"], false);
        let attached = d
            .handle(Request::new(Call::ReaderAttach {
                session_id: session.clone(),
                reader_generation: first,
            }))
            .await
            .outcome
            .unwrap();
        let second = attached["reader_generation"].as_u64().unwrap();
        assert!(second > first);
        assert_eq!(attached["app_id"], reader.0.as_str());
        assert_eq!(attached["pid"], reader.1);
        // The earlier incarnation is fenced off, and a second host naming it
        // gets no incarnation of its own.
        let err = d
            .handle(reader_batch(
                &calls,
                &session,
                &reader,
                first,
                41,
                CallState::Active,
            ))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, IpcError::STALE_READER);
        for (session_id, told, code) in [
            (session.clone(), first, IpcError::STALE_READER),
            (
                "s-20200101-000000-dead".to_owned(),
                second,
                lifecycle::STALE_SESSION,
            ),
        ] {
            let err = d
                .handle(Request::new(Call::ReaderAttach {
                    session_id,
                    reader_generation: told,
                }))
                .await
                .outcome
                .unwrap_err();
            assert_eq!(err.code, code);
        }
        assert_eq!(current_reader(&d).1, second, "refusals issue nothing");
        // A plain subscription reports the incarnation and resets nothing.
        let snapshot = d.subscription_snapshot();
        assert!(snapshot.iter().any(|e| matches!(
            e,
            Event::StartReader { reader_generation, .. } if *reader_generation == second
        )));
        assert_eq!(current_reader(&d).1, second);
        // The new reader's sequence 1 is evidence; the call then ends while
        // Zoom keeps its microphone.
        let mut sequence = 1;
        let out = d
            .handle(reader_batch(
                &calls,
                &session,
                &reader,
                second,
                sequence,
                CallState::Active,
            ))
            .await
            .outcome
            .unwrap();
        assert_eq!(out["call_state_usable"], true);
        let mut stopped = None;
        for i in 1..=60u32 {
            if i % 2 == 0 {
                sequence += 1;
                d.handle(reader_batch(
                    &calls,
                    &session,
                    &reader,
                    second,
                    sequence,
                    CallState::Ended,
                ))
                .await
                .outcome
                .unwrap();
            }
            calls.tick(&d).await;
            if i == 25 {
                // The grace is shown, not acted on early.
                assert!(auto_status(&d).pending.is_some());
                assert!(d.shared.is_recording());
            }
            if !d.shared.is_recording() {
                stopped = Some(i);
                break;
            }
        }
        let stopped = stopped.expect("the ended call was saved");
        assert!((30..=32).contains(&stopped), "debounce + grace: {stopped}");
        assert_eq!(final_jobs(tmp.path()), 1, "one durable final job");
        let state = d.state();
        assert!(state.recording.is_none());
        assert_eq!(state.stopped.len(), 1);
        assert_eq!(state.stopped[0].session_id, session);
        assert!(notices(&sub).iter().any(|n| n.title
            == broscribe_platform_native::NativePlatform::notification_title(
                "Recording Stopped Automatically",
                "Recording stopped automatically"
            )
            && n.body == ZOOM_ENDED_HOLDING_MIC));
        d.finish().await;
    }

    /// NA35/RT23: a reader's diagnostics reach the state (and a new
    /// subscriber's snapshot) only from a batch of its current incarnation;
    /// a new incarnation forgets them and an earlier one's batch changes
    /// nothing. A reader that never sends a batch and whose host never said
    /// why (a lost host, a lost report) shows silent once its heartbeat is
    /// overdue, not starting for the rest of the recording.
    #[tokio::test(flavor = "multi_thread")]
    async fn reader_health_follows_its_incarnation_and_a_silent_start_degrades() {
        use broscribe_ipc::{ReaderDegraded, ReaderStatus};
        use broscribe_readers::{CallState, IncompleteReason, ReaderHealth};
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, first) = current_reader(&d);
        let recording = |d: &Daemon| d.state().recording.unwrap();
        assert_eq!(recording(&d).reader, Some(ReaderStatus::Starting));
        assert_eq!(recording(&d).reader_health, None);
        // Issued long ago and never heard of.
        lock(&d.shared.session).as_mut().unwrap().reader_issued =
            Instant::now().checked_sub(Duration::from_secs(11)).unwrap();
        assert_eq!(
            recording(&d).reader,
            Some(ReaderStatus::Degraded {
                reason: ReaderDegraded::Silent
            })
        );

        let with_health = |generation, sequence, health: &ReaderHealth| {
            let mut request = reader_batch(
                &calls,
                &session,
                &reader,
                generation,
                sequence,
                CallState::Active,
            );
            if let Call::ReaderEvents { batch, .. } = &mut request.call {
                batch.health = health.clone();
            }
            request
        };
        let truncated = ReaderHealth {
            incomplete: Some(IncompleteReason::NodeCap),
            ..ReaderHealth::default()
        };
        d.handle(with_health(first, 1, &truncated))
            .await
            .outcome
            .unwrap();
        assert_eq!(recording(&d).reader_health.as_ref(), Some(&truncated));
        let snapshot = d.subscription_snapshot();
        let Some(Event::State(snapshot)) = snapshot.first() else {
            panic!("a subscription starts with the state");
        };
        assert_eq!(
            snapshot.recording.as_ref().unwrap().reader_health.as_ref(),
            Some(&truncated)
        );

        let attached = d
            .handle(Request::new(Call::ReaderAttach {
                session_id: session.clone(),
                reader_generation: first,
            }))
            .await
            .outcome
            .unwrap();
        let second = attached["reader_generation"].as_u64().unwrap();
        assert_eq!(recording(&d).reader_health, None);
        assert_eq!(recording(&d).reader, Some(ReaderStatus::Starting));
        let backing_off = ReaderHealth {
            incomplete: Some(IncompleteReason::Transient),
            consecutive_failures: 2,
            retry_after_s: Some(12.0),
            ..ReaderHealth::default()
        };
        let stale = d
            .handle(with_health(first, 2, &backing_off))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(stale.code, IpcError::STALE_READER);
        assert_eq!(recording(&d).reader_health, None);
        d.handle(with_health(second, 1, &backing_off))
            .await
            .outcome
            .unwrap();
        assert_eq!(recording(&d).reader_health, Some(backing_off));
        d.finish().await;
    }

    /// NA35: a reader host's typed start refusal is kept only once it names
    /// the active session, its reader's app and process and the current,
    /// unpaused incarnation nothing was heard from; it shows as refused
    /// (never silent) for that incarnation only, changes no automatic-stop
    /// evidence or health, leaves the bounded re-announcement running, and
    /// a new incarnation or a batch of it clears it. A report naming an
    /// earlier (or guessed) incarnation changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn reader_start_refusals_are_typed_validated_and_end_with_their_incarnation() {
        use broscribe_ipc::ReaderStatus;
        use broscribe_readers::{CallState, ReaderStartRefusal};
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let mut sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, first) = initial_reader(&d, &mut sub, &session).await;
        let recording = |d: &Daemon| d.state().recording.unwrap();
        let refuse = |session: &str, app: &str, pid, generation, refusal| {
            Request::new(Call::ReaderRefused {
                session_id: session.into(),
                app_id: app.into(),
                pid,
                reader_generation: generation,
                refusal,
            })
        };
        let code = |d: &Daemon, request: Request| {
            let d = d.clone();
            async move { d.handle(request).await.outcome.unwrap_err().code }
        };
        let auto_before = auto_status(&d);
        for refusal in [
            ReaderStartRefusal::Untrusted,
            ReaderStartRefusal::NoRule,
            ReaderStartRefusal::Prepare,
            ReaderStartRefusal::Attach,
            ReaderStartRefusal::Observe,
        ] {
            let kept = d
                .handle(refuse(&session, &reader.0, reader.1, first, refusal))
                .await
                .outcome
                .unwrap();
            assert_eq!(kept, json!({ "retained": true }));
            assert_eq!(
                recording(&d).reader,
                Some(ReaderStatus::Refused { refusal })
            );
            let snapshot = d.subscription_snapshot();
            let Some(Event::State(snapshot)) = snapshot.first() else {
                panic!("a subscription starts with the state");
            };
            assert_eq!(
                snapshot.recording.as_ref().unwrap().reader,
                Some(ReaderStatus::Refused { refusal })
            );
        }
        assert_eq!(auto_status(&d), auto_before, "never call evidence");
        assert_eq!(recording(&d).reader_health, None);
        // Overdue: still the reason it gave, not "stopped reporting".
        lock(&d.shared.session).as_mut().unwrap().reader_issued =
            Instant::now().checked_sub(Duration::from_secs(11)).unwrap();
        let refused = Some(ReaderStatus::Refused {
            refusal: ReaderStartRefusal::Observe,
        });
        assert_eq!(recording(&d).reader, refused);
        // Another session, app, process or incarnation changes nothing.
        let untrusted = ReaderStartRefusal::Untrusted;
        for (request, want) in [
            (
                refuse(
                    "s-20200101-000000-dead",
                    &reader.0,
                    reader.1,
                    first,
                    untrusted,
                ),
                broscribe_core::lifecycle::STALE_SESSION,
            ),
            (
                refuse(&session, "teams", reader.1, first, untrusted),
                "invalid_input",
            ),
            (
                refuse(&session, &reader.0, reader.1 + 1, first, untrusted),
                "invalid_input",
            ),
            (
                refuse(&session, &reader.0, reader.1, first + 1, untrusted),
                IpcError::STALE_READER,
            ),
        ] {
            assert_eq!(code(&d, request).await, want);
            assert_eq!(recording(&d).reader, refused);
        }
        // The incarnation is still announced again, once per silent period.
        assert_eq!(announced(&sub), []);
        lock(&d.shared.session).as_mut().unwrap().reader_announced =
            Instant::now().checked_sub(Duration::from_secs(11)).unwrap();
        crate::readers::tick(&d.shared);
        assert_eq!(announced(&sub), [(reader.1, first)]);

        // A new incarnation clears it; a late report of the old one is stale.
        let attached = d
            .handle(Request::new(Call::ReaderAttach {
                session_id: session.clone(),
                reader_generation: first,
            }))
            .await
            .outcome
            .unwrap();
        let second = attached["reader_generation"].as_u64().unwrap();
        assert_eq!(recording(&d).reader, Some(ReaderStatus::Starting));
        assert_eq!(
            code(&d, refuse(&session, &reader.0, reader.1, first, untrusted)).await,
            IpcError::STALE_READER
        );
        assert_eq!(recording(&d).reader, Some(ReaderStatus::Starting));
        // A batch of the incarnation proves it started: the refusal goes and
        // a later one is stale.
        d.handle(refuse(
            &session,
            &reader.0,
            reader.1,
            second,
            ReaderStartRefusal::Observe,
        ))
        .await
        .outcome
        .unwrap();
        d.handle(reader_batch(
            &calls,
            &session,
            &reader,
            second,
            1,
            CallState::Active,
        ))
        .await
        .outcome
        .unwrap();
        assert_eq!(recording(&d).reader, Some(ReaderStatus::Reading));
        assert_eq!(
            code(&d, refuse(&session, &reader.0, reader.1, second, untrusted)).await,
            IpcError::STALE_READER
        );
        assert_eq!(recording(&d).reader, Some(ReaderStatus::Reading));
        // Paused: no reader runs, so nothing of it is refused.
        d.handle(Request::new(Call::RecordPause {
            session_id: session.clone(),
        }))
        .await
        .outcome
        .unwrap();
        let paused = current_reader(&d).1;
        assert_eq!(
            code(&d, refuse(&session, &reader.0, reader.1, paused, untrusted)).await,
            IpcError::STALE_READER
        );
        assert_eq!(recording(&d).reader, Some(ReaderStatus::Paused));
        assert!(d.shared.is_recording(), "a refusal never stops anything");
        d.finish().await;
    }

    /// NA35: a full identity registry reaches the state as the reader's
    /// typed incomplete cause from a batch of its current incarnation only,
    /// is never call evidence (an incomplete observation cannot end the
    /// call) and goes with its incarnation.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_identity_cap_is_reader_health_only_and_ends_with_its_incarnation() {
        use broscribe_readers::{CallState, IncompleteReason, ReaderHealth};
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, first) = current_reader(&d);
        let capped = ReaderHealth {
            incomplete: Some(IncompleteReason::IdentityCap),
            ..ReaderHealth::default()
        };
        let capped_batch = |generation, sequence| {
            let mut request = reader_batch(
                &calls,
                &session,
                &reader,
                generation,
                sequence,
                CallState::Unknown,
            );
            if let Call::ReaderEvents { batch, .. } = &mut request.call {
                batch.call_observation.complete = false;
                batch.health = capped.clone();
            }
            request
        };
        d.handle(capped_batch(first, 1)).await.outcome.unwrap();
        let recording = |d: &Daemon| d.state().recording.unwrap();
        assert_eq!(recording(&d).reader_health, Some(capped.clone()));
        let snapshot = d.subscription_snapshot();
        let Some(Event::State(snapshot)) = snapshot.first() else {
            panic!("a subscription starts with the state");
        };
        assert_eq!(
            snapshot.recording.as_ref().unwrap().reader_health,
            Some(capped.clone())
        );
        // The app still holds the mic: nothing ends the recording.
        assert!(calls.ticks_until_stopped(&d, 35).await.is_none());
        assert!(auto_status(&d).pending.is_none());
        let attached = d
            .handle(Request::new(Call::ReaderAttach {
                session_id: session.clone(),
                reader_generation: first,
            }))
            .await
            .outcome
            .unwrap();
        let second = attached["reader_generation"].as_u64().unwrap();
        assert_eq!(recording(&d).reader_health, None);
        assert_eq!(
            d.handle(capped_batch(first, 2))
                .await
                .outcome
                .unwrap_err()
                .code,
            IpcError::STALE_READER
        );
        assert_eq!(recording(&d).reader_health, None);
        d.handle(reader_batch(
            &calls,
            &session,
            &reader,
            second,
            1,
            CallState::Active,
        ))
        .await
        .outcome
        .unwrap();
        assert_eq!(recording(&d).reader_health, Some(ReaderHealth::default()));
        d.finish().await;
    }

    /// NA33/F3: a host that lost the answer of its `reader.attach` asks
    /// `request.status` for that request ID and learns the generation it
    /// was issued; the same request sent again is answered from the log,
    /// never issued a second time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_reader_attach_answer_is_reconciled_by_its_request_id() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (_, first) = current_reader(&d);
        let attach = Request::new(Call::ReaderAttach {
            session_id: session.clone(),
            reader_generation: first,
        });
        let issued = d.handle(attach.clone()).await.outcome.unwrap();
        let status = d
            .handle(Request::new(Call::RequestStatus {
                request_id: attach.id.clone(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(
            serde_json::from_value::<RequestState>(status).unwrap(),
            RequestState::Done {
                result: issued.clone()
            }
        );
        let again = d.handle(attach).await.outcome.unwrap();
        assert_eq!(again, issued);
        assert_eq!(
            Some(current_reader(&d).1),
            issued["reader_generation"].as_u64()
        );
        d.finish().await;
    }

    /// The reader's state after the check of `now`, 11 s later each time,
    /// with only `users` (process, app) on the microphone.
    fn looked_again(
        d: &Daemon,
        now: &mut Instant,
        users: &[(u32, &str)],
    ) -> Option<broscribe_ipc::ReaderStatus> {
        let users = users.iter().map(|(pid, app)| broscribe_platform::MicUser {
            pid: *pid,
            bundle_id: Some((*app).into()),
            ..Default::default()
        });
        d.set_reader_monitor(Arc::new(
            broscribe_platform::fakes::FakeMicUsageMonitor::new(users.collect()),
        ));
        *now += Duration::from_secs(11);
        crate::readers::tick_at(&d.shared, *now);
        d.state().recording.unwrap().reader
    }

    /// A linked call whose reader was not found at the start (the
    /// microphone list failed) gets it once the list shows its process:
    /// never a guess between two, and never while paused.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_linked_call_gets_the_reader_its_start_could_not_find() {
        use broscribe_ipc::ReaderStatus;
        const ZOOM: &str = "us.zoom.xos";
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        d.set_reader_monitor(Arc::new(
            broscribe_platform::fakes::FakeMicUsageMonitor::default(),
        ));
        let session_id = detected_zoom(&d, &calls).await;
        let mut now = Instant::now();
        assert_eq!(
            looked_again(&d, &mut now, &[]),
            Some(ReaderStatus::Unavailable)
        );
        assert_eq!(
            looked_again(&d, &mut now, &[(7, ZOOM), (8, ZOOM)]),
            Some(ReaderStatus::Unavailable)
        );
        let pause = Call::RecordPause {
            session_id: session_id.clone(),
        };
        d.handle(Request::new(pause)).await.outcome.unwrap();
        assert_eq!(
            looked_again(&d, &mut now, &[(7, ZOOM)]),
            Some(ReaderStatus::Paused)
        );
        let resume = Call::RecordResume { session_id };
        d.handle(Request::new(resume)).await.outcome.unwrap();
        assert_eq!(
            d.state().recording.unwrap().reader,
            Some(ReaderStatus::Unavailable)
        );
        assert_eq!(
            looked_again(&d, &mut now, &[(7, ZOOM), (7, ZOOM)]),
            Some(ReaderStatus::Starting)
        );
        assert_eq!(current_reader(&d).0.1, 7);
        d.finish().await;
    }

    /// A later call of the app a reminder named is not this recording's
    /// until it is linked, and a browser on the microphone may be on any
    /// site: neither gets a reader by itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unlinked_or_browser_call_never_gets_a_reader_later() {
        use broscribe_ipc::{AutoStopApp, ReaderStatus};
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        d.set_reader_monitor(Arc::new(
            broscribe_platform::fakes::FakeMicUsageMonitor::default(),
        ));
        let params = RecordStartParams {
            app: Some("zoom".into()),
            ..Default::default()
        };
        d.handle(Request::new(Call::RecordStart(params)))
            .await
            .outcome
            .unwrap();
        let mut now = Instant::now();
        assert_eq!(
            looked_again(&d, &mut now, &[(7, "us.zoom.xos")]),
            Some(ReaderStatus::Unavailable)
        );
        if let Some(active) = lock(&d.shared.session).as_mut() {
            let meet = AutoStopApp {
                app_id: "meet".into(),
                app_name: "Google Meet".into(),
            };
            active.auto_stop =
                crate::autostop::AutoStop::new(Some(meet), active.auto_stop.reader_generation());
        }
        assert_eq!(
            looked_again(&d, &mut now, &[(8, "com.microsoft.edgemac")]),
            Some(ReaderStatus::Unavailable)
        );
        d.finish().await;
    }

    /// A poll holds the detector while it reads the microphone and the
    /// windows. A start looks for its reader under the session lock: without
    /// an app it has nothing to wait for there.
    #[tokio::test]
    async fn a_reader_lookup_without_an_app_never_waits_for_a_detector_poll() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _calls = Calls::install(&d);
        let (send, answered) = std::sync::mpsc::channel();
        let poll = lock(&d.shared.detector);
        let s = Arc::clone(&d.shared);
        std::thread::spawn(move || send.send(crate::readers::resolve_for(&s, None, false)));
        let answer = answered.recv_timeout(Duration::from_secs(5));
        drop(poll);
        assert_eq!(answer, Ok(None));
        d.finish().await;
    }

    // The session becomes visible before start_recording publishes StartReader.
    // Wait for that event before advancing the recovery clock.
    async fn initial_reader(
        d: &Daemon,
        sub: &mut Subscriber,
        session: &str,
    ) -> ((String, u32), u64) {
        let current = current_reader(d);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Event::StartReader {
                    session_id,
                    app_id,
                    pid,
                    reader_generation,
                    ..
                } = sub.next().await.expect("the reader event stream is open")
                {
                    assert_eq!(session_id, session);
                    assert_eq!(((app_id, pid), reader_generation), current);
                    break;
                }
            }
        })
        .await
        .expect("the initial reader announcement");
        assert_eq!(announced(sub), [], "no duplicate initial reader");
        current
    }

    fn announced(sub: &Subscriber) -> Vec<(u32, u64)> {
        let mut starts = Vec::new();
        while let Some(event) = sub.try_next() {
            if let Event::StartReader {
                pid,
                reader_generation,
                ..
            } = event
            {
                starts.push((pid, reader_generation));
            }
        }
        starts
    }

    /// NA33/F3: an incarnation nothing was heard from (its host failed to
    /// start it or lost the attach answer and forgot it) is announced again
    /// once per silent period, naming the incarnation current now; one that
    /// sends batches is never announced again.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unheard_reader_incarnation_is_announced_again() {
        use broscribe_readers::CallState;
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let mut sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, generation) = initial_reader(&d, &mut sub, &session).await;
        // Every check runs at one instant: when the incarnation was issued
        // (and last announced). However long the test takes to get here,
        // "recently" and "silent for long" are decided against it alone.
        let now = lock(&d.shared.session).as_ref().unwrap().reader_announced;
        let silent_for_long = |d: &Daemon| {
            lock(&d.shared.session).as_mut().unwrap().reader_announced =
                now.checked_sub(Duration::from_secs(11)).unwrap();
        };
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [], "heard of recently");
        silent_for_long(&d);
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [(reader.1, generation)]);
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [], "once per silent period");

        d.handle(reader_batch(
            &calls,
            &session,
            &reader,
            generation,
            1,
            CallState::Active,
        ))
        .await
        .outcome
        .unwrap();
        silent_for_long(&d);
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [], "its reader runs");
        d.finish().await;
    }

    /// RT01/USR01 (REV02 runtime F1, native F2): a reader its host stopped
    /// after a failed snapshot, or abandoned without a word, is announced
    /// again — bounded, once per silent period, naming the incarnation
    /// current then — so the host restarts it through `reader.attach` as a
    /// new incarnation whose batches are evidence while the stopped one's
    /// are `stale_reader`. A reader whose heartbeats keep arriving is never
    /// announced again, and an announcement never issues an incarnation.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_or_abandoned_reader_is_announced_again_and_restarts_as_a_new_incarnation() {
        use broscribe_readers::{CallState, IncompleteReason, ReaderHealth};
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let mut sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (reader, first) = initial_reader(&d, &mut sub, &session).await;
        // Every check runs at one instant; batches are stamped on receipt,
        // never before it.
        let now = lock(&d.shared.session).as_ref().unwrap().reader_announced;
        let long_ago = now.checked_sub(Duration::from_secs(11)).unwrap();
        let announced_at = |d: &Daemon, at: Instant| {
            lock(&d.shared.session).as_mut().unwrap().reader_announced = at;
        };
        let batch = |generation, sequence, state, health: Option<IncompleteReason>| {
            let mut request = reader_batch(&calls, &session, &reader, generation, sequence, state);
            if let Call::ReaderEvents { batch, .. } = &mut request.call {
                batch.call_observation.complete = health.is_none();
                batch.health = ReaderHealth {
                    incomplete: health,
                    consecutive_failures: u32::from(health.is_some()),
                    ..ReaderHealth::default()
                };
            }
            request
        };

        // A reader sending heartbeats, even one backing off a transient
        // failure, is never announced again.
        for (sequence, state, health) in [
            (1, CallState::Active, None),
            (2, CallState::Unknown, Some(IncompleteReason::Transient)),
        ] {
            d.handle(batch(first, sequence, state, health))
                .await
                .outcome
                .unwrap();
            announced_at(&d, long_ago);
            crate::readers::tick_at(&d.shared, now);
            assert_eq!(announced(&sub), [], "its reader runs");
        }

        // The snapshot failed: the host stopped the reader and forgot it.
        announced_at(&d, now);
        d.handle(batch(
            first,
            3,
            CallState::Unknown,
            Some(IncompleteReason::Failed),
        ))
        .await
        .outcome
        .unwrap();
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(
            announced(&sub),
            [],
            "at most once per silent period since it was last announced"
        );
        announced_at(&d, long_ago);
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [(reader.1, first)]);
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [], "once per silent period");
        assert_eq!(
            current_reader(&d).1,
            first,
            "an announcement issues nothing"
        );

        // The host restarts it through `reader.attach`.
        let attached = d
            .handle(Request::new(Call::ReaderAttach {
                session_id: session.clone(),
                reader_generation: first,
            }))
            .await
            .outcome
            .unwrap();
        let second = attached["reader_generation"].as_u64().unwrap();
        assert!(second > first);
        assert_eq!(attached["app_id"], reader.0.as_str());
        assert_eq!(attached["pid"], reader.1);
        let late = d
            .handle(batch(first, 4, CallState::Active, None))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(late.code, IpcError::STALE_READER);
        let restarted = d
            .handle(batch(second, 1, CallState::Active, None))
            .await
            .outcome
            .unwrap();
        assert_eq!(restarted["call_state_usable"], true);
        announced_at(&d, long_ago);
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [], "the new reader runs");

        // A host that abandoned it without a word: silent for long.
        lock(&d.shared.session).as_mut().unwrap().reader_seen = Some((long_ago, true));
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [(reader.1, second)]);
        crate::readers::tick_at(&d.shared, now);
        assert_eq!(announced(&sub), [], "once per silent period");
        // A host that still ran it ignored the announcement: its next
        // heartbeat is the same incarnation's, still evidence.
        assert_eq!(current_reader(&d).1, second);
        let heartbeat = d
            .handle(batch(second, 2, CallState::Active, None))
            .await
            .outcome
            .unwrap();
        assert_eq!(heartbeat["call_state_usable"], true);
        d.finish().await;
    }

    /// A subscriber that lagged gets the authoritative snapshot (state and
    /// the current `start_reader`) right after `lagged`; other events are
    /// followed by nothing, and neither resets the reader incarnation.
    #[tokio::test(flavor = "multi_thread")]
    async fn lagged_subscribers_resync_without_resetting_the_reader() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        let (_, generation) = current_reader(&d);
        let resync = d.resync_after(&Event::Lagged { dropped: 3 });
        assert!(matches!(&resync[0], Event::State(state)
                if state.recording.as_ref().is_some_and(|r| r.session_id == session)));
        assert!(resync.iter().any(|e| matches!(
            e,
            Event::StartReader { session_id, reader_generation, .. }
                if *session_id == session && *reader_generation == generation
        )));
        assert!(
            d.resync_after(&Event::Meters {
                me_dbfs: -20.0,
                others_dbfs: -30.0,
            })
            .is_empty()
        );
        assert_eq!(current_reader(&d).1, generation);
        d.finish().await;
    }

    /// RT03: a detected Zoom recording the user relinked to the Teams call
    /// covers both: after Stop neither app is started again for the call
    /// just saved, until each releases the microphone.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_stop_after_relink_keeps_both_covered_apps_quiet() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let _sub = d.subscribe();
        let calls = Calls::install(&d);
        let session = detected_zoom(&d, &calls).await;
        calls.on_mic(&["zoom", "teams"]);
        calls.on_screen(&["zoom", "teams"]);
        calls.tick(&d).await;
        let generation = auto_status(&d).generation;
        d.handle(auto_stop(&session, generation, true, Some("teams")))
            .await
            .outcome
            .unwrap();
        assert_eq!(auto_status(&d).app.unwrap().app_id, "teams");
        d.handle(stop_active(&d)).await.outcome.unwrap();
        for app in ["zoom", "teams"] {
            assert_eq!(
                lock(&d.shared.detector).as_ref().unwrap().state(app),
                broscribe_detect::DetectState::Ignored,
                "{app}"
            );
        }
        for _ in 0..10 {
            calls.tick(&d).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!d.shared.is_recording());
        assert_eq!(lock(&engine.started).len(), 1);
        d.finish().await;
    }

    /// RT08: the reader is resolved by the rules the detector runs, so a
    /// broken `detect.toml` (detection fell back to its rules) never leaves
    /// a detected recording without its meeting reader.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_reader_follows_running_detector_rules_despite_a_broken_detect_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let _sub = d.subscribe();
        std::fs::create_dir_all(&d.shared.cfg.data_dir).unwrap();
        std::fs::write(
            d.shared.cfg.data_dir.join("detect.toml"),
            "version = 1\n[[apps]\nid = ",
        )
        .unwrap();
        assert!(broscribe_detect::DetectRules::load(&d.shared.cfg.data_dir).is_err());
        let calls = Calls::install(&d);
        detected_zoom(&d, &calls).await;
        let (reader, _) = current_reader(&d);
        assert_eq!(reader.1, 7, "the Zoom process on the mic");
        d.finish().await;
    }

    // ---- council corrections (A1, B1) ----

    /// A "Process now" meeting of `session` tagged `tags`.
    fn provisional_meeting(d: &Daemon, session: &str, tags: &[&str]) -> broscribe_core::MeetingId {
        let lib = &d.shared.lib;
        let mut meeting = broscribe_core::schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Recording,
            journal_started_at(d, session),
        );
        meeting.source_id = Some(format!("recording:{session}"));
        meeting.processing.status = schema::ProcessingStatus::Provisional;
        for tag in tags {
            meeting.add_tag(tag);
        }
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            let queue = Queue::open(tx.root())?;
            let id = queue.enqueue(tx, RECORD_PROVISIONAL_KIND, &format!("{session}@mic0"),
                json!({"session_id": session, "journal_dir": d.shared.cfg.journal_root().join(session)}))?;
            let reservation = queue.job_dir(&id).join(lifecycle::RECORD_MEETING_ID_FILE);
            broscribe_core::fsutil::write_atomic(&reservation, meeting.id.as_str().as_bytes())?;
            broscribe_core::ledger::Store::library(tx.root()).adopt(session, &meeting.id)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        meeting.id
    }

    /// Removing a tag after "Process now" records the removal on the
    /// provisional meeting, which the final pass keeps (no resurrection).
    #[tokio::test(flavor = "multi_thread")]
    async fn record_tag_removal_reaches_the_provisional_meeting() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        d.handle(Request::new(Call::RecordTag {
            tags: vec!["alpha".into()],
            session_id: session.clone(),
        }))
        .await
        .outcome
        .unwrap();
        let id = provisional_meeting(&d, &session, &["alpha"]);
        d.handle(Request::new(Call::RecordTag {
            tags: vec!["-alpha".into()],
            session_id: session.clone(),
        }))
        .await
        .outcome
        .unwrap();
        let meeting = d.shared.lib.load_meeting(&id).unwrap();
        assert!(meeting.effective_tags().is_empty());
        assert!(meeting.tags_removed.iter().any(|t| t == "alpha"));
        assert!(d.state().recording.unwrap().tags.is_empty());
        d.finish().await;
    }

    /// A rename through the CLI (shared service, then a refresh) racing a
    /// panel rename: the late refresh re-reads the files and never replays
    /// the older title over the newer edit.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_title_refresh_never_overwrites_a_newer_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        let id = provisional_meeting(&d, &session, &[]);
        let cli = lifecycle::set_meeting_title(
            &d.shared.lib,
            &d.shared.cfg.journal_root(),
            &id,
            "From the command line",
        )
        .unwrap();
        assert_eq!(cli.session_id.as_deref(), Some(session.as_str()));
        d.handle(title(&session, "From the panel"))
            .await
            .outcome
            .unwrap();
        // The CLI's notification arrives late.
        let out = d
            .handle(Request::new(Call::RecordTitleRefresh {
                session_id: session.clone(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(out["title"], "From the panel");
        assert_eq!(
            d.state().recording.unwrap().title.as_deref(),
            Some("From the panel")
        );
        let journal = d.shared.cfg.journal_root().join(&session);
        assert_eq!(
            lifecycle::read_session_title(&journal)
                .unwrap()
                .unwrap()
                .title,
            "From the panel"
        );
        assert_eq!(
            d.shared.lib.load_meeting(&id).unwrap().title.as_deref(),
            Some("From the panel")
        );
        let err = d
            .handle(Request::new(Call::RecordTitleRefresh {
                session_id: "s-20200101-000000-dead".into(),
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, lifecycle::STALE_SESSION);
        d.finish().await;
    }

    // ---- wave 2A runtime contracts ----

    /// RT12: a start opens its devices without the session mutex (status
    /// answers meanwhile, no other capture slips in) and is acknowledged
    /// only after they opened; a start cancelled meanwhile never becomes
    /// the active recording.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_start_opens_devices_outside_the_session_mutex_and_a_cancel_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let (opening_tx, opening_rx) = std::sync::mpsc::channel();
        let (open_tx, open_rx) = std::sync::mpsc::channel();
        let engine = Arc::new(Engine {
            start_gate: Mutex::new(Some((opening_tx, open_rx))),
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine);
        let starting = tokio::spawn({
            let d = d.clone();
            async move {
                d.handle(Request::new(
                    Call::RecordStart(RecordStartParams::default()),
                ))
                .await
            }
        });
        tokio::task::spawn_blocking(move || opening_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let state = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking({
                let d = d.clone();
                move || d.state()
            }),
        )
        .await
        .expect("status waited on a device")
        .unwrap();
        assert!(
            state.recording.is_none(),
            "not acknowledged before it opened"
        );
        let audio = d.handle(Request::new(Call::audio_check(1.0))).await;
        assert_eq!(audio.outcome.unwrap_err().code, IpcError::BUSY);
        cancel_start(&d.shared, "synthetic cancellation");
        open_tx.send(()).unwrap();
        let error = starting.await.unwrap().outcome.unwrap_err();
        assert_eq!(error.code, "capture_failed");
        assert!(d.state().recording.is_none());
        assert_eq!(final_jobs(tmp.path()), 0);
        assert!(!d.shared.checking_audio.load(Ordering::Acquire));
        // The next start is admitted as usual.
        start(&d).await;
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_start_with_an_unowned_file_is_fenced_from_recovery() {
        for block_discard in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (stop, release) = std::sync::mpsc::channel();
            let engine = Arc::new(Engine {
                stop_while_starting: Mutex::new(Some("disk_low")),
                stop_gate: Mutex::new(Some(release)),
                ..Default::default()
            });
            let d = daemon(tmp.path(), engine);
            let session = "s-20261117-100000-000a";
            *lock(&d.shared.next_session_id) = Some(session.into());
            let root = d.shared.cfg.journal_root();
            let dir = root.join(session);
            let obstacle = lifecycle::discard_intent_path(&root, session)
                .unwrap()
                .with_extension("fence");
            if block_discard {
                std::fs::create_dir_all(&obstacle).unwrap();
            }
            let starting = tokio::spawn({
                let d = d.clone();
                async move {
                    d.handle(call(Call::RecordStart(RecordStartParams::default())))
                        .await
                }
            });
            until("the cancelled start to enter stop", || {
                dir.join(journal::MANIFEST_FILE).is_file() && lock(&d.shared.starting).is_none()
            })
            .await;
            let foreign = dir.join("unrelated");
            std::fs::write(&foreign, b"keep").unwrap();
            stop.send(()).unwrap();
            assert_eq!(
                starting.await.unwrap().outcome.unwrap_err().code,
                "capture_failed"
            );
            if block_discard {
                std::fs::remove_dir(obstacle).unwrap();
                assert!(lock(&d.shared.unfenced_starts).is_empty());
                assert_eq!(
                    journal::load_manifest(&dir).unwrap().stop_reason.as_deref(),
                    Some("start_failed")
                );
            } else {
                // Run through cleanup even if the background attempt has not run yet.
                assert!(!discard_cleanup(&d.shared, session).unwrap());
                assert!(lifecycle::is_legacy_discard(&root, session).unwrap());
                assert!(lifecycle::publication_blocked(
                    d.shared.lib.root(),
                    &dir,
                    session
                ));
            }
            assert_eq!(std::fs::read(foreign).unwrap(), b"keep");
            let recovered = journal::recover_orphans(&root, d.shared.lib.root()).unwrap();
            assert_eq!(recovered.recovered.len(), 1);
            let recovery = queue_recovered(
                &d.shared,
                vec![StoppedSession {
                    session_id: session.into(),
                    journal_dir: dir,
                }],
            );
            assert!(recovery.ready.is_empty() && recovery.issues.is_empty());
            assert_eq!(final_jobs(tmp.path()), 0);
            d.finish().await;
        }
    }

    fn call(call: Call) -> Request {
        Request::new(call)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_shutdown_and_capture_start_share_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let id = start(&d).await;
        let refusal = d
            .handle(call(Call::ShutdownIfIdle))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refusal.code, IpcError::RECORDING_ACTIVE);
        assert_eq!(d.state().recording.unwrap().session_id, id);
        d.finish().await;

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let progress = broscribe_ipc::JobProgress {
            job_id: "synthetic".into(),
            kind: "transcribe".into(),
            meeting_id: None,
            phase: "started".into(),
            fraction: None,
            failure_attempt: None,
            message: None,
            retention_stop: None,
        };
        assert!(d.shared.reserve_job(progress.clone()));
        let refusal = d
            .handle(call(Call::ShutdownIfIdle))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refusal.code, IpcError::BUSY);
        lock(&d.shared.jobs).running = None;
        d.handle(call(Call::ShutdownIfIdle)).await.outcome.unwrap();
        assert!(!d.shared.reserve_job(progress));
        let refusal = d
            .handle(call(Call::RecordStart(RecordStartParams::default())))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refusal.code, IpcError::SHUTTING_DOWN);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restarted_agent_holds_stop_admission_with_queued_work() {
        let tmp = tempfile::tempdir().unwrap();
        let first = daemon(tmp.path(), Arc::new(Engine::default()));
        let id = enqueue(&first.shared.lib, "transcribe", "synthetic", json!({})).unwrap();
        first
            .handle(call(Call::ShutdownIfIdle))
            .await
            .outcome
            .unwrap();
        first.finish().await;
        drop(first);

        let restarted = daemon(tmp.path(), Arc::new(Engine::default()));
        let s = &restarted.shared;
        let queue = Queue::open(s.lib.root()).unwrap();
        let progress = broscribe_ipc::JobProgress {
            job_id: id.to_string(),
            kind: "transcribe".into(),
            meeting_id: None,
            phase: "started".into(),
            fraction: None,
            failure_attempt: None,
            message: None,
            retention_stop: None,
        };
        let client = restarted.connect();
        assert_eq!(
            client
                .handle(call(Call::LibrarySwitchAcquire))
                .await
                .outcome
                .unwrap_err()
                .code,
            IpcError::BUSY,
        );
        assert!(s.reserve_job(progress.clone()));
        assert_eq!(
            client
                .handle(call(Call::ShutdownAcquire))
                .await
                .outcome
                .unwrap_err()
                .code,
            IpcError::BUSY,
        );
        lock(&s.jobs).running = None;
        client
            .handle(call(Call::ShutdownAcquire))
            .await
            .outcome
            .unwrap();
        assert!(!s.reserve_job(progress.clone()));
        assert_eq!(
            restarted
                .handle(call(Call::RecordStart(RecordStartParams::default())))
                .await
                .outcome
                .unwrap_err()
                .code,
            IpcError::INSTALLING,
        );
        assert_eq!(queue.get(&id).unwrap().state, JobState::Queued);
        client.disconnect().await;
        assert!(s.reserve_job(progress));
        restarted.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn library_switch_checks_the_disk_queue_and_wakes_after_release() {
        use broscribe_core::queue::Next;

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let s = &d.shared;
        let client = d.connect();
        let queue = Queue::open(s.lib.root()).unwrap();
        let id = enqueue(&s.lib, "transcribe", "synthetic", json!({})).unwrap();
        assert_eq!(d.state().jobs.waiting, 0);
        let refusal = client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refusal.code, IpcError::BUSY, "an unscanned queued job");

        let lease = queue.claim(&s.lib, &id, s.probe.as_ref()).unwrap().unwrap();
        let refusal = client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refusal.code, IpcError::BUSY, "an external held job");
        s.lib
            .write(|tx| {
                lease.update_in(
                    tx,
                    Some(Next::Requeue {
                        not_before: Some(schema::now() + chrono::TimeDelta::hours(1)),
                    }),
                    |_| Ok(()),
                )
            })
            .unwrap();
        lease.release(&s.lib).unwrap();
        let refusal = client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(refusal.code, IpcError::BUSY, "a deferred job");

        s.lib
            .write(|tx| queue.set_state(tx, &id, JobState::Done, None))
            .unwrap();
        s.kick.notified().await; // Startup's wake.
        let acquired = client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap();
        let fence = acquired["fence"].as_u64().unwrap();
        client
            .handle(call(Call::InstallRelease { fence }))
            .await
            .outcome
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), s.kick.notified())
            .await
            .unwrap();
        client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap();
        drop(client);
        tokio::time::timeout(Duration::from_secs(1), s.kick.notified())
            .await
            .unwrap();
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parity_library_switch_admission_waits_and_fences_new_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let progress = broscribe_ipc::JobProgress {
            job_id: "synthetic-job".into(),
            kind: "transcribe".into(),
            meeting_id: None,
            phase: "started".into(),
            fraction: Some(0.0),
            failure_attempt: None,
            message: None,
            retention_stop: None,
        };
        let client = d.connect();
        assert!(d.shared.reserve_job(progress.clone()));
        let busy = client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(busy.code, IpcError::BUSY);
        lock(&d.shared.jobs).running = None;
        let result = client
            .handle(call(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap();
        let fence = result["fence"].as_u64().unwrap();
        assert!(!d.shared.reserve_job(progress.clone()));
        let capture = d
            .handle(call(Call::RecordStart(RecordStartParams::default())))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(capture.code, IpcError::INSTALLING);
        assert_eq!(
            client
                .handle(call(Call::InstallConfirm { fence }))
                .await
                .outcome
                .unwrap_err()
                .code,
            IpcError::ADMISSION_LOST
        );
        client.disconnect().await;
        assert!(d.shared.reserve_job(progress));
        d.finish().await;
    }

    /// SH23: an admission binds to its connection, refuses every capture
    /// start while held, and ends with that connection unless confirmed;
    /// it is refused while a recording runs or is not saved yet.
    #[tokio::test(flavor = "multi_thread")]
    async fn install_admission_fences_every_capture_and_ends_with_its_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let unbound = d.handle(call(Call::InstallAcquire)).await;
        assert_eq!(unbound.outcome.unwrap_err().code, IpcError::INVALID_REQUEST);
        let holder = d.connect();
        let fence = holder
            .handle(call(Call::InstallAcquire))
            .await
            .outcome
            .unwrap()["fence"]
            .as_u64()
            .unwrap();
        assert_eq!(
            d.state().install,
            Some(broscribe_ipc::InstallHold {
                fence,
                durable: false
            })
        );
        for capture in [
            Call::RecordStart(RecordStartParams::default()),
            Call::audio_check(1.0),
            Call::CaptureSample {
                session: "sample-1".into(),
                seconds: 1.0,
                purpose: "enrollment".into(),
            },
            Call::PermissionsRequest {
                permission: "microphone".into(),
            },
        ] {
            let method = capture.method();
            let out = d.handle(call(capture)).await.outcome.unwrap_err();
            assert_eq!(out.code, IpcError::INSTALLING, "{method}");
        }
        let second = d.connect().handle(call(Call::InstallAcquire)).await;
        assert_eq!(second.outcome.unwrap_err().code, IpcError::BUSY);
        holder.disconnect().await;
        assert_eq!(d.state().install, None);
        let lost = d.handle(call(Call::InstallConfirm { fence })).await;
        assert_eq!(lost.outcome.unwrap_err().code, IpcError::ADMISSION_LOST);
        let session = start(&d).await;
        let updater = d.connect();
        let refused = updater.handle(call(Call::InstallAcquire)).await;
        assert_eq!(
            refused.outcome.unwrap_err().code,
            IpcError::RECORDING_ACTIVE
        );
        d.handle(stop_active(&d)).await.outcome.unwrap();
        assert!(d.state().stopped.iter().any(|r| r.session_id == session));
        let unsaved = updater.handle(call(Call::InstallAcquire)).await;
        assert_eq!(
            unsaved.outcome.unwrap_err().code,
            IpcError::RECORDING_ACTIVE
        );
        d.finish().await;
    }

    /// SH23: a stop held between its capture closing and its pending-save
    /// row (neither active nor listed yet) still refuses install admission;
    /// the row then keeps refusing it until the recording is saved.
    #[tokio::test(flavor = "multi_thread")]
    async fn install_admission_is_refused_across_a_stops_handover() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        let (reached_tx, reached) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *lock(&d.shared.stop_handover.0) = Some((reached_tx, release_rx));
        let stop = stop_active(&d);
        let stopping = {
            let d = d.clone();
            tokio::spawn(async move { d.handle(stop).await })
        };
        tokio::task::spawn_blocking(move || reached.recv())
            .await
            .unwrap()
            .unwrap();
        let state = d.state();
        assert!(state.recording.is_none());
        assert!(!state.stopped.iter().any(|r| r.session_id == session));
        let updater = d.connect();
        let handover = updater.handle(call(Call::InstallAcquire)).await;
        assert_eq!(
            handover.outcome.unwrap_err().code,
            IpcError::RECORDING_ACTIVE
        );
        assert_eq!(d.state().install, None);
        release.send(()).unwrap();
        stopping.await.unwrap().outcome.unwrap();
        assert!(d.state().stopped.iter().any(|r| r.session_id == session));
        let unsaved = updater.handle(call(Call::InstallAcquire)).await;
        assert_eq!(
            unsaved.outcome.unwrap_err().code,
            IpcError::RECORDING_ACTIVE
        );
        d.finish().await;
    }

    /// The next state event whose recording health is `want`.
    async fn health_shown(sub: &mut Subscriber, want: &broscribe_ipc::CaptureHealth) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match sub.next().await {
                    Some(Event::State(state))
                        if state.recording.as_ref().map(|r| &r.health) == Some(want) =>
                    {
                        return;
                    }
                    Some(_) => {}
                    None => panic!("the subscription ended"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no state showed {want:?}"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn denied_capture_permission_is_reported_and_rechecked_without_prompting() {
        use broscribe_ipc::{CapturePermission, Track};
        use broscribe_platform::devices::FakeDeviceInfo;
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let daemon = daemon(tmp.path(), engine.clone());
        let devices = Arc::new(FakeDeviceInfo::default());
        lock(&devices.permissions).extend([
            ("microphone".into(), "denied".into()),
            ("system_audio".into(), "granted".into()),
        ]);
        {
            *lock(&daemon.shared.devices) = devices.clone();
        }
        let session = start(&daemon).await;
        let started = daemon.state();
        assert!(started.access.denied(Track::Mic));
        assert_eq!(started.access.system_audio, CapturePermission::Granted);
        assert_eq!(started.recording.unwrap().health.tracks.len(), 2);
        assert_eq!(lock(&devices.permissions)["microphone"], "denied");
        let mut subscription = daemon.subscribe();
        lock(&devices.permissions).insert("microphone".into(), "granted".into());
        lock(&engine.events)
            .clone()
            .unwrap()
            .notice(CaptureNotice::HealthChanged);
        let rechecked = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(Event::State(state)) = subscription.next().await
                    && state.access.microphone == CapturePermission::Granted
                {
                    break state;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(rechecked.recording.unwrap().session_id, session);
    }

    /// RT21: capture health changes reach subscribers on their own, with no
    /// command or other state change: losses and a disk warning, then the
    /// warning clearing once space was freed.
    #[tokio::test(flavor = "multi_thread")]
    async fn capture_health_changes_reach_subscribers_on_their_own() {
        use broscribe_ipc::{CaptureHealth, DiskHealth, DiskLevel};
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let session_id = start(&d).await;
        let mut sub = d.subscribe();
        let events = lock(&engine.events).clone().unwrap();
        let mut lossy = CaptureHealth::starting();
        let pause = broscribe_core::schema::TrackPause {
            track: broscribe_core::schema::TrackRole::System,
            from_s: 7.0,
            to_s: None,
        };
        lossy.track_pauses.push(pause);
        lossy.tracks[0].dropped_frames = 480;
        lossy.disk = Some(DiskHealth {
            free_bytes: 900 << 20,
            headroom_s: 1_500.0,
            level: DiskLevel::Warning,
        });
        *lock(&engine.health) = Some(lossy.clone());
        events.notice(CaptureNotice::HealthChanged);
        health_shown(&mut sub, &lossy).await;
        let freed = CaptureHealth {
            track_pauses: vec![broscribe_core::schema::TrackPause {
                to_s: Some(9.5),
                ..pause
            }],
            disk: Some(DiskHealth {
                free_bytes: 50 << 30,
                headroom_s: 90_000.0,
                level: DiskLevel::Ok,
            }),
            ..lossy
        };
        *lock(&engine.health) = Some(freed.clone());
        events.notice(CaptureNotice::HealthChanged);
        health_shown(&mut sub, &freed).await;
        let result = d
            .handle(Request::new(Call::RecordLive { session_id }))
            .await;
        assert_eq!(
            result.outcome.unwrap()["track_pauses"],
            json!(freed.track_pauses)
        );
        d.finish().await;
    }

    /// The sentence of each stop code the recorder emits
    /// (`broscribe-capture/src/session.rs`), with a cause as that code
    /// carries one.
    const STOP_SENTENCES: [(&str, &str); 7] = [
        (
            "disk_low",
            "The disk is almost full, so recording stopped to protect what was already \
             recorded. Free some space to record again.",
        ),
        (
            "disk_check_failed",
            "BroScribe couldn't check free disk space, so recording stopped to protect what \
             was already recorded.",
        ),
        (
            "capture_device_unavailable",
            "The microphone or audio output was disconnected. What was recorded until then \
             is kept.",
        ),
        (
            "capture_incomplete",
            "Some audio may be missing at the end of the recording. The audio received was saved.",
        ),
        (
            "journal_error: writing /synthetic/journal/mic/7.f32: No space left on device \
             (os error 28)",
            "BroScribe couldn't write the recording to disk. What was written until then is \
             kept. Check that the library folder is still available.",
        ),
        (
            "start_failed",
            "The audio devices didn't start, so nothing was recorded. Try again, or choose \
             another microphone in Settings.",
        ),
        (
            "owner_gone",
            "Recording stopped unexpectedly. What was recorded until then is kept.",
        ),
    ];

    /// The codes a recording that started can stop with, and so the only
    /// ones that reach the "Recording stopped" notice. The recorder sets
    /// `start_failed` only before its session is admitted, and then fails
    /// the start instead of stopping it: it removes the journal and
    /// announces nothing (broscribe-capture's recorder tests, and
    /// [`a_start_that_fails_is_not_announced_as_a_stop`] here). `owner_gone`
    /// needs the session's owner to let go of it without a stop, which
    /// dropping a `RecorderSession` never does. Both keep their sentence
    /// ([`STOP_SENTENCES`]) without a path to this notice.
    const STOPS_WHILE_RECORDING: [&str; 5] = [
        "disk_low",
        "disk_check_failed",
        "capture_device_unavailable",
        "capture_incomplete",
        "journal_error",
    ];

    /// The code of a stop reason: what precedes its cause, if it has one.
    fn stop_code(reason: &str) -> &str {
        reason.split_once(':').map_or(reason, |(code, _)| code)
    }

    /// WRT-01: every stop code has its sentence, and no sentence shows a code.
    #[test]
    fn every_stop_reason_is_said_in_words() {
        for (reason, sentence) in STOP_SENTENCES {
            assert_eq!(stop_notice(reason).1, sentence, "{reason}");
        }
        // A journal error reads the same whatever its cause, or without one.
        let journal = stop_notice("journal_error: synthetic").1;
        for reason in ["journal_error", "journal_error:", "journal_error:no space"] {
            assert_eq!(stop_notice(reason).1, journal, "{reason}");
        }
        // Anything else, a manual stop's own code included, is the general
        // sentence: there is no fallback to the code.
        let unknown = stop_notice("owner_gone").1;
        let unknowns = [
            "",
            "user",
            "synthetic_new_code",
            "synthetic_new_code: with a cause",
            "journal_errors",
            "Disk_Low",
            " disk_low",
            "error: synthetic",
        ];
        for reason in unknowns {
            assert_eq!(stop_notice(reason).1, unknown, "{reason:?}");
            assert_eq!(stop_notice(reason).0, "");
        }
        let reasons = STOP_SENTENCES.iter().map(|(reason, _)| *reason);
        for reason in reasons.chain(unknowns) {
            let text = stop_notice(reason).1;
            assert!(text.ends_with('.'), "{text}");
            // No code, cause or other machine text.
            for raw in ["_", "error:", "os error", "/synthetic", "No space left"] {
                assert!(!text.contains(raw), "{reason:?} shows {raw:?}: {text}");
            }
            let code = stop_code(reason).trim();
            assert!(
                code.is_empty() || !text.contains(code),
                "{reason:?} shows its code: {text}"
            );
        }
        // Only a start that failed keeps nothing, and only it says so.
        for (reason, sentence) in STOP_SENTENCES {
            assert_eq!(
                sentence.contains("nothing was recorded"),
                reason == "start_failed",
                "{reason}"
            );
        }
    }

    /// WRT-01: the sentences cover exactly the codes the recorder can stop
    /// with, read from its source, so a new code is given its own sentence
    /// (or the general one on purpose) instead of falling through unseen.
    #[test]
    fn stop_sentences_cover_the_codes_the_recorder_emits() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../broscribe-capture/src/session.rs");
        let source = std::fs::read_to_string(&path).unwrap();
        let mut emitted = std::collections::BTreeSet::new();
        for assigned in source.split("stopped_reason = Some(").skip(1) {
            let literal = assigned.split('"').nth(1).expect("a reason literal");
            emitted.insert(stop_code(literal).to_owned());
        }
        let known: std::collections::BTreeSet<String> = STOP_SENTENCES
            .iter()
            .map(|(reason, _)| stop_code(reason).to_owned())
            .collect();
        assert_eq!(emitted, known);
        // Each is a stop of a recording that started, or one of the two that
        // never reach the notice.
        let reaching: std::collections::BTreeSet<String> = STOPS_WHILE_RECORDING
            .iter()
            .chain(&["start_failed", "owner_gone"])
            .map(|code| (*code).to_owned())
            .collect();
        assert_eq!(emitted, reaching);
    }

    /// What `tracing` wrote on this thread while `run` ran.
    fn logged(run: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                lock(&self.0).extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let lines = Lines::default();
        let sink = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        String::from_utf8(lock(&lines.0).clone()).unwrap()
    }

    /// WRT-01: a recording whose capture stops on its own is closed and
    /// queued for its final transcript, its code goes to the log (for
    /// Diagnostics), and the one "Recording stopped" notice says why in
    /// words. Having no action and no meeting, the notice is never listed
    /// as pending, so no state snapshot withdraws it. Only the codes such a
    /// recording can stop with are sent ([`STOPS_WHILE_RECORDING`]).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_capture_that_stops_on_its_own_is_announced_in_words() {
        let stops: Vec<_> = STOP_SENTENCES
            .into_iter()
            .filter(|(reason, _)| STOPS_WHILE_RECORDING.contains(&stop_code(reason)))
            .collect();
        assert_eq!(stops.len(), STOPS_WHILE_RECORDING.len());
        for (reason, sentence) in stops {
            let tmp = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::default());
            let d = daemon(tmp.path(), engine.clone());
            let session = start(&d).await;
            let sub = d.subscribe();
            let events = lock(&engine.events).clone().unwrap();
            let log = logged(|| {
                events.notice(CaptureNotice::Stopped {
                    reason: reason.into(),
                });
            });
            assert!(log.contains(&format!("capture stopped: {reason}")), "{log}");
            let mut shown = Vec::new();
            until("the stop notice", || {
                shown.extend(notices(&sub));
                !shown.is_empty()
            })
            .await;
            assert_eq!(shown.len(), 1, "{shown:?}");
            let notice = &shown[0];
            assert_eq!(
                notice.title,
                broscribe_platform_native::NativePlatform::notification_title(
                    "Recording Stopped",
                    "Recording stopped"
                )
            );
            assert_eq!(notice.body, sentence);
            assert_eq!(
                notice.notice,
                Some(NoticeKind::RecordingStopped {
                    code: stop_code(reason).into()
                })
            );
            assert!(!notice.body.contains(stop_code(reason)), "{notice:?}");
            assert!(notice.id.starts_with("stopped-"), "{notice:?}");
            assert!(notice.actions.is_empty() && notice.meeting_id.is_none());
            // Closed and queued like a stop the user asked for.
            let state = d.state();
            assert!(state.recording.is_none());
            assert_eq!(state.stopped.len(), 1);
            assert_eq!(state.stopped[0].session_id, session);
            assert_eq!(
                state.stopped[0].stop_reason.as_deref(),
                Some(stop_code(reason))
            );
            assert_eq!(final_jobs(tmp.path()), 1, "{reason}");
            assert!(state.pending_notifications.is_empty());
            d.shared.publish_state();
            assert!(d.state().pending_notifications.is_empty());
            assert!(notices(&sub).is_empty(), "announced once");
            d.finish().await;
        }
    }

    /// WRT-01: a start that fails is never announced as a stop, so
    /// `start_failed`'s sentence is not shown for it. When the devices don't
    /// start, the recorder fails the start itself, which the engine's
    /// refusal stands for here; and a capture that stops on its own before
    /// its start is committed fails that start. Either way the caller gets
    /// the error, and nothing is kept or queued.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_that_fails_is_not_announced_as_a_stop() {
        let record = || Request::new(Call::RecordStart(RecordStartParams::default()));
        let nothing_kept = |d: &Daemon, tmp: &std::path::Path| {
            let state = d.state();
            assert!(state.recording.is_none());
            assert!(state.stopped.is_empty());
            assert_eq!(final_jobs(tmp), 0);
        };
        // The devices don't start.
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine {
            fail: true,
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine);
        let sub = d.subscribe();
        assert!(d.handle(record()).await.outcome.is_err());
        nothing_kept(&d, tmp.path());
        assert!(notices(&sub).is_empty());
        d.finish().await;
        // The capture stops on its own while the start is still committing.
        for code in STOPS_WHILE_RECORDING {
            let tmp = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::default());
            *lock(&engine.stop_while_starting) = Some(code);
            let d = daemon(tmp.path(), engine.clone());
            let sub = d.subscribe();
            let error = d.handle(record()).await.outcome.unwrap_err();
            assert_eq!(error.code, "capture_failed", "{code}");
            nothing_kept(&d, tmp.path());
            assert!(notices(&sub).is_empty(), "{code}");
            // The slot is free again: the next start is admitted.
            start(&d).await;
            d.finish().await;
        }
    }

    /// SH23: a confirmed admission survives its connection and the agent
    /// restart its replacement causes; no capture opens until it is
    /// released, and fences keep growing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_confirmed_install_admission_outlives_a_restart_until_released() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let holder = d.connect();
        let fence = holder
            .handle(call(Call::InstallAcquire))
            .await
            .outcome
            .unwrap()["fence"]
            .as_u64()
            .unwrap();
        let confirmed = holder
            .handle(call(Call::InstallConfirm { fence }))
            .await
            .outcome
            .unwrap();
        assert_eq!(confirmed["durable"], true);
        drop(holder);
        d.finish().await;
        drop(d);
        let restarted = daemon(tmp.path(), Arc::new(Engine::default()));
        assert_eq!(
            restarted.state().install,
            Some(broscribe_ipc::InstallHold {
                fence,
                durable: true
            })
        );
        let start_refused = restarted
            .handle(call(Call::RecordStart(RecordStartParams::default())))
            .await;
        assert_eq!(
            start_refused.outcome.unwrap_err().code,
            IpcError::INSTALLING
        );
        let stale = restarted
            .handle(call(Call::InstallRelease { fence: fence + 1 }))
            .await;
        assert_eq!(stale.outcome.unwrap_err().code, IpcError::ADMISSION_LOST);
        restarted
            .handle(call(Call::InstallRelease { fence }))
            .await
            .outcome
            .unwrap();
        start(&restarted).await;
        restarted
            .handle(stop_active(&restarted))
            .await
            .outcome
            .unwrap();
        restarted.finish().await;
    }

    fn exhaust_final_job(d: &Daemon, session: &str) -> (Queue, JobId, StoppedRecordingState) {
        let queue = Queue::open(d.shared.lib.root()).unwrap();
        let id = JobId::for_key(RECORD_FINAL_KIND, session);
        let fail = format!(
            "{} {}",
            broscribe_core::activity::FINAL_SAVE_MISSING_CAPTURE,
            broscribe_core::activity::FINAL_SAVE_AUDIO_MISSING,
        );
        for _ in 0..d.shared.cfg.max_attempts {
            let lease = queue
                .claim(&d.shared.lib, &id, d.shared.probe.as_ref())
                .unwrap()
                .unwrap();
            lease.fail(&d.shared.lib, &fail).unwrap();
            lease.release(&d.shared.lib).unwrap();
        }
        let failed = StoppedRecordingState::Failed { error: Some(fail) };
        (queue, id, failed)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn r76_record_retry_without_journal_follows_the_final_job() {
        use broscribe_core::queue::JobState;

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        d.handle(stop_active(&d)).await.outcome.unwrap();
        let meeting = saved_meeting(&d, &session);
        std::fs::rename(
            d.shared.cfg.journal_root().join(&session),
            tmp.path().join("offline-journal"),
        )
        .unwrap();
        let (queue, id, failed) = exhaust_final_job(&d, &session);
        assert!(set_stopped_states(
            &d.shared,
            &HashMap::from([(session.clone(), failed.clone())]),
            u64::MAX,
        ));
        refresh_stopped(&d.shared);
        assert!(d.state().saved.is_empty());
        assert_eq!(d.state().stopped[0].state, failed);
        d.finish().await;

        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        assert_eq!(d.state().stopped[0].state, failed);
        assert!(d.state().saved.is_empty());
        use broscribe_core::activity::{RecordingSessionLookup, RecordingSessionState};
        let activity = broscribe_core::activity::snapshot_with_recording_sessions(
            &d.shared.lib,
            d.shared.probe.as_ref(),
            schema::now(),
            |id| {
                let state = d.state();
                let mut stopped = state.stopped.iter().filter(|entry| entry.session_id == id);
                if stopped.any(|entry| matches!(entry.state, StoppedRecordingState::Failed { .. }))
                {
                    RecordingSessionLookup::Stopped(RecordingSessionState {
                        retryable: true,
                        ..Default::default()
                    })
                } else {
                    RecordingSessionLookup::Unavailable
                }
            },
        )
        .unwrap();
        assert!(activity.items.iter().any(|item| {
            item.id == id.as_str()
                && item
                    .actions
                    .iter()
                    .any(|action| action.verb == broscribe_core::activity::ActivityVerb::Retry)
        }));
        let retry = || {
            call(Call::RecordRetry {
                session_id: session.clone(),
                request_id: broscribe_ipc::RequestId::random(),
            })
        };
        let reservation = queue.job_dir(&id).join(lifecycle::RECORD_MEETING_ID_FILE);
        let original = std::fs::read(&reservation).unwrap();
        std::fs::remove_file(&reservation).unwrap();
        assert_eq!(
            d.handle(retry()).await.outcome.unwrap_err().code,
            lifecycle::STALE_SESSION
        );
        assert_eq!(queue.get(&id).unwrap().state, JobState::Failed);
        std::fs::write(&reservation, original).unwrap();
        let out = d.handle(retry()).await.outcome.unwrap();
        assert_eq!(out["job_id"], json!(id));
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
        refresh_stopped(&d.shared);
        assert!(d.state().saved.is_empty());
        assert_eq!(
            d.state().stopped[0].state,
            StoppedRecordingState::Queued { ahead: 0 }
        );
        assert_eq!(
            d.handle(retry()).await.outcome.unwrap_err().code,
            IpcError::NOT_RETRYABLE
        );

        let lease = queue
            .claim(&d.shared.lib, &id, d.shared.probe.as_ref())
            .unwrap()
            .unwrap();
        lease
            .commit(&d.shared.lib, JobState::Done, |_, _| Ok(()))
            .unwrap();
        lease.release(&d.shared.lib).unwrap();
        refresh_stopped(&d.shared);
        assert!(d.state().stopped.is_empty());
        assert_eq!(d.state().saved[0].meeting_id, meeting.to_string());
        d.finish().await;
    }

    /// A50-1/A50-2: a journal folder left without its manifest, or a kept
    /// journal with its saved marker, follows the final job like an absent
    /// one: the failed row stays (also after a restart), Retry queues the
    /// job, and Saved shows only once the job is done.
    #[tokio::test(flavor = "multi_thread")]
    async fn r77_record_retry_with_leftover_journal_follows_the_final_job() {
        use broscribe_core::queue::JobState;

        for marked in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let d = daemon(tmp.path(), Arc::new(Engine::default()));
            let session = start(&d).await;
            d.handle(stop_active(&d)).await.outcome.unwrap();
            let meeting = saved_meeting(&d, &session);
            let dir = d.shared.cfg.journal_root().join(&session);
            if marked {
                std::fs::write(dir.join("restore-note.txt"), b"note").unwrap();
                let held = d
                    .shared
                    .lib
                    .write(|tx| lifecycle::finish_saved_journal(tx, &dir, &session, Some(&meeting)))
                    .unwrap();
                assert!(!held.is_empty());
                assert!(retained_saved(&dir));
            } else {
                std::fs::rename(&dir, tmp.path().join("offline-journal")).unwrap();
                std::fs::create_dir(&dir).unwrap();
                std::fs::write(dir.join("restore-note.txt"), b"note").unwrap();
            }
            let (queue, id, failed) = exhaust_final_job(&d, &session);
            set_stopped_states(
                &d.shared,
                &HashMap::from([(session.clone(), failed.clone())]),
                u64::MAX,
            );
            refresh_stopped(&d.shared);
            assert!(d.state().saved.is_empty(), "{marked}");
            assert_eq!(d.state().stopped[0].state, failed, "{marked}");
            d.finish().await;

            let d = daemon(tmp.path(), Arc::new(Engine::default()));
            assert!(d.state().saved.is_empty(), "{marked}");
            assert_eq!(d.state().stopped[0].state, failed, "{marked}");
            let out = d
                .handle(call(Call::RecordRetry {
                    session_id: session.clone(),
                    request_id: broscribe_ipc::RequestId::random(),
                }))
                .await
                .outcome
                .unwrap();
            assert_eq!(out["job_id"], json!(id), "{marked}");
            let job = queue.get(&id).unwrap();
            assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
            refresh_stopped(&d.shared);
            assert!(d.state().saved.is_empty(), "{marked}");

            let lease = queue
                .claim(&d.shared.lib, &id, d.shared.probe.as_ref())
                .unwrap()
                .unwrap();
            lease
                .commit(&d.shared.lib, JobState::Done, |_, _| Ok(()))
                .unwrap();
            lease.release(&d.shared.lib).unwrap();
            refresh_stopped(&d.shared);
            assert!(d.state().stopped.is_empty(), "{marked}");
            assert_eq!(d.state().saved[0].meeting_id, meeting.to_string());
            assert_eq!(
                std::fs::read(dir.join("restore-note.txt")).unwrap(),
                b"note"
            );
            d.finish().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn r77_save_conflict_notification_names_the_published_meeting_when_available() {
        use broscribe_ipc::recording_words::{
            RECORDING_FOLDER_CONFLICT, RECORDING_REFERENCE_UNMATCHED,
        };

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        for (cause, published_title) in [
            (RECORDING_FOLDER_CONFLICT, None),
            (RECORDING_REFERENCE_UNMATCHED, Some("Published title")),
        ] {
            let session = start(&d).await;
            d.handle(title(&session, "Capture title"))
                .await
                .outcome
                .unwrap();
            d.handle(stop_active(&d)).await.outcome.unwrap();
            if let Some(title) = published_title {
                let id = saved_meeting(&d, &session);
                d.shared
                    .lib
                    .write(|tx| {
                        let mut meeting = tx.load_meeting(&id)?;
                        meeting.title = Some(title.into());
                        tx.save_meeting(&meeting)
                    })
                    .unwrap();
            }
            let failed = StoppedRecordingState::Failed {
                error: Some(format!("{cause}\n/synthetic/private/path")),
            };
            assert!(set_stopped_states(
                &d.shared,
                &HashMap::from([(session.clone(), failed)]),
                u64::MAX,
            ));
            let state = d.state();
            let notice = state
                .pending_notifications
                .iter()
                .find(|notice| notice.id == format!("failed-{session}"))
                .unwrap();
            let expected_title = published_title.unwrap_or("Capture title");
            assert_eq!(notice.title, "Couldn't save recording");
            assert_eq!(
                notice.notice,
                Some(NoticeKind::SaveConflict {
                    title: Some(expected_title.into()),
                    cause: cause.into(),
                })
            );
            assert_eq!(
                notice.body,
                format!(
                    "BroScribe couldn't save “{expected_title}”. {cause} The recording is kept."
                )
            );
        }
        d.finish().await;
    }

    /// RT24: a stopped recording whose processing failed for good is never
    /// retried on its own; `record.retry` restarts its final job with fresh
    /// attempts, and only then.
    #[tokio::test(flavor = "multi_thread")]
    async fn record_retry_restarts_only_a_final_job_failed_for_good() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = start(&d).await;
        d.handle(stop_active(&d)).await.outcome.unwrap();
        let retry = |session: &str| {
            call(Call::RecordRetry {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
            })
        };
        let queued = d.handle(retry(&session)).await;
        assert_eq!(queued.outcome.unwrap_err().code, IpcError::NOT_RETRYABLE);
        let library = tmp.path().join("library");
        let queue = Queue::open(&library).unwrap();
        let id = JobId::for_key(RECORD_FINAL_KIND, &session);
        let probe = broscribe_platform::fakes::FakeProcessProbe::new(std::process::id());
        for _ in 0..d.shared.cfg.max_attempts {
            let lease = queue.claim(&d.shared.lib, &id, &probe).unwrap().unwrap();
            lease.fail(&d.shared.lib, "synthetic failure").unwrap();
            lease.release(&d.shared.lib).unwrap();
        }
        // The scheduler shows it failed for good.
        let failed = StoppedRecordingState::Failed {
            error: Some("decode error: /synthetic/journal".into()),
        };
        assert!(set_stopped_states(
            &d.shared,
            &HashMap::from([(session.clone(), failed.clone())]),
            u64::MAX,
        ));
        assert_eq!(d.state().stopped[0].state, failed);
        let notice_id = format!("failed-{session}");
        let state = d.state();
        let notice = state
            .pending_notifications
            .iter()
            .find(|notice| notice.id == notice_id)
            .unwrap();
        assert!(notice.actions.is_empty());
        assert_eq!(
            notice.body,
            "BroScribe couldn't transcribe “Untitled meeting”. Its saved data couldn't be read. The recording is kept."
        );
        assert_eq!(
            d.state()
                .pending_notifications
                .iter()
                .filter(|notice| notice.id == notice_id)
                .count(),
            1,
        );
        assert!(!set_stopped_states(
            &d.shared,
            &HashMap::from([(session.clone(), failed)]),
            u64::MAX,
        ));
        let out = d.handle(retry(&session)).await.outcome.unwrap();
        assert_eq!(out["job_id"], json!(id));
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
        assert_eq!(
            d.state().stopped[0].state,
            StoppedRecordingState::Queued { ahead: 0 }
        );
        assert!(
            d.state()
                .pending_notifications
                .iter()
                .all(|notice| notice.id != notice_id)
        );
        let unknown = d.handle(retry("s-20200101-000000-dead")).await;
        assert_eq!(unknown.outcome.unwrap_err().code, lifecycle::STALE_SESSION);
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn r58_legacy_journal_resolution_and_manual_folder_retirement() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let root = d.shared.cfg.journal_root();
        let library = d.shared.lib.root();
        let other = Library::open(tmp.path().join("elsewhere")).unwrap();
        let legacy = "s-20260101-000000-abcd";
        let foreign = "s-20260101-000001-abcd";
        let make_journal = |session, library_root| {
            journal::JournalWriter::create(
                &root,
                session,
                journal::SessionMeta {
                    library_root,
                    ..Default::default()
                },
                5.0,
                std::process::id(),
            )
            .unwrap()
            .dir()
            .to_path_buf()
        };
        let legacy_dir = make_journal(legacy, None);
        let foreign_dir = make_journal(foreign, Some(other.root().to_path_buf()));
        let request = |session: &str, target: &std::path::Path, confirmed| {
            call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::Discard,
                library_root: target.to_path_buf(),
                confirmed,
                expect_preview: None,
            })
        };
        for (session, target, confirmed, code) in [
            (legacy, library, false, "confirmation_required"),
            (legacy, other.root(), true, "library_changed"),
            (foreign, library, true, journal::LIBRARY_MISMATCH),
        ] {
            assert_eq!(
                d.handle(request(session, target, confirmed))
                    .await
                    .outcome
                    .unwrap_err()
                    .code,
                code
            );
        }
        assert!(
            journal::load_manifest(&legacy_dir)
                .unwrap()
                .meta
                .library_root
                .is_none()
        );
        assert!(foreign_dir.is_dir());
        assert_eq!(final_jobs(tmp.path()), 0);
        assert!(
            journal::recover_orphans(&root, library)
                .unwrap()
                .recovered
                .is_empty()
        );
        assert_eq!(
            journal::recover_orphans(&root, other.root())
                .unwrap()
                .recovered[0]
                .dir,
            foreign_dir
        );

        let discarded = "s-20260101-000002-abcd";
        let discarded_dir = make_journal(discarded, None);
        // A queued job in the current library is not proof it owns this journal.
        let job = enqueue(
            &d.shared.lib,
            RECORD_FINAL_KIND,
            discarded,
            json!({ "session_id": discarded }),
        )
        .unwrap();
        let result = d
            .handle(request(discarded, library, true))
            .await
            .outcome
            .unwrap();
        assert_eq!(result["status"], "left_in_place");
        assert_eq!(
            result["message"],
            broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE
        );
        assert_eq!(result["folder"], discarded_dir.to_string_lossy().as_ref());
        until("the retained unlisted legacy journal", || {
            let target = broscribe_core::cleanup::Target::Session(discarded.into());
            broscribe_core::cleanup::pending_entry(library, &target)
                .unwrap()
                .is_some()
        })
        .await;
        let target = broscribe_core::cleanup::Target::Session(discarded.into());
        let pending = broscribe_core::cleanup::pending_entry(library, &target)
            .unwrap()
            .unwrap();
        assert!(pending.is_legacy_capture());
        assert!(pending.can_keep_discard());
        assert_eq!(
            pending.legacy_capture_folder(),
            Some(discarded_dir.as_path())
        );
        let activity = broscribe_core::activity::snapshot(
            &d.shared.lib,
            d.shared.probe.as_ref(),
            schema::now(),
        )
        .unwrap();
        let row = activity
            .items
            .iter()
            .find(|item| item.id == format!("cleanup-session:{discarded}"))
            .expect("legacy journal activity row");
        assert!(
            !row.actions
                .iter()
                .any(|action| action.verb == broscribe_core::activity::ActivityVerb::Retry),
            "legacy journal must not offer Retry/Review discard: {:?}",
            row.actions
        );
        assert!(
            row.actions
                .iter()
                .any(broscribe_core::activity::ActivityAction::keeps_discard),
            "legacy journal should still offer Keep recording: {:?}",
            row.actions
        );
        assert_eq!(
            activity
                .cleanup_details
                .get(&row.id)
                .and_then(|c| c.folder.as_deref()),
            Some(discarded_dir.as_path())
        );
        assert!(discarded_dir.is_dir() && lifecycle::has_discard_intent(&root, discarded));
        let queue = Queue::open(library).unwrap();
        assert_eq!(queue.get(&job).unwrap().state, JobState::Queued);
        assert!(foreign_dir.is_dir());
        std::fs::remove_dir_all(&discarded_dir).unwrap();
        assert!(!pending.can_keep_discard());
        for _ in 0..2 {
            maintain_index(&d.shared);
            assert!(
                broscribe_core::cleanup::pending_entry(library, &target)
                    .unwrap()
                    .is_none()
            );
            assert!(!lifecycle::has_discard_intent(&root, discarded));
            let activity = broscribe_core::activity::snapshot(
                &d.shared.lib,
                d.shared.probe.as_ref(),
                schema::now(),
            )
            .unwrap();
            assert_eq!(
                activity
                    .items
                    .iter()
                    .filter(|row| row.id == "manual-journal")
                    .count(),
                1
            );
        }
        d.finish().await;
    }

    #[tokio::test]
    async fn repeated_recovery_requests_share_one_retry_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path(), Arc::new(Engine::default()));
        // On this current-thread runtime, neither request's task can run
        // until the test yields. Count the tasks before they are polled.
        let metrics = tokio::runtime::Handle::current().metrics();
        let before = metrics.num_alive_tasks();
        retry_journal_recovery(&daemon.shared);
        assert_eq!(metrics.num_alive_tasks(), before + 1);
        retry_journal_recovery(&daemon.shared);
        assert_eq!(metrics.num_alive_tasks(), before + 1);
        daemon.finish().await;
    }

    /// RT04: a journal recovery could not bring back is reported by ID and
    /// code, never hides the healthy one, and the index is only reported
    /// current after its startup repair.
    #[test]
    fn unrecoverable_journals_are_reported_without_hiding_healthy_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let healthy = "s-20260101-000000-abcd";
        let corrupt = "s-20260101-000001-abcd";
        let engine = Arc::new(Engine {
            orphans: Mutex::new(vec![StoppedSession {
                session_id: healthy.into(),
                journal_dir: journal(tmp.path(), healthy),
            }]),
            orphan_failures: Mutex::new(vec![broscribe_ipc::OrphanFailure {
                session_id: corrupt.into(),
                journal_dir: tmp.path().join("data/journal").join(corrupt),
                code: "schema".into(),
                corrupt: true,
            }]),
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine);
        assert_eq!(final_jobs(tmp.path()), 1);
        assert_eq!(
            d.state().journal_issues,
            [JournalIssue {
                session_id: corrupt.into(),
                code: "schema".into(),
                corrupt: true,
            }]
        );
        assert_eq!(d.state().index, IndexState::Current);
    }

    #[test]
    fn a_busy_library_fails_the_index_only_when_searches_wait_for_it() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let hasty = lib.clone().with_lock_wait(Duration::ZERO);
        assert_eq!(repaired_index(&hasty), IndexState::Current);
        lib.write(|_| {
            assert_eq!(repaired_index(&hasty), IndexState::Current);
            Ok(())
        })
        .unwrap();
        lib.write(|tx| {
            let id = MeetingId::random();
            let meeting = schema::Meeting::new(id, schema::Source::Import, schema::now());
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            let failed = repaired_index(&hasty);
            assert!(matches!(failed, IndexState::Failed { .. }), "{failed:?}");
            Ok(())
        })
        .unwrap();
        assert_eq!(repaired_index(&hasty), IndexState::Current);
    }

    #[test]
    fn damaged_cleanup_list_does_not_block_recovery_or_override_a_discard_intent() {
        let tmp = tempfile::tempdir().unwrap();
        let keep = "s-20260101-000000-abcd";
        let discard = "s-20260101-000001-abcd";
        let orphans = [keep, discard]
            .into_iter()
            .map(|session| StoppedSession {
                session_id: session.into(),
                journal_dir: journal(tmp.path(), session),
            })
            .collect();
        lifecycle::write_discard_intent(&tmp.path().join("data/journal"), discard).unwrap();
        let list = tmp
            .path()
            .join("library")
            .join(broscribe_core::cleanup::PENDING_FILE);
        std::fs::write(&list, b"{").unwrap();
        let d = daemon(
            tmp.path(),
            Arc::new(Engine {
                orphans: Mutex::new(orphans),
                ..Default::default()
            }),
        );
        let jobs = Queue::open(d.shared.lib.root())
            .unwrap()
            .list(RECORD_FINAL_KIND)
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].key, keep);
    }

    // Simulate a recovered journal without registering it in the ledger.
    fn write_unregistered_journal(tmp: &std::path::Path, session: &str) -> PathBuf {
        let root = tmp.join("data/journal");
        let mut writer = broscribe_capture::journal::JournalWriter::create(
            &root,
            session,
            journal::SessionMeta {
                library_root: Some(
                    Library::open(tmp.join("library"))
                        .unwrap()
                        .root()
                        .canonicalize()
                        .unwrap(),
                ),
                ..Default::default()
            },
            5.0,
            std::process::id(),
        )
        .unwrap();
        writer.set_started_at(chrono::Utc::now()).unwrap();
        writer.finish(0, "user").unwrap();
        root.join(session)
    }

    /// RT04/RT24: a stopped journal whose recovery failed for a reason that
    /// may pass has no final job: it shows its recovery being retried with
    /// its code, never a queue place, and refuses a manual retry. Once a
    /// sweep recovers it, its final job is queued and shown.
    #[test]
    fn a_journal_awaiting_recovery_is_never_shown_queued_without_a_job() {
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000002-abcd";
        let journal_dir = write_unregistered_journal(tmp.path(), session);
        let engine = Arc::new(Engine {
            orphan_failures: Mutex::new(vec![broscribe_ipc::OrphanFailure {
                session_id: session.into(),
                journal_dir: journal_dir.clone(),
                code: "io".into(),
                corrupt: false,
            }]),
            ..Default::default()
        });
        let d = daemon(tmp.path(), engine.clone());
        assert_eq!(final_jobs(tmp.path()), 0);
        let stopped = d.state().stopped;
        assert_eq!(stopped.len(), 1);
        assert!(
            matches!(
                &stopped[0].state,
                StoppedRecordingState::Retrying { error: Some(code), .. } if code == "io"
            ),
            "{stopped:?}"
        );
        let retry = retry_recording(&d.shared, session).unwrap_err();
        assert_eq!(retry.code, IpcError::NOT_RETRYABLE);

        lock(&engine.orphan_failures).clear();
        *lock(&engine.orphans) = vec![StoppedSession {
            session_id: session.into(),
            journal_dir,
        }];
        sweep_orphans(&d.shared).unwrap();
        assert_eq!(final_jobs(tmp.path()), 1);
        assert_eq!(
            d.state().stopped[0].state,
            StoppedRecordingState::Queued { ahead: 0 }
        );
    }

    /// A51-6: a restored stopped journal beside its Done final job is not
    /// left Queued forever: the sweep runs the job again (no attempt spent)
    /// so the save verifies and finishes the capture.
    #[test]
    fn r78_a_done_job_runs_again_for_its_restored_unfinished_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let session = "s-20260101-000003-abcd";
        let journal_dir = write_unregistered_journal(tmp.path(), session);
        let engine = Arc::new(Engine::default());
        *lock(&engine.orphans) = vec![StoppedSession {
            session_id: session.into(),
            journal_dir,
        }];
        let d = daemon(tmp.path(), engine);
        sweep_orphans(&d.shared).unwrap();
        let queue = Queue::open(tmp.path().join("library")).unwrap();
        let id = JobId::for_key(RECORD_FINAL_KIND, session);
        d.shared
            .lib
            .write(|tx| queue.set_state(tx, &id, JobState::Done, None))
            .unwrap();

        sweep_orphans(&d.shared).unwrap();
        let job = queue.get(&id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
    }

    /// RT24/N1: a stopped recording whose final job cannot be queued (a
    /// persistent library write fault) shows the retry with the stop's
    /// error code, never "queued, 0 ahead" with no job, keeps its closed
    /// journal and refuses a manual retry; every sweep that still cannot
    /// queue it keeps that, and the first one that queues it durably shows
    /// the job with nothing lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_final_job_that_could_not_be_queued_is_shown_retrying_until_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        let session = start(&d).await;
        let journal_dir = tmp.path().join("data/journal").join(&session);
        // The closed journal is what every sweep finds.
        *lock(&engine.orphans) = vec![StoppedSession {
            session_id: session.clone(),
            journal_dir: journal_dir.clone(),
        }];
        // The queue folder is a file: queueing fails until it is restored.
        let library = tmp.path().join("library");
        let queue_dir = library.join(broscribe_core::paths::QUEUE_DIR);
        std::fs::remove_dir_all(&queue_dir).unwrap();
        std::fs::write(&queue_dir, b"").unwrap();
        let code = d.handle(stop_active(&d)).await.outcome.unwrap_err().code;
        let retrying = |d: &Daemon| {
            let state = d.state();
            matches!(
                &state.stopped[..],
                [row] if row.session_id == session
                    && matches!(&row.state, StoppedRecordingState::Retrying { error: Some(c), .. } if *c == code)
            ) && state.journal_issues
                == [JournalIssue {
                    session_id: session.clone(),
                    code: code.clone(),
                    corrupt: false,
                }]
        };
        assert!(retrying(&d), "{:?}", d.state().stopped);
        assert!(d.state().recording.is_none());
        let refused = retry_recording(&d.shared, &session).unwrap_err();
        assert_eq!(refused.code, IpcError::NOT_RETRYABLE);
        // Background sweeps run into the same fault: still retrying.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(retrying(&d), "{:?}", d.state().stopped);
        assert!(journal_dir.is_dir(), "the closed journal is kept");

        std::fs::remove_file(&queue_dir).unwrap();
        let id = JobId::for_key(RECORD_FINAL_KIND, &session);
        until("the final job queued after the fault", || {
            final_jobs(tmp.path()) == 1
                && Queue::open(&library).is_ok_and(|q| q.get(&id).is_ok())
                && d.state().journal_issues.is_empty()
                && d.state().stopped[0].state == StoppedRecordingState::Queued { ahead: 0 }
        })
        .await;
        assert!(journal_dir.is_dir(), "the recording is kept");
        d.finish().await;
    }

    /// RT12/startup: until startup recovery finished, no capture is
    /// admitted (a just-started journal is never taken for an orphan).
    #[tokio::test(flavor = "multi_thread")]
    async fn captures_wait_for_startup_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let d = Daemon::new(
            DaemonConfig::new(
                tmp.path().join("library"),
                tmp.path().join("data"),
                tmp.path().join("cache"),
                WorkerCommand::new("/bin/false"),
            ),
            Arc::new(Engine::default()),
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        d.set_setup_devices(
            Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
            Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000)),
        );
        assert_eq!(d.state().index, IndexState::Checking);
        let early = d
            .handle(call(Call::RecordStart(RecordStartParams::default())))
            .await;
        assert_eq!(early.outcome.unwrap_err().code, IpcError::BUSY);
        let installing = d.connect().handle(call(Call::InstallAcquire)).await;
        assert_eq!(
            installing.outcome.unwrap_err().code,
            IpcError::RECORDING_ACTIVE
        );
        let stale = abandoned_temp(d.shared.lib.root());
        d.set_system_info(Arc::new(broscribe_platform::fakes::FakeSystemInfo {
            // Above 1 GiB, but two 192 kHz tracks would hit the 15-minute stop.
            free_disk_bytes: 1300 * 1024 * 1024,
            ..Default::default()
        }));
        d.finish_startup();
        assert!(!stale.exists(), "reclaim space before admitting capture");
        start(&d).await;
        d.finish().await;
        let last = abandoned_temp(d.shared.lib.root());
        sweep_orphan_temps(&d.shared);
        assert!(last.is_file(), "no new sweep during shutdown");
    }

    fn abandoned_temp(root: &std::path::Path) -> PathBuf {
        let path = root.join(".fixture.tmp-4294967295-0000abcd");
        std::fs::File::create(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        path
    }

    #[tokio::test]
    async fn retention_sweeps_temps_without_blocking_recording_start() {
        struct TempProbe(Gate);
        impl ProcessProbe for TempProbe {
            fn current_pid(&self) -> u32 {
                std::process::id()
            }
            fn is_alive(&self, pid: u32) -> bool {
                if pid == u32::MAX {
                    self.0.pass();
                }
                pid == self.current_pid()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let stale = abandoned_temp(lib.root());
        let mut d = daemon_with_worker(
            tmp.path(),
            Arc::new(Engine::default()),
            WorkerCommand::new(tmp.path().join("missing-worker")),
        );
        assert!(!d.shared.startup_pending());
        assert!(stale.is_file(), "startup recovery must not scan for temps");
        // Even when the worker fails to spawn, housekeeping runs. Stall
        // its first sweep inside the writer and actually start a recording.
        let (entered, reached) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let shared = Arc::get_mut(&mut d.shared).unwrap();
        shared.cfg.accessory = Some(shared.cfg.worker.clone());
        shared.cfg.retention_every = Duration::from_millis(50);
        shared.probe = Arc::new(TempProbe(Gate(Mutex::new(Some((entered, resume))))));
        d.set_reader_monitor(Arc::new(
            broscribe_platform::fakes::FakeMicUsageMonitor::default(),
        ));
        d.start_background();
        until("checking the stale temp", || reached.try_recv().is_ok()).await;
        start(&d).await;
        release.send(()).unwrap();
        until("the first retention sweep", || !stale.exists()).await;
        let next = abandoned_temp(lib.root());
        until("the periodic retention sweep", || !next.exists()).await;
        d.finish().await;
    }

    #[test]
    fn temp_sweep_requires_a_confirmed_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        drop(broscribe_core::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap());
        std::fs::write(data.join(".broscribe-profile-location"), "0".repeat(64)).unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        assert!(!d.shared.lib.profile_location_confirmed());
        let stale = abandoned_temp(d.shared.lib.root());
        sweep_orphan_temps(&d.shared);
        assert!(stale.is_file());
    }

    /// SH23: an agent is identified by its build, not its version: two
    /// builds of one version report different identities, and unknown or
    /// mismatched build information is never guessed from the version.
    #[tokio::test(flavor = "multi_thread")]
    async fn agents_of_one_version_report_their_own_build() {
        use broscribe_platform::about::{BuildInfo, BuildInfoState};
        let version = env!("CARGO_PKG_VERSION");
        let info = |build: u64, version: &str| {
            BuildInfoState::Present(BuildInfo {
                product: "BroScribe".into(),
                version: version.into(),
                build,
                target: "aarch64-apple-darwin".into(),
            })
        };
        assert_eq!(agent_build(version, &BuildInfoState::Missing), None);
        assert_eq!(
            agent_build(
                version,
                &BuildInfoState::Invalid {
                    reason: "synthetic".into()
                }
            ),
            None
        );
        // A record of another version (a replaced installation) proves nothing.
        assert_eq!(agent_build(version, &info(42, "0.0.0-other")), None);
        let ping_build = |d: &Daemon| {
            let d = d.clone();
            async move {
                let pong = d.handle(call(Call::Ping)).await.outcome.unwrap();
                (pong["version"].clone(), pong["build"].clone())
            }
        };
        for build in [41, 42] {
            let tmp = tempfile::tempdir().unwrap();
            let mut cfg = DaemonConfig::new(
                tmp.path().join("library"),
                tmp.path().join("data"),
                tmp.path().join("cache"),
                WorkerCommand::new("/bin/false"),
            );
            cfg.build = agent_build(version, &info(build, version));
            let d = Daemon::new(
                cfg,
                Arc::new(Engine::default()),
                Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                    std::process::id(),
                )),
                Arc::new(
                    broscribe_core::maintenance::ModeLease::acquire(
                        &tmp.path().join("data"),
                        broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                    )
                    .unwrap(),
                ),
            )
            .unwrap();
            let expected = AgentBuild {
                build,
                target: "aarch64-apple-darwin".into(),
            };
            assert_eq!(d.state().build, Some(expected.clone()));
            let ping =
                AgentPing::from_value(d.handle(call(Call::Ping)).await.outcome.unwrap()).unwrap();
            assert_eq!(ping.version, version);
            assert_eq!(ping.build.as_deref(), Some(&expected));
            assert_eq!(ping.mode, broscribe_core::maintenance::Mode::Normal);
            assert_eq!(
                ping.readiness,
                broscribe_ipc::AgentReadiness::NormalStarting
            );
            d.finish_startup();
            let operational =
                AgentPing::from_value(d.handle(call(Call::Ping)).await.outcome.unwrap()).unwrap();
            assert_eq!(
                operational.readiness,
                broscribe_ipc::AgentReadiness::NormalOperational
            );
        }
        // Unknown stays unknown: the default configuration reports none.
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        assert_eq!(d.state().build, None);
        assert_eq!(ping_build(&d).await.1, Value::Null);
    }

    #[tokio::test]
    async fn r66_live_roster_and_captions_preserve_unlisted_and_changed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        d.handle(call(Call::RecordStart(Default::default())))
            .await
            .outcome
            .unwrap();
        let (session, generation) = {
            let mut guard = lock(&d.shared.session);
            let active = guard.as_mut().unwrap();
            active.reader = Some(("zoom".into(), 4242));
            (
                active.handle.session_id().to_owned(),
                active.auto_stop.reader_generation(),
            )
        };
        let dir = d.shared.cfg.journal_root().join(&session);
        std::fs::create_dir_all(&dir).unwrap();

        let make_batch = |seq, events| broscribe_readers::ReaderBatch {
            session_id: session.clone(),
            app: "zoom".into(),
            pid: 4242,
            reader_generation: generation,
            call_observation: broscribe_readers::CallObservation {
                sequence: seq,
                snapshot_started_at_ms: seq * 1000,
                state: broscribe_readers::CallState::Active,
                complete: true,
            },
            events,
            health: Default::default(),
        };
        let roster_event = |name: &str| {
            broscribe_readers::ReaderEvent::Roster(broscribe_readers::RosterEvent {
                observed_s: 1.0,
                members: vec![broscribe_readers::RosterMember {
                    name: name.into(),
                    email: None,
                    is_self: false,
                }],
            })
        };
        let caption_event = |text: &str| {
            broscribe_readers::ReaderEvent::Caption(broscribe_readers::CaptionEvent {
                caption_id: "c1".into(),
                revision: 1,
                speaker_name: "Synthetic Speaker".into(),
                is_self: false,
                text: text.into(),
                observed_s: 1.0,
                start_s: 0.0,
                end_s: 1.0,
            })
        };

        // Unlisted roster.json and restored roster+proof before first write stay untouched.
        let roster_path = dir.join("roster.json");
        let roster_proof = broscribe_core::cleanup::journal_proof_path(&roster_path);
        let restored_roster = br#"{"restored":true}"#;
        std::fs::write(&roster_path, restored_roster).unwrap();
        assert!(
            crate::readers::append(
                &d.shared,
                &session,
                make_batch(1, vec![roster_event("Synthetic One")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&roster_path).unwrap(), restored_roster);
        assert!(!roster_proof.exists());
        let restored_mark = broscribe_core::ledger::full_bytes_mark(restored_roster);
        broscribe_core::fsutil::write_json_atomic(&roster_proof, &restored_mark).unwrap();
        assert!(
            crate::readers::append(
                &d.shared,
                &session,
                make_batch(2, vec![roster_event("Synthetic One")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&roster_path).unwrap(), restored_roster);
        std::fs::remove_file(&roster_proof).unwrap();

        // Unlisted captions.jsonl must not be appended to or claimed.
        let captions_path = dir.join("captions.jsonl");
        let restored_captions = b"restored caption line\n";
        std::fs::write(&captions_path, restored_captions).unwrap();
        assert!(
            crate::readers::append(
                &d.shared,
                &session,
                make_batch(3, vec![caption_event("live caption")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&captions_path).unwrap(), restored_captions);
        assert!(!broscribe_core::cleanup::journal_proof_path(&captions_path).exists());

        // Clear foreign files -> first writes succeed, then external edits are preserved.
        std::fs::remove_file(&roster_path).unwrap();
        std::fs::remove_file(&captions_path).unwrap();
        crate::readers::append(
            &d.shared,
            &session,
            make_batch(
                4,
                vec![roster_event("Synthetic One"), caption_event("first")],
            ),
        )
        .unwrap();

        let edited_roster = br#"{"edited":"by user"}"#;
        std::fs::write(&roster_path, edited_roster).unwrap();
        assert!(
            crate::readers::append(
                &d.shared,
                &session,
                make_batch(5, vec![roster_event("Synthetic Two")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&roster_path).unwrap(), edited_roster);

        let edited_captions = b"edited captions\n";
        std::fs::write(&captions_path, edited_captions).unwrap();
        assert!(
            crate::readers::append(
                &d.shared,
                &session,
                make_batch(6, vec![caption_event("second")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&captions_path).unwrap(), edited_captions);
        assert!(
            d.shared.is_recording(),
            "recording continues on sidecar conflict"
        );
        d.finish().await;
    }

    #[tokio::test]
    async fn meters_quantize_to_whole_dbfs_and_drop_sub_db_jitter() {
        assert_eq!(quantize_meter_dbfs(-18.3), -18.0);
        assert_eq!(quantize_meter_dbfs(-18.6), -19.0);
        assert_eq!(quantize_meter_dbfs(-0.2), 0.0);
        assert!(quantize_meter_dbfs(-0.2).is_sign_positive());
        assert_eq!(quantize_meter_dbfs(f32::NAN), -120.0);
        assert_eq!(quantize_meter_dbfs(f32::NEG_INFINITY), -120.0);
        assert_eq!(quantize_meter_dbfs(-250.0), -120.0);
        assert_eq!(quantize_meter_dbfs(5.0), 0.0);

        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let mut cfg = DaemonConfig::new(
            tmp.path().join("library"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            WorkerCommand::new("/bin/false"),
        );
        cfg.data_dir_overridden = true;
        cfg.meter_interval = Duration::ZERO;
        let d = Daemon::new(
            cfg,
            engine.clone(),
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        d.finish_startup();
        let _session = start(&d).await;
        // Before any meter sample arrives, subscription_snapshot emits no Event::Meters.
        assert!(
            !d.subscription_snapshot()
                .iter()
                .any(|e| matches!(e, Event::Meters { .. }))
        );
        let sub = d.subscribe();
        let events = lock(&engine.events).clone().unwrap();

        // Noisy sub-dB fluctuations around -24 dB and -42 dB collapse to one event.
        for (me, others) in [
            (-24.12_f32, -42.31_f32),
            (-24.44, -41.72),
            (-23.68, -42.05),
            (-24.01, -42.49),
        ] {
            events.notice(CaptureNotice::Meters {
                me_dbfs: me,
                others_dbfs: others,
            });
        }
        // Moving across a whole-dB boundary emits a second event.
        events.notice(CaptureNotice::Meters {
            me_dbfs: -23.1,
            others_dbfs: -42.0,
        });

        let emitted: Vec<(f32, f32)> = std::iter::from_fn(|| sub.try_next())
            .filter_map(|e| match e {
                Event::Meters {
                    me_dbfs,
                    others_dbfs,
                } => Some((me_dbfs, others_dbfs)),
                _ => None,
            })
            .collect();
        assert_eq!(emitted, vec![(-24.0, -42.0), (-23.0, -42.0)]);

        // New subscribers and lagged resyncs receive the latest quantized meter
        // pair immediately instead of waiting for another whole-dB crossing.
        let seeded = Event::Meters {
            me_dbfs: -23.0,
            others_dbfs: -42.0,
        };
        assert!(d.subscription_snapshot().contains(&seeded));
        assert!(
            d.resync_after(&Event::Lagged { dropped: 1 })
                .contains(&seeded)
        );
        d.finish().await;
    }

    fn create_unbound_legacy_journal(root: &std::path::Path, session: &str) -> PathBuf {
        let writer = journal::JournalWriter::create(
            root,
            session,
            journal::SessionMeta {
                library_root: None,
                ..Default::default()
            },
            5.0,
            std::process::id(),
        )
        .unwrap();
        let dir = writer.dir().to_path_buf();
        drop(writer);
        let mut manifest = journal::load_manifest(&dir).unwrap();
        manifest.state = journal::SessionState::Stopped;
        journal::write_manifest(&dir, &manifest).unwrap();
        dir
    }

    #[tokio::test]
    async fn p3a_refresh_stopped_and_set_stopped_states_linear_visits_and_o1_scans() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), Arc::new(Engine::default()));

        // Populate 200 completed stopped entries (no journals on disk -> gone).
        let n = 200usize;
        {
            let mut store = lock(&d.shared.stopped);
            for i in 0..n {
                store.entries.push(StoppedRecording {
                    session_id: format!("s-linear-{i:04}"),
                    title: None,
                    tags: Vec::new(),
                    stopped_at: chrono::Utc::now(),
                    stop_reason: None,
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: 0 },
                });
            }
        }
        // Verify set_stopped_states is O(N) visits and <= 1 scan_meeting_folders
        // for 200 simultaneous new failures.
        let states: HashMap<String, StoppedRecordingState> = (0..n)
            .map(|i| {
                (
                    format!("s-linear-{i:04}"),
                    StoppedRecordingState::Failed {
                        error: Some("synthetic failure".into()),
                    },
                )
            })
            .collect();
        SET_STOPPED_VISITS.set(0);
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        assert!(set_stopped_states(&d.shared, &states, u64::MAX));
        assert_eq!(SET_STOPPED_VISITS.get(), n);
        #[cfg(debug_assertions)]
        assert!(broscribe_core::library::scan_meeting_folders_count() <= 1);

        // Verify refresh_stopped_inner removes all 200 completed entries in strictly linear O(N) visits (snapshot + retain_mut = 2*N).
        REFRESH_STOPPED_VISITS.set(0);
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        let outcome = refresh_stopped_inner(&d.shared);
        assert!(outcome.changed);
        assert_eq!(REFRESH_STOPPED_VISITS.get(), 2 * n);
        assert!(lock(&d.shared.stopped).entries.is_empty());
        #[cfg(debug_assertions)]
        assert!(broscribe_core::library::scan_meeting_folders_count() <= 1);
        d.finish().await;
    }

    #[tokio::test]
    async fn p3a_revoked_final_job_is_finished_across_rebuild_refresh_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), Arc::new(Engine::default()));
        let queue = Queue::open(d.shared.lib.root()).unwrap();
        let session = "s-revoked-parity";
        let job_dir = d.shared.cfg.journal_root().join(session);
        let jid = d
            .shared
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({
                        "session_id": session,
                        "journal_dir": job_dir,
                    }),
                )
            })
            .unwrap();
        let lease = queue
            .claim(&d.shared.lib, &jid, d.shared.probe.as_ref())
            .unwrap()
            .unwrap();
        lease
            .fail_terminal(&d.shared.lib, broscribe_core::queue::REVOKED)
            .unwrap();
        lease.release(&d.shared.lib).unwrap();

        // With journal_gone and REVOKED final job: rebuild_stopped leaves stopped empty.
        rebuild_stopped(&d.shared);
        assert!(lock(&d.shared.stopped).entries.is_empty());

        // A queued entry in s.stopped is removed by refresh_stopped_inner.
        {
            let mut store = lock(&d.shared.stopped);
            store.entries.push(StoppedRecording {
                session_id: session.into(),
                title: None,
                tags: Vec::new(),
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Queued { ahead: 0 },
            });
        }
        let outcome = refresh_stopped_inner(&d.shared);
        assert!(outcome.changed);
        assert!(lock(&d.shared.stopped).entries.is_empty());

        // InstallAcquire is admissible because no pending recording remains.
        let reply = d.connect().handle(call(Call::InstallAcquire)).await;
        assert!(reply.outcome.is_ok(), "{reply:?}");
        d.finish().await;
    }

    /// "Keep recording" while a capture runs leaves a placeholder: it holds
    /// back an install until a sweep queues the recording's final job.
    #[tokio::test]
    async fn p3a_recovery_placeholder_blocks_install_until_a_sweep_queues_it() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(dir.path(), engine.clone());
        let session = "s-20260101-000000-abcd";
        let journal_dir = journal(dir.path(), session);
        lock(&d.shared.stopped).entries.push(StoppedRecording {
            session_id: session.into(),
            title: None,
            tags: Vec::new(),
            stopped_at: chrono::Utc::now(),
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Retrying {
                attempts: 0,
                retry_in_s: 30,
                error: None,
            },
        });
        let install = d.connect().handle(call(Call::InstallAcquire)).await;
        assert_eq!(
            install.outcome.unwrap_err().code,
            IpcError::RECORDING_ACTIVE
        );

        lock(&engine.orphans).push(StoppedSession {
            session_id: session.into(),
            journal_dir,
        });
        assert!(
            sweep_orphans_inner(&d.shared)
                .unwrap()
                .unwrap()
                .stopped_changed
        );
        assert_eq!(final_jobs(dir.path()), 1);
        assert!(matches!(
            lock(&d.shared.stopped).entries[..],
            [StoppedRecording {
                state: StoppedRecordingState::Queued { .. },
                ..
            }]
        ));
        d.finish().await;
    }

    #[tokio::test]
    async fn p3a_legacy_discard_keep_recording_retires_obsolete_discarding() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), Arc::new(Engine::default()));
        let session = "s-legacy-keep";
        let _jdir = create_unbound_legacy_journal(&d.shared.cfg.journal_root(), session);

        set_discarding(&d.shared, session, None);
        assert!(
            lock(&d.shared.stopped)
                .entries
                .iter()
                .any(|e| { e.session_id == session && !e.state.is_pending_save() })
        );

        let outcome = refresh_stopped_inner(&d.shared);
        assert!(outcome.changed);
        // Obsolete Discarding row retired from s.stopped while Tier B LIBRARY_UNKNOWN
        // issue stays in s.journal_issues so Activity/Today/Meetings show recovery.
        assert!(lock(&d.shared.stopped).entries.is_empty());
        assert!(lock(&d.shared.journal_issues).iter().any(|i| {
            i.session_id == session
                && !i.corrupt
                && i.code == broscribe_capture::journal::LIBRARY_UNKNOWN
        }));
        d.finish().await;
    }

    #[tokio::test]
    async fn p3a_concurrent_notify_and_save_keep_the_lock_order() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path(), Arc::new(Engine::default()));

        // Concurrent Shared::notify(failed-*) + recording_saved_as exercises the
        // documented lock order (s.pending -> s.stopped -> s.saved) without deadlock.
        let shared_a = Arc::clone(&d.shared);
        let shared_b = Arc::clone(&d.shared);
        let t1 = tokio::spawn(async move {
            for i in 0..40 {
                shared_a.notify(NotificationRequest {
                    id: format!("failed-synthetic-{i}"),
                    notice: None,
                    title: "Synthetic failure".into(),
                    body: "Test".into(),
                    actions: Vec::new(),
                    meeting_id: None,
                });
                tokio::task::yield_now().await;
            }
        });
        let t2 = tokio::spawn(async move {
            for i in 0..40 {
                let sid = format!("s-concurrent-{i}");
                {
                    let mut store = lock(&shared_b.stopped);
                    store.entries.push(StoppedRecording {
                        session_id: sid.clone(),
                        title: None,
                        tags: Vec::new(),
                        stopped_at: chrono::Utc::now(),
                        stop_reason: None,
                        frozen_journal_folder: None,
                        state: StoppedRecordingState::Queued { ahead: 0 },
                    });
                }
                recording_saved_as(
                    &shared_b,
                    &sid,
                    Some((format!("m-20260415-{i:04}-aaaa"), Some("Synthetic".into()))),
                );
                tokio::task::yield_now().await;
            }
        });
        t1.await.unwrap();
        t2.await.unwrap();
        d.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn current_thread_reactor_stays_responsive_while_session_lock_is_held() {
        use std::sync::mpsc;

        struct CachedIdleMic;
        impl broscribe_platform::MicUsageMonitor for CachedIdleMic {
            fn mic_users(&self) -> broscribe_platform::Result<Vec<broscribe_platform::MicUser>> {
                Ok(Vec::new())
            }
            fn try_mic_users_nonblocking(
                &self,
            ) -> Option<broscribe_platform::Result<Vec<broscribe_platform::MicUser>>> {
                Some(Ok(Vec::new()))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        d.start_detection(
            Box::new(CachedIdleMic),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::new()),
        )
        .unwrap();

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let shared = Arc::clone(&d.shared);
        let holder = std::thread::spawn(move || {
            let _guard = lock(&shared.session);
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
        });
        locked_rx.recv().unwrap();

        // Lock-free `is_recording()` must return immediately even while another
        // thread holds `s.session` (covers post-poll check in `detection::tick`
        // and the reader poll loop on the current-thread reactor).
        assert!(!d.shared.is_recording());

        let tick_daemon = d.clone();
        let tick_task = tokio::spawn(async move {
            crate::detection::tick(&tick_daemon).await;
        });
        // Give `tick_task` a chance to poll on this current-thread reactor.
        tokio::task::yield_now().await;

        let started = Instant::now();
        let ping = tokio::time::timeout(
            Duration::from_millis(500),
            d.handle(Request::new(Call::Ping)),
        )
        .await
        .expect("Ping must not stall while another thread holds s.session");
        assert!(ping.outcome.is_ok());
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "Ping was delayed by {:?} under session lock contention",
            started.elapsed()
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();
        tick_task.await.unwrap();
        d.finish().await;
    }

    fn setup_zoom_ask(d: &Daemon, tmp: &std::path::Path) {
        write_config(tmp, "[detect.policies]\nzoom = \"ask\"\n");

        d.start_detection(
            Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
                broscribe_platform::MicUser {
                    pid: 42,
                    bundle_id: Some("us.zoom.xos".into()),
                    responsible_pid: Some(42),
                    responsible_bundle_id: Some("us.zoom.xos".into()),
                },
            ])),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::default()),
        )
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delayed_ask_to_record_does_not_publish_after_policy_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        setup_zoom_ask(&d, tmp.path());

        let events = crate::detection::poll(&d.shared).unwrap().unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, broscribe_detect::DetectEvent::AskUser { app_id, .. } if app_id == "zoom")),
            "expected AskUser event for zoom, got {events:?}"
        );
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Asking
        );

        // While zoom is still `Asking`, `ask_to_record_if_asking` admits the prompt,
        // and a delayed `expire_prompt_if_not_asking` leaves the valid prompt intact.
        let params = crate::detection::detected_start("zoom".into(), Some("Zoom Meeting".into()));
        let prompt_id = d
            .ask_to_record_if_asking(params.clone())
            .expect("zoom ask prompt");
        assert!(prompt_id.starts_with("ask-zoom-"), "{prompt_id}");
        assert_eq!(d.state().pending_notifications.len(), 1);
        d.expire_prompt_if_not_asking("zoom");
        assert_eq!(
            d.state().pending_notifications.len(),
            1,
            "delayed AskExpired must not drop a prompt while detector is Asking"
        );
        d.expire_prompt("zoom");
        assert!(d.state().pending_notifications.is_empty());

        // Before a delayed `ask_to_record_if_asking` task runs, policy reloads to `off`.
        write_config(tmp.path(), "[detect.policies]\nzoom = \"off\"\n");
        d.reclassify(crate::detection::reload).await.unwrap();
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Ignored
        );

        // Delayed prompt publication must see the superseded state and stay silent.
        assert!(d.ask_to_record_if_asking(params).is_none());
        assert!(d.state().pending_notifications.is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notification_ignore_atomically_consumes_prompt_and_detector_state() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        setup_zoom_ask(&d, tmp.path());

        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        let params = crate::detection::detected_start("zoom".into(), Some("Zoom Meeting".into()));
        let prompt_id = d
            .ask_to_record_if_asking(params.clone())
            .expect("zoom ask prompt");
        assert!(prompt_id.starts_with("ask-zoom-"), "{prompt_id}");
        let resp = d
            .handle(Request::new(Call::NotificationAction {
                notification_id: prompt_id,
                action: "ignore".into(),
            }))
            .await;
        assert!(resp.outcome.is_ok());
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Ignored
        );
        assert!(d.ask_to_record_if_asking(params).is_none());
        assert!(d.state().pending_notifications.is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn expired_ask_prompt_cannot_start_recording_after_policy_off() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        setup_zoom_ask(&d, tmp.path());

        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        let params = crate::detection::detected_start("zoom".into(), Some("Zoom Meeting".into()));
        let prompt_id = d
            .ask_to_record_if_asking(params)
            .expect("zoom is Asking so prompt must be admitted");

        // Reload policy to `off` without running the async `AskExpired`
        // handler yet, leaving the stale prompt in `s.pending`.
        write_config(tmp.path(), "[detect.policies]\nzoom = \"off\"\n");
        let (_, events) = crate::detection::reload(&d.shared).unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, broscribe_detect::DetectEvent::AskExpired { app_id } if app_id == "zoom"))
        );
        assert_eq!(d.state().pending_notifications.len(), 1);

        // Answering Record on the stale prompt must fail, dismiss it, and not record.
        let err = d
            .handle(Request::new(Call::NotificationAction {
                notification_id: prompt_id,
                action: "record".into(),
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, MEETING_ENDED);
        assert!(d.state().pending_notifications.is_empty());
        assert!(!d.shared.is_recording());
        assert!(lock(&engine.started).is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_ask_notifications_from_earlier_call_cannot_record_or_ignore_next_call() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        write_config(tmp.path(), "[detect.policies]\nzoom = \"ask\"\n");

        let zoom_user = broscribe_platform::MicUser {
            pid: 42,
            bundle_id: Some("us.zoom.xos".into()),
            responsible_pid: Some(42),
            responsible_bundle_id: Some("us.zoom.xos".into()),
        };
        let mic = Arc::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
            zoom_user.clone(),
        ]));
        struct SharedMic(Arc<broscribe_platform::fakes::FakeMicUsageMonitor>);
        impl broscribe_platform::MicUsageMonitor for SharedMic {
            fn mic_users(&self) -> broscribe_platform::Result<Vec<broscribe_platform::MicUser>> {
                self.0.mic_users()
            }
        }
        let clock = Arc::new(broscribe_detect::FakeClock::default());
        struct SharedClock(Arc<broscribe_detect::FakeClock>);
        impl broscribe_detect::Clock for SharedClock {
            fn now(&self) -> Instant {
                self.0.now()
            }
            fn wall(&self) -> std::time::SystemTime {
                self.0.wall()
            }
        }
        d.start_detection(
            Box::new(SharedMic(mic.clone())),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(SharedClock(clock.clone())),
        )
        .unwrap();

        // Call 1 in Zoom triggers AskUser and publishes prompt_call_1.
        let e1 = crate::detection::poll(&d.shared).unwrap().unwrap();
        assert!(e1.iter().any(|e| matches!(
            e,
            broscribe_detect::DetectEvent::AskUser { app_id, .. } if app_id == "zoom"
        )));
        let params1 = crate::detection::detected_start("zoom".into(), Some("Call 1".into()));
        let prompt_call_1 = d
            .ask_to_record_if_asking(params1.clone())
            .expect("call 1 ask prompt");
        assert!(prompt_call_1.starts_with("ask-zoom-"), "{prompt_call_1}");
        // Snapshot replay keeps the exact same prompt ID for the open call.
        assert_eq!(
            d.ask_to_record_if_asking(params1),
            Some(prompt_call_1.clone())
        );

        // Call 1 ends (mic released past 20 s debounce) -> AskExpired withdraws prompt_call_1.
        mic.set(Vec::new());
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        clock.advance(Duration::from_secs(21));
        let exp = crate::detection::poll(&d.shared).unwrap().unwrap();
        assert!(exp.iter().any(|e| matches!(
            e,
            broscribe_detect::DetectEvent::AskExpired { app_id } if app_id == "zoom"
        )));
        d.expire_prompt_if_not_asking("zoom");
        assert!(d.state().pending_notifications.is_empty());

        // Cooldown (30 s) elapses and Call 2 starts in Zoom -> distinct prompt_call_2.
        clock.advance(Duration::from_secs(35));
        mic.set(vec![zoom_user]);
        let e2 = crate::detection::poll(&d.shared).unwrap().unwrap();
        assert!(e2.iter().any(|e| matches!(
            e,
            broscribe_detect::DetectEvent::AskUser { app_id, .. } if app_id == "zoom"
        )));
        let params2 = crate::detection::detected_start("zoom".into(), Some("Call 2".into()));
        let prompt_call_2 = d
            .ask_to_record_if_asking(params2)
            .expect("call 2 ask prompt");
        assert!(prompt_call_2.starts_with("ask-zoom-"), "{prompt_call_2}");
        assert_ne!(
            prompt_call_1, prompt_call_2,
            "consecutive calls for the same app must get distinct notification IDs"
        );

        // Delayed Record action from Call 1 must fail and must NOT record Call 2.
        let err_record = d
            .handle(Request::new(Call::NotificationAction {
                notification_id: prompt_call_1.clone(),
                action: "record".into(),
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err_record.code, "not_found");
        assert!(!d.shared.is_recording());
        assert!(lock(&engine.started).is_empty());

        // Delayed Ignore action from Call 1 must fail and must NOT silence Call 2.
        let err_ignore = d
            .handle(Request::new(Call::NotificationAction {
                notification_id: prompt_call_1,
                action: "ignore".into(),
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err_ignore.code, "not_found");
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Asking
        );
        assert_eq!(
            d.state()
                .pending_notifications
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            [prompt_call_2.as_str()]
        );

        // Call 2's own prompt still works normally.
        d.handle(Request::new(Call::NotificationAction {
            notification_id: prompt_call_2,
            action: "ignore".into(),
        }))
        .await
        .outcome
        .unwrap();
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Ignored
        );
        assert!(d.state().pending_notifications.is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_pending_ask_from_earlier_generation_cannot_ignore_or_record_next_call() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());
        write_config(tmp.path(), "[detect.policies]\nzoom = \"ask\"\n");

        let zoom_user = broscribe_platform::MicUser {
            pid: 42,
            bundle_id: Some("us.zoom.xos".into()),
            responsible_pid: Some(42),
            responsible_bundle_id: Some("us.zoom.xos".into()),
        };
        let mic = Arc::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
            zoom_user.clone(),
        ]));
        struct SharedMic(Arc<broscribe_platform::fakes::FakeMicUsageMonitor>);
        impl broscribe_platform::MicUsageMonitor for SharedMic {
            fn mic_users(&self) -> broscribe_platform::Result<Vec<broscribe_platform::MicUser>> {
                self.0.mic_users()
            }
        }
        let clock = Arc::new(broscribe_detect::FakeClock::default());
        struct SharedClock(Arc<broscribe_detect::FakeClock>);
        impl broscribe_detect::Clock for SharedClock {
            fn now(&self) -> Instant {
                self.0.now()
            }
            fn wall(&self) -> std::time::SystemTime {
                self.0.wall()
            }
        }
        d.start_detection(
            Box::new(SharedMic(mic.clone())),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(SharedClock(clock.clone())),
        )
        .unwrap();

        // Call 1 enters Asking (gen 1) and inserts prompt_1.
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        let prompt_1 = d
            .ask_to_record_if_asking(crate::detection::detected_start(
                "zoom".into(),
                Some("Call 1".into()),
            ))
            .expect("call 1 prompt");

        // Call 1 expires and Call 2 enters Asking (gen 2) BEFORE Call 1's AskExpired
        // handler runs, leaving stale prompt_1 still in `s.pending`.
        mic.set(Vec::new());
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        clock.advance(Duration::from_secs(21));
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        clock.advance(Duration::from_secs(35));
        mic.set(vec![zoom_user.clone()]);
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Asking
        );

        // Answering Ignore on stale prompt_1 must be rejected as MEETING_ENDED,
        // dismiss prompt_1, and leave Call 2 in Asking.
        let err = d
            .handle(Request::new(Call::NotificationAction {
                notification_id: prompt_1,
                action: "ignore".into(),
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(err.code, MEETING_ENDED);
        assert_eq!(
            lock(&d.shared.detector).as_ref().unwrap().state("zoom"),
            broscribe_detect::DetectState::Asking
        );
        assert!(d.state().pending_notifications.is_empty());

        // Now publish Call 2's prompt (gen 2), advance to Call 3 (gen 3) without
        // expiring gen 2, and verify both `expire_prompt_if_not_asking` and
        // `ask_to_record_if_asking` evict the stale gen-2 prompt and preserve gen 3.
        let prompt_2 = d
            .ask_to_record_if_asking(crate::detection::detected_start(
                "zoom".into(),
                Some("Call 2".into()),
            ))
            .expect("call 2 prompt");
        mic.set(Vec::new());
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        clock.advance(Duration::from_secs(21));
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        clock.advance(Duration::from_secs(35));
        mic.set(vec![zoom_user]);
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();

        // A delayed `expire_prompt_if_not_asking` drops stale prompt_2 even though
        // the detector is already Asking for Call 3 (gen 3).
        d.expire_prompt_if_not_asking("zoom");
        assert!(d.state().pending_notifications.is_empty());

        // Publishing Call 3 gives a fresh ID and a delayed `expire_prompt_if_not_asking`
        // keeps Call 3's valid prompt intact.
        let prompt_3 = d
            .ask_to_record_if_asking(crate::detection::detected_start(
                "zoom".into(),
                Some("Call 3".into()),
            ))
            .expect("call 3 prompt");
        assert_ne!(prompt_2, prompt_3);
        d.expire_prompt_if_not_asking("zoom");
        assert_eq!(
            d.state()
                .pending_notifications
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            [prompt_3.as_str()]
        );
        assert!(lock(&engine.started).is_empty());
        d.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn removing_custom_rule_and_stopping_relinked_recording_expire_asks_for_reminders() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine.clone());

        let custom_detect = r#"
[[apps]]
id = "custom-call"
name = "Custom Call"
bundle_ids = ["com.example.customcall"]
policy = "ask"
"#;
        std::fs::write(d.shared.cfg.data_dir.join("detect.toml"), custom_detect).unwrap();
        write_config(tmp.path(), "[detect.policies]\nzoom = \"ask\"\n");

        let mic = Arc::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
            broscribe_platform::MicUser {
                pid: 42,
                bundle_id: Some("com.example.customcall".into()),
                responsible_pid: Some(42),
                responsible_bundle_id: Some("com.example.customcall".into()),
            },
        ]));
        struct SharedMic(Arc<broscribe_platform::fakes::FakeMicUsageMonitor>);
        impl broscribe_platform::MicUsageMonitor for SharedMic {
            fn mic_users(&self) -> broscribe_platform::Result<Vec<broscribe_platform::MicUser>> {
                self.0.mic_users()
            }
        }
        d.start_detection(
            Box::new(SharedMic(mic.clone())),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(broscribe_detect::FakeClock::default()),
        )
        .unwrap();

        let post_reminder = |id: &str| {
            let now = chrono::Utc::now();
            d.shared.remind_calendar(
                NotificationRequest {
                    id: id.into(),
                    title: "Upcoming meeting".into(),
                    body: "Starts soon".into(),
                    notice: None,
                    actions: Vec::new(),
                    meeting_id: None,
                },
                None,
                crate::reminders::CalendarReminder {
                    data_dir: d.shared.cfg.data_dir.clone(),
                    library: d.shared.lib.root().to_owned(),
                    event_id: format!("evt-{id}"),
                    title: Some("Synthetic Reminder".into()),
                    app: None,
                    start: now + chrono::TimeDelta::minutes(2),
                    expires_at: now + chrono::TimeDelta::minutes(15),
                },
            );
        };

        // Part A: Removing a custom app from detect.toml while its Ask is unanswered must
        // withdraw the Ask prompt so unrelated calendar reminders can deliver afterward.
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        let params =
            crate::detection::detected_start("custom-call".into(), Some("Custom Call".into()));
        assert!(
            d.ask_to_record_if_asking(params)
                .is_some_and(|id| id.starts_with("ask-custom-call-"))
        );
        assert!(d.shared.has_detection_ask());
        std::fs::remove_file(d.shared.cfg.data_dir.join("detect.toml")).unwrap();
        d.handle(Request::new(Call::DetectReload))
            .await
            .outcome
            .unwrap();
        assert!(!d.shared.has_detection_ask());
        post_reminder("cal-after-reload");
        assert!(
            d.state()
                .pending_notifications
                .iter()
                .any(|n| n.id == "cal-after-reload")
        );

        // Part B: Manual recording linked to an already-Asking app must expire its Ask prompt
        // on stop so unrelated calendar reminders can deliver afterward.
        mic.set(vec![broscribe_platform::MicUser {
            pid: 99,
            bundle_id: Some("us.zoom.xos".into()),
            responsible_pid: Some(99),
            responsible_bundle_id: Some("us.zoom.xos".into()),
        }]);
        let _ = crate::detection::poll(&d.shared).unwrap().unwrap();
        let zoom_params =
            crate::detection::detected_start("zoom".into(), Some("Zoom Meeting".into()));
        assert!(
            d.ask_to_record_if_asking(zoom_params)
                .is_some_and(|id| id.starts_with("ask-zoom-"))
        );
        assert!(d.shared.has_detection_ask());

        let started = d
            .handle(Request::new(
                Call::RecordStart(RecordStartParams::default()),
            ))
            .await
            .outcome
            .unwrap();
        let session_id = started["session_id"].as_str().unwrap().to_owned();
        let binding_gen = d.state().recording.unwrap().auto_stop.generation;
        d.handle(Request::new(Call::RecordAutoStop(RecordAutoStopParams {
            session_id: session_id.clone(),
            expected_generation: binding_gen,
            enabled: true,
            app_id: Some("zoom".into()),
            request_id: broscribe_ipc::RequestId::random(),
        })))
        .await
        .outcome
        .unwrap();
        d.handle(Request::new(Call::RecordStop { session_id }))
            .await
            .outcome
            .unwrap();

        assert!(
            !d.shared.has_detection_ask(),
            "dismissed ask prompt must not survive stop"
        );
        post_reminder("cal-after-relink-stop");
        assert!(
            d.state()
                .pending_notifications
                .iter()
                .any(|n| n.id == "cal-after-relink-stop")
        );
        d.finish().await;
    }

    #[tokio::test]
    async fn capture_interval_changes_on_resume_without_replacing_the_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = fake_recording_daemon(tmp.path());
        let request = async |call| daemon.handle(Request::new(call)).await.outcome.unwrap();
        assert!(!Call::CaptureInterval.is_mutating());
        assert!(request(Call::CaptureInterval).await.is_null());
        request(Call::RecordStart(Default::default())).await;
        let active = daemon.state().recording.unwrap();
        let first = active.capture_interval.unwrap();
        assert_eq!(
            request(Call::CaptureInterval).await,
            json!({"meeting": first})
        );
        let session_id = active.session_id;
        request(Call::RecordPause {
            session_id: session_id.clone(),
        })
        .await;
        assert!(request(Call::CaptureInterval).await.is_null());
        assert!(daemon.state().recording.unwrap().capture_interval.is_none());
        request(Call::RecordResume {
            session_id: session_id.clone(),
        })
        .await;
        let resumed = daemon.state().recording.unwrap();
        assert_eq!(resumed.session_id, session_id);
        let second = resumed.capture_interval.unwrap();
        assert_ne!(first, second);
        assert_eq!(
            request(Call::CaptureInterval).await,
            json!({"meeting": second})
        );
        request(Call::RecordStop { session_id }).await;
        assert!(request(Call::CaptureInterval).await.is_null());
        daemon.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_publish_state_cannot_regress_paused_status_and_lagged_resync_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine);
        let started = d
            .handle(Request::new(
                Call::RecordStart(RecordStartParams::default()),
            ))
            .await
            .outcome
            .unwrap();
        let session_id = started["session_id"].as_str().unwrap().to_owned();

        let rx = d.shared.bus.subscribe();
        let slow_rx = d.shared.bus.subscribe();
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *lock(&d.shared.state_gate.0) = Some((enter_tx, rel_rx));

        // Publisher 1 samples Running, then pauses before finishing state()/bus.publish().
        let s1 = Arc::clone(&d.shared);
        let t1 = std::thread::spawn(move || s1.publish_state());
        enter_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Publisher 2 pauses the recording and attempts to publish Paused.
        let s2 = Arc::clone(&d.shared);
        let sid = session_id.clone();
        let t2 = std::thread::spawn(move || {
            with_active_session(&s2, &sid, |active| {
                active.handle.pause()?;
                Ok(json!({"paused": true}))
            })
            .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(
            lock(&d.shared.session)
                .as_ref()
                .map(|a| a.handle.status().status),
            Some(RecordingStatus::Paused)
        ) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for active session to pause"
            );
            std::thread::yield_now();
        }

        // Release publisher 1; publisher 2 must enqueue Paused strictly after Running.
        rel_tx.send(()).unwrap();
        t1.join().unwrap();
        t2.join().unwrap();

        let mut statuses = Vec::new();
        while let Some(event) = rx.try_next() {
            if let Event::State(state) = event
                && let Some(rec) = state.recording
            {
                statuses.push(rec.status);
            }
        }
        assert_eq!(
            statuses,
            vec![RecordingStatus::Recording, RecordingStatus::Paused]
        );

        // Overflow a slow subscriber's bounded queue so it genuinely receives Event::Lagged
        // and confirm resync_after restores Paused.
        for i in 0..=crate::bus::DEFAULT_CAPACITY {
            d.shared.bus.publish(Event::NotificationDismissed {
                id: format!("overflow-{i}"),
            });
        }
        let lagged = slow_rx.try_next().expect("slow subscriber must lag");
        assert!(matches!(lagged, Event::Lagged { .. }), "got {lagged:?}");
        let resync = d.resync_after(&lagged);
        let resync_status = resync.into_iter().find_map(|event| match event {
            Event::State(state) => state.recording.map(|r| r.status),
            _ => None,
        });
        assert_eq!(resync_status, Some(RecordingStatus::Paused));
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_integration_prompts_drops_integrations_lock_before_listing_accounts() {
        struct ParkedAccounts {
            entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }
        impl crate::integrations::IntegrationMaintenance for ParkedAccounts {
            fn reload(&self) -> Result<(), IpcError> {
                Ok(())
            }
            fn keep_alive(&self) -> Result<Vec<NotificationRequest>, IpcError> {
                Ok(Vec::new())
            }
            fn sync(
                &self,
                _: Option<&str>,
                _: bool,
            ) -> Result<Vec<broscribe_integrations::SyncRow>, IpcError> {
                Ok(Vec::new())
            }
            fn native_calendar(
                &self,
                _: broscribe_platform::CalendarProvider,
                _: broscribe_ipc::SystemCalendarAction,
            ) -> Result<broscribe_integrations::IntegrationStatus, IpcError> {
                Err(IpcError::new("not_configured", "unused"))
            }
            fn native_generation(
                &self,
                _: broscribe_platform::CalendarProvider,
            ) -> Result<Option<u64>, IpcError> {
                Ok(None)
            }
            fn calendar_generation(
                &self,
                _: broscribe_integrations::IntegrationId,
            ) -> Result<Option<u64>, IpcError> {
                Ok(None)
            }
            fn google_authority(
                &self,
            ) -> Result<Option<broscribe_integrations::GoogleCalendarStamp>, IpcError> {
                Ok(None)
            }
            fn remote_authority(
                &self,
                _: &broscribe_core::calendar::AccountRef,
            ) -> Result<Option<broscribe_integrations::AccountAuthority>, IpcError> {
                Ok(None)
            }
            fn remote_calendar_events(
                &self,
            ) -> Result<crate::integrations::CalendarRead, IpcError> {
                Ok(Default::default())
            }
            fn list_accounts(
                &self,
            ) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
                let entered = lock(&self.entered).take();
                let release = lock(&self.release).take();
                if let Some(tx) = entered {
                    tx.send(()).unwrap();
                }
                if let Some(rx) = release {
                    rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                Ok(Vec::new())
            }
            fn calendar_accounts(
                &self,
            ) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
                Ok(Vec::new())
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        d.set_integrations(Arc::new(ParkedAccounts {
            entered: Mutex::new(Some(enter_tx)),
            release: Mutex::new(Some(rel_rx)),
        }));
        lock(&d.shared.pending).insert(
            "reauth-1".into(),
            Pending::OpenIntegration(
                NotificationRequest {
                    id: "reauth-1".into(),
                    notice: None,
                    title: "Sign in".into(),
                    body: "Reconnect account".into(),
                    actions: Vec::new(),
                    meeting_id: None,
                },
                "microsoft-graph/11111111111111111111111111111111".into(),
            ),
        );

        let s = Arc::clone(&d.shared);
        let t = std::thread::spawn(move || s.reconcile_integration_prompts());
        enter_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // While list_accounts() is parked (simulating SecretStore::get), `self.integrations`
        // must NOT be held so detection calendar reads and Stop proceed immediately.
        assert!(
            d.shared.integrations.try_lock().is_ok(),
            "self.integrations lock must be dropped before list_accounts()"
        );
        let (read, _) = crate::integrations::cached_calendars(&d.shared, false).unwrap();
        assert!(!read.incomplete);

        rel_tx.send(()).unwrap();
        t.join().unwrap();
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reader_recovery_re_resolves_pid_only_after_confirmed_exit() {
        use broscribe_readers::{
            CallObservation, CallState, IncompleteReason, ReaderBatch, ReaderHealth,
        };
        const ZOOM: &str = "us.zoom.xos";

        let tmp = tempfile::tempdir().unwrap();
        let probe = Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
            std::process::id(),
        ));
        probe.set_alive(700, true);
        let mut cfg = DaemonConfig::new(
            tmp.path().join("library"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            WorkerCommand::new("/bin/false"),
        );
        cfg.data_dir_overridden = true;
        let d = Daemon::new(
            cfg,
            Arc::new(Engine::default()),
            probe.clone(),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        d.finish_startup();
        let mut sub = d.subscribe();
        let calls = Calls::install(&d);
        d.set_reader_monitor(Arc::new(
            broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
                broscribe_platform::MicUser {
                    pid: 700,
                    bundle_id: Some(ZOOM.into()),
                    ..Default::default()
                },
            ]),
        ));
        let session_id = detected_zoom(&d, &calls).await;
        let ((app, pid), gen1) = initial_reader(&d, &mut sub, &session_id).await;
        assert_eq!((app.as_str(), pid), ("zoom", 700));

        // Mark reader as having reported a failed snapshot (as when the host drops it).
        d.handle(Request::new(Call::ReaderEvents {
            session_id: session_id.clone(),
            batch: ReaderBatch {
                session_id: session_id.clone(),
                app: "zoom".into(),
                pid: 700,
                reader_generation: gen1,
                call_observation: CallObservation {
                    sequence: 1,
                    snapshot_started_at_ms: 1_000,
                    state: CallState::Unknown,
                    complete: false,
                },
                health: ReaderHealth {
                    incomplete: Some(IncompleteReason::Failed),
                    ..Default::default()
                },
                events: Vec::new(),
            },
        }))
        .await
        .outcome
        .unwrap();

        let mut now = Instant::now();
        // 1. Old PID 700 is still alive -> must NOT swap to 701 even if 701 is on mic.
        let _ = looked_again(&d, &mut now, &[(701, ZOOM)]);
        assert_eq!(current_reader(&d), (("zoom".into(), 700), gen1));
        assert_eq!(announced(&sub), [(700, gen1)]);

        // 2. Old PID 700 exits, but two Zoom PIDs hold the mic (ambiguous) -> do NOT swap.
        probe.set_alive(700, false);
        let _ = looked_again(&d, &mut now, &[(701, ZOOM), (702, ZOOM)]);
        assert_eq!(current_reader(&d), (("zoom".into(), 700), gen1));
        assert_eq!(announced(&sub), [(700, gen1)]);

        // 3. Single restarted Zoom PID 701 holds the mic -> re-resolve, new incarnation, publish StartReader.
        probe.set_alive(701, true);
        let _ = looked_again(&d, &mut now, &[(701, ZOOM)]);
        let ((new_app, new_pid), gen2) = current_reader(&d);
        assert_eq!((new_app.as_str(), new_pid), ("zoom", 701));
        assert!(gen2 > gen1);
        assert_eq!(announced(&sub), [(701, gen2)]);

        // A batch from the restarted PID at the new generation succeeds.
        d.handle(Request::new(Call::ReaderEvents {
            session_id: session_id.clone(),
            batch: ReaderBatch {
                session_id,
                app: "zoom".into(),
                pid: 701,
                reader_generation: gen2,
                call_observation: CallObservation {
                    sequence: 1,
                    snapshot_started_at_ms: 20_000,
                    state: CallState::Active,
                    complete: true,
                },
                health: ReaderHealth::default(),
                events: Vec::new(),
            },
        }))
        .await
        .outcome
        .unwrap();
        d.finish().await;
    }

    async fn zoom_reader_with_journal(d: &Daemon) -> (String, u32, u64, PathBuf) {
        const ZOOM: &str = "us.zoom.xos";
        let calls = Calls::install(d);
        d.set_reader_monitor(Arc::new(
            broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
                broscribe_platform::MicUser {
                    pid: 700,
                    bundle_id: Some(ZOOM.into()),
                    ..Default::default()
                },
            ]),
        ));
        let session_id = detected_zoom(d, &calls).await;
        let ((_, pid), generation) = current_reader(d);
        let journal_dir = d.shared.cfg.journal_root().join(&session_id);
        // Seed a minimal session.json so owned_journal_file and proof bindings work.
        std::fs::create_dir_all(&journal_dir).unwrap();
        if !journal_dir.join("session.json").exists() {
            std::fs::write(
                journal_dir.join("session.json"),
                format!(
                    "{{\"version\":1,\"session_id\":\"{session_id}\",\"started_at\":\"2026-06-01T12:00:00Z\",\"meta\":{{}}}}\n"
                ),
            )
            .unwrap();
        }
        (session_id, pid, generation, journal_dir)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_mark_writes_recover_for_captions_and_roster_while_refusing_foreign_edits() {
        use broscribe_readers::{
            CallObservation, CallState, CaptionEvent, ReaderBatch, ReaderEvent, ReaderHealth,
            RosterEvent, RosterMember,
        };

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let (session_id, pid, gen1, journal_dir) = zoom_reader_with_journal(&d).await;
        let captions_path = journal_dir.join("captions.jsonl");
        let roster_path = journal_dir.join("roster.json");

        let make_batch = |seq: u64, events: Vec<ReaderEvent>| ReaderBatch {
            session_id: session_id.clone(),
            app: "zoom".into(),
            pid,
            reader_generation: gen1,
            call_observation: CallObservation {
                sequence: seq,
                snapshot_started_at_ms: seq * 1_000,
                state: CallState::Active,
                complete: true,
            },
            health: ReaderHealth::default(),
            events,
        };
        let caption = |text: &str| {
            ReaderEvent::Caption(CaptionEvent {
                caption_id: format!("cap-{text}"),
                revision: 1,
                speaker_name: "Alice Example".into(),
                is_self: false,
                text: text.into(),
                observed_s: 1.0,
                start_s: 0.5,
                end_s: 1.0,
            })
        };
        let roster = |name: &str| {
            ReaderEvent::Roster(RosterEvent {
                observed_s: 1.0,
                members: vec![RosterMember {
                    name: name.into(),
                    email: None,
                    is_self: false,
                }],
            })
        };

        // 1. Captions: pre-rename proof failure on first creation unlinks captions.jsonl.
        broscribe_core::fsutil::fail_next_rename_for(Some(".captions.jsonl.mark"));
        assert!(
            crate::readers::append(
                &d.shared,
                &session_id,
                make_batch(1, vec![caption("first")])
            )
            .is_err()
        );
        assert!(
            !captions_path.exists(),
            "first-creation captions.jsonl must be removed when proof fails"
        );
        crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(2, vec![caption("first")]),
        )
        .unwrap();
        let after_first = std::fs::read(&captions_path).unwrap();

        // 2. Captions: pre-rename proof failure on append truncates back to previous length.
        broscribe_core::fsutil::fail_next_rename_for(Some(".captions.jsonl.mark"));
        assert!(
            crate::readers::append(
                &d.shared,
                &session_id,
                make_batch(3, vec![caption("second")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&captions_path).unwrap(), after_first);
        crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(4, vec![caption("second")]),
        )
        .unwrap();

        // 3. Captions: post-rename dir-sync failure on `.mark` adopts the new mark cleanly.
        broscribe_core::fsutil::fail_next_dir_sync_for(Some(".captions.jsonl.mark"));
        crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(5, vec![caption("third")]),
        )
        .unwrap();
        crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(6, vec![caption("fourth")]),
        )
        .unwrap();
        assert!(
            broscribe_core::lifecycle::owned_journal_file(&journal_dir, "captions.jsonl")
                .unwrap()
                .is_some()
        );

        // 4. Roster: pre-rename proof failure rolls back creation & updates; post-rename sync adopts.
        broscribe_core::fsutil::fail_next_rename_for(Some(".roster.json.mark"));
        assert!(
            crate::readers::append(
                &d.shared,
                &session_id,
                make_batch(7, vec![roster("Alice Example")])
            )
            .is_err()
        );
        assert!(!roster_path.exists());
        crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(8, vec![roster("Alice Example")]),
        )
        .unwrap();
        let roster_v1 = std::fs::read(&roster_path).unwrap();

        broscribe_core::fsutil::fail_next_rename_for(Some(".roster.json.mark"));
        assert!(
            crate::readers::append(
                &d.shared,
                &session_id,
                make_batch(9, vec![roster("Bob Example")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&roster_path).unwrap(), roster_v1);

        broscribe_core::fsutil::fail_next_dir_sync_for(Some(".roster.json.mark"));
        crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(10, vec![roster("Bob Example")]),
        )
        .unwrap();
        crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(11, vec![roster("Carol Example")]),
        )
        .unwrap();
        assert!(
            broscribe_core::lifecycle::owned_journal_file(&journal_dir, "roster.json")
                .unwrap()
                .is_some()
        );

        // 5. Foreign tampering on captions.jsonl is still refused and never truncated.
        let mut tampered = std::fs::read(&captions_path).unwrap();
        tampered.extend_from_slice(b"foreign-line\n");
        std::fs::write(&captions_path, &tampered).unwrap();
        assert!(
            crate::readers::append(
                &d.shared,
                &session_id,
                make_batch(12, vec![caption("fifth")])
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&captions_path).unwrap(), tampered);
        d.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn unix_captions_append_preserves_concurrent_sentinel_on_normal_and_failed_proof() {
        use broscribe_readers::{
            CallObservation, CallState, CaptionEvent, ReaderBatch, ReaderEvent, ReaderHealth,
        };
        use std::io::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let (session_id, pid, gen1, journal_dir) = zoom_reader_with_journal(&d).await;
        let captions_path = journal_dir.join("captions.jsonl");

        let make_batch = |seq: u64, text: &str| ReaderBatch {
            session_id: session_id.clone(),
            app: "zoom".into(),
            pid,
            reader_generation: gen1,
            call_observation: CallObservation {
                sequence: seq,
                snapshot_started_at_ms: seq * 1_000,
                state: CallState::Active,
                complete: true,
            },
            health: ReaderHealth::default(),
            events: vec![ReaderEvent::Caption(CaptionEvent {
                caption_id: format!("cap-{seq}"),
                revision: 1,
                speaker_name: "Pat Example".into(),
                is_self: false,
                text: text.into(),
                observed_s: seq as f64,
                start_s: seq as f64 - 0.5,
                end_s: seq as f64,
            })],
        };

        // Baseline caption creates `captions.jsonl` and its proof.
        crate::readers::append(&d.shared, &session_id, make_batch(1, "baseline")).unwrap();
        let baseline_mark =
            broscribe_core::cleanup::verified_journal_metadata_mark(&captions_path).unwrap();

        // Case 1: Normal completion — pause after seek, append a sentinel through another
        // handle. O_APPEND writes the daemon's caption after the sentinel, length drift
        // refuses publication, and the sentinel survives intact.
        let sentinel_a = b"{\"sentinel\":\"after-seek-normal\"}\n";
        let hook_path = captions_path.clone();
        broscribe_core::ledger::on_next_append_after_seek(Some(Box::new(move || {
            let mut other = std::fs::OpenOptions::new()
                .append(true)
                .open(&hook_path)
                .unwrap();
            other.write_all(sentinel_a).unwrap();
        })));
        assert!(
            crate::readers::append(
                &d.shared,
                &session_id,
                make_batch(2, "caption-longer-than-sentinel-normal")
            )
            .is_err()
        );
        let bytes_a = std::fs::read(&captions_path).unwrap();
        assert!(
            bytes_a.windows(sentinel_a.len()).any(|w| w == sentinel_a),
            "concurrent sentinel must survive normal append attempt"
        );
        assert_eq!(
            broscribe_core::cleanup::journal_metadata_mark(&captions_path).as_ref(),
            Some(&baseline_mark)
        );

        // Reset captions.jsonl to baseline mark so Case 2 starts from a clean verified file.
        let baseline_end = match &baseline_mark {
            broscribe_core::ledger::Mark::FullFile { len, .. } => *len as usize,
            _ => unreachable!(),
        };
        std::fs::write(&captions_path, &bytes_a[..baseline_end]).unwrap();

        // Case 2: Forced proof failure — inject a competing write AFTER successful length
        // validation and immediately BEFORE proof publication so the rename fault is genuinely
        // consumed, rollback's `mark.matches_handle` detects the concurrent write, and all
        // bytes (baseline, daemon caption, and sentinel) plus the baseline proof stay intact.
        let sentinel_b = b"{\"sentinel\":\"before-forced-proof-fail\"}\n";
        let hook_path = captions_path.clone();
        broscribe_core::fsutil::fail_next_rename_for(Some(".captions.jsonl.mark"));
        crate::readers::on_next_captions_proof(Some(Box::new(move || {
            let mut other = std::fs::OpenOptions::new()
                .append(true)
                .open(&hook_path)
                .unwrap();
            other.write_all(sentinel_b).unwrap();
        })));
        let proof_err = crate::readers::append(
            &d.shared,
            &session_id,
            make_batch(3, "caption-longer-than-sentinel-forced-proof"),
        )
        .unwrap_err();
        assert!(
            proof_err
                .message
                .contains("injected pre-rename publication error"),
            "rename fault must actually be consumed by proof write, got: {proof_err:?}"
        );
        let bytes_b = std::fs::read(&captions_path).unwrap();
        assert!(
            bytes_b
                .windows(b"caption-longer-than-sentinel-forced-proof".len())
                .any(|w| w == b"caption-longer-than-sentinel-forced-proof"),
            "daemon caption must not be truncated when concurrent sentinel is present"
        );
        assert!(
            bytes_b.windows(sentinel_b.len()).any(|w| w == sentinel_b),
            "concurrent sentinel must survive forced proof failure rollback"
        );
        assert_eq!(
            broscribe_core::cleanup::journal_metadata_mark(&captions_path).as_ref(),
            Some(&baseline_mark)
        );
        d.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ask_user_event_with_stale_generation_never_attaches_old_title_to_new_call() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let d = daemon(tmp.path(), engine);
        write_config(
            tmp.path(),
            "[notifications]\nshow_meeting_title = true\n\n[detect.policies]\nzoom = \"ask\"\n",
        );

        let zoom_user = broscribe_platform::MicUser {
            pid: 99,
            bundle_id: Some("us.zoom.xos".into()),
            responsible_pid: Some(99),
            responsible_bundle_id: Some("us.zoom.xos".into()),
        };
        let mic = Arc::new(broscribe_platform::fakes::FakeMicUsageMonitor::new(vec![
            zoom_user.clone(),
        ]));
        struct SharedMic(Arc<broscribe_platform::fakes::FakeMicUsageMonitor>);
        impl broscribe_platform::MicUsageMonitor for SharedMic {
            fn mic_users(&self) -> broscribe_platform::Result<Vec<broscribe_platform::MicUser>> {
                self.0.mic_users()
            }
        }
        let clock = Arc::new(broscribe_detect::FakeClock::default());
        struct SharedClock(Arc<broscribe_detect::FakeClock>);
        impl broscribe_detect::Clock for SharedClock {
            fn now(&self) -> Instant {
                self.0.now()
            }
            fn wall(&self) -> std::time::SystemTime {
                self.0.wall()
            }
        }
        d.start_detection(
            Box::new(SharedMic(mic.clone())),
            Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
            Box::new(SharedClock(clock.clone())),
        )
        .unwrap();

        // Call 1 enters Asking (generation 1).
        let events1 = crate::detection::poll(&d.shared).unwrap().unwrap();
        let gen1 = events1
            .iter()
            .find_map(|e| match e {
                broscribe_detect::DetectEvent::AskUser {
                    app_id, generation, ..
                } if app_id == "zoom" => Some(*generation),
                _ => None,
            })
            .expect("call 1 AskUser generation");

        // Call 1 ends and Call 2 enters Asking (generation 2) before Call 1's
        // delayed `spawn_blocking` prompt publication runs.
        mic.set(Vec::new());
        let _ = crate::detection::poll(&d.shared).unwrap();
        clock.advance(Duration::from_secs(21));
        let _ = crate::detection::poll(&d.shared).unwrap();
        clock.advance(Duration::from_secs(35));
        mic.set(vec![zoom_user]);
        let events2 = crate::detection::poll(&d.shared).unwrap().unwrap();
        let gen2 = events2
            .iter()
            .find_map(|e| match e {
                broscribe_detect::DetectEvent::AskUser {
                    app_id, generation, ..
                } if app_id == "zoom" => Some(*generation),
                _ => None,
            })
            .expect("call 2 AskUser generation");
        assert!(gen2 > gen1);

        // Delayed Call 1 publication carrying stale `gen1` must be dropped.
        let call1_params =
            crate::detection::detected_start("zoom".into(), Some("Call 1 Title".into()));
        assert!(
            d.ask_to_record_if_asking_generation(call1_params, Some(gen1))
                .is_none()
        );

        // Call 2 publication carrying `gen2` succeeds with Call 2's title.
        let call2_params =
            crate::detection::detected_start("zoom".into(), Some("Call 2 Title".into()));
        let prompt2 = d
            .ask_to_record_if_asking_generation(call2_params, Some(gen2))
            .expect("call 2 prompt");
        assert!(
            d.state()
                .pending_notifications
                .iter()
                .any(|n| n.id == prompt2 && n.body.contains("Call 2 Title"))
        );
        d.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_journal_partial_rescue_preview_confirm_retry_and_discard() {
        struct JournalEngine;
        impl CaptureEngine for JournalEngine {
            fn start(
                &self,
                _: SessionConfig,
                _: CaptureOutputs,
            ) -> broscribe_core::Result<Box<dyn SessionHandle>> {
                Err(Error::Internal("unused".into()))
            }
            fn recover_orphans(
                &self,
                root: &std::path::Path,
                library_root: &std::path::Path,
            ) -> broscribe_core::Result<OrphanRecovery> {
                let rec = journal::recover_orphans(root, library_root)?;
                Ok(OrphanRecovery {
                    recovered: rec
                        .recovered
                        .into_iter()
                        .map(|s| StoppedSession {
                            session_id: s.manifest.session_id,
                            journal_dir: s.dir,
                        })
                        .collect(),
                    failed: rec
                        .failed
                        .into_iter()
                        .map(|f| {
                            let corrupt = f.corrupt();
                            broscribe_ipc::OrphanFailure {
                                session_id: f
                                    .dir
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                                journal_dir: f.dir,
                                code: f.error.code().to_owned(),
                                corrupt,
                            }
                        })
                        .collect(),
                })
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = DaemonConfig::new(
            tmp.path().join("library"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            WorkerCommand::new("/bin/false"),
        );
        cfg.data_dir_overridden = true;
        let d = Daemon::new(
            cfg,
            Arc::new(JournalEngine),
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        d.shared.startup_pending.store(false, Ordering::Release);
        let root = d.shared.cfg.journal_root();
        let library = d.shared.lib.root().to_path_buf();
        let session = "s-20261229-190001-part";
        let mut w = journal::JournalWriter::create(
            &root,
            session,
            journal::SessionMeta {
                library_root: Some(library.clone()),
                ..journal::SessionMeta::default()
            },
            2.0,
            999_999,
        )
        .unwrap();
        for track in journal::Track::ALL {
            w.begin_segment(track, 0, None, 16_000, 0).unwrap();
            w.append(track, 0, &vec![0.15; 32_000]).unwrap();
        }
        w.append(journal::Track::Mic, 2_000_000_000, &vec![0.2; 16_000])
            .unwrap();
        w.append(journal::Track::System, 2_000_000_000, &vec![0.25; 19_200])
            .unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);
        let sys_open = journal::chunk_path(&dir, journal::Track::System, 1);
        let sys_backup = tmp.path().join("sys-open-daemon.bak");
        std::fs::rename(&sys_open, &sys_backup).unwrap();

        sweep_orphans(&d.shared).unwrap();
        assert!(
            d.state()
                .journal_issues
                .iter()
                .any(|i| { i.session_id == session && i.code == journal::OPEN_CHUNK_MISSING })
        );

        // An unsaved recording still uses the journal proof alone.
        let unsaved =
            preview_journal_resolution(&d.shared, session, JournalResolution::Discard, &library)
                .unwrap();
        assert!(unsaved["already_saved_meeting_id"].is_null());
        assert_eq!(
            unsaved["preview_token"],
            journal::capture_discard_proof(&dir, session, &library)
                .unwrap()
                .1
        );

        // Preview returns missing chunk and token without mutating journal.
        let preview = d
            .handle(call(Call::RecordResolveJournalPreview {
                session_id: session.into(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
            }))
            .await
            .outcome
            .unwrap();
        let token = preview["preview_token"].as_str().unwrap().to_owned();
        assert_eq!(preview["originals_preserved"], true);
        assert_eq!(preview["missing_chunks"].as_array().unwrap().len(), 1);

        // Missing confirmation or token is refused; wrong token yields preview_changed.
        assert_eq!(
            d.handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: None,
            }))
            .await
            .outcome
            .unwrap_err()
            .code,
            "confirmation_required"
        );
        assert_eq!(
            d.handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: Some("wrong-token".into()),
            }))
            .await
            .outcome
            .unwrap_err()
            .code,
            broscribe_core::confirmation::CHANGED_CODE
        );

        // Retry while still missing returns journal_open_chunk_missing without mutating disk.
        assert_eq!(
            d.handle(call(Call::RecordRetry {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
            }))
            .await
            .outcome
            .unwrap_err()
            .code,
            journal::OPEN_CHUNK_MISSING
        );

        // Valid confirmation queues once; repeating is idempotent.
        let queued1 = d
            .handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: Some(token.clone()),
            }))
            .await
            .outcome
            .unwrap();
        let queued2 = d
            .handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: Some(token),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(queued1["status"], "queued");
        assert_eq!(queued1["job_id"], queued2["job_id"]);

        // Restoring the missing chunk lets RecordRetry recover cleanly.
        std::fs::rename(&sys_backup, &sys_open).unwrap();
        let retried = d
            .handle(call(Call::RecordRetry {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(retried["recovered"], true);
        assert!(d.state().journal_issues.is_empty());
        d.finish().await;
    }

    async fn saved_partial_journal(
        d: &Daemon,
        tmp: &tempfile::TempDir,
        session: &str,
    ) -> (MeetingId, String, PathBuf) {
        d.shared.startup_pending.store(false, Ordering::Release);
        let root = d.shared.cfg.journal_root();
        let library = d.shared.lib.root().to_path_buf();
        let mut w = journal::JournalWriter::create(
            &root,
            session,
            journal::SessionMeta {
                library_root: Some(library.clone()),
                ..journal::SessionMeta::default()
            },
            2.0,
            999_999,
        )
        .unwrap();
        for track in journal::Track::ALL {
            w.begin_segment(track, 0, None, 16_000, 0).unwrap();
            w.append(track, 0, &vec![0.15; 32_000]).unwrap();
        }
        w.append(journal::Track::Mic, 2_000_000_000, &vec![0.2; 19_200])
            .unwrap();
        w.append(journal::Track::System, 2_000_000_000, &vec![0.25; 19_200])
            .unwrap();
        let dir = w.dir().to_owned();
        let started_at = journal::load_manifest(&dir).unwrap().started_at;
        std::mem::forget(w);

        let mic_open = journal::chunk_path(&dir, journal::Track::Mic, 1);
        let sys_open = journal::chunk_path(&dir, journal::Track::System, 1);
        let mic_bak = tmp.path().join("mic-open-daemon-prog.bak");
        let sys_bak = tmp.path().join("sys-open-daemon-prog.bak");
        std::fs::rename(&mic_open, &mic_bak).unwrap();
        std::fs::rename(&sys_open, &sys_bak).unwrap();

        sweep_orphans(&d.shared).unwrap();
        let p2 = d
            .handle(call(Call::RecordResolveJournalPreview {
                session_id: session.into(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
            }))
            .await
            .outcome
            .unwrap();
        let tok2 = p2["preview_token"].as_str().unwrap().to_owned();
        let gaps2: Vec<schema::MissingAudioGap> =
            serde_json::from_value(p2["missing_chunks"].clone()).unwrap();
        assert_eq!(gaps2.len(), 2);

        // Simulate saved 2-gap partial meeting + Done job on disk.
        let meeting_id = d.shared.lib.new_meeting_id().unwrap();
        d.shared
            .lib
            .write(|tx| {
                let mut m = schema::Meeting::new(
                    meeting_id.clone(),
                    schema::Source::Recording,
                    started_at.fixed_offset(),
                );
                m.source_id = Some(format!("recording:{session}"));
                m.duration_s = 2.0;
                m.processing.status = schema::ProcessingStatus::Done;
                m.processing.missing_audio_gaps = gaps2.clone();
                m.processing.partial_rescue_token = Some(tok2.clone());
                m.processing.partial_rescue_chunks =
                    journal::recover_partial_in_memory(&dir, tx.root(), &tok2)?.chunks;
                let mdir = tx.create_meeting_dir(&m)?;
                let audio_bytes = b"synthetic-partial-aac-bytes";
                let audio_path = mdir.join("audio.m4a");
                std::fs::write(&audio_path, audio_bytes)?;
                m.recording = Some(schema::Recording {
                    state: schema::RecordingState::Available,
                    handling: schema::Handling::Copy,
                    path: std::path::PathBuf::from("audio.m4a"),
                    original_path: None,
                    sha256: schema::sha256_hex(audio_bytes),
                    bytes: audio_bytes.len() as u64,
                    source_sha256: None,
                    sources: Vec::new(),
                    retention_override: None,
                    delete_after: None,
                });
                let ledger = broscribe_core::ledger::Store::library(tx.root());
                let owner = broscribe_core::ledger::Owner::Meeting(meeting_id.clone());
                ledger.relocate_meeting(&meeting_id, &mdir)?;
                ledger.record_mark(
                    &owner,
                    &audio_path,
                    broscribe_core::ledger::Kind::Recording,
                    broscribe_core::ledger::full_bytes_mark(audio_bytes),
                )?;
                tx.save_recovered_meeting(&m, mdir)?;
                let q = Queue::open(tx.root())?;
                let jid = q.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    json!({
                        "session_id": session,
                        "journal_dir": dir,
                        "cutoff": null,
                        "partial_rescue": {
                            "preview_token": tok2,
                            "missing_chunks": gaps2,
                        }
                    }),
                )?;
                q.set_state(tx, &jid, JobState::Done, None)?;
                let journals = broscribe_core::ledger::Store::journal(&root, tx.root());
                journals.record(
                    &broscribe_core::ledger::Owner::Session(session.into()),
                    &dir,
                    broscribe_core::ledger::Kind::Journal,
                )?;
                journals.adopt(session, &meeting_id)?;
                ledger.adopt(session, &meeting_id)?;
                Ok(())
            })
            .unwrap();
        (meeting_id, tok2, mic_bak)
    }

    #[tokio::test]
    async fn save_partial_journal_allows_strict_improvement_and_refuses_regression() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = "s-20261229-190002-prog";
        let (meeting_id, tok2, mic_bak) = saved_partial_journal(&d, &tmp, session).await;
        let library = d.shared.lib.root().to_path_buf();
        let dir = d.shared.cfg.journal_root().join(session);
        let mic_open = journal::chunk_path(&dir, journal::Track::Mic, 1);

        // Exact same 2-gap token returns already_saved.
        let same2 = d
            .handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: Some(tok2),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(same2["status"], "already_saved");

        // Restore mic tail (2 gaps -> 1 gap): must queue upgrade, NOT already_saved.
        std::fs::rename(&mic_bak, &mic_open).unwrap();
        let p1 = d
            .handle(call(Call::RecordResolveJournalPreview {
                session_id: session.into(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
            }))
            .await
            .outcome
            .unwrap();
        let tok1 = p1["preview_token"].as_str().unwrap().to_owned();
        let gaps1: Vec<schema::MissingAudioGap> =
            serde_json::from_value(p1["missing_chunks"].clone()).unwrap();
        assert_eq!(gaps1.len(), 1);
        let q1 = d
            .handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: Some(tok1.clone()),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(q1["status"], "queued");

        // Simulate 1-gap meeting saved (duration 3.2s) and Done job.
        d.shared
            .lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&meeting_id)?;
                m.duration_s = 3.2;
                m.processing.missing_audio_gaps = gaps1.clone();
                m.processing.partial_rescue_token = Some(tok1.clone());
                tx.save_meeting(&m)?;
                let q = Queue::open(tx.root())?;
                let jid = JobId::for_key(RECORD_FINAL_KIND, session);
                q.set_state(tx, &jid, JobState::Done, None)?;
                Ok(())
            })
            .unwrap();

        // Exact same 1-gap token returns already_saved.
        let same1 = d
            .handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: Some(tok1),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(same1["status"], "already_saved");

        // Move mic tail back offline (1 gap -> 2 gaps regression): refused with partial_rescue_regression.
        std::fs::rename(&mic_open, &mic_bak).unwrap();
        let p_reg = d
            .handle(call(Call::RecordResolveJournalPreview {
                session_id: session.into(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
            }))
            .await
            .outcome
            .unwrap();
        let tok_reg = p_reg["preview_token"].as_str().unwrap().to_owned();
        let err = d
            .handle(call(Call::RecordResolveJournal {
                session_id: session.into(),
                request_id: broscribe_ipc::RequestId::random(),
                resolution: JournalResolution::SavePartial,
                library_root: library.clone(),
                confirmed: true,
                expect_preview: Some(tok_reg),
            }))
            .await
            .outcome
            .unwrap_err();
        assert_eq!(
            err.code,
            broscribe_ipc::recording_words::PARTIAL_RESCUE_REGRESSION
        );
        d.finish().await;
    }

    #[tokio::test]
    async fn partial_discard_requires_verified_saved_audio_at_preview_and_confirmation() {
        use broscribe_core::ledger::{Owner, Store};
        use broscribe_ipc::recording_words::SAVED_AUDIO_UNVERIFIED;
        use std::fs;

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path(), Arc::new(Engine::default()));
        let session = "s-20261229-190003-aabb";
        let (id, _, _) = saved_partial_journal(&d, &tmp, session).await;
        let lib = &d.shared.lib;
        let root = d.shared.cfg.journal_root();
        let dir = root.join(session);
        let audio = lib.meeting_dir(&id).unwrap().join("audio.m4a");
        let bytes = fs::read(&audio).unwrap();
        let proof = || journal::capture_discard_proof(&dir, session, lib.root()).unwrap();
        let before = proof();
        let preview = || {
            preview_journal_resolution(&d.shared, session, JournalResolution::Discard, lib.root())
        };
        let reviewed = preview().unwrap();
        assert_eq!(reviewed["already_saved_meeting_id"], json!(id));
        assert_eq!(reviewed["originals_preserved"], false);
        let token = reviewed["preview_token"].as_str().unwrap();
        // The journal alone would authorize discarding an unsaved recording.
        assert_ne!(token, before.1);
        let refused = || {
            assert_eq!(preview().unwrap_err().code, SAVED_AUDIO_UNVERIFIED);
            let err = discard_legacy_journal(&d.shared, session, lib.root(), true, Some(token))
                .unwrap_err();
            assert_eq!(err.code, SAVED_AUDIO_UNVERIFIED);
            assert_eq!(proof(), before);
            assert!(!lifecycle::discard_fenced(lib.root(), &root, session));
        };
        fs::remove_file(&audio).unwrap();
        refused();
        let mut changed = bytes.clone();
        changed[10] ^= 1;
        fs::write(&audio, changed).unwrap();
        refused();
        fs::write(&audio, bytes).unwrap();
        let ledger = Store::library(lib.root()).file(&Owner::Meeting(id.clone()));
        let backup = tmp.path().join("meeting-ledger");
        fs::rename(&ledger, &backup).unwrap();
        refused();
        fs::rename(backup, ledger).unwrap();
        let set_state = |state| {
            lib.write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                meeting.recording.as_mut().unwrap().state = state;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        };
        // A deletion flag alone cannot stand in for the last copy. An exact
        // restoration is valid even before playback updates a stale status.
        set_state(schema::RecordingState::Deleted);
        refused();
        set_state(schema::RecordingState::Missing);
        assert_eq!(preview().unwrap()["preview_token"], token);
        assert_eq!(
            lib.load_meeting(&id).unwrap().recording.unwrap().state,
            schema::RecordingState::Missing
        );
        d.finish().await;
    }

    #[tokio::test]
    async fn partial_discard_rechecks_saved_audio_before_cleanup_and_on_retry() {
        use broscribe_core::cleanup::{Doubt, Target, pending_entry};
        use std::fs;

        let tmp = tempfile::tempdir().unwrap();
        // Exercise an alias above the journal, as with /var on macOS.
        let profile = tmp.path().join("profile");
        #[cfg(unix)]
        std::os::unix::fs::symlink(".", &profile).unwrap();
        #[cfg(not(unix))]
        fs::create_dir(&profile).unwrap();
        let d = daemon(&profile, Arc::new(Engine::default()));
        let session = "s-20261229-190004-aabb";
        let (id, saved_token, _) = saved_partial_journal(&d, &tmp, session).await;
        let lib = &d.shared.lib;
        let root = d.shared.cfg.journal_root();
        let dir = root.join(session);
        let audio = lib.meeting_dir(&id).unwrap().join("audio.m4a");
        let bytes = fs::read(&audio).unwrap();
        let proof = || {
            journal::capture_discard_proof(&dir, session, lib.root())
                .unwrap()
                .0
        };
        let before = proof();
        // Persist confirmation without starting the background cleanup yet.
        lib.write(|tx| {
            lifecycle::replace_discard_intent_with_proof(
                tx,
                &root,
                session,
                true,
                Some(before.clone()),
            )
        })
        .unwrap();
        let retained = || {
            assert!(!discard_cleanup(&d.shared, session).unwrap());
            let entry = pending_entry(lib.root(), &Target::Session(session.into()))
                .unwrap()
                .unwrap();
            assert!(entry.untouched && entry.can_keep_discard(), "{entry:?}");
            assert!(
                entry
                    .items
                    .iter()
                    .any(|item| item.reason == Doubt::RetainedCapture)
            );
            assert!(lifecycle::discard_fenced(lib.root(), &root, session));
            assert_eq!(proof(), before);
        };
        // Moving the meeting or damaging the session record after confirmation
        // must still leave a pending discard that offers Keep recording.
        let folder = audio.parent().unwrap();
        let moved = tmp.path().join("moved");
        fs::rename(folder, &moved).unwrap();
        retained();
        fs::rename(moved, folder).unwrap();
        let ledger = broscribe_core::ledger::Store::library(lib.root())
            .file(&broscribe_core::ledger::Owner::Session(session.into()));
        let original = fs::read(&ledger).unwrap();
        fs::write(&ledger, b"{").unwrap();
        retained();
        fs::write(ledger, original).unwrap();
        fs::remove_file(&audio).unwrap();
        retained();
        fs::write(&audio, vec![0; bytes.len()]).unwrap();
        retained();
        assert_eq!(
            lib.load_meeting(&id)
                .unwrap()
                .processing
                .partial_rescue_token,
            Some(saved_token)
        );
        fs::write(&audio, &bytes).unwrap();
        assert!(discard_cleanup(&d.shared, session).unwrap());
        assert!(!dir.exists());
        assert!(!lifecycle::discard_fenced(lib.root(), &root, session));
        assert!(
            lib.load_meeting(&id)
                .unwrap()
                .processing
                .partial_rescue_token
                .is_none()
        );
        assert_eq!(fs::read(audio).unwrap(), bytes);
        d.finish().await;
    }
}
