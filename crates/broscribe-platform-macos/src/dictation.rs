//! Dictation services on macOS. Carbon and the listen-only Fn tap run on
//! GPUI's main loop. The output and audio adapters can be called by workers.

mod mute;
mod output;

pub use mute::MacSystemAudioMuter;
pub use output::MacDictationOutput;
pub(crate) use output::document_editor;

use std::cell::{Cell, RefCell};
use std::ffi::{c_short, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};

use broscribe_platform::{
    Error, GlobalHotkeyMonitor, HotkeyAction, HotkeyBinding, HotkeyBindings, HotkeyCallback,
    HotkeyCapabilities, HotkeyKey, HotkeyKind, HotkeyModifiers, HotkeyPermissions,
    HotkeyRegistrationIssue, HotkeyRegistrationReport, HotkeySubscription, PermissionState, Result,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::{Encoding, MainThreadMarker, RefEncode, class, msg_send};
use objc2_app_kit::NSEvent;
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
const EXCLUSIVE: u32 = 1;
const NOT_HANDLED: i32 = -9874;
const HOTKEY_EXISTS: i32 = -9878;
const FN_KEYCODE: i64 = 63;
const NX_SYSDEFINED: u32 = 14;
const NX_SUBTYPE_AUX_CONTROL_BUTTONS: c_short = 8;
// Indices are Apple's ANSI virtual key codes (HIToolbox/Events.h).
// Zero bytes mark codes that have no corresponding character here.
const ANSI_KEYS: &[u8; 51] = b"ASDFHGZXCV\0BQWERYT123465=97-80]OU[IP\0LJ'K;\\,/NM.\0\0`";
static NEXT_HOTKEY_ID: AtomicU32 = AtomicU32::new(1);

type CarbonRef = *mut c_void;

#[repr(C)]
struct RawCGEvent {
    _priv: [u8; 0],
}

// SAFETY: matches Core Graphics' `__CGEvent` pointer encoding so we can pass
// `CGEventRef` to `[NSEvent eventWithCGEvent:]` without adding a Cargo feature.
unsafe impl RefEncode for RawCGEvent {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CGEvent", &[]));
}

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
        type_count: libc::c_ulong,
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

pub(crate) fn event_input_secure() -> bool {
    // SAFETY: the no-argument Carbon query only reads session state.
    unsafe { IsSecureEventInputEnabled() != 0 }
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

type PlannedBindings = (
    Vec<(HotkeyKind, CarbonChord, HotkeyAction)>,
    Vec<HotkeyRegistrationIssue>,
);

fn plan_carbon_bindings(bindings: HotkeyBindings) -> Result<PlannedBindings> {
    let mut desired = Vec::new();
    let mut failed = Vec::new();
    for (kind, binding, action) in [
        (HotkeyKind::Toggle, bindings.toggle, HotkeyAction::Toggle),
        (HotkeyKind::AiToggle, bindings.ai, HotkeyAction::AiToggle),
    ] {
        let Some(binding) = binding else {
            continue;
        };
        match carbon_chord(binding) {
            Ok(chord) => desired.push((kind, chord, action)),
            Err(err) => failed.push(HotkeyRegistrationIssue {
                kind,
                already_in_use: false,
                permission_missing: false,
                message: err.to_string(),
            }),
        }
    }
    if desired.iter().any(|(_, chord, _)| *chord == ESC)
        || matches!(desired.as_slice(), [(_, a, _), (_, b, _)] if a == b)
    {
        return Err(Error::InvalidInput(
            "dictation shortcuts must be distinct; Escape is reserved for cancel".into(),
        ));
    }
    Ok((desired, failed))
}

struct RegisteredHotkey {
    native: CarbonRef,
    chord: CarbonChord,
    id: u32,
    action: Cell<HotkeyAction>,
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
    // SAFETY: the handler is installed on the main thread with a leaked CarbonState
    // that stays live until RemoveEventHandler succeeds. Release borrows before user code.
    let state = unsafe { &*context.cast::<CarbonState>() };
    let action = {
        let chords = state.chords.borrow();
        let cancel = state.cancel.borrow();
        chords
            .iter()
            .chain(cancel.iter())
            .find(|entry| entry.id == key.id)
            .map(|hotkey| hotkey.action.get())
    };
    let Some(action) = action else {
        return NOT_HANDLED;
    };
    let callback = state.on_event.clone();
    let _ = catch_unwind(AssertUnwindSafe(|| callback(action)));
    0
}

fn has_other_modifiers(flags: CGEventFlags) -> bool {
    flags.intersects(
        CGEventFlags::MaskShift
            | CGEventFlags::MaskControl
            | CGEventFlags::MaskAlternate
            | CGEventFlags::MaskCommand,
    )
}

#[derive(Default)]
struct FnHold(Cell<bool>);

impl FnHold {
    fn is_down(&self) -> bool {
        self.0.get()
    }

    fn flags_changed(&self, down: bool, other_modifiers: bool) -> Option<HotkeyAction> {
        if other_modifiers {
            return self.cancel();
        }
        (self.0.replace(down) != down).then_some(if down {
            HotkeyAction::HoldDown
        } else {
            HotkeyAction::HoldUp
        })
    }

    fn other_flags_changed(&self, other_modifiers: bool) -> Option<HotkeyAction> {
        other_modifiers.then(|| self.cancel()).flatten()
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
    // SAFETY: the main run loop only calls this while the tap owns this leaked context.
    let state = unsafe { &*context.cast::<FnContext>() };
    let action = match kind {
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
            // SAFETY: the tap owns its port for the lifetime of the context.
            CGEvent::tap_enable(unsafe { &*state.port.get() }, true);
            state.hold.cancel()
        }
        CGEventType::KeyDown => state.hold.cancel(),
        CGEventType::FlagsChanged => {
            // SAFETY: a flags event points to the live event for this callback.
            let received = Some(unsafe { event.as_ref() });
            let flags = CGEvent::flags(received);
            let other = has_other_modifiers(flags);
            if CGEvent::integer_value_field(received, CGEventField::KeyboardEventKeycode)
                != FN_KEYCODE
            {
                state.hold.other_flags_changed(other)
            } else {
                state
                    .hold
                    .flags_changed(flags.contains(CGEventFlags::MaskSecondaryFn), other)
            }
        }
        other if other.0 == NX_SYSDEFINED && state.hold.is_down() => {
            let is_media_key = autoreleasepool(|_| {
                // SAFETY: `event` is a live `CGEventRef` valid for this callback and
                // matches `[NSEvent eventWithCGEvent:]`.
                let ns_event: Option<Retained<NSEvent>> = unsafe {
                    msg_send![
                        class!(NSEvent),
                        eventWithCGEvent: event.as_ptr().cast::<RawCGEvent>()
                    ]
                };
                ns_event.is_some_and(|e| e.subtype().0 == NX_SUBTYPE_AUX_CONTROL_BUTTONS)
            });
            is_media_key.then(|| state.hold.cancel()).flatten()
        }
        _ => None,
    };
    if let Some(action) = action {
        let callback = state.on_event.clone();
        let _ = catch_unwind(AssertUnwindSafe(|| callback(action)));
    }
    event.as_ptr()
}

struct FnTap {
    port: CFRetained<CFMachPort>,
    source: CFRetained<CFRunLoopSource>,
    run_loop: CFRetained<CFRunLoop>,
    context: NonNull<FnContext>,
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
        let context = NonNull::new(Box::into_raw(Box::new(FnContext {
            hold: FnHold::default(),
            port: Cell::default(),
            on_event,
        })))
        .expect("Box::into_raw is non-null");
        let mask = (1u64 << CGEventType::FlagsChanged.0)
            | (1u64 << CGEventType::KeyDown.0)
            | (1u64 << NX_SYSDEFINED);
        // SAFETY: the raw context allocation stays untouched by Box until Drop after
        // the tap and run loop source are torn down on this same thread.
        let Some(port) = (unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::ListenOnly,
                mask,
                Some(fn_event),
                context.as_ptr().cast(),
            )
        }) else {
            // SAFETY: tap creation failed before anything else held `context`.
            drop(unsafe { Box::from_raw(context.as_ptr()) });
            return Err(Error::Unsupported(
                "macOS could not start the Fn event tap".into(),
            ));
        };
        let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
            port.invalidate();
            // SAFETY: source creation failed before attaching to the run loop; port is invalidated.
            drop(unsafe { Box::from_raw(context.as_ptr()) });
            return Err(Error::Unsupported(
                "macOS could not create the Fn run loop source".into(),
            ));
        };
        // SAFETY: `context` was just allocated cleanly on this thread.
        unsafe { context.as_ref() }.port.set(&*port);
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
        // SAFETY: allocated via `Box::into_raw`; run loop source and mach port are invalidated.
        drop(unsafe { Box::from_raw(self.context.as_ptr()) });
    }
}

struct MacHotkeySubscription {
    handler: CarbonRef,
    state: NonNull<CarbonState>,
    tap: RefCell<Option<FnTap>>,
    _main: MainThreadMarker,
}

impl MacHotkeySubscription {
    fn state(&self) -> &CarbonState {
        // SAFETY: `state` stays alive on this main thread until `Drop` frees it
        // after `RemoveEventHandler` succeeds.
        unsafe { self.state.as_ref() }
    }
}

impl Drop for MacHotkeySubscription {
    fn drop(&mut self) {
        self.tap.borrow_mut().take();
        {
            let state = self.state();
            state.chords.borrow_mut().clear();
            *state.cancel.borrow_mut() = None;
        }
        // SAFETY: the subscription owns the installed handler and its callback state.
        // Only free `self.state` when Carbon confirms handler removal.
        let status = unsafe { RemoveEventHandler(self.handler) };
        if status == 0 {
            // SAFETY: created with `Box::into_raw` in `start()`, and handler is removed.
            drop(unsafe { Box::from_raw(self.state.as_ptr()) });
        }
    }
}

impl HotkeySubscription for MacHotkeySubscription {
    fn set_bindings(&self, bindings: HotkeyBindings) -> Result<HotkeyRegistrationReport> {
        let hold = match bindings.hold {
            None => false,
            Some(HotkeyBinding {
                key: HotkeyKey::Fn,
                modifiers,
            }) if modifiers == HotkeyModifiers::default() => true,
            Some(_) => return Err(Error::InvalidInput("macOS hold-to-dictate uses Fn".into())),
        };
        let (desired, failed) = plan_carbon_bindings(bindings)?;

        let state = self.state();
        let mut report = HotkeyRegistrationReport { failed };
        let mut chords = state.chords.borrow_mut();
        let mut tap = self.tap.borrow_mut();
        chords.retain(|entry| {
            if let Some(&(_, _, action)) =
                desired.iter().find(|(_, chord, _)| *chord == entry.chord)
            {
                entry.action.set(action);
                true
            } else {
                false
            }
        });
        for &(kind, chord, action) in &desired {
            if chords.iter().any(|entry| entry.chord == chord) {
                continue;
            }
            match RegisteredHotkey::new(chord, action) {
                Ok(hotkey) => chords.push(hotkey),
                Err(err) => report.failed.push(HotkeyRegistrationIssue {
                    kind,
                    already_in_use: matches!(err, Error::AlreadyExists(_)),
                    permission_missing: false,
                    message: err.to_string(),
                }),
            }
        }
        if hold && tap.is_none() {
            match FnTap::new(state.on_event.clone()) {
                Ok(new_tap) => *tap = Some(new_tap),
                Err(err) => report.failed.push(HotkeyRegistrationIssue {
                    kind: HotkeyKind::Hold,
                    already_in_use: false,
                    permission_missing: !CGPreflightListenEventAccess(),
                    message: err.to_string(),
                }),
            }
        }
        let cancelled = !hold
            && tap
                .take()
                // SAFETY: `old.context` stays alive until `old` drops at the end of `is_some_and`.
                .is_some_and(|old| unsafe { old.context.as_ref() }.hold.cancel().is_some());
        drop(tap);
        drop(chords);
        if cancelled {
            (state.on_event)(HotkeyAction::Cancel);
        }
        Ok(report)
    }

    fn set_cancel_active(&self, active: bool) -> Result<()> {
        let mut cancel = self.state().cancel.borrow_mut();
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
            elevated_targets_copy_only: false,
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
    ) -> Result<(Box<dyn HotkeySubscription>, HotkeyRegistrationReport)> {
        let main = MainThreadMarker::new().ok_or_else(|| {
            Error::Unsupported("macOS dictation shortcuts require the main thread".into())
        })?;
        let state = NonNull::new(Box::into_raw(Box::new(CarbonState {
            on_event,
            chords: RefCell::default(),
            cancel: RefCell::default(),
        })))
        .expect("Box::into_raw is non-null");
        let event_type = EventTypeSpec {
            class: EVENT_CLASS_KEYBOARD,
            kind: HOTKEY_PRESSED,
        };
        let mut handler = ptr::null_mut();
        // SAFETY: equivalent to the SDK's InstallApplicationEventHandler macro.
        // The event type array is consumed synchronously; `state` stays allocated
        // until RemoveEventHandler succeeds on GPUI's main thread.
        let status = unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                carbon_event,
                1 as libc::c_ulong,
                ptr::from_ref(&event_type),
                state.as_ptr().cast(),
                &mut handler,
            )
        };
        if status != 0 {
            // SAFETY: installation failed synchronously before Carbon held `state`.
            drop(unsafe { Box::from_raw(state.as_ptr()) });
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
        let report = subscription.set_bindings(bindings)?;
        Ok((Box::new(subscription), report))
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
        assert_eq!(
            hold.flags_changed(true, false),
            Some(HotkeyAction::HoldDown)
        );
        assert_eq!(hold.flags_changed(true, false), None);
        assert_eq!(hold.other_flags_changed(false), None);
        assert_eq!(hold.other_flags_changed(true), Some(HotkeyAction::Cancel));
        assert_eq!(hold.cancel(), None);
        assert_eq!(hold.flags_changed(false, false), None);
        // Pressing another modifier together with Fn never starts a hold.
        assert_eq!(hold.flags_changed(true, true), None);
        assert_eq!(hold.flags_changed(false, false), None);
        // An unmodified Fn hold still completes cleanly.
        assert_eq!(
            hold.flags_changed(true, false),
            Some(HotkeyAction::HoldDown)
        );
        assert_eq!(hold.flags_changed(false, false), Some(HotkeyAction::HoldUp));
    }

    #[test]
    fn unsupported_carbon_mapping_reports_per_shortcut_without_dropping_valid_sibling() {
        let bindings = HotkeyBindings {
            toggle: Some(parse_hotkey("Ctrl+F21").unwrap()),
            ai: Some(parse_hotkey("Ctrl+Option+Space").unwrap()),
            ..Default::default()
        };
        let (desired, failed) = plan_carbon_bindings(bindings).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].kind, HotkeyKind::Toggle);
        assert_eq!(desired.len(), 1);
        assert_eq!(desired[0].0, HotkeyKind::AiToggle);

        let duplicate = HotkeyBindings {
            toggle: Some(parse_hotkey("Option+Space").unwrap()),
            ai: Some(parse_hotkey("Option+Space").unwrap()),
            ..Default::default()
        };
        assert!(matches!(
            plan_carbon_bindings(duplicate),
            Err(Error::InvalidInput(_))
        ));

        let reserved_esc = HotkeyBindings {
            toggle: Some(parse_hotkey("Esc").unwrap()),
            ..Default::default()
        };
        assert!(matches!(
            plan_carbon_bindings(reserved_esc),
            Err(Error::InvalidInput(_))
        ));
    }
}
