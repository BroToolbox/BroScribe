//! Invalidate a pending choice or preview across workspace transitions.
//! These notifications cannot establish the current lock state.

use std::{ptr::NonNull, sync::Arc};

use block2::RcBlock;
use broscribe_platform::visual_context::{DesktopInterruptions, DesktopReady, DesktopSubscription};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceSessionDidBecomeActiveNotification, NSWorkspaceSessionDidResignActiveNotification,
    NSWorkspaceWillPowerOffNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};

pub struct MacDesktopInterruptions;

struct Observers {
    center: Retained<NSNotificationCenter>,
    tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl DesktopSubscription for Observers {}

impl Drop for Observers {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            for token in &self.tokens {
                let observer: &AnyObject = (**token).as_ref();
                // SAFETY: this center issued all the retained observer tokens.
                unsafe { self.center.removeObserver(observer) }
            }
        });
    }
}

impl DesktopInterruptions for MacDesktopInterruptions {
    fn subscribe(
        &self,
        interrupt: Arc<dyn Fn() + Send + Sync>,
        ready: DesktopReady,
    ) -> Option<Box<dyn DesktopSubscription>> {
        let _main = MainThreadMarker::new()?;
        let observers = autoreleasepool(|_| {
            observe(
                NSWorkspace::sharedWorkspace().notificationCenter(),
                interrupt,
            )
        });
        ready.send(()).ok()?;
        Some(Box::new(observers))
    }
}

fn observe(
    center: Retained<NSNotificationCenter>,
    interrupt: Arc<dyn Fn() + Send + Sync>,
) -> Observers {
    // Both edges revoke. A delayed wake or session activation must never
    // restore a grant that predates the interruption.
    // SAFETY: these are AppKit's process-lifetime notification names.
    let names = unsafe {
        [
            NSWorkspaceWillSleepNotification,
            NSWorkspaceDidWakeNotification,
            NSWorkspaceScreensDidSleepNotification,
            NSWorkspaceScreensDidWakeNotification,
            NSWorkspaceSessionDidResignActiveNotification,
            NSWorkspaceSessionDidBecomeActiveNotification,
            NSWorkspaceActiveSpaceDidChangeNotification,
            NSWorkspaceWillPowerOffNotification,
        ]
    };
    let block = RcBlock::new(move |_: NonNull<NSNotification>| interrupt());
    let mut observers = Observers {
        center,
        tokens: Vec::new(),
    };
    for name in names {
        // SAFETY: the center copies the block. The callback owns only a
        // thread-safe cancellation signal. No GPUI access or queue hop.
        let token = unsafe {
            observers.center.addObserverForName_object_queue_usingBlock(
                Some(name),
                None,
                None,
                &block,
            )
        };
        observers.tokens.push(token);
    }
    observers
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn desktop_observer_cancels_on_both_edges_and_unregisters() {
        autoreleasepool(|_| {
            // An isolated center exercises AppKit names without signalling
            // real sleep, changing Spaces or notifying other observers.
            let center = NSNotificationCenter::new();
            let count = Arc::new(AtomicUsize::new(0));
            let called = count.clone();
            let watch = observe(
                center.clone(),
                Arc::new(move || {
                    called.fetch_add(1, Ordering::SeqCst);
                }),
            );
            let post = || {
                // SAFETY: valid AppKit constants, no payload and only our
                // observer registered on this private notification center.
                unsafe {
                    for name in [
                        NSWorkspaceWillSleepNotification,
                        NSWorkspaceDidWakeNotification,
                        NSWorkspaceScreensDidSleepNotification,
                        NSWorkspaceScreensDidWakeNotification,
                        NSWorkspaceSessionDidResignActiveNotification,
                        NSWorkspaceSessionDidBecomeActiveNotification,
                        NSWorkspaceActiveSpaceDidChangeNotification,
                        NSWorkspaceWillPowerOffNotification,
                    ] {
                        center.postNotificationName_object(name, None);
                    }
                }
            };
            post();
            assert_eq!(count.load(Ordering::SeqCst), 8);
            drop(watch);
            post();
            assert_eq!(count.load(Ordering::SeqCst), 8);
        });
    }
}
