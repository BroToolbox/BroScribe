//! Application windows from `CGWindowListCopyWindowInfo`. Detection and
//! exclusions include minimized windows and windows on other Spaces.
//!
//! Owners (pid, app name, bundle id) are always available; titles only when
//! the user has granted Screen Recording. BroScribe never requests that
//! permission here: without it every title is `None` and detection relies on
//! mic usage and app identity.

use std::collections::HashMap;

use broscribe_platform::visual_context::{DocumentArea, WindowCandidate};
use broscribe_platform::{AxRect, Result, WindowInfo, WindowInspector};
use objc2::rc::autoreleasepool;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGRect,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGError, CGGetActiveDisplayList,
    CGPreflightScreenCaptureAccess, CGRectMakeWithDictionaryRepresentation,
    CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID, kCGWindowAlpha,
    kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName, kCGWindowNumber,
    kCGWindowOwnerName, kCGWindowOwnerPID,
};

use crate::mic_usage::bundle_id_for_pid;

pub struct MacWindowInspector;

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

    fn document_area_clear(&self, window: &WindowCandidate, area: DocumentArea) -> bool {
        clear_area(window, area).is_some()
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

fn backing_scale(frame: AxRect) -> Option<u32> {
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
    let mut scale = None;
    for &id in &displays[..count as usize] {
        let screen = rect(CGDisplayBounds(id));
        if screen.disjoint(frame) {
            continue;
        }
        if scale.is_some() || !screen.contains_rect(frame) {
            return None;
        }
        let mode = CGDisplayCopyDisplayMode(id)?;
        let width = CGDisplayMode::pixel_width(Some(&mode));
        let height = CGDisplayMode::pixel_height(Some(&mode));
        scale = Some([1, 2].into_iter().find(|&factor| {
            screen.width * f64::from(factor) == width as f64
                && screen.height * f64::from(factor) == height as f64
        })?);
    }
    scale
}

fn clear_area(window: &WindowCandidate, area: DocumentArea) -> Option<()> {
    // The on-screen list is front to back. Unlike the picker, keep every
    // layer and every owner, including menus and our own chooser.
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)?;
    // SAFETY: as in enumerate, the list contains immutable dictionaries
    // keyed by the Core Graphics window constants.
    let list: CFRetained<CFArray<WindowDict>> = unsafe { CFRetained::cast_unchecked(list) };
    let (id, pid, layer) = unsafe { (kCGWindowNumber, kCGWindowOwnerPID, kCGWindowLayer) };
    let mut above = Vec::new();
    for dict in list.iter() {
        if u64::try_from(number(&dict, id)?).ok()? == window.window_id {
            if number(&dict, pid)? != i64::from(window.pid)
                || number(&dict, layer)? != 0
                || !on_screen(&dict)
            {
                return None;
            }
            let frame = bounds(&dict)?;
            let crop = area.project(frame, backing_scale(frame)?)?;
            return above
                .into_iter()
                .all(|other| crop.disjoint(other))
                .then_some(());
        }
        // WindowServer can keep fully transparent overlays on screen.
        // An unknown opacity cannot prove that a window is invisible.
        if opacity(&dict) != Some(0.0) {
            above.push(bounds(&dict)?);
        }
    }
    None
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
        let windows = MacWindowInspector.windows().expect("window list");
        let with_bundle = windows.iter().filter(|w| w.bundle_id.is_some()).count();
        let with_title = windows.iter().filter(|w| w.title.is_some()).count();
        println!(
            "windows: {}, with bundle id: {with_bundle}, with title: {with_title}, titles available: {}",
            windows.len(),
            MacWindowInspector::titles_available()
        );
    }
}
