//! Observe the chosen process, never the system-wide focused application.
//! Notifications catch transitions between checks. They cannot establish
//! focus, so each inspection also compares the actual Accessibility objects.

use super::*;
use broscribe_platform::visual_context::{AttachDocumentFocus, DesktopSubscription};
use objc2_application_services::AXObserver;
use objc2_core_foundation::{CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};

pub(super) fn element(
    app: &AXUIElement,
    window: &Element,
    pid: u32,
    expected: Option<&Element>,
    check: &dyn Fn() -> Result<(), Stop>,
) -> Result<Element, Stop> {
    let read = |element: &AXUIElement, name| {
        check()?;
        copy_attribute(element, name)
            .ok()
            .and_then(|v| v.downcast::<AXUIElement>().ok())
            .ok_or(Stop::Denied)
    };
    if Element::from(read(app, "AXFocusedWindow")?) != *window {
        return Err(Stop::Denied);
    }
    let field = read(app, "AXFocusedUIElement")?;
    // Reject a change before another cancellation point. A pause while
    // looking up AXWindow cannot erase a transition we already observed.
    let key = Element::from(field.clone());
    if expected.is_some_and(|previous| previous != &key) {
        return Err(Stop::Denied);
    }
    let mut owner = 0;
    // SAFETY: the element has a checked type and the pid output is writable.
    if unsafe { field.pid(NonNull::from(&mut owner)) } != AXError::Success
        || u32::try_from(owner) != Ok(pid)
        || unsafe { field.set_messaging_timeout(AX_TIMEOUT) } != AXError::Success
    {
        return Err(Stop::Denied);
    }
    if key != *window && Element::from(read(&field, "AXWindow")?) != *window {
        return Err(Stop::Denied);
    }
    Ok(key)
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
    // SAFETY: non-prompting permission check.
    let ready = || current() && unsafe { AXIsProcessTrusted() };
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
