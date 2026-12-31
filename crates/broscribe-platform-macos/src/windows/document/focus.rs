//! Observe the chosen process, never the system-wide focused application.
//! Notifications catch transitions between checks. They cannot establish
//! focus, so each inspection also compares the actual Accessibility objects.

use super::*;
use broscribe_platform::visual_context::{AttachDocumentFocus, DesktopSubscription};
use objc2_application_services::AXObserver;
use objc2_core_foundation::{CFNull, CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

// Bound both the number of remote queries and the retained references.
const MAX_CONTROLS: usize = 16;

// Reject secure fields whether the provider reports a role or a subrole.
// Neither a missing role nor a failed subrole lookup can establish safety.
fn ordinary_role(value: &CFType, optional: bool) -> bool {
    let Some(name) = value.downcast_ref::<CFString>() else {
        return optional && absent(value);
    };
    if !(3..=128).contains(&name.length()) {
        return false;
    }
    let name = name.to_string();
    name.starts_with("AX")
        && name.bytes().all(|c| c.is_ascii_alphanumeric())
        && !matches!(name.as_str(), "AXSecureTextField" | "AXUnknown")
}

fn absent(value: &CFType) -> bool {
    value.downcast_ref::<CFNull>().is_some()
        || matches!(
            crate::ax::attribute_error(value),
            Some(AXError::AttributeUnsupported | AXError::NoValue)
        )
}

pub(super) fn path(
    app: &AXUIElement,
    window: &Element,
    pid: u32,
    expected: Option<&[Element]>,
    check: &dyn Fn() -> Result<(), Stop>,
) -> Result<Vec<Element>, Stop> {
    let read = |name| {
        check()?;
        copy_attribute(app, name)
            .ok()
            .and_then(|v| v.downcast::<AXUIElement>().ok())
            .ok_or(Stop::Denied)
    };
    if Element::from(read("AXFocusedWindow")?) != *window {
        return Err(Stop::Denied);
    }
    let mut node = read("AXFocusedUIElement")?;
    let names = control_attributes();
    let mut path = Vec::new();
    loop {
        // A pause cannot hide a change already returned by Accessibility.
        let key = Element::from(node.clone());
        if expected.is_some_and(|old| old.get(path.len()) != Some(&key)) {
            return Err(Stop::Denied);
        }
        // standard_frame already checks the window's role and subrole.
        if key == *window {
            path.push(key);
            if expected.is_some_and(|old| old.len() != path.len()) {
                return Err(Stop::Denied);
            }
            return Ok(path);
        }
        if path.len() >= MAX_CONTROLS || path.contains(&key) {
            return Err(Stop::Denied);
        }
        path.push(key);
        node = parent(&node, window, pid, &names, check, false)?;
    }
}

pub(super) fn control_attributes() -> CFRetained<CFArray<CFString>> {
    let names = ["AXRole", "AXSubrole", "AXWindow", "AXParent"].map(CFString::from_str);
    CFArray::from_retained_objects(&names)
}

pub(super) fn parent(
    node: &AXUIElement,
    window: &Element,
    pid: u32,
    names: &CFArray<CFString>,
    check: &dyn Fn() -> Result<(), Stop>,
    allow_missing_window: bool,
) -> Result<CFRetained<AXUIElement>, Stop> {
    let mut owner = 0;
    // SAFETY: each element has a checked type and the pid output is writable.
    if unsafe { node.pid(NonNull::from(&mut owner)) } != AXError::Success
        || u32::try_from(owner) != Ok(pid)
        || unsafe { node.set_messaging_timeout(AX_TIMEOUT) } != AXError::Success
    {
        return Err(Stop::Denied);
    }
    check()?;
    // Never request labels or values.
    let metadata = copy_attributes(node, names).map_err(|_| Stop::Denied)?;
    let at = |i| metadata.get(i).ok_or(Stop::Denied);
    if metadata.len() != names.len()
        || !ordinary_role(&*at(0)?, false)
        || !ordinary_role(&*at(1)?, true)
    {
        return Err(Stop::Denied);
    }
    let reported = at(2)?;
    if let Ok(owner) = reported.clone().downcast::<AXUIElement>() {
        if Element::from(owner) != *window {
            return Err(Stop::Denied);
        }
    } else if !allow_missing_window
        || !absent(&reported)
        || at(0)?.downcast_ref::<CFString>() != Some(&*CFString::from_str("AXGroup"))
    {
        return Err(Stop::Denied);
    }
    at(3)?.downcast::<AXUIElement>().map_err(|_| Stop::Denied)
}

type Interrupt = Arc<dyn Fn() + Send + Sync>;

// Keep a thin, stable pointer for the callback, including during handoff.
struct Context(Interrupt);

unsafe extern "C-unwind" fn changed(
    _: NonNull<AXObserver>,
    _: NonNull<AXUIElement>,
    _: NonNull<CFString>,
    context: *mut c_void,
) {
    // SAFETY: only the main loop can deliver a callback. Attached detaches
    // the source there before releasing the observer and its context.
    let interrupt = unsafe { &*context.cast::<Context>() }.0.clone();
    let _ = catch_unwind(AssertUnwindSafe(|| interrupt()));
}

struct Prepared {
    observer: CFRetained<AXObserver>,
    context: Arc<Context>,
}

// SAFETY: the worker exclusively owns the observer until handing it to
// the main loop. Its source is not scheduled yet. Attached is main-thread only.
unsafe impl Send for Prepared {}

struct Attached {
    run_loop: CFRetained<CFRunLoop>,
    source: CFRetained<CFRunLoopSource>,
    _watch: Prepared,
}

impl DesktopSubscription for Attached {}

impl Drop for Attached {
    fn drop(&mut self) {
        // SAFETY: immutable Core Foundation constant. Detach first, then
        // release the observer without making more calls to the app.
        self.run_loop
            .remove_source(Some(&self.source), unsafe { kCFRunLoopCommonModes });
        self.source.invalidate();
    }
}

impl Prepared {
    fn attach(self) -> Option<Box<dyn DesktopSubscription>> {
        MainThreadMarker::new()?;
        let run_loop = CFRunLoop::current()?;
        // SAFETY: the observer remains alive for the lifetime of the source.
        let source = unsafe { self.observer.run_loop_source() };
        let watch = Attached {
            run_loop,
            source,
            _watch: self,
        };
        // SAFETY: immutable Core Foundation constant.
        let mode = unsafe { kCFRunLoopCommonModes };
        watch.run_loop.add_source(Some(&watch.source), mode);
        if !watch.source.is_valid() || !watch.run_loop.contains_source(Some(&watch.source), mode) {
            return None;
        }
        Some(Box::new(watch))
    }
}

pub(super) fn prepare(
    pid: u32,
    interrupt: Interrupt,
    current: &dyn Fn() -> bool,
) -> Option<AttachDocumentFocus> {
    let ready = || current() && permitted();
    if !ready() {
        return None;
    }
    let pid = pid.try_into().ok()?;
    // SAFETY: a positive PID verified by the window inspection.
    let app = unsafe { AXUIElement::new_application(pid) };
    // SAFETY: set a timeout on our own application element.
    if unsafe { app.set_messaging_timeout(AX_TIMEOUT) } != AXError::Success {
        return None;
    }
    let mut raw = ptr::null_mut();
    // SAFETY: valid callback and writable output for the new observer.
    if unsafe { AXObserver::create(pid, Some(changed), NonNull::from(&mut raw)) }
        != AXError::Success
    {
        return None;
    }
    let pending = Prepared {
        // SAFETY: the create function returned a retained observer.
        observer: unsafe { CFRetained::from_raw(NonNull::new(raw)?) },
        context: Arc::new(Context(interrupt)),
    };
    let context = Arc::as_ptr(&pending.context).cast_mut().cast();
    for name in ["AXFocusedWindowChanged", "AXFocusedUIElementChanged"] {
        if !ready() {
            return None;
        }
        let name = CFString::from_str(name);
        // SAFETY: the context stays alive until after the observer is released.
        if unsafe { pending.observer.add_notification(&app, &name, context) } != AXError::Success {
            return None;
        }
    }
    Some(Box::new(move || pending.attach()))
}

#[test]
fn an_optional_subrole_can_be_absent_but_must_not_hide_a_protected_control() {
    // SAFETY: immutable Core Foundation placeholder for a missing slot.
    let missing: &CFType = unsafe { objc2_core_foundation::kCFNull }.unwrap();
    assert!(ordinary_role(missing, true));
    assert!(!ordinary_role(missing, false));
    assert!(!ordinary_role(CFBoolean::new(false), true));
    assert!(ordinary_role(&CFString::from_str("AXButton"), false));
    for role in ["AXSecureTextField", "AXUnknown", "AXButton\0", ""] {
        let value = CFString::from_str(role);
        assert!(!ordinary_role(&value, false));
        assert!(!ordinary_role(&value, true));
    }
}
