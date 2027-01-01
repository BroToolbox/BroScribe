//! Metadata for a file-backed window. Accessibility has no public
//! mapping from a window element to its Core Graphics number. Require a
//! single Accessibility window and an unambiguous match for its frame.

mod controls;
mod focus;
mod text;
pub use text::MacTextReader;

use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use broscribe_platform::visual_context::{DocumentFingerprint, InspectDocument, Target};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement};

use super::*;
use crate::ax::{Element, ax_frame, copy_attribute, copy_attributes};
use crate::dictation::{document_editor, event_input_secure};

const AX_TIMEOUT: f32 = 0.1;

#[derive(PartialEq)]
struct Geometry {
    launch: (u64, u64),
    frame: AxRect,
    display: u32,
    screen: AxRect,
    scale: u32,
}

impl Geometry {
    fn pixels(&self) -> Option<(u32, u32)> {
        let exact = |points: f64| {
            let px = points * f64::from(self.scale);
            let n = px as u32;
            (n != 0 && f64::from(n) == px).then_some(n)
        };
        Some((exact(self.frame.width)?, exact(self.frame.height)?))
    }
}

// Text input can create hidden AppKit surfaces outside AXWindows. For
// meetings, require separation from the entire chosen window. Dictation
// also has the shortcut's window and control references.
fn allows_hidden(purpose: Purpose, frame: AxRect, hidden: &[AxRect]) -> bool {
    hidden.iter().all(|other| match purpose {
        Purpose::Meeting => frame.disjoint(*other),
        Purpose::Dictation => other.is_valid() && *other != frame,
    })
}

fn geometry(purpose: Purpose, row: &WindowCandidate) -> Option<Geometry> {
    let app =
        NSRunningApplication::runningApplicationWithProcessIdentifier(row.pid.try_into().ok()?)?;
    // AppKit launchDate is absent for some directly launched applications.
    let info = crate::mic_usage::process_info(row.pid.try_into().ok()?)?;
    let launch = (info.pbi_start_tvsec, info.pbi_start_tvusec);
    if info.pbi_pid != row.pid
        || launch.0 == 0
        || app.isTerminated()
        || app.isHidden()
        || !app.isFinishedLaunching()
        || app.bundleIdentifier()?.to_string() != row.app_id
    {
        return None;
    }
    // Count offscreen and minimized windows too. Never map an AX window
    // using the ordering of two lists or the window's title.
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionAll, kCGNullWindowID)?;
    // SAFETY: the window server returns immutable dictionaries with CFString keys.
    let list: CFRetained<CFArray<WindowDict>> = unsafe { CFRetained::cast_unchecked(list) };
    // SAFETY: immutable Core Graphics keys.
    let (id, pid, layer) = unsafe { (kCGWindowNumber, kCGWindowOwnerPID, kCGWindowLayer) };
    let mut found = None;
    let mut hidden = Vec::new();
    for dict in list.iter() {
        if number(&dict, pid)? != i64::from(row.pid) || number(&dict, layer)? != 0 {
            continue;
        }
        if number(&dict, id)? != i64::try_from(row.window_id).ok()? {
            // Offscreen entries omit the flag. Opacity alone cannot
            // establish that an extra window is offscreen.
            // SAFETY: immutable Core Graphics key.
            if let Some(flag) = value(&dict, unsafe { kCGWindowIsOnscreen })
                && flag.downcast_ref::<CFBoolean>()?.as_bool()
            {
                return None;
            }
            hidden.push(bounds(&dict)?);
            continue;
        }
        if found.is_some() || !on_screen(&dict) {
            return None;
        }
        found = Some(bounds(&dict)?);
    }
    let frame = found?;
    if !allows_hidden(purpose, frame, &hidden) {
        return None;
    }
    let (display, screen, scale) = display_for(frame)?;
    Some(Geometry {
        launch,
        frame,
        display,
        screen,
        scale,
    })
}

fn one_window(app: &AXUIElement, pid: u32) -> Option<CFRetained<AXUIElement>> {
    let mut values = ptr::null();
    let name = CFString::from_str("AXWindows");
    // SAFETY: writable output for a retained array. Request one extra
    // element so an ambiguous application cannot look like a single window.
    let status = unsafe { app.copy_attribute_values(&name, 0, 2, NonNull::from(&mut values)) };
    if status != AXError::Success {
        return None;
    }
    let raw = NonNull::new(values.cast_mut())?;
    // SAFETY: AXWindows is a +1 array of CF objects. Check the element type below.
    let values: CFRetained<CFArray<CFType>> =
        unsafe { CFRetained::cast_unchecked(CFRetained::from_raw(raw)) };
    if values.len() != 1 {
        return None;
    }
    let window = values.get(0)?.downcast::<AXUIElement>().ok()?;
    let mut owner = 0;
    // SAFETY: a valid AX element and a writable pid_t. Refuse unbounded calls.
    if unsafe { window.pid(NonNull::from(&mut owner)) } != AXError::Success
        || u32::try_from(owner) != Ok(pid)
        || unsafe { window.set_messaging_timeout(AX_TIMEOUT) } != AXError::Success
    {
        return None;
    }
    Some(window)
}

fn standard_frame(window: &AXUIElement) -> Option<AxRect> {
    let names =
        ["AXRole", "AXSubrole", "AXMinimized", "AXPosition", "AXSize"].map(CFString::from_str);
    let attrs = copy_attributes(window, &CFArray::from_retained_objects(&names)).ok()?;
    if attrs.get(0)?.downcast_ref::<CFString>()? != &*CFString::from_str("AXWindow")
        || attrs.get(1)?.downcast_ref::<CFString>()? != &*CFString::from_str("AXStandardWindow")
        || attrs.get(2)?.downcast_ref::<CFBoolean>()?.as_bool()
    {
        return None;
    }
    ax_frame(attrs.get(3).as_deref(), attrs.get(4).as_deref())
}

// Treat AXDocument as an opaque, bounded file identifier. Never resolve
// it, open it or keep the original string. No fallback to a title or AXURL.
fn file_id(value: &CFType) -> Option<DocumentFingerprint> {
    let s = value.downcast_ref::<CFString>()?;
    if !(1..=4096).contains(&s.length()) {
        return None;
    }
    let s = s.to_string();
    let path = s.strip_prefix("file:///")?;
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['?', '#'])
        || !path.bytes().all(|b| b.is_ascii_graphic())
    {
        return None;
    }
    Some(DocumentFingerprint::from_metadata(s.as_bytes()))
}

#[derive(PartialEq)]
struct Identity {
    geometry: Geometry,
    window: Element,
    focus_path: Vec<Element>,
    editor: Option<broscribe_platform::FocusedControl>,
    file: DocumentFingerprint,
}

enum Stop {
    Cancelled,
    Denied,
}

type Inspection = std::result::Result<Identity, Stop>;

fn permitted() -> bool {
    // SAFETY: checks Accessibility trust without prompting.
    !event_input_secure() && unsafe { AXIsProcessTrusted() }
}

fn application(pid: u32) -> Option<CFRetained<AXUIElement>> {
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    // SAFETY: a positive PID. A missing process fails later queries.
    let app = unsafe { AXUIElement::new_application(pid) };
    // SAFETY: setter on our application element only.
    (unsafe { app.set_messaging_timeout(AX_TIMEOUT) } == AXError::Success).then_some(app)
}

fn observe(
    purpose: Purpose,
    row: &WindowCandidate,
    launch: (u64, u64),
    current: &dyn Fn() -> bool,
    original: Option<&Identity>,
) -> Inspection {
    use Stop::{Cancelled, Denied};

    // Test the evidence first. A coincident pause must never hide a lost
    // permission or a different window, document or coordinate space.
    let check = || {
        if !permitted() {
            Err(Denied)
        } else if !current() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    let before = geometry(purpose, row).ok_or(Denied)?;
    // The PID may have been reassigned during observer registration.
    if before.launch != launch || original.is_some_and(|id| id.geometry != before) {
        return Err(Denied);
    }
    check()?;
    let app = application(row.pid).ok_or(Denied)?;
    check()?;
    let window = one_window(&app, row.pid).ok_or(Denied)?;
    let key = Element::from(window.clone());
    if original.is_some_and(|id| id.window != key) {
        return Err(Denied);
    }
    check()?;
    if standard_frame(&window) != Some(before.frame) {
        return Err(Denied);
    }
    let focus_path = focus::path(
        &app,
        &key,
        row.pid,
        original.map(|id| id.focus_path.as_slice()),
        &check,
    )?;
    // The chooser compares this independently observed pair with the
    // shortcut's original window and field before offering consent.
    let editor = match purpose {
        Purpose::Meeting => None,
        Purpose::Dictation => {
            let field = focus_path
                .first()
                .filter(|field| **field != key)
                .ok_or(Denied)?;
            check()?;
            Some(document_editor(&app, row.pid, &key, field).ok_or(Denied)?)
        }
    };
    let document = || {
        let value = copy_attribute(&window, "AXDocument").ok()?;
        file_id(&value)
    };
    check()?;
    let file = document().ok_or(Denied)?;
    if original.is_some_and(|id| id.file != file) {
        return Err(Denied);
    }
    controls::inspect(&window, row.pid, &focus_path, None, &check)?;
    check()?;
    if key != Element::from(one_window(&app, row.pid).ok_or(Denied)?) {
        return Err(Denied);
    }
    check()?;
    if standard_frame(&window) != Some(before.frame) {
        return Err(Denied);
    }
    check()?;
    if geometry(purpose, row).ok_or(Denied)? != before {
        return Err(Denied);
    }
    check()?;
    if document().ok_or(Denied)? != file {
        return Err(Denied);
    }
    focus::path(&app, &key, row.pid, Some(&focus_path), &check)?;
    check()?;
    Ok(Identity {
        geometry: before,
        window: key,
        focus_path,
        editor,
        file,
    })
}

pub(super) fn inspector(
    purpose: Purpose,
    row: &WindowCandidate,
    interrupt: Arc<dyn Fn() + Send + Sync>,
    current: &dyn Fn() -> bool,
) -> Option<DocumentInspection> {
    if !current()
        || row.pid == 0
        || row.pid == std::process::id()
        || row.window_id == 0
        || !permitted()
    {
        return None;
    }
    let launch = geometry(purpose, row)?.launch;
    let attach = focus::prepare(row.pid, interrupt, current)?;
    let chosen = row.clone();
    // Both workers compare against the same immutable first observation.
    // The timer never takes the reader's lock or initializes a selection.
    let first = Arc::new(OnceLock::new());
    let inspect = bind(first.clone(), move |row, current, previous| {
        if row != &chosen {
            return Err(Stop::Denied);
        }
        autoreleasepool(|_| observe(purpose, row, launch, current, previous))
    });
    Some(DocumentInspection {
        inspect,
        attach,
        watch_document: Box::new(move |current| {
            let Some((row, original, _)) = first.get() else {
                return false;
            };
            autoreleasepool(|_| observe(purpose, row, launch, current, Some(original)))
                .is_ok_and(|seen| &seen == original)
        }),
    })
}

fn bind(
    first: Arc<OnceLock<(WindowCandidate, Identity, u64)>>,
    mut inspect: impl FnMut(&WindowCandidate, &dyn Fn() -> bool, Option<&Identity>) -> Inspection
    + Send
    + 'static,
) -> InspectDocument {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut ended = false;
    Box::new(move |row, current| {
        if ended || !current() {
            return None;
        }
        // Lost evidence is terminal even if the old file comes back.
        // Cancellation alone preserves the binding for a fresh grant.
        ended = true;
        if first.get().is_some_and(|(saved, _, _)| saved != row) {
            return None;
        }
        let seen = match inspect(row, current, first.get().map(|(_, id, _)| id)) {
            Ok(id) => id,
            Err(Stop::Denied) => return None,
            Err(Stop::Cancelled) => {
                ended = false;
                return None;
            }
        };
        let (width, height) = seen.geometry.pixels()?;
        let editor = seen.editor.clone();
        let incarnation = match first.get() {
            None => {
                let id = NEXT
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                    .ok()?;
                first.set((row.clone(), seen, id)).ok()?;
                id
            }
            Some((_, identity, id)) if identity == &seen => *id,
            Some(_) => return None,
        };
        ended = false;
        current().then(|| Target {
            pid: row.pid,
            window_id: row.window_id,
            app_id: row.app_id.clone(),
            editor,
            incarnation,
            width,
            height,
            region: None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bounded_file_identifier_can_stand_for_a_document() {
        let fingerprint = |s: &str| file_id(&CFString::from_str(s));
        for other in [
            "Slides",
            "https://example.test/Slides",
            "file://host/a",
            "file:///",
            "file:////host/a",
            "file:///a#section",
            "file:///a?b",
            "file:///a\0b",
        ] {
            assert!(fingerprint(other).is_none());
        }
        assert!(fingerprint(&format!("file:///{}", "a".repeat(4090))).is_none());
        assert!(fingerprint("file:///Deck%20A.pdf").is_some());
    }

    fn sample() -> Identity {
        // Equality-only AX references. No request goes to an application.
        Identity {
            geometry: Geometry {
                launch: (12, 34),
                frame: AxRect {
                    x: 8.,
                    y: 1.,
                    width: 100.5,
                    height: 75.,
                },
                display: 11,
                screen: AxRect {
                    width: 700.,
                    height: 500.,
                    ..Default::default()
                },
                scale: 2,
            },
            window: Element::from(crate::ax::application(123, AX_TIMEOUT).unwrap()),
            focus_path: vec![Element::from(
                crate::ax::application(123, AX_TIMEOUT).unwrap(),
            )],
            editor: None,
            file: file_id(&CFString::from_str("file:///Deck.pdf")).unwrap(),
        }
    }

    #[test]
    fn hidden_input_surfaces_must_be_distinguishable_from_the_editor() {
        let frame = sample().geometry.frame;
        let other = AxRect { x: 10., ..frame };
        let away = AxRect { x: 130., ..frame };
        assert!(allows_hidden(Purpose::Meeting, frame, &[]));
        assert!(allows_hidden(Purpose::Meeting, frame, &[away]));
        assert!(!allows_hidden(Purpose::Meeting, frame, &[away, frame]));
        assert!(!allows_hidden(
            Purpose::Meeting,
            frame,
            &[AxRect::default()]
        ));
        assert!(!allows_hidden(Purpose::Meeting, frame, &[other]));
        assert!(allows_hidden(Purpose::Dictation, frame, &[other]));
        assert!(!allows_hidden(Purpose::Dictation, frame, &[other, frame]));
        assert!(!allows_hidden(
            Purpose::Dictation,
            frame,
            &[AxRect::default()]
        ));
    }

    #[test]
    fn dictation_reports_the_editor_and_cannot_follow_a_replacement() {
        let row = WindowCandidate {
            pid: 123,
            app_id: "Example.Notes".into(),
            window_id: 7,
        };
        let with_editor = |field: u32| {
            let mut seen = sample();
            seen.editor = Some(broscribe_platform::FocusedControl::new(field));
            Ok(seen)
        };
        let mut steps = [with_editor(1), with_editor(1), with_editor(2)].into_iter();
        let mut check = bind(Default::default(), move |_, _, _| {
            steps.next().expect("replaced editor revived")
        });
        let target = check(&row, &|| true).unwrap();
        assert!(target.editor == Some(broscribe_platform::FocusedControl::new(1u32)));
        assert!(check(&row, &|| true) == Some(target));
        assert!(check(&row, &|| true).is_none());
        assert!(check(&row, &|| true).is_none());
    }

    #[test]
    fn pausing_interrupts_the_check_without_losing_an_unchanged_selection() {
        let row = WindowCandidate {
            pid: 123,
            app_id: "Example.Slides".into(),
            window_id: 7,
        };
        let mut steps = [
            Ok(sample()),
            Err(Stop::Cancelled),
            Ok(sample()),
            Err(Stop::Denied),
        ]
        .into_iter();
        let mut check = bind(Default::default(), move |_, _, _| {
            steps.next().expect("denial must end the selection")
        });
        let target = check(&row, &|| true).unwrap();
        assert!(target.editor.is_none());
        assert!(check(&row, &|| true).is_none());
        assert!(check(&row, &|| true) == Some(target));
        assert!(check(&row, &|| true).is_none());
        assert!(check(&row, &|| true).is_none());
    }

    #[test]
    fn a_reused_window_number_cannot_follow_a_different_file_focus_or_display() {
        let row = WindowCandidate {
            pid: 123,
            app_id: "Example.Slides".into(),
            window_id: 7,
        };
        let mut other = sample();
        other.file = file_id(&CFString::from_str("file:///Other.pdf")).unwrap();
        let mut replacement = sample();
        replacement.window = Element::from(crate::ax::application(124, AX_TIMEOUT).unwrap());
        let mut refocused = sample();
        refocused.focus_path[0] = Element::from(crate::ax::application(124, AX_TIMEOUT).unwrap());
        let mut relaunched = sample();
        relaunched.geometry.launch.1 += 1;
        let mut moved = sample();
        moved.geometry.display += 1;
        let mut resized = sample();
        resized.geometry.frame.width += 0.5;
        let mut last = 0;
        for change in [
            Some(other),
            Some(replacement),
            Some(refocused),
            Some(relaunched),
            Some(moved),
            Some(resized),
            None,
        ] {
            let mut steps = [Some(sample()), Some(sample()), change].into_iter();
            let mut check = bind(Default::default(), move |_, _, _| {
                steps
                    .next()
                    .expect("failed selection revived")
                    .ok_or(Stop::Denied)
            });
            let observed = check(&row, &|| true).unwrap();
            assert_eq!((observed.width, observed.height), (201, 150));
            assert_ne!(observed.incarnation, last);
            last = observed.incarnation;
            assert!(check(&row, &|| true) == Some(observed));
            assert!(check(&row, &|| true).is_none());
            assert!(check(&row, &|| true).is_none());
        }
    }
}
