use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use broscribe_platform::dictation::native::{DeliveryGeneration, target_matches};
use broscribe_platform::{
    CopyReason, DeliveryOptions, DeliveryOutcome, DictationOutput, Error, Result, TargetApp,
};
use windows::Win32::{
    Foundation::{CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND},
    Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel,
    },
    System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT, Threading::*},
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
    if window.is_invalid()
        || unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) } == 0
        || pid == 0
    {
        return Err(Error::Unsupported(
            "Windows has no foreground dictation target".into(),
        ));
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
        // Unknown or mismatched provider identity cannot authorize delivery.
        Ok::<_, windows::core::Error>(
            focused.CachedProcessId()? as u32 != pid || focused.CachedIsPassword()?.as_bool(),
        )
    };
    check().map_err(|e| crate::error("checking the focused Windows password field", e))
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

fn snapshot() -> Result<Snapshot> {
    let mut budget = SnapshotBudget::default();
    let mut contents = Vec::new();
    let mut format = 0;
    loop {
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            return Ok(contents);
        }
        let mut name = [0u16; 128];
        let len = unsafe { GetClipboardFormatNameW(format, &mut name) }.max(0) as usize;
        // GDI handles and owner-rendered display formats are not HGLOBAL data.
        if skip_format(format, &String::from_utf16_lossy(&name[..len]))
            || matches!(format, 2 | 3 | 9 | 14)
        {
            continue;
        }
        let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
            continue;
        };
        let handle = HGLOBAL(handle.0);
        let bytes = unsafe { GlobalSize(handle) };
        if bytes == 0 {
            continue;
        }
        if !budget.include(bytes) {
            return Err(Error::Unsupported(
                "Windows clipboard snapshot exceeds its size or format limit".into(),
            ));
        }
        let data = unsafe { GlobalLock(handle) };
        if data.is_null() {
            return Err(crate::error(
                "reading Windows clipboard data",
                windows::core::Error::from_thread(),
            ));
        }
        let copy = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), bytes) }.to_vec();
        unsafe { GlobalUnlock(handle) }.ok();
        contents.push((format, copy));
    }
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
        for name in [EXCLUDE_MONITOR, EXCLUDE_HISTORY, EXCLUDE_CLOUD] {
            let name = crate::wide(name);
            let format = unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) };
            if format == 0 {
                return Err(crate::error(
                    "registering Windows cloud clipboard exclusion",
                    windows::core::Error::from_thread(),
                ));
            }
            formats.push((format, 0u32.to_le_bytes().to_vec()));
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

fn input(events: &[INPUT]) -> bool {
    unsafe { SendInput(events, size_of::<INPUT>() as i32) == events.len() as u32 }
}

fn restore(sequence: u32) {
    let mut pending = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if pending
        .as_ref()
        .is_none_or(|value| value.sequence != sequence)
    {
        return;
    }
    if let Ok(_clipboard) = Clipboard::open() {
        let value = pending.take().expect("matching clipboard restore");
        if unsafe { GetClipboardSequenceNumber() } == sequence
            && let Ok(data) = prepare(&value.snapshot)
        {
            unsafe { EmptyClipboard() }
                .and_then(|()| transfer(data))
                .ok();
        }
    }
}

fn still_target(target: &TargetApp) -> bool {
    foreground().is_ok_and(|(hwnd, pid)| {
        target.pid == pid && target.window_id == Some(hwnd.0 as usize as u64)
    })
}

impl DictationOutput for WinDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        let (window, pid) = foreground()?;
        let secure_input = secure(pid).unwrap_or(true);
        let target = TargetApp {
            pid,
            window_id: Some(window.0 as usize as u64),
            bundle_id: None,
            app_name: app_name(pid),
            secure_input,
        };
        if !still_target(&target) {
            return Err(Error::Unsupported(
                "Windows foreground changed while capturing the target".into(),
            ));
        }
        Ok(target)
    }

    fn is_secure_input(&self) -> Result<bool> {
        // An unavailable UIA provider cannot establish that paste is safe.
        let (window, pid) = foreground()?;
        Ok(secure(pid).unwrap_or(true) || foreground().ok() != Some((window, pid)))
    }

    fn deliver(&self, text: &str, opts: &DeliveryOptions) -> Result<DeliveryOutcome> {
        let generation = DELIVERY_GENERATION.begin();
        let target = self.capture_target()?;
        if target.secure_input
            || opts
                .expected_target
                .as_ref()
                .is_some_and(|t| t.secure_input)
        {
            return Ok(DeliveryOutcome::SavedOnlySecureField);
        }
        let reason = if !opts.paste {
            Some(CopyReason::CopyOnlyMode)
        } else if opts
            .expected_target
            .as_ref()
            .is_some_and(|t| !target_matches(t, &target))
        {
            Some(CopyReason::TargetChanged)
        } else if elevated(target.pid) {
            Some(CopyReason::ElevatedTarget)
        } else {
            None
        };
        let mut text = text.replace('\0', "");
        if reason.is_none() && opts.trailing_space && !text.ends_with(char::is_whitespace) {
            text.push(' ');
        }
        let replacement = contents(&text, reason.is_none())?;
        let mut pending = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
        let clipboard = Clipboard::open()?;
        let before = snapshot()?;
        if !DELIVERY_GENERATION.current(generation) {
            return Err(Error::Unsupported(
                "Windows dictation delivery was superseded".into(),
            ));
        }
        if !still_target(&target) || self.is_secure_input()? || !still_target(&target) {
            return Ok(DeliveryOutcome::SavedOnlySecureField);
        }
        let prior_sequence = unsafe { GetClipboardSequenceNumber() };
        let rollback = pending
            .as_ref()
            .filter(|value| value.sequence == prior_sequence)
            .map_or(&before, |value| &value.snapshot);
        replace_or_rollback(&replacement, rollback)?;
        let sequence = unsafe { GetClipboardSequenceNumber() };
        drop(clipboard);
        let initial = pending
            .take()
            .filter(|value| value.sequence == prior_sequence)
            .map_or(before, |value| value.snapshot);
        if let Some(reason) = reason {
            return Ok(DeliveryOutcome::Copied(reason));
        }
        let secure_now = self.is_secure_input()?;
        let reason = if secure_now {
            None
        } else if !still_target(&target) {
            Some(CopyReason::TargetChanged)
        } else if elevated(target.pid) {
            Some(CopyReason::ElevatedTarget)
        } else if !DELIVERY_GENERATION
            .send_if_current(generation, || {
                (unsafe { GetClipboardSequenceNumber() == sequence })
                    && still_target(&target)
                    && input(&[
                        key(VK_CONTROL, false),
                        key(VIRTUAL_KEY(b'V'.into()), false),
                        key(VIRTUAL_KEY(b'V'.into()), true),
                        key(VK_CONTROL, true),
                    ])
            })
            .unwrap_or(false)
        {
            Some(CopyReason::PasteUnavailable)
        } else {
            None
        };
        let restore_now = secure_now;
        let pasted = !secure_now && reason.is_none();
        if !secure_now && !pasted && unsafe { GetClipboardSequenceNumber() } != sequence {
            return Err(Error::Unsupported(
                "Windows clipboard changed before dictation could paste".into(),
            ));
        }
        let restore_later = pasted && opts.keep_clipboard;
        if restore_now || restore_later {
            *pending = Some(PendingRestore {
                sequence,
                snapshot: initial,
            });
        }
        drop(pending);
        if restore_now {
            restore(sequence);
            return Ok(DeliveryOutcome::SavedOnlySecureField);
        }
        if restore_later || (pasted && opts.press_enter) {
            let press_enter = opts.press_enter;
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
                                    input(&[key(VK_RETURN, false), key(VK_RETURN, true)]);
                                }
                            });
                        }
                    }
                    if restore_later {
                        thread::sleep(SETTLE.saturating_sub(started.elapsed()));
                        restore(sequence);
                    }
                });
            if task.is_err() && restore_later {
                thread::sleep(SETTLE);
                restore(sequence);
            }
        }
        Ok(reason.map_or(DeliveryOutcome::Pasted, DeliveryOutcome::Copied))
    }
}
