use broscribe_platform::visual_context::WindowCandidate;
use broscribe_platform::{Error, Result, WindowInfo, WindowInspector};
use x11rb::connection::Connection;
use x11rb::cookie::Cookie;
use x11rb::protocol::res;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, GetPropertyReply, MapState, WindowClass};
use x11rb::rust_connection::RustConnection;

#[derive(Default)]
pub struct LinuxWindowInspector;
impl LinuxWindowInspector {
    pub fn titles_available() -> bool {
        !is_wayland() && has_x11_display()
    }
}

pub(crate) fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
}

pub(crate) fn has_x11_display() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
}

fn client_list(
    connection: &impl Connection,
    screen: usize,
    clients: u32,
) -> Result<GetPropertyReply> {
    connection
        .get_property(
            false,
            connection.setup().roots[screen].root,
            clients,
            AtomEnum::WINDOW,
            0,
            65536,
        )
        .map_err(|e| crate::platform_error("listing X11 windows", e))?
        .reply()
        .map_err(|e| crate::platform_error("reading X11 windows", e))
}

// ICCCM WM_CLASS is instance NUL class NUL. The instance can be private,
// and it is never an alternative to a missing class.
fn owner_class(value: &[u8]) -> Option<String> {
    let mut fields = value.strip_suffix(&[0])?.split(|b| *b == 0);
    let class = fields.nth(1)?;
    if class.is_empty() || fields.next().is_some() {
        return None;
    }
    std::str::from_utf8(class).ok().map(str::to_owned)
}

// Document selection, key delivery and selection receipts all require the
// server's local client PID. A client-supplied property is only a hint for
// password detection. Split request from reply to pipeline the picker.
type PidRequest<'a> = Cookie<'a, RustConnection, res::QueryClientIdsReply>;

fn request_pid(conn: &RustConnection, root: u32, window: u32) -> Option<PidRequest<'_>> {
    if window <= 1 || window == root {
        return None;
    }
    res::query_client_ids(
        conn,
        &[res::ClientIdSpec {
            client: window,
            mask: res::ClientIdMask::LOCAL_CLIENT_PID,
        }],
    )
    .ok()
}

fn read_pid(request: PidRequest<'_>) -> Option<u32> {
    let reply = request.reply().ok()?;
    let mask = res::ClientIdMask::LOCAL_CLIENT_PID;
    reply.ids.iter().find_map(|id| {
        id.spec
            .mask
            .contains(mask)
            .then(|| id.value.first().copied().filter(|&pid| pid != 0))
            .flatten()
    })
}

pub(crate) fn local_pid(conn: &RustConnection, root: u32, window: u32) -> Option<u32> {
    read_pid(request_pid(conn, root, window)?)
}

// A mapped client may have no state flags. Never interpret a partial or
// malformed list as evidence that the hidden flag is absent.
fn not_hidden(state: &GetPropertyReply, hidden: u32) -> bool {
    if state.type_ == x11rb::NONE {
        return state.format == 0 && state.bytes_after == 0 && state.value.is_empty();
    }
    state.type_ == u32::from(AtomEnum::ATOM)
        && state.bytes_after == 0
        && state
            .value32()
            .is_some_and(|mut flags| !flags.any(|flag| flag == hidden))
}

// Exclusions need only the class. The document picker also needs visibility
// and the PID from XRes. Neither path requests any titles.
fn client_apps(documents: bool) -> Result<Vec<(u32, String, Option<u32>)>> {
    if is_wayland() || !has_x11_display() {
        return Err(Error::Unsupported(
            "Listing open applications requires an X11 session".into(),
        ));
    }
    let (connection, screen) =
        x11rb::connect(None).map_err(|e| crate::platform_error("connecting to X11", e))?;
    let atom = |name: &[u8]| {
        connection
            .intern_atom(false, name)
            .map_err(|e| crate::platform_error("interning X11 atom", e))
    };
    let clients = atom(b"_NET_CLIENT_LIST")?;
    let state = documents.then(|| atom(b"_NET_WM_STATE")).transpose()?;
    let hidden = documents
        .then(|| atom(b"_NET_WM_STATE_HIDDEN"))
        .transpose()?;
    let clients = clients
        .reply()
        .map_err(|e| crate::platform_error("reading X11 atom", e))?
        .atom;
    let state = state
        .zip(hidden)
        .map(|(state, hidden)| {
            Ok::<_, x11rb::errors::ReplyError>((state.reply()?.atom, hidden.reply()?.atom))
        })
        .transpose()
        .map_err(|e| crate::platform_error("reading X11 state atoms", e))?;
    let list = client_list(&connection, screen, clients)?;
    // A missing root property is not an empty desktop.
    let windows = list
        .value32()
        .filter(|_| list.bytes_after == 0 && list.type_ == u32::from(AtomEnum::WINDOW))
        .ok_or_else(|| Error::Unsupported("The X11 window list is unavailable".into()))?;
    let root = connection.setup().roots[screen].root;
    let requests: Vec<_> = windows
        .filter_map(|window| {
            let check = if let Some((state, hidden)) = state {
                let pid = request_pid(&connection, root, window)?;
                let attrs = connection.get_window_attributes(window).ok()?;
                let flags = connection
                    .get_property(false, window, state, AtomEnum::ATOM, 0, 64)
                    .ok()?;
                Some((attrs, flags, hidden, pid))
            } else {
                None
            };
            let class = connection
                .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 4096)
                .ok()?;
            Some((window, class, check))
        })
        .collect();
    Ok(requests
        .into_iter()
        .filter_map(|(window, class, check)| {
            let reply = class.reply().ok()?;
            if reply.bytes_after != 0
                || reply.format != 8
                || reply.type_ != u32::from(AtomEnum::STRING)
            {
                return None;
            }
            let app = owner_class(&reply.value)?;
            let pid = if let Some((attrs, flags, hidden, pid)) = check {
                let attrs = attrs.reply().ok()?;
                if attrs.map_state != MapState::VIEWABLE
                    || attrs.class != WindowClass::INPUT_OUTPUT
                    || !not_hidden(&flags.reply().ok()?, hidden)
                {
                    return None;
                }
                Some(read_pid(pid)?)
            } else {
                None
            };
            Some((window, app, pid))
        })
        .collect())
}

impl WindowInspector for LinuxWindowInspector {
    fn window_app_ids(&self) -> Result<Vec<String>> {
        Ok(client_apps(false)?
            .into_iter()
            .map(|(_, app, _)| app)
            .collect())
    }

    fn document_windows(&self) -> Result<Vec<WindowCandidate>> {
        Ok(client_apps(true)?
            .into_iter()
            .filter_map(|(id, app_id, pid)| {
                Some(WindowCandidate {
                    app_id,
                    window_id: u64::from(id),
                    pid: pid?,
                })
            })
            .collect())
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        if is_wayland() {
            return Err(Error::Unsupported("Wayland does not expose other applications' window titles; detection uses microphone usage and app identity".into()));
        }
        // A missing display is a capability gap (headless, console, service
        // without a session); a configured display that fails is reported.
        if !has_x11_display() {
            return Err(Error::Unsupported(
                "no X11 display in this session; detection uses microphone usage and app identity"
                    .into(),
            ));
        }
        let (connection, screen) =
            x11rb::connect(None).map_err(|e| crate::platform_error("connecting to X11", e))?;
        // Pipeline all four atom-intern requests in one round trip.
        let clients_c = connection
            .intern_atom(false, b"_NET_CLIENT_LIST")
            .map_err(|e| crate::platform_error("interning X11 atom", e))?;
        let pid_c = connection
            .intern_atom(false, b"_NET_WM_PID")
            .map_err(|e| crate::platform_error("interning X11 atom", e))?;
        let name_c = connection
            .intern_atom(false, b"_NET_WM_NAME")
            .map_err(|e| crate::platform_error("interning X11 atom", e))?;
        let utf8_c = connection
            .intern_atom(false, b"UTF8_STRING")
            .map_err(|e| crate::platform_error("interning X11 atom", e))?;
        let clients = clients_c
            .reply()
            .map_err(|e| crate::platform_error("reading X11 atom", e))?
            .atom;
        let pid_atom = pid_c
            .reply()
            .map_err(|e| crate::platform_error("reading X11 atom", e))?
            .atom;
        let name_atom = name_c
            .reply()
            .map_err(|e| crate::platform_error("reading X11 atom", e))?
            .atom;
        let utf8 = utf8_c
            .reply()
            .map_err(|e| crate::platform_error("reading X11 atom", e))?
            .atom;
        let list = client_list(&connection, screen, clients)?;
        // Pipeline all per-window property queries across windows (2 RTTs total
        // instead of 4×N serial RTTs), preserving original client-list order.
        let pid_cookies: Vec<_> = list
            .value32()
            .into_iter()
            .flatten()
            .filter_map(|window| {
                connection
                    .get_property(false, window, pid_atom, AtomEnum::CARDINAL, 0, 1)
                    .ok()
                    .map(|cookie| (window, cookie))
            })
            .collect();
        let mut with_pid = Vec::with_capacity(pid_cookies.len());
        for (window, cookie) in pid_cookies {
            let Ok(reply) = cookie.reply() else {
                continue;
            };
            let Some(pid) = reply.value32().and_then(|mut v| v.next()) else {
                continue;
            };
            let utf8_name = connection
                .get_property(false, window, name_atom, utf8, 0, 16384)
                .ok();
            let wm_name = connection
                .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 16384)
                .ok();
            let wm_class = connection
                .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 4096)
                .ok();
            with_pid.push((pid, utf8_name, wm_name, wm_class));
        }
        let mut windows = Vec::with_capacity(with_pid.len());
        let mut comm_by_pid: std::collections::HashMap<u32, Option<String>> =
            std::collections::HashMap::new();
        for (pid, utf8_name, wm_name, wm_class) in with_pid {
            let title = utf8_name
                .and_then(|c| c.reply().ok())
                .filter(|r| r.type_ == utf8)
                .map(|r| String::from_utf8_lossy(&r.value).into_owned())
                .or_else(|| {
                    wm_name
                        .and_then(|c| c.reply().ok())
                        .map(|r| String::from_utf8_lossy(&r.value).into_owned())
                });
            let class = wm_class.and_then(|c| c.reply().ok()).and_then(|r| {
                r.value
                    .split(|b| *b == 0)
                    .rfind(|v| !v.is_empty())
                    .map(|v| String::from_utf8_lossy(v).into_owned())
            });
            let app = class
                .clone()
                .or_else(|| {
                    comm_by_pid
                        .entry(pid)
                        .or_insert_with(|| {
                            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                                .ok()
                                .map(|s| s.trim().to_owned())
                        })
                        .clone()
                })
                .unwrap_or_default();
            windows.push(WindowInfo {
                pid,
                app,
                bundle_id: class,
                title,
            });
        }
        Ok(windows)
    }
}

#[test]
fn document_list_distinguishes_absent_hidden_and_incomplete_state() {
    let hidden = 17u32;
    let mut state = GetPropertyReply::default();
    assert!(not_hidden(&state, hidden));
    state.type_ = AtomEnum::ATOM.into();
    state.format = 32;
    state.value = 12u32.to_ne_bytes().to_vec();
    state.value_len = 1;
    assert!(not_hidden(&state, hidden));
    state.bytes_after = 4;
    assert!(!not_hidden(&state, hidden));
    state.bytes_after = 0;
    state.value.extend(hidden.to_ne_bytes());
    state.value_len = 2;
    assert!(!not_hidden(&state, hidden));
    state.format = 8;
    assert!(!not_hidden(&state, hidden));
}

#[test]
fn visual_context_only_accepts_a_complete_window_class() {
    assert_eq!(
        owner_class(b"instance\0ExampleEditor\0").as_deref(),
        Some("ExampleEditor")
    );
    for bytes in [
        b"private\0\0".as_slice(),
        b"private\0",
        b"private\0partial",
        b"a\0b\0c\0",
    ] {
        assert_eq!(owner_class(bytes), None);
    }
}
