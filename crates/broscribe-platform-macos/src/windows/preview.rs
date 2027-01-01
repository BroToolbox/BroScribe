//! AppKit state stays on the main thread. The worker compares the panel
//! and the selected editor against the same window-server snapshot.

use super::{
    WindowDict, appkit_rect, bounds, display_for, number, on_screen, opacity, rect, unobscured,
};
use crate::overlay::{editor_in_front, ns_window, recording_controls};
use broscribe_platform::{AxRect, DocumentPanelProbe};
use objc2::rc::Weak;
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityElement, NSApplication, NSFloatingWindowLevel, NSScreen,
    NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::CFArray;
use objc2_core_graphics::{kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerPID};
use objc2_foundation::{NSString, ns_string};
use raw_window_handle::HasWindowHandle;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Panel {
    editor_pid: u32,
    id: u64,
    frame: AxRect,
    scale: f64,
}

struct Presentation {
    expected: Panel,
    window: Weak<NSWindow>,
    mtm: MainThreadMarker,
    returned_keyboard: std::cell::Cell<bool>,
}

impl DocumentPanelProbe for Presentation {
    fn present(&self) -> bool {
        let Some(panel) = self.window.load() else {
            return false;
        };
        if panel.isKeyWindow() {
            self.returned_keyboard.set(false);
        } else if !self.returned_keyboard.get()
            || NSApplication::sharedApplication(self.mtm)
                .keyWindow()
                .is_some()
        {
            return false;
        }
        Panel::sample(&panel, self.expected.editor_pid, self.mtm) == Some(self.expected)
    }

    fn set_slide_keyboard(&self, slides: bool) -> bool {
        let Some(panel) = self.window.load() else {
            return false;
        };
        if !self.present() {
            return false;
        }
        if !slides {
            panel.makeKeyWindow();
            return panel.isKeyWindow() && self.present();
        }
        if !panel.isKeyWindow() {
            return false;
        }
        // Otherwise AppKit can give the key to the recording controls
        // instead of the slides. Restore them in the same main-loop turn,
        // before any early return. No grant exists during the transition.
        let controls = recording_controls(self.mtm);
        if let Some(controls) = &controls {
            if controls.attachedSheet().is_some() {
                return false;
            }
            controls.orderOut(None);
        }
        panel.orderOut(None);
        if let Some(controls) = controls {
            controls.orderFrontRegardless();
        }
        if !editor_in_front(self.expected.editor_pid) {
            return false;
        }
        panel.orderFrontRegardless();
        if panel.isKeyWindow() {
            return false;
        }
        self.returned_keyboard.set(true);
        self.present()
    }

    fn has_indicator(&self, status: &str, revoke: &str) -> bool {
        let Some(view) = self.window.load().and_then(|panel| panel.contentView()) else {
            return false;
        };
        let Some(root) = view.accessibilityChildren() else {
            return false;
        };
        let status = NSString::from_str(status);
        let revoke = NSString::from_str(revoke);
        let mut active = false;
        let mut actionable = false;
        // Only walk our own small AccessKit tree. Never ask for values,
        // including the label containing extracted terms.
        let mut pending = vec![root];
        let mut remaining = 64;
        while let Some(children) = pending.pop() {
            if children.len() > remaining {
                return false;
            }
            remaining -= children.len();
            for child in children.iter() {
                let Some(node) = child.downcast_ref::<NSAccessibilityElement>() else {
                    return false;
                };
                if node.isAccessibilityElement() {
                    if node.accessibilitySubrole().as_deref()
                        == Some(ns_string!("AXApplicationStatus"))
                    {
                        active |= node.accessibilityTitle().as_deref() == Some(&status);
                    } else if node.accessibilityRole().as_deref() == Some(ns_string!("AXButton"))
                        && node.accessibilityTitle().as_deref() == Some(&revoke)
                        && node.isAccessibilityEnabled()
                    {
                        // SAFETY: this is the valid, no-argument AppKit
                        // press selector. Query support without invoking it.
                        actionable |= unsafe {
                            node.isAccessibilitySelectorAllowed(sel!(accessibilityPerformPress))
                        };
                    }
                }
                if let Some(items) = node.accessibilityChildren() {
                    pending.push(items);
                }
            }
        }
        active && actionable
    }
}

impl Panel {
    pub(super) fn bind(
        window: &dyn HasWindowHandle,
        pid: u32,
    ) -> Option<(Self, Box<dyn DocumentPanelProbe>)> {
        let mtm = MainThreadMarker::new()?;
        let panel = ns_window(window, mtm).ok()?;
        if !panel.isKeyWindow() {
            return None;
        }
        let expected = Self::sample(&panel, pid, mtm)?;
        // The first query activates GPUI's lazy accessibility tree. Do it
        // before mounting the chooser so Allow doesn't see a placeholder.
        panel.contentView()?.accessibilityChildren()?;
        Some((
            expected,
            Box::new(Presentation {
                expected,
                window: Weak::from_retained(&panel),
                mtm,
                returned_keyboard: std::cell::Cell::new(false),
            }),
        ))
    }

    fn sample(panel: &NSWindow, editor_pid: u32, mtm: MainThreadMarker) -> Option<Self> {
        if !editor_in_front(editor_pid)
            || !panel.isVisible()
            || !panel.isOnActiveSpace()
            || panel.isMiniaturized()
            || panel.ignoresMouseEvents()
            || panel.attachedSheet().is_some()
            || !panel
                .styleMask()
                .contains(NSWindowStyleMask::NonactivatingPanel)
            || panel.level() != NSFloatingWindowLevel
            || panel.alphaValue() != 1.
        {
            return None;
        }
        let screen = panel.screen()?;
        let frame = rect(panel.frame());
        let scale = panel.backingScaleFactor();
        let id = u64::try_from(panel.windowNumber()).ok()?;
        if id == 0
            || !rect(screen.visibleFrame()).contains_rect(frame)
            || screen.backingScaleFactor() != scale
        {
            return None;
        }
        let height = NSScreen::screens(mtm).firstObject()?.frame().size.height;
        Some(Self {
            editor_pid,
            id,
            frame: appkit_rect(frame, height),
            scale,
        })
    }

    pub(super) fn check(
        &self,
        list: &CFArray<WindowDict>,
        editor_index: usize,
        pid: u32,
    ) -> Option<()> {
        if pid != self.editor_pid {
            return None;
        }
        // SAFETY: immutable Core Graphics window dictionary keys.
        let (id, owner, layer) = unsafe { (kCGWindowNumber, kCGWindowOwnerPID, kCGWindowLayer) };
        for (index, dict) in list.iter().take(editor_index).enumerate() {
            if u64::try_from(number(&dict, id)?).ok()? != self.id {
                continue;
            }
            if number(&dict, owner)? != i64::from(std::process::id())
                || number(&dict, layer)? != NSFloatingWindowLevel as i64
                || !on_screen(&dict)
                || opacity(&dict) != Some(1.)
                || bounds(&dict)? != self.frame
            {
                return None;
            }
            let (_, screen, scale) = display_for(self.frame)?;
            if f64::from(scale) != self.scale {
                return None;
            }
            // The whole panel must be clear, including the Revoke button.
            return unobscured(list, index, screen, scale, self.frame, self.id);
        }
        None
    }
}
