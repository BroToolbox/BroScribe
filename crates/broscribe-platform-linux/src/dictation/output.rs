use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use broscribe_platform::dictation::native::DeliveryGeneration;
use broscribe_platform::{
    CopyReason, DeliveryOptions, DeliveryOutcome, DictationOutput, Error, Result, TargetApp,
};
use futures::{FutureExt, executor::block_on};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::{Event, res, xtest};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::desktop::{has_x11_display, is_wayland};
use crate::dictation_policy::{
    CONTROL_L, Field, Focus, MAX_CLIPBOARD_BYTES, RETURN, TransferTiming, delivery_state, latin1,
};

use super::x11::{self, Keyboard, error};
use super::{poll, unsupported};

#[derive(Default)]
pub struct LinuxDictationOutput {
    x11: Mutex<Option<SelectionWorker>>,
    wayland: Mutex<Option<super::wayland::Clipboard>>,
}

static DELIVERY_GENERATION: DeliveryGeneration = DeliveryGeneration::new();

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_WM_PID,
        CLIPBOARD,
        UTF8_STRING,
        TARGETS,
        PASSWORD_MANAGER_HINT: b"x-kde-passwordManagerHint",
        BROSCRIBE_DICTATION_CLIPBOARD,
    }
}

fn check_session() -> Result<()> {
    if is_wayland() {
        return Err(unsupported(
            "Wayland does not expose the foreground dictation target",
        ));
    }
    if !has_x11_display() {
        return Err(unsupported(
            "dictation output requires a graphical Linux session",
        ));
    }
    Ok(())
}

fn active(conn: &RustConnection, at: Atoms, root: u32, mut focus: u32) -> Result<u32> {
    let reply = conn
        .get_property(
            false,
            root,
            at._NET_ACTIVE_WINDOW,
            xproto::AtomEnum::WINDOW,
            0,
            1,
        )
        .map_err(error)?
        .reply()
        .map_err(error)?;
    let window = reply
        .value32()
        .and_then(|mut values| values.next())
        .filter(|&value| value > 1 && value != root)
        .ok_or_else(|| unsupported("X11 has no active window"))?;
    // EWMH can briefly lag input focus during a window switch. Verify actual
    // focus belongs to the expected top-level window before any injection.
    for _ in 0..32 {
        if focus == window {
            return Ok(window);
        }
        if focus <= 1 || focus == root {
            break;
        }
        focus = conn
            .query_tree(focus)
            .map_err(error)?
            .reply()
            .map_err(error)?
            .parent;
    }
    Err(unsupported(
        "X11 keyboard focus changed while checking the target",
    ))
}

fn input_focus(conn: &RustConnection) -> Result<u32> {
    Ok(conn
        .get_input_focus()
        .map_err(error)?
        .reply()
        .map_err(error)?
        .focus)
}

// Key delivery and selection receipts need the server's local client PID.
// A client-supplied property is only a hint for password detection.
fn local_pid(conn: &RustConnection, root: u32, window: u32) -> Option<u32> {
    if window <= 1 || window == root {
        return None;
    }
    let mask = res::ClientIdMask::LOCAL_CLIENT_PID;
    let reply = res::query_client_ids(
        conn,
        &[res::ClientIdSpec {
            client: window,
            mask,
        }],
    )
    .ok()?
    .reply()
    .ok()?;
    reply.ids.iter().find_map(|id| {
        id.spec
            .mask
            .contains(mask)
            .then(|| id.value.first().copied().filter(|&pid| pid != 0))
            .flatten()
    })
}

fn declared_pid(conn: &RustConnection, at: Atoms, root: u32, mut window: u32) -> Option<u32> {
    // Older servers may lack XRes 1.2. Toolkits can create focus windows
    // below the window that declares the client's PID.
    for _ in 0..32 {
        if window <= 1 || window == root {
            break;
        }
        let reply = conn
            .get_property(
                false,
                window,
                at._NET_WM_PID,
                xproto::AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?;
        if let Some(pid) = reply
            .value32()
            .and_then(|mut values| values.next())
            .filter(|&pid| pid != 0)
        {
            return Some(pid);
        }
        window = conn.query_tree(window).ok()?.reply().ok()?.parent;
    }
    None
}

fn observe(conn: &RustConnection, at: Atoms, root: u32) -> Result<Focus> {
    let keyboard = input_focus(conn)?;
    let pid = local_pid(conn, root, keyboard);
    // Refuse keys for another user or an embedded keyboard client
    // whose PID differs from the top-level window owner.
    let window = pid.and_then(|pid| {
        let window = active(conn, at, root, keyboard).ok()?;
        if keyboard != window && local_pid(conn, root, window) != Some(pid) {
            return None;
        }
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        (std::fs::metadata(format!("/proc/{pid}")).ok()?.uid() == uid).then_some(window)
    });
    Ok(Focus {
        keyboard,
        pid: pid.or_else(|| declared_pid(conn, at, root, keyboard)),
        window,
    })
}

// Qt can synchronously ask the new selection owner for formats on the
// same thread that must answer AT-SPI. Keep the focus deadline running.
async fn serve_while_checking<F: Future>(check: F, mut service: impl FnMut()) -> F::Output {
    let check = check.fuse();
    futures::pin_mut!(check);
    loop {
        futures::select_biased! {
            result = check => return result,
            _ = async_io::Timer::after(Duration::from_millis(4)).fuse() => service(),
        }
    }
}

impl DictationOutput for LinuxDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        self.capture_target_at(Instant::now())
    }

    fn capture_target_at(&self, triggered: Instant) -> Result<TargetApp> {
        let release = super::hotkey::take_toggle_release(triggered)?;
        check_session()?;
        let (conn, root) = x11::connect()?;
        let at = Atoms::new(&conn).map_err(error)?.reply().map_err(error)?;
        let focus = observe(&conn, at, root)?;
        let mut target = focus
            .target(|pid| {
                // Our own window is copy-only. This UI thread must return to
                // process FocusIn, so waiting here cannot recover its focus.
                let release = release.filter(|_| pid != std::process::id());
                block_on(crate::accessibility::focused_field(pid, release)).unwrap_or(Field::Other)
            })
            .ok_or_else(|| unsupported("X11 keyboard focus has no process"))?;
        let pid = target.pid;
        target.app_name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|name| name.trim().to_owned())
            .unwrap_or_else(|_| format!("Process {pid}"));
        if observe(&conn, at, root).ok() != Some(focus) {
            target.control = None;
            target.secure_input = true;
        }
        Ok(target)
    }

    fn is_secure_input(&self) -> Result<bool> {
        check_session()?;
        let (conn, root) = x11::connect()?;
        let at = Atoms::new(&conn).map_err(error)?.reply().map_err(error)?;
        let focus = observe(&conn, at, root)?;
        let pid = focus
            .pid
            .ok_or_else(|| unsupported("X11 keyboard focus has no process"))?;
        let field = block_on(crate::accessibility::focused_field(pid, None))?;
        Ok(matches!(field, Field::Protected) || observe(&conn, at, root).ok() != Some(focus))
    }

    fn deliver(&self, text: &str, opts: &DeliveryOptions) -> Result<DeliveryOutcome> {
        let generation = DELIVERY_GENERATION.begin();
        if opts
            .expected_target
            .as_ref()
            .is_some_and(|target| target.secure_input)
        {
            return Ok(DeliveryOutcome::SavedOnlySecureField);
        }
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(unsupported("dictation exceeds the Linux clipboard limit"));
        }
        if is_wayland() {
            let mut clipboard = self.wayland.lock().unwrap_or_else(|e| e.into_inner());
            if !DELIVERY_GENERATION.current(generation) {
                return Err(unsupported("Wayland dictation delivery was superseded"));
            }
            *clipboard = Some(super::wayland::Clipboard::copy(text.to_owned())?);
            // Wayland also prevents capturing the target, so the caller has
            // already disabled paste. Only it knows if copy was intentional.
            return Ok(DeliveryOutcome::Copied(CopyReason::Unsupported));
        }
        check_session()?;
        let mut worker = self.x11.lock().unwrap_or_else(|e| e.into_inner());
        if worker
            .as_ref()
            .is_none_or(|worker| worker.worker.as_ref().is_some_and(JoinHandle::is_finished))
        {
            *worker = Some(SelectionWorker::start()?);
        }
        let (reply, result) = mpsc::sync_channel(1);
        let selection = worker.as_ref().expect("X11 worker started");
        selection
            .commands
            .as_ref()
            .expect("X11 worker sender")
            .send(Command {
                text: text.as_bytes().to_vec(),
                opts: opts.clone(),
                generation,
                reply,
            })
            .map_err(|_| unsupported("X11 clipboard owner stopped"))?;
        poll::wake(selection.wake.as_ref().expect("X11 worker wake pipe"));
        drop(worker);
        result
            .recv()
            .map_err(|_| unsupported("X11 clipboard owner stopped"))?
    }
}

struct Command {
    text: Vec<u8>,
    opts: DeliveryOptions,
    generation: u64,
    reply: mpsc::SyncSender<Result<DeliveryOutcome>>,
}

struct SelectionWorker {
    commands: Option<mpsc::Sender<Command>>,
    wake: Option<OwnedFd>,
    worker: Option<JoinHandle<()>>,
}

impl SelectionWorker {
    fn start() -> Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let (read, write) = poll::pipe().map_err(error)?;
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("dictation-clipboard".into())
            .spawn(move || match Selection::new() {
                Ok(mut selection) if ready.send(Ok(())).is_ok() => selection.run(receiver, &read),
                Err(e) => {
                    ready.send(Err(e)).ok();
                }
                Ok(_) => {}
            })
            .map_err(|e| Error::io("starting X11 dictation clipboard", e))?;
        let worker = Self {
            commands: Some(commands),
            wake: Some(write),
            worker: Some(worker),
        };
        started
            .recv()
            .map_err(|_| unsupported("X11 clipboard owner stopped"))??;
        Ok(worker)
    }
}

impl Drop for SelectionWorker {
    fn drop(&mut self) {
        self.commands.take();
        self.wake.take();
        if let Some(worker) = self.worker.take() {
            worker.join().ok();
        }
    }
}

struct Transfer {
    bytes: Vec<u8>,
    previous: Option<Vec<u8>>,
    secret: bool,
    target_pid: Option<u32>,
    timing: TransferTiming,
    enter: Option<(DeliveryOptions, u64)>,
}

impl Transfer {
    fn private(bytes: Vec<u8>, previous: Option<Vec<u8>>) -> Self {
        Self {
            bytes,
            previous,
            secret: true,
            target_pid: None,
            timing: TransferTiming::default(),
            enter: None,
        }
    }
}

struct Selection {
    conn: RustConnection,
    root: u32,
    owner: u32,
    at: Atoms,
    current: Option<Transfer>,
}

fn input_window(conn: &RustConnection, root: u32) -> Result<u32> {
    let window = conn.generate_id().map_err(error)?;
    conn.create_window(
        0,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        xproto::WindowClass::INPUT_ONLY,
        0,
        &xproto::CreateWindowAux::new(),
    )
    .map_err(error)?
    .check()
    .map_err(error)?;
    Ok(window)
}

impl Selection {
    fn new() -> Result<Self> {
        let (conn, root) = x11::connect()?;
        let at = Atoms::new(&conn).map_err(error)?.reply().map_err(error)?;
        let owner = input_window(&conn, root)?;
        Ok(Self {
            conn,
            root,
            owner,
            at,
            current: None,
        })
    }

    fn owner(&self) -> Result<u32> {
        Ok(self
            .conn
            .get_selection_owner(self.at.CLIPBOARD)
            .map_err(error)?
            .reply()
            .map_err(error)?
            .owner)
    }

    fn snapshot(&mut self, owner: u32) -> Result<Option<Vec<u8>>> {
        if owner == x11rb::NONE {
            return Ok(None);
        }
        if owner == self.owner {
            return Ok(self.current.as_ref().and_then(|value| {
                if value.timing.is_transient() {
                    value.previous.clone()
                } else {
                    Some(value.bytes.clone())
                }
            }));
        }
        // Use a fresh requestor so a late reply after timeout cannot satisfy a
        // later GetSelection conversion. X11 INCR snapshots are refused.
        let window = input_window(&self.conn, self.root)?;
        let result = self.read_utf8(window);
        if let Ok(cookie) = self.conn.destroy_window(window) {
            cookie.ignore_error();
            self.conn.flush().ok();
        }
        result
    }

    fn read_utf8(&mut self, window: u32) -> Result<Option<Vec<u8>>> {
        let selection = self.at.CLIPBOARD;
        let utf8 = self.at.UTF8_STRING;
        let property = self.at.BROSCRIBE_DICTATION_CLIPBOARD;
        self.conn
            .convert_selection(window, selection, utf8, property, x11rb::CURRENT_TIME)
            .map_err(error)?
            .check()
            .map_err(error)?;
        let deadline = Instant::now() + Duration::from_millis(120);
        while Instant::now() < deadline {
            match self.conn.poll_for_event().map_err(error)? {
                Some(Event::SelectionNotify(event))
                    if event.requestor == window
                        && event.selection == selection
                        && event.target == utf8 =>
                {
                    if event.property == x11rb::NONE {
                        return Ok(None);
                    }
                    let reply = self
                        .conn
                        .get_property(
                            true,
                            window,
                            property,
                            xproto::AtomEnum::ANY,
                            0,
                            (MAX_CLIPBOARD_BYTES / 4) as u32,
                        )
                        .map_err(error)?
                        .reply()
                        .map_err(error)?;
                    if reply.type_ != utf8
                        || reply.format != 8
                        || reply.bytes_after != 0
                        || std::str::from_utf8(&reply.value).is_err()
                    {
                        return Ok(None);
                    }
                    return Ok(Some(reply.value));
                }
                Some(event) => self.event(event)?,
                None => {
                    let (events, _) = poll::wait(
                        self.conn.stream().as_raw_fd(),
                        libc::POLLIN,
                        None,
                        Some(deadline),
                    )
                    .map_err(error)?;
                    if events != 0 && events & libc::POLLIN == 0 {
                        return Err(unsupported("X11 clipboard connection closed"));
                    }
                }
            }
        }
        Ok(None)
    }

    fn claim(&self, previous: u32, new: u32) -> Result<()> {
        self.conn
            .grab_server()
            .map_err(error)?
            .check()
            .map_err(error)?;
        let result = (|| {
            if self.owner()? != previous {
                return Err(unsupported(
                    "X11 clipboard owner changed during dictation delivery",
                ));
            }
            self.conn
                .set_selection_owner(new, self.at.CLIPBOARD, x11rb::CURRENT_TIME)
                .map_err(error)?
                .check()
                .map_err(error)?;
            if self.owner()? != new {
                return Err(unsupported("X11 clipboard ownership was refused"));
            }
            Ok(())
        })();
        self.conn
            .ungrab_server()
            .map_err(error)?
            .check()
            .map_err(error)?;
        result
    }

    fn post(
        &self,
        focus: Focus,
        generation: u64,
        keyboard: &Keyboard,
        keys: &[u8],
    ) -> Option<bool> {
        DELIVERY_GENERATION.send_if_current(generation, || {
            if !self.owner().is_ok_and(|owner| owner == self.owner)
                || !keyboard.modifiers_held(&self.conn).is_ok_and(|held| !held)
                || observe(&self.conn, self.at, self.root).ok() != Some(focus)
                || input_focus(&self.conn).ok() != Some(focus.keyboard)
            {
                return false;
            }
            let send = |event, key| {
                xtest::fake_input(&self.conn, event, key, 0, self.root, 0, 0, 0)
                    .is_ok_and(|cookie| cookie.check().is_ok())
            };
            let pressed = keys
                .iter()
                .take_while(|&&key| send(xproto::KEY_PRESS_EVENT, key))
                .count();
            let mut released = true;
            for &key in keys[..pressed].iter().rev() {
                released &= send(xproto::KEY_RELEASE_EVENT, key);
            }
            pressed == keys.len() && released
        })
    }

    fn deliver(
        &mut self,
        mut text: Vec<u8>,
        opts: &DeliveryOptions,
        generation: u64,
    ) -> Result<DeliveryOutcome> {
        let mut reason = match self.focus_state(opts, None, false)?.1 {
            DeliveryOutcome::SavedOnlySecureField => {
                return Ok(DeliveryOutcome::SavedOnlySecureField);
            }
            DeliveryOutcome::Copied(copy) => Some(copy),
            DeliveryOutcome::Pasted => None,
        };

        let keyboard = if reason.is_none()
            && self
                .conn
                .extension_information(xtest::X11_EXTENSION_NAME)
                .map_err(error)?
                .is_some()
        {
            Keyboard::read(&self.conn).ok()
        } else {
            None
        };
        let paste = keyboard.as_ref().and_then(|keyboard| {
            Some((
                keyboard,
                keyboard.code(CONTROL_L)?,
                keyboard.code(u32::from(b'v'))?,
            ))
        });
        if paste.is_none() && reason.is_none() {
            reason = Some(CopyReason::PasteUnavailable);
        }

        let previous_owner = self.owner()?;
        // Both paste and copy can encounter a secure focus change after claiming.
        let previous = self.snapshot(previous_owner)?;
        match self.focus_state(opts, reason, false)?.1 {
            DeliveryOutcome::SavedOnlySecureField => {
                return Ok(DeliveryOutcome::SavedOnlySecureField);
            }
            DeliveryOutcome::Copied(copy) => reason = Some(copy),
            DeliveryOutcome::Pasted => {}
        }
        let append_space = reason.is_none()
            && opts.trailing_space
            && std::str::from_utf8(&text).is_ok_and(|text| !text.ends_with(char::is_whitespace));
        if append_space {
            if text.len() == MAX_CLIPBOARD_BYTES {
                return Err(unsupported("dictation exceeds the Linux clipboard limit"));
            }
            text.push(b' ');
        }
        if !DELIVERY_GENERATION.current(generation) {
            return Err(unsupported("X11 dictation delivery was superseded"));
        }
        self.claim(previous_owner, self.owner)?;
        // During the final focus check answer format queries only.
        self.current = Some(Transfer::private(text, previous));

        let resolved = (|| {
            let (focus, state) = self.focus_state(opts, reason, true)?;
            if state != DeliveryOutcome::Pasted {
                return Ok(state);
            }
            let (keyboard, ctrl, v) = paste.expect("XTEST paste keycodes checked");
            match self.post(focus, generation, keyboard, &[ctrl, v]) {
                None => Err(unsupported("X11 dictation delivery was superseded")),
                Some(true) => Ok(DeliveryOutcome::Pasted),
                Some(false) => {
                    if self.owner()? != self.owner {
                        return Err(unsupported(
                            "X11 clipboard changed before dictation could paste",
                        ));
                    }
                    Ok(self
                        .focus_state(opts, Some(CopyReason::PasteUnavailable), true)?
                        .1)
                }
            }
        })();
        match &resolved {
            Ok(DeliveryOutcome::SavedOnlySecureField) => self.restore()?,
            Ok(DeliveryOutcome::Copied(_)) => {
                let published = DELIVERY_GENERATION
                    .send_if_current(generation, || {
                        // Let managers that saw the provisional secret hint request
                        // formats again, but never reclaim a newer owner's selection.
                        self.claim(self.owner, self.owner)?;
                        let transfer = self.current.as_mut().expect("X11 clipboard is owned");
                        transfer.secret = false;
                        transfer.previous = None;
                        if append_space {
                            transfer.bytes.pop();
                        }
                        Ok(())
                    })
                    .unwrap_or_else(|| Err(unsupported("X11 dictation delivery was superseded")));
                if let Err(error) = published {
                    self.restore()?;
                    return Err(error);
                }
            }
            Ok(DeliveryOutcome::Pasted) => {
                let transfer = self.current.as_mut().expect("X11 clipboard is owned");
                transfer.target_pid = opts.expected_target.as_ref().map(|t| t.pid);
                transfer.timing = TransferTiming::awaiting_text(
                    Instant::now(),
                    opts.press_enter,
                    opts.keep_clipboard,
                );
                transfer.enter = opts.press_enter.then(|| (opts.clone(), generation));
            }
            Err(_) => self.restore()?,
        }
        resolved
    }

    fn focus_state(
        &self,
        opts: &DeliveryOptions,
        reason: Option<CopyReason>,
        pending: bool,
    ) -> Result<(Focus, DeliveryOutcome)> {
        delivery_state(
            opts,
            reason,
            || observe(&self.conn, self.at, self.root),
            |pid| {
                let check = crate::accessibility::focused_field(pid, None);
                if pending {
                    block_on(serve_while_checking(check, || {
                        // Bound work per tick so a flood cannot starve the probe.
                        for _ in 0..8 {
                            let Ok(Some(event)) = self.conn.poll_for_event() else {
                                break;
                            };
                            if let Event::SelectionRequest(request) = event {
                                self.reply(request, true);
                            }
                        }
                    }))
                } else {
                    block_on(check)
                }
                .unwrap_or(Field::Other)
            },
        )
    }

    fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::SelectionClear(event) if event.selection == self.at.CLIPBOARD => {
                if self.owner()? != self.owner {
                    self.current = None;
                }
            }
            Event::SelectionRequest(request) => self.answer(request),
            _ => {}
        }
        Ok(())
    }

    fn reply(&self, request: xproto::SelectionRequestEvent, formats_only: bool) -> bool {
        let property = if request.property == x11rb::NONE {
            request.target
        } else {
            request.property
        };
        let written = self
            .current
            .as_ref()
            .filter(|_| request.selection == self.at.CLIPBOARD)
            .is_some_and(|transfer| {
                if request.target == self.at.TARGETS {
                    let mut targets = vec![self.at.TARGETS, self.at.UTF8_STRING];
                    if transfer.secret {
                        targets.push(self.at.PASSWORD_MANAGER_HINT);
                    }
                    if !formats_only && latin1(&transfer.bytes).is_some() {
                        targets.push(xproto::AtomEnum::STRING.into());
                    }
                    return self
                        .conn
                        .change_property32(
                            xproto::PropMode::REPLACE,
                            request.requestor,
                            property,
                            xproto::AtomEnum::ATOM,
                            &targets,
                        )
                        .is_ok_and(|cookie| cookie.check().is_ok());
                }
                if formats_only && request.target != self.at.PASSWORD_MANAGER_HINT {
                    return false;
                }
                let latin;
                let bytes = if request.target == self.at.UTF8_STRING {
                    &transfer.bytes
                } else if request.target == self.at.PASSWORD_MANAGER_HINT && transfer.secret {
                    return self
                        .conn
                        .change_property8(
                            xproto::PropMode::REPLACE,
                            request.requestor,
                            property,
                            self.at.UTF8_STRING,
                            b"secret",
                        )
                        .is_ok_and(|cookie| cookie.check().is_ok());
                } else if request.target == u32::from(xproto::AtomEnum::STRING) {
                    let Some(value) = latin1(&transfer.bytes) else {
                        return false;
                    };
                    latin = value;
                    &latin
                } else {
                    return false;
                };
                let max_chunk = self.conn.maximum_request_bytes().saturating_sub(64);
                if max_chunk == 0 {
                    return false;
                }
                let write = |mode, bytes: &[u8]| {
                    self.conn
                        .change_property8(mode, request.requestor, property, request.target, bytes)
                        .is_ok_and(|cookie| cookie.check().is_ok())
                };
                write(xproto::PropMode::REPLACE, &[])
                    && bytes
                        .chunks(max_chunk)
                        .all(|chunk| write(xproto::PropMode::APPEND, chunk))
            });
        let response = xproto::SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if written { property } else { x11rb::NONE },
        };
        let notified = self
            .conn
            .send_event(
                false,
                request.requestor,
                xproto::EventMask::NO_EVENT,
                response,
            )
            .is_ok_and(|cookie| cookie.check().is_ok());
        written && notified
    }

    fn answer(&mut self, request: xproto::SelectionRequestEvent) {
        if self.reply(request, false)
            && (request.target == self.at.UTF8_STRING
                || request.target == u32::from(xproto::AtomEnum::STRING))
            && let Some(transfer) = self.current.as_mut()
            && transfer.timing.wait_for_text.is_some()
        {
            let pid = local_pid(&self.conn, self.root, request.requestor);
            transfer
                .timing
                .confirm_text(Instant::now(), transfer.target_pid, pid);
        }
    }

    fn restore(&mut self) -> Result<()> {
        let old = self.current.take().and_then(|transfer| transfer.previous);
        if self.owner()? == self.owner {
            if let Some(bytes) = old {
                self.current = Some(Transfer::private(bytes, None));
            } else {
                self.claim(self.owner, x11rb::NONE)?;
            }
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        let Some(transfer) = self.current.as_mut() else {
            return Ok(());
        };
        let enter_due = transfer.timing.take_enter(now);
        if transfer.timing.wait_for_text.is_none() {
            let enter = transfer
                .enter
                .take_if(|_| enter_due || transfer.timing.restore_due(now));
            if enter_due
                && let Some((opts, generation)) = enter
                && DELIVERY_GENERATION.current(generation)
                && let Ok(keyboard) = Keyboard::read(&self.conn)
                && let Some(key) = keyboard.code(RETURN)
                && let Ok((focus, DeliveryOutcome::Pasted)) = self.focus_state(&opts, None, false)
            {
                self.post(focus, generation, &keyboard, &[key]);
            }
        }
        if self
            .current
            .as_ref()
            .is_some_and(|transfer| transfer.timing.restore_due(now))
        {
            self.drain_events()?;
            self.restore()?;
        }
        Ok(())
    }

    fn drain_events(&mut self) -> Result<()> {
        while let Some(event) = self.conn.poll_for_event().map_err(error)? {
            self.event(event)?;
        }
        Ok(())
    }

    fn run(&mut self, commands: mpsc::Receiver<Command>, wake: &OwnedFd) {
        loop {
            if !poll::drain(wake) {
                return;
            }
            if self.drain_events().is_err() {
                return;
            }
            self.tick().ok();
            match commands.try_recv() {
                Ok(command) => {
                    let result = self.deliver(command.text, &command.opts, command.generation);
                    command.reply.send(result).ok();
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let deadline = self
                .current
                .as_ref()
                .and_then(|transfer| transfer.timing.deadline());
            match poll::wait(
                self.conn.stream().as_raw_fd(),
                libc::POLLIN,
                Some(wake),
                deadline,
            ) {
                Ok((events, _)) if events == 0 || events & libc::POLLIN != 0 => {}
                _ => return,
            }
        }
    }
}
