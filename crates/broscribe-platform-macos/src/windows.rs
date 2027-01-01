//! Application windows from `CGWindowListCopyWindowInfo`. Detection and
//! exclusions include minimized windows and windows on other Spaces.
//!
//! Owners (pid, app name, bundle id) are always available; titles only when
//! the user has granted Screen Recording. BroScribe never requests that
//! permission here: without it every title is `None` and detection relies on
//! mic usage and app identity.

mod document;
mod preview;
pub use document::MacDictationTextReader;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use broscribe_platform::visual_context::{
    DocumentArea, DocumentInspection, Purpose, WindowCandidate,
};
use broscribe_platform::{AxRect, Result, WindowInfo, WindowInspector};
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSRunningApplication, NSScreen, NSWindow};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGRect,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplayRotation, CGError,
    CGGetActiveDisplayList, CGPreflightScreenCaptureAccess, CGRectMakeWithDictionaryRepresentation,
    CGWindowLevelForKey, CGWindowLevelKey, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer,
    kCGWindowName, kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
};
use objc2_foundation::NSPoint;

use crate::mic_usage::bundle_id_for_pid;

#[derive(Default)]
pub struct MacWindowInspector {
    preview: Option<preview::Panel>,
}

impl MacWindowInspector {
    /// Whether window titles are readable (Screen Recording granted). Never
    /// prompts.
    pub fn titles_available() -> bool {
        CGPreflightScreenCaptureAccess()
    }
}

type WindowDict = CFDictionary<CFString, CFType>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listing {
    Detection,
    Exclusions,
    Documents,
}

impl WindowInspector for MacWindowInspector {
    fn bind_dictation_panel(
        &mut self,
        window: &dyn raw_window_handle::HasWindowHandle,
        editor_pid: u32,
    ) -> Option<Box<dyn broscribe_platform::DictationPanelProbe>> {
        let (panel, current) = preview::Panel::bind(window, editor_pid)?;
        self.preview = Some(panel);
        Some(current)
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self
            .enumerate(Listing::Detection)?
            .into_iter()
            .map(|(win, _)| win)
            .collect())
    }

    fn document_windows(&self) -> Result<Vec<WindowCandidate>> {
        Ok(self
            .enumerate(Listing::Documents)?
            .into_iter()
            .filter_map(|(win, id)| {
                Some(WindowCandidate {
                    pid: win.pid,
                    app_id: win.bundle_id?,
                    window_id: id?,
                })
            })
            .collect())
    }

    fn document_inspector(
        &self,
        purpose: Purpose,
        row: &WindowCandidate,
        interrupt: std::sync::Arc<dyn Fn() + Send + Sync>,
        current: &dyn Fn() -> bool,
    ) -> Option<DocumentInspection> {
        autoreleasepool(|_| document::inspector(purpose, row, interrupt, current))
    }

    fn document_area_clear(&self, window: &WindowCandidate, area: DocumentArea) -> bool {
        clear_area(window, area, self.preview.as_ref()).is_some()
    }

    fn window_app_ids(&self) -> Result<Vec<String>> {
        Ok(self
            .enumerate(Listing::Exclusions)?
            .into_iter()
            .filter_map(|(win, _)| win.bundle_id)
            .collect())
    }
}

fn rect(bounds: CGRect) -> AxRect {
    AxRect {
        x: bounds.origin.x,
        y: bounds.origin.y,
        width: bounds.size.width,
        height: bounds.size.height,
    }
}

fn bounds(dict: &WindowDict) -> Option<AxRect> {
    // SAFETY: immutable Core Graphics key. Only pass the window server's
    // bounds dictionary and a writable rectangle to the converter.
    unsafe {
        let value = value(dict, kCGWindowBounds)?.downcast_ref::<CFDictionary>()?;
        let mut frame = CGRect::default();
        CGRectMakeWithDictionaryRepresentation(Some(value), &mut frame).then(|| rect(frame))
    }
}

fn display_for(frame: AxRect) -> Option<(u32, AxRect, u32)> {
    // Keep a spare slot to detect a truncated list. Reject ambiguity
    // instead of choosing a scale for a window spanning displays.
    let mut displays = [0; 33];
    let mut count = 0;
    // SAFETY: the buffer holds exactly the advertised number of IDs.
    let status =
        unsafe { CGGetActiveDisplayList(displays.len() as u32, displays.as_mut_ptr(), &mut count) };
    if status != CGError::Success || count as usize >= displays.len() {
        return None;
    }
    let mut display = None;
    for &id in &displays[..count as usize] {
        let screen = rect(CGDisplayBounds(id));
        if screen.disjoint(frame) {
            continue;
        }
        // Pixel dimensions alone cannot detect a half turn.
        if display.is_some() || !screen.contains_rect(frame) || CGDisplayRotation(id) != 0. {
            return None;
        }
        let mode = CGDisplayCopyDisplayMode(id)?;
        let width = CGDisplayMode::pixel_width(Some(&mode));
        let height = CGDisplayMode::pixel_height(Some(&mode));
        let scale = [1, 2].into_iter().find(|&factor| {
            screen.width * f64::from(factor) == width as f64
                && screen.height * f64::from(factor) == height as f64
        })?;
        display = Some((id, screen, scale));
    }
    display
}

fn system_dock(pid: i32) -> Option<()> {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    let url = app.executableURL()?;
    (url.isFileURL()
        && url.path()?.to_string() == "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock"
        && app.bundleIdentifier()?.to_string() == "com.apple.dock"
        && app.isFinishedLaunching()
        && !app.isTerminated()
        && !app.isActive())
    .then_some(())
}

// AppKit's origin is at the bottom left of the primary screen. Secondary
// displays may have either negative or positive coordinates on both axes.
fn appkit_rect(r: AxRect, primary_height: f64) -> AxRect {
    AxRect {
        y: primary_height - r.max_y(),
        ..r
    }
}

/// One positioning hint for the hidden popup. Never inspect a title or
/// follow a different window of the same app. Review checks visibility anew.
pub(crate) fn editor_frame(pid: u32, id: u64, mtm: MainThreadMarker) -> Option<AxRect> {
    let id = u32::try_from(id).ok()?;
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, id)?;
    // SAFETY: as in enumerate, these are immutable window dictionaries
    // keyed by the Core Graphics window constants.
    let list: CFRetained<CFArray<WindowDict>> = unsafe { CFRetained::cast_unchecked(list) };
    let (key, owner) = unsafe { (kCGWindowNumber, kCGWindowOwnerPID) };
    let window = list.iter().find(|dict| {
        number(dict, key) == Some(i64::from(id)) && number(dict, owner) == Some(i64::from(pid))
    })?;
    let height = NSScreen::screens(mtm).firstObject()?.frame().size.height;
    Some(appkit_rect(bounds(&window)?, height))
}

fn in_work_area(frame: AxRect, visible: AxRect, crop: AxRect) -> bool {
    // The menu bar alone is insufficient. Require reserved space on a
    // possible Dock edge (left, bottom or right) on this display.
    frame.contains_rect(visible)
        && (visible.x > frame.x || visible.y > frame.y || visible.max_x() < frame.max_x())
        && visible.contains_rect(crop)
}

fn dock_clear(pid: i32, screen: AxRect, scale: u32, crop: AxRect, target: u64) -> Option<()> {
    // The Dock can own a screen-sized surface even when only its strip is
    // visible. Require the system work area and ask which window would
    // receive a mouse-down. No events are sent. Hit tests supplement the
    // stack check, never replace it (click-through overlays can be visible).
    let inspect = move |mtm: MainThreadMarker| {
        system_dock(pid)?;
        let screens = NSScreen::screens(mtm);
        let height = screens.firstObject()?.frame().size.height;
        let frame = appkit_rect(screen, height);
        let crop = appkit_rect(crop, height);
        let mut matches = screens.iter().filter(|s| rect(s.frame()) == frame);
        let display = matches.next()?;
        let visible = rect(display.visibleFrame());
        if matches.next().is_some()
            || display.backingScaleFactor() != f64::from(scale)
            || !in_work_area(frame, visible, crop)
        {
            return None;
        }
        let x = crop.x + crop.width / 2.;
        let y = crop.y + crop.height / 2.;
        let inset = 0.5 / f64::from(scale);
        for (x, y) in [
            (x, y),
            (crop.x + inset, y),
            (crop.max_x() - inset, y),
            (x, crop.y + inset),
            (x, crop.max_y() - inset),
        ] {
            let hit = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(
                NSPoint::new(x, y),
                0,
                mtm,
            );
            if u64::try_from(hit).ok()? != target {
                return None;
            }
        }
        Some(())
    };
    if let Some(mtm) = MainThreadMarker::new() {
        return inspect(mtm);
    }
    // Bound the worker's wait even if there is no running AppKit loop.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let limit = Duration::from_millis(500);
    let start = Instant::now();
    DispatchQueue::main().exec_async(move || {
        if start.elapsed() < limit {
            let _ = tx.send(MainThreadMarker::new().and_then(inspect));
        }
    });
    rx.recv_timeout(limit).ok()?
}

fn clear_area(
    window: &WindowCandidate,
    area: DocumentArea,
    preview: Option<&preview::Panel>,
) -> Option<()> {
    // The on-screen list is front to back. Unlike the picker, keep every
    // layer and every owner, including menus and our own chooser.
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)?;
    // SAFETY: as in enumerate, the list contains immutable dictionaries
    // keyed by the Core Graphics window constants.
    let list: CFRetained<CFArray<WindowDict>> = unsafe { CFRetained::cast_unchecked(list) };
    let (id, pid, layer) = unsafe { (kCGWindowNumber, kCGWindowOwnerPID, kCGWindowLayer) };
    for (index, dict) in list.iter().enumerate() {
        if u64::try_from(number(&dict, id)?).ok()? == window.window_id {
            if number(&dict, pid)? != i64::from(window.pid)
                || number(&dict, layer)? != 0
                || !on_screen(&dict)
            {
                return None;
            }
            let frame = bounds(&dict)?;
            let (_, screen, scale) = display_for(frame)?;
            let crop = area.project(frame, scale)?;
            if let Some(panel) = preview {
                panel.check(&list, index, window.pid)?;
            }
            return unobscured(&list, index, screen, scale, crop, window.window_id);
        }
    }
    None
}

fn unobscured(
    list: &CFArray<WindowDict>,
    index: usize,
    screen: AxRect,
    scale: u32,
    crop: AxRect,
    target: u64,
) -> Option<()> {
    // SAFETY: immutable Core Graphics window dictionary keys.
    let (layer, pid) = unsafe { (kCGWindowLayer, kCGWindowOwnerPID) };
    let mut dock = None;
    for other in list.iter().take(index) {
        if opacity(&other) == Some(0.0) {
            continue;
        }
        let obstacle = bounds(&other)?;
        if crop.disjoint(obstacle) {
            continue;
        }
        // Only one exact Dock surface qualifies. Menus, smaller
        // Dock windows and any other intersecting owner still block.
        if dock.is_some()
            || obstacle != screen
            || number(&other, layer)?
                != i64::from(CGWindowLevelForKey(CGWindowLevelKey::DockWindowLevelKey))
            || opacity(&other) != Some(1.0)
            || !on_screen(&other)
        {
            return None;
        }
        dock = Some(i32::try_from(number(&other, pid)?).ok()?);
    }
    if let Some(pid) = dock {
        dock_clear(pid, screen, scale, crop, target)?;
    }
    Some(())
}

impl MacWindowInspector {
    fn enumerate(&self, listing: Listing) -> Result<Vec<(WindowInfo, Option<u64>)>> {
        let include_titles = listing == Listing::Detection;
        let options = CGWindowListOption::ExcludeDesktopElements
            | match listing {
                Listing::Documents => CGWindowListOption::OptionOnScreenOnly,
                Listing::Detection | Listing::Exclusions => CGWindowListOption::OptionAll,
            };
        let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
            if !include_titles {
                return Err(broscribe_platform::Error::Unsupported(
                    "The window server is unavailable".into(),
                ));
            }
            return Ok(Vec::new());
        };
        // SAFETY: the window list is documented as an array of dictionaries
        // keyed by CFString.
        let list: CFRetained<CFArray<WindowDict>> = unsafe { CFRetained::cast_unchecked(list) };
        let titles = include_titles && Self::titles_available();
        // SAFETY: the `kCGWindow*` keys are immutable CFString constants.
        let (k_pid, k_owner, k_name, k_layer) = unsafe {
            (
                kCGWindowOwnerPID,
                kCGWindowOwnerName,
                kCGWindowName,
                kCGWindowLayer,
            )
        };
        let mut bundles: HashMap<u32, Option<String>> = HashMap::new();
        let mut out = Vec::new();
        autoreleasepool(|_| {
            for dict in list.iter() {
                // Normal application windows only (menus, overlays and the
                // menu bar sit on other layers).
                let layer = number(&dict, k_layer);
                if layer.unwrap_or(0) != 0
                    || (listing == Listing::Documents && (layer.is_none() || !on_screen(&dict)))
                {
                    continue;
                }
                let Some(pid) = number(&dict, k_pid).and_then(|p| u32::try_from(p).ok()) else {
                    continue;
                };
                let app = if include_titles {
                    string(&dict, k_owner).unwrap_or_default()
                } else {
                    String::new()
                };
                let bundle_id = bundles
                    .entry(pid)
                    .or_insert_with(|| bundle_id_for_pid(pid))
                    .clone();
                let title = if titles {
                    string(&dict, k_name).filter(|t| !t.is_empty())
                } else {
                    None
                };
                // SAFETY: immutable Core Graphics key, as above.
                let id =
                    number(&dict, unsafe { kCGWindowNumber }).and_then(|n| u64::try_from(n).ok());
                out.push((
                    WindowInfo {
                        pid,
                        app,
                        bundle_id,
                        title,
                    },
                    id,
                ));
            }
        });
        Ok(out)
    }
}

// A covered window may still qualify. The reader needs separate proof
// that the selected area is unobscured before acquiring any content.
fn on_screen(dict: &WindowDict) -> bool {
    // SAFETY: immutable Core Graphics key.
    value(dict, unsafe { kCGWindowIsOnscreen })
        .and_then(CFType::downcast_ref::<CFBoolean>)
        .is_some_and(CFBoolean::as_bool)
        && opacity(dict).is_some_and(|a| a > 0.0 && a <= 1.0)
}

fn opacity(dict: &WindowDict) -> Option<f64> {
    // SAFETY: immutable Core Graphics key.
    value(dict, unsafe { kCGWindowAlpha })?
        .downcast_ref::<CFNumber>()?
        .as_f64()
}

fn value<'a>(dict: &'a WindowDict, key: &CFString) -> Option<&'a CFType> {
    // SAFETY: the dictionary is immutable (a copy owned by us).
    unsafe { dict.get_unchecked(key) }
}

fn number(dict: &WindowDict, key: &CFString) -> Option<i64> {
    value(dict, key)?.downcast_ref::<CFNumber>()?.as_i64()
}

fn string(dict: &WindowDict, key: &CFString) -> Option<String> {
    Some(value(dict, key)?.downcast_ref::<CFString>()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_strip_uses_the_selected_display_and_keeps_half_points() {
        // A second screen above and to the left of the primary.
        let frame = appkit_rect(
            AxRect {
                x: -600.,
                y: -400.,
                width: 600.,
                height: 400.,
            },
            800.,
        );
        assert_eq!(frame.y, 800.);
        let menu_only = AxRect {
            height: 375.,
            ..frame
        };
        let usable = AxRect {
            y: 850.,
            height: 325.,
            ..frame
        };
        let mut crop = appkit_rect(
            AxRect {
                x: -300.,
                y: -150.,
                width: 120.,
                height: 100.,
            },
            800.,
        );
        assert!(!in_work_area(frame, menu_only, crop));
        assert!(in_work_area(frame, usable, crop));
        crop.y -= 0.5;
        assert!(!in_work_area(frame, usable, crop));
    }

    #[test]
    fn document_list_requires_on_screen_and_nonzero_opacity() {
        // SAFETY: immutable Core Graphics keys, with synthetic values only.
        let keys = unsafe { [kCGWindowIsOnscreen, kCGWindowAlpha] };
        let alpha = CFNumber::new_f64(0.75);
        let zero = CFNumber::new_f64(0.);
        let visible: [&CFType; 2] = [CFBoolean::new(true), &alpha];
        assert!(on_screen(&WindowDict::from_slices(&keys, &visible)));
        assert!(!on_screen(&WindowDict::from_slices(
            &keys[..1],
            &visible[..1]
        )));
        for values in [
            [CFBoolean::new(false) as &CFType, &*alpha as &CFType],
            [visible[0], &zero],
            [visible[1], visible[0]],
        ] {
            assert!(!on_screen(&WindowDict::from_slices(&keys, &values)));
        }
    }

    /// Prints counts only (no app names or titles), per the privacy rules.
    #[test]
    #[ignore = "reads this Mac's window list"]
    fn real_window_list() {
        let windows = MacWindowInspector::default()
            .windows()
            .expect("window list");
        let with_bundle = windows.iter().filter(|w| w.bundle_id.is_some()).count();
        let with_title = windows.iter().filter(|w| w.title.is_some()).count();
        println!(
            "windows: {}, with bundle id: {with_bundle}, with title: {with_title}, titles available: {}",
            windows.len(),
            MacWindowInspector::titles_available()
        );
    }
}
