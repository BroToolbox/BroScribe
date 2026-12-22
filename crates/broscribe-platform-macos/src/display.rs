//! Cocoa display accessibility settings, read on GPUI's main loop, with
//! push notifications (`NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification`,
//! `NSSystemColorsDidChangeNotification`, and `AppleColorPreferencesChangedNotification`)
//! so open windows require zero background polling wakeups.

use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::Arc;

use block2::RcBlock;
use broscribe_platform::{DisplayAccessibility, DisplayPreferences, DisplaySubscription};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSAppearance, NSAppearanceName, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSColor,
    NSColorSpace, NSSystemColorsDidChangeNotification, NSWorkspace,
    NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSObjectProtocol,
    NSOperationQueue, NSUserDefaults, ns_string,
};

struct MacDisplaySubscription {
    workspace_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    system_colors_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    distributed_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl DisplaySubscription for MacDisplaySubscription {}

impl Drop for MacDisplaySubscription {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            let ws_obs: &AnyObject = (*self.workspace_observer).as_ref();
            let colors_obs: &AnyObject = (*self.system_colors_observer).as_ref();
            let dist_obs: &AnyObject = (*self.distributed_observer).as_ref();
            // SAFETY: all three tokens were returned by `addObserverForName:` on
            // their respective notification centers.
            unsafe {
                NSWorkspace::sharedWorkspace()
                    .notificationCenter()
                    .removeObserver(ws_obs);
                NSNotificationCenter::defaultCenter().removeObserver(colors_obs);
                NSDistributedNotificationCenter::defaultCenter().removeObserver(dist_obs);
            }
        });
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MacDisplayAccessibility;

impl DisplayAccessibility for MacDisplayAccessibility {
    fn requires_main_thread(&self) -> bool {
        true
    }

    fn subscribe_changes(
        &self,
        on_change: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Box<dyn DisplaySubscription>> {
        let _main_thread = MainThreadMarker::new()?;
        autoreleasepool(|_| {
            let on_change = Arc::new(on_change);
            let ws_cb = Arc::clone(&on_change);
            let colors_cb = Arc::clone(&on_change);
            let ws_block = RcBlock::new(move |_note: NonNull<NSNotification>| {
                ws_cb();
            });
            let colors_block = RcBlock::new(move |_note: NonNull<NSNotification>| {
                colors_cb();
            });
            let dist_block = RcBlock::new(move |_note: NonNull<NSNotification>| {
                on_change();
            });
            let main_queue = NSOperationQueue::mainQueue();
            // SAFETY: `NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification`
            // and `NSSystemColorsDidChangeNotification` are AppKit constants, all
            // three observers deliver on the main queue, and
            // `MacDisplaySubscription::drop` unregisters every token.
            let workspace_observer = unsafe {
                NSWorkspace::sharedWorkspace()
                    .notificationCenter()
                    .addObserverForName_object_queue_usingBlock(
                        Some(NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification),
                        None,
                        Some(&main_queue),
                        &ws_block,
                    )
            };
            let system_colors_observer = unsafe {
                NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                    Some(NSSystemColorsDidChangeNotification),
                    None,
                    Some(&main_queue),
                    &colors_block,
                )
            };
            let distributed_observer = unsafe {
                NSDistributedNotificationCenter::defaultCenter()
                    .addObserverForName_object_queue_usingBlock(
                        Some(ns_string!("AppleColorPreferencesChangedNotification")),
                        None,
                        Some(&main_queue),
                        &dist_block,
                    )
            };
            Some(Box::new(MacDisplaySubscription {
                workspace_observer,
                system_colors_observer,
                distributed_observer,
            }) as Box<dyn DisplaySubscription>)
        })
    }

    fn increase_contrast(&self) -> bool {
        self.preferences().increase_contrast
    }

    fn reduce_transparency(&self) -> bool {
        self.preferences().reduce_transparency
    }

    fn forced_colors(&self) -> bool {
        false
    }

    fn accent(&self, dark: bool) -> Option<u32> {
        self.preferences().accent(dark)
    }

    fn preferences(&self) -> DisplayPreferences {
        let Some(_main_thread) = MainThreadMarker::new() else {
            return DisplayPreferences::default();
        };
        autoreleasepool(|_| {
            let workspace = NSWorkspace::sharedWorkspace();
            let mut preferences = DisplayPreferences {
                increase_contrast: workspace.accessibilityDisplayShouldIncreaseContrast(),
                reduce_transparency: workspace.accessibilityDisplayShouldReduceTransparency(),
                ..DisplayPreferences::default()
            };
            // Multicolor leaves the key unset and uses the app's own accent.
            // The preference key is not public API.
            let defaults = NSUserDefaults::standardUserDefaults();
            if defaults
                .objectForKey(ns_string!("AppleAccentColor"))
                .is_some()
            {
                // SAFETY: these immutable names are supplied by AppKit.
                preferences.light_accent = resolve_accent(unsafe { NSAppearanceNameAqua });
                preferences.dark_accent = resolve_accent(unsafe { NSAppearanceNameDarkAqua });
            }
            preferences
        })
    }
}

fn resolve_accent(name: &NSAppearanceName) -> Option<u32> {
    let appearance = NSAppearance::appearanceNamed(name)?;
    let accent = Cell::new(None);
    // AppKit restores the previous drawing appearance after the block.
    let block = RcBlock::new(|| {
        if let Some(colour) =
            NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
        {
            let channel = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u32;
            accent.set(Some(
                (channel(colour.redComponent()) << 16)
                    | (channel(colour.greenComponent()) << 8)
                    | channel(colour.blueComponent()),
            ));
        }
    });
    appearance.performAsCurrentDrawingAppearance(&block);
    accent.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_settings_require_the_main_loop() {
        assert!(MacDisplayAccessibility.requires_main_thread());
        let off_main = std::thread::spawn(|| MacDisplayAccessibility.preferences());
        assert_eq!(off_main.join().unwrap(), DisplayPreferences::default());
    }
}
