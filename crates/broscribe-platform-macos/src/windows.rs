//! Application windows from `CGWindowListCopyWindowInfo`, including those on
//! other Spaces or minimized (a Meet tab often sits in a background window).
//!
//! Owners (pid, app name, bundle id) are always available; titles only when
//! the user has granted Screen Recording. BroScribe never requests that
//! permission here: without it every title is `None` and detection relies on
//! mic usage and app identity.

use std::collections::HashMap;

use broscribe_platform::visual_context::WindowCandidate;
use broscribe_platform::{Result, WindowInfo, WindowInspector};
use objc2::rc::autoreleasepool;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_graphics::{
    CGPreflightScreenCaptureAccess, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowAlpha, kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName,
    kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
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

    fn window_app_ids(&self) -> Result<Vec<String>> {
        Ok(self
            .enumerate(Listing::Exclusions)?
            .into_iter()
            .filter_map(|(win, _)| win.bundle_id)
            .collect())
    }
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
    // SAFETY: immutable Core Graphics keys.
    let (shown, alpha) = unsafe { (kCGWindowIsOnscreen, kCGWindowAlpha) };
    value(dict, shown)
        .and_then(CFType::downcast_ref::<CFBoolean>)
        .is_some_and(CFBoolean::as_bool)
        && value(dict, alpha)
            .and_then(CFType::downcast_ref::<CFNumber>)
            .and_then(CFNumber::as_f64)
            .is_some_and(|a| a > 0.0 && a <= 1.0)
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
