use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use broscribe_platform::dictation::native::DeliveryGeneration;
use broscribe_platform::{
    CopyReason, DeliveryOptions, DeliveryOutcome, DictationOutput, Error, Result, TargetApp,
};
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, VARIANT_FALSE, VARIANT_TRUE},
    Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel,
    },
    System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT, Threading::*, Variant::VT_BOOL},
    UI::{
        Accessibility::{
            IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
            UIA_ControlTypePropertyId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
            UIA_HasKeyboardFocusPropertyId, UIA_IsEnabledPropertyId, UIA_IsPasswordPropertyId,
            UIA_PROPERTY_ID, UIA_ProcessIdPropertyId, UIA_ValueIsReadOnlyPropertyId,
        },
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};
use windows::core::{PCWSTR, w};

use crate::dictation_policy::{
    EXCLUDE_CLOUD, EXCLUDE_HISTORY, EXCLUDE_MONITOR, Field, Focus, PrivacyMarker, Snapshot,
    SnapshotBudget, delivery_state, is_elevated_target, skip_format, snapshot_with_privacy,
};
use crate::native::{OwnedHandle, app_identity, process_path};

pub struct WinDictationOutput;

static DELIVERY_GENERATION: DeliveryGeneration = DeliveryGeneration::new();
static CLIPBOARD: Mutex<Option<PendingRestore>> = Mutex::new(None);
const SETTLE: Duration = Duration::from_millis(180);
const ENTER_DELAY: Duration = Duration::from_millis(40);

fn foreground() -> Result<Focus> {
    let window = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if window.is_invalid() || thread == 0 || pid == 0 {
        return Err(Error::Unsupported(
            "Windows has no foreground dictation target".into(),
        ));
    }
    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let mut focused_pid = 0;
    if unsafe { GetGUIThreadInfo(thread, &mut gui) }.is_ok()
        && gui.hwndActive == window
        && !gui.hwndFocus.is_invalid()
    {
        unsafe { GetWindowThreadProcessId(gui.hwndFocus, Some(&mut focused_pid)) };
    }
    if focused_pid != 0
        && focused_pid != pid
        && app_name(pid).eq_ignore_ascii_case("ApplicationFrameHost.exe")
    {
        pid = focused_pid;
    }
    Ok(Focus {
        window: window.0 as usize as u64,
        pid,
        keyboard: (focused_pid == pid).then_some(gui.hwndFocus.0 as usize as u64),
    })
}

/// Ignore UIA defaults. A missing property is not evidence that an editor
/// is enabled, writable, or safe to receive text.
fn cached_bool(element: &IUIAutomationElement, property: UIA_PROPERTY_ID) -> Option<bool> {
    unsafe {
        let value = element.GetCachedPropertyValueEx(property, true).ok()?;
        let variant = &*value.Anonymous.Anonymous;
        if variant.vt != VT_BOOL {
            return None;
        }
        match variant.Anonymous.boolVal {
            VARIANT_TRUE => Some(true),
            VARIANT_FALSE => Some(false),
            _ => None,
        }
    }
}

fn field_cache(
    automation: &IUIAutomation,
    editor: bool,
) -> windows::core::Result<IUIAutomationCacheRequest> {
    unsafe {
        let cache = automation.CreateCacheRequest()?;
        cache.AddProperty(UIA_IsPasswordPropertyId)?;
        cache.AddProperty(UIA_ProcessIdPropertyId)?;
        if editor {
            for property in [
                UIA_ControlTypePropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_IsEnabledPropertyId,
                UIA_ValueIsReadOnlyPropertyId,
            ] {
                cache.AddProperty(property)?;
            }
        }
        Ok(cache)
    }
}

fn inspect(pid: u32, need_editor: bool) -> Result<Field> {
    const TIMEOUT: Duration = Duration::from_millis(100);
    let _com = crate::Com::new()?;
    let automation = crate::ui::ax::automation(TIMEOUT)?;
    let fetch = |editor| unsafe {
        field_cache(&automation, editor)
            .and_then(|cache| automation.GetFocusedElementBuildCache(&cache))
            .map_err(|e| crate::error("checking Windows password protection", e))
    };
    // Retry a rejected metadata request for protection only. Don't repeat a
    // timed-out probe or ask again after receiving an inconclusive element.
    let start = Instant::now();
    let (focused, editor) = match fetch(need_editor) {
        Ok(element) => (element, need_editor),
        Err(_) if need_editor && start.elapsed() < TIMEOUT => (fetch(false)?, false),
        Err(error) => return Err(error),
    };
    cached_field(&focused, pid, editor)
}

fn cached_field(focused: &IUIAutomationElement, pid: u32, editor: bool) -> Result<Field> {
    match cached_bool(focused, UIA_IsPasswordPropertyId) {
        Some(true) => return Ok(Field::Protected),
        Some(false)
            if unsafe { focused.CachedProcessId() }
                .is_ok_and(|id| u32::try_from(id) == Ok(pid)) => {}
        _ => {
            return Err(Error::Unsupported(
                "Windows UI Automation did not verify the focused field".into(),
            ));
        }
    }
    if !editor
        || !unsafe { focused.CachedControlType() }
            .is_ok_and(|role| role == UIA_EditControlTypeId || role == UIA_DocumentControlTypeId)
        || cached_bool(focused, UIA_HasKeyboardFocusPropertyId) != Some(true)
        || cached_bool(focused, UIA_IsEnabledPropertyId) != Some(true)
        || cached_bool(focused, UIA_ValueIsReadOnlyPropertyId) != Some(false)
    {
        return Ok(Field::Other);
    }
    // Runtime IDs are opaque and only useful for the lifetime of the control.
    // Keep at most 64 integers and never pass a COM object between threads.
    Ok(crate::ui::ax::runtime_id_parts(focused, 64).map_or(Field::Other, Field::Editor))
}

fn process(pid: u32) -> windows::core::Result<OwnedHandle> {
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map(OwnedHandle)
}

fn app_name(pid: u32) -> String {
    process_path(pid)
        .as_deref()
        .and_then(app_identity)
        .unwrap_or_else(|| format!("Process {pid}"))
}

fn protection(process: HANDLE) -> windows::core::Result<(bool, u32)> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    let token = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut used = 0;
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut used,
        )?;
    }
    // The SID and its mandatory label must fit this aligned buffer. A larger
    // or unreadable token is treated as an unverified target.
    let mut label = [0usize; 32];
    let rid = unsafe {
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(label.as_mut_ptr().cast()),
            size_of_val(&label) as u32,
            &mut used,
        )?;
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        *GetSidSubAuthority(sid, u32::from(count - 1))
    };
    Ok((elevation.TokenIsElevated != 0, rid))
}

fn elevated(pid: u32) -> bool {
    let result = process(pid).and_then(|target| {
        Ok(is_elevated_target(
            protection(unsafe { GetCurrentProcess() })?,
            protection(target.0)?,
        ))
    });
    result.unwrap_or(true)
}

struct Clipboard(HWND);
impl Clipboard {
    fn open() -> Result<Self> {
        // EmptyClipboard requires a real owner HWND for SetClipboardData.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .map_err(|e| crate::error("creating the Windows clipboard owner", e))?;
        for attempt in 0..8 {
            match unsafe { OpenClipboard(Some(window)) } {
                Ok(()) => return Ok(Self(window)),
                Err(e) if attempt == 7 => {
                    unsafe { DestroyWindow(window) }.ok();
                    return Err(crate::error("opening the Windows clipboard", e));
                }
                Err(_) => thread::sleep(Duration::from_millis(8)),
            }
        }
        unreachable!()
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard().ok();
            DestroyWindow(self.0).ok();
        }
    }
}

struct PendingRestore {
    sequence: u32,
    snapshot: Snapshot,
}

const PRIVACY_FORMATS: [&str; 3] = [EXCLUDE_MONITOR, EXCLUDE_HISTORY, EXCLUDE_CLOUD];

fn privacy_format(name: &str) -> Result<u32> {
    let name = crate::wide(name);
    let format = unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) };
    if format == 0 {
        return Err(crate::error(
            "registering Windows clipboard privacy format",
            windows::core::Error::from_thread(),
        ));
    }
    Ok(format)
}

fn snapshot() -> Result<Snapshot> {
    // Abort before replacing the clipboard if its privacy formats cannot be
    // registered. A later rollback must never publish text without its markers.
    let privacy = [
        privacy_format(EXCLUDE_MONITOR)?,
        privacy_format(EXCLUDE_HISTORY)?,
        privacy_format(EXCLUDE_CLOUD)?,
    ];
    let mut privacy_budget = SnapshotBudget::default();
    let markers = privacy.map(|format| {
        let marker = if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
            PrivacyMarker::Absent
        } else {
            snapshot_format(format, &mut privacy_budget)
                .map_or(PrivacyMarker::Unreadable, PrivacyMarker::Readable)
        };
        (format, marker)
    });
    Ok(snapshot_with_privacy(markers, |budget, contents| {
        snapshot_payload(privacy, budget, contents);
    }))
}

fn snapshot_payload(privacy: [u32; 3], budget: &mut SnapshotBudget, contents: &mut Snapshot) {
    let mut format = 0;
    while !budget.full() {
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            break;
        }
        let mut name = [0u16; 128];
        let len = unsafe { GetClipboardFormatNameW(format, &mut name) }.max(0) as usize;
        // GDI handles and owner-rendered display formats are not HGLOBAL data.
        if privacy.contains(&format)
            || skip_format(format, &String::from_utf16_lossy(&name[..len]))
            || matches!(format, 2 | 3 | 9 | 14)
        {
            continue;
        }
        if let Some(copy) = snapshot_format(format, budget) {
            contents.push((format, copy));
        }
    }
}

fn snapshot_format(format: u32, budget: &mut SnapshotBudget) -> Option<Vec<u8>> {
    let handle = HGLOBAL(unsafe { GetClipboardData(format) }.ok()?.0);
    let bytes = unsafe { GlobalSize(handle) };
    if bytes == 0 || !budget.fits(bytes) {
        return None;
    }
    let data = unsafe { GlobalLock(handle) };
    if data.is_null() {
        return None;
    }
    let copy = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), bytes) }.to_vec();
    unsafe { GlobalUnlock(handle) }.ok();
    budget.include(bytes);
    Some(copy)
}

struct GlobalData(HGLOBAL);
impl GlobalData {
    fn new(bytes: &[u8]) -> windows::core::Result<Self> {
        let data = Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len())? });
        let pointer = unsafe { GlobalLock(data.0) };
        if pointer.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast(), bytes.len());
            GlobalUnlock(data.0).ok();
        }
        Ok(data)
    }

    fn transfer(mut self, format: u32) -> windows::core::Result<()> {
        unsafe { SetClipboardData(format, Some(HANDLE(self.0.0)))? };
        self.0 = HGLOBAL::default();
        Ok(())
    }
}
impl Drop for GlobalData {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe { GlobalFree(Some(self.0)) }.ok();
        }
    }
}

fn prepare(contents: &Snapshot) -> windows::core::Result<Vec<(u32, GlobalData)>> {
    contents
        .iter()
        .map(|(format, bytes)| Ok((*format, GlobalData::new(bytes)?)))
        .collect()
}

fn transfer(prepared: Vec<(u32, GlobalData)>) -> windows::core::Result<()> {
    for (format, data) in prepared {
        data.transfer(format)?;
    }
    Ok(())
}

fn replace_or_rollback(contents: &Snapshot, before: &Snapshot) -> Result<()> {
    let (replacement, rollback) = prepare(contents)
        .and_then(|replacement| Ok((replacement, prepare(before)?)))
        .map_err(|e| crate::error("allocating Windows clipboard data", e))?;
    unsafe { EmptyClipboard() }.map_err(|e| crate::error("emptying Windows clipboard", e))?;
    if let Err(error) = transfer(replacement) {
        unsafe { EmptyClipboard() }.and_then(|()| transfer(rollback)).map_err(|rollback| {
            Error::Internal(format!("Writing Windows clipboard failed ({error}). Restoring it also failed ({rollback})"))
        })?;
        return Err(crate::error("writing Windows clipboard", error));
    }
    Ok(())
}

fn contents(text: &str, paste: bool) -> Result<Snapshot> {
    let mut formats = vec![(
        u32::from(CF_UNICODETEXT.0),
        text.encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect(),
    )];
    if paste {
        for (index, name) in PRIVACY_FORMATS.into_iter().enumerate() {
            formats.push((
                privacy_format(name)?,
                u32::from(index == 0).to_le_bytes().to_vec(),
            ));
        }
    }
    Ok(formats)
}

fn key(vk: VIRTUAL_KEY, release: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if release {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS::default()
                },
                ..Default::default()
            },
        },
    }
}

fn input(keys: &[VIRTUAL_KEY]) -> bool {
    if [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 })
    {
        return false;
    }
    let events: Vec<_> = keys
        .iter()
        .map(|&vk| key(vk, false))
        .chain(keys.iter().rev().map(|&vk| key(vk, true)))
        .collect();
    let sent = unsafe { SendInput(&events, size_of::<INPUT>() as i32) } as usize;
    if sent == events.len() {
        return true;
    }
    let held = sent.min(events.len() - sent);
    for &vk in keys[..held].iter().rev() {
        unsafe { SendInput(&[key(vk, true)], size_of::<INPUT>() as i32) };
    }
    false
}

fn replace_if_current(sequence: u32, replacement: &Snapshot, rollback: &Snapshot) -> Result<bool> {
    let _clipboard = Clipboard::open()?;
    if unsafe { GetClipboardSequenceNumber() } != sequence {
        return Ok(false);
    }
    replace_or_rollback(replacement, rollback)?;
    Ok(true)
}

fn restore(sequence: u32) -> Result<()> {
    let mut pending = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if pending
        .as_ref()
        .is_none_or(|value| value.sequence != sequence)
    {
        return Ok(());
    }
    let value = pending.as_ref().expect("matching clipboard restore");
    replace_if_current(sequence, &value.snapshot, &value.snapshot)?;
    pending.take();
    Ok(())
}

fn target_state(
    opts: &DeliveryOptions,
    reason: Option<CopyReason>,
) -> Result<(Option<Focus>, DeliveryOutcome)> {
    delivery_state(
        opts,
        reason,
        || foreground().ok(),
        |pid, editor| inspect(pid, editor).unwrap_or(Field::Other),
        elevated,
    )
}

// A paste and its delayed Return each need a fresh UIA observation. Check
// native keyboard focus again inside the generation fence just before input.
fn send_keys(
    opts: &DeliveryOptions,
    generation: u64,
    sequence: u32,
    keys: &[VIRTUAL_KEY],
) -> Result<DeliveryOutcome> {
    let (focus, state) = target_state(opts, None)?;
    if state != DeliveryOutcome::Pasted {
        return Ok(state);
    }
    DELIVERY_GENERATION
        .send_if_current(generation, || {
            if foreground().ok() != focus {
                return DeliveryOutcome::Copied(CopyReason::TargetChanged);
            }
            if unsafe { GetClipboardSequenceNumber() } == sequence && input(keys) {
                DeliveryOutcome::Pasted
            } else {
                DeliveryOutcome::Copied(CopyReason::PasteUnavailable)
            }
        })
        .ok_or_else(|| Error::Unsupported("Windows dictation delivery was superseded".into()))
}

fn write_delivery(
    opts: &DeliveryOptions,
    mut reason: Option<CopyReason>,
    raw_text: &str,
    generation: u64,
    expected_sequence: u32,
    before: &Snapshot,
) -> Result<(DeliveryOutcome, u32)> {
    for _ in 0..3 {
        // UI Automation may call another process. Never query it while the
        // clipboard is open, including when switching to a copy fallback.
        let (focus, state) = target_state(opts, reason)?;
        if state == DeliveryOutcome::SavedOnlySecureField {
            return Ok((state, expected_sequence));
        }
        let paste = state == DeliveryOutcome::Pasted;
        let mut paste_text;
        let text = if paste && opts.trailing_space && !raw_text.ends_with(char::is_whitespace) {
            paste_text = raw_text.to_owned();
            paste_text.push(' ');
            &paste_text
        } else {
            raw_text
        };
        let replacement = contents(text, paste)?;
        let clipboard = Clipboard::open()?;
        if foreground().ok() != focus {
            drop(clipboard);
            if reason != Some(CopyReason::CopyOnlyMode) {
                reason = Some(CopyReason::TargetChanged);
            }
            continue;
        }
        if !DELIVERY_GENERATION.current(generation) {
            return Err(Error::Unsupported(
                "Windows dictation delivery was superseded".into(),
            ));
        }
        if unsafe { GetClipboardSequenceNumber() } != expected_sequence {
            return Err(Error::Unsupported(
                "Windows clipboard changed during dictation delivery".into(),
            ));
        }
        replace_or_rollback(&replacement, before)?;
        return Ok((state, unsafe { GetClipboardSequenceNumber() }));
    }
    Err(Error::Unsupported(
        "Windows foreground kept changing during dictation delivery".into(),
    ))
}

impl DictationOutput for WinDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        let focus = foreground()?;
        let need_editor =
            focus.pid != std::process::id() && focus.keyboard.is_some() && !elevated(focus.pid);
        let field = inspect(focus.pid, need_editor).unwrap_or(Field::Other);
        let mut target = focus.target(field);
        target.app_name = app_name(focus.pid);
        if foreground().ok() != Some(focus) {
            // Do not discard a positive password result or pin a new target.
            target.control = None;
            target.secure_input = true;
        }
        Ok(target)
    }

    fn is_secure_input(&self) -> Result<bool> {
        let focus = foreground()?;
        let field = inspect(focus.pid, false)?;
        Ok(matches!(field, Field::Protected) || foreground().ok() != Some(focus))
    }

    fn deliver(&self, text: &str, opts: &DeliveryOptions) -> Result<DeliveryOutcome> {
        let generation = DELIVERY_GENERATION.begin();
        if opts
            .expected_target
            .as_ref()
            .is_some_and(|t| t.secure_input)
        {
            return Ok(DeliveryOutcome::SavedOnlySecureField);
        }
        let (_, initial_state) = target_state(opts, None)?;
        if initial_state == DeliveryOutcome::SavedOnlySecureField {
            return Ok(initial_state);
        }
        let raw_text = text.replace('\0', "");
        let mut pending = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
        let clipboard = Clipboard::open()?;
        let prior_sequence = unsafe { GetClipboardSequenceNumber() };
        let before = match pending
            .as_ref()
            .filter(|value| value.sequence == prior_sequence)
        {
            Some(value) => value.snapshot.clone(),
            None => snapshot()?,
        };
        let snapshot_sequence = unsafe { GetClipboardSequenceNumber() };
        drop(clipboard);
        let reason = match initial_state {
            DeliveryOutcome::Copied(reason) => Some(reason),
            _ => None,
        };
        let (state, sequence) = write_delivery(
            opts,
            reason,
            &raw_text,
            generation,
            snapshot_sequence,
            &before,
        )?;
        if state == DeliveryOutcome::SavedOnlySecureField {
            return Ok(state);
        }
        pending.take();
        if state != DeliveryOutcome::Pasted {
            return Ok(state);
        }

        let paste = send_keys(
            opts,
            generation,
            sequence,
            &[VK_CONTROL, VIRTUAL_KEY(b'V'.into())],
        );
        let outcome = match paste {
            Ok(DeliveryOutcome::Copied(reason)) => {
                write_delivery(opts, Some(reason), &raw_text, generation, sequence, &before)
                    .map(|(state, _)| state)
            }
            other => other,
        };
        match outcome {
            Ok(DeliveryOutcome::Pasted) => {}
            Ok(DeliveryOutcome::SavedOnlySecureField) => {
                replace_if_current(sequence, &before, &before)?;
                return Ok(DeliveryOutcome::SavedOnlySecureField);
            }
            Ok(state) => return Ok(state),
            Err(error) => {
                if let Err(rollback) = replace_if_current(sequence, &before, &before) {
                    return Err(Error::Internal(format!(
                        "{error}. Restoring Windows clipboard also failed ({rollback})"
                    )));
                }
                return Err(error);
            }
        }
        if opts.keep_clipboard {
            *pending = Some(PendingRestore {
                sequence,
                snapshot: before,
            });
        }
        drop(pending);
        if opts.keep_clipboard || opts.press_enter {
            let enter = opts.press_enter.then(|| opts.clone());
            let restore_later = opts.keep_clipboard;
            let task = thread::Builder::new()
                .name("dictation-clipboard-settle".into())
                .spawn(move || {
                    let started = Instant::now();
                    if let Some(opts) = enter {
                        thread::sleep(ENTER_DELAY);
                        if DELIVERY_GENERATION.current(generation) {
                            let _ = send_keys(&opts, generation, sequence, &[VK_RETURN]);
                        }
                    }
                    if restore_later {
                        thread::sleep(SETTLE.saturating_sub(started.elapsed()));
                        if let Err(error) = restore(sequence) {
                            eprintln!("{error}");
                        }
                    }
                });
            if task.is_err() && restore_later {
                thread::sleep(SETTLE);
                restore(sequence)?;
            }
        }
        Ok(DeliveryOutcome::Pasted)
    }
}

/// Resolve only our own hidden controls by handle. Never ask for global focus,
/// send input, or open the clipboard in this test.
#[test]
fn native_editors_have_distinct_ids_and_explicit_protection() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    let _com = crate::Com::new().unwrap();
    let automation = crate::ui::ax::automation(Duration::from_secs(2)).unwrap();
    let cache = field_cache(&automation, true).unwrap();
    let (ready, created) = std::sync::mpsc::channel();
    // SAFETY: the fixture thread owns and services its own hidden window.
    let ui = thread::spawn(move || unsafe {
        let top = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            PCWSTR::null(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            300,
            180,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let controls = [0, 0, ES_READONLY, ES_PASSWORD].map(|flags| {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(flags as u32),
                0,
                0,
                200,
                30,
                Some(top),
                None,
                None,
                None,
            )
            .unwrap()
            .0 as usize
        });
        ready.send((GetCurrentThreadId(), controls)).unwrap();
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
        DestroyWindow(top).unwrap();
    });
    let (owner, [first, second, readonly, password]) = created.recv().unwrap();
    // Save any read errors until the fixture has shut down.
    let read =
        |hwnd| unsafe { automation.ElementFromHandleBuildCache(HWND(hwnd as *mut _), &cache) };
    let id = |hwnd| crate::ui::ax::runtime_id_parts(&read(hwnd).ok()?, 64);
    let ids = [first, first, second].map(id);
    let elements = [first, readonly, password].map(read);
    unsafe { PostThreadMessageW(owner, WM_QUIT, WPARAM(0), LPARAM(0)) }.unwrap();
    ui.join().unwrap();

    let [first_id, same_id, second_id] = ids.map(Option::unwrap);
    let [plain, locked, protected] = elements.map(|element| element.unwrap());
    assert_eq!(first_id, same_id);
    assert_ne!(first_id, second_id);
    assert_eq!(cached_bool(&plain, UIA_IsEnabledPropertyId), Some(true));
    assert_eq!(
        cached_bool(&plain, UIA_ValueIsReadOnlyPropertyId),
        Some(false)
    );
    assert_eq!(
        cached_bool(&locked, UIA_ValueIsReadOnlyPropertyId),
        Some(true)
    );
    let field = |element| cached_field(element, std::process::id(), true).unwrap();
    assert!(matches!(field(&plain), Field::Other)); // hidden and unfocused
    assert!(matches!(field(&protected), Field::Protected));
}
