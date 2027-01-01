//! Background IPC transport. GPUI remains the sole UI-loop owner.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use broscribe_core::maintenance::{Mode, ModeLease};
use broscribe_ipc::live::LiveSnapshot;
use broscribe_ipc::protocol::CaptureInterval;
use broscribe_ipc::{AgentPing, AgentReadiness};
use broscribe_ipc::{Call, Event, IpcError, RecordingStatus};
use broscribe_platform_native::ipc::{CallError, Client, DEFAULT_TIMEOUT, Endpoint, Subscription};
use futures::channel::oneshot;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Task, WeakEntity,
    Window, div,
};
use serde_json::Value;

use crate::i18n::{self, Key, Locale};
use crate::readers::AppReaders;
use crate::views::panel::PanelModel;
use crate::visual_session::{CaptureOwner, VisualCapture};

/// Outcome of a bounded event-stream wait.
pub enum EventPoll {
    Event(Event),
    Timeout,
    Closed,
}

pub trait EventStream: Send {
    /// The next event; `Ok(None)` once the stream ended. A broken stream is
    /// [`AGENT_UNREACHABLE`].
    fn next_event(&mut self) -> Result<Option<Event>, IpcError>;

    /// Waits at most `timeout` for the next event, preserving partial lines on
    /// [`EventPoll::Timeout`] so the reader thread can observe shutdown without
    /// dropping or reconnecting an idle stream.
    fn next_event_within(&mut self, timeout: Duration) -> Result<EventPoll, IpcError> {
        let _ = timeout;
        self.next_event().map(|ev| match ev {
            Some(event) => EventPoll::Event(event),
            None => EventPoll::Closed,
        })
    }
}
impl EventStream for Subscription {
    fn next_event(&mut self) -> Result<Option<Event>, IpcError> {
        Subscription::next_event(self).map_err(|e| IpcError::new(AGENT_UNREACHABLE, e.to_string()))
    }

    fn next_event_within(&mut self, timeout: Duration) -> Result<EventPoll, IpcError> {
        match Subscription::next_event_before(self, Instant::now() + timeout) {
            Ok(Some(event)) => Ok(EventPoll::Event(event)),
            Ok(None) => Ok(EventPoll::Closed),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(EventPoll::Timeout),
            Err(error) => Err(IpcError::new(AGENT_UNREACHABLE, error.to_string())),
        }
    }
}

pub trait Transport: Send + Sync {
    /// Opens the agent's event stream; why not as `{code, message}`
    /// ([`AGENT_UNREACHABLE`] when no agent answers).
    fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError>;
    /// The agent's answer, or its `{code, message}`: a refusal of the agent,
    /// or [`AGENT_UNREACHABLE`] / [`AGENT_UNCERTAIN`] when the request did
    /// not get an answer. Callers test the code, never the text.
    fn call(&self, call: Call) -> Result<Value, IpcError>;
}

/// The code of a request that never reached the agent (none runs, the
/// connection was refused or closed, or it is not in normal operation).
pub const AGENT_UNREACHABLE: &str = "daemon_unavailable";
/// The code of a request that may or may not have run: the connection broke
/// after it was sent and the agent could not tell its outcome.
pub const AGENT_UNCERTAIN: &str = "uncertain";
/// The code of a start whose capture stopped before it was committed; its
/// message ends in the capture's stop code.
pub const CAPTURE_FAILED: &str = "capture_failed";
/// The code of an agent that answered but is not in normal operation
/// (maintenance mode, or not ready yet).
pub const AGENT_NOT_OPERATIONAL: &str = "agent_not_operational";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StartRefusalKind {
    DiskLow,
    BusySetup,
    BusyAgent,
    Installing,
    AdmissionDamaged,
    ShuttingDown,
    MicrophonePrivacy,
    DeviceFailed,
    Fallback(IpcError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StartRefusal {
    pub kind: StartRefusalKind,
    pub recovery: Option<broscribe_ipc::recording_words::StartRecovery>,
    pub code: String,
}

impl StartRefusal {
    pub(crate) fn cause_in(&self, locale: crate::i18n::Locale) -> String {
        match &self.kind {
            StartRefusalKind::DiskLow => {
                let mb =
                    (broscribe_ipc::recording_words::MIN_FREE_BYTES / (1024 * 1024)).to_string();
                let minutes =
                    (broscribe_ipc::recording_words::MIN_HEADROOM_SECONDS / 60).to_string();
                crate::i18n::fmt_in(
                    locale,
                    crate::i18n::Key::RecordRefusalDiskLow,
                    &[("mb", &mb), ("minutes", &minutes)],
                )
            }
            StartRefusalKind::BusySetup => {
                crate::i18n::t_in(locale, crate::i18n::Key::RecordRefusalBusySetup).to_owned()
            }
            StartRefusalKind::BusyAgent => {
                crate::i18n::t_in(locale, crate::i18n::Key::RecordRefusalBusyAgent).to_owned()
            }
            StartRefusalKind::Installing => {
                crate::i18n::t_in(locale, crate::i18n::Key::RecordUpdateHeld).to_owned()
            }
            StartRefusalKind::AdmissionDamaged => {
                crate::i18n::t_in(locale, crate::i18n::Key::RecordRefusalAdmissionDamaged)
                    .to_owned()
            }
            StartRefusalKind::ShuttingDown => {
                crate::i18n::t_in(locale, crate::i18n::Key::RecordRefusalShuttingDown).to_owned()
            }
            StartRefusalKind::MicrophonePrivacy => {
                crate::i18n::t_in(locale, crate::i18n::Key::RecordRefusalMicrophonePrivacy)
                    .to_owned()
            }
            StartRefusalKind::DeviceFailed => {
                crate::i18n::t_in(locale, crate::i18n::Key::RecordRefusalDeviceFailed).to_owned()
            }
            StartRefusalKind::Fallback(error) => agent_error_text_in(locale, error),
        }
    }

    pub(crate) fn words_in(&self, locale: crate::i18n::Locale) -> String {
        crate::jobs::failure_text(
            crate::i18n::t_in(locale, crate::i18n::Key::RecordErrorStart),
            &self.cause_in(locale),
            "",
        )
    }
}

pub(crate) fn start_refusal(error: &IpcError, setup_capturing: bool) -> StartRefusal {
    let recovery = broscribe_ipc::recording_words::start_refusal(error, setup_capturing)
        .and_then(|(_, recovery)| recovery);
    let kind = match error.code.as_str() {
        IpcError::DISK_LOW => StartRefusalKind::DiskLow,
        IpcError::BUSY if setup_capturing => StartRefusalKind::BusySetup,
        IpcError::BUSY => StartRefusalKind::BusyAgent,
        IpcError::INSTALLING => StartRefusalKind::Installing,
        IpcError::ADMISSION_DAMAGED => StartRefusalKind::AdmissionDamaged,
        IpcError::SHUTTING_DOWN => StartRefusalKind::ShuttingDown,
        IpcError::MICROPHONE_PRIVACY => StartRefusalKind::MicrophonePrivacy,
        "not_found"
        | "unsupported"
        | "platform"
        | "capture_failed"
        | "capture_device_unavailable" => StartRefusalKind::DeviceFailed,
        _ => StartRefusalKind::Fallback(error.clone()),
    };
    StartRefusal {
        kind,
        recovery,
        code: error.code.clone(),
    }
}

/// A failed agent call as `{code, message}`; its text stays the message the
/// log shows.
pub(crate) fn agent_call_error(error: CallError) -> IpcError {
    match error {
        CallError::Remote(error) => error,
        CallError::NotSent(ref io) => {
            if let Some(mismatch) = io
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<IpcError>())
                .filter(|error| error.code == IpcError::UNSUPPORTED_VERSION)
            {
                mismatch.clone()
            } else {
                IpcError::new(AGENT_UNREACHABLE, error.to_string())
            }
        }
        CallError::Uncertain { .. } => IpcError::new(AGENT_UNCERTAIN, error.to_string()),
    }
}

/// Protocol and transport errors have stable codes. For agent refusals, share
/// the CLI's safe causes. Never translate or parse the wire message in place.
pub fn agent_error_text_in(locale: Locale, error: &IpcError) -> String {
    let key = match error.code.as_str() {
        AGENT_UNREACHABLE => Key::AgentStatusStopped,
        AGENT_UNCERTAIN => Key::FeedbackAgentUncertain,
        AGENT_NOT_OPERATIONAL => Key::FeedbackAgentNotReady,
        IpcError::SHUTTING_DOWN => Key::FeedbackAgentShuttingDown,
        IpcError::IN_PROGRESS => Key::FeedbackAgentInProgress,
        IpcError::UNSUPPORTED_VERSION => Key::FeedbackAgentVersionMismatch,
        IpcError::PROTOCOL | IpcError::INVALID_REQUEST => Key::FeedbackAgentInvalidRequest,
        CAPTURE_FAILED => Key::FeedbackAgentCaptureFailed,
        code if locale != Locale::EnUs => {
            return crate::jobs::answer_in(locale, code, &error.message);
        }
        code => {
            return crate::jobs::answered_cause_in(locale, code).map_or_else(
                || crate::jobs::refusal_text_in(locale, &error.message),
                str::to_owned,
            );
        }
    };
    i18n::t_in(locale, key).to_owned()
}

/// A connection failed before the request was sent. Log only the method and
/// error kind, since the system message may name a private file.
pub(crate) fn connect_failure(method: &str, error: &std::io::Error) -> Key {
    tracing::warn!(method, kind = ?error.kind(), "connecting to the agent failed");
    Key::AgentStatusStopped
}

/// Log a direct Setup call once. Keep its error for display in the active language.
pub(crate) fn agent_failure(method: &str, error: IpcError) -> IpcError {
    tracing::warn!(method, code = %error.code, "agent request failed");
    error
}

/// Maximum idle read-only IPC connections retained by [`SocketTransport`].
const MAX_POOLED_CLIENTS: usize = 2;

/// I/O errors that indicate an idle pooled socket went stale (peer restarted or
/// closed the idle connection) and may be retried once on a fresh connection.
/// Non-stale errors such as `TimedOut` or `InvalidData` are never retried.
fn is_stale_pooled_io(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::WriteZero
    )
}

pub struct SocketTransport {
    socket: Endpoint,
    pool: std::sync::Mutex<Vec<Client>>,
}
impl SocketTransport {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            socket: Endpoint::new(&data_dir),
            pool: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take_client(&self) -> Option<Client> {
        self.pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
    }

    fn return_client(&self, client: Client) {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pool.len() < MAX_POOLED_CLIENTS {
            pool.push(client);
        }
    }
}
impl Transport for SocketTransport {
    fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
        let mut client = Client::connect_daemon(&self.socket, DEFAULT_TIMEOUT)
            .map_err(|e| IpcError::new(AGENT_UNREACHABLE, e.to_string()))?
            .ok_or_else(agent_unreachable)?;
        require_operational_agent(&mut client)?;
        Ok(Box::new(client.subscribe().map_err(agent_call_error)?))
    }
    fn call(&self, call: Call) -> Result<Value, IpcError> {
        // The shared client reconciles uncertain mutations by request ID. Never
        // execute locally after a transport failure, including NotSent.
        if call.is_mutating() {
            Client::call_mutating(&self.socket, call, DEFAULT_TIMEOUT).map_err(agent_call_error)
        } else {
            // Both subscriptions turn the socket into an output-only stream.
            let poolable = !matches!(call, Call::Subscribe | Call::Watch);
            if poolable && let Some(mut client) = self.take_client() {
                match client.call(call.clone()) {
                    Ok(value) => {
                        self.return_client(client);
                        return Ok(value);
                    }
                    Err(CallError::Remote(error)) => {
                        self.return_client(client);
                        return Err(error);
                    }
                    // Stale pooled connection (agent restarted or closed idle
                    // socket): drop it and transparently reconnect once.
                    Err(CallError::NotSent(ref err)) if is_stale_pooled_io(err) => {}
                    // Non-stale failure (e.g. TimedOut, InvalidData, Uncertain):
                    // drop the socket without retrying so slow calls never double.
                    Err(other) => return Err(agent_call_error(other)),
                }
            }
            let mut client = Client::connect_daemon(&self.socket, DEFAULT_TIMEOUT)
                .map_err(|e| IpcError::new(AGENT_UNREACHABLE, e.to_string()))?
                .ok_or_else(agent_unreachable)?;
            match client.call(call) {
                Ok(value) => {
                    if poolable {
                        self.return_client(client);
                    }
                    Ok(value)
                }
                Err(CallError::Remote(error)) => {
                    if poolable {
                        self.return_client(client);
                    }
                    Err(error)
                }
                Err(other) => Err(agent_call_error(other)),
            }
        }
    }
}

/// No agent answers on the profile's socket.
pub(crate) fn agent_unreachable() -> IpcError {
    IpcError::new(AGENT_UNREACHABLE, "BroScribe Agent isn't running")
}

/// Only a current, explicitly normal-operational agent authorizes normal UI.
pub(crate) fn require_operational_agent(client: &mut Client) -> Result<(), IpcError> {
    let value = client.call(Call::Ping).map_err(agent_call_error)?;
    if let Some(protocol) = value["protocol"].as_u64()
        && protocol != u64::from(broscribe_ipc::PROTOCOL_VERSION)
    {
        return Err(IpcError::new(
            IpcError::UNSUPPORTED_VERSION,
            format!("Agent protocol {protocol}"),
        ));
    }
    let ping = AgentPing::from_value(value)?;
    if ping.mode != Mode::Normal || ping.readiness != AgentReadiness::NormalOperational {
        return Err(IpcError::new(
            AGENT_NOT_OPERATIONAL,
            "BroScribe Agent isn't ready to record yet.",
        ));
    }
    Ok(())
}

fn peer_protocol(message: &str) -> Option<u32> {
    let from_message = message.strip_prefix("Agent protocol ").or_else(|| {
        message
            .strip_prefix("protocol version ")
            .and_then(|rest| rest.split_once(' ').map(|(version, _)| version))
    });
    let from_refusal = message
        .split_once("this side speaks ")
        .and_then(|(_, version)| version.strip_suffix(')'));
    [from_message, from_refusal]
        .into_iter()
        .flatten()
        .filter_map(|version| version.parse().ok())
        .find(|version| *version != broscribe_ipc::PROTOCOL_VERSION)
}

/// Bounded wait between shutdown checks on an idle event stream.
const EVENT_READ_POLL: Duration = Duration::from_millis(500);

/// Owns the stream across background reads, and reconnects after EOF/errors.
#[derive(Default)]
pub struct Connection {
    stream: Option<Box<dyn EventStream>>,
}
impl Connection {
    #[cfg(test)]
    fn read(&mut self, transport: &dyn Transport) -> Result<Option<Event>, IpcError> {
        let stopped = std::sync::atomic::AtomicBool::new(false);
        self.read_until_stopped(transport, &stopped, EVENT_READ_POLL)
            .expect("never stopped")
    }

    fn read_until_stopped(
        &mut self,
        transport: &dyn Transport,
        stopped: &std::sync::atomic::AtomicBool,
        poll_interval: Duration,
    ) -> Option<EventRead> {
        if stopped.load(AtomicOrdering::Acquire) {
            return None;
        }
        if self.stream.is_none() {
            match transport.subscribe() {
                Ok(stream) => self.stream = Some(stream),
                Err(error) => return Some(Err(error)),
            }
        }
        loop {
            if stopped.load(AtomicOrdering::Acquire) {
                return None;
            }
            match self
                .stream
                .as_mut()
                .expect("connected stream")
                .next_event_within(poll_interval)
            {
                Ok(EventPoll::Timeout) => continue,
                Ok(EventPoll::Event(event)) => {
                    if matches!(event, Event::Lagged { .. }) {
                        self.stream = None;
                    }
                    return Some(Ok(Some(event)));
                }
                Ok(EventPoll::Closed) => {
                    self.stream = None;
                    return Some(Ok(None));
                }
                Err(error) => {
                    self.stream = None;
                    return Some(Err(error));
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum DaemonEvent {
    Received(Event),
    Disconnected,
}

/// The recording's Me and Others levels (whole dBFS, at most 10 changes a
/// second), in their own entity: a meter change notifies only views that
/// render this entity, never [`DaemonClient`] and its observers (the panel's
/// bookkeeping, its transcript, menus and other windows).
pub struct LiveMeters {
    levels: [i16; 2],
    states: [crate::ui::kit::MeterState; 2],
}
impl LiveMeters {
    /// Me, then Others.
    pub fn levels(&self) -> [i16; 2] {
        self.levels
    }

    /// Capture state for Me, then Others.
    pub(crate) fn states(&self) -> [crate::ui::kit::MeterState; 2] {
        self.states
    }
}
impl Render for LiveMeters {
    /// The two tracks as separate labelled meters (never one combined meter),
    /// each named by its level in words.
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::ui::kit::{Track, recording_meter};
        div()
            .id("audio-levels")
            .role(gpui::Role::Group)
            .aria_label(i18n::t(Key::PanelLiveAudioLevels, cx))
            .flex()
            .flex_col()
            .gap_1()
            .child(recording_meter(
                "meter-me",
                Track::Me,
                f32::from(self.levels[0]),
                self.states[0],
                cx,
            ))
            .child(recording_meter(
                "meter-others",
                Track::Others,
                f32::from(self.levels[1]),
                self.states[1],
                cx,
            ))
    }
}

/// What an agent-level failure is about. Commands are told apart by method
/// and by the recording, capture or notification they act on, never by
/// their payload (titles, notes, names).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Origin {
    /// Reading or reopening the event stream.
    Connection,
    Command {
        method: &'static str,
        target: Option<String>,
    },
}
impl Origin {
    fn of(call: &Call) -> Self {
        let target = match call {
            Call::RecordTitle { session_id, .. }
            | Call::RecordTitleRefresh { session_id, .. }
            | Call::RecordDiscard { session_id, .. }
            | Call::RecordRetry { session_id, .. }
            | Call::RecordResolveJournalPreview { session_id, .. }
            | Call::RecordResolveJournal { session_id, .. }
            | Call::RecordParticipant { session_id, .. }
            | Call::RecordLive { session_id, .. }
            | Call::ReaderEvents { session_id, .. }
            | Call::ReaderAttach { session_id, .. }
            | Call::ReaderRefused { session_id, .. } => Some(session_id.as_str()),
            Call::RecordLiveAttribute(params) => Some(params.session_id.as_str()),
            Call::RecordAutoStop(params) => Some(params.session_id.as_str()),
            Call::CaptureSample { session, .. } | Call::CaptureSampleStop { session, .. } => {
                Some(session.as_str())
            }
            Call::NotificationAction {
                notification_id, ..
            } => Some(notification_id.as_str()),
            other => other.recording_session(),
        };
        Self::Command {
            method: call.method(),
            target: target.map(str::to_owned),
        }
    }
}

/// One request or connection failure, numbered in the order they happened.
#[derive(Debug)]
struct Ticket {
    origin: Origin,
    number: u64,
}

/// Issues [`Ticket`]s. A request takes its own when it is made, through
/// `&self`, since every [`DaemonClient::request`] caller holds a read.
#[derive(Default)]
struct Tickets {
    issued: Cell<u64>,
    /// The newest request of each command still out: only its answer counts.
    latest: RefCell<HashMap<Origin, u64>>,
}
impl Tickets {
    fn issue(&self, origin: Origin) -> Ticket {
        let number = self.issued.get() + 1;
        self.issued.set(number);
        if origin != Origin::Connection {
            self.latest.borrow_mut().insert(origin.clone(), number);
        }
        Ticket { origin, number }
    }

    /// Whether `ticket` is still its command's newest request; once
    /// answered it no longer is.
    fn retire(&self, ticket: &Ticket) -> bool {
        let mut latest = self.latest.borrow_mut();
        if latest.get(&ticket.origin) == Some(&ticket.number) {
            latest.remove(&ticket.origin);
            true
        } else {
            false
        }
    }
}

/// Keep the failure with the ticket that owns it so a language change
/// never changes which command clears it.
#[derive(Debug)]
struct Shown {
    origin: Origin,
    number: u64,
    error: IpcError,
}

/// Every failure of the request becomes the agent-level error.
fn every_failure(_: &IpcError) -> bool {
    true
}

/// The caller shows the request's failures itself (beside its control).
fn no_failure(_: &IpcError) -> bool {
    false
}

/// Where the connected recording agent runs (its retention passes and
/// workers), compared with the library this app opened (SET-01).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AgentLibrary {
    /// No agent state since the stream (re)opened: none is connected, or
    /// its first state hasn't arrived.
    Unknown = 0,
    /// The agent's newest state names the open library.
    Open = 1,
    /// The agent's newest state names another library, or a folder that
    /// can't be compared (see `state::agent_runs_elsewhere`), or the app
    /// hasn't said which library it opened.
    Elsewhere = 2,
}

/// The [`AgentLibrary`] the daemon client published last, as one atomic
/// value: reading it takes no lock, so a retention save reads it inside
/// `Config::update`, whose config lock must stay the last lock taken
/// (SET-01, design §14.1 CL08). The client compares the library each state
/// event reports with the open one when the event arrives, on the UI
/// thread, and publishes the result; it publishes
/// [`AgentLibrary::Unknown`] when the stream ends. Clones read it from any
/// thread.
#[derive(Clone, Debug, Default)]
pub struct AgentLibraryFlag(Arc<AtomicU8>);

impl AgentLibraryFlag {
    /// What the client published last.
    pub fn get(&self) -> AgentLibrary {
        match self.0.load(AtomicOrdering::SeqCst) {
            1 => AgentLibrary::Open,
            2 => AgentLibrary::Elsewhere,
            _ => AgentLibrary::Unknown,
        }
    }

    /// Whether the agent connected now runs on another library than the
    /// open one; `false` with no agent state, since the next agent
    /// normally opens the folder the settings name (a launch override can
    /// make it open another one).
    pub fn elsewhere(&self) -> bool {
        self.get() == AgentLibrary::Elsewhere
    }

    fn set(&self, value: AgentLibrary) {
        self.0.store(value as u8, AtomicOrdering::SeqCst);
    }
}

/// GPUI coalesces notifications. Only skip an observer's work if it has
/// seen a new transcript line *and* no change to the recording or jobs.
#[derive(Clone, Copy, Default)]
pub(crate) struct ActivityUpdates {
    transcript: u64,
    status: u64,
}

impl ActivityUpdates {
    pub(crate) fn changed(&mut self, client: &DaemonClient) -> bool {
        let next = client.activity_updates;
        let changed = self.status != next.status || self.transcript == next.transcript;
        *self = next;
        changed
    }
}

pub struct DaemonClient {
    pub connected: bool,
    pub(crate) connecting: bool,
    pub(crate) incompatible_agent: Option<Option<u32>>,
    pub(crate) menu_start_refusal: Option<StartRefusal>,
    pub panel: PanelModel,
    /// Fences menu clicks even if recording returns to an earlier status.
    /// A process that receives a persisted jump-list task starts with a
    /// separate generation and cannot adopt that task as a new command.
    pub(crate) recording_menu_generation: u64,
    activity_updates: ActivityUpdates,
    install: Option<broscribe_ipc::InstallHold>,
    /// The library the newest state reported, as reported; `None` before
    /// the first state and once the stream ends.
    reported_library: Option<PathBuf>,
    /// The library this app opened, absolute
    /// ([`DaemonClient::compare_agent_library_with`]).
    open_library: Option<PathBuf>,
    /// [`Self::reported_library`] compared with [`Self::open_library`],
    /// published again whenever either changes.
    agent_library: AgentLibraryFlag,
    /// The agent-level failure shown: the event stream could not be read, or
    /// a command sent with [`DaemonClient::send`] or
    /// [`DaemonClient::request_reporting`] failed. A later success of that
    /// same command (method and the recording or notification it acts on),
    /// through any of this client's requests, clears it; another command's
    /// success, meters, preview lines and state snapshots never do. A newer
    /// failure replaces it, an answer to an older request never does, and a
    /// reconnection clears it.
    shown: Option<Shown>,
    tickets: Tickets,
    meters: Entity<LiveMeters>,
    this: WeakEntity<Self>,
    transport: Arc<dyn Transport>,
    readers: Option<Entity<AppReaders>>,
    // Independent of participant readers. Even a shared request() can
    // synchronously drop the lifetime on a local pause, stop or discard.
    visual_capture: RefCell<Option<(u32, CaptureOwner)>>,
    admission: Option<Arc<ModeLease>>,
    /// Set on `Event::Lagged` until the replacement subscription delivers its
    /// first `Event::State`, so `record.live` recovery runs only once the new
    /// stream is registered on the agent.
    awaiting_resync_state: bool,
    _pump: Task<()>,
    meter_flush: Option<Task<()>>,
}
impl EventEmitter<DaemonEvent> for DaemonClient {}

type EventRead = Result<Option<Event>, IpcError>;

/// Dedicated blocking reader for the agent's event stream so unbounded socket
/// reads never occupy a worker in GPUI's fixed background thread pool.
struct EventReaderThread {
    requests: std::sync::mpsc::SyncSender<oneshot::Sender<EventRead>>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for EventReaderThread {
    fn drop(&mut self) {
        self.stopped.store(true, AtomicOrdering::Release);
    }
}

impl EventReaderThread {
    fn spawn(
        transport: Arc<dyn Transport>,
        admission: Option<Arc<ModeLease>>,
    ) -> std::io::Result<Self> {
        Self::spawn_with_poll(transport, admission, EVENT_READ_POLL)
    }

    fn spawn_with_poll(
        transport: Arc<dyn Transport>,
        admission: Option<Arc<ModeLease>>,
        poll_interval: Duration,
    ) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<oneshot::Sender<EventRead>>(1);
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stopped = Arc::clone(&stopped);
        std::thread::Builder::new()
            .name("daemon-event-stream".into())
            .spawn(move || {
                let _admission = admission;
                let mut connection = Connection::default();
                while let Ok(reply) = rx.recv() {
                    let Some(result) = connection.read_until_stopped(
                        transport.as_ref(),
                        &reader_stopped,
                        poll_interval,
                    ) else {
                        break;
                    };
                    if reply.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests: tx,
            stopped,
        })
    }

    fn read_next(&self) -> Option<oneshot::Receiver<EventRead>> {
        let (tx, rx) = oneshot::channel();
        self.requests.try_send(tx).ok()?;
        Some(rx)
    }
}

impl DaemonClient {
    pub fn attach(
        data_dir: PathBuf,
        library_root: PathBuf,
        admission: Arc<ModeLease>,
        cx: &mut App,
    ) -> Entity<Self> {
        let readers = AppReaders::attach(data_dir.clone(), library_root, admission.clone(), cx);
        let transport: Arc<dyn Transport> = Arc::new(SocketTransport::new(data_dir));
        Self::attach_with_transport(transport, Some(readers), Some(admission), cx)
    }

    fn attach_with_transport(
        transport: Arc<dyn Transport>,
        readers: Option<Entity<AppReaders>>,
        admission: Option<Arc<ModeLease>>,
        cx: &mut App,
    ) -> Entity<Self> {
        let reader_admission = admission.clone();
        cx.new(|cx: &mut Context<Self>| {
            let background_transport = transport.clone();
            let pump = cx.spawn(async move |this, cx| {
                let mut reader: Option<EventReaderThread> = None;
                let mut reconnect = Reconnect::default();
                loop {
                    if reader.is_none() {
                        match EventReaderThread::spawn(
                            background_transport.clone(),
                            admission.clone(),
                        ) {
                            Ok(spawned) => reader = Some(spawned),
                            Err(error) => {
                                let error = IpcError::new(
                                    AGENT_UNREACHABLE,
                                    format!("event stream reader: {error}"),
                                );
                                if reconnect.failed(Some(&error))
                                    && this
                                        .update(cx, |this, cx| this.lost(Some(error), cx))
                                        .is_err()
                                {
                                    break;
                                }
                                cx.background_executor().timer(reconnect.delay()).await;
                                continue;
                            }
                        }
                    }
                    let result = match reader.as_ref().and_then(EventReaderThread::read_next) {
                        Some(rx) => rx.await.ok(),
                        None => None,
                    }
                    .unwrap_or_else(|| {
                        reader = None;
                        Err(IpcError::new(
                            AGENT_UNREACHABLE,
                            "event stream reader stopped",
                        ))
                    });
                    let disconnected = !matches!(result, Ok(Some(_)));
                    // While the agent stays unreachable with the same error,
                    // retries stay off the UI loop: no main-loop wakeup.
                    let report = if disconnected {
                        reconnect.failed(result.as_ref().err())
                    } else {
                        reconnect.connected();
                        true
                    };
                    if !report {
                        cx.background_executor().timer(reconnect.delay()).await;
                        continue;
                    }
                    if this
                        .update(cx, |this, cx| match result {
                            Ok(Some(event)) => this.received(event, cx),
                            Ok(None) => this.lost(None, cx),
                            Err(error) => this.lost(Some(error), cx),
                        })
                        .is_err()
                    {
                        break;
                    }
                    if disconnected {
                        cx.background_executor().timer(reconnect.delay()).await;
                    }
                }
            });
            Self::new(transport, readers, pump, reader_admission, cx)
        })
    }

    fn new(
        transport: Arc<dyn Transport>,
        readers: Option<Entity<AppReaders>>,
        pump: Task<()>,
        admission: Option<Arc<ModeLease>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let panel = PanelModel::default();
        let levels = panel.meters;
        Self {
            connected: false,
            connecting: true,
            incompatible_agent: None,
            menu_start_refusal: None,
            panel,
            recording_menu_generation: rand::random(),
            activity_updates: ActivityUpdates::default(),
            install: None,
            reported_library: None,
            open_library: None,
            agent_library: AgentLibraryFlag::default(),
            shown: None,
            tickets: Tickets::default(),
            meters: cx.new(|_| LiveMeters {
                levels,
                states: [crate::ui::kit::MeterState::Disconnected; 2],
            }),
            this: cx.weak_entity(),
            transport,
            readers,
            visual_capture: RefCell::default(),
            admission,
            awaiting_resync_state: false,
            _pump: pump,
            meter_flush: None,
        }
    }

    /// A client without the event pump or readers: tests deliver events with
    /// [`DaemonClient::received`] and answer calls through `transport`.
    #[doc(hidden)]
    pub fn detached(transport: Arc<dyn Transport>, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self::new(transport, None, Task::ready(()), None, cx))
    }

    pub(crate) fn admission(&self) -> Option<Arc<ModeLease>> {
        self.admission.clone()
    }

    /// Where the connected agent runs, compared with the open library;
    /// [`AgentLibrary::Unknown`] while disconnected or before its first
    /// state. Clones follow later state events and disconnections.
    pub fn agent_library(&self) -> &AgentLibraryFlag {
        &self.agent_library
    }

    /// The named recording still belongs to this agent and open library.
    pub fn can_show_recording_session(&self, session: &str) -> bool {
        self.connected
            && self.agent_library.get() == AgentLibrary::Open
            && self.panel.knows_session(session)
    }

    /// The root the agent reported for its open library.
    pub(crate) fn reported_library(&self) -> Option<&std::path::Path> {
        self.reported_library.as_deref()
    }

    /// Compares the library every agent state reports with `open`, the
    /// library this app opened (absolute, fixed for the app's life), from
    /// now on and for the state already received. Until this is called a
    /// reported library counts as [`AgentLibrary::Elsewhere`].
    pub fn compare_agent_library_with(&mut self, open: PathBuf) {
        if self.open_library.as_ref() != Some(&open) {
            self.visual_capture.get_mut().take();
        }
        self.open_library = Some(open);
        self.publish_agent_library();
    }

    /// Bounds a potential picker to the current recording. No consent,
    /// device access or permission to read follows from recording alone.
    pub(crate) fn visual_capture(&self) -> Option<VisualCapture> {
        self.visual_capture
            .borrow()
            .as_ref()
            .map(|(_, owner)| owner.handle())
    }

    /// Only call the returned check on a worker. It neither relies on
    /// delivery of state events nor gives the adapter the capture ID.
    pub(crate) fn capture_check(
        &self,
        expected: CaptureInterval,
    ) -> impl Fn() -> bool + Send + Sync + 'static {
        let transport = self.transport.clone();
        move || {
            transport
                .call(Call::CaptureInterval)
                .ok()
                .and_then(|v| serde_json::from_value::<CaptureInterval>(v).ok())
                .as_ref()
                == Some(&expected)
        }
    }

    fn sync_visual_capture(&mut self, state: &broscribe_ipc::DaemonState, cx: &mut Context<Self>) {
        let current = self.visual_capture.get_mut();
        let Some(next) = state.recording.as_ref().filter(|r| {
            self.agent_library.get() == AgentLibrary::Open
                && state.pid != 0
                && !state.startup_pending
                && state.install.is_none()
                && r.status == RecordingStatus::Recording
                && broscribe_core::lifecycle::is_session_id(&r.session_id)
                && r.elapsed_s.is_finite()
                && r.elapsed_s >= 0.0
                // The agent snapshots the active capture and the completed
                // recordings separately. A concurrent stop can put it in both.
                && !state.stopped.iter().any(|s| s.session_id == r.session_id)
                && !state.saved.iter().any(|s| s.session_id == r.session_id)
                && !state.journal_issues.iter().any(|s| s.session_id == r.session_id)
                && !state.discard_receipts.contains_key(&r.session_id)
                && !state.discard_left_in_place.contains_key(&r.session_id)
        }) else {
            *current = None;
            return;
        };
        let Some(interval) = next.capture_interval else {
            *current = None;
            return;
        };
        if current.as_ref().is_some_and(|(pid, _)| *pid == state.pid)
            && self.panel.recording.as_ref().is_some_and(|previous| {
                previous.session_id == next.session_id
                    && previous.capture_interval == Some(interval)
                    && previous.started_at == next.started_at
                    && previous.elapsed_s <= next.elapsed_s
            })
        {
            return;
        }
        // The agent's recording clock excludes pauses. Anchor only this
        // uninterrupted interval, never project through a pause or restart.
        *current = Duration::try_from_secs_f64(next.elapsed_s).ok().map(|at| {
            (
                state.pid,
                CaptureOwner::new(CaptureInterval::Meeting(interval), Some(at), cx),
            )
        });
    }

    /// Compares here, when a state arrives or the stream ends, so whoever
    /// reads [`Self::agent_library`] (a retention save under the config
    /// lock) only loads an atomic value.
    fn publish_agent_library(&self) {
        let value = match (&self.reported_library, &self.open_library) {
            (None, _) => AgentLibrary::Unknown,
            (Some(agent), Some(open)) if !crate::state::agent_runs_elsewhere(agent, open) => {
                AgentLibrary::Open
            }
            (Some(_), _) => AgentLibrary::Elsewhere,
        };
        self.agent_library.set(value);
    }

    /// The recording's levels. Render this entity where they are shown: a
    /// meter change (at most 10 Hz) notifies it alone.
    pub fn meters(&self) -> &Entity<LiveMeters> {
        &self.meters
    }

    pub fn recording_menu_generation(&self) -> u64 {
        self.recording_menu_generation
    }

    pub(crate) fn activity_updates(&self) -> ActivityUpdates {
        self.activity_updates
    }

    pub fn is_connecting(&self) -> bool {
        self.connecting
    }

    pub(crate) fn refresh_capture_access(&self, cx: &App) {
        // Unsupported platforms and older agents have no permission to re-read.
        if self.connected && self.panel.access != broscribe_ipc::CaptureAccess::default() {
            self.request(Call::PermissionsStatus, cx).detach();
        }
    }

    /// One event from the agent's stream. Only a reconnection clears
    /// [`DaemonClient::error`] here: meters arrive ten times a second and
    /// must not hide a failed command. Meters notify [`Self::meters`] only.
    pub fn received(&mut self, event: Event, cx: &mut Context<Self>) {
        let reconnected = !self.connected;
        self.connecting = false;
        self.incompatible_agent = None;
        self.connected = true;
        if reconnected {
            self.clear_error(cx);
            self.menu_start_refusal = None;
        }
        if matches!(&event, Event::State(state) if state.recording.is_some()) {
            self.menu_start_refusal = None;
        }
        if let Event::State(state) = &event {
            // The first state can supersede a disk-only hold even when both
            // cached and current agent admissions are empty.
            let first_state = self.reported_library.is_none();
            self.reported_library = Some(PathBuf::from(&state.library));
            self.publish_agent_library();
            self.sync_visual_capture(state, cx);
            if first_state || self.install != state.install {
                self.install = state.install;
                crate::views::update::admission_changed(self.install.is_some(), cx);
            }
        }
        if let Some(readers) = &self.readers {
            readers.update(cx, |readers, cx| {
                if let Err(error) = readers.handle_event(&event, cx) {
                    tracing::warn!(%error, "reader event");
                }
            });
        }
        fn recording_target(
            recording: &broscribe_ipc::RecordingState,
        ) -> (&str, broscribe_ipc::RecordingStatus) {
            (&recording.session_id, recording.status)
        }
        let menu_changed = reconnected
            || matches!(event, Event::Lagged { .. })
            || matches!(&event, Event::State(state) if
                state.recording.as_ref().map(recording_target)
                    != self.panel.recording.as_ref().map(recording_target));
        if menu_changed {
            self.recording_menu_generation = self.recording_menu_generation.wrapping_add(1);
        }
        let changed = self.panel.apply(&event, Instant::now());
        // A new recording resets the levels too.
        self.sync_meters(cx);
        if (changed && !matches!(event, Event::Meters { .. })) || menu_changed {
            if matches!(event, Event::LiveTranscript { .. }) && !reconnected {
                self.activity_updates.transcript = self.activity_updates.transcript.wrapping_add(1);
            } else {
                self.activity_updates.status = self.activity_updates.status.wrapping_add(1);
            }
            cx.notify();
        }
        // Rows missed while disconnected come back from the authoritative
        // snapshot (also after a lag or a new session, which `apply` marks).
        // After a lag, wait until the replacement subscription delivers its
        // first `Event::State` before calling `record.live` so turns published
        // during resubscription cannot fall in the gap.
        if matches!(event, Event::Lagged { .. }) {
            self.visual_capture.get_mut().take();
            self.awaiting_resync_state = true;
        } else if matches!(event, Event::State(_)) {
            self.awaiting_resync_state = false;
        }
        if reconnected {
            self.panel.want_snapshot();
        }
        self.refresh_live(cx);
        if self.meter_flush.is_none()
            && let Some(delay) = self.panel.meter_flush_delay(Instant::now())
        {
            self.meter_flush = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                this.update(cx, |this, cx| {
                    this.meter_flush = None;
                    if this.panel.flush_meters(Instant::now()) {
                        this.sync_meters(cx);
                    }
                })
                .ok();
            }));
        }
        cx.emit(DaemonEvent::Received(event));
    }

    /// Copies the panel model's levels into [`Self::meters`], notifying it
    /// only when they changed.
    fn sync_meters(&self, cx: &mut App) {
        use crate::ui::kit::MeterState;
        use crate::views::panel::TrackCaptureState;
        let levels = self.panel.meters;
        let states = [broscribe_ipc::Track::Mic, broscribe_ipc::Track::System].map(|track| {
            let Some(recording) = self.panel.recording.as_ref().filter(|_| self.connected) else {
                return MeterState::Disconnected;
            };
            match self.panel.track_capture(recording, track).state {
                TrackCaptureState::NoAccess => MeterState::NoAccess,
                _ if recording.status == RecordingStatus::Paused => MeterState::Paused,
                TrackCaptureState::Capturing => MeterState::Recording,
                TrackCaptureState::Restarting | TrackCaptureState::Waiting => MeterState::Retrying,
                TrackCaptureState::Unknown => MeterState::Unknown,
            }
        });
        self.meters.update(cx, |meters, cx| {
            if meters.levels != levels || meters.states != states {
                meters.levels = levels;
                meters.states = states;
                cx.notify();
            }
        });
    }

    /// The stream ended (`error` is `None`) or failed. The panel says the
    /// agent is disconnected and claims nothing about the preview meanwhile;
    /// a failure is shown in words ([`agent_error_text_in`]) and logged by its
    /// code.
    pub fn lost(&mut self, error: Option<IpcError>, cx: &mut Context<Self>) {
        self.visual_capture.get_mut().take();
        let incompatible = error
            .as_ref()
            .filter(|error| error.code == IpcError::UNSUPPORTED_VERSION)
            .map(|error| peer_protocol(&error.message));
        let changed = self.connecting || incompatible != self.incompatible_agent;
        self.connecting = false;
        self.incompatible_agent = incompatible;
        self.awaiting_resync_state = false;
        if let Some(readers) = &self.readers {
            readers.update(cx, |readers, cx| readers.disconnected(cx));
        }
        // The next agent may run on another library.
        self.reported_library = None;
        self.publish_agent_library();
        let was_connected = self.connected;
        if was_connected {
            self.connected = false;
            self.panel.disconnected();
            self.sync_meters(cx);
        }
        if changed || was_connected {
            self.activity_updates.status = self.activity_updates.status.wrapping_add(1);
            cx.emit(DaemonEvent::Disconnected);
            cx.notify();
        }
        if let Some(error) = error {
            tracing::warn!(code = %error.code, "agent event stream failed");
            let ticket = self.tickets.issue(Origin::Connection);
            self.show(ticket, error, cx);
        }
    }

    /// Requests the `record.live` snapshot the panel model wants, if any;
    /// the answer replaces the live rows of that session only.
    pub fn refresh_live(&mut self, cx: &mut Context<Self>) {
        if !self.connected || self.awaiting_resync_state {
            return;
        }
        let Some(session) = self.panel.take_snapshot_request() else {
            return;
        };
        let request = self.request(
            Call::RecordLive {
                session_id: session.clone(),
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                // A failed request is already logged once, by method and
                // code ([`Self::tracked`]); an unreadable answer by its
                // category only (its words may quote the transcript).
                let snapshot = result.ok().and_then(|value| {
                    serde_json::from_value::<LiveSnapshot>(value)
                        .inspect_err(|error| {
                            tracing::warn!(
                                method = "record.live",
                                category = ?error.classify(),
                                "reading the live snapshot"
                            )
                        })
                        .ok()
                });
                if this.panel.apply_snapshot(&session, snapshot) {
                    this.notify_status(cx);
                }
                this.refresh_live(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Sends `call` off GPUI's loop. Its failure is the caller's to show;
    /// its success clears an agent-level error of the same command (the
    /// user did it again, here or elsewhere).
    pub fn request(&self, call: Call, cx: &App) -> Task<Result<Value, IpcError>> {
        self.tracked(call, no_failure, cx)
    }

    pub fn record_start_pending(&self) -> bool {
        self.tickets.latest.borrow().contains_key(&Origin::Command {
            method: "record.start",
            target: None,
        })
    }

    /// [`Self::request`] whose failures that `report` accepts become the
    /// agent-level error, as with [`Self::send`] (a notification action:
    /// every failure but a notification the agent no longer has).
    pub fn request_reporting(
        &self,
        call: Call,
        report: fn(&IpcError) -> bool,
        cx: &App,
    ) -> Task<Result<Value, IpcError>> {
        self.tracked(call, report, cx)
    }

    /// Sends `call`; its failure becomes [`DaemonClient::error`], and its
    /// success clears an earlier failure of the same command.
    pub fn send(&mut self, call: Call, cx: &mut Context<Self>) {
        if matches!(call, Call::RecordStart(_)) && self.menu_start_refusal.take().is_some() {
            self.notify_status(cx);
        }
        self.tracked(call, every_failure, cx).detach();
    }

    /// The request runs on the background executor; its answer reaches the
    /// agent-level error even when the caller stops waiting for it. Every
    /// failure is logged once, by method and code (never the payload or
    /// the agent's words, which may echo what the user typed), whoever
    /// shows it.
    fn tracked(
        &self,
        call: Call,
        report: fn(&IpcError) -> bool,
        cx: &App,
    ) -> Task<Result<Value, IpcError>> {
        if let Call::RecordPause { session_id }
        | Call::RecordStop { session_id }
        | Call::RecordDiscard { session_id, .. } = &call
            && self
                .panel
                .recording
                .as_ref()
                .is_some_and(|r| &r.session_id == session_id)
        {
            self.visual_capture.borrow_mut().take();
        }
        let method = call.method();
        let ticket = self.tickets.issue(Origin::of(&call));
        let starting = matches!(call, Call::RecordStart(_));
        let transport = self.transport.clone();
        let admission = self.admission.clone();
        let answer = cx.background_executor().spawn(async move {
            let _admission = admission;
            transport.call(call)
        });
        let (answered, answer_rx) = oneshot::channel();
        let this = self.this.clone();
        cx.spawn(async move |cx| {
            if starting {
                this.update(cx, Self::notify_status).ok();
            }
            let result = answer.await;
            if let Err(error) = &result {
                tracing::warn!(method, code = %error.code, "agent request failed");
            }
            this.update(cx, |this, cx| {
                let outcome = result.as_ref().map(|_| ());
                this.settle(ticket, outcome, report, cx);
            })
            .ok();
            answered.send(result).ok();
        })
        .detach();
        cx.foreground_executor().spawn(async move {
            answer_rx.await.unwrap_or_else(|_| {
                Err(IpcError::new(
                    AGENT_UNREACHABLE,
                    "The connection to BroScribe Agent closed",
                ))
            })
        })
    }

    /// Applies an answer to the agent-level error. Only the newest request
    /// of a command counts: an earlier one answering late changes nothing.
    fn settle(
        &mut self,
        ticket: Ticket,
        outcome: Result<(), &IpcError>,
        report: fn(&IpcError) -> bool,
        cx: &mut Context<Self>,
    ) {
        if !self.tickets.retire(&ticket) {
            return;
        }
        let starting = matches!(
            ticket.origin,
            Origin::Command {
                method: "record.start",
                ..
            }
        );
        if starting {
            self.notify_status(cx);
        }
        match outcome {
            Ok(()) => {
                if starting {
                    self.menu_start_refusal = None;
                }
                if self.shown.as_ref().is_some_and(|shown| {
                    shown.origin == ticket.origin && shown.number < ticket.number
                }) {
                    self.clear_error(cx);
                }
            }
            Err(error) if report(error) && starting => {
                if self.panel.active_session().is_none() {
                    self.menu_start_refusal = Some(start_refusal(
                        error,
                        crate::ui::setup_window::capture_active(cx),
                    ));
                }
            }
            Err(error) if report(error) => self.show(ticket, error.clone(), cx),
            Err(_) => {}
        }
    }

    /// The current failure, translated when displayed.
    pub fn error_in(&self, locale: Locale) -> Option<String> {
        self.shown
            .as_ref()
            .map(|shown| agent_error_text_in(locale, &shown.error))
    }

    /// The disconnected panel already shows a stopped-agent notice. Never
    /// hide another failure just because its text happens to match.
    pub(crate) fn panel_error_in(&self, locale: Locale) -> Option<String> {
        if !self.connected && self.shown.as_ref()?.error.code == AGENT_UNREACHABLE {
            return None;
        }
        self.error_in(locale)
    }

    /// Shows a failure unless a newer one is shown already.
    fn show(&mut self, ticket: Ticket, error: IpcError, cx: &mut Context<Self>) {
        if self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.number > ticket.number)
        {
            return;
        }
        let changed = self.shown.as_ref().is_none_or(|shown| shown.error != error);
        self.shown = Some(Shown {
            origin: ticket.origin,
            number: ticket.number,
            error,
        });
        if changed {
            self.notify_status(cx);
        }
    }

    fn clear_error(&mut self, cx: &mut Context<Self>) {
        if self.shown.take().is_some() {
            self.notify_status(cx);
        }
    }

    // A command or snapshot can settle in the same GPUI flush as a live
    // transcript. Never let the transcript-only fast path hide that change.
    fn notify_status(&mut self, cx: &mut Context<Self>) {
        self.activity_updates.status = self.activity_updates.status.wrapping_add(1);
        cx.notify();
    }
}

/// Reconnection after the agent's stream ended or could not be opened: the
/// delay doubles from 1 s up to [`Reconnect::MAX_DELAY`], and a failure is
/// reported to the UI only when it differs from the previous one.
#[derive(Debug, Default)]
struct Reconnect {
    failures: u32,
    last_error: Option<IpcError>,
}

impl Reconnect {
    const MAX_DELAY: Duration = Duration::from_secs(8);

    /// Records a failed read; whether the UI must hear about it.
    fn failed(&mut self, error: Option<&IpcError>) -> bool {
        let report = self.failures == 0 || self.last_error.as_ref() != error;
        self.failures = self.failures.saturating_add(1);
        self.last_error = error.cloned();
        report
    }

    fn connected(&mut self) {
        self.failures = 0;
        self.last_error = None;
    }

    /// Wait before the next attempt.
    fn delay(&self) -> Duration {
        let doublings = self.failures.saturating_sub(1).min(8);
        Duration::from_secs(1u64 << doublings).min(Self::MAX_DELAY)
    }
}

/// An installed-but-stopped service must be offered a start, not replaced
/// with an app-owned processing child. The platform autostart is authoritative.
pub fn local_fallback_allowed(
    installed: Result<bool, broscribe_core::Error>,
    connected: bool,
) -> bool {
    !connected && matches!(installed, Ok(false))
}

#[cfg(test)]
pub(crate) use tests::recording_state;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    struct FakeStream(VecDeque<Result<Option<Event>, IpcError>>);
    impl EventStream for FakeStream {
        fn next_event(&mut self) -> Result<Option<Event>, IpcError> {
            self.0.pop_front().unwrap_or(Ok(None))
        }
    }
    struct FakeTransport {
        attempts: AtomicUsize,
        streams: Mutex<VecDeque<FakeStream>>,
    }
    impl Transport for FakeTransport {
        fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.streams
                .lock()
                .unwrap()
                .pop_front()
                .map(|s| Box::new(s) as Box<dyn EventStream>)
                .ok_or_else(|| IpcError::new(AGENT_UNREACHABLE, "offline"))
        }
        fn call(&self, _: Call) -> Result<Value, IpcError> {
            Err(IpcError::new("unused", "unused"))
        }
    }
    #[test]
    fn reconnects_after_eof_and_transport_failure() {
        let event = Event::Lagged { dropped: 2 };
        let transport = FakeTransport {
            attempts: AtomicUsize::new(0),
            streams: Mutex::new(VecDeque::from([
                FakeStream(VecDeque::from([Ok(None)])),
                FakeStream(VecDeque::from([Err(IpcError::new(
                    AGENT_UNREACHABLE,
                    "broken",
                ))])),
                FakeStream(VecDeque::from([Ok(Some(event.clone()))])),
            ])),
        };
        let mut connection = Connection::default();
        assert_eq!(connection.read(&transport), Ok(None));
        assert!(connection.read(&transport).is_err());
        assert_eq!(connection.read(&transport), Ok(Some(event)));
        assert_eq!(transport.attempts.load(Ordering::SeqCst), 3);
    }
    #[test]
    fn unreachable_agent_backs_off_and_reports_only_changes() {
        let offline = IpcError::new(AGENT_UNREACHABLE, "offline");
        let denied = IpcError::new(AGENT_UNREACHABLE, "permission denied");
        let mut r = Reconnect::default();
        assert!(r.failed(None), "the stream ending is reported");
        assert_eq!(r.delay(), Duration::from_secs(1));
        assert!(r.failed(Some(&offline)), "a new error is reported");
        assert_eq!(r.delay(), Duration::from_secs(2));
        // The same error again: retried quietly, ever less often.
        for _ in 0..10 {
            assert!(!r.failed(Some(&offline)));
        }
        assert_eq!(r.delay(), Reconnect::MAX_DELAY);
        assert!(r.failed(Some(&denied)));
        r.connected();
        assert_eq!(r.delay(), Duration::from_secs(1));
        assert!(r.failed(Some(&denied)), "first failure after a connection");
    }
    #[test]
    fn installed_stopped_agent_never_falls_back() {
        assert!(!local_fallback_allowed(Ok(true), false));
        assert!(!local_fallback_allowed(Ok(false), true));
        assert!(local_fallback_allowed(Ok(false), false));
    }

    const UNREACHABLE: &str = "BroScribe Agent isn't running.";

    /// WRT-04: an agent refusal shows the agent's message as a sentence,
    /// never its code; the log keeps the code.
    #[test]
    fn agent_failures_show_words_without_codes() {
        let busy = IpcError::new("busy", "capture device busy");
        assert_eq!(
            agent_error_text_in(Locale::EnUs, &busy),
            "Capture device busy."
        );
        assert_eq!(busy.to_string(), "capture device busy (busy)");
        assert_eq!(
            agent_error_text_in(
                Locale::EnUs,
                &IpcError::new("invalid_input", "invalid input: bad id")
            ),
            "Bad id."
        );
        let remote = agent_call_error(CallError::Remote(IpcError::new("not_found", "gone")));
        assert_eq!(remote, IpcError::new("not_found", "gone"));
    }

    /// WRT-04: the agent builds its refusals from library errors
    /// (`IpcError::from_core`), whose text is the system's: a note added on a
    /// full disk names the journal's path and the system's error. The codes
    /// whose message can hold a path get the CLI's fixed sentences; any
    /// other refusal keeps its words without a path.
    #[test]
    fn agent_refusals_never_show_the_systems_text() {
        let private = "/Users/synthetic-private/Library/BroScribe/journal/s-zq3/notes.jsonl";
        let full_disk = IpcError::from_core(&broscribe_core::Error::io_at(
            std::path::Path::new(private),
            std::io::Error::from_raw_os_error(28),
        ));
        assert_eq!(full_disk.code, "io");
        assert!(full_disk.message.contains("os error 28"), "{full_disk}");
        for (error, words) in [
            (full_disk, "BroScribe couldn't read or write a file."),
            (
                IpcError::new("schema", format!("schema error: {private}: expected value")),
                "BroScribe couldn't read its library data.",
            ),
            (
                IpcError::new("decode", format!("decode error: {private}")),
                "BroScribe couldn't read its library data.",
            ),
            (
                IpcError::new(
                    "internal",
                    format!("internal error: {private} (os error 5)"),
                ),
                "Something went wrong inside BroScribe.",
            ),
            (
                IpcError::new("lease_lost", format!("lease lost: {private}")),
                "Another BroScribe process took over this work.",
            ),
            (
                IpcError::new("inference", format!("inference error: {private} exited")),
                "A model on this computer couldn't finish.",
            ),
            (
                IpcError::new(
                    "invalid_input",
                    format!("invalid input: {private} is not a note file"),
                ),
                "notes.jsonl is not a note file.",
            ),
        ] {
            let text = agent_error_text_in(Locale::EnUs, &error);
            assert_eq!(text, words, "{error}");
        }
    }

    /// WRT-04: a failed `record.live` snapshot is logged once, by method
    /// and code, as every request is ([`DaemonClient::tracked`]); never a
    /// second time with the agent's words.
    #[gpui::test]
    fn a_failed_live_snapshot_is_logged_once_by_method_and_code(cx: &mut gpui::TestAppContext) {
        fn live_refused(call: &Call) -> Result<Value, IpcError> {
            match call {
                Call::RecordLive { .. } => Err(IpcError::new(
                    "io",
                    "/Users/synthetic-private/journal/s-zq3/live.jsonl: Input/output error (os \
                     error 5)",
                )),
                _ => Ok(Value::Null),
            }
        }
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(live_refused), cx));
        let (log, _guard) = crate::test_support::LogCapture::start();
        // The first state after connecting asks for the live snapshot.
        daemon.update(cx, |d, cx| d.received(recording_state("s-zq3"), cx));
        cx.run_until_parked();
        let text = log.text();
        assert_eq!(text.matches("record.live").count(), 1, "{text}");
        assert_eq!(text.matches("agent request failed").count(), 1, "{text}");
        assert!(text.contains("code=io"), "{text}");
        for raw in ["synthetic-private", "os error", "Input/output"] {
            assert!(!text.contains(raw), "{raw} logged: {text}");
        }
    }

    /// WRT-04: the setup assistant's helper calls, made without the shared
    /// client, log their failure once by method and code (or the
    /// connection's kind), never the system's words or a path.
    #[test]
    fn helper_call_failures_are_logged_by_method_and_code() {
        let (log, _guard) = crate::test_support::LogCapture::start();
        let refused = CallError::Remote(IpcError::new(
            "io",
            "/Users/synthetic-private/journal/s-zq3: No space left on device (os error 28)",
        ));
        let error = agent_failure(Call::KickQueue.method(), agent_call_error(refused));
        let text = agent_error_text_in(Locale::EnUs, &error);
        assert_eq!(text, "BroScribe couldn't read or write a file.");
        let gone = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "/Users/synthetic-private/agent.sock: Permission denied (os error 13)",
        );
        assert_eq!(
            i18n::t_in(Locale::EnUs, connect_failure(Call::Ping.method(), &gone)),
            UNREACHABLE
        );
        let logged = log.text();
        assert_eq!(logged.lines().count(), 2, "{logged}");
        let method = Call::KickQueue.method();
        let lines: Vec<&str> = logged.lines().collect();
        assert!(
            lines[0].contains("agent request failed")
                && lines[0].contains("method=")
                && lines[0].contains(method)
                && lines[0].contains("code=io"),
            "{logged}"
        );
        assert!(
            lines[1].contains("connecting to the agent failed")
                && lines[1].contains("method=")
                && lines[1].contains("ping")
                && lines[1].contains("kind=PermissionDenied"),
            "{logged}"
        );
        for raw in [
            "synthetic-private",
            "os error",
            "No space",
            "Permission denied",
        ] {
            assert!(!logged.contains(raw), "{raw} logged: {logged}");
        }
    }

    /// WRT-04: a request that never reached the agent, one whose outcome is
    /// unknown and the protocol's own refusals are said in words, never the
    /// system's text ("Connection refused (os error 61)") or the code.
    #[test]
    fn transport_failures_are_said_in_words() {
        let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let gone = agent_call_error(CallError::NotSent(refused));
        assert_eq!(gone.code, AGENT_UNREACHABLE);
        assert_eq!(agent_error_text_in(Locale::EnUs, &gone), UNREACHABLE);
        let raw = IpcError::new(
            AGENT_UNREACHABLE,
            "Daemon not reached: Connection refused (os error 61)",
        );
        assert_eq!(agent_error_text_in(Locale::EnUs, &raw), UNREACHABLE);
        for (code, words) in [
            (
                AGENT_UNCERTAIN,
                "BroScribe Agent didn't confirm whether it happened. Check before trying again.",
            ),
            (
                AGENT_NOT_OPERATIONAL,
                "BroScribe Agent isn't ready to record yet.",
            ),
            (IpcError::SHUTTING_DOWN, "BroScribe Agent is shutting down."),
            (
                IpcError::IN_PROGRESS,
                "BroScribe Agent is still doing this.",
            ),
            (
                IpcError::UNSUPPORTED_VERSION,
                "BroScribe Agent is a different version. Restart BroScribe.",
            ),
            (
                IpcError::PROTOCOL,
                "BroScribe Agent didn't understand the request.",
            ),
            (
                IpcError::INVALID_REQUEST,
                "BroScribe Agent didn't understand the request.",
            ),
        ] {
            let error = IpcError::new(code, "connection reset by peer (os error 54)");
            let text = agent_error_text_in(Locale::EnUs, &error);
            assert_eq!(text, words, "{code}");
        }
        // A start whose capture stopped: the stop code stays out.
        let start = IpcError::new(CAPTURE_FAILED, "recording did not start: disk_low");
        assert_eq!(
            agent_error_text_in(Locale::EnUs, &start),
            "The recording didn't start. Try again."
        );
    }

    #[gpui::test]
    fn disconnected_notice_deduplicates_only_unreachable_by_code(cx: &mut gpui::TestAppContext) {
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(all_ok), cx));
        daemon.update(cx, |d, cx| {
            d.lost(Some(IpcError::new(AGENT_UNREACHABLE, "opaque")), cx);
            for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
                assert_eq!(
                    d.error_in(locale).as_deref(),
                    Some(i18n::t_in(locale, Key::AgentStatusStopped))
                );
                assert_eq!(d.panel_error_in(locale), None);
            }

            // Same English sentence but a separate refusal, not a connection failure.
            d.lost(Some(refused(UNREACHABLE)), cx);
            assert_eq!(d.panel_error_in(Locale::EnUs).as_deref(), Some(UNREACHABLE));
            assert!(d.panel_error_in(Locale::FrFr).is_some());
        });
    }

    #[test]
    fn localized_agent_failures_preserve_uncertainty_and_hide_diagnostics() {
        for locale in [Locale::PtBr, Locale::FrFr] {
            let canceled = IpcError::new("cancelled", "setup capture discarded");
            assert_eq!(
                agent_error_text_in(locale, &canceled),
                i18n::t_in(locale, Key::FeedbackCauseCanceled)
            );
            for code in [
                AGENT_UNCERTAIN,
                AGENT_NOT_OPERATIONAL,
                IpcError::UNSUPPORTED_VERSION,
                IpcError::PROTOCOL,
                IpcError::IN_PROGRESS,
                IpcError::SHUTTING_DOWN,
                CAPTURE_FAILED,
                "io",
                "unknown_refusal",
            ] {
                let error = IpcError::new(code, "opaque /synthetic/private/filename.ext");
                let text = agent_error_text_in(locale, &error);
                assert!(!text.is_empty());
                assert_ne!(text, agent_error_text_in(Locale::EnUs, &error));
                assert!(
                    !text.contains("opaque")
                        && !text.contains("filename")
                        && !text.contains("private")
                );
            }
            let refusal = start_refusal(&IpcError::new(AGENT_UNCERTAIN, ""), false);
            assert_eq!(refusal.recovery, None);
            assert_eq!(
                refusal.cause_in(locale),
                i18n::t_in(locale, Key::FeedbackAgentUncertain)
            );
        }
    }

    /// WRT-04: every failed request is logged by method and code, also one
    /// whose failure a panel control shows itself (`request`); never with
    /// the agent's words or the call's payload.
    #[gpui::test]
    fn every_failed_request_is_logged_by_its_code(cx: &mut gpui::TestAppContext) {
        fn titles_refused(call: &Call) -> Result<Value, IpcError> {
            match call {
                Call::RecordTitle { .. } => Err(IpcError::new(
                    "stale_session",
                    "no recording titled Private Synthetic Title",
                )),
                _ => Ok(Value::Null),
            }
        }
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(titles_refused), cx));
        let (log, _guard) = crate::test_support::LogCapture::start();
        daemon.update(cx, |d, cx| {
            d.request(
                Call::RecordTitle {
                    session_id: "synthetic-1".into(),
                    title: "Private Synthetic Title".into(),
                    request_id: broscribe_ipc::RequestId::random(),
                },
                cx,
            )
            .detach()
        });
        cx.run_until_parked();
        // The panel shows it itself: no agent-level error.
        assert_eq!(error(&daemon, cx), None);
        let text = log.text();
        assert_eq!(text.matches("agent request failed").count(), 1, "{text}");
        assert!(text.contains("code=stale_session"), "{text}");
        assert!(text.contains("record.title"), "{text}");
        assert!(!text.contains("Private Synthetic"), "{text}");
    }

    type ReplyHandler = fn(&Call) -> Result<Value, IpcError>;

    /// Answers every call with what `answer` says for it now.
    struct Scripted {
        answer: Mutex<ReplyHandler>,
    }
    impl Transport for Scripted {
        fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
            Err(IpcError::new("unused", "unused"))
        }
        fn call(&self, call: Call) -> Result<Value, IpcError> {
            (self.answer.lock().unwrap())(&call)
        }
    }
    fn scripted(answer: ReplyHandler) -> Arc<Scripted> {
        Arc::new(Scripted {
            answer: Mutex::new(answer),
        })
    }
    fn all_ok(_: &Call) -> Result<Value, IpcError> {
        Ok(Value::Null)
    }
    fn stops_fail(call: &Call) -> Result<Value, IpcError> {
        match call {
            Call::RecordStop { .. } => Err(IpcError::new("busy", "capture device busy")),
            _ => Ok(Value::Null),
        }
    }
    fn refused(message: &str) -> IpcError {
        IpcError::new("synthetic", message)
    }
    fn stop(session: &str) -> Call {
        Call::RecordStop {
            session_id: session.into(),
        }
    }
    fn error(daemon: &Entity<DaemonClient>, cx: &mut gpui::TestAppContext) -> Option<String> {
        daemon.read_with(cx, |d, _| d.error_in(Locale::EnUs))
    }

    /// UI10: the queue kick sent whenever jobs change, another recording's
    /// stop and an unrelated control succeed without hiding a failed stop;
    /// that same stop succeeding (here from a panel control) clears it.
    #[gpui::test]
    fn only_the_same_command_succeeding_clears_its_failure(cx: &mut gpui::TestAppContext) {
        let transport = scripted(stops_fail);
        let daemon = cx.update(|cx| DaemonClient::detached(transport.clone(), cx));
        daemon.update(cx, |d, cx| d.send(stop("synthetic-1"), cx));
        cx.run_until_parked();
        let failed = Some("Capture device busy.".to_owned());
        assert_eq!(error(&daemon, cx), failed);
        daemon.update(cx, |d, cx| d.send(Call::KickQueue, cx));
        cx.run_until_parked();
        assert_eq!(error(&daemon, cx), failed);
        *transport.answer.lock().unwrap() = all_ok;
        daemon.update(cx, |d, cx| {
            d.send(stop("synthetic-2"), cx);
            d.request(
                Call::RecordPause {
                    session_id: "synthetic-1".into(),
                },
                cx,
            )
            .detach();
        });
        cx.run_until_parked();
        assert_eq!(error(&daemon, cx), failed);
        daemon.update(cx, |d, cx| d.request(stop("synthetic-1"), cx).detach());
        cx.run_until_parked();
        assert_eq!(error(&daemon, cx), None);
    }

    /// An answer to an older request, of the same command or another one,
    /// never replaces what a newer request decided.
    #[gpui::test]
    fn an_older_answer_never_replaces_a_newer_one(cx: &mut gpui::TestAppContext) {
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(all_ok), cx));
        daemon.update(cx, |d, cx| {
            let stop_origin = || Origin::of(&stop("synthetic-1"));
            let first = d.tickets.issue(stop_origin());
            let second = d.tickets.issue(stop_origin());
            d.settle(
                second,
                Err(&refused("stop failed again")),
                every_failure,
                cx,
            );
            d.settle(first, Err(&refused("stop failed")), every_failure, cx);
            assert_eq!(
                d.error_in(Locale::EnUs).as_deref(),
                Some("Stop failed again.")
            );
            // The newest stop succeeded; an earlier one refused late.
            let third = d.tickets.issue(stop_origin());
            let fourth = d.tickets.issue(stop_origin());
            d.settle(fourth, Ok(()), every_failure, cx);
            assert_eq!(d.error_in(Locale::EnUs), None);
            d.settle(
                third,
                Err(&IpcError::new("stale_session", "stale")),
                every_failure,
                cx,
            );
            assert_eq!(d.error_in(Locale::EnUs), None);
            // Another command's older failure.
            let pause = d.tickets.issue(Origin::of(&Call::RecordPause {
                session_id: "synthetic-1".into(),
            }));
            let fifth = d.tickets.issue(stop_origin());
            d.settle(fifth, Err(&refused("stop failed")), every_failure, cx);
            d.settle(pause, Err(&refused("pause failed")), every_failure, cx);
            assert_eq!(d.error_in(Locale::EnUs).as_deref(), Some("Stop failed."));
        });
    }

    /// A stream failure is its own: a command's success does not end it, an
    /// older command's late failure does not replace it, a reconnection does.
    #[gpui::test]
    fn connection_failures_stay_until_the_agent_reconnects(cx: &mut gpui::TestAppContext) {
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(all_ok), cx));
        daemon.update(cx, |d, cx| {
            d.received(Event::Lagged { dropped: 0 }, cx);
            let before = d.tickets.issue(Origin::of(&stop("synthetic-1")));
            d.lost(
                Some(IpcError::new(
                    AGENT_UNREACHABLE,
                    "Daemon not reached: Connection refused (os error 61)",
                )),
                cx,
            );
            d.settle(before, Err(&refused("stop failed")), every_failure, cx);
            assert_eq!(d.error_in(Locale::EnUs).as_deref(), Some(UNREACHABLE));
            d.send(Call::KickQueue, cx);
        });
        cx.run_until_parked();
        assert_eq!(error(&daemon, cx).as_deref(), Some(UNREACHABLE));
        daemon.update(cx, |d, cx| d.received(Event::Lagged { dropped: 0 }, cx));
        assert_eq!(error(&daemon, cx), None);
    }

    /// The idle agent's state, as it reports running on `library`.
    fn state_on(library: &str) -> Event {
        let state = serde_json::from_value(serde_json::json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": library,
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        Event::State(Box::new(state))
    }

    /// SET-01: the client compares each library the agent reports with the
    /// open one when the state arrives and publishes the result as one
    /// atomic value (no lock: a retention save reads it under the config
    /// lock, which must stay the last lock taken); the stream ending
    /// publishes Unknown again. A clone taken before follows every change.
    #[gpui::test]
    fn agent_library_is_compared_when_a_state_arrives(cx: &mut gpui::TestAppContext) {
        let open = std::env::temp_dir().join("synthetic-open-library");
        let elsewhere = std::env::temp_dir().join("synthetic-other-library");
        let lossy = std::env::temp_dir().join("synthetic-\u{FFFD}-library");
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(all_ok), cx));
        let flag = daemon.read_with(cx, |d, _| d.agent_library().clone());
        let receive = |cx: &mut gpui::TestAppContext, event: Event| {
            daemon.update(cx, |d, cx| d.received(event, cx));
        };
        assert_eq!(flag.get(), AgentLibrary::Unknown);

        // Reported before the app named its open library: fail closed, and
        // compared again once it does.
        receive(cx, state_on(&open.to_string_lossy()));
        assert_eq!(flag.get(), AgentLibrary::Elsewhere);
        daemon.update(cx, |d, _| d.compare_agent_library_with(open.clone()));
        assert_eq!(flag.get(), AgentLibrary::Open);
        assert!(!flag.elsewhere());

        for other in [
            elsewhere.to_string_lossy().into_owned(),
            lossy.to_string_lossy().into_owned(),
            "synthetic-open-library".to_owned(),
        ] {
            receive(cx, state_on(&other));
            assert_eq!(flag.get(), AgentLibrary::Elsewhere, "{other}");
            assert!(flag.elsewhere());
        }
        // Events other than a state leave it as it is.
        receive(cx, Event::Lagged { dropped: 0 });
        assert_eq!(flag.get(), AgentLibrary::Elsewhere);

        daemon.update(cx, |d, cx| d.lost(None, cx));
        assert_eq!(flag.get(), AgentLibrary::Unknown);
        assert!(!flag.elsewhere());
        // A reconnection that hasn't sent its state yet is still unknown.
        receive(cx, Event::Lagged { dropped: 0 });
        assert_eq!(flag.get(), AgentLibrary::Unknown);
        receive(cx, state_on(&open.to_string_lossy()));
        assert_eq!(flag.get(), AgentLibrary::Open);

        // A report holding U+FFFD never matches, even the same text.
        daemon.update(cx, |d, _| d.compare_agent_library_with(lossy.clone()));
        assert_eq!(flag.get(), AgentLibrary::Elsewhere);
        receive(cx, state_on(&lossy.to_string_lossy()));
        assert_eq!(flag.get(), AgentLibrary::Elsewhere);
    }

    /// UI34: meters, flushed at most 10 Hz, notify their own entity and
    /// never the client its observers (panel, menus, windows) follow.
    #[gpui::test]
    fn meters_notify_their_own_entity_only(cx: &mut gpui::TestAppContext) {
        use std::cell::Cell;
        use std::rc::Rc;
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(all_ok), cx));
        daemon.update(cx, |d, cx| d.received(Event::Lagged { dropped: 0 }, cx));
        cx.run_until_parked();
        let meters = daemon.read_with(cx, |d, _| d.meters().clone());
        let (client, levels) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let _observing = cx.update(|cx| {
            let (c, l) = (client.clone(), levels.clone());
            [
                cx.observe(&daemon, move |_, _| c.set(c.get() + 1)),
                cx.observe(&meters, move |_, _| l.set(l.get() + 1)),
            ]
        });
        let meter = |me_dbfs, others_dbfs| Event::Meters {
            me_dbfs,
            others_dbfs,
        };
        daemon.update(cx, |d, cx| d.received(meter(-20., -30.), cx));
        cx.run_until_parked();
        assert_eq!((client.get(), levels.get()), (0, 1));
        assert_eq!(meters.read_with(cx, |m, _| m.levels()), [-20, -30]);
        // A sample within 100 ms waits for the flush, which again notifies
        // the levels alone.
        daemon.update(cx, |d, cx| d.received(meter(-10., -40.), cx));
        std::thread::sleep(Duration::from_millis(110));
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!((client.get(), levels.get()), (0, 2));
        assert_eq!(meters.read_with(cx, |m, _| m.levels()), [-10, -40]);
    }

    #[test]
    fn stale_pooled_io_classifier_excludes_timeouts_and_protocol_errors() {
        use std::io::{Error, ErrorKind};

        for kind in [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::UnexpectedEof,
            ErrorKind::NotConnected,
            ErrorKind::WriteZero,
        ] {
            assert!(
                is_stale_pooled_io(&Error::new(kind, "stale")),
                "{kind:?} should trigger a stale-socket reconnect"
            );
        }
        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::InvalidData,
            ErrorKind::Interrupted,
            ErrorKind::PermissionDenied,
        ] {
            assert!(
                !is_stale_pooled_io(&Error::new(kind, "not stale")),
                "{kind:?} must not trigger a pooled retry"
            );
        }
    }

    #[test]
    fn start_refusal_localizes_known_reasons_and_preserves_unknown_diagnostics() {
        use crate::i18n::Locale;
        use broscribe_ipc::recording_words::StartRecovery;

        for (code, setup_capturing) in [
            (IpcError::DISK_LOW, false),
            (IpcError::BUSY, true),
            (IpcError::BUSY, false),
            (IpcError::INSTALLING, false),
            (IpcError::ADMISSION_DAMAGED, false),
            (IpcError::SHUTTING_DOWN, false),
            (IpcError::MICROPHONE_PRIVACY, false),
            ("capture_failed", false),
        ] {
            let err = IpcError::new(code, "");
            let expected_en = broscribe_ipc::recording_words::start_refusal(&err, setup_capturing)
                .map(|(cause, _)| {
                    crate::jobs::failure_text("Couldn't start recording.", &cause, "")
                })
                .unwrap();
            let refusal = start_refusal(&err, setup_capturing);
            assert_eq!(refusal.words_in(Locale::EnUs), expected_en, "{code}");
        }

        let mic = start_refusal(&IpcError::new(IpcError::MICROPHONE_PRIVACY, ""), false);
        assert_eq!(mic.recovery, Some(StartRecovery::MicrophonePrivacy));
        assert!(
            mic.words_in(Locale::FrFr)
                .starts_with("Impossible de démarrer l’enregistrement."),
            "{:?}",
            mic.words_in(Locale::FrFr)
        );
        assert!(
            mic.words_in(Locale::FrFr)
                .contains("Paramètres › Confidentialité et sécurité › Microphone"),
            "{:?}",
            mic.words_in(Locale::FrFr)
        );
        assert!(
            mic.words_in(Locale::PtBr)
                .contains("Configurações › Privacidade e segurança › Microfone"),
            "{:?}",
            mic.words_in(Locale::PtBr)
        );

        let disk = start_refusal(&IpcError::new(IpcError::DISK_LOW, ""), false);
        assert!(
            disk.words_in(Locale::FrFr).contains("500\u{00a0}Mo"),
            "{:?}",
            disk.words_in(Locale::FrFr)
        );
        assert!(
            disk.words_in(Locale::PtBr).contains("500 MB"),
            "{:?}",
            disk.words_in(Locale::PtBr)
        );

        let unknown = start_refusal(
            &IpcError::new("custom_backend", "Driver X returned unexpected status 42"),
            false,
        );
        assert_eq!(unknown.recovery, None);
        assert_eq!(
            unknown.words_in(Locale::EnUs),
            "Couldn't start recording. Driver X returned unexpected status 42."
        );
        for locale in [Locale::PtBr, Locale::FrFr] {
            let text = unknown.words_in(locale);
            assert!(text.starts_with(i18n::t_in(locale, Key::RecordErrorStart)));
            assert!(!text.contains("Driver X") && !text.contains("custom_backend"));
        }
    }

    #[gpui::test]
    async fn event_stream_reads_on_dedicated_thread_without_starving_background_pool(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::mpsc;

        struct BlockingStream {
            release: mpsc::Receiver<()>,
            sent_event: bool,
        }
        impl EventStream for BlockingStream {
            fn next_event(&mut self) -> Result<Option<Event>, IpcError> {
                if self.sent_event {
                    let _ = self.release.recv();
                    return Ok(None);
                }
                self.sent_event = true;
                Ok(Some(Event::ShowMainWindow))
            }
        }
        struct BlockingTransport {
            entered: Mutex<Option<oneshot::Sender<Option<String>>>>,
            release: Mutex<Option<mpsc::Receiver<()>>>,
        }
        impl Transport for BlockingTransport {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    let _ = entered.send(std::thread::current().name().map(str::to_owned));
                }
                let Some(release) = self.release.lock().unwrap().take() else {
                    return Err(IpcError::new(AGENT_UNREACHABLE, "closed"));
                };
                Ok(Box::new(BlockingStream {
                    release,
                    sent_event: false,
                }))
            }
            fn call(&self, _: Call) -> Result<Value, IpcError> {
                Ok(Value::Null)
            }
        }

        cx.executor().allow_parking();
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let transport = Arc::new(BlockingTransport {
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let daemon = cx.update(|cx| DaemonClient::attach_with_transport(transport, None, None, cx));

        let thread_name = entered_rx.await.expect("reader thread started");
        assert_eq!(thread_name.as_deref(), Some("daemon-event-stream"));

        // While the reader thread is blocked waiting for the next event,
        // GPUI's background pool stays completely free for reads and commands.
        let pool_answer = cx.background_executor.spawn(async { 42usize }).await;
        assert_eq!(pool_answer, 42);
        let call_answer = daemon
            .read_with(cx, |d, cx| d.request(Call::KickQueue, cx))
            .await;
        assert_eq!(call_answer, Ok(Value::Null));

        // Release the blocked reader and verify clean stream teardown.
        drop(release_tx);
        drop(daemon);
    }

    #[gpui::test]
    fn visual_picker_requires_current_settings_even_with_a_live_recording(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::visual_session::{PresentationShare, VisualSource};
        use broscribe_platform::{fakes::FakeLibraryWatcher, visual_context::WindowCandidate};
        let (dir, state) = crate::test_support::activity_state(cx);
        let data = dir.path().join("data");
        let file = data.join("config.toml");
        let interval = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let current = interval.clone();
        let transport = crate::test_support::FakeTransport::with_handler(move |call| {
            if matches!(call, Call::CaptureInterval) {
                let n = current.load(Ordering::Relaxed);
                Ok(serde_json::json!(
                    std::num::NonZeroU64::new(n).map(CaptureInterval::Meeting)
                ))
            } else {
                Ok(serde_json::Value::Null)
            }
        });
        let daemon = cx.update(|cx| DaemonClient::detached(transport, cx));
        let Event::State(mut snapshot) = recording_state("a") else {
            unreachable!()
        };
        snapshot.library = dir.path().join("lib").to_string_lossy().into_owned();
        let mut config = broscribe_core::config::Config::default();
        config.visual_context.meetings = true;
        config.save(&data).unwrap();
        let enabled = std::fs::read(&file).unwrap();
        state.update(cx, |s, cx| {
            s.set_config(config, cx);
            s.attach_daemon(daemon.clone(), cx);
        });
        daemon.update(cx, |d, cx| d.received(Event::State(snapshot.clone()), cx));
        let share = std::cell::RefCell::new(PresentationShare::new(WindowCandidate {
            app_id: "Example.Slides".into(),
            pid: 73,
            window_id: 18,
        }));
        let start = |cx: &mut gpui::TestAppContext| {
            state.update(cx, |s, cx| {
                s.visual_picker(VisualSource::Presentation(&mut share.borrow_mut()), cx)
            })
        };
        let picker = |cx: &mut gpui::TestAppContext| {
            let task = start(cx);
            cx.run_until_parked();
            futures::executor::block_on(task)
        };
        let desktop = broscribe_platform::fakes::FakeDesktopInterruptions::default();
        state.update(cx, |s, _| {
            s.visual_policy.set_desktop(Some(Box::new(desktop.clone())))
        });
        assert!(
            picker(cx).is_none(),
            "a desktop observer alone is insufficient"
        );
        assert!(desktop.callback().is_none());
        state.update(cx, |s, _| s.visual_policy.set_desktop(None));
        let watcher = FakeLibraryWatcher::default();
        state.update(cx, |s, cx| s.attach_watcher(&watcher, cx).unwrap());
        assert!(
            picker(cx).is_none(),
            "a settings watch alone is insufficient"
        );
        state.update(cx, |s, _| {
            s.visual_policy.set_desktop(Some(Box::new(desktop.clone())))
        });
        let pending = start(cx);
        let late = desktop.callback().unwrap();
        late();
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).is_none());
        assert!(desktop.callback().is_none());

        let deferred = |cx: &mut gpui::TestAppContext| {
            let mut ready = desktop.defer_next();
            let mut pending = start(cx);
            let send = ready.try_recv().unwrap().unwrap();
            cx.run_until_parked();
            assert!(futures::FutureExt::now_or_never(&mut pending).is_none());
            (send, pending)
        };
        let (send, pending) = deferred(cx);
        drop(send);
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).is_none());
        assert!(desktop.callback().is_none());

        let (send, pending) = deferred(cx);
        cx.background_executor.advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).is_none());
        assert!(send.send(()).is_err());
        assert!(desktop.callback().is_none());

        let (send, pending) = deferred(cx);
        desktop.callback().unwrap()();
        send.send(()).unwrap();
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).is_none());

        let (send, pending) = deferred(cx);
        send.send(()).unwrap();
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).unwrap().active());

        let first = picker(cx).unwrap();
        late();
        cx.run_until_parked();
        assert!(
            first.active(),
            "a stale callback must not cancel the new request"
        );
        let denied = state.update(cx, |s, cx| s.visual_picker(VisualSource::Dictation, cx));
        cx.run_until_parked();
        assert!(futures::executor::block_on(denied).is_none());
        assert!(
            !first.active(),
            "an ineligible replacement ends the previous selection"
        );

        // Drain the registration timer before releasing the acknowledgement.
        // The next background task must be the disk check. Hold its reply
        // back from the UI until the watcher fires.
        let (send, pending) = deferred(cx);
        send.send(()).unwrap();
        while !cx.dispatcher.tick(true) {
            assert!(cx.dispatcher.tick(false), "settings check was never queued");
        }
        while cx.dispatcher.tick(true) {}
        assert_eq!(watcher.trigger(&data, vec![file.clone()]), 1);
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).is_none());

        // No watcher notification. A CLI edit on either side of the
        // enumeration boundary must prevent the list from reaching GPUI.
        enum DuringList {
            Unexpected,
            Disable(std::path::PathBuf),
            Resume(Arc<std::sync::atomic::AtomicU64>),
        }
        impl broscribe_platform::WindowInspector for DuringList {
            fn windows(&self) -> broscribe_platform::Result<Vec<broscribe_platform::WindowInfo>> {
                panic!("unexpected title query")
            }

            fn document_windows(
                &self,
            ) -> broscribe_platform::Result<Vec<broscribe_platform::visual_context::WindowCandidate>>
            {
                match self {
                    Self::Unexpected => panic!("enumerated after losing eligibility"),
                    Self::Disable(data) => disable(data),
                    Self::Resume(interval) => interval.store(2, Ordering::Relaxed),
                }
                Ok(vec![])
            }
        }
        fn disable(data: &std::path::Path) {
            broscribe_core::config::Config::update(data, |config| {
                config.visual_context.meetings = false;
                Ok(())
            })
            .unwrap();
        }
        // No State event reaches the UI. A pause and resume on the same
        // recording must still stop enumeration and prevent a new choice.
        let prior = picker(cx).unwrap();
        interval.store(2, Ordering::Relaxed);
        let list = cx.update(|cx| prior.windows(Box::new(DuringList::Unexpected), cx));
        cx.run_until_parked();
        assert!(futures::executor::block_on(list).is_err());
        assert!(picker(cx).is_none());
        interval.store(1, Ordering::Relaxed);
        let prior = picker(cx).unwrap();
        let source = DuringList::Resume(interval.clone());
        let list = cx.update(|cx| prior.windows(Box::new(source), cx));
        cx.run_until_parked();
        assert_eq!(interval.load(Ordering::Relaxed), 2);
        assert!(futures::executor::block_on(list).is_err());
        interval.store(0, Ordering::Relaxed);
        assert!(picker(cx).is_none());
        interval.store(1, Ordering::Relaxed);
        for during in [false, true] {
            let current = picker(cx).unwrap();
            if !during {
                disable(&data);
            }
            let source = if during {
                DuringList::Disable(data.clone())
            } else {
                DuringList::Unexpected
            };
            let list = cx.update(|cx| current.windows(Box::new(source), cx));
            cx.run_until_parked();
            assert!(futures::executor::block_on(list).is_err());
            assert!(
                !broscribe_core::config::Config::load(&data)
                    .unwrap()
                    .visual_context
                    .meetings
            );
            std::fs::write(&file, &enabled).unwrap();
        }

        let first = picker(cx).unwrap();
        assert!(first.active());
        // A transient edit can be coalesced with the original preferences.
        // Expire work even before the main loop consumes the notification.
        assert_eq!(watcher.trigger(&data, vec![file.clone()]), 1);
        assert!(!first.active());
        cx.run_until_parked();
        let next = picker(cx).unwrap();
        assert!(!first.active() && next.active());
        let edit = state.update(cx, |s, _| s.visual_policy.begin_edit());
        assert!(!next.active());
        let second = state.update(cx, |s, _| s.visual_policy.begin_edit());
        drop(edit);
        assert!(picker(cx).is_none());
        drop(second);
        let pending = start(cx);
        let edit = state.update(cx, |s, _| s.visual_policy.begin_edit());
        drop(edit);
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).is_none());

        // The normal settings view retains its newer revision in every case.
        std::fs::remove_file(&file).unwrap();
        assert!(picker(cx).is_none());
        for text in ["[broken", "[visual_context]\nmeetings = true\n"] {
            std::fs::write(&file, text).unwrap();
            assert!(picker(cx).is_none());
            assert!(state.read_with(cx, |s, _| s.config().visual_context.meetings));
        }
        std::fs::write(&file, enabled).unwrap();
        assert!(picker(cx).unwrap().active());
        // A missed change to the other purpose still vetoes this request.
        // Once the normal reload catches up, a fresh request can proceed.
        broscribe_core::config::Config::update(&data, |config| {
            config.visual_context.dictation = true;
            Ok(())
        })
        .unwrap();
        assert!(picker(cx).is_none());
        assert!(state.read_with(cx, |s, _| s.config().visual_context.dictation));
        assert!(picker(cx).unwrap().active());
        let pending = start(cx);
        daemon.update(cx, |d, cx| d.lost(None, cx));
        cx.run_until_parked();
        assert!(futures::executor::block_on(pending).is_none());

        daemon.update(cx, |d, cx| d.received(Event::State(snapshot), cx));
        let current = picker(cx).unwrap();
        assert!(current.active());
        state.update(cx, |s, _| {
            let _ = s.on_quit();
        });
        assert!(!current.active());
    }

    #[gpui::test]
    fn visual_capture_is_bound_to_uninterrupted_agent_state(cx: &mut gpui::TestAppContext) {
        let open = std::env::temp_dir().join("synthetic-library");
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(all_ok), cx));
        let Event::State(mut state) = recording_state("a") else {
            unreachable!()
        };
        state.library = open.to_string_lossy().into_owned();
        daemon.update(cx, |d, cx| {
            d.received(Event::State(state.clone()), cx);
            assert!(d.visual_capture().is_none());
            d.compare_agent_library_with(open.clone());
            let sync = |d: &mut DaemonClient, cx: &mut Context<DaemonClient>| {
                d.received(Event::State(state.clone()), cx);
                d.visual_capture().unwrap()
            };
            let first = sync(d, cx);
            assert_eq!(first.recording.unwrap().1, Duration::from_secs(5));
            d.received(
                Event::StopReader {
                    session_id: "a".into(),
                },
                cx,
            );
            d.received(
                Event::StartReader {
                    session_id: "a".into(),
                    app_id: "Example".into(),
                    pid: 44,
                    elapsed_s: 6.0,
                    reader_generation: 1,
                },
                cx,
            );
            sync(d, cx);
            assert!(first.active());

            let mut paused = state.clone();
            paused.recording.as_mut().unwrap().status = RecordingStatus::Paused;
            let mut legacy = state.clone();
            legacy.recording.as_mut().unwrap().capture_interval = None;
            let mut stopped = state.clone();
            stopped.recording = None;
            let mut other = state.clone();
            other.library = open.join("elsewhere").to_string_lossy().into_owned();
            for event in [
                Event::State(paused),
                Event::State(legacy),
                Event::State(stopped),
                Event::State(other),
                Event::Lagged { dropped: 1 },
            ] {
                let prior = sync(d, cx);
                d.received(event, cx);
                assert!(d.visual_capture().is_none());
                sync(d, cx);
                assert!(!prior.active());
            }

            let mut restarted = state.clone();
            restarted.pid += 1;
            let mut later = state.clone();
            later.recording.as_mut().unwrap().started_at += chrono::Duration::seconds(1);
            let mut replacement = state.clone();
            replacement.recording.as_mut().unwrap().session_id = "b".into();
            let mut backwards = state.clone();
            backwards.recording.as_mut().unwrap().elapsed_s -= 1.0;
            let mut resumed = state.clone();
            resumed.recording.as_mut().unwrap().capture_interval = std::num::NonZeroU64::new(2);
            resumed.recording.as_mut().unwrap().elapsed_s = 8.25;
            let before_resume = sync(d, cx);
            d.received(Event::State(resumed), cx);
            assert_eq!(
                d.visual_capture().unwrap().recording.unwrap().1,
                Duration::from_millis(8250)
            );
            assert!(!before_resume.active());
            for next in [restarted, later, replacement, backwards] {
                let prior = sync(d, cx);
                d.received(Event::State(next), cx);
                assert!(!prior.active() && d.visual_capture().is_some());
            }

            let discard = |id: &str| Call::RecordDiscard {
                session_id: id.into(),
                request_id: broscribe_ipc::RequestId::random(),
            };
            let prior = sync(d, cx);
            d.request(discard("older"), cx).detach();
            assert!(prior.active());
            for call in [
                stop("a"),
                discard("a"),
                Call::RecordPause {
                    session_id: "a".into(),
                },
            ] {
                let prior = sync(d, cx);
                d.request(call, cx).detach();
                assert!(!prior.active() && d.visual_capture().is_none());
            }
            let prior = sync(d, cx);
            d.lost(None, cx);
            sync(d, cx);
            assert!(!prior.active());
            let prior = d.visual_capture().unwrap();
            d.compare_agent_library_with(open.join("changed"));
            assert!(!prior.active());
        });
    }

    #[gpui::test]
    fn visual_capture_rejects_contradictory_snapshots(cx: &mut gpui::TestAppContext) {
        let open = std::env::temp_dir().join("synthetic-library");
        let daemon = cx.update(|cx| DaemonClient::detached(scripted(all_ok), cx));
        let Event::State(mut state) = recording_state("a") else {
            unreachable!()
        };
        state.library = open.to_string_lossy().into_owned();
        let mut stopped = state.clone();
        stopped.stopped.push(
            serde_json::from_value(serde_json::json!({
                "session_id":"a", "stopped_at":"2026-11-14T11:00:00Z", "state":{"phase":"running"}
            }))
            .unwrap(),
        );
        let mut saved = state.clone();
        saved.saved.push(
            serde_json::from_value(serde_json::json!({
                "session_id":"a", "meeting_id":"synthetic", "saved_at":"2026-11-14T11:01:00Z"
            }))
            .unwrap(),
        );
        let mut invalid = state.clone();
        invalid.recording.as_mut().unwrap().session_id = "bad id".into();
        let mut startup = state.clone();
        startup.startup_pending = true;
        let mut held = state.clone();
        held.install = Some(broscribe_ipc::InstallHold {
            fence: 1,
            durable: false,
        });
        let mut issue = state.clone();
        issue.journal_issues.push(broscribe_ipc::JournalIssue {
            session_id: "a".into(),
            code: "synthetic".into(),
            corrupt: true,
        });
        daemon.update(cx, |d, cx| {
            d.compare_agent_library_with(open);
            for snapshot in [stopped, saved, invalid, startup, held, issue] {
                d.received(Event::State(state.clone()), cx);
                let prior = d.visual_capture().unwrap();
                d.received(Event::State(snapshot), cx);
                assert!(!prior.active() && d.visual_capture().is_none());
            }
        });
    }

    pub(crate) fn recording_state(session_id: &str) -> Event {
        let state = serde_json::from_value(serde_json::json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": "/synthetic/library",
            "recording": {
                "session_id": session_id,
                "status": "recording",
                "capture_interval": 1,
                "started_at": "2026-11-14T10:00:00Z",
                "elapsed_s": 5.0,
                "language": null,
                "app": null,
                "title": null,
                "setup": null,
                "participants": [],
                "observed_roster": [],
                "tags": [],
                "health": { "tracks": [] }
            },
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        Event::State(Box::new(state))
    }

    fn live_turn(
        session_id: &str,
        turn_id: &str,
        start_s: f64,
        revision: u64,
        text: &str,
    ) -> broscribe_ipc::live::LiveTurn {
        broscribe_ipc::live::LiveTurn {
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            revision,
            epoch: 0,
            track: broscribe_ipc::Track::System,
            from_sample: (start_s * 16_000.0) as u64,
            to_sample: ((start_s + 1.0) * 16_000.0) as u64,
            start_s,
            end_s: start_s + 1.0,
            text: text.into(),
            words: Vec::new(),
            status: broscribe_ipc::live::LiveTurnStatus::Unresolved,
            unresolved: None,
            voice: None,
            suggestion: None,
            named: None,
            evidence: "ev-0".into(),
        }
    }

    fn live_snapshot(session_id: String, turns: Vec<broscribe_ipc::live::LiveTurn>) -> Value {
        serde_json::to_value(LiveSnapshot {
            session_id,
            track_pauses: Vec::new(),
            identity: broscribe_ipc::live::LiveIdentityState::default(),
            evidence: "ev-0".into(),
            turns,
        })
        .unwrap()
    }

    struct LiveTransport {
        calls: AtomicUsize,
        first: Option<Vec<broscribe_ipc::live::LiveTurn>>,
        turns: Mutex<Vec<broscribe_ipc::live::LiveTurn>>,
    }
    impl Transport for LiveTransport {
        fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
            Err(IpcError::new("unused", "unused"))
        }
        fn call(&self, call: Call) -> Result<Value, IpcError> {
            match call {
                Call::RecordLive { session_id } => {
                    if self.calls.fetch_add(1, Ordering::SeqCst) == 0
                        && let Some(first) = &self.first
                    {
                        return Ok(live_snapshot(session_id, first.clone()));
                    }
                    Ok(live_snapshot(
                        session_id,
                        self.turns.lock().unwrap().clone(),
                    ))
                }
                _ => Ok(Value::Null),
            }
        }
    }

    #[gpui::test]
    fn lag_defers_live_snapshot_until_replacement_state_and_recovers_gap_turns(
        cx: &mut gpui::TestAppContext,
    ) {
        let transport = Arc::new(LiveTransport {
            calls: AtomicUsize::new(0),
            first: None,
            turns: Mutex::new(vec![live_turn("s1", "t1", 1.0, 1, "first")]),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(transport.clone(), cx));

        // Initial connect snapshot delivers t1.
        daemon.update(cx, |d, cx| d.received(recording_state("s1"), cx));
        cx.run_until_parked();
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert_eq!(daemon.read_with(cx, |d, _| d.panel.turns.len()), 1);

        // Stream lags; a turn is published in the gap before resubscription.
        daemon.update(cx, |d, cx| d.received(Event::Lagged { dropped: 3 }, cx));
        cx.run_until_parked();
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            1,
            "lag must not request record.live before the replacement stream's State arrives"
        );
        transport
            .turns
            .lock()
            .unwrap()
            .push(live_turn("s1", "t2", 2.0, 1, "published in gap"));

        // Replacement stream delivers its first State; now record.live runs and recovers t2.
        daemon.update(cx, |d, cx| d.received(recording_state("s1"), cx));
        cx.run_until_parked();
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        let ids: Vec<String> = daemon.read_with(cx, |d, _| {
            d.panel.turns.iter().map(|t| t.turn_id.clone()).collect()
        });
        assert_eq!(ids, vec!["t1", "t2"]);
    }

    #[gpui::test]
    fn pending_lag_snapshot_runs_after_earlier_inflight_snapshot_settles(
        cx: &mut gpui::TestAppContext,
    ) {
        let transport = Arc::new(LiveTransport {
            calls: AtomicUsize::new(0),
            first: Some(vec![live_turn("s1", "t1", 1.0, 1, "first")]),
            turns: Mutex::new(vec![
                live_turn("s1", "t1", 1.0, 1, "first"),
                live_turn("s1", "t2", 2.0, 1, "after lag"),
            ]),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(transport.clone(), cx));

        // Initial state schedules snapshot #1; Lagged + replacement State arrive
        // before snapshot #1 settles.
        daemon.update(cx, |d, cx| {
            d.received(recording_state("s1"), cx);
            d.received(Event::Lagged { dropped: 1 }, cx);
            d.received(recording_state("s1"), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            2,
            "second snapshot must run after the in-flight snapshot settles"
        );
        let ids: Vec<String> = daemon.read_with(cx, |d, _| {
            d.panel.turns.iter().map(|t| t.turn_id.clone()).collect()
        });
        assert_eq!(ids, vec!["t1", "t2"]);
    }

    #[test]
    fn event_reader_thread_exits_and_releases_stream_on_drop_with_silent_peer() {
        let subscriptions = Arc::new(AtomicUsize::new(0));
        let stream_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let token = Arc::new(());
        let (poll_tx, poll_rx) = std::sync::mpsc::channel();

        struct SilentStream {
            dropped: Arc<std::sync::atomic::AtomicBool>,
            polled: std::sync::mpsc::Sender<()>,
            _token: Arc<()>,
        }
        impl Drop for SilentStream {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        impl EventStream for SilentStream {
            fn next_event(&mut self) -> Result<Option<Event>, IpcError> {
                unreachable!("reader must use next_event_within")
            }
            fn next_event_within(&mut self, timeout: Duration) -> Result<EventPoll, IpcError> {
                let _ = self.polled.send(());
                std::thread::sleep(timeout);
                Ok(EventPoll::Timeout)
            }
        }

        struct SilentTransport {
            subscriptions: Arc<AtomicUsize>,
            stream_dropped: Arc<std::sync::atomic::AtomicBool>,
            polled: std::sync::mpsc::Sender<()>,
            token: Arc<()>,
        }
        impl Transport for SilentTransport {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                self.subscriptions.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(SilentStream {
                    dropped: Arc::clone(&self.stream_dropped),
                    polled: self.polled.clone(),
                    _token: Arc::clone(&self.token),
                }))
            }
            fn call(&self, _: Call) -> Result<Value, IpcError> {
                Ok(Value::Null)
            }
        }

        let transport: Arc<dyn Transport> = Arc::new(SilentTransport {
            subscriptions: Arc::clone(&subscriptions),
            stream_dropped: Arc::clone(&stream_dropped),
            polled: poll_tx,
            token: Arc::clone(&token),
        });
        let reader =
            EventReaderThread::spawn_with_poll(transport, None, Duration::from_millis(15)).unwrap();
        let _pending = reader.read_next().expect("queued read");
        // Wait deterministically for two polls so at least one idle Timeout has
        // returned and looped back into the same stream without reconnecting.
        for _ in 0..2 {
            poll_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("silent stream poll timed out");
        }
        assert_eq!(
            subscriptions.load(Ordering::SeqCst),
            1,
            "idle timeouts must not reconnect the event stream"
        );
        assert!(!stream_dropped.load(Ordering::SeqCst));

        // Dropping the reader wakes shutdown between bounded waits and exits
        // the thread, releasing both the stream and transport/lease references
        // without waiting on the silent peer.
        drop(reader);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&token) > 1 {
            assert!(
                Instant::now() < deadline,
                "reader thread did not exit and release resources"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stream_dropped.load(Ordering::SeqCst));
    }
}
