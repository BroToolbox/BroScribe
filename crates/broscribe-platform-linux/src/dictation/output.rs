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

use super::unsupported;
use super::x11::{self, Keyboard, error};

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
const TICK: Duration = Duration::from_millis(5);

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_WM_PID,
        CLIPBOARD,
        UTF8_STRING,
        TARGETS,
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

fn capture(conn: &RustConnection, at: Atoms, root: u32) -> Result<TargetApp> {
    let (window, pid) = active(conn, at, root)?;
    let secure_input = crate::accessibility::focused_password(pid).unwrap_or(true);
    if active(conn, at, root)? != (window, pid) {
        return Err(unsupported(
            "X11 foreground changed while checking dictation focus",
        ));
    }
    let app_name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|name| name.trim().to_owned())
        .unwrap_or_else(|_| format!("Process {pid}"));
    Ok(TargetApp {
        pid,
        bundle_id: None,
        window_id: Some(u64::from(window)),
        app_name,
        secure_input,
    })
}

impl DictationOutput for LinuxDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        check_session()?;
        let (conn, root) = x11::connect()?;
        let at = Atoms::new(&conn).map_err(error)?.reply().map_err(error)?;
        capture(&conn, at, root)
    }

    fn is_secure_input(&self) -> Result<bool> {
        self.capture_target().map(|target| target.secure_input)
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
        worker
            .as_ref()
            .expect("X11 worker started")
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
    worker: Option<JoinHandle<()>>,
}

impl SelectionWorker {
    fn start() -> Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("dictation-clipboard".into())
            .spawn(move || match Selection::new() {
                Ok(mut selection) if ready.send(Ok(())).is_ok() => selection.run(receiver),
                Err(e) => {
                    ready.send(Err(e)).ok();
                }
                Ok(_) => {}
            })
            .map_err(|e| Error::io("starting X11 dictation clipboard", e))?;
        let worker = Self {
            commands: Some(commands),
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
        if let Some(worker) = self.worker.take() {
            worker.join().ok();
        }
    }
}

struct Transfer {
    bytes: Vec<u8>,
    previous: Option<Vec<u8>>,
    restore_at: Option<Instant>,
    enter: Option<(Instant, TargetApp, u64)>,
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
                        return Err(unsupported(
                            "X11 clipboard does not have a bounded UTF-8 snapshot",
                        ));
                    }
                    return Ok(Some(reply.value));
                }
                Some(event) => self.event(event)?,
                None => thread::sleep(TICK),
            }
        }
        Err(unsupported(
            "X11 clipboard owner did not supply a UTF-8 snapshot",
        ))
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

    fn post(&self, target: &TargetApp, generation: u64, keys: &[u8]) -> bool {
        DELIVERY_GENERATION
            .send_if_current(generation, || {
                if !self.focused(target) || !self.owner().is_ok_and(|owner| owner == self.owner) {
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
        let target = capture(&self.conn, self.at, self.root)?;
        if target.secure_input {
            return Ok(DeliveryOutcome::SavedOnlySecureField);
        }
        let mut reason = if !opts.paste {
            Some(CopyReason::CopyOnlyMode)
        } else if opts
            .expected_target
            .as_ref()
            .is_some_and(|expected| !target_matches(expected, &target))
        {
            Some(CopyReason::TargetChanged)
        } else {
            None
        };
        let keyboard = Keyboard::read(&self.conn)?;
        let keycodes = keyboard.code(CONTROL_L).zip(keyboard.code(u32::from(b'v')));
        if reason.is_none()
            && (keycodes.is_none()
                || self
                    .conn
                    .extension_information(xtest::X11_EXTENSION_NAME)
                    .map_err(error)?
                    .is_none())
        {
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
        if crate::accessibility::focused_password(target.pid).unwrap_or(true)
            || !self.focused(&target)
        {
            return Ok(DeliveryOutcome::SavedOnlySecureField);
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
            restore_at: None,
            enter: None,
        });
        if let Some(reason) = reason {
            return Ok(DeliveryOutcome::Copied(reason));
        }
        if !self.focused(&target) {
            if append_space {
                self.current
                    .as_mut()
                    .expect("X11 clipboard is owned")
                    .bytes
                    .pop();
            }
            return Ok(DeliveryOutcome::Copied(CopyReason::TargetChanged));
        }
        if crate::accessibility::focused_password(target.pid).unwrap_or(true) {
            self.current
                .as_mut()
                .expect("X11 clipboard is owned")
                .restore_at = Some(Instant::now());
            self.tick()?;
            return Ok(DeliveryOutcome::SavedOnlySecureField);
        }
        let (ctrl, v) = keycodes.expect("XTEST paste keycodes checked");
        if !self.post(&target, generation, &[ctrl, v]) {
            if self.owner()? != self.owner {
                return Err(unsupported(
                    "X11 clipboard changed before dictation could paste",
                ));
            }
            if append_space {
                self.current
                    .as_mut()
                    .expect("X11 clipboard is owned")
                    .bytes
                    .pop();
            }
            return Ok(DeliveryOutcome::Copied(CopyReason::PasteUnavailable));
        }
        let transfer = self.current.as_mut().expect("X11 clipboard is owned");
        let now = Instant::now();
        transfer.restore_at = opts.keep_clipboard.then_some(now + SETTLE);
        transfer.enter = opts
            .press_enter
            .then_some((now + ENTER, target, generation));
        Ok(DeliveryOutcome::Pasted)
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

    fn answer(&self, request: xproto::SelectionRequestEvent) {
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
        if let Ok(cookie) = self.conn.send_event(
            false,
            request.requestor,
            xproto::EventMask::NO_EVENT,
            response,
        ) {
            cookie.ignore_error();
            self.conn.flush().ok();
        }
    }

    fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        let Some(transfer) = self.current.as_mut() else {
            return Ok(());
        };
        if transfer.enter.as_ref().is_some_and(|(at, ..)| now >= *at) {
            let (_, target, generation) = transfer.enter.take().expect("due Return");
            if DELIVERY_GENERATION.current(generation)
                && self.focused(&target)
                && crate::accessibility::focused_password(target.pid)
                    .is_ok_and(|password| !password)
                && let Some(key) = Keyboard::read(&self.conn)?.code(RETURN)
            {
                self.post(&target, generation, &[key]);
            }
        }
        if self
            .current
            .as_ref()
            .and_then(|transfer| transfer.restore_at)
            .is_some_and(|at| now >= at)
        {
            let old = self.current.take().and_then(|transfer| transfer.previous);
            if self.owner()? == self.owner {
                if let Some(bytes) = old {
                    self.current = Some(Transfer {
                        bytes,
                        previous: None,
                        restore_at: None,
                        enter: None,
                    });
                } else {
                    self.claim(self.owner, x11rb::NONE)?;
                }
            }
        }
        Ok(())
    }

    fn run(&mut self, commands: mpsc::Receiver<Command>) {
        loop {
            for _ in 0..64 {
                match self.conn.poll_for_event() {
                    Ok(Some(event)) => {
                        self.event(event).ok();
                    }
                    Ok(None) => break,
                    Err(_) => return,
                }
            }
            self.tick().ok();
            match commands.recv_timeout(TICK) {
                Ok(command) => {
                    let result = self.deliver(command.text, &command.opts, command.generation);
                    command.reply.send(result).ok();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}
