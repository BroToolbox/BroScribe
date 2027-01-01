//! AppKit state stays on the main thread. The worker compares the panel
//! and the selected editor against the same window-server snapshot.

use super::{
    WindowDict, appkit_rect, bounds, display_for, number, on_screen, opacity, rect, unobscured,
};
use crate::overlay::{editor_in_front, ns_window};
use broscribe_platform::AxRect;
use objc2::MainThreadMarker;
use objc2::rc::Weak;
use objc2_app_kit::{NSFloatingWindowLevel, NSScreen, NSWindow, NSWindowStyleMask};
use objc2_core_foundation::CFArray;
use objc2_core_graphics::{kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerPID};
use raw_window_handle::HasWindowHandle;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Panel {
    editor_pid: u32,
    id: u64,
    frame: AxRect,
    scale: f64,
}

impl Panel {
    pub(super) fn bind(
        window: &dyn HasWindowHandle,
        pid: u32,
    ) -> Option<(Self, Box<dyn Fn() -> bool>)> {
        let mtm = MainThreadMarker::new()?;
        let panel = ns_window(window, mtm).ok()?;
        let expected = Self::sample(&panel, pid, mtm)?;
        let weak = Weak::from_retained(&panel);
        Some((
            expected,
            Box::new(move || {
                weak.load().and_then(|panel| Self::sample(&panel, pid, mtm)) == Some(expected)
            }),
        ))
    }

    fn sample(panel: &NSWindow, editor_pid: u32, mtm: MainThreadMarker) -> Option<Self> {
        if !editor_in_front(editor_pid)
            || !panel.isKeyWindow()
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
