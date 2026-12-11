//! Dictation services on macOS. Carbon and the listen-only Fn tap run on
//! GPUI's main loop. The output and audio adapters can be called by workers.

mod mute;
mod output;

pub use mute::MacSystemAudioMuter;
pub use output::MacDictationOutput;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};

use broscribe_platform::{
    Error, GlobalHotkeyMonitor, HotkeyAction, HotkeyBinding, HotkeyBindings, HotkeyCallback,
    HotkeyCapabilities, HotkeyKey, HotkeyModifiers, HotkeyPermissions, HotkeySubscription,
    PermissionState, Result,
};
use objc2::MainThreadMarker;
use objc2_application_services::AXIsProcessTrusted;
use objc2_core_foundation::{
    CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventTapProxy, CGEventType, CGPreflightListenEventAccess,
    CGPreflightPostEventAccess,
};

const SIGNATURE: u32 = u32::from_be_bytes(*b"BrDt");
const EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const HOTKEY_PRESSED: u32 = 5;
const HOTKEY_RELEASED: u32 = 6;
const EXCLUSIVE: u32 = 1;
const NOT_HANDLED: i32 = -9874;
const HOTKEY_EXISTS: i32 = -9878;
const FN_KEYCODE: i64 = 63;
// Indices are Apple's ANSI virtual key codes (HIToolbox/Events.h).
// Zero bytes mark codes that have no corresponding character here.
const ANSI_KEYS: &[u8; 51] = b"ASDFHGZXCV\0BQWERYT123465=97-80]OU[IP\0LJ'K;\\,/NM.\0\0`";
static NEXT_HOTKEY_ID: AtomicU32 = AtomicU32::new(1);

type CarbonRef = *mut c_void;

#[repr(C)]
struct EventTypeSpec {
    class: u32,
    kind: u32,
}

#[repr(C)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> CarbonRef;
    fn InstallEventHandler(
        target: CarbonRef,
        handler: unsafe extern "C" fn(CarbonRef, CarbonRef, *mut c_void) -> i32,
        type_count: u32,
        types: *const EventTypeSpec,
        context: *mut c_void,
        handler_ref: *mut CarbonRef,
    ) -> i32;
    fn RemoveEventHandler(handler: CarbonRef) -> i32;
    fn RegisterEventHotKey(
        key_code: u32,
        modifiers: u32,
        id: EventHotKeyId,
        target: CarbonRef,
        options: u32,
        hotkey_ref: *mut CarbonRef,
    ) -> i32;
    fn UnregisterEventHotKey(hotkey: CarbonRef) -> i32;
    fn GetEventKind(event: CarbonRef) -> u32;
    fn GetEventParameter(
        event: CarbonRef,
        name: u32,
        desired_type: u32,
        actual_type: *mut u32,
        buffer_size: libc::c_ulong,
        actual_size: *mut libc::c_ulong,
        buffer: *mut c_void,
    ) -> i32;
    fn IsSecureEventInputEnabled() -> u8;
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CarbonChord {
    code: u32,
    modifiers: u32,
}

const ESC: CarbonChord = CarbonChord {
    code: 53,
    modifiers: 0,
};

fn carbon_chord(binding: HotkeyBinding) -> Result<CarbonChord> {
    use HotkeyKey::*;
    let code = match binding.key {
        Space => 49,
        Esc => ESC.code,
        Enter => 36,
        Tab => 48,
        Backspace => 51,
        Left => 123,
        Right => 124,
        Up => 126,
        Down => 125,
        Character(key) => ANSI_KEYS
            .iter()
            .position(|&candidate| {
                candidate != 0 && char::from(candidate) == key.to_ascii_uppercase()
            })
            .map(|index| index as u32)
            .ok_or_else(|| Error::InvalidInput("unsupported macOS shortcut key".into()))?,
        Function(number @ 1..=20) => [
            122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111, 105, 107, 113, 106, 64, 79, 80,
            90,
        ][usize::from(number - 1)],
        _ => return Err(Error::InvalidInput("unsupported macOS shortcut key".into())),
    };
    let modifiers = binding.modifiers;
    let mask = (u32::from(modifiers.command) << 8)
        | (u32::from(modifiers.shift) << 9)
        | (u32::from(modifiers.option) << 11)
        | (u32::from(modifiers.ctrl) << 12);
    Ok(CarbonChord {
        code,
        modifiers: mask,
    })
}

struct RegisteredHotkey {
    native: CarbonRef,
    chord: CarbonChord,
    id: u32,
    action: Cell<HotkeyAction>,
    pressed: Cell<bool>,
}

impl RegisteredHotkey {
    fn new(chord: CarbonChord, action: HotkeyAction) -> Result<Self> {
        let id = NEXT_HOTKEY_ID.fetch_add(1, Ordering::Relaxed);
        let mut native = ptr::null_mut();
        // SAFETY: called on the main thread with a writable out parameter.
        let status = unsafe {
            RegisterEventHotKey(
                chord.code,
                chord.modifiers,
                EventHotKeyId {
                    signature: SIGNATURE,
                    id,
                },
                GetApplicationEventTarget(),
                EXCLUSIVE,
                &mut native,
            )
        };
        if status == HOTKEY_EXISTS {
            return Err(Error::AlreadyExists(format!(
                "the dictation shortcut for {action:?} is already in use"
            )));
        }
        if status != 0 {
            return Err(Error::Unsupported(format!(
                "macOS could not register the dictation shortcut for {action:?} (OSStatus {status})"
            )));
        }
        Ok(Self {
            native,
            chord,
            id,
            action: Cell::new(action),
            pressed: Cell::default(),
        })
    }
}

impl Drop for RegisteredHotkey {
    fn drop(&mut self) {
        // SAFETY: this is the live registration returned by Carbon, on the main thread.
        unsafe { UnregisterEventHotKey(self.native) };
    }
}

struct CarbonState {
    on_event: HotkeyCallback,
    chords: RefCell<Vec<RegisteredHotkey>>,
    cancel: RefCell<Option<RegisteredHotkey>>,
}

unsafe extern "C" fn carbon_event(_: CarbonRef, event: CarbonRef, context: *mut c_void) -> i32 {
    let mut key = EventHotKeyId {
        signature: 0,
        id: 0,
    };
    // SAFETY: Carbon supplied the live event; key is writable at the exact size.
    let status = unsafe {
        GetEventParameter(
            event,
            u32::from_be_bytes(*b"----"),
            u32::from_be_bytes(*b"hkid"),
            ptr::null_mut(),
            std::mem::size_of::<EventHotKeyId>() as libc::c_ulong,
            ptr::null_mut(),
            ptr::from_mut(&mut key).cast(),
        )
    };
    if status != 0 || key.signature != SIGNATURE {
        return NOT_HANDLED;
    }
    // SAFETY: the handler is installed on the main thread with an owned CarbonState
    // that lives until the handler is removed. Release borrows before user code.
    let state = unsafe { &*context.cast::<CarbonState>() };
    let action = {
        let chords = state.chords.borrow();
        let cancel = state.cancel.borrow();
        let Some(hotkey) = chords
            .iter()
            .chain(cancel.iter())
            .find(|entry| entry.id == key.id)
        else {
            return NOT_HANDLED;
        };
        // SAFETY: the event remains live during this callback.
        let pressed = unsafe { GetEventKind(event) } == HOTKEY_PRESSED;
        let previously_pressed = hotkey.pressed.replace(pressed);
        (pressed && !previously_pressed).then(|| hotkey.action.get())
    };
    if let Some(action) = action {
        let callback = state.on_event.clone();
        callback(action);
    }
    0
}

#[derive(Default)]
struct FnHold(Cell<bool>);

impl FnHold {
    fn flags_changed(&self, down: bool) -> Option<HotkeyAction> {
        (self.0.replace(down) != down).then_some(if down {
            HotkeyAction::HoldDown
        } else {
            HotkeyAction::HoldUp
        })
    }

    fn cancel(&self) -> Option<HotkeyAction> {
        self.0.replace(false).then_some(HotkeyAction::Cancel)
    }
}

struct FnContext {
    hold: FnHold,
    port: Cell<*const CFMachPort>,
    on_event: HotkeyCallback,
}

unsafe extern "C-unwind" fn fn_event(
    _: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    context: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: the main run loop only calls this while the tap owns this context.
    let state = unsafe { &*context.cast::<FnContext>() };
    let action = match kind {
        CGEventType::TapDisabledByTimeout => {
            // SAFETY: the tap owns its port for the lifetime of the context.
            CGEvent::tap_enable(unsafe { &*state.port.get() }, true);
            state.hold.cancel()
        }
        CGEventType::TapDisabledByUserInput | CGEventType::KeyDown => state.hold.cancel(),
        CGEventType::FlagsChanged => {
            // SAFETY: a flags event points to the live event for this callback.
            let received = Some(unsafe { event.as_ref() });
            if CGEvent::integer_value_field(received, CGEventField::KeyboardEventKeycode)
                != FN_KEYCODE
            {
                return event.as_ptr();
            }
            state
                .hold
                .flags_changed(CGEvent::flags(received).contains(CGEventFlags::MaskSecondaryFn))
        }
        _ => None,
    };
    if let Some(action) = action {
        let callback = state.on_event.clone();
        callback(action);
    }
    event.as_ptr()
}

struct FnTap {
    port: CFRetained<CFMachPort>,
    source: CFRetained<CFRunLoopSource>,
    run_loop: CFRetained<CFRunLoop>,
    context: Box<FnContext>,
}

impl FnTap {
    fn new(on_event: HotkeyCallback) -> Result<Self> {
        if !CGPreflightListenEventAccess() {
            return Err(Error::Unsupported(
                "Fn dictation needs Input Monitoring access".into(),
            ));
        }
        let run_loop = CFRunLoop::main()
            .ok_or_else(|| Error::Unsupported("macOS main run loop is unavailable".into()))?;
        let mut context = Box::new(FnContext {
            hold: FnHold::default(),
            port: Cell::default(),
            on_event,
        });
        let mask = (1 << CGEventType::FlagsChanged.0) | (1 << CGEventType::KeyDown.0);
        // SAFETY: the context is pinned by its allocation until the port is
        // invalidated on this same thread. The tap forwards all events unchanged.
        let port = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::ListenOnly,
                mask,
                Some(fn_event),
                ptr::from_mut(context.as_mut()).cast(),
            )
        }
        .ok_or_else(|| Error::Unsupported("macOS could not start the Fn event tap".into()))?;
        let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
            port.invalidate();
            return Err(Error::Unsupported(
                "macOS could not create the Fn run loop source".into(),
            ));
        };
        context.port.set(&*port);
        // SAFETY: the system's common modes are a permanent CFString.
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        CGEvent::tap_enable(&port, true);
        Ok(Self {
            port,
            source,
            run_loop,
            context,
        })
    }
}

impl Drop for FnTap {
    fn drop(&mut self) {
        CGEvent::tap_enable(&self.port, false);
        // SAFETY: the system's common modes are a permanent CFString.
        self.run_loop
            .remove_source(Some(&self.source), unsafe { kCFRunLoopCommonModes });
        self.source.invalidate();
        self.port.invalidate();
    }
}

struct MacHotkeySubscription {
    handler: CarbonRef,
    state: Box<CarbonState>,
    tap: RefCell<Option<FnTap>>,
    _main: MainThreadMarker,
}

impl Drop for MacHotkeySubscription {
    fn drop(&mut self) {
        // SAFETY: the subscription owns the installed handler and its callback
        // state. Removing it on the main thread precedes dropping the state.
        unsafe { RemoveEventHandler(self.handler) };
    }
}

impl HotkeySubscription for MacHotkeySubscription {
    fn set_bindings(&self, bindings: HotkeyBindings) -> Result<()> {
        let hold = match bindings.hold {
            None => false,
            Some(HotkeyBinding {
                key: HotkeyKey::Fn,
                modifiers,
            }) if modifiers == HotkeyModifiers::default() => true,
            Some(_) => return Err(Error::InvalidInput("macOS hold-to-dictate uses Fn".into())),
        };
        let desired = [
            (bindings.toggle, HotkeyAction::Toggle),
            (bindings.ai, HotkeyAction::AiToggle),
        ]
        .into_iter()
        .filter_map(|(binding, action)| {
            binding.map(|binding| carbon_chord(binding).map(|chord| (chord, action)))
        })
        .collect::<Result<Vec<_>>>()?;
        if desired.iter().any(|(chord, _)| *chord == ESC)
            || matches!(desired.as_slice(), [(a, _), (b, _)] if a == b)
        {
            return Err(Error::InvalidInput(
                "dictation shortcuts must be distinct; Escape is reserved for cancel".into(),
            ));
        }

        let mut chords = self.state.chords.borrow_mut();
        let mut tap = self.tap.borrow_mut();
        // Acquire every new resource first. Failed updates leave both the
        // existing shortcuts and a held Fn session intact.
        let new_chords = desired
            .iter()
            .filter(|(chord, _)| !chords.iter().any(|entry| entry.chord == *chord))
            .map(|&(chord, action)| RegisteredHotkey::new(chord, action))
            .collect::<Result<Vec<_>>>()?;
        if hold && tap.is_none() {
            *tap = Some(FnTap::new(self.state.on_event.clone())?);
        }
        chords.retain(|entry| {
            if let Some((_, action)) = desired.iter().find(|(chord, _)| *chord == entry.chord) {
                entry.action.set(*action);
                true
            } else {
                false
            }
        });
        chords.extend(new_chords);
        let cancelled = !hold
            && tap
                .take()
                .is_some_and(|old| old.context.hold.cancel().is_some());
        drop(tap);
        drop(chords);
        if cancelled {
            (self.state.on_event)(HotkeyAction::Cancel);
        }
        Ok(())
    }

    fn set_cancel_active(&self, active: bool) -> Result<()> {
        let mut cancel = self.state.cancel.borrow_mut();
        if active && cancel.is_none() {
            *cancel = Some(RegisteredHotkey::new(ESC, HotkeyAction::Cancel)?);
        } else if !active {
            *cancel = None;
        }
        Ok(())
    }
}

pub struct MacGlobalHotkeyMonitor;

// Preflight checks report effective access without distinguishing a denial
// from an app that has never asked.
fn permission(allowed: bool) -> PermissionState {
    if allowed {
        PermissionState::Allowed
    } else {
        PermissionState::Denied
    }
}

impl GlobalHotkeyMonitor for MacGlobalHotkeyMonitor {
    fn capabilities(&self) -> HotkeyCapabilities {
        HotkeyCapabilities {
            hold_supported: true,
            cancel_supported: true,
            requires_input_monitoring: true,
            requires_accessibility_for_paste: true,
            notes: Some(
                "Fn needs Input Monitoring. Toggle shortcuts and Escape use system hotkeys.".into(),
            ),
        }
    }

    fn permissions(&self) -> HotkeyPermissions {
        // SAFETY: the trust check has no options and does not prompt.
        let accessibility = unsafe { AXIsProcessTrusted() } && CGPreflightPostEventAccess();
        HotkeyPermissions {
            accessibility: permission(accessibility),
            input_monitoring: permission(CGPreflightListenEventAccess()),
        }
    }

    fn start(
        &self,
        bindings: HotkeyBindings,
        on_event: HotkeyCallback,
    ) -> Result<Box<dyn HotkeySubscription>> {
        let main = MainThreadMarker::new().ok_or_else(|| {
            Error::Unsupported("macOS dictation shortcuts require the main thread".into())
        })?;
        let mut state = Box::new(CarbonState {
            on_event,
            chords: RefCell::default(),
            cancel: RefCell::default(),
        });
        let event_types = [HOTKEY_PRESSED, HOTKEY_RELEASED].map(|kind| EventTypeSpec {
            class: EVENT_CLASS_KEYBOARD,
            kind,
        });
        let mut handler = ptr::null_mut();
        // SAFETY: equivalent to the SDK's InstallApplicationEventHandler macro.
        // The event type array is consumed synchronously; state stays allocated
        // through removal of the handler on GPUI's main thread.
        let status = unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                carbon_event,
                event_types.len() as u32,
                event_types.as_ptr(),
                ptr::from_mut(state.as_mut()).cast(),
                &mut handler,
            )
        };
        if status != 0 {
            return Err(Error::Unsupported(format!(
                "macOS could not install dictation shortcuts (OSStatus {status})"
            )));
        }
        let subscription = MacHotkeySubscription {
            handler,
            state,
            tap: RefCell::default(),
            _main: main,
        };
        subscription.set_bindings(bindings)?;
        Ok(Box::new(subscription))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::parse_hotkey;

    #[test]
    fn carbon_key_codes_and_modifiers_match_the_sdk() {
        for (binding, code, modifiers) in [
            ("Option+Space", 49, 1 << 11),
            ("Option+Shift+Space", 49, (1 << 11) | (1 << 9)),
            ("Ctrl+Alt+Space", 49, (1 << 12) | (1 << 11)),
            ("Esc", 53, 0),
            ("Command+V", 9, 1 << 8),
            ("Ctrl+F20", 90, 1 << 12),
            ("Option+`", 50, 1 << 11),
        ] {
            let chord = carbon_chord(parse_hotkey(binding).unwrap()).unwrap();
            assert_eq!(
                (chord.code, chord.modifiers),
                (code, modifiers),
                "{binding}"
            );
        }
    }

    #[test]
    fn fn_combo_cancels_once_and_release_does_not_deliver() {
        let hold = FnHold::default();
        assert_eq!(hold.flags_changed(true), Some(HotkeyAction::HoldDown));
        assert_eq!(hold.flags_changed(true), None);
        assert_eq!(hold.cancel(), Some(HotkeyAction::Cancel));
        assert_eq!(hold.cancel(), None);
        assert_eq!(hold.flags_changed(false), None);
        assert_eq!(hold.flags_changed(true), Some(HotkeyAction::HoldDown));
        assert_eq!(hold.flags_changed(false), Some(HotkeyAction::HoldUp));
    }
}
