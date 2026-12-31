//! Read only an explicitly selected editor's visible text range. No
//! AXValue attribute, clipboard, pixels or whole-document fallback.

use super::*;
use broscribe_platform::visual_context::{
    LocalTextReader, MAX_TEXT_BYTES, Method, Observation, Request,
};
use objc2_application_services::{AXValue, AXValueType};
use objc2_core_foundation::CFRange;

/// Worker adapter for dictation only. The shipping host does not install it.
pub struct MacDictationTextReader;

// AX uses signed UTF-16 offsets. Never truncate a sample to fit: the omitted
// tail could contain a credential label. Limit the request before IPC.
const MAX_UNITS: isize = 4096;

fn bounded(range: CFRange) -> bool {
    range.location >= 0
        && (0..=MAX_UNITS).contains(&range.length)
        && range.location.checked_add(range.length).is_some()
}

#[derive(PartialEq)]
struct Span {
    editor: AxRect,
    range: CFRange,
    bounds: Option<AxRect>,
}

impl Span {
    fn inside(&self, area: AxRect) -> bool {
        bounded(self.range)
            && area.contains_rect(self.editor)
            && match self.bounds {
                Some(rect) => self.range.length > 0 && self.editor.contains_rect(rect),
                None => self.range.length == 0,
            }
    }
}

struct Sample {
    target: Target,
    field: CFRetained<AXUIElement>,
    span: Span,
}

fn for_range(field: &AXUIElement, name: &str, mut range: CFRange) -> Option<CFRetained<CFType>> {
    if !bounded(range) || range.length == 0 {
        return None;
    }
    // SAFETY: AXValue copies the matching CFRange during creation.
    let parameter =
        unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&mut range).cast()) }?;
    let mut result = ptr::null();
    // SAFETY: AXBoundsForRange and AXStringForRange both take an AXValue
    // containing a CFRange. The writable result receives a +1 CF object.
    let status = unsafe {
        field.copy_parameterized_attribute_value(
            &CFString::from_str(name),
            &parameter,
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

fn sample(request: &Request, method: Method) -> Option<Sample> {
    if method != Method::Accessibility || request.scope().purpose != Purpose::Dictation {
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
    let screen = geometry(Purpose::Dictation, &row)?;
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
    let mut owner = 0;
    // SAFETY: a writable pid_t and a checked field reference. Bound its IPC.
    if unsafe { field.pid(NonNull::from(&mut owner)) } != AXError::Success
        || u32::try_from(owner) != Ok(row.pid)
        || unsafe { field.set_messaging_timeout(AX_TIMEOUT) } != AXError::Success
    {
        return None;
    }
    // Only direct text views. A scroll view or another intermediate
    // container may clip the editor independently of its reported bounds.
    current()?;
    let names = [
        "AXRole",
        "AXParent",
        "AXPosition",
        "AXSize",
        "AXVisibleCharacterRange",
    ]
    .map(CFString::from_str);
    let attrs = copy_attributes(&field, &CFArray::from_retained_objects(&names)).ok()?;
    let window = Element::from(window);
    if attrs.get(0)?.downcast_ref::<CFString>()? != &*CFString::from_str("AXTextArea")
        || Element::from(attrs.get(1)?.downcast::<AXUIElement>().ok()?) != window
    {
        return None;
    }
    let editor = ax_frame(attrs.get(2).as_deref(), attrs.get(3).as_deref())?;
    if !area.contains_rect(editor) {
        return None;
    }
    let range = visible_range(attrs.get(4).as_deref()?)?;
    current()?;
    let bounds = if range.length == 0 {
        None
    } else {
        Some(range_bounds(&field, range)?)
    };
    let span = Span {
        editor,
        range,
        bounds,
    };
    if !span.inside(area) {
        return None;
    }
    // The range queries can block. Repeat the bound file, hierarchy and
    // window stack checks before relying on this sample.
    let target = request.confirmed_target()?;
    current()?;
    // Repeat the shortcut's protection and writability checks after the
    // range queries. The field is the very handle used for the content call.
    let identity = document_editor(&app, row.pid, &window, &Element::from(field.clone()))?;
    if target.editor.as_ref() != Some(&identity) {
        return None;
    }
    current()?;
    Some(Sample {
        target,
        field,
        span,
    })
}

impl LocalTextReader for MacDictationTextReader {
    fn inspect(&mut self, request: &Request, method: Method) -> Option<Observation> {
        autoreleasepool(|_| {
            let seen = sample(request, method)?;
            Some(Observation {
                target: seen.target,
                unobscured: true,
                permitted: true,
                isolated: true,
                protected: false,
            })
        })
    }

    fn read(&mut self, request: &Request, method: Method) -> Option<String> {
        autoreleasepool(|_| {
            let before = sample(request, method)?;
            // Settings can block while the focused field, file or window
            // stack changes. Confirm the selection again after that wait.
            request.settings_current().then_some(())?;
            request.confirmed_target()?;
            // A relayout can move the same range outside the approved
            // crop. Refresh its position, size and range together.
            let range = before.span.range;
            let names = ["AXPosition", "AXSize", "AXVisibleCharacterRange"].map(CFString::from_str);
            let latest =
                copy_attributes(&before.field, &CFArray::from_retained_objects(&names)).ok()?;
            if ax_frame(latest.get(0).as_deref(), latest.get(1).as_deref())? != before.span.editor
                || visible_range(latest.get(2).as_deref()?)? != range
                || !request.current()
                || !permitted()
            {
                return None;
            }
            if range.length == 0 {
                return Some(String::new());
            }
            let value = for_range(&before.field, "AXStringForRange", range)?;
            let after = sample(request, method)?;
            if before.span != after.span || before.target != after.target {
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
        assert!(span.inside(editor));
        assert!(!span.inside(shifted));
    }
}
