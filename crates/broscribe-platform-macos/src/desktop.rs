//! Invalidate a pending choice or preview across workspace transitions.
//! These notifications cannot establish the current lock state.

use std::{ptr::NonNull, sync::Arc};

use block2::RcBlock;
use broscribe_platform::visual_context::{DesktopInterruptions, DesktopReady, DesktopSubscription};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSWorkspace,
    NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceDidActivateApplicationNotification,
    NSWorkspaceDidDeactivateApplicationNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceSessionDidBecomeActiveNotification, NSWorkspaceSessionDidResignActiveNotification,
    NSWorkspaceWillPowerOffNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};

pub struct MacDesktopInterruptions;

struct Registration {
    center: Retained<NSNotificationCenter>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

struct Observers(Vec<Registration>);

impl DesktopSubscription for Observers {}

impl Drop for Observers {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            for entry in &self.0 {
                let observer: &AnyObject = (*entry.token).as_ref();
                // SAFETY: each token stays paired with its issuing center.
                unsafe { entry.center.removeObserver(observer) }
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
                NSNotificationCenter::defaultCenter(),
                interrupt,
            )
        });
        ready.send(()).ok()?;
        Some(Box::new(observers))
    }
}

fn observe(
    workspace: Retained<NSNotificationCenter>,
    application: Retained<NSNotificationCenter>,
    interrupt: Arc<dyn Fn() + Send + Sync>,
) -> Observers {
    // Both edges revoke. A delayed wake or session activation must never
    // restore a grant that predates the interruption.
    // SAFETY: these are AppKit's process-lifetime notification names.
    let workspace_names = unsafe {
        [
            NSWorkspaceDidActivateApplicationNotification,
            NSWorkspaceDidDeactivateApplicationNotification,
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
    // Display changes are posted on the default center. A move back to
    // the original configuration between probes must still end access.
    // SAFETY: process-lifetime AppKit constant.
    let display = unsafe { NSApplicationDidChangeScreenParametersNotification };
    let mut observers = Observers(Vec::new());
    for (center, name) in workspace_names
        .into_iter()
        .map(|name| (&workspace, name))
        .chain([(&application, display)])
    {
        // SAFETY: the center copies the block. The callback owns only a
        // thread-safe cancellation signal. No GPUI access or queue hop.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
        };
        observers.0.push(Registration {
            center: center.clone(),
            token,
        });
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
            // Isolated centers exercise AppKit names without signalling
            // real sleep, changing Spaces or notifying other observers.
            let workspace = NSNotificationCenter::new();
            let application = NSNotificationCenter::new();
            let count = Arc::new(AtomicUsize::new(0));
            let called = count.clone();
            let watch = observe(
                workspace.clone(),
                application.clone(),
                Arc::new(move || {
                    called.fetch_add(1, Ordering::SeqCst);
                }),
            );
            let post = || {
                // SAFETY: valid AppKit constants, no payload and only our
                // observer registered on this private notification center.
                unsafe {
                    for name in [
                        NSWorkspaceDidActivateApplicationNotification,
                        NSWorkspaceDidDeactivateApplicationNotification,
                        NSWorkspaceWillSleepNotification,
                        NSWorkspaceDidWakeNotification,
                        NSWorkspaceScreensDidSleepNotification,
                        NSWorkspaceScreensDidWakeNotification,
                        NSWorkspaceSessionDidResignActiveNotification,
                        NSWorkspaceSessionDidBecomeActiveNotification,
                        NSWorkspaceActiveSpaceDidChangeNotification,
                        NSWorkspaceWillPowerOffNotification,
                    ] {
                        workspace.postNotificationName_object(name, None);
                    }
                    application.postNotificationName_object(
                        NSApplicationDidChangeScreenParametersNotification,
                        None,
                    );
                }
            };
            post();
            assert_eq!(count.load(Ordering::SeqCst), 11);
            drop(watch);
            post();
            assert_eq!(count.load(Ordering::SeqCst), 11);
        });
    }
}
