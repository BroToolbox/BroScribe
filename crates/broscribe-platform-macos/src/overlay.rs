//! The recording controls as a nonactivating overlay (design §4).
//!
//! GPUI creates `WindowKind::PopUp` windows as an `NSPanel` with the
//! `NonactivatingPanel` style at `NSPopUpWindowLevel`. The app creates the
//! panel hidden (`show: false`, `focus: false`) and hands its borrowed window
//! handle here before it is ever shown. This adapter only changes what the
//! style allows after construction: it lowers the level to
//! `NSFloatingWindowLevel` (above ordinary apps, never above system
//! prompts), keeps the panel on deactivation and on every Space (full-screen
//! ones included), places it (at the right edge of the screen under the
//! pointer, or where GPUI opened it when the app restores the frame the user
//! left it at), and shows it with `orderFrontRegardless`, so BroScribe never
//! becomes active and keyboard focus stays where it was. The style mask
//! itself is never changed.
//!
//! Everything runs on the main thread inside GPUI's loop: no second event
//! loop, no polling, no window lookups by title. The only observer is the
//! screen-configuration notification, owned by the returned presence and
//! removed when the panel (which owns that presence) is dropped.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::{Rc, Weak as RcWeak};

use block2::RcBlock;
use broscribe_platform::overlay::{
    CaptureExclusion, DictationOverlayPlacement, NotchGeometry, OVERLAY_INSET, OverlayCapability,
    OverlayFocus, OverlayPlacement, OverlayPresence, OverlayRect, RecordingOverlay, clamp_into,
    dictation_notch_frame, dictation_pill_frame, pick_screen, right_center,
};
use broscribe_platform::{AxRect, Error, Result};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{
    NSApplication, NSApplicationDidChangeScreenParametersNotification, NSEvent,
    NSFloatingWindowLevel, NSScreen, NSStatusWindowLevel, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSOperationQueue, NSPoint, NSProcessInfo, NSRect, NSSize,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// The macOS recording overlay.
#[derive(Default)]
pub struct MacRecordingOverlay {
    previous_key: RefCell<Option<Weak<NSWindow>>>,
    dictation_popups: RefCell<Vec<RcWeak<DictationPopup>>>,
}

// The recording controls and the preview use separate overlay adapters.
// Track only the single recording panel, never other app windows by title.
thread_local! {
    static CONTROLS: RefCell<Weak<NSWindow>> = RefCell::default();
}

pub(crate) fn recording_controls(_mtm: MainThreadMarker) -> Option<Retained<NSWindow>> {
    CONTROLS
        .with_borrow(Weak::load)
        .filter(|window| window.isVisible() && window.isOnActiveSpace() && !window.isMiniaturized())
}

// AppKit can choose the controls as the next key window even when
// closing a preview that has already returned the keyboard to the slides.
struct PreviewPresence {
    _presence: Box<dyn OverlayPresence>,
    mtm: MainThreadMarker,
}

impl OverlayPresence for PreviewPresence {}

impl Drop for PreviewPresence {
    fn drop(&mut self) {
        let Some(controls) = recording_controls(self.mtm) else {
            return;
        };
        // Switching to another app also dismisses the preview. Keep the
        // keyboard with that new app, without reactivating the source.
        let Some(pid) = foreground_app() else {
            return;
        };
        if controls.isKeyWindow() {
            return;
        }
        let id = controls.windowNumber();
        // GPUI queues the native close when it drops the GPUI window.
        // Check once behind it, only for the same controls and foreground app.
        dispatch2::DispatchQueue::main().exec_async(move || {
            if let Some(mtm) = MainThreadMarker::new()
                && let Some(controls) = recording_controls(mtm)
                && controls.windowNumber() == id
                && controls.isKeyWindow()
                && controls.attachedSheet().is_none()
                && foreground_app() == Some(pid)
            {
                controls.orderOut(None);
                controls.orderFrontRegardless();
            }
        });
    }
}

fn rect(r: NSRect) -> OverlayRect {
    OverlayRect::new(r.origin.x, r.origin.y, r.size.width, r.size.height)
}

fn ns_rect(r: OverlayRect) -> NSRect {
    NSRect::new(NSPoint::new(r.x, r.y), NSSize::new(r.width, r.height))
}

fn unsupported(why: impl Into<String>) -> Error {
    Error::Unsupported(why.into())
}

/// The `NSWindow` of the app's own view behind `window`.
pub(crate) fn ns_window(
    window: &dyn HasWindowHandle,
    _mtm: MainThreadMarker,
) -> Result<Retained<NSWindow>> {
    let handle = window
        .window_handle()
        .map_err(|e| unsupported(format!("recording controls has no native window: {e}")))?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return Err(unsupported("recording controls is not an AppKit window"));
    };
    // SAFETY: the handle is borrowed from the live window for this call, so
    // its NSView is alive; we are on the main thread (`_mtm`), where AppKit
    // views may be used.
    let view: &NSView = unsafe { appkit.ns_view.cast::<NSView>().as_ref() };
    view.window()
        .ok_or_else(|| unsupported("recording controls view is not in a window"))
}

/// The screen a first presentation uses: under the pointer, else the main
/// screen, else the primary one.
fn first_screen(mtm: MainThreadMarker) -> Option<Retained<NSScreen>> {
    let screens: Vec<Retained<NSScreen>> = NSScreen::screens(mtm).iter().collect();
    let frames: Vec<OverlayRect> = screens.iter().map(|s| rect(s.frame())).collect();
    let pointer = NSEvent::mouseLocation();
    let main = NSScreen::mainScreen(mtm).and_then(|main| {
        screens
            .iter()
            .position(|s| Retained::as_ptr(s) == Retained::as_ptr(&main))
    });
    let index = pick_screen(&frames, Some((pointer.x, pointer.y)), main)?;
    screens.into_iter().nth(index)
}

// All frames use AppKit points, including on secondary displays.
fn preview_frame(
    visible: OverlayRect,
    size: NSSize,
    editor: Option<AxRect>,
    controls: Option<OverlayRect>,
) -> Option<OverlayRect> {
    let right = right_center(visible, size.width, size.height, OVERLAY_INSET);
    let left = OverlayRect {
        x: visible.x + OVERLAY_INSET,
        ..right
    };
    let top = visible.top() - OVERLAY_INSET - right.height;
    let bottom = visible.y + OVERLAY_INSET;
    let editor = editor.map(|e| OverlayRect::new(e.x, e.y, e.width, e.height));
    let edges = [
        right,
        left,
        OverlayRect { y: top, ..right },
        OverlayRect { y: bottom, ..right },
        OverlayRect { y: top, ..left },
        OverlayRect { y: bottom, ..left },
    ];
    let mut fallback = None;
    let mut try_frame = |frame: &OverlayRect| {
        if !visible.contains(frame) || controls.is_some_and(|c| overlaps(*frame, c)) {
            return false;
        }
        // A smaller selection may clear the preview. Never cover Stop.
        fallback.get_or_insert(*frame);
        editor.is_none_or(|e| !overlaps(*frame, e))
    };
    if let Some(frame) = edges.into_iter().find(&mut try_frame) {
        return Some(frame);
    }
    // Both edges may be occupied. Try the gap between the two windows,
    // giving up the padding before giving up on the entire slide.
    if let Some(c) = controls {
        for gap in [OVERLAY_INSET, 0.] {
            let xs = [c.x - right.width - gap, c.right() + gap, right.x, left.x];
            let ys = [
                right.y,
                top,
                bottom,
                c.y - right.height - gap,
                c.top() + gap,
            ];
            for x in xs {
                for y in ys {
                    let frame = OverlayRect { x, y, ..right };
                    if try_frame(&frame) {
                        return Some(frame);
                    }
                }
            }
        }
    }
    fallback
}

fn overlaps(a: OverlayRect, b: OverlayRect) -> bool {
    a.x < b.right() && b.x < a.right() && a.y < b.top() && b.y < a.top()
}

fn notch_geometry(screen: &NSScreen) -> Option<NotchGeometry> {
    let frame = rect(screen.frame());
    let top_inset = screen.safeAreaInsets().top;
    let left = rect(screen.auxiliaryTopLeftArea());
    let right = rect(screen.auxiliaryTopRightArea());
    let left_edge = left.right();
    let right_edge = right.x;
    if top_inset <= 0.0
        || left.width <= 0.0
        || right.width <= 0.0
        || !(frame.x < left_edge && left_edge < right_edge && right_edge < frame.right())
    {
        return None;
    }
    Some(NotchGeometry {
        screen_frame: frame,
        notch_rect: OverlayRect::new(
            left_edge,
            frame.top() - top_inset,
            right_edge - left_edge,
            top_inset,
        ),
        top_inset,
    })
}

fn configure_panel(panel: &NSWindow) -> Result<()> {
    // GPUI must create a hidden PopUp window. Changing the style after
    // creation cannot make an ordinary AppKit window nonactivating.
    if !panel
        .styleMask()
        .contains(NSWindowStyleMask::NonactivatingPanel)
    {
        return Err(unsupported(
            "the overlay was not created as a nonactivating panel",
        ));
    }
    panel.setHidesOnDeactivate(false);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    Ok(())
}

struct DictationPopup {
    panel: Weak<NSWindow>,
    placement: Cell<DictationOverlayPlacement>,
    content_size: Cell<NSSize>,
    applied_size: Cell<NSSize>,
    applied_top_inset: Cell<f64>,
    superseded: Cell<bool>,
}

fn resolve_content_size(
    frame_size: (f64, f64),
    applied_size: (f64, f64),
    applied_top_inset: f64,
    previous_content: (f64, f64),
) -> (f64, f64) {
    if frame_size == applied_size {
        previous_content
    } else {
        (frame_size.0, (frame_size.1 - applied_top_inset).max(1.0))
    }
}

fn restored_content_frame(
    frame: (f64, f64, f64, f64),
    applied_size: (f64, f64),
    applied_top_inset: f64,
    previous_content: (f64, f64),
) -> Option<(f64, f64, f64, f64)> {
    if applied_top_inset <= 0.0 {
        return None;
    }
    let content = resolve_content_size(
        (frame.2, frame.3),
        applied_size,
        applied_top_inset,
        previous_content,
    );
    let delta = frame.3 - content.1;
    (delta > 0.0).then_some((frame.0, frame.1 + delta, frame.2, content.1))
}

impl Drop for DictationPopup {
    fn drop(&mut self) {
        if self.superseded.get() || MainThreadMarker::new().is_none() {
            return;
        }
        let Some(panel) = self.panel.load() else {
            return;
        };
        let frame = panel.frame();
        if let Some((x, y, width, height)) = restored_content_frame(
            (
                frame.origin.x,
                frame.origin.y,
                frame.size.width,
                frame.size.height,
            ),
            (
                self.applied_size.get().width,
                self.applied_size.get().height,
            ),
            self.applied_top_inset.get(),
            (
                self.content_size.get().width,
                self.content_size.get().height,
            ),
        ) {
            panel.setFrame_display(ns_rect(OverlayRect::new(x, y, width, height)), false);
        }
    }
}

impl DictationPopup {
    fn place(&self, panel: &NSWindow, screen: &NSScreen, display: bool) {
        let size = panel.frame().size;
        let content = resolve_content_size(
            (size.width, size.height),
            (
                self.applied_size.get().width,
                self.applied_size.get().height,
            ),
            self.applied_top_inset.get(),
            (
                self.content_size.get().width,
                self.content_size.get().height,
            ),
        );
        let size = NSSize::new(content.0, content.1);
        self.content_size.set(size);
        let placement = self.placement.get();
        let notch = (placement == DictationOverlayPlacement::Notch)
            .then(|| notch_geometry(screen))
            .flatten();
        let frame = if let Some(geometry) = notch {
            panel.setLevel(NSStatusWindowLevel + 1);
            dictation_notch_frame(geometry, size.width, size.height)
        } else {
            panel.setLevel(NSFloatingWindowLevel);
            dictation_pill_frame(
                rect(screen.visibleFrame()),
                size.width,
                size.height,
                placement,
            )
        };
        let frame = ns_rect(frame);
        self.applied_top_inset
            .set((frame.size.height - size.height).max(0.0));
        self.applied_size.set(frame.size);
        panel.setFrame_display(frame, display);
        self.applied_size.set(panel.frame().size);
    }
}

/// Moves `window` back inside its screen (the main one when it is on none)
/// only when it no longer fits there; a window the user placed stays put.
fn reclamp(window: &NSWindow, mtm: MainThreadMarker) {
    let Some(screen) = window.screen().or_else(|| NSScreen::mainScreen(mtm)) else {
        return;
    };
    if let Some(frame) = clamp_into(
        rect(window.frame()),
        rect(screen.visibleFrame()),
        OVERLAY_INSET,
    ) {
        window.setFrame_display(ns_rect(frame), true);
    }
}

/// Keeps the panel placed while it exists.
struct MacOverlayPresence {
    observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

fn observe_screens(on_change: impl Fn(MainThreadMarker) + 'static) -> Box<dyn OverlayPresence> {
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        if let Some(mtm) = MainThreadMarker::new() {
            on_change(mtm);
        }
    });
    // SAFETY: this is AppKit's own notification and is delivered on the
    // main queue. The returned presence removes the observer.
    let observer = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
            Some(&NSOperationQueue::mainQueue()),
            &block,
        )
    };
    Box::new(MacOverlayPresence { observer })
}

impl OverlayPresence for MacOverlayPresence {}

impl Drop for MacOverlayPresence {
    fn drop(&mut self) {
        let observer: &AnyObject = (*self.observer).as_ref();
        // SAFETY: `observer` is the token `addObserverForName:` returned.
        unsafe {
            NSNotificationCenter::defaultCenter().removeObserver(observer);
        }
    }
}

fn show_panel(panel: &Retained<NSWindow>) -> Box<dyn OverlayPresence> {
    panel.orderFrontRegardless();
    let weak = Weak::from_retained(panel);
    observe_screens(move |mtm| {
        if let Some(panel) = weak.load() {
            reclamp(&panel, mtm);
        }
    })
}

impl RecordingOverlay for MacRecordingOverlay {
    fn capability(&self) -> OverlayCapability {
        OverlayCapability::NonactivatingPanel
    }

    fn present_new(
        &self,
        window: &dyn HasWindowHandle,
        placement: OverlayPlacement,
    ) -> Result<Box<dyn OverlayPresence>> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("the recording overlay runs on the main thread only"))?;
        let panel = ns_window(window, mtm)?;
        configure_panel(&panel)?;
        panel.setLevel(NSFloatingWindowLevel);
        match placement {
            OverlayPlacement::RightEdge => {
                if let Some(screen) = first_screen(mtm) {
                    let size = panel.frame().size;
                    let frame = right_center(
                        rect(screen.visibleFrame()),
                        size.width,
                        size.height,
                        OVERLAY_INSET,
                    );
                    panel.setFrame_display(ns_rect(frame), false);
                }
            }
            // GPUI created it on the remembered display at the remembered
            // frame (PNL-56): moved only when it no longer fits there.
            OverlayPlacement::AsOpened => reclamp(&panel, mtm),
        }
        CONTROLS.set(Weak::from_retained(&panel));
        Ok(show_panel(&panel))
    }

    fn present_existing(&self, window: &dyn HasWindowHandle) -> Result<()> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("the recording overlay runs on the main thread only"))?;
        let panel = ns_window(window, mtm)?;
        reclamp(&panel, mtm);
        panel.orderFrontRegardless();
        Ok(())
    }

    fn notch_geometry_at_pointer(&self) -> Option<NotchGeometry> {
        first_screen(MainThreadMarker::new()?).and_then(|screen| notch_geometry(&screen))
    }

    fn present_dictation_popup(
        &self,
        window: &dyn HasWindowHandle,
        placement: DictationOverlayPlacement,
    ) -> Result<Box<dyn OverlayPresence>> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("the dictation popup requires the main thread"))?;
        let panel = ns_window(window, mtm)?;
        configure_panel(&panel)?;
        let screen =
            first_screen(mtm).ok_or_else(|| unsupported("no display for the dictation popup"))?;
        let frame_size = panel.frame().size;
        let seeded_content = {
            let mut popups = self.dictation_popups.borrow_mut();
            popups.retain(|popup| popup.strong_count() != 0);
            popups
                .iter()
                .rev()
                .filter_map(RcWeak::upgrade)
                .find(|existing| {
                    !existing.superseded.get()
                        && existing.panel.load().is_some_and(|candidate| {
                            Retained::as_ptr(&candidate) == Retained::as_ptr(&panel)
                        })
                })
                .map(|existing| {
                    let content = resolve_content_size(
                        (frame_size.width, frame_size.height),
                        (
                            existing.applied_size.get().width,
                            existing.applied_size.get().height,
                        ),
                        existing.applied_top_inset.get(),
                        (
                            existing.content_size.get().width,
                            existing.content_size.get().height,
                        ),
                    );
                    // Ownership of this panel's notch clearance transfers permanently.
                    existing.superseded.set(true);
                    NSSize::new(content.0, content.1)
                })
        };
        let popup = Rc::new(DictationPopup {
            panel: Weak::from_retained(&panel),
            placement: Cell::new(placement),
            content_size: Cell::new(seeded_content.unwrap_or(frame_size)),
            applied_size: Cell::new(frame_size),
            applied_top_inset: Cell::new(0.0),
            superseded: Cell::new(false),
        });
        {
            self.dictation_popups
                .borrow_mut()
                .push(Rc::downgrade(&popup));
        }
        popup.place(&panel, &screen, false);
        panel.orderFrontRegardless();
        Ok(observe_screens(move |mtm| {
            if !popup.superseded.get()
                && let Some(panel) = popup.panel.load()
                && let Some(screen) = panel.screen().or_else(|| first_screen(mtm))
            {
                popup.place(&panel, &screen, true);
            }
        }))
    }

    fn reposition_dictation_popup(
        &self,
        window: &dyn HasWindowHandle,
        placement: DictationOverlayPlacement,
    ) -> Result<()> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("the dictation popup requires the main thread"))?;
        let panel = ns_window(window, mtm)?;
        let popup = self
            .dictation_popups
            .borrow()
            .iter()
            .rev()
            .filter_map(RcWeak::upgrade)
            .find(|popup| {
                !popup.superseded.get()
                    && popup.panel.load().is_some_and(|candidate| {
                        Retained::as_ptr(&candidate) == Retained::as_ptr(&panel)
                    })
            })
            .ok_or_else(|| unsupported("the dictation popup has not been presented"))?;
        let screen =
            first_screen(mtm).ok_or_else(|| unsupported("no display for the dictation popup"))?;
        popup.placement.set(placement);
        popup.place(&panel, &screen, true);
        Ok(())
    }

    fn capture_exclusion_supported(&self) -> bool {
        // SharingType is not a reliable exclusion mechanism for the macOS 15+
        // capture stack. Report the capability conservatively until native verification.
        NSProcessInfo::processInfo()
            .operatingSystemVersion()
            .majorVersion
            < 15
    }

    fn set_capture_excluded(
        &self,
        window: &dyn HasWindowHandle,
        excluded: bool,
    ) -> Result<CaptureExclusion> {
        if !self.capture_exclusion_supported() {
            return Ok(CaptureExclusion::Unsupported);
        }
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("capture exclusion requires the main thread"))?;
        ns_window(window, mtm)?.setSharingType(if excluded {
            NSWindowSharingType::None
        } else {
            NSWindowSharingType::ReadOnly
        });
        Ok(CaptureExclusion::Applied)
    }

    fn focus_for_user_request(&self, window: &dyn HasWindowHandle) -> Result<OverlayFocus> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("panel focus requires the main thread"))?;
        let app = NSApplication::sharedApplication(mtm);
        if !app.isActive() {
            return Ok(OverlayFocus::Ignored);
        }
        let panel = ns_window(window, mtm)?;
        if !panel.isKeyWindow() {
            *self.previous_key.borrow_mut() = app.keyWindow().as_ref().map(Weak::from_retained);
            panel.makeKeyWindow();
        }
        Ok(OverlayFocus::Native)
    }

    fn present_document_preview(
        &self,
        window: &dyn HasWindowHandle,
        editor_pid: u32,
        editor_window: u64,
    ) -> Result<Box<dyn OverlayPresence>> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("the preview requires the main thread"))?;
        let panel = ns_window(window, mtm)?;
        if panel.isVisible() || !editor_in_front(editor_pid) {
            return Err(unsupported("the document app must be in front"));
        }
        // Only a dedicated nonactivating panel may temporarily own Escape.
        // Closing it returns the keyboard without activating another app.
        let screen = first_screen(mtm).ok_or_else(|| unsupported("no preview display"))?;
        let editor = crate::windows::editor_frame(editor_pid, editor_window, mtm);
        let controls = recording_controls(mtm).map(|w| rect(w.frame()));
        let frame = preview_frame(
            rect(screen.visibleFrame()),
            panel.frame().size,
            editor,
            controls,
        )
        .ok_or_else(|| unsupported("no room beside the recording controls"))?;
        configure_panel(&panel)?;
        panel.setLevel(NSFloatingWindowLevel);
        panel.setFrame_display(ns_rect(frame), false);
        if controls.is_some_and(|c| overlaps(rect(panel.frame()), c)) {
            return Err(unsupported(
                "the preview would cover the recording controls",
            ));
        }
        if !editor_in_front(editor_pid) {
            return Err(unsupported("the document app must be in front"));
        }
        let presence = show_panel(&panel);
        if editor_in_front(editor_pid) {
            panel.makeKeyWindow();
        }
        if !panel.isKeyWindow() || !editor_in_front(editor_pid) {
            panel.orderOut(None);
            return Err(unsupported("could not focus the document preview"));
        }
        Ok(Box::new(PreviewPresence {
            _presence: presence,
            mtm,
        }))
    }

    fn return_user_focus(&self, window: &dyn HasWindowHandle) -> Result<bool> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| unsupported("panel focus requires the main thread"))?;
        let panel = ns_window(window, mtm)?;
        let app = NSApplication::sharedApplication(mtm);
        if !app.isActive() || !panel.isKeyWindow() {
            return Ok(false);
        }
        let previous = self
            .previous_key
            .borrow_mut()
            .take()
            .and_then(|previous| previous.load());
        let usable = |window: &Retained<NSWindow>| {
            Retained::as_ptr(window) != Retained::as_ptr(&panel) && window.isVisible()
        };
        if let Some(previous) = previous
            .filter(usable)
            .or_else(|| app.mainWindow().filter(usable))
        {
            previous.makeKeyWindow();
            return Ok(true);
        }
        Ok(false)
    }
}

fn foreground_app() -> Option<u32> {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let pid = u32::try_from(app.processIdentifier()).ok()?;
    (pid != 0 && pid != std::process::id()).then_some(pid)
}

pub(crate) fn editor_in_front(pid: u32) -> bool {
    foreground_app() == Some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_avoids_the_editor_without_moving_it_or_shrinking_the_panel() {
        let screen = OverlayRect::new(-1500., -200., 1500., 900.);
        let size = NSSize::new(540., 500.);
        let right = right_center(screen, size.width, size.height, OVERLAY_INSET);
        let place = |x, y, width, height| {
            preview_frame(
                screen,
                size,
                Some(AxRect {
                    x,
                    y,
                    width,
                    height,
                }),
                None,
            )
            .unwrap()
        };
        let left = OverlayRect {
            x: screen.x + OVERLAY_INSET,
            ..right
        };
        assert_eq!(place(-420., 120., 300., 200.), left);
        assert_eq!(place(-1350., 120., 300., 200.), right);
        assert!(place(-1500., -200., 1500., 300.).y >= 100.);
        assert_eq!(place(-1500., -200., 1500., 900.), right);
    }

    #[test]
    fn preview_fits_between_slides_and_controls_or_leaves_stop_accessible() {
        let screen = OverlayRect::new(-1512., 54., 1512., 894.);
        let size = NSSize::new(540., 500.);
        let controls = right_center(screen, 420., 712., OVERLAY_INSET);
        let place = |width| {
            let slides = AxRect {
                x: screen.x,
                y: screen.y,
                width,
                height: screen.height,
            };
            preview_frame(screen, size, Some(slides), Some(controls)).unwrap()
        };
        assert_eq!(place(510.).x, controls.x - OVERLAY_INSET - size.width);
        assert_eq!(place(536.).x, controls.x - size.width);
        assert!(!overlaps(place(screen.width), controls));
        let small = OverlayRect::new(0., 0., 900., 650.);
        let controls = right_center(small, 420., 600., OVERLAY_INSET);
        assert_eq!(preview_frame(small, size, None, Some(controls)), None);
    }

    #[test]
    fn notch_resize_and_pill_transition_preserve_content_height() {
        let geometry = NotchGeometry {
            screen_frame: OverlayRect::new(0.0, 0.0, 1512.0, 982.0),
            notch_rect: OverlayRect::new(656.0, 950.0, 200.0, 32.0),
            top_inset: 32.0,
        };
        let visible = OverlayRect::new(0.0, 0.0, 1512.0, 950.0);

        let content0 = (240.0, 40.0);
        let placed1 = dictation_notch_frame(geometry, content0.0, content0.1);
        assert_eq!((placed1.width, placed1.height), (240.0, 72.0));
        let top_inset1 = placed1.height - content0.1;

        // Width resize updates window width without re-accumulating top_inset into height.
        let content2 = resolve_content_size(
            (300.0, 72.0),
            (placed1.width, placed1.height),
            top_inset1,
            content0,
        );
        assert_eq!(content2, (300.0, 40.0));
        let placed2 = dictation_notch_frame(geometry, content2.0, content2.1);
        assert_eq!((placed2.width, placed2.height), (300.0, 72.0));

        // Transitioning back to a bottom pill restores original 40pt height cleanly.
        let content3 = resolve_content_size(
            (placed2.width, placed2.height),
            (placed2.width, placed2.height),
            32.0,
            content2,
        );
        assert_eq!(content3, (300.0, 40.0));
        let pill = dictation_pill_frame(
            visible,
            content3.0,
            content3.1,
            DictationOverlayPlacement::Bottom,
        );
        assert_eq!((pill.width, pill.height), (300.0, 40.0));
        assert_eq!(
            restored_content_frame(
                (placed2.x, placed2.y, placed2.width, placed2.height),
                (placed2.width, placed2.height),
                32.0,
                content2,
            ),
            Some((placed2.x, placed2.y + 32.0, 300.0, 40.0))
        );
        assert_eq!(
            restored_content_frame(
                (pill.x, pill.y, pill.width, pill.height),
                (pill.width, pill.height),
                0.0,
                content3,
            ),
            None
        );
    }
}
