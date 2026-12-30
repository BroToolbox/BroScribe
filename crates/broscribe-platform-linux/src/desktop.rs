use broscribe_platform::visual_context::{DocumentArea, WindowCandidate};
use broscribe_platform::{AxRect, Error, Result, WindowInfo, WindowInspector};
use x11rb::connection::Connection;
use x11rb::cookie::Cookie;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, GetPropertyReply, MapState, WindowClass};
use x11rb::protocol::{randr, res};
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

fn desktop(conn: &RustConnection, window: u32, name: &[u8]) -> Option<u32> {
    let atom = conn.intern_atom(true, name).ok()?.reply().ok()?.atom;
    if atom == x11rb::NONE {
        return None;
    }
    let reply = conn
        .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    if reply.type_ != u32::from(AtomEnum::CARDINAL) || reply.bytes_after != 0 {
        return None;
    }
    reply.value32()?.next()
}

// Inspect siblings, including override-redirect popups missing from the
// window manager's client list. Bounds here are relative to the parent.
fn siblings_clear(conn: &RustConnection, above: &[u32], crop: AxRect) -> Option<()> {
    let requests = above
        .iter()
        .map(|&id| {
            Some((
                conn.get_window_attributes(id).ok()?,
                conn.get_geometry(id).ok()?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    for (attributes, bounds) in requests {
        let attrs = attributes.reply().ok()?;
        if attrs.map_state != MapState::VIEWABLE || attrs.class == WindowClass::INPUT_ONLY {
            continue;
        }
        let g = bounds.reply().ok()?;
        let border = f64::from(g.border_width);
        if !crop.disjoint(AxRect {
            x: f64::from(g.x),
            y: f64::from(g.y),
            width: f64::from(g.width) + 2. * border,
            height: f64::from(g.height) + 2. * border,
        }) {
            return None;
        }
    }
    Some(())
}

// Translate the client to the parent's coordinates. If an ancestor
// clips any edge, it isn't safe to assume the client is fully displayed.
fn in_parent(frame: AxRect, client: Option<AxRect>) -> Option<AxRect> {
    let rect = match client {
        Some(r) => AxRect {
            x: frame.x + r.x,
            y: frame.y + r.y,
            ..r
        },
        None => frame,
    };
    frame.contains_rect(rect).then_some(rect)
}

// A logical RandR monitor can have no output, span several displays,
// or describe the whole panning area. Check the active scanout instead.
// Only accept an untransformed viewport at the same configuration.
fn connected_output(
    id: randr::Crtc,
    info: &randr::GetCrtcInfoReply,
    output: &randr::GetOutputInfoReply,
) -> bool {
    info.mode != x11rb::NONE
        && info.outputs.len() == 1
        && output.status == randr::SetConfig::SUCCESS
        && output.timestamp == info.timestamp
        && output.crtc == id
        && output.connection == randr::Connection::CONNECTED
}

fn fixed_bounds(
    info: &randr::GetCrtcInfoReply,
    pan: &randr::GetPanningReply,
    m: x11rb::protocol::render::Transform,
) -> Option<AxRect> {
    const ONE: i32 = 1 << 16; // Render uses signed 16.16 fixed point.
    (pan.status == randr::SetConfig::SUCCESS
        && pan.timestamp == info.timestamp
        && pan.width == 0
        && pan.height == 0
        && [m.matrix11, m.matrix22, m.matrix33] == [ONE; 3]
        && [
            m.matrix12, m.matrix13, m.matrix21, m.matrix23, m.matrix31, m.matrix32,
        ] == [0; 6])
        .then_some(AxRect {
            x: f64::from(info.x),
            y: f64::from(info.y),
            width: f64::from(info.width),
            height: f64::from(info.height),
        })
}

fn on_display(conn: &RustConnection, root: u32, rect: AxRect) -> Option<()> {
    let v = randr::query_version(conn, 1, 3).ok()?.reply().ok()?;
    if (v.major_version, v.minor_version) < (1, 3) {
        return None;
    }
    let screen = randr::get_screen_resources_current(conn, root)
        .ok()?
        .reply()
        .ok()?;
    if screen.crtcs.len() > 64 {
        return None;
    }
    let mut selected = None;
    for id in screen.crtcs {
        let c = randr::get_crtc_info(conn, id, screen.config_timestamp)
            .ok()?
            .reply()
            .ok()?;
        if c.status != randr::SetConfig::SUCCESS || c.timestamp != screen.timestamp {
            return None;
        }
        if c.mode == x11rb::NONE {
            continue;
        }
        // A translated secondary output can sample this window even if
        // its reported origin places it on the other side of the desktop.
        let pan = randr::get_panning(conn, id).ok()?;
        let transform = randr::get_crtc_transform(conn, id).ok()?;
        let bounds = fixed_bounds(
            &c,
            &pan.reply().ok()?,
            transform.reply().ok()?.current_transform,
        )?;
        if bounds.disjoint(rect) {
            continue;
        }
        if selected.is_some() || !bounds.contains_rect(rect) {
            return None;
        }
        selected = Some((id, c));
    }
    let (id, c) = selected?;
    // An unplugged display can retain its mode and assignment.
    let &[output] = c.outputs.as_slice() else {
        return None;
    };
    let output = randr::get_output_info(conn, output, screen.config_timestamp).ok()?;
    connected_output(id, &c, &output.reply().ok()?).then_some(())
}

fn clear_area(window: &WindowCandidate, area: DocumentArea) -> Option<()> {
    if is_wayland() || !has_x11_display() {
        return None;
    }
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let id = u32::try_from(window.window_id).ok()?;
    if local_pid(&conn, root, id)? != window.pid {
        return None;
    }
    let state = conn.intern_atom(false, b"_NET_WM_STATE").ok()?;
    let hidden = conn.intern_atom(false, b"_NET_WM_STATE_HIDDEN").ok()?;
    let flags = conn
        .get_property(false, id, state.reply().ok()?.atom, AtomEnum::ATOM, 0, 64)
        .ok()?;
    if !not_hidden(&flags.reply().ok()?, hidden.reply().ok()?.atom) {
        return None;
    }
    let active = desktop(&conn, root, b"_NET_CURRENT_DESKTOP")?;
    let assigned = desktop(&conn, id, b"_NET_WM_DESKTOP")?;
    if active == u32::MAX || (assigned != active && assigned != u32::MAX) {
        return None;
    }

    // A window manager can wrap a client in one or more decoration
    // windows. Climb the actual tree, checking clipping and stacking at
    // every level. Avoid 16-bit screen-coordinate translation on large roots.
    let mut child = id;
    let mut tree = conn.query_tree(child).ok()?.reply().ok()?;
    let mut client: Option<AxRect> = None;
    let mut budget = 4096_usize;
    for _ in 0..16 {
        let parent = tree.parent;
        let attrs = conn.get_window_attributes(child).ok()?;
        let geometry = conn.get_geometry(child).ok()?;
        let siblings = conn.query_tree(parent).ok()?;
        let attrs = attrs.reply().ok()?;
        let g = geometry.reply().ok()?;
        if g.root != root
            || attrs.class != WindowClass::INPUT_OUTPUT
            || attrs.map_state != MapState::VIEWABLE
        {
            return None;
        }
        let frame = AxRect {
            x: f64::from(g.x) + f64::from(g.border_width),
            y: f64::from(g.y) + f64::from(g.border_width),
            width: f64::from(g.width),
            height: f64::from(g.height),
        };
        let rect = in_parent(frame, client)?;
        client = Some(rect);
        tree = siblings.reply().ok()?;
        // QueryTree returns children from bottom to top.
        let pos = tree.children.iter().position(|&w| w == child)?;
        let above = &tree.children[pos + 1..];
        budget = budget.checked_sub(above.len())?;
        siblings_clear(&conn, above, area.project(rect, 1)?)?;
        if parent == root {
            on_display(&conn, root, rect)?;
            return (local_pid(&conn, root, id)? == window.pid).then_some(());
        }
        child = parent;
    }
    None
}

impl WindowInspector for LinuxWindowInspector {
    fn document_area_clear(&self, window: &WindowCandidate, area: DocumentArea) -> bool {
        clear_area(window, area).is_some()
    }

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
fn logical_screen_extent_is_not_a_visible_viewport() {
    let mut info = randr::GetCrtcInfoReply {
        mode: 1,
        x: 1920,
        width: 1920,
        height: 1080,
        outputs: vec![2],
        ..Default::default()
    };
    let pan = randr::GetPanningReply::default();
    let identity = x11rb::protocol::render::Transform {
        matrix11: 1 << 16,
        matrix22: 1 << 16,
        matrix33: 1 << 16,
        ..Default::default()
    };
    let mut output = randr::GetOutputInfoReply {
        crtc: 3,
        connection: randr::Connection::CONNECTED,
        ..Default::default()
    };
    assert!(connected_output(3, &info, &output));
    assert_eq!(fixed_bounds(&info, &pan, identity).unwrap().x, 1920.);
    let mut translated = identity;
    translated.matrix13 = -1920 * (1 << 16);
    assert!(fixed_bounds(&info, &pan, translated).is_none());
    assert!(
        fixed_bounds(
            &info,
            &randr::GetPanningReply { width: 2048, ..pan },
            identity
        )
        .is_none()
    );
    output.connection = randr::Connection::DISCONNECTED;
    assert!(!connected_output(3, &info, &output));
    output.connection = randr::Connection::CONNECTED;
    info.outputs.push(4);
    assert!(!connected_output(3, &info, &output));
    info.outputs.clear();
    assert!(!connected_output(3, &info, &output));
}

#[test]
fn nested_client_keeps_its_size_and_must_fit_each_frame() {
    let inner = AxRect {
        x: 4.,
        y: 22.,
        width: 640.,
        height: 480.,
    };
    let frame = AxRect {
        x: 32766.,
        y: -4.,
        width: 648.,
        height: 502.,
    };
    let client = in_parent(inner, None);
    assert_eq!(
        in_parent(frame, client),
        Some(AxRect {
            x: 32770.,
            y: 18.,
            ..inner
        })
    );
    assert!(
        in_parent(
            AxRect {
                height: 501.,
                ..frame
            },
            client
        )
        .is_none()
    );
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
