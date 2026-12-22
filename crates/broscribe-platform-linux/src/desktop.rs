use broscribe_platform::{Error, Result, WindowInfo, WindowInspector};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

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

impl WindowInspector for LinuxWindowInspector {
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
        let list = connection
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
            .map_err(|e| crate::platform_error("reading X11 windows", e))?;
        // Pipeline all per-window property queries across windows (2 RTTs total
        // instead of 4×N serial RTTs), preserving original client-list order.
        let win_ids: Vec<u32> = list.value32().into_iter().flatten().collect();
        let pid_cookies: Vec<_> = win_ids
            .into_iter()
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
