//! A hidden top-level window receives power broadcasts on GPUI's thread.
//! A message-only window would miss those broadcasts.
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::{Rc, Weak},
    sync::Arc,
};

use broscribe_platform::visual_context::{DesktopInterruptions, DesktopReady, DesktopSubscription};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            Power::{
                HPOWERNOTIFY, RegisterPowerSettingNotification, RegisterSuspendResumeNotification,
                UnregisterPowerSettingNotification, UnregisterSuspendResumeNotification,
            },
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            SystemServices::GUID_SESSION_DISPLAY_STATUS,
        },
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

pub struct WinDesktopInterruptions;

struct Observer {
    hwnd: Cell<Option<HWND>>,
    registered: Cell<bool>,
    suspend: Cell<Option<HPOWERNOTIFY>>,
    display: Cell<Option<HPOWERNOTIFY>>,
    initial_display: Cell<Option<DesktopReady>>,
    interrupt: Arc<dyn Fn() + Send + Sync>,
}

// No application pointers in message parameters. Release the borrow
// before invoking code that might synchronously dispatch more messages.
thread_local! {
    static OBSERVERS: RefCell<HashMap<usize, Weak<Observer>>> = RefCell::default();
}

struct Subscription {
    _window: Rc<Observer>,
}

impl DesktopSubscription for Subscription {}

impl Observer {
    fn install(interrupt: Arc<dyn Fn() + Send + Sync>) -> Option<Rc<Self>> {
        // SAFETY: the predefined class needs no parameters or parent.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }
        .ok()?;
        let observer = Rc::new(Self {
            hwnd: Cell::new(Some(hwnd)),
            registered: Cell::new(false),
            suspend: Cell::default(),
            display: Cell::default(),
            initial_display: Cell::default(),
            interrupt,
        });
        OBSERVERS
            .try_with(|map| {
                map.borrow_mut()
                    .insert(hwnd.0 as usize, Rc::downgrade(&observer))
            })
            .ok()?;
        // SAFETY: the window and its subclass live on this thread.
        unsafe { SetWindowSubclass(hwnd, Some(on_message), 1, 0) }
            .as_bool()
            .then_some(observer)
    }

    fn detach(&self, window_lost: bool) -> Option<HWND> {
        let hwnd = self.hwnd.take();
        if let Some(hwnd) = hwnd {
            let _ = OBSERVERS.try_with(|map| map.borrow_mut().remove(&(hwnd.0 as usize)));
            if window_lost {
                // Revoke before any native cleanup. A failing callback must
                // not prevent us from releasing the registration handles.
                let _ = catch_unwind(AssertUnwindSafe(|| (self.interrupt)()));
            }
        }
        self.initial_display.take();
        // SAFETY: take each handle once, including on partial registration.
        unsafe {
            if let Some(display) = self.display.take() {
                let _ = UnregisterPowerSettingNotification(display);
            }
            if let Some(suspend) = self.suspend.take() {
                let _ = UnregisterSuspendResumeNotification(suspend);
            }
        }
        let hwnd = hwnd?;
        if self.registered.replace(false) {
            // SAFETY: called once per successful registration before destruction.
            let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
        }
        Some(hwnd)
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if let Some(hwnd) = self.detach(false) {
            // SAFETY: the subscription cannot leave its creating thread.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
    }
}

impl DesktopInterruptions for WinDesktopInterruptions {
    fn subscribe(
        &self,
        interrupt: Arc<dyn Fn() + Send + Sync>,
        ready: DesktopReady,
    ) -> Option<Box<dyn DesktopSubscription>> {
        let observer = Observer::install(interrupt)?;
        let hwnd = observer.hwnd.get()?;
        // SAFETY: our hidden window belongs to the current session.
        unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.ok()?;
        observer.registered.set(true);
        observer.hwnd.get()?;
        // SAFETY: register only this window. A native call can dispatch
        // messages, including destruction, before returning.
        unsafe {
            let suspend =
                RegisterSuspendResumeNotification(HANDLE(hwnd.0), DEVICE_NOTIFY_WINDOW_HANDLE)
                    .ok()?;
            observer.suspend.set(Some(suspend));
            observer.hwnd.get()?;
            observer.initial_display.set(Some(ready));
            let display = RegisterPowerSettingNotification(
                HANDLE(hwnd.0),
                &GUID_SESSION_DISPLAY_STATUS,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
            .ok()?;
            observer.display.set(Some(display));
            observer.hwnd.get()?;
        }
        Some(Box::new(Subscription { _window: observer }))
    }
}

unsafe extern "system" fn on_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    // No unwinding across Win32. Both edges cancel and neither grants access.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if message == WM_NCDESTROY {
            // SAFETY: this subclass belongs to the window being destroyed.
            // Normal teardown already removed the observer from the map.
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(on_message), id) };
        }
        let Some(observer) = OBSERVERS
            .try_with(|map| map.borrow().get(&(hwnd.0 as usize)).and_then(Weak::upgrade))
            .ok()
            .flatten()
        else {
            return;
        };
        match message {
            WM_DESTROY | WM_NCDESTROY => {
                observer.detach(true);
                return;
            }
            WM_WTSSESSION_CHANGE | WM_QUERYENDSESSION | WM_ENDSESSION => {}
            WM_POWERBROADCAST if wparam.0 == PBT_POWERSETTINGCHANGE as usize => {
                // This window subscribes to one setting. Its first report
                // establishes the baseline, never visibility or lock state.
                // Missing reports time out. Never dereference a message pointer.
                if let Some(ready) = observer.initial_display.take() {
                    let _ = ready.send(());
                    return;
                }
            }
            WM_POWERBROADCAST
                if matches!(
                    wparam.0 as u32,
                    PBT_APMSUSPEND
                        | PBT_APMRESUMEAUTOMATIC
                        | PBT_APMRESUMESUSPEND
                        | PBT_APMRESUMECRITICAL
                ) => {}
            _ => return,
        }
        (observer.interrupt)();
    }));
    if message == WM_POWERBROADCAST && wparam.0 == PBT_POWERSETTINGCHANGE as usize {
        return LRESULT(1);
    }
    // SAFETY: forward the original message to preserve shutdown handling.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_the_affected_observer_expires_and_losing_its_window_revokes() {
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let watch = Observer::install(Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
        }))
        .unwrap();
        let hwnd = watch.hwnd.get().unwrap();
        let (ready, mut listening) = futures::channel::oneshot::channel();
        watch.initial_display.set(Some(ready));
        // SAFETY: synthetic messages to a private, same-thread window.
        unsafe {
            let display = Some(WPARAM(PBT_POWERSETTINGCHANGE as usize));
            SendMessageW(hwnd, WM_POWERBROADCAST, display, None);
            assert_eq!(listening.try_recv(), Ok(Some(())));
            assert_eq!(count.load(Ordering::SeqCst), 0);
            SendMessageW(hwnd, WM_POWERBROADCAST, display, None);
            assert_eq!(count.load(Ordering::SeqCst), 1);
            for (message, code) in [
                (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK),
                (WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK),
                (WM_POWERBROADCAST, PBT_APMSUSPEND),
                (WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC),
                (WM_NULL, 0),
            ] {
                SendMessageW(hwnd, message, Some(WPARAM(code as usize)), None);
            }
            assert_eq!(count.load(Ordering::SeqCst), 5);
            DestroyWindow(hwnd).unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), 6);
        assert!(watch.hwnd.get().is_none());
        let next = Observer::install(Arc::new(|| {})).unwrap();
        drop(watch);
        assert!(next.hwnd.get().is_some());
        drop(next);
        OBSERVERS.with_borrow(|map| assert!(map.is_empty()));
    }
}
