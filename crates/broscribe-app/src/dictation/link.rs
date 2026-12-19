//! The agent side of a dictation: a private connection that owns one
//! capture, plus plain calls (warm up, unload, status).
//!
//! Text never travels in argv or the global event bus: it arrives on the
//! connection that started the dictation (design §3.2).

use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use broscribe_core::dictation::DictationId;
use broscribe_ipc::dictation::{DictationEvent, DictationStart, DictationStarted};
use broscribe_ipc::{Call, IpcError};
use broscribe_platform_native::ipc::{Client, DEFAULT_TIMEOUT, Endpoint};
use futures::channel::mpsc;
use serde_json::Value;

use crate::daemon::{AGENT_UNREACHABLE, Transport as _, agent_call_error, agent_unreachable};

/// What a dictation connection reports, in order. `Closed` is last.
#[derive(Debug)]
pub enum LinkEvent {
    Started(DictationId),
    Dictation(DictationEvent),
    Closed(Option<IpcError>),
}

/// What the app asks of a running dictation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkCommand {
    Finish,
    Cancel,
    Translate(Option<String>),
}

/// One dictation's channels. Dropping `commands` cancels the dictation.
pub struct LinkSession {
    pub events: mpsc::UnboundedReceiver<LinkEvent>,
    pub commands: mpsc::UnboundedSender<LinkCommand>,
}

pub trait DictationLink: Send + Sync {
    /// Opens a connection and starts capture without blocking the caller.
    fn start(&self, params: DictationStart) -> LinkSession;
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

fn is_terminal(event: &DictationEvent) -> bool {
    matches!(
        event,
        DictationEvent::Completed { .. }
            | DictationEvent::Failed { .. }
            | DictationEvent::Cancelled { .. }
            | DictationEvent::Preempted { .. }
    )
}

fn run(
    endpoint: &Endpoint,
    params: DictationStart,
    events: &mpsc::UnboundedSender<LinkEvent>,
    commands: &mut mpsc::UnboundedReceiver<LinkCommand>,
) -> Result<(), IpcError> {
    let mut client = connect(endpoint)?;
    let started: DictationStarted = client
        .call(Call::DictationStart(params))
        .map_err(agent_call_error)
        .and_then(|value| {
            serde_json::from_value(value)
                .map_err(|e| IpcError::new(IpcError::PROTOCOL, e.to_string()))
        })?;
    let id = started.dictation_id;
    let _ = events.unbounded_send(LinkEvent::Started(id.clone()));
    loop {
        loop {
            let command = match commands.try_recv() {
                Ok(command) => command,
                // The app let go of the dictation: closing cancels it.
                Err(error) if error.is_closed() => {
                    let _ = client.call(Call::DictationCancel { dictation_id: id });
                    return Ok(());
                }
                Err(_) => break,
            };
            let call = match command {
                LinkCommand::Finish => Call::DictationFinish {
                    dictation_id: id.clone(),
                },
                LinkCommand::Cancel => Call::DictationCancel {
                    dictation_id: id.clone(),
                },
                LinkCommand::Translate(translate_to) => Call::DictationSetTranslate {
                    dictation_id: id.clone(),
                    translate_to,
                },
            };
            let retarget = matches!(call, Call::DictationSetTranslate { .. });
            if let Err(error) = client.call(call)
                && !retarget
            {
                // A retarget that comes too late keeps the first target.
                return Err(agent_call_error(error));
            }
        }
        match client.next_dictation_before(Instant::now() + Duration::from_millis(100)) {
            Ok(Some(event)) => {
                let last = is_terminal(&event);
                let _ = events.unbounded_send(LinkEvent::Dictation(event));
                if last {
                    return Ok(());
                }
            }
            Ok(None) => return Err(agent_unreachable()),
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {}
            Err(error) => return Err(IpcError::new(AGENT_UNREACHABLE, error.to_string())),
        }
    }
}

impl DictationLink for SocketLink {
    fn start(&self, params: DictationStart) -> LinkSession {
        let (events, events_rx) = mpsc::unbounded();
        let (commands_tx, mut commands) = mpsc::unbounded();
        let endpoint = self.endpoint.clone();
        std::thread::spawn(move || {
            let result = run(&endpoint, params, &events, &mut commands);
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
    fn start(&self, params: DictationStart) -> LinkSession {
        self.starts.lock().unwrap().push(params);
        let (events, events_rx) = mpsc::unbounded();
        let (commands, commands_rx) = mpsc::unbounded();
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
