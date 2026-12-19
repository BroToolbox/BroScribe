use std::collections::HashMap;
use std::future::{Future, pending};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use broscribe_platform::{
    Error, HotkeyAction, HotkeyBindings, HotkeyCallback, HotkeyKind, HotkeyRegistrationReport,
    HotkeySubscription, Result,
};
use futures::channel::{mpsc as async_mpsc, oneshot};
use futures::{FutureExt, StreamExt as _};
use zbus::proxy::SignalStream;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str, Value};
use zbus::{Connection, Proxy};

use crate::dictation_policy::{portal_action, portal_trigger};

use super::hotkey::issue;
use super::unsupported;

const DEST: &str = "org.freedesktop.portal.Desktop";
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const METHOD_TIMEOUT: Duration = Duration::from_secs(2);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30);
type Options = HashMap<String, OwnedValue>;

async fn portal() -> Result<(Connection, Proxy<'static>)> {
    let setup = async {
        let connection = zbus::connection::Builder::session()?
            .method_timeout(METHOD_TIMEOUT)
            .build()
            .await?;
        let proxy = Proxy::new_owned(connection.clone(), DEST, DESKTOP, SHORTCUTS).await?;
        proxy.get_property::<u32>("version").await?;
        Ok::<_, zbus::Error>((connection, proxy))
    }
    .fuse();
    let timeout = FutureExt::fuse(async_io::Timer::after(METHOD_TIMEOUT));
    futures::pin_mut!(setup, timeout);
    futures::select! {
        result = setup => result.map_err(|_| unsupported("Wayland GlobalShortcuts portal is unavailable")),
        _ = timeout => Err(unsupported("Wayland GlobalShortcuts portal did not respond")),
    }
}

pub fn available() -> bool {
    futures::executor::block_on(portal()).is_ok()
}

fn token() -> Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|e| Error::io("creating a portal request token", e))?;
    let hex: String = bytes
        .into_iter()
        .map(|value| format!("{value:02x}"))
        .collect();
    Ok(format!("broscribe_{hex}"))
}

fn error(e: zbus::Error) -> Error {
    if matches!(&e, zbus::Error::MethodError(name, _, _) if matches!(
        name.as_str(),
        "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface" | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.portal.Error.NotImplemented"
    )) {
        unsupported("Wayland GlobalShortcuts portal is unavailable")
    } else {
        crate::platform_error("accessing Wayland GlobalShortcuts", e)
    }
}

fn string(value: &str) -> Value<'_> {
    Value::Str(Str::from(value))
}

async fn request(
    connection: &Connection,
    call: impl AsyncFnOnce(&str) -> zbus::Result<OwnedObjectPath>,
) -> Result<(u32, Options)> {
    let token = token()?;
    let sender = connection
        .unique_name()
        .ok_or_else(|| unsupported("Wayland portal has no bus identity"))?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let expected = format!("{DESKTOP}/request/{sender}/{token}");
    let proxy = Proxy::new(connection, DEST, expected.as_str(), REQUEST)
        .await
        .map_err(error)?;
    let mut signals = proxy.receive_signal("Response").await.map_err(error)?;
    let returned = call(&token).await.map_err(error)?;
    if returned.as_str() != expected {
        if let Ok(other) = Proxy::new(connection, DEST, returned, REQUEST).await {
            other.call::<_, _, ()>("Close", &()).await.ok();
        }
        return Err(unsupported(
            "Wayland portal returned an unexpected request path",
        ));
    }
    let response = signals.next().fuse();
    let timeout = FutureExt::fuse(async_io::Timer::after(PROMPT_TIMEOUT));
    futures::pin_mut!(response, timeout);
    futures::select! {
        reply = response => reply
            .ok_or_else(|| unsupported("Wayland portal closed before answering"))?
            .body().deserialize().map_err(error),
        _ = timeout => {
            proxy.call::<_, _, ()>("Close", &()).await.ok();
            Err(unsupported("Wayland shortcut request timed out"))
        }
    }
}

struct ShortcutSession {
    path: OwnedObjectPath,
    closed: SignalStream<'static>,
}

struct Shortcut {
    id: &'static str,
    label: &'static str,
    trigger: String,
}

fn validate(bindings: HotkeyBindings) -> (Vec<Shortcut>, HotkeyRegistrationReport) {
    let mut failed = Vec::new();
    let mut shortcuts = Vec::<Shortcut>::new();
    for (binding, kind, id, label) in [
        (bindings.hold, HotkeyKind::Hold, "hold", "Hold to dictate"),
        (
            bindings.toggle,
            HotkeyKind::Toggle,
            "toggle",
            "Toggle dictation",
        ),
        (
            bindings.ai,
            HotkeyKind::AiToggle,
            "ai",
            "Toggle AI dictation",
        ),
    ] {
        let Some(binding) = binding else { continue };
        let Some(trigger) = portal_trigger(kind, binding) else {
            failed.push(issue(kind, "Unsupported Wayland portal shortcut"));
            continue;
        };
        if shortcuts.iter().any(|shortcut| shortcut.trigger == trigger) {
            failed.push(issue(kind, "Duplicate Wayland portal shortcut"));
            continue;
        }
        shortcuts.push(Shortcut { id, label, trigger });
    }
    (shortcuts, HotkeyRegistrationReport { failed })
}

async fn bind(
    connection: &Connection,
    proxy: &Proxy<'_>,
    requested: Vec<Shortcut>,
) -> Result<ShortcutSession> {
    let shortcuts: Vec<_> = requested
        .iter()
        .map(|shortcut| {
            (
                shortcut.id,
                HashMap::from([
                    ("description", string(shortcut.label)),
                    ("preferred_trigger", string(&shortcut.trigger)),
                ]),
            )
        })
        .collect();
    let session_token = token()?;
    let (status, mut values) = request(connection, async |request_token| {
        proxy
            .call(
                "CreateSession",
                &(HashMap::from([
                    ("handle_token", string(request_token)),
                    ("session_handle_token", string(&session_token)),
                ]),),
            )
            .await
    })
    .await?;
    if status != 0 {
        return Err(unsupported("Wayland portal declined the shortcut session"));
    }
    let session = values
        .remove("session_handle")
        .and_then(|value| {
            OwnedObjectPath::try_from(value.try_clone().ok()?)
                .ok()
                .or_else(|| {
                    String::try_from(value)
                        .ok()
                        .and_then(|path| OwnedObjectPath::try_from(path).ok())
                })
        })
        .ok_or_else(|| unsupported("Wayland portal did not return a valid shortcut session"))?;
    let session_proxy = Proxy::new_owned(connection.clone(), DEST, session.clone(), SESSION)
        .await
        .map_err(error)?;
    let mut closed = session_proxy
        .receive_signal("Closed")
        .await
        .map_err(error)?;
    let (status, mut values) = {
        let bind_request = request(connection, async |request_token| {
            proxy
                .call(
                    "BindShortcuts",
                    &(
                        &session,
                        &shortcuts,
                        "",
                        HashMap::from([("handle_token", string(request_token))]),
                    ),
                )
                .await
        })
        .fuse();
        let closed = closed.next().fuse();
        futures::pin_mut!(bind_request, closed);
        futures::select_biased! {
            _ = closed => Err(unsupported("Wayland shortcut session closed during binding")),
            result = bind_request => result,
        }
    }?;
    let registered = values
        .remove("shortcuts")
        .and_then(|value| Vec::<(String, Options)>::try_from(value).ok())
        .unwrap_or_default();
    if status != 0 || registered.is_empty() {
        return Err(unsupported(
            "Wayland portal did not bind the requested shortcuts",
        ));
    }
    for shortcut in &requested {
        if !registered
            .iter()
            .any(|(registered, _)| shortcut.id == registered)
        {
            eprintln!("Wayland portal did not bind the {} shortcut", shortcut.id);
        }
    }
    Ok(ShortcutSession {
        path: session,
        closed,
    })
}

struct Held<'a> {
    active: bool,
    callback: &'a HotkeyCallback,
}

impl Held<'_> {
    fn cancel(&mut self) {
        if std::mem::take(&mut self.active) {
            (self.callback)(HotkeyAction::Cancel);
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Subscription {
    commands: async_mpsc::UnboundedSender<Vec<Shortcut>>,
    shutdown: Option<oneshot::Sender<()>>,
    stopped: Arc<AtomicBool>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(shutdown) = self.shutdown.take() {
            shutdown.send(()).ok();
        }
        // The worker closes its private connection. The UI need not wait for
        // portal calls, connection teardown or a running callback.
    }
}

impl HotkeySubscription for Subscription {
    fn set_bindings(&self, bindings: HotkeyBindings) -> Result<HotkeyRegistrationReport> {
        let (shortcuts, report) = validate(bindings);
        self.commands
            .unbounded_send(shortcuts)
            .map_err(|_| unsupported("Wayland shortcut worker stopped"))?;
        Ok(report)
    }

    fn set_cancel_active(&self, active: bool) -> Result<()> {
        if active {
            Err(unsupported(
                "Wayland portal has no temporary Escape shortcut",
            ))
        } else {
            Ok(())
        }
    }
}

pub(super) fn start(
    bindings: HotkeyBindings,
    callback: HotkeyCallback,
) -> Result<(Box<dyn HotkeySubscription>, HotkeyRegistrationReport)> {
    let (commands, receiver) = async_mpsc::unbounded();
    let (stop, shutdown) = oneshot::channel();
    let (ready, started) = mpsc::sync_channel(1);
    let stopped = Arc::new(AtomicBool::new(false));
    let worker_stopped = Arc::clone(&stopped);
    let callback: HotkeyCallback = Arc::new(move |action| {
        if !worker_stopped.load(Ordering::Acquire) {
            callback(action);
        }
    });
    thread::Builder::new()
        .name("dictation-hotkeys".into())
        .spawn(move || futures::executor::block_on(run(receiver, ready, callback, shutdown)))
        .map_err(|e| Error::io("starting Wayland dictation shortcuts", e))?;
    let subscription = Subscription {
        commands,
        shutdown: Some(stop),
        stopped,
    };
    // Only the bounded, non-interactive version probe gates startup.
    started
        .recv()
        .map_err(|_| unsupported("Wayland shortcut worker stopped"))??;
    let report = subscription.set_bindings(bindings)?;
    Ok((Box::new(subscription), report))
}

enum Next<T> {
    Stop,
    Bind(Vec<Shortcut>),
    Finished(T),
}

async fn interruptible<T>(
    work: impl Future<Output = T>,
    commands: &mut async_mpsc::UnboundedReceiver<Vec<Shortcut>>,
    shutdown: &mut oneshot::Receiver<()>,
) -> Next<T> {
    let work = work.fuse();
    futures::pin_mut!(work);
    futures::select_biased! {
        _ = shutdown.fuse() => Next::Stop,
        command = commands.next().fuse() => match command {
            Some(shortcuts) => Next::Bind(shortcuts),
            None => Next::Stop,
        },
        result = work => Next::Finished(result),
    }
}

async fn run(
    mut commands: async_mpsc::UnboundedReceiver<Vec<Shortcut>>,
    ready: mpsc::SyncSender<Result<()>>,
    callback: HotkeyCallback,
    mut shutdown: oneshot::Receiver<()>,
) {
    let initial = match portal().await {
        Ok(initial) => initial,
        Err(error) => {
            ready.send(Err(error)).ok();
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        initial.0.close().await.ok();
        return;
    }

    let mut first_connection = Some(initial);
    let mut update = None;
    loop {
        let shortcuts = match update.take() {
            Some(shortcuts) => shortcuts,
            None => match interruptible(pending::<()>(), &mut commands, &mut shutdown).await {
                Next::Bind(shortcuts) => shortcuts,
                Next::Stop => break,
                Next::Finished(()) => unreachable!(),
            },
        };
        if shortcuts.is_empty() {
            continue;
        }
        let (connection, proxy) = match first_connection.take() {
            Some(initial) => initial,
            None => match interruptible(portal(), &mut commands, &mut shutdown).await {
                Next::Finished(Ok(portal)) => portal,
                Next::Finished(Err(error)) => {
                    eprintln!("{error}");
                    continue;
                }
                Next::Bind(shortcuts) => {
                    update = Some(shortcuts);
                    continue;
                }
                Next::Stop => break,
            },
        };
        let result = interruptible(
            serve(&connection, &proxy, shortcuts, &callback),
            &mut commands,
            &mut shutdown,
        )
        .await;
        drop(proxy);
        // Requests and sessions belong to this bus identity. Disconnect even
        // if CreateSession was cancelled before it returned a session handle.
        connection.close().await.ok();
        match result {
            Next::Bind(shortcuts) => update = Some(shortcuts),
            Next::Finished(Err(error)) => eprintln!("{error}"),
            Next::Finished(Ok(())) => {}
            Next::Stop => break,
        }
    }
    if let Some((connection, proxy)) = first_connection {
        drop(proxy);
        connection.close().await.ok();
    }
}

async fn serve(
    connection: &Connection,
    proxy: &Proxy<'_>,
    shortcuts: Vec<Shortcut>,
    callback: &HotkeyCallback,
) -> Result<()> {
    let mut owners = proxy.receive_owner_changed().await.map_err(error)?.fuse();
    let mut signals = proxy.receive_all_signals().await.map_err(error)?.fuse();
    let mut session = {
        let bind = bind(connection, proxy, shortcuts).fuse();
        futures::pin_mut!(bind);
        futures::select_biased! {
            _ = owners.next() => return Ok(()),
            result = bind => result?,
        }
    };
    let mut held = Held {
        active: false,
        callback,
    };
    loop {
        futures::select_biased! {
            _ = session.closed.next().fuse() => break,
            _ = owners.next() => break,
            signal = signals.next() => {
                let Some(signal) = signal else { break };
                let header = signal.header();
                let down = match header.member().map(|name| name.as_str()) {
                    Some("Activated") => true,
                    Some("Deactivated") => false,
                    _ => continue,
                };
                let body = signal.body();
                let Ok((owner, id, _, _)) = body.deserialize::<(OwnedObjectPath, &str, u64, Options)>() else { continue };
                if session.path != owner { continue; }
                if id == "hold" && std::mem::replace(&mut held.active, down) == down { continue; }
                if let Some(action) = portal_action(id, down) { callback(action); }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        CreateSession,
        BindShortcuts,
    }

    async fn assert_interruptible(phase: Phase, stop: bool) {
        let (send, mut commands) = async_mpsc::unbounded();
        let (shutdown, mut stopped) = oneshot::channel();
        let subscription = Subscription {
            commands: send,
            shutdown: Some(shutdown),
            stopped: Arc::new(AtomicBool::new(false)),
        };
        let current = Cell::new(None);
        let released = Cell::new(false);
        struct Guard<'a>(&'a Cell<bool>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let work = async {
            let _guard = Guard(&released);
            current.set(Some(Phase::CreateSession));
            if phase == Phase::CreateSession {
                pending::<()>().await;
            }
            current.set(Some(Phase::BindShortcuts));
            pending::<()>().await;
        };
        let future = interruptible(work, &mut commands, &mut stopped);
        futures::pin_mut!(future);
        assert!(futures::poll!(&mut future).is_pending());
        assert_eq!(current.get(), Some(phase));
        if stop {
            drop(subscription);
            assert!(matches!(
                futures::poll!(&mut future),
                std::task::Poll::Ready(Next::Stop)
            ));
        } else {
            assert!(
                subscription
                    .set_bindings(HotkeyBindings::default())
                    .unwrap()
                    .failed
                    .is_empty()
            );
            assert!(matches!(
                futures::poll!(&mut future),
                std::task::Poll::Ready(Next::Bind(_))
            ));
        }
        assert!(released.get());
    }

    #[test]
    fn create_session_can_be_superseded_or_stopped_while_pending() {
        futures::executor::block_on(async {
            assert_interruptible(Phase::CreateSession, false).await;
            assert_interruptible(Phase::CreateSession, true).await;
        });
    }

    #[test]
    fn bind_shortcuts_can_be_superseded_or_stopped_while_pending() {
        futures::executor::block_on(async {
            assert_interruptible(Phase::BindShortcuts, false).await;
            assert_interruptible(Phase::BindShortcuts, true).await;
        });
    }
}
