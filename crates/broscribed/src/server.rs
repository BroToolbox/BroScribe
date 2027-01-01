//! Same-user, bounded-event local IPC server over the portable transport
//! (`broscribe_platform_native::ipc`: a private Unix socket or a current-user
//! named pipe; peers of another user never reach a connection). A slow
//! connection never owns the capture path or another subscriber's queue.
use crate::Daemon;
use broscribe_ipc::{AgentBuild, AgentPing, Call, Event, IpcError, Request, Response};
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
    // A single-threaded async reactor drives local IPC + timers on the main
    // thread with zero idle async worker threads; blocking disk, SQLite,
    // capture, and platform work uses Tokio's elastic blocking pool.
    let runtime = tokio::runtime::Builder::new_current_thread()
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
    let mut termination_guard = None;
    loop {
        tokio::select! {
            () = daemon.shared.shutdown.wait() => break,
            guard = &mut termination => {
                termination_guard = Some(guard);
                daemon.trigger_shutdown();
                break;
            }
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
    if let Some(guard) = termination_guard {
        guard.release();
    }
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
    let mut termination_guard = None;
    loop {
        tokio::select! {
            () = shutdown.wait() => break,
            guard = &mut termination => {
                termination_guard = Some(guard);
                break;
            }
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
    if let Some(guard) = termination_guard {
        guard.release();
    }
    Ok(())
}

async fn termination_signal() -> ipc::TerminationGuard {
    match ipc::termination().await {
        Ok(guard) => guard,
        Err(_) => std::future::pending().await,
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
        result = read_requests_from(read, send) => {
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

trait LineReader: Send {
    fn read_line(&mut self)
    -> impl std::future::Future<Output = io::Result<Option<String>>> + Send;
}

impl LineReader for ConnectionReader {
    fn read_line(
        &mut self,
    ) -> impl std::future::Future<Output = io::Result<Option<String>>> + Send {
        ConnectionReader::read_line(self)
    }
}

async fn read_requests_from<R: LineReader>(
    mut read: R,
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
        let watch = matches!(request.call, Call::Watch);
        let subscribe = watch || matches!(request.call, Call::Subscribe);
        let response = client.handle(request).await;
        if client.is_closed() {
            return Ok(());
        }
        let subscriber = (subscribe && response.outcome.is_ok()).then(|| {
            if watch {
                daemon.watch()
            } else {
                daemon.subscribe()
            }
        });
        write
            .write_line(response.to_line().map_err(io::Error::other)?)
            .await?;
        if let Some(mut sub) = subscriber {
            let d = daemon.clone();
            let snapshot = tokio::task::spawn_blocking(move || d.subscription_snapshot())
                .await
                .map_err(io::Error::other)?;
            for event in snapshot {
                write.write_line(event_line(event, watch)?).await?;
            }
            while let Some(published) = tokio::select! {
                published = sub.next_published() => published,
                // A subscription is output-only. EOF wakes it even while idle.
                _ = read.recv() => return Ok(()),
            } {
                if watch && matches!(published.event(), Event::State(_)) {
                    let event = published.event().clone();
                    write.write_line(event_line(event, watch)?).await?;
                } else {
                    let framed = published.framed_line().map_err(io::Error::other)?;
                    write.write_framed_line(framed.as_bytes()).await?;
                }
                // Events were dropped: the authoritative state, prompts and
                // the current reader incarnation follow at once, so the
                // client never keeps acting on what it missed.
                if matches!(published.event(), Event::Lagged { .. }) {
                    let d = daemon.clone();
                    let event = published.event().clone();
                    let resync = tokio::task::spawn_blocking(move || d.resync_after(&event))
                        .await
                        .map_err(io::Error::other)?;
                    for event in resync {
                        write.write_line(event_line(event, watch)?).await?;
                    }
                }
            }
            return Ok(());
        }
    }
    Ok(())
}

/// The line of `event`, for a client that only looks (`watch`) or the app.
fn event_line(event: Event, watch: bool) -> io::Result<String> {
    let event = match event {
        Event::State(state) if watch => Event::State(Box::new(state.without_calendar_title())),
        event => event,
    };
    event.to_line().map_err(io::Error::other)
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
        for watch in [false, true] {
            subscriber_disconnects(watch).await;
        }
    }

    /// A subscriber (or a client that only watches, which never counts as
    /// the app) that leaves while idle is forgotten.
    async fn subscriber_disconnects(watch: bool) {
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let daemon = crate::daemon::tests::fake_recording_daemon(temp.path());
        let snapshot_len = daemon.subscription_snapshot().len();
        let endpoint = ipc::Endpoint::new(temp.path());
        let mut listener = Listener::bind(temp.path()).unwrap();
        let (server_daemon, agent) = (daemon.clone(), daemon.clone());
        let mut server = tokio::spawn(async move {
            serve_connection(server_daemon, listener.accept().await.unwrap()).await
        });
        tokio::task::spawn_blocking(move || {
            let client = ipc::Client::connect_daemon(&endpoint, Duration::from_secs(5))
                .unwrap()
                .unwrap();
            let mut subscription = if watch {
                client.watch().unwrap()
            } else {
                client.subscribe().unwrap()
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            for _ in 0..snapshot_len {
                assert!(subscription.next_event_before(deadline).unwrap().is_some());
            }
            assert_eq!(agent.shared.bus.app_open(), !watch);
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

    /// The calendar event's title is for the app: no reply and no stream of
    /// a client that only looks has it.
    #[tokio::test]
    async fn only_the_app_is_told_the_calendar_title() {
        let temp = tempfile::tempdir().unwrap();
        let agent = crate::daemon::tests::fake_recording_daemon(temp.path());
        let ask = async |call| agent.handle(Request::new(call)).await.outcome.unwrap();
        ask(Call::RecordStart(Default::default())).await;
        if let Some(active) = broscribe_core::lock(&agent.shared.session).as_mut() {
            active.calendar_title = Some("Synthetic sync".into());
        }
        for call in [Call::Status, Call::RecordStatus] {
            assert!(!ask(call).await.to_string().contains("Synthetic sync"));
        }
        for watch in [false, true] {
            let endpoint = ipc::Endpoint::new(temp.path());
            let mut listener = Listener::bind(temp.path()).unwrap();
            let (server_daemon, publisher) = (agent.clone(), agent.clone());
            let server = tokio::spawn(async move {
                serve_connection(server_daemon, listener.accept().await.unwrap()).await
            });
            let titles = tokio::task::spawn_blocking(move || {
                let second = std::time::Duration::from_secs(5);
                let client = ipc::Client::connect_daemon(&endpoint, second);
                let client = client.unwrap().unwrap();
                let mut events = if watch {
                    client.watch()
                } else {
                    client.subscribe()
                }
                .unwrap();
                let mut state = || loop {
                    let deadline = std::time::Instant::now() + second;
                    if let Some(Event::State(state)) = events.next_event_before(deadline).unwrap() {
                        break state.recording.unwrap().calendar_title;
                    }
                };
                // The snapshot, then a published change.
                let first = state();
                publisher.shared.publish_state();
                [first, state()]
            });
            let expected = (!watch).then(|| "Synthetic sync".to_owned());
            assert_eq!(titles.await.unwrap(), [expected.clone(), expected]);
            match server.await.unwrap() {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) => {}
                Err(error) => panic!("unexpected server error: {error:?}"),
            }
            assert_eq!(agent.shared.bus.subscriber_count(), 0);
        }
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
                Call::DictationStartTemporary(Default::default()),
                Call::DictationStartGuarded {
                    params: Default::default(),
                    temporary: true,
                },
                Call::DictationTargetDecision {
                    dictation_id: id.clone(),
                    attempt: 1,
                    allowed: true,
                },
                Call::DictationFinish {
                    check_speech: false,
                    dictation_id: id.clone(),
                },
                Call::DictationCancel {
                    dictation_id: id.clone(),
                },
                Call::DictationSetTranslate {
                    dictation_id: id.clone(),
                    translate_to: None,
                },
                Call::DictationStatus,
                Call::DictationRecentsList { before: None },
                Call::DictationRetranscribe {
                    id: id.clone(),
                    revision: "a".repeat(64),
                },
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

    #[tokio::test]
    async fn saturated_pipeline_preserves_fragmented_request_bytes() {
        use broscribe_platform_native::ipc::read_line_into;
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::task::{Context, Poll};
        use tokio::io::{AsyncBufRead, AsyncRead, AsyncWriteExt, BufReader, ReadBuf};
        use tokio::sync::Notify;

        struct TrackedStream {
            inner: BufReader<tokio::io::DuplexStream>,
            bytes_read: Arc<AtomicUsize>,
            expected_bytes: usize,
            notified_pending: Arc<AtomicBool>,
            prefix_pending: Arc<Notify>,
        }

        impl AsyncRead for TrackedStream {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }

        impl AsyncBufRead for TrackedStream {
            fn poll_fill_buf(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<&[u8]>> {
                let bytes_read = self.bytes_read.clone();
                let expected_bytes = self.expected_bytes;
                let notified_pending = self.notified_pending.clone();
                let prefix_pending = self.prefix_pending.clone();
                let res = Pin::new(&mut self.get_mut().inner).poll_fill_buf(cx);
                if res.is_pending()
                    && bytes_read.load(Ordering::SeqCst) >= expected_bytes
                    && !notified_pending.swap(true, Ordering::SeqCst)
                {
                    prefix_pending.notify_one();
                }
                res
            }

            fn consume(mut self: Pin<&mut Self>, amt: usize) {
                self.bytes_read.fetch_add(amt, Ordering::SeqCst);
                Pin::new(&mut self.inner).consume(amt);
            }
        }

        struct GateReader {
            stream: TrackedStream,
            partial: Vec<u8>,
            prefix_cancelled: Arc<Notify>,
        }

        impl LineReader for GateReader {
            async fn read_line(&mut self) -> io::Result<Option<String>> {
                struct CancelGuard {
                    bytes_read: Arc<AtomicUsize>,
                    expected_bytes: usize,
                    prefix_cancelled: Arc<Notify>,
                    completed: bool,
                }
                impl Drop for CancelGuard {
                    fn drop(&mut self) {
                        if !self.completed
                            && self.bytes_read.load(Ordering::SeqCst) >= self.expected_bytes
                        {
                            self.prefix_cancelled.notify_one();
                        }
                    }
                }
                let mut guard = CancelGuard {
                    bytes_read: self.stream.bytes_read.clone(),
                    expected_bytes: self.stream.expected_bytes,
                    prefix_cancelled: self.prefix_cancelled.clone(),
                    completed: false,
                };
                let line = read_line_into(
                    &mut self.stream,
                    &mut self.partial,
                    broscribe_ipc::MAX_LINE_BYTES,
                )
                .await;
                guard.completed = true;
                line
            }
        }

        let count = REQUEST_CHANNEL_CAPACITY + 2;
        let mut requests: Vec<_> = (0..count).map(|_| Request::new(Call::Ping)).collect();
        let fragmented = Request::new(Call::Ping);
        let fragmented_line = fragmented.to_line().unwrap();
        let (head, tail) = fragmented_line.split_at(fragmented_line.len() / 2);

        let mut batch = String::new();
        for req in &requests {
            batch.push_str(&req.to_line().unwrap());
            batch.push('\n');
        }
        batch.push_str(head);
        let expected_bytes = batch.len();

        let (mut writer, reader) = tokio::io::duplex(8192);
        let prefix_pending = Arc::new(Notify::new());
        let prefix_cancelled = Arc::new(Notify::new());
        let gate = GateReader {
            stream: TrackedStream {
                inner: BufReader::new(reader),
                bytes_read: Arc::new(AtomicUsize::new(0)),
                expected_bytes,
                notified_pending: Arc::new(AtomicBool::new(false)),
                prefix_pending: prefix_pending.clone(),
            },
            partial: Vec::new(),
            prefix_cancelled: prefix_cancelled.clone(),
        };

        let (send, mut recv) = tokio::sync::mpsc::channel(REQUEST_CHANNEL_CAPACITY);
        let task = tokio::spawn(read_requests_from(gate, send));

        writer.write_all(batch.as_bytes()).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), prefix_pending.notified())
            .await
            .expect("server must consume fragmented prefix while queue is saturated");

        // Free one channel slot so send.reserve() wins select! and cancels the pending read_line.
        let mut received = Vec::with_capacity(count + 1);
        received.push(recv.recv().await.unwrap());
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            prefix_cancelled.notified(),
        )
        .await
        .expect("send.reserve() must cancel the in-flight prefix read");

        writer
            .write_all(format!("{tail}\n").as_bytes())
            .await
            .unwrap();
        drop(writer);

        while let Some(line) = recv.recv().await {
            received.push(line);
        }
        task.await.unwrap().unwrap();

        requests.push(fragmented);
        assert_eq!(received.len(), requests.len());
        for (line, expected) in received.into_iter().zip(requests) {
            let parsed = parse_request(&line).unwrap();
            assert_eq!(parsed.id, expected.id);
        }
    }
}
