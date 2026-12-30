//! A request can only use events for the logind session of this process.
//! No fallback to a seat, another graphical session or a user-supplied ID.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use broscribe_platform::visual_context::{DesktopInterruptions, DesktopReady, DesktopSubscription};
use futures::{FutureExt, StreamExt, channel::oneshot, future::select};
use zbus::{
    Connection, MatchRule, Message, MessageStream, Proxy,
    zvariant::{ObjectPath, OwnedObjectPath, Value},
};

const LOGIN: &str = "org.freedesktop.login1";
const ROOT: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

#[derive(Default)]
pub struct LinuxDesktopInterruptions {
    worker: Arc<Mutex<Worker>>,
}

#[derive(Default)]
struct Worker {
    lease: Weak<()>,
    running: bool,
    next: Option<Registration>,
}

struct Registration {
    closed: oneshot::Receiver<()>,
    ready: DesktopReady,
    interrupt: Arc<dyn Fn() + Send + Sync>,
}

struct Subscription {
    _stop: oneshot::Sender<()>,
    _lease: Arc<()>,
}
impl DesktopSubscription for Subscription {}

struct Revoke(Arc<dyn Fn() + Send + Sync>);

impl Drop for Revoke {
    fn drop(&mut self) {
        (self.0)();
    }
}

impl DesktopInterruptions for LinuxDesktopInterruptions {
    fn subscribe(
        &self,
        interrupt: Arc<dyn Fn() + Send + Sync>,
        ready: DesktopReady,
    ) -> Option<Box<dyn DesktopSubscription>> {
        // Dropping a subscription releases the lease synchronously. A
        // replacement need not wait on GPUI for the bus to disconnect.
        let mut worker = self.worker.lock().ok()?;
        if worker.lease.strong_count() != 0 {
            return None;
        }
        let lease = Arc::new(());
        let (stop, closed) = oneshot::channel();
        if !worker.running {
            let queue = self.worker.clone();
            std::thread::Builder::new()
                .name("document-session".into())
                .spawn(move || serve(queue))
                .ok()?;
            worker.running = true;
        }
        worker.lease = Arc::downgrade(&lease);
        let old = worker.next.replace(Registration {
            closed,
            ready,
            interrupt,
        });
        drop(worker);
        drop(old);
        Some(Box::new(Subscription {
            _stop: stop,
            _lease: lease,
        }))
    }
}

// One worker and at most one waiting request, even during rapid replacements.
// Retire atomically with the empty check. Never hold the lock over bus I/O.
fn serve(queue: Arc<Mutex<Worker>>) {
    loop {
        let mut worker = queue.lock().unwrap();
        let Some(Registration {
            closed,
            ready,
            interrupt,
        }) = worker.next.take()
        else {
            worker.running = false;
            return;
        };
        drop(worker);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            async_io::block_on(select(closed, Box::pin(listen(ready, interrupt))));
        }));
    }
}

async fn proxy<'a>(
    bus: &Connection,
    path: &'a str,
    interface: &'static str,
) -> zbus::Result<Proxy<'a>> {
    zbus::proxy::Builder::new(bus)
        .destination(LOGIN)?
        .path(path)?
        .interface(interface)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

async fn signals(bus: &Connection, path: &str) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(LOGIN)?
        .path(path)?
        .build();
    MessageStream::for_match_rule(rule, bus, Some(16)).await
}

async fn listen(ready: DesktopReady, interrupt: Arc<dyn Fn() + Send + Sync>) -> zbus::Result<()> {
    let bus = Connection::system().await?;
    let mut owners = zbus::fdo::DBusProxy::new(&bus)
        .await?
        .receive_name_owner_changed_with_args(&[(0, LOGIN)])
        .await?;
    let mut changes = signals(&bus, ROOT).await?;
    let manager = proxy(&bus, ROOT, MANAGER).await?;
    // Zero asks logind for the bus caller's own session. A numeric PID
    // from a different namespace could refer to another host process.
    let path: OwnedObjectPath = manager.call("GetSessionByPID", &(0_u32,)).await?;
    let mut session = signals(&bus, path.as_str()).await?;
    let current = proxy(&bus, path.as_str(), SESSION).await?;

    // Negative hints veto even a new request. An active session with no
    // lock hint does not by itself establish an unlocked desktop.
    if !current.get_property::<bool>("Active").await?
        || current.get_property::<bool>("LockedHint").await?
        || manager.get_property::<bool>("PreparingForSleep").await?
        || manager.get_property::<bool>("PreparingForShutdown").await?
    {
        return Ok(());
    }
    drop((manager, current));

    // After registration, revoke on any exit (including a disconnect or
    // panic) before tearing down the native subscriptions. Earlier failures
    // only close the readiness channel. No picker can have been issued.
    let _revoke = Revoke(interrupt);
    let until_interruption = async {
        loop {
            let message = futures::select! {
                _ = owners.next().fuse() => break,
                event = session.next().fuse() => event,
                event = changes.next().fuse() => event,
            };
            let Some(Ok(message)) = message else { break };
            if interrupts(&message, &path).unwrap_or(true) {
                break;
            }
        }
    };
    // Process already queued interruptions before announcing readiness.
    futures::pin_mut!(until_interruption);
    if until_interruption.as_mut().now_or_never().is_none() && ready.send(()).is_ok() {
        until_interruption.await;
    }
    Ok(())
}

fn interrupts(message: &Message, session: &ObjectPath<'_>) -> zbus::Result<bool> {
    let header = message.header();
    let interface = header.interface().map(|name| name.as_str());
    let member = header.member().map(|name| name.as_str());
    let body = message.body();
    match (interface, member) {
        (
            Some(MANAGER),
            Some("PrepareForSleep" | "PrepareForShutdown" | "PrepareForShutdownWithMetadata"),
        ) => Ok(true),
        (Some(MANAGER), Some("SessionRemoved")) => {
            let (_, removed): (&str, ObjectPath<'_>) = body.deserialize()?;
            Ok(removed == *session)
        }
        (Some(SESSION), Some("Lock" | "Unlock")) => Ok(true),
        (Some(PROPERTIES), Some("PropertiesChanged")) => {
            let (iface, changed, invalidated): (&str, HashMap<&str, Value<'_>>, Vec<&str>) =
                body.deserialize()?;
            Ok(iface == SESSION
                && changed
                    .keys()
                    .copied()
                    .chain(invalidated)
                    .any(|key| matches!(key, "Active" | "State" | "LockedHint")))
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logind_cancels_on_changed_or_invalidated_state_and_matching_removal() {
        let path = ObjectPath::try_from("/org/freedesktop/login1/session/s1").unwrap();
        let changed = |key: &str, invalidated: Vec<&str>| {
            let values = HashMap::from([(key, Value::from(false))]);
            let message = Message::signal(path.as_str(), PROPERTIES, "PropertiesChanged")
                .unwrap()
                .build(&(SESSION, values, invalidated))
                .unwrap();
            interrupts(&message, &path).unwrap()
        };
        assert!(changed("LockedHint", vec![]));
        assert!(changed("Active", vec![]));
        assert!(changed("IdleHint", vec!["State"]));
        assert!(!changed("IdleHint", vec![]));

        for (id, expected) in [("s1", true), ("s2", false)] {
            let removed = ObjectPath::try_from(format!("{ROOT}/session/{id}")).unwrap();
            let message = Message::signal(ROOT, MANAGER, "SessionRemoved")
                .unwrap()
                .build(&(id, removed))
                .unwrap();
            assert_eq!(interrupts(&message, &path).unwrap(), expected);
        }
    }
}
