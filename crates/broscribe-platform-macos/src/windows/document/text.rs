//! Read only the focused text area's visible range in the selected document. No
//! AXValue attribute, clipboard, pixels or whole-document fallback.

use super::*;
use broscribe_platform::visual_context::{
    GrantId, LocalTextReader, MAX_TEXT_BYTES, Method, Observation, Request,
};
use objc2_application_services::{AXValue, AXValueType};
use objc2_core_foundation::CFRange;

mod lines;

/// One purpose per worker. A dictation host cannot submit a meeting read
/// or use a presentation reader to bypass the shortcut's editor checks.
pub struct MacTextReader {
    purpose: Purpose,
    // Pin geometry and offsets from acquisition through the last display
    // check. A new slide may have a different range on the next refresh.
    selection: Option<(GrantId, Span)>,
}

impl MacTextReader {
    pub fn new(purpose: Purpose) -> Self {
        Self {
            purpose,
            selection: None,
        }
    }
}

// AX uses signed UTF-16 offsets. Apply the limit to the entire reported
// range before excluding clipped rows. Never shorten it to fit the budget.
const MAX_UNITS: isize = 4096;

fn bounded(range: CFRange) -> bool {
    range.location >= 0
        && (0..=MAX_UNITS).contains(&range.length)
        && range.location.checked_add(range.length).is_some()
}

#[derive(PartialEq)]
struct Span {
    editor: AxRect,
    viewport: AxRect,
    reported: CFRange,
    range: CFRange,
    bounds: Option<AxRect>,
}

impl Span {
    fn inside(&self, area: AxRect) -> bool {
        bounded(self.reported)
            && bounded(self.range)
            && self.range.location >= self.reported.location
            && self.range.location + self.range.length
                <= self.reported.location + self.reported.length
            && area.contains_rect(self.viewport)
            && match self.bounds {
                Some(rect) => {
                    self.range.length > 0
                        && self.editor.contains_rect(rect)
                        && self.viewport.contains_rect(rect)
                }
                None => self.reported.length == 0,
            }
    }
}

struct Sample {
    target: Target,
    field: CFRetained<AXUIElement>,
    parent: Element,
    span: Span,
}

fn for_range(field: &AXUIElement, name: &str, mut range: CFRange) -> Option<CFRetained<CFType>> {
    if !bounded(range) || range.length == 0 {
        return None;
    }
    // SAFETY: AXValue copies the matching CFRange during creation.
    let parameter =
        unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&mut range).cast()) }?;
    parameterized(field, name, &parameter)
}

fn parameterized(
    field: &AXUIElement,
    name: &str,
    parameter: &CFType,
) -> Option<CFRetained<CFType>> {
    let mut result = ptr::null();
    // SAFETY: the parameter lives through the call. The writable result
    // receives a +1 CF object, type-checked by the caller.
    let status = unsafe {
        field.copy_parameterized_attribute_value(
            &CFString::from_str(name),
            parameter,
            NonNull::from(&mut result),
        )
    };
    if status != AXError::Success {
        return None;
    }
    // SAFETY: ownership of the successful Copy result passes to CFRetained.
    Some(unsafe { CFRetained::from_raw(NonNull::new(result.cast_mut())?) })
}

fn visible_range(value: &CFType) -> Option<CFRange> {
    let value = value.downcast_ref::<AXValue>()?;
    let mut range = CFRange::new(0, 0);
    // SAFETY: the destination matches CFRange. A different type fails.
    let ok = unsafe { value.value(AXValueType::CFRange, NonNull::from(&mut range).cast()) };
    (ok && bounded(range)).then_some(range)
}

fn range_bounds(field: &AXUIElement, range: CFRange) -> Option<AxRect> {
    let value = for_range(field, "AXBoundsForRange", range)?;
    let value = value.downcast_ref::<AXValue>()?;
    let mut frame = CGRect::default();
    // SAFETY: the destination matches CGRect. A different type fails.
    let ok = unsafe { value.value(AXValueType::CGRect, NonNull::from(&mut frame).cast()) };
    ok.then(|| rect(frame))
}

fn decode(value: &CFType, range: CFRange) -> Option<String> {
    let text = value.downcast_ref::<CFString>()?;
    if !bounded(range) || text.length() != range.length {
        return None;
    }
    let mut units = vec![0u16; range.length as usize];
    // SAFETY: copy exactly the reported UTF-16 length into matching storage.
    unsafe { text.characters(CFRange::new(0, range.length), units.as_mut_ptr()) };
    let text = String::from_utf16(&units).ok()?;
    (text.len() <= MAX_TEXT_BYTES).then_some(text)
}

fn layout(field: &AXUIElement, window: &Element, pid: u32) -> Option<(Element, Span)> {
    let names = [
        "AXRole",
        "AXParent",
        "AXPosition",
        "AXSize",
        "AXVisibleCharacterRange",
    ]
    .map(CFString::from_str);
    let attrs = copy_attributes(field, &CFArray::from_retained_objects(&names)).ok()?;
    if attrs.get(0)?.downcast_ref::<CFString>()? != &*CFString::from_str("AXTextArea") {
        return None;
    }
    let editor = ax_frame(attrs.get(2).as_deref(), attrs.get(3).as_deref())?;
    let reported = visible_range(attrs.get(4).as_deref()?)?;
    let container = attrs.get(1)?.downcast::<AXUIElement>().ok()?;
    let parent = Element::from(container.clone());
    let viewport = if parent == *window {
        editor
    } else {
        // Only one scroll area between editor and window. Each additional
        // ancestor could have its own, unaccounted-for clipping rectangle.
        focus::owned(&container, pid)?;
        let names = ["AXRole", "AXParent", "AXPosition", "AXSize"].map(CFString::from_str);
        let attrs = copy_attributes(&container, &CFArray::from_retained_objects(&names)).ok()?;
        if attrs.get(0)?.downcast_ref::<CFString>()? != &*CFString::from_str("AXScrollArea")
            || Element::from(attrs.get(1)?.downcast::<AXUIElement>().ok()?) != *window
        {
            return None;
        }
        ax_frame(attrs.get(2).as_deref(), attrs.get(3).as_deref())?
    };
    // AXScrollArea reports the outer frame. A leading inset can signal
    // a border covering the first or last row, even when its bounds fit.
    // Require a flush left edge and no horizontal overflow.
    if editor.x != viewport.x || editor.max_x() > viewport.max_x() {
        return None;
    }
    Some((parent, lines::span(field, editor, viewport, reported)?))
}

fn sample(request: &Request, method: Method, purpose: Purpose) -> Option<Sample> {
    if method != Method::Accessibility || request.scope().purpose != purpose {
        return None;
    }
    let current = || (request.current() && permitted()).then_some(());
    current()?;
    let target = &request.scope().target;
    let row = WindowCandidate {
        pid: target.pid,
        window_id: target.window_id,
        app_id: target.app_id.clone(),
    };
    current()?;
    let screen = geometry(purpose, &row)?;
    let area = target.area()?.project(screen.frame, screen.scale)?;
    current()?;
    let app = application(row.pid)?;
    let window = one_window(&app, row.pid)?;
    current()?;
    if standard_frame(&window)? != screen.frame {
        return None;
    }
    current()?;
    let field = copy_attribute(&app, "AXFocusedUIElement")
        .ok()?
        .downcast::<AXUIElement>()
        .ok()?;
    focus::owned(&field, row.pid)?;
    current()?;
    let window_key = Element::from(window.clone());
    let (parent, span) = layout(&field, &window_key, row.pid)?;
    if !span.inside(area) {
        return None;
    }
    let mut path = vec![Element::from(field.clone()), parent.clone()];
    if parent != window_key {
        path.push(window_key.clone());
    }
    let check = || current().ok_or(Stop::Cancelled);
    if let Some(bounds) = span.bounds {
        controls::inspect(&window, row.pid, &path, Some(bounds), &check).ok()?;
    }
    // The range queries can block. Repeat the bound file, hierarchy and
    // window stack checks before relying on this sample.
    let target = request.confirmed_target()?;
    current()?;
    match purpose {
        Purpose::Dictation => {
            // Require the writable field pinned by the original shortcut.
            let identity = document_editor(&app, row.pid, &window_key, &path[0])?;
            if target.editor.as_ref() != Some(&identity) {
                return None;
            }
        }
        Purpose::Meeting => {
            // A read-only slide has no shortcut editor. Recheck the exact
            // field used for the range and its path to the selected window.
            focus::path(&app, &window_key, row.pid, Some(&path), &check).ok()?;
        }
    }
    current()?;
    // Scrolling can move the same text without moving the window.
    let (latest, position) = layout(&field, &window_key, row.pid)?;
    if latest != parent || position != span {
        return None;
    }
    current()?;
    Some(Sample {
        target,
        field,
        parent,
        span,
    })
}

impl LocalTextReader for MacTextReader {
    fn inspect(&mut self, request: &Request, method: Method) -> Option<Observation> {
        autoreleasepool(|_| {
            let seen = sample(request, method, self.purpose)?;
            let id = request.grant_id();
            let range_changed = match &self.selection {
                Some((previous, span)) if *previous == id => *span != seen.span,
                _ => {
                    self.selection = Some((id, seen.span));
                    false
                }
            };
            Some(Observation {
                target: seen.target,
                range_changed,
                unobscured: true,
                permitted: true,
                isolated: true,
                protected: false,
            })
        })
    }

    fn read(&mut self, request: &Request, method: Method) -> Option<String> {
        autoreleasepool(|_| {
            // Sample after the potentially blocking settings check.
            request.settings_current().then_some(())?;
            let before = sample(request, method, self.purpose)?;
            let (id, span) = self.selection.as_ref()?;
            if *id != request.grant_id() || *span != before.span {
                return None;
            }
            let range = before.span.range;
            if range.length == 0 {
                return Some(String::new());
            }
            let value = for_range(&before.field, "AXStringForRange", range)?;
            let after = sample(request, method, self.purpose)?;
            if before.span != after.span
                || Element::from(before.field) != Element::from(after.field)
                || before.parent != after.parent
                || before.target != after.target
            {
                return None;
            }
            decode(&value, range)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_and_response_are_bounded_in_utf16_units() {
        let value = CFString::from_str("API 🎙");
        assert_eq!(decode(&value, CFRange::new(3, 6)).as_deref(), Some("API 🎙"));
        for range in [
            CFRange::new(-1, 6),
            CFRange::new(isize::MAX, 6),
            CFRange::new(0, -1),
            CFRange::new(0, 5),
            CFRange::new(0, 7),
        ] {
            assert!(decode(&value, range).is_none());
        }
        let length = MAX_UNITS + 1;
        let oversized = CFString::from_str(&"A".repeat(length as usize));
        assert!(decode(&oversized, CFRange::new(0, length)).is_none());
    }

    #[test]
    fn both_editor_and_visible_text_must_fit_the_crop() {
        let editor = AxRect {
            x: 8.,
            y: 8.,
            width: 120.,
            height: 24.,
        };
        let mut span = Span {
            editor,
            viewport: editor,
            reported: CFRange::new(7, 3),
            range: CFRange::new(7, 3),
            bounds: Some(editor),
        };
        assert!(span.inside(editor));
        let shifted = AxRect { x: 8.5, ..editor };
        assert!(!span.inside(shifted));
        span.bounds = Some(shifted);
        assert!(!span.inside(editor));
        span.bounds = None;
        assert!(!span.inside(editor));
        span.range.length = 0;
        span.reported.length = 0;
        assert!(span.inside(editor));
        assert!(!span.inside(shifted));
    }
}
