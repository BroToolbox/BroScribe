use std::os::fd::{AsRawFd as _, OwnedFd};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use broscribe_platform::dictation::native::{DeliveryGeneration, target_matches};
use broscribe_platform::{
    CopyReason, DeliveryOptions, DeliveryOutcome, DictationOutput, Error, Result, TargetApp,
};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::{Event, xtest};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::desktop::{has_x11_display, is_wayland};
use crate::dictation_policy::{CONTROL_L, MAX_CLIPBOARD_BYTES, RETURN, latin1};

use super::x11::{self, Keyboard, error};
use super::{poll, unsupported};

pub struct LinuxDictationOutput {
    x11: Mutex<Option<SelectionWorker>>,
    wayland: Mutex<Option<super::wayland::Clipboard>>,
}

impl Default for LinuxDictationOutput {
    fn default() -> Self {
        Self {
            x11: Mutex::new(None),
            wayland: Mutex::new(None),
        }
    }
}

static DELIVERY_GENERATION: DeliveryGeneration = DeliveryGeneration::new();
const ENTER: Duration = Duration::from_millis(40);
const SETTLE: Duration = Duration::from_millis(180);
const TRANSFER_TIMEOUT: Duration = Duration::from_millis(500);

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

fn active(conn: &RustConnection, at: Atoms, root: u32) -> Result<(u32, u32)> {
    let property = |id, atom, type_| -> Result<u32> {
        let reply = conn
            .get_property(false, id, atom, type_, 0, 1)
            .map_err(error)?
            .reply()
            .map_err(error)?;
        reply
            .value32()
            .and_then(|mut values| values.next())
            .filter(|value| *value != 0)
            .ok_or_else(|| unsupported("X11 foreground window has no usable process identity"))
    };
    let window = property(root, at._NET_ACTIVE_WINDOW, xproto::AtomEnum::WINDOW)?;
    let pid = property(window, at._NET_WM_PID, xproto::AtomEnum::CARDINAL)?;
    // EWMH can briefly lag input focus during a window switch. Verify actual
    // focus belongs to the expected top-level window before any injection.
    let mut focus = conn
        .get_input_focus()
        .map_err(error)?
        .reply()
        .map_err(error)?
        .focus;
    for _ in 0..32 {
        if focus == window {
            return Ok((window, pid));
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

fn target(window: u32, pid: u32, secure_input: bool) -> TargetApp {
    let app_name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|name| name.trim().to_owned())
        .unwrap_or_else(|_| format!("Process {pid}"));
    TargetApp {
        pid,
        bundle_id: None,
        window_id: Some(u64::from(window)),
        app_name,
        secure_input,
    }
}

impl DictationOutput for LinuxDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        check_session()?;
        let (conn, root) = x11::connect()?;
        let at = Atoms::new(&conn).map_err(error)?.reply().map_err(error)?;
        let (window, pid) = active(&conn, at, root)?;
        let password = crate::accessibility::focused_password(pid);
        if active(&conn, at, root)? != (window, pid) {
            return Err(unsupported(
                "X11 foreground changed while checking dictation focus",
            ));
        }
        Ok(target(window, pid, password.unwrap_or(false)))
    }

    fn is_secure_input(&self) -> Result<bool> {
        check_session()?;
        let (conn, root) = x11::connect()?;
        let at = Atoms::new(&conn).map_err(error)?.reply().map_err(error)?;
        let identity = active(&conn, at, root)?;
        let password = crate::accessibility::focused_password(identity.1)?;
        Ok(password && active(&conn, at, root)? == identity)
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
            let reason = if opts.paste {
                CopyReason::Unsupported
            } else {
                CopyReason::CopyOnlyMode
            };
            return Ok(DeliveryOutcome::Copied(reason));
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
    wait_for_text: Option<Instant>,
    restore_at: Option<Instant>,
    enter: Option<(Instant, TargetApp, u64)>,
}

impl Transfer {
    fn deadline(&self) -> Option<Instant> {
        self.enter
            .as_ref()
            .map(|(at, ..)| *at)
            .into_iter()
            .chain(self.restore_at)
            .min()
            .map(|at| self.wait_for_text.map_or(at, |timeout| timeout.max(at)))
    }
}

struct Selection {
    conn: RustConnection,
    root: u32,
    owner: u32,
    at: Atoms,
    current: Option<Transfer>,
}

impl Selection {
    fn new() -> Result<Self> {
        let (conn, root) = x11::connect()?;
        let at = Atoms::new(&conn).map_err(error)?.reply().map_err(error)?;
        let owner = conn.generate_id().map_err(error)?;
        conn.create_window(
            0,
            owner,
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
                if value.restore_at.is_some() {
                    value.previous.clone()
                } else {
                    Some(value.bytes.clone())
                }
            }));
        }
        // Use a fresh requestor so a late reply after timeout cannot satisfy a
        // later GetSelection conversion. X11 INCR snapshots are refused.
        let window = self.conn.generate_id().map_err(error)?;
        self.conn
            .create_window(
                0,
                window,
                self.root,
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

    fn focused(&self, target: &TargetApp) -> bool {
        active(&self.conn, self.at, self.root)
            .is_ok_and(|(win, pid)| target.pid == pid && target.window_id == Some(u64::from(win)))
    }

    fn post(&self, target: &TargetApp, generation: u64, keyboard: &Keyboard, keys: &[u8]) -> bool {
        DELIVERY_GENERATION
            .send_if_current(generation, || {
                if !self.owner().is_ok_and(|owner| owner == self.owner)
                    || !keyboard.modifiers_held(&self.conn).is_ok_and(|held| !held)
                    || !self.focused(target)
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
            .unwrap_or(false)
    }

    fn deliver(
        &mut self,
        mut text: Vec<u8>,
        opts: &DeliveryOptions,
        generation: u64,
    ) -> Result<DeliveryOutcome> {
        let identity = active(&self.conn, self.at, self.root);
        let pinned = identity
            .ok()
            .map(|(window, pid)| target(window, pid, false));
        let mut reason = if !opts.paste {
            Some(CopyReason::CopyOnlyMode)
        } else if pinned.as_ref().is_none_or(|target| {
            opts.expected_target
                .as_ref()
                .is_some_and(|expected| !target_matches(expected, target))
        }) {
            Some(CopyReason::TargetChanged)
        } else {
            None
        };
        if let Some(target) = &pinned {
            match self.focus_state(target, reason) {
                DeliveryOutcome::SavedOnlySecureField => {
                    return Ok(DeliveryOutcome::SavedOnlySecureField);
                }
                DeliveryOutcome::Copied(copy) => reason = Some(copy),
                DeliveryOutcome::Pasted => {}
            }
        }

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
        let previous = if reason.is_none() {
            self.snapshot(previous_owner)?
        } else {
            None
        };
        if !DELIVERY_GENERATION.current(generation) {
            return Err(unsupported("X11 dictation delivery was superseded"));
        }
        if let Some(target) = &pinned {
            match self.focus_state(target, reason) {
                DeliveryOutcome::SavedOnlySecureField => {
                    return Ok(DeliveryOutcome::SavedOnlySecureField);
                }
                DeliveryOutcome::Copied(copy) => reason = Some(copy),
                DeliveryOutcome::Pasted => {}
            }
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
        self.claim(previous_owner, self.owner)?;
        self.current = Some(Transfer {
            bytes: text,
            previous,
            secret: reason.is_none(),
            wait_for_text: None,
            restore_at: None,
            enter: None,
        });
        if let Some(reason) = reason {
            return Ok(DeliveryOutcome::Copied(reason));
        }
        let target = pinned.expect("X11 paste target verified");
        let (keyboard, ctrl, v) = paste.expect("XTEST paste keycodes checked");
        let mut state = self.focus_state(&target, None);
        if state == DeliveryOutcome::Pasted && !self.post(&target, generation, keyboard, &[ctrl, v])
        {
            if self.owner()? != self.owner {
                return Err(unsupported(
                    "X11 clipboard changed before dictation could paste",
                ));
            }
            state = if self.focused(&target) {
                DeliveryOutcome::Copied(CopyReason::PasteUnavailable)
            } else {
                DeliveryOutcome::Copied(CopyReason::TargetChanged)
            };
        }
        match state {
            DeliveryOutcome::SavedOnlySecureField => self.restore()?,
            DeliveryOutcome::Copied(_) => {
                let transfer = self.current.as_mut().expect("X11 clipboard is owned");
                transfer.secret = false;
                if append_space {
                    transfer.bytes.pop();
                }
            }
            DeliveryOutcome::Pasted => {
                let transfer = self.current.as_mut().expect("X11 clipboard is owned");
                let now = Instant::now();
                transfer.wait_for_text = Some(now + TRANSFER_TIMEOUT);
                transfer.restore_at = opts.keep_clipboard.then_some(now + SETTLE);
                transfer.enter = opts
                    .press_enter
                    .then_some((now + ENTER, target, generation));
            }
        }
        Ok(state)
    }

    fn focus_state(&self, target: &TargetApp, reason: Option<CopyReason>) -> DeliveryOutcome {
        let password = crate::accessibility::focused_password(target.pid);
        if !self.focused(target) {
            return DeliveryOutcome::Copied(if reason == Some(CopyReason::CopyOnlyMode) {
                CopyReason::CopyOnlyMode
            } else {
                CopyReason::TargetChanged
            });
        }
        if matches!(password, Ok(true)) {
            return DeliveryOutcome::SavedOnlySecureField;
        }
        reason
            .or_else(|| password.is_err().then_some(CopyReason::PasteUnavailable))
            .map_or(DeliveryOutcome::Pasted, DeliveryOutcome::Copied)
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

    fn answer(&mut self, request: xproto::SelectionRequestEvent) {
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
                    if latin1(&transfer.bytes).is_some() {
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
        if written
            && notified
            && (request.target == self.at.UTF8_STRING
                || request.target == u32::from(xproto::AtomEnum::STRING))
            && let Some(transfer) = self.current.as_mut()
        {
            transfer.wait_for_text = None;
        }
    }

    fn restore(&mut self) -> Result<()> {
        let old = self.current.take().and_then(|transfer| transfer.previous);
        if self.owner()? == self.owner {
            if let Some(bytes) = old {
                self.current = Some(Transfer {
                    bytes,
                    previous: None,
                    secret: true,
                    wait_for_text: None,
                    restore_at: None,
                    enter: None,
                });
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
        if transfer
            .wait_for_text
            .is_some_and(|deadline| now < deadline)
        {
            return Ok(());
        }
        if transfer.wait_for_text.take().is_some() {
            // A target that never requests text must not receive a Return.
            transfer.enter = None;
        }
        if transfer.enter.as_ref().is_some_and(|(at, ..)| now >= *at) {
            let (_, target, generation) = transfer.enter.take().expect("due Return");
            if DELIVERY_GENERATION.current(generation)
                && self.focused(&target)
                && crate::accessibility::focused_password(target.pid)
                    .is_ok_and(|password| !password)
                && let Ok(keyboard) = Keyboard::read(&self.conn)
                && let Some(key) = keyboard.code(RETURN)
            {
                self.post(&target, generation, &keyboard, &[key]);
            }
        }
        if self
            .current
            .as_ref()
            .and_then(|transfer| transfer.restore_at)
            .is_some_and(|at| now >= at)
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
            let deadline = self.current.as_ref().and_then(Transfer::deadline);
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
