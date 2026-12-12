//! Same-user, bounded-event local IPC server over the portable transport
//! (`broscribe_platform_native::ipc`: a private Unix socket or a current-user
//! named pipe; peers of another user never reach a connection). A slow
//! connection never owns the capture path or another subscriber's queue.
use crate::Daemon;
use broscribe_ipc::{AgentBuild, AgentPing, Call, IpcError, Request, Response};
use broscribe_platform_native::{
    NativePlatform,
    ipc::{self, Connection, ConnectionReader, ConnectionWriter, Listener},
};
use std::io;

/// Synchronous process owner: no effect-bearing value escapes admission, and
/// Tokio's blocking tasks finish before the shared mode lease is released.
pub fn run_admitted<F, Fut>(data_dir: &std::path::Path, run: F) -> broscribe_core::Result<()>
where
    F: FnOnce(std::sync::Arc<broscribe_core::maintenance::ModeLease>) -> Fut,
    Fut: Future<Output = broscribe_core::Result<()>>,
{
    let lease = std::sync::Arc::new(broscribe_core::maintenance::ModeLease::acquire_with_claims(
        data_dir,
        broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
        Some(&NativePlatform::paths().profile_claims()),
    )?);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run(std::sync::Arc::clone(&lease)));
    drop(runtime);
    drop(lease);
    result
}

pub async fn serve(daemon: Daemon, mut listener: Listener) -> io::Result<()> {
    daemon.start_background();
    let mut connections = tokio::task::JoinSet::new();
    let termination = termination_signal();
    tokio::pin!(termination);
    loop {
        tokio::select! {
            () = daemon.shared.shutdown.wait() => break,
            () = &mut termination => { daemon.trigger_shutdown(); break; }
            connection = accept_retry(&mut listener, async |l: &mut Listener| l.accept().await) => {
                let d = daemon.clone();
                connections.spawn(async move { let _ = serve_connection(d, connection).await; });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    daemon.finish().await;
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    drop(listener);
    Ok(())
}

/// The maintenance responder owns no normal daemon, library or subscriptions.
/// Its listener uses the same authentication, framing and accept retry as normal serving.
pub async fn serve_control(mut listener: Listener, build: Option<AgentBuild>) -> io::Result<()> {
    let build = std::sync::Arc::new(build);
    let shutdown = std::sync::Arc::new(crate::shutdown::Shutdown::new());
    let mut connections = tokio::task::JoinSet::new();
    let termination = termination_signal();
    tokio::pin!(termination);
    loop {
        tokio::select! {
            () = shutdown.wait() => break,
            () = &mut termination => break,
            connection = accept_retry(&mut listener, async |l: &mut Listener| l.accept().await) => {
                let shutdown = shutdown.clone();
                let build = build.clone();
                connections.spawn(async move {
                    let _ = serve_control_connection(connection, build, shutdown).await;
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    drop(listener);
    Ok(())
}

async fn termination_signal() {
    if ipc::termination().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Invalid requests that carry an ID receive the same protocol error in both modes.
fn parse_request(line: &str) -> Result<Request, Option<Response>> {
    Request::parse(line).map_err(|error| {
        error.id.map(|id| Response {
            id,
            outcome: Err(error.error),
        })
    })
}

async fn serve_control_connection(
    connection: Connection,
    build: std::sync::Arc<Option<AgentBuild>>,
    shutdown: std::sync::Arc<crate::shutdown::Shutdown>,
) -> io::Result<()> {
    let (mut read, mut write) = connection.into_split();
    while let Some(line) = read.read_line().await? {
        let request = match parse_request(&line) {
            Ok(request) => request,
            Err(response) => {
                if let Some(response) = response {
                    write
                        .write_line(response.to_line().map_err(io::Error::other)?)
                        .await?;
                }
                continue;
            }
        };
        let stopping = matches!(request.call, Call::Shutdown);
        let outcome = match request.call {
            Call::Ping => serde_json::to_value(AgentPing::maintenance(build.as_ref().as_ref()))
                .map_err(|error| IpcError::new("internal", error.to_string())),
            Call::Shutdown => Ok(serde_json::json!({ "stopping": true })),
            // The shared mode lease already fences capture and jobs for
            // this responder. Acknowledge the stop hold without an install fence.
            Call::ShutdownAcquire if !shutdown.is_triggered() => {
                Ok(serde_json::json!({ "held": true }))
            }
            _ => Err(IpcError::new(
                broscribe_core::maintenance::ERROR_CODE,
                "BroScribe Agent is in maintenance; stop clients and disable maintenance before relaunching",
            )),
        };
        let response = Response {
            id: request.id,
            outcome,
        };
        write
            .write_line(response.to_line().map_err(io::Error::other)?)
            .await?;
        if stopping {
            shutdown.trigger();
            return Ok(());
        }
    }
    Ok(())
}

/// Listener errors (transient, or descriptor exhaustion) must never
/// terminate capture or the helper: logged and retried, pausing briefly
/// when the system is out of descriptors or handles.
async fn accept_retry<S, T>(
    state: &mut S,
    mut accept: impl AsyncFnMut(&mut S) -> io::Result<T>,
) -> T {
    loop {
        match accept(state).await {
            Ok(connection) => return connection,
            Err(error) => {
                tracing::warn!(%error, "accepting daemon connection");
                if ipc::is_resource_exhaustion(&error) {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }
}

const REQUEST_CHANNEL_CAPACITY: usize = 16;
const MAX_BUFFERED_REQUESTS: usize = 64;

/// One connection: its requests are answered on its own [`ClientConnection`],
/// so an install admission it acquired and did not confirm ends when it
/// closes (read end, error or abort drop the connection handle).
pub(crate) async fn serve_connection(daemon: Daemon, connection: Connection) -> io::Result<()> {
    let (read, write) = connection.into_split();
    let mut client = daemon.connect();
    let events = client.take_dictation_events();
    let (send, recv) = tokio::sync::mpsc::channel(REQUEST_CHANNEL_CAPACITY);
    let requests = serve_requests(&daemon, &client, write, recv, events);
    tokio::pin!(requests);
    tokio::select! {
        biased;
        result = read_requests(read, send) => {
            client.disconnect().await;
            // Finish an admitted RPC so its outcome remains available for
            // reconciliation, even when the peer no longer needs the answer.
            let _ = requests.await;
            result
        }
        result = &mut requests => {
            client.disconnect().await;
            result
        }
    }
}

async fn read_requests(
    mut read: ConnectionReader,
    send: tokio::sync::mpsc::Sender<String>,
) -> io::Result<()> {
    let mut pending = std::collections::VecDeque::new();
    loop {
        if pending.is_empty() {
            let Some(line) = read.read_line().await? else {
                return Ok(());
            };
            match send.try_send(line) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(line)) => pending.push_back(line),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return Ok(()),
            }
            continue;
        }
        tokio::select! {
            biased;
            permit = send.reserve() => {
                let Ok(permit) = permit else { return Ok(()) };
                permit.send(pending.pop_front().expect("pending request"));
            }
            next = read.read_line() => match next? {
                Some(line) => {
                    if pending.len() >= MAX_BUFFERED_REQUESTS {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many pipelined requests",
                        ));
                    }
                    pending.push_back(line);
                }
                None => return Ok(()),
            }
        }
    }
}

async fn serve_requests(
    daemon: &Daemon,
    client: &crate::daemon::ClientConnection,
    mut write: ConnectionWriter,
    mut read: tokio::sync::mpsc::Receiver<String>,
    mut events: tokio::sync::mpsc::Receiver<broscribe_ipc::dictation::DictationEvent>,
) -> io::Result<()> {
    while !client.is_closed() {
        let line = tokio::select! {
            biased;
            line = read.recv() => line,
            Some(event) = events.recv() => {
                let line = event.to_line().map_err(io::Error::other)?;
                tokio::time::timeout(std::time::Duration::from_secs(2), write.write_line(line))
                    .await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dictation event writer stalled"))??;
                continue;
            }
        };
        let Some(line) = line else { return Ok(()) };
        let request = match parse_request(&line) {
            Ok(request) => request,
            Err(response) => {
                if let Some(response) = response {
                    write
                        .write_line(response.to_line().map_err(io::Error::other)?)
                        .await?;
                }
                continue;
            }
        };
        let subscribe = matches!(request.call, Call::Subscribe);
        let response = client.handle(request).await;
        if client.is_closed() {
            return Ok(());
        }
        let subscriber = (subscribe && response.outcome.is_ok()).then(|| daemon.subscribe());
        write
            .write_line(response.to_line().map_err(io::Error::other)?)
            .await?;
        if let Some(mut sub) = subscriber {
            for event in daemon.subscription_snapshot() {
                write
                    .write_line(event.to_line().map_err(io::Error::other)?)
                    .await?;
            }
            while let Some(published) = tokio::select! {
                published = sub.next_published() => published,
                // A subscription is output-only. EOF wakes it even while idle.
                _ = read.recv() => return Ok(()),
            } {
                let framed = published.framed_line().map_err(io::Error::other)?;
                write.write_framed_line(framed.as_bytes()).await?;
                // Events were dropped: the authoritative state, prompts and
                // the current reader incarnation follow at once, so the
                // client never keeps acting on what it missed.
                for event in daemon.resync_after(published.event()) {
                    write
                        .write_line(event.to_line().map_err(io::Error::other)?)
                        .await?;
                }
            }
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn pipelined_requests_drain_in_order_past_queue_capacity() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let temp = tempfile::tempdir().unwrap();
        let daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let mut listener = Listener::bind(temp.path()).unwrap();
        let socket = listener.endpoint().socket_location().unwrap().path.clone();
        let server = tokio::spawn(async move {
            serve_connection(daemon, listener.accept().await.unwrap())
                .await
                .unwrap();
        });
        let mut peer = UnixStream::connect(socket).await.unwrap();
        let requests: Vec<_> = (0..32).map(|_| Request::new(Call::Ping)).collect();
        let mut batch = String::new();
        for request in &requests {
            batch.push_str(&request.to_line().unwrap());
            batch.push('\n');
        }
        peer.write_all(batch.as_bytes()).await.unwrap();

        let mut replies = BufReader::new(peer).lines();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for request in requests {
                let line = replies
                    .next_line()
                    .await
                    .unwrap()
                    .expect("pipelined response");
                let broscribe_ipc::ServerMessage::Response(response) =
                    broscribe_ipc::ServerMessage::parse(&line).unwrap()
                else {
                    panic!("expected a pipelined response");
                };
                assert_eq!(response.id, request.id);
                assert!(response.outcome.is_ok());
            }
        })
        .await
        .unwrap();
        drop(replies);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn idle_subscriber_disconnect_releases_connection() {
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let snapshot_len = daemon.subscription_snapshot().len();
        let endpoint = ipc::Endpoint::new(temp.path());
        let mut listener = Listener::bind(temp.path()).unwrap();
        let server_daemon = daemon.clone();
        let mut server = tokio::spawn(async move {
            serve_connection(server_daemon, listener.accept().await.unwrap()).await
        });
        tokio::task::spawn_blocking(move || {
            let client = ipc::Client::connect_daemon(&endpoint, Duration::from_secs(5))
                .unwrap()
                .unwrap();
            let mut subscription = client.subscribe().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            for _ in 0..snapshot_len {
                assert!(subscription.next_event_before(deadline).unwrap().is_some());
            }
        })
        .await
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), &mut server).await;
        if result.is_err() {
            server.abort();
        }
        result
            .expect("idle subscription stayed open")
            .unwrap()
            .unwrap();
        assert_eq!(daemon.shared.bus.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn maintenance_responder_acknowledges_a_stop_hold() {
        let temp = tempfile::tempdir().unwrap();
        let mut listener = Listener::bind(temp.path()).unwrap();
        let endpoint = ipc::Endpoint::new(temp.path());
        let shutdown = std::sync::Arc::new(crate::shutdown::Shutdown::new());
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            let connection = listener.accept().await.unwrap();
            serve_control_connection(connection, std::sync::Arc::new(None), server_shutdown)
                .await
                .unwrap();
        });
        tokio::task::spawn_blocking(move || {
            let mut client =
                ipc::Client::connect_daemon(&endpoint, std::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
            let answer = client.call(Call::ShutdownAcquire).unwrap();
            assert_eq!(answer, serde_json::json!({ "held": true }));
            assert!(
                matches!(client.call(Call::Status), Err(ipc::CallError::Remote(error))
                if error.code == broscribe_core::maintenance::ERROR_CODE)
            );
        })
        .await
        .unwrap();
        server.await.unwrap();
        assert!(!shutdown.is_triggered());
    }

    #[tokio::test]
    async fn maintenance_refuses_all_dictation_methods() {
        let temp = tempfile::tempdir().unwrap();
        let mut listener = Listener::bind(temp.path()).unwrap();
        let endpoint = ipc::Endpoint::new(temp.path());
        let server = tokio::spawn(async move {
            serve_control_connection(
                listener.accept().await.unwrap(),
                std::sync::Arc::new(None),
                std::sync::Arc::new(crate::shutdown::Shutdown::new()),
            )
            .await
            .unwrap();
        });
        tokio::task::spawn_blocking(move || {
            let mut client =
                ipc::Client::connect_daemon(&endpoint, std::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
            let id = broscribe_core::dictation::DictationId::generate();
            let calls = [
                Call::DictationStart(Default::default()),
                Call::DictationFinish {
                    dictation_id: id.clone(),
                },
                Call::DictationCancel {
                    dictation_id: id.clone(),
                },
                Call::DictationStatus,
                Call::DictationRecentsList { before: None },
                Call::DictationRecentsDelete { id },
                Call::DictationRecentsClear,
                Call::DictationWarmup,
                Call::DictationUnload,
            ];
            for call in calls {
                let method = call.method();
                assert!(
                    matches!(client.call(call), Err(ipc::CallError::Remote(error))
                    if error.code == broscribe_core::maintenance::ERROR_CODE),
                    "{method}"
                );
            }
        })
        .await
        .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn record_accept_retries_listener_errors_until_a_connection() {
        let mut calls = 0;
        let result = accept_retry(&mut calls, async |calls: &mut i32| {
            *calls += 1;
            match *calls {
                1 => Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
                2 => Err(io::Error::from(io::ErrorKind::ConnectionReset)),
                3 => Err(io::Error::other("synthetic listener fault")),
                _ => Ok(7),
            }
        })
        .await;
        assert_eq!(result, 7);
        assert_eq!(calls, 4);
    }
}
