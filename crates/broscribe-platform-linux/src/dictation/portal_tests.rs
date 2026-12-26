//! Exercise the real message signatures and reconnection on an isolated bus.
//! Never contact a desktop session, request permissions or register real keys.

use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use zbus::message::Header;
use zbus::zvariant::ObjectPath;

#[test]
fn missing_release_rearms_after_a_quiet_gap_even_following_long_repeat() {
    let now = Instant::now();
    let mut pressed = HashMap::new();
    let edges: Vec<_> = [0, 800, 1700, 2450, 4449, 6449]
        .into_iter()
        .filter(|&ms| {
            key_edge(
                &mut pressed,
                HotkeyKind::Toggle,
                true,
                now + Duration::from_millis(ms),
            )
        })
        .collect();
    assert_eq!(edges, [0, 6449]);
}

struct Bus(Child);

impl Drop for Bus {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

const PATH: &str = "/org/freedesktop/portal/desktop/session/test";
struct Portal;

async fn respond(
    connection: &Connection,
    header: Header<'_>,
    mut options: Options,
    result: (&str, Value<'_>),
) -> OwnedObjectPath {
    let sender = header.sender().unwrap();
    let client = sender.as_str().trim_start_matches(':').replace('.', "_");
    let token = String::try_from(options.remove("handle_token").unwrap()).unwrap();
    let path = OwnedObjectPath::try_from(format!("{DESKTOP}/request/{client}/{token}")).unwrap();
    connection
        .emit_signal(
            Some(sender.as_str()),
            &path,
            REQUEST,
            "Response",
            &(0_u32, HashMap::from([result])),
        )
        .await
        .unwrap();
    path
}

fn bindings(label: &str) -> Vec<(&str, HashMap<&str, Value<'_>>)> {
    vec![
        ("hold", HashMap::new()),
        (
            "toggle",
            HashMap::from([("trigger_description", string(label))]),
        ),
        ("foreign", HashMap::new()),
    ]
}

#[zbus::interface(name = "org.freedesktop.portal.GlobalShortcuts")]
impl Portal {
    async fn create_session(
        &self,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        respond(
            connection,
            header,
            options,
            ("session_handle", string(PATH)),
        )
        .await
    }

    async fn bind_shortcuts(
        &self,
        session: OwnedObjectPath,
        shortcuts: Vec<(String, Options)>,
        parent: &str,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> OwnedObjectPath {
        assert_eq!(session.as_str(), PATH);
        assert!(parent.is_empty());
        assert_eq!(shortcuts.len(), 3);
        respond(
            connection,
            header,
            options,
            ("shortcuts", Value::from(bindings("Super+K"))),
        )
        .await
    }
}

async fn key(server: &Connection, path: &str, id: &str, down: bool, time: u64) {
    let member = if down { "Activated" } else { "Deactivated" };
    server
        .emit_signal(
            None::<&str>,
            DESKTOP,
            SHORTCUTS,
            member,
            &(
                ObjectPath::try_from(path).unwrap(),
                id,
                time,
                Options::new(),
            ),
        )
        .await
        .unwrap();
}

async fn exercise(address: &str) {
    let server = zbus::connection::Builder::address(address)
        .unwrap()
        .serve_at(DESKTOP, Portal)
        .unwrap()
        .name(DEST)
        .unwrap()
        .build()
        .await
        .unwrap();
    let attempts = std::cell::Cell::new(0);
    let connect = async || {
        let connection = zbus::connection::Builder::address(address)
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy = Proxy::new_owned(connection.clone(), DEST, DESKTOP, SHORTCUTS)
            .await
            .unwrap();
        attempts.set(attempts.get() + 1);
        // Lose the first reconnect after the probe, before subscribing.
        if attempts.get() == 2 {
            connection.clone().close().await.unwrap();
        }
        Ok((connection, proxy))
    };
    let (send, commands) = async_mpsc::unbounded();
    let (stop, shutdown) = oneshot::channel();
    let (ready, _started) = mpsc::sync_channel(1);
    let (tx, mut actions) = async_mpsc::unbounded();
    let status = Arc::default();
    let events = Events {
        status: Arc::clone(&status),
        callback: Arc::new(move |action| tx.unbounded_send(action).unwrap()),
    };
    let subscription = Subscription {
        commands: send,
        shutdown: Some(stop),
        stopped: Arc::default(),
        status,
    };
    let request = HotkeyBindings {
        hold: Some("RightCtrl".parse().unwrap()),
        toggle: Some("Ctrl+Shift+Space".parse().unwrap()),
        ai: Some("Ctrl+Alt+Space".parse().unwrap()),
    };
    assert!(
        subscription
            .set_bindings(request)
            .unwrap()
            .failed
            .is_empty()
    );
    let drive = async {
        use HotkeyAction::*;
        assert_eq!(actions.next().await, Some(RegistrationChanged));
        let active = |label: &str| {
            Some(DesktopShortcuts::Active(vec![
                (HotkeyKind::Hold, None),
                (HotkeyKind::Toggle, Some(label.into())),
            ]))
        };
        assert_eq!(subscription.desktop_shortcuts(), active("Super+K"));
        key(&server, "/foreign", "hold", true, 42).await;
        key(&server, PATH, "ai", true, 42).await;
        key(&server, PATH, "foreign", true, 42).await;
        for id in ["toggle", "hold"] {
            // A release can arrive first or twice as the chord comes apart.
            for down in [false, true, true, false, false] {
                key(&server, PATH, id, down, 42).await;
            }
        }
        for action in [Toggle, HoldDown, HoldUp] {
            assert_eq!(actions.next().await, Some(action));
        }
        // A reset or jump in the compositor clock is not another press.
        for time in [8000, 200, 8100, 0, 0, u64::MAX] {
            key(&server, PATH, "toggle", true, time).await;
        }
        assert_eq!(actions.next().await, Some(Toggle));
        for label in ["Super+K", "Super+J"] {
            server
                .emit_signal(
                    None::<&str>,
                    DESKTOP,
                    SHORTCUTS,
                    "ShortcutsChanged",
                    &(ObjectPath::try_from(PATH).unwrap(), bindings(label)),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            actions.next().await,
            Some(Interrupted(Some(HotkeyKind::Toggle)))
        );
        assert_eq!(actions.next().await, Some(RegistrationChanged));
        assert_eq!(subscription.desktop_shortcuts(), active("Super+J"));
        key(&server, PATH, "hold", true, 42).await;
        assert_eq!(actions.next().await, Some(HoldDown));
        assert!(server.release_name(DEST).await.unwrap());
        assert_eq!(actions.next().await, Some(Interrupted(None)));
        assert_eq!(actions.next().await, Some(RegistrationChanged));
        assert_eq!(
            subscription.desktop_shortcuts(),
            Some(DesktopShortcuts::Unavailable)
        );
        server.request_name(DEST).await.unwrap();
        // Pending, connection loss, pending again, then active.
        for _ in 0..4 {
            assert_eq!(actions.next().await, Some(RegistrationChanged));
        }
        assert_eq!(attempts.get(), 3);
        assert_eq!(subscription.desktop_shortcuts(), active("Super+K"));
        key(&server, PATH, "hold", false, 42).await;
        key(&server, PATH, "toggle", true, 42).await;
        assert_eq!(actions.next().await, Some(Toggle));
        server
            .emit_signal(None::<&str>, PATH, SESSION, "Closed", &(Options::new(),))
            .await
            .unwrap();
        assert_eq!(actions.next().await, Some(Interrupted(None)));
        assert_eq!(actions.next().await, Some(RegistrationChanged));
        drop(subscription);
    };
    futures::join!(run(commands, ready, events, shutdown, connect), drive);
}

#[test]
fn desktop_assignment_edges_and_lost_release_on_private_bus() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("session.conf");
    std::fs::write(&config, r#"<busconfig>
        <type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>
        <policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy>
        </busconfig>"#).unwrap();
    let child = Command::new("dbus-daemon")
        .args(["--nofork", "--print-address=1"])
        .arg(format!("--config-file={}", config.display()))
        .stdout(Stdio::piped())
        .spawn();
    let mut bus = match child {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("Skipping private portal test: dbus-daemon unavailable");
            return;
        }
        result => Bus(result.unwrap()),
    };
    let mut address = String::new();
    BufReader::new(bus.0.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    assert!(address.starts_with("unix:"));
    futures::executor::block_on(async {
        futures::select! {
            _ = exercise(address.trim()).fuse() => {},
            _ = FutureExt::fuse(async_io::Timer::after(Duration::from_secs(10))) => panic!("portal test timed out"),
        }
    });
}
