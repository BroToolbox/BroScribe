use std::cell::RefCell;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use broscribe_platform::dictation::native::HoldGesture;
use broscribe_platform::{
    Error, GlobalHotkeyMonitor, HotkeyAction, HotkeyBindings, HotkeyCallback, HotkeyCapabilities,
    HotkeyKind, HotkeyPermissions, HotkeyRegistrationIssue, HotkeyRegistrationReport,
    HotkeySubscription, PermissionState, Result,
};
use windows::Win32::{
    Foundation::{
        ERROR_HOTKEY_ALREADY_REGISTERED, ERROR_NOT_ENOUGH_QUOTA, HINSTANCE, LPARAM, LRESULT, WPARAM,
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

use crate::dictation_policy::{AbandonOnDrop, ESCAPE, RIGHT_CTRL, chord, is_hold, live_command};

const COMMAND: u32 = WM_APP + 1;
const TOGGLE: i32 = 1;
const AI_TOGGLE: i32 = 2;
const CANCEL: i32 = 3;

pub struct WinGlobalHotkeyMonitor;

enum Command {
    Bind(HotkeyBindings, mpsc::SyncSender<HotkeyRegistrationReport>),
    Cancel(bool, mpsc::SyncSender<Result<()>>),
}

struct QueuedCommand {
    command: Command,
    abandoned: Arc<AtomicBool>,
}

struct Subscription {
    commands: mpsc::Sender<QueuedCommand>,
    posting: Arc<Mutex<()>>,
    thread_id: u32,
    worker: Option<thread::JoinHandle<()>>,
}

fn closed() -> Error {
    Error::Unsupported("Windows dictation shortcut thread has stopped".into())
}

impl Subscription {
    fn request<T>(&self, command: impl FnOnce(mpsc::SyncSender<T>) -> Command) -> Result<T> {
        let (reply, result) = mpsc::sync_channel(1);
        let abandon = AbandonOnDrop::default();
        let queued = QueuedCommand {
            command: command(reply),
            abandoned: abandon.0.clone(),
        };
        loop {
            let posting = self.posting.lock().unwrap_or_else(|e| e.into_inner());
            match unsafe { PostThreadMessageW(self.thread_id, COMMAND, WPARAM(0), LPARAM(0)) } {
                Ok(()) => {
                    // Publish under the same lock the receiver uses to drain a wake.
                    // Earlier wakes cannot execute a command whose post may fail.
                    self.commands.send(queued).map_err(|_| closed())?;
                    break;
                }
                Err(e) => {
                    drop(posting);
                    if e.code() != ERROR_NOT_ENOUGH_QUOTA.to_hresult()
                        || self
                            .worker
                            .as_ref()
                            .is_none_or(|worker| worker.is_finished())
                    {
                        return Err(crate::error("posting dictation shortcut command", e));
                    }
                    thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        result.recv().map_err(|_| closed())
    }
}

impl HotkeySubscription for Subscription {
    fn set_bindings(&self, bindings: HotkeyBindings) -> Result<HotkeyRegistrationReport> {
        self.request(|reply| Command::Bind(bindings, reply))
    }

    fn set_cancel_active(&self, active: bool) -> Result<()> {
        self.request(|reply| Command::Cancel(active, reply))?
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // The queue can be temporarily full. Closing the command channel also
        // lets the loop exit when it processes a queued control message.
        let (unused, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.commands, unused));
        if let Some(worker) = self.worker.take() {
            while !worker.is_finished()
                && unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
                    .is_err()
            {
                thread::yield_now();
            }
            worker.join().ok();
        }
    }
}

impl GlobalHotkeyMonitor for WinGlobalHotkeyMonitor {
    fn capabilities(&self) -> HotkeyCapabilities {
        HotkeyCapabilities {
            hold_supported: true,
            cancel_supported: true,
            elevated_targets_copy_only: true,
            notes: Some("Elevated applications are copy-only".into()),
            ..Default::default()
        }
    }

    fn permissions(&self) -> HotkeyPermissions {
        HotkeyPermissions {
            accessibility: PermissionState::Allowed,
            input_monitoring: PermissionState::Allowed,
        }
    }

    fn start(
        &self,
        bindings: HotkeyBindings,
        on_event: HotkeyCallback,
    ) -> Result<(Box<dyn HotkeySubscription>, HotkeyRegistrationReport)> {
        let (commands, receiver) = mpsc::channel();
        let (ready, running) = mpsc::sync_channel(1);
        let posting = Arc::new(Mutex::new(()));
        let worker_posting = posting.clone();
        let worker = thread::Builder::new()
            .name("dictation-hotkeys".into())
            .spawn(move || run(receiver, &worker_posting, ready, on_event))
            .map_err(|e| Error::io("starting Windows dictation shortcuts", e))?;
        let thread_id = running.recv().map_err(|_| closed())?;
        let subscription = Subscription {
            commands,
            posting,
            thread_id,
            worker: Some(worker),
        };
        let report = subscription.set_bindings(bindings)?;
        Ok((Box::new(subscription), report))
    }
}

thread_local! {
    static HOLD: RefCell<Option<(HotkeyCallback, HoldGesture)>> = const { RefCell::new(None) };
}

fn emit(callback: &HotkeyCallback, action: HotkeyAction) {
    // Native callbacks must never unwind into the system hook.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(action))).ok();
}

unsafe extern "system" fn keyboard(code: i32, event: WPARAM, data: LPARAM) -> LRESULT {
    std::panic::catch_unwind(|| {
        if code != HC_ACTION as i32 {
            return;
        }
        let key = unsafe { &*(data.0 as *const KBDLLHOOKSTRUCT) };
        if key.flags.contains(LLKHF_INJECTED) {
            return;
        }
        let down = matches!(event.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let right_ctrl = key.vkCode == RIGHT_CTRL;
        let modifiers = right_ctrl
            && down
            && [
                VK_LCONTROL,
                VK_LMENU,
                VK_RMENU,
                VK_LSHIFT,
                VK_RSHIFT,
                VK_LWIN,
                VK_RWIN,
            ]
            .into_iter()
            .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 });
        let action = HOLD.with_borrow_mut(|state| {
            let (callback, hold) = state.as_mut()?;
            hold.key(right_ctrl, down, modifiers)
                .map(|action| (callback.clone(), action))
        });
        if let Some((callback, action)) = action {
            emit(&callback, action);
        }
    })
    .ok();
    unsafe { CallNextHookEx(None, code, event, data) }
}

#[derive(Default)]
struct Registrations {
    hook: Option<HHOOK>,
    toggle: bool,
    ai: bool,
    cancel: bool,
}

fn register(id: i32, flags: u32, vk: u32) -> windows::core::Result<()> {
    unsafe { RegisterHotKey(None, id, MOD_NOREPEAT | HOT_KEY_MODIFIERS(flags), vk) }
}

fn unregister(id: i32, active: &mut bool) {
    if std::mem::take(active) {
        unsafe { UnregisterHotKey(None, id) }.ok();
    }
}

fn issue(
    kind: HotkeyKind,
    message: &str,
    error: Option<windows::core::Error>,
) -> HotkeyRegistrationIssue {
    HotkeyRegistrationIssue {
        kind,
        already_in_use: error
            .as_ref()
            .is_some_and(|e| e.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult()),
        permission_missing: false,
        message: error.map_or_else(|| message.to_owned(), |e| format!("{message} ({e})")),
    }
}

impl Registrations {
    fn bind(
        &mut self,
        bindings: HotkeyBindings,
        callback: &HotkeyCallback,
    ) -> HotkeyRegistrationReport {
        unregister(TOGGLE, &mut self.toggle);
        unregister(AI_TOGGLE, &mut self.ai);
        let mut failed = Vec::new();
        if !bindings.hold.is_some_and(is_hold) {
            self.clear_hold();
        }
        if let Some(hold) = bindings.hold {
            if !is_hold(hold) {
                failed.push(issue(
                    HotkeyKind::Hold,
                    "Windows hold requires RightCtrl",
                    None,
                ));
            } else if self.hook.is_none() {
                let hook = unsafe { GetModuleHandleW(None) }.and_then(|module| unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), Some(HINSTANCE(module.0)), 0)
                });
                match hook {
                    Ok(hook) => {
                        self.hook = Some(hook);
                        HOLD.set(Some((callback.clone(), HoldGesture::default())));
                    }
                    Err(e) => failed.push(issue(
                        HotkeyKind::Hold,
                        "Installing RightCtrl hook failed",
                        Some(e),
                    )),
                }
            }
        }
        let mut seen = None;
        for (binding, id, kind, registered) in [
            (
                bindings.toggle,
                TOGGLE,
                HotkeyKind::Toggle,
                &mut self.toggle,
            ),
            (bindings.ai, AI_TOGGLE, HotkeyKind::AiToggle, &mut self.ai),
        ] {
            let Some(binding) = binding else { continue };
            let Some((flags, vk)) = chord(binding) else {
                failed.push(issue(kind, "Unsupported Windows dictation shortcut", None));
                continue;
            };
            if seen.replace((flags, vk)) == Some((flags, vk)) {
                failed.push(issue(kind, "Duplicate Windows dictation shortcut", None));
                continue;
            }
            match register(id, flags, vk) {
                Ok(()) => *registered = true,
                Err(e) => failed.push(issue(
                    kind,
                    "Registering Windows dictation shortcut failed",
                    Some(e),
                )),
            }
        }
        HotkeyRegistrationReport { failed }
    }

    fn clear_hold(&mut self) {
        if let Some(hook) = self.hook.take() {
            unsafe { UnhookWindowsHookEx(hook) }.ok();
        }
        if let Some((callback, mut hold)) = HOLD.take()
            && let Some(action) = hold.cancel()
        {
            emit(&callback, action);
        }
    }

    fn set_cancel(&mut self, active: bool) -> Result<()> {
        if !active {
            unregister(CANCEL, &mut self.cancel);
        } else if !self.cancel {
            register(CANCEL, 0, ESCAPE)
                .map_err(|e| crate::error("registering dictation Escape", e))?;
            self.cancel = true;
        }
        Ok(())
    }
}

impl Drop for Registrations {
    fn drop(&mut self) {
        self.clear_hold();
        unregister(TOGGLE, &mut self.toggle);
        unregister(AI_TOGGLE, &mut self.ai);
        unregister(CANCEL, &mut self.cancel);
    }
}

fn run(
    commands: mpsc::Receiver<QueuedCommand>,
    posting: &Mutex<()>,
    ready: mpsc::SyncSender<u32>,
    callback: HotkeyCallback,
) {
    let mut message = MSG::default();
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    if ready.send(unsafe { GetCurrentThreadId() }).is_err() {
        return;
    }
    let mut bindings = Registrations::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        match message.message {
            COMMAND => loop {
                let queued = {
                    let _posting = posting.lock().unwrap_or_else(|e| e.into_inner());
                    commands.try_recv()
                };
                let QueuedCommand { command, abandoned } = match queued {
                    Ok(command) => command,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                };
                let Some(command) = live_command(command, &abandoned) else {
                    continue;
                };
                match command {
                    Command::Bind(value, reply) => {
                        reply.send(bindings.bind(value, &callback)).ok();
                    }
                    Command::Cancel(active, reply) => {
                        reply.send(bindings.set_cancel(active)).ok();
                    }
                }
            },
            WM_HOTKEY => match message.wParam.0 as i32 {
                TOGGLE if bindings.toggle => emit(&callback, HotkeyAction::Toggle),
                AI_TOGGLE if bindings.ai => emit(&callback, HotkeyAction::AiToggle),
                CANCEL if bindings.cancel => emit(&callback, HotkeyAction::Cancel),
                _ => {}
            },
            _ => {}
        }
    }
}
