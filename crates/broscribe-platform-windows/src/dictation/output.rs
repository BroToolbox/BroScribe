use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use broscribe_platform::dictation::native::{DeliveryGeneration, target_matches};
use broscribe_platform::{
    CopyReason, DeliveryOptions, DeliveryOutcome, DictationOutput, Error, Result, TargetApp,
};
use windows::Win32::{
    Foundation::{CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND, VARIANT_FALSE, VARIANT_TRUE},
    Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel,
    },
    System::{
        DataExchange::*,
        Memory::*,
        Ole::CF_UNICODETEXT,
        Threading::*,
        Variant::{VT_BOOL, VariantClear},
    },
    UI::{
        Accessibility::{UIA_IsPasswordPropertyId, UIA_ProcessIdPropertyId},
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::dictation_policy::{
    EXCLUDE_CLOUD, EXCLUDE_HISTORY, EXCLUDE_MONITOR, SnapshotBudget, is_elevated_target,
    skip_format,
};

pub struct WinDictationOutput;

static DELIVERY_GENERATION: DeliveryGeneration = DeliveryGeneration::new();
static CLIPBOARD: Mutex<Option<PendingRestore>> = Mutex::new(None);
const SETTLE: Duration = Duration::from_millis(180);
const ENTER_DELAY: Duration = Duration::from_millis(40);

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) }.ok();
    }
}

fn foreground() -> Result<(HWND, u32)> {
    let window = unsafe { GetForegroundWindow() };
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if window.is_invalid() || thread == 0 || pid == 0 {
        return Err(Error::Unsupported(
            "Windows has no foreground dictation target".into(),
        ));
    }
    if app_name(pid).eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let mut focused_pid = 0;
        if unsafe { GetGUIThreadInfo(thread, &mut gui) }.is_ok() && !gui.hwndFocus.is_invalid() {
            unsafe { GetWindowThreadProcessId(gui.hwndFocus, Some(&mut focused_pid)) };
        }
        if focused_pid != 0 {
            pid = focused_pid;
        }
    }
    Ok((window, pid))
}

fn secure(pid: u32) -> Result<bool> {
    let _com = crate::Com::new()?;
    let automation = crate::ui::ax::automation(Duration::from_millis(100))?;
    let check = || unsafe {
        let cache = automation.CreateCacheRequest()?;
        cache.AddProperty(UIA_IsPasswordPropertyId)?;
        cache.AddProperty(UIA_ProcessIdPropertyId)?;
        let focused = automation.GetFocusedElementBuildCache(&cache)?;
        if focused.CachedProcessId()? as u32 != pid {
            return Ok(None);
        }
        let mut value = focused.GetCachedPropertyValueEx(UIA_IsPasswordPropertyId, true)?;
        let variant = &*value.Anonymous.Anonymous;
        let password = if variant.vt == VT_BOOL {
            match variant.Anonymous.boolVal {
                VARIANT_TRUE => Some(true),
                VARIANT_FALSE => Some(false),
                _ => None,
            }
        } else {
            None
        };
        VariantClear(&mut value)?;
        Ok::<_, windows::core::Error>(password)
    };
    check()
        .map_err(|e| crate::error("checking the focused Windows password field", e))?
        .ok_or_else(|| {
            Error::Unsupported("Windows UI Automation did not verify the focused field".into())
        })
}

fn process(pid: u32) -> windows::core::Result<OwnedHandle> {
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map(OwnedHandle)
}

fn app_name(pid: u32) -> String {
    let mut buffer = [0u16; 1024];
    let mut len = buffer.len() as u32;
    process(pid)
        .and_then(|process| unsafe {
            QueryFullProcessImageNameW(
                process.0,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut len,
            )
        })
        .ok()
        .and_then(|_| {
            let path = String::from_utf16_lossy(&buffer[..len as usize]);
            Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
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

type Snapshot = Vec<(u32, Vec<u8>)>;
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

fn snapshot() -> Snapshot {
    let mut budget = SnapshotBudget::default();
    let mut contents = Vec::new();
    // A full snapshot still needs the privacy attributes of the data it retains.
    let privacy: Vec<_> = PRIVACY_FORMATS
        .into_iter()
        .filter_map(|name| privacy_format(name).ok())
        .collect();
    for &format in &privacy {
        if let Some(copy) = snapshot_format(format, &mut budget) {
            contents.push((format, copy));
        }
    }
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
        if let Some(copy) = snapshot_format(format, &mut budget) {
            contents.push((format, copy));
        }
    }
    contents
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
        for name in PRIVACY_FORMATS {
            formats.push((privacy_format(name)?, 0u32.to_le_bytes().to_vec()));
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

fn still_target(target: &TargetApp) -> bool {
    foreground().is_ok_and(|(hwnd, pid)| {
        target.pid == pid && target.window_id == Some(hwnd.0 as usize as u64)
    })
}

fn target_state(target: &TargetApp, reason: Option<CopyReason>) -> DeliveryOutcome {
    // Check integrity before interpreting a UIA error, while honoring any positive
    // password verdict from the same foreground window.
    let elevated = reason.is_none() && elevated(target.pid);
    let password = secure(target.pid);
    if !still_target(target) {
        return DeliveryOutcome::Copied(if reason == Some(CopyReason::CopyOnlyMode) {
            CopyReason::CopyOnlyMode
        } else {
            CopyReason::TargetChanged
        });
    }
    if matches!(password, Ok(true)) {
        return DeliveryOutcome::SavedOnlySecureField;
    }
    reason
        .or_else(|| elevated.then_some(CopyReason::ElevatedTarget))
        .or_else(|| password.is_err().then_some(CopyReason::PasteUnavailable))
        .map_or(DeliveryOutcome::Pasted, DeliveryOutcome::Copied)
}

impl DictationOutput for WinDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        let (window, pid) = foreground()?;
        let target = TargetApp {
            pid,
            window_id: Some(window.0 as usize as u64),
            bundle_id: None,
            app_name: app_name(pid),
            secure_input: secure(pid).unwrap_or(false),
        };
        if !still_target(&target) {
            return Err(Error::Unsupported(
                "Windows foreground changed while capturing the target".into(),
            ));
        }
        Ok(target)
    }

    fn is_secure_input(&self) -> Result<bool> {
        let (window, pid) = foreground()?;
        let password = secure(pid)?;
        Ok(foreground().ok() == Some((window, pid)) && password)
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
        let (window, pid) = foreground()?;
        let target = TargetApp {
            pid,
            window_id: Some(window.0 as usize as u64),
            bundle_id: None,
            app_name: String::new(),
            secure_input: false,
        };
        let reason = if !opts.paste {
            Some(CopyReason::CopyOnlyMode)
        } else if opts
            .expected_target
            .as_ref()
            .is_some_and(|t| !target_matches(t, &target))
        {
            Some(CopyReason::TargetChanged)
        } else {
            None
        };
        let initial_state = target_state(&target, reason);
        if initial_state == DeliveryOutcome::SavedOnlySecureField {
            return Ok(initial_state);
        }
        let raw_text = text.replace('\0', "");
        let mut pending = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
        let clipboard = Clipboard::open()?;
        let prior_sequence = unsafe { GetClipboardSequenceNumber() };
        let before = if initial_state == DeliveryOutcome::Pasted {
            pending
                .as_ref()
                .filter(|value| value.sequence == prior_sequence)
                .map_or_else(snapshot, |value| value.snapshot.clone())
        } else {
            Snapshot::new()
        };
        let snapshot_sequence = unsafe { GetClipboardSequenceNumber() };
        drop(clipboard);

        // The clipboard owner may provide data during snapshotting. Keep UIA
        // calls outside OpenClipboard and fence the next write by sequence.
        let reason = match initial_state {
            DeliveryOutcome::Copied(reason) => Some(reason),
            _ => None,
        };
        let state = target_state(&target, reason);
        if state == DeliveryOutcome::SavedOnlySecureField {
            return Ok(state);
        }
        let paste = state == DeliveryOutcome::Pasted;
        let mut paste_text;
        let text = if paste && opts.trailing_space && !raw_text.ends_with(char::is_whitespace) {
            paste_text = raw_text.clone();
            paste_text.push(' ');
            &paste_text
        } else {
            &raw_text
        };
        let replacement = contents(text, paste)?;
        let clipboard = Clipboard::open()?;
        if !DELIVERY_GENERATION.current(generation) {
            return Err(Error::Unsupported(
                "Windows dictation delivery was superseded".into(),
            ));
        }
        if unsafe { GetClipboardSequenceNumber() } != snapshot_sequence {
            return Err(Error::Unsupported(
                "Windows clipboard changed during dictation delivery".into(),
            ));
        }
        let state = if still_target(&target)
            || state == DeliveryOutcome::Copied(CopyReason::CopyOnlyMode)
        {
            state
        } else {
            DeliveryOutcome::Copied(CopyReason::TargetChanged)
        };
        if paste && state != DeliveryOutcome::Pasted {
            replace_or_rollback(&contents(&raw_text, false)?, &before)?;
        } else {
            replace_or_rollback(&replacement, &before)?;
        }
        let sequence = unsafe { GetClipboardSequenceNumber() };
        drop(clipboard);
        pending.take();
        if state != DeliveryOutcome::Pasted {
            return Ok(state);
        }

        let mut state = target_state(&target, None);
        if state == DeliveryOutcome::Pasted {
            state = match DELIVERY_GENERATION.send_if_current(generation, || {
                if !still_target(&target) {
                    return DeliveryOutcome::Copied(CopyReason::TargetChanged);
                }
                if unsafe { GetClipboardSequenceNumber() } == sequence
                    && input(&[VK_CONTROL, VIRTUAL_KEY(b'V'.into())])
                {
                    DeliveryOutcome::Pasted
                } else {
                    DeliveryOutcome::Copied(CopyReason::PasteUnavailable)
                }
            }) {
                Some(state) => state,
                None => {
                    replace_if_current(sequence, &before, &before)?;
                    return Err(Error::Unsupported(
                        "Windows dictation delivery was superseded".into(),
                    ));
                }
            };
        }
        match state {
            DeliveryOutcome::SavedOnlySecureField => {
                replace_if_current(sequence, &before, &before)?;
                return Ok(state);
            }
            DeliveryOutcome::Copied(_) => {
                let copied = contents(&raw_text, false)
                    .and_then(|copy| replace_if_current(sequence, &copy, &before));
                match copied {
                    Ok(true) => return Ok(state),
                    Ok(false) => {
                        return Err(Error::Unsupported(
                            "Windows clipboard changed before dictation could paste".into(),
                        ));
                    }
                    Err(error) => {
                        if let Err(rollback) = replace_if_current(sequence, &before, &before) {
                            return Err(Error::Internal(format!(
                                "{error}. Restoring Windows clipboard also failed ({rollback})"
                            )));
                        }
                        return Err(error);
                    }
                }
            }
            DeliveryOutcome::Pasted => {}
        }
        if opts.keep_clipboard {
            *pending = Some(PendingRestore {
                sequence,
                snapshot: before,
            });
        }
        drop(pending);
        if opts.keep_clipboard || opts.press_enter {
            let press_enter = opts.press_enter;
            let restore_later = opts.keep_clipboard;
            let task = thread::Builder::new()
                .name("dictation-clipboard-settle".into())
                .spawn(move || {
                    let started = Instant::now();
                    if press_enter {
                        thread::sleep(ENTER_DELAY);
                        if DELIVERY_GENERATION.current(generation)
                            && still_target(&target)
                            && secure(target.pid).is_ok_and(|secure| !secure)
                        {
                            DELIVERY_GENERATION.send_if_current(generation, || {
                                if still_target(&target)
                                    && unsafe { GetClipboardSequenceNumber() } == sequence
                                {
                                    input(&[VK_RETURN]);
                                }
                            });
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
