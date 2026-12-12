use std::collections::HashMap;
use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

use broscribe_platform::{
    Error, HotkeyAction, HotkeyBindings, HotkeyCallback, HotkeyKind, HotkeyRegistrationReport,
    Result,
};
use futures::{FutureExt, StreamExt as _};
use zbus::proxy::SignalStream;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str, Value};
use zbus::{Connection, Proxy};

use crate::dictation_policy::{portal_action, portal_trigger};

use super::hotkey::{Command, issue};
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

async fn close(connection: &Connection, session: &OwnedObjectPath) {
    if let Ok(proxy) = Proxy::new(connection, DEST, session.as_str(), SESSION).await {
        proxy.call::<_, _, ()>("Close", &()).await.ok();
    }
}

struct ShortcutSession {
    path: OwnedObjectPath,
    closed: SignalStream<'static>,
}

async fn bind(
    connection: &Connection,
    proxy: &Proxy<'_>,
    bindings: HotkeyBindings,
) -> Result<(Option<ShortcutSession>, HotkeyRegistrationReport)> {
    let mut failed = Vec::new();
    let mut shortcuts = Vec::new();
    let mut kinds = Vec::new();
    let mut triggers = Vec::new();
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
        if triggers.contains(&trigger) {
            failed.push(issue(kind, "Duplicate Wayland portal shortcut"));
            continue;
        }
        triggers.push(trigger);
        kinds.push((id, kind, label));
    }
    for ((id, _, label), trigger) in kinds.iter().zip(&triggers) {
        shortcuts.push((
            *id,
            HashMap::from([
                ("description", string(label)),
                ("preferred_trigger", string(trigger)),
            ]),
        ));
    }
    if shortcuts.is_empty() {
        return Ok((None, HotkeyRegistrationReport { failed }));
    }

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
    let subscription = async {
        let proxy = Proxy::new_owned(connection.clone(), DEST, session.clone(), SESSION).await?;
        proxy.receive_signal("Closed").await
    };
    let mut closed = match subscription.await {
        Ok(closed) => closed,
        Err(failure) => {
            close(connection, &session).await;
            return Err(error(failure));
        }
    };
    let result = {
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
    };
    let (status, mut values) = match result {
        Ok(values) => values,
        Err(error) => {
            close(connection, &session).await;
            return Err(error);
        }
    };
    let registered = values
        .remove("shortcuts")
        .and_then(|value| Vec::<(String, Options)>::try_from(value).ok())
        .unwrap_or_default();
    for (id, kind, _) in kinds {
        if status != 0 || !registered.iter().any(|(registered, _)| id == registered) {
            let mut failure = issue(kind, "Wayland portal did not bind this shortcut");
            failure.permission_missing = status == 1;
            failed.push(failure);
        }
    }
    if status != 0 || registered.is_empty() {
        close(connection, &session).await;
        return Ok((None, HotkeyRegistrationReport { failed }));
    }
    Ok((
        Some(ShortcutSession {
            path: session,
            closed,
        }),
        HotkeyRegistrationReport { failed },
    ))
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

pub async fn run(
    commands: futures::channel::mpsc::UnboundedReceiver<Command>,
    ready: mpsc::SyncSender<Result<()>>,
    callback: HotkeyCallback,
    shutdown: futures::channel::oneshot::Receiver<()>,
) {
    let shutdown = shutdown.fuse();
    let setup = portal().fuse();
    futures::pin_mut!(shutdown, setup);
    let (connection, proxy) = futures::select_biased! {
        _ = shutdown => return,
        result = setup => match result {
            Ok(portal) => portal,
            Err(error) => {
                ready.send(Err(error)).ok();
                return;
            }
        }
    };
    {
        let drive = drive(&connection, &proxy, commands, ready, &callback).fuse();
        futures::pin_mut!(drive);
        futures::select_biased! {
            _ = shutdown => {},
            _ = drive => {},
        }
    }
    // This connection is private to the shortcut worker. Disconnecting releases
    // portal prompts and sessions even if shutdown interrupted CreateSession.
    connection.close().await.ok();
}

async fn drive(
    connection: &Connection,
    proxy: &Proxy<'_>,
    mut commands: futures::channel::mpsc::UnboundedReceiver<Command>,
    ready: mpsc::SyncSender<Result<()>>,
    callback: &HotkeyCallback,
) {
    let streams = async {
        Ok::<_, zbus::Error>((
            proxy.receive_all_signals().await?,
            proxy.receive_owner_changed().await?,
        ))
    };
    let (mut signals, mut owners) = match streams.await {
        Ok((signals, owners)) => (signals.fuse(), owners.fuse()),
        Err(error) => {
            ready.send(Err(self::error(error))).ok();
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut session: Option<ShortcutSession> = None;
    let mut held = Held {
        active: false,
        callback,
    };
    loop {
        let closed = async {
            match session.as_mut() {
                Some(session) => session.closed.next().await,
                None => std::future::pending().await,
            }
        };
        futures::select_biased! {
            _ = closed.fuse() => {
                session = None;
                held.cancel();
            },
            owner = owners.next() => {
                session = None;
                held.cancel();
                if owner.is_none() { break; }
            },
            command = commands.next().fuse() => match command {
                Some(Command::Bind(bindings, reply)) => {
                    held.cancel();
                    if let Some(prior) = session.take() {
                        close(connection, &prior.path).await;
                    }
                    let result = bind(connection, proxy, bindings).await.map(|(new_session, report)| {
                        session = new_session;
                        report
                    });
                    reply.send(result).ok();
                }
                Some(Command::Cancel(active, reply)) => {
                    let result = if active { Err(unsupported("Wayland portal has no temporary Escape shortcut")) } else { Ok(()) };
                    reply.send(result).ok();
                }
                None => break,
            },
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
                if session.as_ref().is_none_or(|session| session.path != owner) { continue; }
                if id == "hold" && std::mem::replace(&mut held.active, down) == down { continue; }
                if let Some(action) = portal_action(id, down) { callback(action); }
            }
        }
    }
    held.cancel();
}
