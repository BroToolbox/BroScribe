use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use broscribe_platform::{
    Error, GlobalHotkeyMonitor, HotkeyAction, HotkeyBindings, HotkeyCallback, HotkeyCapabilities,
    HotkeyKey, HotkeyKind, HotkeyPermissions, HotkeyRegistrationIssue, HotkeyRegistrationReport,
    HotkeySubscription, Result,
};
use futures::channel::oneshot;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::ReplyError;
use x11rb::protocol::record::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, GrabMode, ModMask};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

use crate::desktop::{has_x11_display, is_wayland};
use crate::dictation_policy::{
    CONTROL_R, ESCAPE, RecordGesture, RecordKey, key_down, keysym, lock_variations, modifier_mask,
};

use super::poll;

use super::x11::{self, Keyboard, error};

pub struct LinuxGlobalHotkeyMonitor;

// The UI queues hotkeys. Never attach a later gesture's passive grab
// to an earlier dictation, even when both were queued before capture.
static TRIGGER: Mutex<(Option<Instant>, Option<oneshot::Receiver<()>>)> = Mutex::new((None, None));

fn trigger(release: Option<oneshot::Receiver<()>>) {
    *TRIGGER.lock().unwrap_or_else(|e| e.into_inner()) = (Some(Instant::now()), release);
}

pub(super) fn take_toggle_release(at: Instant) -> Result<Option<oneshot::Receiver<()>>> {
    let mut trigger = TRIGGER.lock().unwrap_or_else(|e| e.into_inner());
    if trigger.0.is_some_and(|latest| latest > at) {
        return Err(super::unsupported("X11 dictation shortcut was superseded"));
    }
    Ok(trigger.1.take())
}

enum Command {
    Bind(
        HotkeyBindings,
        mpsc::SyncSender<Result<HotkeyRegistrationReport>>,
    ),
    Cancel(bool, mpsc::SyncSender<Result<()>>),
}

struct Subscription {
    commands: Option<futures::channel::mpsc::UnboundedSender<Command>>,
    wake: Option<Arc<OwnedFd>>,
    worker: Option<JoinHandle<()>>,
}

fn closed() -> Error {
    super::unsupported("Linux dictation shortcut worker stopped")
}

impl Subscription {
    fn request<T>(
        &self,
        command: impl FnOnce(mpsc::SyncSender<Result<T>>) -> Command,
    ) -> Result<T> {
        let (reply, result) = mpsc::sync_channel(1);
        self.commands
            .as_ref()
            .ok_or_else(closed)?
            .unbounded_send(command(reply))
            .map_err(|_| closed())?;
        if let Some(wake) = &self.wake {
            poll::wake(wake);
        }
        result.recv().map_err(|_| closed())?
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(wake) = self.wake.take() {
            poll::wake(&wake);
        }
        if let Some(worker) = self.worker.take() {
            worker.join().ok();
        }
    }
}

impl HotkeySubscription for Subscription {
    fn set_bindings(&self, bindings: HotkeyBindings) -> Result<HotkeyRegistrationReport> {
        self.request(|reply| Command::Bind(bindings, reply))
    }

    fn set_cancel_active(&self, active: bool) -> Result<()> {
        self.request(|reply| Command::Cancel(active, reply))
    }
}

impl GlobalHotkeyMonitor for LinuxGlobalHotkeyMonitor {
    fn desktop_managed(&self) -> bool {
        is_wayland()
    }

    fn capabilities(&self) -> HotkeyCapabilities {
        static CAPABILITIES: OnceLock<HotkeyCapabilities> = OnceLock::new();
        CAPABILITIES
            .get_or_init(|| {
                if is_wayland() {
                    return HotkeyCapabilities {
                        hold_supported: super::portal::available(),
                        notes: Some(
                            "Wayland shortcut binding depends on the desktop portal".into(),
                        ),
                        ..Default::default()
                    };
                }
                let x11 = has_x11_display();
                let hold_supported = x11
                    && x11::connect().is_ok_and(|(conn, _)| {
                        conn.extension_information(record::X11_EXTENSION_NAME)
                            .is_ok_and(|extension| extension.is_some())
                    });
                HotkeyCapabilities {
                    hold_supported,
                    cancel_supported: x11,
                    ..Default::default()
                }
            })
            .clone()
    }

    fn permissions(&self) -> HotkeyPermissions {
        HotkeyPermissions::default()
    }

    fn start(
        &self,
        bindings: HotkeyBindings,
        on_event: HotkeyCallback,
    ) -> Result<(Box<dyn HotkeySubscription>, HotkeyRegistrationReport)> {
        if is_wayland() {
            return super::portal::start(bindings, on_event);
        }
        if !has_x11_display() {
            return Err(super::unsupported(
                "global shortcuts require a graphical Linux session",
            ));
        }
        let (commands, receiver) = futures::channel::mpsc::unbounded();
        let (ready, started) = mpsc::sync_channel(1);
        let (read, write) = poll::pipe().map_err(error)?;
        let wake = Arc::new(write);
        let worker_wake = wake.clone();
        let worker = thread::Builder::new()
            .name("dictation-hotkeys".into())
            .spawn(move || run_x11(receiver, ready, on_event, &read, worker_wake))
            .map_err(|e| Error::io("starting Linux dictation shortcuts", e))?;
        let subscription = Subscription {
            commands: Some(commands),
            wake: Some(wake),
            worker: Some(worker),
        };
        started.recv().map_err(|_| closed())??;
        let report = subscription.set_bindings(bindings)?;
        Ok((Box::new(subscription), report))
    }
}

pub(super) fn issue(kind: HotkeyKind, message: impl Into<String>) -> HotkeyRegistrationIssue {
    HotkeyRegistrationIssue {
        kind,
        already_in_use: false,
        permission_missing: false,
        message: message.into(),
    }
}

struct Grab {
    code: u8,
    mask: u16,
    action: HotkeyAction,
}

struct X11 {
    conn: RustConnection,
    root: u32,
    keyboard: Keyboard,
    locks: u16,
    alt: u16,
    super_key: u16,
    hold: Option<RecordHold>,
    grabs: Vec<Grab>,
    cancel: Option<Grab>,
}

impl X11 {
    fn connect() -> Result<Self> {
        let (conn, root) = x11::connect()?;
        let keyboard = Keyboard::read(&conn)?;
        let mapping = conn
            .get_modifier_mapping()
            .map_err(error)?
            .reply()
            .map_err(error)?;
        let mut locks = 2;
        let mut alt = 0u16;
        let mut super_key = 0u16;
        let width = mapping.keycodes.len() / 8;
        if width != 0 {
            for (index, codes) in mapping.keycodes.chunks_exact(width).enumerate() {
                let bit = 1 << index;
                if codes
                    .iter()
                    .any(|code| keyboard.contains(*code, &[0xff7f, 0xff14]))
                {
                    locks |= bit;
                }
                if codes
                    .iter()
                    .any(|code| keyboard.contains(*code, &[0xffe9, 0xffea]))
                {
                    alt |= bit;
                }
                if codes
                    .iter()
                    .any(|code| keyboard.contains(*code, &[0xffeb, 0xffec]))
                {
                    super_key |= bit;
                }
            }
        }
        // Use a single modifier column per logical modifier.
        alt &= alt.wrapping_neg();
        super_key &= super_key.wrapping_neg();
        Ok(Self {
            conn,
            root,
            keyboard,
            locks,
            alt,
            super_key,
            hold: None,
            grabs: Vec::new(),
            cancel: None,
        })
    }

    fn ungrab(&self, grab: &Grab) {
        for lock in lock_variations(self.locks) {
            if let Ok(cookie) =
                self.conn
                    .ungrab_key(grab.code, self.root, ModMask::from(grab.mask | lock))
            {
                cookie.check().ok();
            }
        }
    }

    fn grab(
        &self,
        code: u8,
        mask: u16,
        action: HotkeyAction,
    ) -> std::result::Result<Grab, ReplyError> {
        let mut grabbed = Vec::new();
        for lock in lock_variations(self.locks) {
            let modifiers = ModMask::from(mask | lock);
            let result = self
                .conn
                .grab_key(
                    false,
                    self.root,
                    modifiers,
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .map_err(ReplyError::from)
                .and_then(|cookie| cookie.check());
            if let Err(error) = result {
                for prior in grabbed {
                    if let Ok(cookie) = self.conn.ungrab_key(code, self.root, prior) {
                        cookie.check().ok();
                    }
                }
                return Err(error);
            }
            grabbed.push(modifiers);
        }
        Ok(Grab { code, mask, action })
    }

    fn bind(
        &mut self,
        bindings: HotkeyBindings,
        callback: &HotkeyCallback,
        wake: &Arc<OwnedFd>,
    ) -> HotkeyRegistrationReport {
        for grab in std::mem::take(&mut self.grabs) {
            self.ungrab(&grab);
        }
        self.hold.take();
        let mut failed = Vec::new();
        if let Some(binding) = bindings.hold {
            let result = if binding.key == HotkeyKey::RightCtrl
                && binding.modifiers == Default::default()
            {
                self.keyboard
                    .code(CONTROL_R)
                    .ok_or_else(|| super::unsupported("RightCtrl is absent from the X11 keyboard"))
                    .and_then(|code| {
                        let mods = self.keyboard.modifier_codes(&self.conn)?;
                        let pressed = self.keyboard.pressed(&self.conn)?;
                        RecordHold::start(
                            RecordGesture::new(code, mods, pressed),
                            callback.clone(),
                            wake.clone(),
                        )
                    })
            } else {
                Err(super::unsupported("X11 hold requires RightCtrl"))
            };
            match result {
                Ok(hold) => self.hold = Some(hold),
                Err(error) => failed.push(issue(HotkeyKind::Hold, error.to_string())),
            }
        }
        let mut seen = None;
        for (binding, kind, action) in [
            (bindings.toggle, HotkeyKind::Toggle, HotkeyAction::Toggle),
            (bindings.ai, HotkeyKind::AiToggle, HotkeyAction::AiToggle),
        ] {
            let Some(binding) = binding else { continue };
            let mapped = match binding.key {
                HotkeyKey::RightCtrl | HotkeyKey::Esc => None,
                key => keysym(key)
                    .and_then(|symbol| self.keyboard.code(symbol))
                    .zip(modifier_mask(binding.modifiers, self.alt, self.super_key)),
            };
            let Some((code, mask)) = mapped.filter(|(_, mask)| mask & self.locks == 0) else {
                failed.push(issue(kind, "Unsupported X11 dictation shortcut"));
                continue;
            };
            if seen.replace((code, mask)) == Some((code, mask)) {
                failed.push(issue(kind, "Duplicate X11 dictation shortcut"));
                continue;
            }
            match self.grab(code, mask, action) {
                Ok(grab) => self.grabs.push(grab),
                Err(error) => failed.push(HotkeyRegistrationIssue {
                    already_in_use: matches!(&error, ReplyError::X11Error(e) if e.error_kind == ErrorKind::Access),
                    ..issue(kind, format!("Registering X11 dictation shortcut failed ({error})"))
                }),
            }
        }
        HotkeyRegistrationReport { failed }
    }

    fn cancel(&mut self, active: bool) -> Result<()> {
        if !active {
            if let Some(grab) = self.cancel.take() {
                self.ungrab(&grab);
            }
        } else if self.cancel.is_none() {
            let code = self
                .keyboard
                .code(ESCAPE)
                .ok_or_else(|| super::unsupported("Escape is absent from the X11 keyboard"))?;
            self.cancel = Some(self.grab(code, 0, HotkeyAction::Cancel).map_err(error)?);
        }
        Ok(())
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        trigger(None);
        self.hold.take();
        for grab in self.grabs.iter().chain(self.cancel.iter()) {
            self.ungrab(grab);
        }
    }
}

fn run_x11(
    mut commands: futures::channel::mpsc::UnboundedReceiver<Command>,
    ready: mpsc::SyncSender<Result<()>>,
    callback: HotkeyCallback,
    read: &OwnedFd,
    wake: Arc<OwnedFd>,
) {
    let x = X11::connect();
    let mut x = match x {
        Ok(x) => x,
        Err(error) => {
            ready.send(Err(error)).ok();
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut release = None;
    let mut toggle: Option<(u8, oneshot::Sender<()>)> = None;
    loop {
        poll::drain(read);
        loop {
            match commands.try_recv() {
                Ok(Command::Bind(bindings, reply)) => {
                    toggle.take();
                    trigger(None);
                    reply.send(Ok(x.bind(bindings, &callback, &wake))).ok();
                }
                Ok(Command::Cancel(active, reply)) => {
                    reply.send(x.cancel(active)).ok();
                }
                Err(futures::channel::mpsc::TryRecvError::Closed) => return,
                Err(futures::channel::mpsc::TryRecvError::Empty) => break,
            }
        }
        if let Some(hold) = x.hold.as_mut()
            && !hold.dispatch()
        {
            x.hold.take();
        }
        loop {
            match x.conn.poll_for_event() {
                Ok(Some(Event::KeyRelease(event))) => {
                    release = Some((event.detail, event.time));
                    // Auto-repeat synthesizes a release while the key is down.
                    if let Some((_, tx)) = toggle.take_if(|(key, _)| {
                        *key == event.detail
                            && x.keyboard
                                .pressed(&x.conn)
                                .is_ok_and(|map| !key_down(&map, *key))
                    }) {
                        let _ = tx.send(());
                    }
                }
                Ok(Some(Event::KeyPress(event))) => {
                    let repeat = release.take() == Some((event.detail, event.time));
                    let mask = u16::from(event.state) & 0xff & !x.locks;
                    if !repeat
                        && let Some(grab) = x
                            .grabs
                            .iter()
                            .chain(x.cancel.iter())
                            .find(|grab| grab.code == event.detail && grab.mask == mask)
                    {
                        if grab.action != HotkeyAction::Cancel {
                            let (tx, rx) = oneshot::channel();
                            toggle = Some((event.detail, tx));
                            trigger(Some(rx));
                        }
                        callback(grab.action);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return,
            }
        }
        let deadline = x.hold.as_ref().and_then(|hold| hold.release_at);
        match poll::wait(
            x.conn.stream().as_raw_fd(),
            libc::POLLIN,
            Some(read),
            deadline,
        ) {
            Ok((events, _)) if events == 0 || events & libc::POLLIN != 0 => {}
            _ => return,
        }
    }
}

struct RecordHold {
    fd: OwnedFd,
    worker: Option<JoinHandle<()>>,
    control: RustConnection,
    context: u32,
    events: mpsc::Receiver<Vec<RecordKey>>,
    gesture: RecordGesture,
    callback: HotkeyCallback,
    release_at: Option<Instant>,
}

impl RecordHold {
    fn start(gesture: RecordGesture, callback: HotkeyCallback, wake: Arc<OwnedFd>) -> Result<Self> {
        let (control, _) = x11::connect()?;
        let (data, _) = x11::connect()?;
        let fd = data.stream().as_fd().try_clone_to_owned().map_err(error)?;
        if control
            .extension_information(record::X11_EXTENSION_NAME)
            .map_err(error)?
            .is_none()
        {
            return Err(super::unsupported(
                "RightCtrl hold requires the X11 RECORD extension",
            ));
        }
        let context = control.generate_id().map_err(error)?;
        let range = record::Range {
            device_events: record::Range8 {
                first: xproto::KEY_PRESS_EVENT,
                last: xproto::KEY_RELEASE_EVENT,
            },
            ..Default::default()
        };
        control
            .record_create_context(context, 0, &[record::CS::ALL_CLIENTS.into()], &[range])
            .map_err(error)?
            .check()
            .map_err(error)?;
        let (ready, started) = mpsc::sync_channel(1);
        let (sender, events) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("dictation-right-control".into())
            .spawn(move || {
                let Ok(mut events) = data.record_enable_context(context) else {
                    return;
                };
                if !matches!(events.next(), Some(Ok(event)) if event.category == 4)
                    || ready.send(()).is_err()
                {
                    return;
                }
                for event in events {
                    let Ok(event) = event else { break };
                    if event.category != 0 || event.client_swapped {
                        continue;
                    }
                    let keys: Vec<_> = event
                        .data
                        .as_chunks::<32>()
                        .0
                        .iter()
                        .filter_map(|bytes| {
                            let down = match bytes[0] {
                                xproto::KEY_PRESS_EVENT => true,
                                xproto::KEY_RELEASE_EVENT => false,
                                _ => return None,
                            };
                            Some(RecordKey {
                                code: bytes[1],
                                down,
                                time: u32::from_ne_bytes(
                                    bytes[4..8].try_into().expect("X11 timestamp"),
                                ),
                            })
                        })
                        .collect();
                    if !keys.is_empty() {
                        if sender.send(keys).is_err() {
                            break;
                        }
                        poll::wake(&wake);
                    }
                }
                drop(sender);
                poll::wake(&wake);
            })
            .map_err(error)?;
        let hold = Self {
            fd,
            worker: Some(worker),
            control,
            context,
            events,
            gesture,
            callback,
            release_at: None,
        };
        started
            .recv_timeout(Duration::from_secs(2))
            .map_err(|e| crate::platform_error("starting X11 RightCtrl observation", e))?;
        Ok(hold)
    }

    fn dispatch(&mut self) -> bool {
        loop {
            match self.events.try_recv() {
                Ok(keys) => {
                    for key in keys {
                        self.gesture.key(key, |action| {
                            if action == HotkeyAction::HoldDown {
                                trigger(None);
                            }
                            (self.callback)(action)
                        });
                        // A repeat press may arrive in a separate RECORD reply.
                        self.release_at = self
                            .gesture
                            .release_pending()
                            .then(|| Instant::now() + Duration::from_millis(8));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
        if self.release_at.is_some_and(|at| Instant::now() >= at) {
            self.release_at = None;
            if let Some(action) = self.gesture.flush_release() {
                (self.callback)(action);
            }
        }
        true
    }
}

impl Drop for RecordHold {
    fn drop(&mut self) {
        if let Some(action) = self.gesture.cancel() {
            (self.callback)(action);
        }
        // Closing the reader wakes a blocked RECORD reply even if the server
        // has disconnected or never acknowledged EnableContext.
        unsafe { libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_RDWR) };
        if let Some(worker) = self.worker.take() {
            worker.join().ok();
        }
        if let Ok(cookie) = self.control.record_free_context(self.context) {
            cookie.ignore_error();
            self.control.flush().ok();
        }
    }
}
