//! The agent side of a dictation: a private connection that owns one
//! capture, plus plain calls (warm up, unload, status).
//!
//! Text never travels in argv or the global event bus: it arrives on the
//! connection that started the dictation (design §3.2).

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use broscribe_core::dictation::DictationId;
use broscribe_ipc::dictation::{DictationEvent, DictationStart, DictationStarted};
use broscribe_ipc::{Call, IpcError};
use broscribe_platform_native::ipc::{
    ANSWER_TIMEOUT, CancelToken, Client, DEFAULT_TIMEOUT, Endpoint,
};
use futures::channel::mpsc;
use serde_json::Value;

use crate::daemon::{AGENT_UNREACHABLE, Transport as _, agent_call_error, agent_unreachable};

/// What a dictation connection reports, in order. `Closed` is last.
#[derive(Debug)]
pub enum LinkEvent {
    Started(DictationId),
    Dictation(DictationEvent),
    /// The agent took a translation target the app sent.
    TranslateAccepted(Option<String>),
    /// The agent refused a translation target (too late, or a meeting is
    /// taking the microphone); the dictation keeps the previous one.
    TranslateRejected(Option<String>),
    Closed(Option<IpcError>),
}

/// What the app asks of a running dictation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkCommand {
    Finish { check_speech: bool },
    Cancel,
    Translate(Option<String>),
    TargetDecision { attempt: u64, allowed: bool },
}

/// One dictation's channels. Dropping `commands` cancels the dictation.
pub struct LinkSession {
    pub events: mpsc::UnboundedReceiver<LinkEvent>,
    pub commands: LinkCommands,
}

/// A temporary start or a grant may already be inside the transport when
/// the user cancels. Interrupt that call as well as notifying the queue.
pub struct LinkCommands {
    tx: mpsc::UnboundedSender<LinkCommand>,
    cancel: CancelToken,
}

impl LinkCommands {
    fn channel() -> (Self, mpsc::UnboundedReceiver<LinkCommand>) {
        let (tx, rx) = mpsc::unbounded();
        (
            Self {
                tx,
                cancel: CancelToken::new(),
            },
            rx,
        )
    }

    pub fn send(&self, command: LinkCommand) {
        if command == LinkCommand::Cancel {
            self.cancel.cancel();
        }
        let _ = self.tx.unbounded_send(command);
    }
}

impl Drop for LinkCommands {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub trait DictationLink: Send + Sync {
    /// Opens a connection and starts capture without blocking the caller.
    fn start(&self, params: DictationStart, temporary: bool) -> LinkSession;
    /// One call that does not carry dictation text. Blocking.
    fn call(&self, call: Call) -> Result<Value, IpcError>;
}

/// The profile's BroScribe Agent over its local socket.
pub struct SocketLink {
    endpoint: Endpoint,
    transport: crate::daemon::SocketTransport,
}

impl SocketLink {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            endpoint: Endpoint::new(&data_dir),
            transport: crate::daemon::SocketTransport::new(data_dir),
        }
    }
}

fn connect(endpoint: &Endpoint) -> Result<Client, IpcError> {
    let mut client = Client::connect_daemon(endpoint, DEFAULT_TIMEOUT)
        .map_err(|e| IpcError::new(AGENT_UNREACHABLE, e.to_string()))?
        .ok_or_else(agent_unreachable)?;
    crate::daemon::require_operational_agent(&mut client)?;
    Ok(client)
}

pub(crate) fn is_terminal(event: &DictationEvent) -> bool {
    matches!(
        event,
        DictationEvent::Completed { .. }
            | DictationEvent::TemporaryResult { .. }
            | DictationEvent::Failed { .. }
            | DictationEvent::Cancelled { .. }
            | DictationEvent::Preempted { .. }
    )
}

/// What waiting on the connection gave.
#[derive(Debug)]
enum Next {
    Event(DictationEvent),
    /// Nothing before the deadline.
    Idle,
}

/// The connection one dictation runs over: the agent's socket, or a script
/// in tests.
trait Connection {
    fn call(&mut self, call: Call, cancel: Option<&CancelToken>) -> Result<Value, IpcError>;
    /// The next dictation event before `deadline`, buffered ones first.
    fn next(&mut self, deadline: Instant) -> Result<Next, IpcError>;
}

impl Connection for Client {
    fn call(&mut self, call: Call, cancel: Option<&CancelToken>) -> Result<Value, IpcError> {
        self.call_with_cancel(call, cancel)
            .map_err(agent_call_error)
    }

    fn next(&mut self, deadline: Instant) -> Result<Next, IpcError> {
        match self.next_dictation_before(deadline) {
            Ok(Some(event)) => Ok(Next::Event(event)),
            Ok(None) => Err(agent_unreachable()),
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                Ok(Next::Idle)
            }
            Err(error) => Err(IpcError::new(AGENT_UNREACHABLE, error.to_string())),
        }
    }
}

/// The agent refuses Finish and Cancel with `dictation_not_owned` once the
/// dictation has ended. The queued result may arrive before or after
/// that refusal. All intervening events share a single deadline.
fn drain_terminal(
    connection: &mut impl Connection,
    events: &mpsc::UnboundedSender<LinkEvent>,
    wait: Duration,
) -> Result<bool, IpcError> {
    let deadline = Instant::now() + wait;
    loop {
        match connection.next(deadline)? {
            Next::Event(event) => {
                let last = is_terminal(&event);
                let _ = events.unbounded_send(LinkEvent::Dictation(event));
                if last {
                    return Ok(true);
                }
            }
            Next::Idle => return Ok(false),
        }
    }
}

/// How long a refused Finish or Cancel waits for the terminal event that
/// raced it (it is normally already buffered).
const DRAIN_WAIT: Duration = Duration::from_millis(200);

/// Collect pending commands in order, unless cancellation or abandonment
/// has already won. Recheck at the handoff even for buffered decisions.
fn buffer_until_cancel(
    commands: &mut mpsc::UnboundedReceiver<LinkCommand>,
    pending: &mut VecDeque<LinkCommand>,
) -> bool {
    loop {
        match commands.try_recv() {
            Ok(LinkCommand::Cancel) => return true,
            Ok(command) => pending.push_back(command),
            Err(error) if error.is_closed() => return true,
            Err(_) => return false,
        }
    }
}

/// The worker is waiting for the UI, so wake this connection thread on a
/// command instead of sleeping in a socket read. Bound the wait in case
/// the agent preempts the session before the UI can answer.
fn wait_for_command(
    commands: &mut mpsc::UnboundedReceiver<LinkCommand>,
    pending: &mut VecDeque<LinkCommand>,
) {
    use futures::StreamExt as _;
    use std::task::{Context, Poll, Wake, Waker};

    struct WakeLink(std::thread::Thread);
    impl Wake for WakeLink {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(std::sync::Arc::new(WakeLink(std::thread::current())));
    match commands.poll_next_unpin(&mut Context::from_waker(&waker)) {
        Poll::Ready(Some(command)) => pending.push_back(command),
        Poll::Ready(None) => pending.push_back(LinkCommand::Cancel),
        Poll::Pending => std::thread::park_timeout(Duration::from_millis(100)),
    }
}

fn run(
    endpoint: &Endpoint,
    params: DictationStart,
    temporary: bool,
    cancel: &CancelToken,
    events: &mpsc::UnboundedSender<LinkEvent>,
    commands: &mut mpsc::UnboundedReceiver<LinkCommand>,
) -> Result<(), IpcError> {
    let mut pending = VecDeque::new();
    if buffer_until_cancel(commands, &mut pending) {
        return Ok(());
    }
    let mut client = connect(endpoint)?;
    drive_with_pending(
        &mut client,
        params,
        temporary,
        cancel,
        events,
        commands,
        pending,
    )
}

#[cfg(test)]
fn drive(
    connection: &mut impl Connection,
    params: DictationStart,
    events: &mpsc::UnboundedSender<LinkEvent>,
    commands: &mut mpsc::UnboundedReceiver<LinkCommand>,
) -> Result<(), IpcError> {
    drive_with_pending(
        connection,
        params,
        false,
        &CancelToken::new(),
        events,
        commands,
        VecDeque::new(),
    )
}

fn drive_with_pending(
    connection: &mut impl Connection,
    params: DictationStart,
    temporary: bool,
    cancel: &CancelToken,
    events: &mpsc::UnboundedSender<LinkEvent>,
    commands: &mut mpsc::UnboundedReceiver<LinkCommand>,
    mut pending: VecDeque<LinkCommand>,
) -> Result<(), IpcError> {
    if buffer_until_cancel(commands, &mut pending) {
        return Ok(());
    }
    // An older agent could ignore an added parameter. Never downgrade.
    let start = Call::DictationStartGuarded { params, temporary };
    let started: DictationStarted = connection
        .call(start, temporary.then_some(cancel))
        .and_then(|value| {
            serde_json::from_value(value)
                .map_err(|e| IpcError::new(IpcError::PROTOCOL, e.to_string()))
        })?;
    let id = started.dictation_id;
    let _ = events.unbounded_send(LinkEvent::Started(id.clone()));
    // A regular dictation may still have reached Recent before Cancel.
    let mut cancelled = false;
    loop {
        while !cancelled {
            let command = if let Some(command) = pending.pop_front() {
                command
            } else {
                match commands.try_recv() {
                    Ok(command) => command,
                    // The app let go of the dictation: closing cancels it.
                    Err(error) if error.is_closed() => LinkCommand::Cancel,
                    Err(_) => break,
                }
            };
            // A positive answer may have waited in either queue while the
            // user pressed Escape or dropped the session. Do not forward
            // that answer ahead of an already known cancellation.
            let command = if matches!(command, LinkCommand::TargetDecision { allowed: true, .. })
                && (events.is_closed()
                    || pending.contains(&LinkCommand::Cancel)
                    || buffer_until_cancel(commands, &mut pending))
            {
                LinkCommand::Cancel
            } else {
                command
            };
            let call = match &command {
                LinkCommand::Finish { check_speech } => Call::DictationFinish {
                    dictation_id: id.clone(),
                    check_speech: *check_speech,
                },
                LinkCommand::Cancel => Call::DictationCancel {
                    dictation_id: id.clone(),
                },
                LinkCommand::TargetDecision { attempt, allowed } => Call::DictationTargetDecision {
                    dictation_id: id.clone(),
                    attempt: *attempt,
                    allowed: *allowed,
                },
                LinkCommand::Translate(translate_to) => Call::DictationSetTranslate {
                    dictation_id: id.clone(),
                    translate_to: translate_to.clone(),
                },
            };
            let grant = matches!(command, LinkCommand::TargetDecision { allowed: true, .. });
            match (command, connection.call(call, grant.then_some(cancel))) {
                // A transport failure may leave a partial line. Drop the
                // private connection without appending another command.
                (LinkCommand::TargetDecision { .. }, Err(error))
                    if error.code == AGENT_UNREACHABLE =>
                {
                    return Err(error);
                }
                // A late answer may race recovery or meeting preemption.
                // Drain the owner's terminal event in either case.
                (LinkCommand::TargetDecision { .. }, _) => {}
                (LinkCommand::Translate(target), Ok(_)) => {
                    let _ = events.unbounded_send(LinkEvent::TranslateAccepted(target));
                }
                // A retarget that comes too late keeps the first target.
                (LinkCommand::Translate(target), Err(_)) => {
                    let _ = events.unbounded_send(LinkEvent::TranslateRejected(target));
                }
                // Discard temporary text even if the agent finished first.
                (LinkCommand::Cancel, reply) if temporary => return reply.map(|_| ()),
                (LinkCommand::Cancel, Ok(_)) => cancelled = true,
                (LinkCommand::Finish { .. }, Ok(_)) => {}
                (LinkCommand::Finish { .. } | LinkCommand::Cancel, Err(error)) => {
                    let wait = match error.code.as_str() {
                        "dictation_not_owned" if temporary => ANSWER_TIMEOUT,
                        "dictation_not_owned" => DRAIN_WAIT,
                        AGENT_UNREACHABLE if temporary => Duration::from_millis(100),
                        _ => return Err(error),
                    };
                    return if drain_terminal(connection, events, wait)? {
                        Ok(())
                    } else {
                        Err(error)
                    };
                }
            }
        }
        match connection.next(Instant::now() + Duration::from_millis(100))? {
            Next::Event(event) => {
                let last = is_terminal(&event);
                let check = matches!(event, DictationEvent::CheckTarget { .. });
                let _ = events.unbounded_send(LinkEvent::Dictation(event));
                if last {
                    return Ok(());
                }
                if check && !cancelled {
                    wait_for_command(commands, &mut pending);
                }
            }
            Next::Idle => {}
        }
    }
}

impl DictationLink for SocketLink {
    fn start(&self, params: DictationStart, temporary: bool) -> LinkSession {
        let (events, events_rx) = mpsc::unbounded();
        let (commands_tx, mut commands) = LinkCommands::channel();
        let cancel = commands_tx.cancel.clone();
        let endpoint = self.endpoint.clone();
        std::thread::spawn(move || {
            let result = run(
                &endpoint,
                params,
                temporary,
                &cancel,
                &events,
                &mut commands,
            );
            let _ = events.unbounded_send(LinkEvent::Closed(result.err()));
        });
        LinkSession {
            events: events_rx,
            commands: commands_tx,
        }
    }

    fn call(&self, call: Call) -> Result<Value, IpcError> {
        if call.is_connection_dictation() {
            connect(&self.endpoint)?
                .call(call)
                .map_err(agent_call_error)
        } else {
            self.transport.call(call)
        }
    }
}

/// A scripted agent for tests: each start hands its channels to the test.
#[cfg(test)]
#[derive(Default)]
pub struct FakeLink {
    pub starts: std::sync::Mutex<Vec<DictationStart>>,
    pub temporary: std::sync::atomic::AtomicBool,
    pub sessions: std::sync::Mutex<
        Vec<(
            mpsc::UnboundedSender<LinkEvent>,
            mpsc::UnboundedReceiver<LinkCommand>,
        )>,
    >,
    pub calls: std::sync::Mutex<Vec<Call>>,
}

#[cfg(test)]
impl FakeLink {
    /// The latest session's event sender, and the commands it received.
    pub fn session(&self) -> (mpsc::UnboundedSender<LinkEvent>, Vec<LinkCommand>) {
        let mut sessions = self.sessions.lock().unwrap();
        let (events, commands) = sessions.last_mut().expect("a dictation started");
        let mut received = Vec::new();
        while let Ok(command) = commands.try_recv() {
            received.push(command);
        }
        (events.clone(), received)
    }
}

#[cfg(test)]
impl DictationLink for FakeLink {
    fn start(&self, params: DictationStart, temporary: bool) -> LinkSession {
        self.temporary
            .store(temporary, std::sync::atomic::Ordering::Relaxed);
        self.starts.lock().unwrap().push(params);
        let (events, events_rx) = mpsc::unbounded();
        let (commands, commands_rx) = LinkCommands::channel();
        self.sessions.lock().unwrap().push((events, commands_rx));
        LinkSession {
            events: events_rx,
            commands,
        }
    }

    fn call(&self, call: Call) -> Result<Value, IpcError> {
        self.calls.lock().unwrap().push(call);
        Ok(serde_json::json!({}))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// A scripted agent connection: replies in call order, then events.
    #[derive(Default)]
    struct Script {
        replies: VecDeque<Result<Value, IpcError>>,
        events: VecDeque<DictationEvent>,
        calls: Vec<&'static str>,
        /// Optional hook run right after `dictation.start_guarded` replies.
        on_start: Option<Box<dyn FnOnce()>>,
    }

    impl Connection for Script {
        fn call(&mut self, call: Call, cancel: Option<&CancelToken>) -> Result<Value, IpcError> {
            assert_eq!(
                cancel.is_some(),
                matches!(
                    call,
                    Call::DictationStartGuarded {
                        temporary: true,
                        ..
                    } | Call::DictationTargetDecision { allowed: true, .. }
                )
            );
            let method = call.method();
            self.calls.push(method);
            let reply = self.replies.pop_front().expect("a scripted reply");
            if method == "dictation.start_guarded"
                && reply.is_ok()
                && let Some(on_start) = self.on_start.take()
            {
                on_start();
            }
            reply
        }

        fn next(&mut self, _: Instant) -> Result<Next, IpcError> {
            Ok(self.events.pop_front().map_or(Next::Idle, Next::Event))
        }
    }

    fn started(id: &DictationId) -> Result<Value, IpcError> {
        Ok(serde_json::json!({ "dictation_id": id }))
    }

    fn drain(events: &mut mpsc::UnboundedReceiver<LinkEvent>) -> Vec<LinkEvent> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            out.push(event);
        }
        out
    }

    #[test]
    fn temporary_capture_never_falls_back_to_recording_history() {
        let mut script = Script {
            replies: VecDeque::from([Err(IpcError::new(IpcError::INVALID_REQUEST, "old agent"))]),
            ..Script::default()
        };
        let (events, _received) = mpsc::unbounded();
        let (commands, mut queue) = LinkCommands::channel();
        let cancel = commands.cancel.clone();
        let error = drive_with_pending(
            &mut script,
            DictationStart::default(),
            true,
            &cancel,
            &events,
            &mut queue,
            VecDeque::new(),
        )
        .unwrap_err();
        assert_eq!(error.code, IpcError::INVALID_REQUEST);
        assert_eq!(script.calls, ["dictation.start_guarded"]);
        drop(commands);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn a_refused_finish_forwards_the_end_the_agent_already_buffered() {
        let id = DictationId::generate();
        let mut script = Script {
            replies: VecDeque::from([
                started(&id),
                Err(IpcError::new("dictation_not_owned", "the dictation ended")),
            ]),
            events: VecDeque::from([DictationEvent::Cancelled {
                dictation_id: id.clone(),
            }]),
            ..Script::default()
        };
        let (events, mut received) = mpsc::unbounded();
        let (commands, mut queue) = mpsc::unbounded();
        commands
            .unbounded_send(LinkCommand::Finish {
                check_speech: false,
            })
            .unwrap();
        drive(&mut script, DictationStart::default(), &events, &mut queue)
            .expect("the buffered end settles the dictation");
        assert_eq!(
            script.calls,
            ["dictation.start_guarded", "dictation.finish"]
        );
        let received = drain(&mut received);
        assert!(matches!(received[0], LinkEvent::Started(_)));
        assert!(matches!(
            received[1],
            LinkEvent::Dictation(DictationEvent::Cancelled { .. })
        ));
        assert_eq!(received.len(), 2);

        // Without a buffered end, the refusal is the error.
        let (commands, mut queue) = mpsc::unbounded();
        let mut script = Script {
            replies: VecDeque::from([
                started(&id),
                Err(IpcError::new("dictation_not_owned", "the dictation ended")),
            ]),
            on_start: Some(Box::new(move || {
                commands.unbounded_send(LinkCommand::Cancel).unwrap();
            })),
            ..Script::default()
        };
        let error = drive(&mut script, DictationStart::default(), &events, &mut queue)
            .expect_err("nothing explains the refusal");
        assert_eq!(error.code, "dictation_not_owned");
    }

    #[test]
    fn cancel_or_drop_before_start_never_calls_dictation_start() {
        let (events, mut received) = mpsc::unbounded();

        let (commands, mut queue) = mpsc::unbounded();
        commands.unbounded_send(LinkCommand::Cancel).unwrap();
        let mut script = Script::default();
        drive(&mut script, DictationStart::default(), &events, &mut queue).unwrap();
        assert!(script.calls.is_empty());
        assert!(drain(&mut received).is_empty());

        let (commands, mut queue) = mpsc::unbounded();
        drop(commands);
        let mut script = Script::default();
        drive(&mut script, DictationStart::default(), &events, &mut queue).unwrap();
        assert!(script.calls.is_empty());
        assert!(drain(&mut received).is_empty());
    }

    #[test]
    fn cancelling_or_abandoning_a_buffered_grant_forwards_only_cancel_and_the_terminal_event() {
        for cancel in [true, false] {
            let id = DictationId::generate();
            let (events, mut received) = mpsc::unbounded();
            let (commands, mut queue) = mpsc::unbounded();
            let mut script = Script {
                replies: VecDeque::from([started(&id), Ok(serde_json::json!({}))]),
                events: VecDeque::from([DictationEvent::Cancelled { dictation_id: id }]),
                on_start: Some(Box::new(move || {
                    if cancel {
                        commands.unbounded_send(LinkCommand::Cancel).unwrap();
                    }
                })),
                ..Script::default()
            };
            let pending = VecDeque::from([LinkCommand::TargetDecision {
                attempt: 2,
                allowed: true,
            }]);
            drive_with_pending(
                &mut script,
                DictationStart::default(),
                false,
                &CancelToken::new(),
                &events,
                &mut queue,
                pending,
            )
            .unwrap();
            assert_eq!(
                script.calls,
                ["dictation.start_guarded", "dictation.cancel"]
            );
            assert!(matches!(
                drain(&mut received).last(),
                Some(LinkEvent::Dictation(DictationEvent::Cancelled { .. }))
            ));
        }
    }

    #[test]
    fn translation_answers_reach_the_app_and_letting_go_cancels() {
        let id = DictationId::generate();
        let (events, mut received) = mpsc::unbounded();
        let (commands, mut queue) = mpsc::unbounded();
        let mut script = Script {
            replies: VecDeque::from([
                started(&id),
                Ok(serde_json::json!({})),
                Err(IpcError::new("dictation_processing", "too late")),
                Ok(serde_json::json!({})),
            ]),
            events: VecDeque::from([DictationEvent::Cancelled {
                dictation_id: id.clone(),
            }]),
            on_start: Some(Box::new(move || {
                commands
                    .unbounded_send(LinkCommand::Translate(Some("fr".into())))
                    .unwrap();
                commands
                    .unbounded_send(LinkCommand::Translate(Some("de".into())))
                    .unwrap();
                drop(commands);
            })),
            ..Script::default()
        };
        drive(&mut script, DictationStart::default(), &events, &mut queue).unwrap();
        assert_eq!(
            script.calls,
            [
                "dictation.start_guarded",
                "dictation.translate",
                "dictation.translate",
                "dictation.cancel"
            ]
        );
        let received = drain(&mut received);
        assert!(matches!(&received[1], LinkEvent::TranslateAccepted(Some(t)) if t == "fr"));
        assert!(matches!(&received[2], LinkEvent::TranslateRejected(Some(t)) if t == "de"));
        assert!(matches!(
            received[3],
            LinkEvent::Dictation(DictationEvent::Cancelled { .. })
        ));
    }
}
